use std::collections::BTreeMap;
use std::path::Path;
use std::sync::Arc;

use futures_util::future::BoxFuture;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use super::catalog;
use super::{Call, Outcome, Remark, Route, ToolOutput, route};
use crate::audit::Transport;
use crate::error::{Error, Result};
use crate::notices::{ALERT_RULES, NoticeBoard};
use crate::shape::UNTRUSTED_NOTICE;
use crate::tool_specs;
use crate::watched_file::WatchedFile;

const ALERTS_DESCRIPTION: &str = "Evaluate the alert rules stored in alerts.json in the data directory against live metrics from this database: replication_lag_bytes (the role-aware replay lag, the receive-to-replay gap on a standby and the largest sent-to-replayed gap across standbys on a primary), active_connections (client backends), idle_in_transaction (sessions holding a transaction open while idle), and longest_transaction_seconds. A rule fires when its metric is greater than its above value. The report carries every rule that fires with its value, and the count that stays clear. Without pg_read_all_stats PostgreSQL shows the role its own sessions only: a rule that this could hide is listed in unmeasured_rules, never counted as clear. Without a rules file there are zero rules, and notes says so; a file that disappears later leaves the last rules in force and is told as a problem.";

const RULES_FILE: &str = "alerts.json";

const METRICS_SQL: &str = "SELECT \
     (CASE WHEN pg_catalog.pg_is_in_recovery() \
       THEN COALESCE(pg_catalog.pg_wal_lsn_diff(pg_catalog.pg_last_wal_receive_lsn(), pg_catalog.pg_last_wal_replay_lsn()), 0) \
       ELSE (SELECT COALESCE(max(pg_catalog.pg_wal_lsn_diff(pg_catalog.pg_current_wal_lsn(), replay_lsn)), 0) \
             FROM pg_catalog.pg_stat_replication) \
     END)::float8, \
     (SELECT count(*) FROM pg_catalog.pg_stat_activity WHERE backend_type = 'client backend')::float8, \
     (SELECT count(*) FROM pg_catalog.pg_stat_activity WHERE state = 'idle in transaction')::float8, \
     COALESCE((SELECT max(EXTRACT(EPOCH FROM pg_catalog.now() - xact_start)) \
               FROM pg_catalog.pg_stat_activity \
               WHERE backend_type = 'client backend' AND xact_start IS NOT NULL), 0)::float8, \
     (NOT pg_catalog.pg_is_in_recovery() AND EXISTS (SELECT 1 FROM pg_catalog.pg_stat_replication))";

const REPLICATION_LAG: &str = "replication_lag_bytes";

const METRIC_NAMES: [&str; 4] = [
    REPLICATION_LAG,
    "active_connections",
    "idle_in_transaction",
    "longest_transaction_seconds",
];

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct AlertRule {
    pub name: String,
    pub metric: String,
    pub above: f64,
    pub severity: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AlertRulesFile {
    pub rules: Vec<AlertRule>,
}

#[derive(Debug, Clone, PartialEq, Serialize, JsonSchema)]
pub struct AlertRow {
    pub name: String,
    pub metric: String,
    pub metric_value: f64,
    pub above: f64,
    pub severity: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, JsonSchema)]
pub struct AlertReport {
    pub rule_count: u64,
    pub firing_rules: Vec<AlertRow>,
    pub clear: u64,
    pub unknown_rules: Vec<String>,
    pub unmeasured_rules: Vec<String>,
    pub metrics: BTreeMap<String, f64>,
}

impl AlertReport {
    fn render(&self) -> String {
        let mut text = format!(
            "{UNTRUSTED_NOTICE}\n{} rule(s): {} firing, {} clear, {} not measured\n",
            self.rule_count,
            self.firing_rules.len(),
            self.clear,
            self.unmeasured_rules.len()
        );
        for row in &self.firing_rules {
            text.push_str(&format!(
                "FIRING {}  {} = {} (above {}, severity {})\n",
                row.name, row.metric, row.metric_value, row.above, row.severity
            ));
        }
        for line in &self.unknown_rules {
            text.push_str(&format!("UNKNOWN {line}\n"));
        }
        for line in &self.unmeasured_rules {
            text.push_str(&format!("NOT MEASURED {line}\n"));
        }
        for (metric, metric_value) in &self.metrics {
            text.push_str(&format!("metric {metric} = {metric_value}\n"));
        }
        text
    }
}

#[derive(Debug, Clone, Default)]
pub struct StoredRules {
    rules: Vec<AlertRule>,
    state: RulesState,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
enum RulesState {
    #[default]
    Absent,
    Read,
    Unusable(String),
}

impl StoredRules {
    fn note(&self, place: &str) -> Option<String> {
        match &self.state {
            RulesState::Absent => Some(format!(
                "no alert rules are stored, so nothing can fire; the operator writes them into {place}"
            )),
            RulesState::Read if self.rules.is_empty() => {
                Some(format!("{place} holds no rule, so nothing can fire"))
            }
            RulesState::Read => None,
            RulesState::Unusable(reason) => Some(format!(
                "no alert rule counts, because {place} cannot be used ({reason}), so nothing can fire until the operator corrects it"
            )),
        }
    }
}

fn reason_without_the_path(error: &Error) -> String {
    match error {
        Error::ConfigInvalid { detail, .. } => detail.clone(),
        Error::ConfigUnreadable { source, .. } => source.to_string(),
        other => other.id().to_string(),
    }
}

pub(crate) fn watch_rules(
    data_dir: &Path,
    notices: Arc<NoticeBoard>,
) -> Result<WatchedFile<StoredRules>> {
    WatchedFile::open(
        data_dir.join(RULES_FILE),
        &ALERT_RULES,
        "the alert rules",
        notices,
        |path| {
            Ok(read_rules(path)?.map(|rules| StoredRules {
                rules,
                state: RulesState::Read,
            }))
        },
        Some(|error| StoredRules {
            rules: Vec::new(),
            state: RulesState::Unusable(reason_without_the_path(error)),
        }),
    )
}

fn read_rules(path: &Path) -> Result<Option<Vec<AlertRule>>> {
    let bytes = match std::fs::read(path) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(source) => {
            return Err(Error::ConfigUnreadable {
                path: path.to_path_buf(),
                source,
            });
        }
    };
    let file =
        serde_json::from_slice::<AlertRulesFile>(&bytes).map_err(|error| Error::ConfigInvalid {
            setting: "alerts".to_owned(),
            value: path.display().to_string(),
            detail: error.to_string(),
        })?;
    Ok(Some(file.rules))
}

#[derive(Debug, Clone, Default, PartialEq)]
struct Measured {
    metrics: BTreeMap<String, f64>,
    hidden: Vec<&'static str>,
}

fn hidden_metrics(has_standbys: bool) -> Vec<&'static str> {
    METRIC_NAMES
        .into_iter()
        .filter(|name| *name != REPLICATION_LAG || has_standbys)
        .collect()
}

async fn measure(call: &Call, sees_all: bool) -> Result<Measured> {
    let rows = call.engine().catalog_rows(METRICS_SQL, &[]).await?;
    let Some(row) = rows.first() else {
        return Ok(Measured::default());
    };
    let mut metrics = BTreeMap::new();
    for (index, name) in METRIC_NAMES.iter().enumerate() {
        metrics.insert((*name).to_owned(), catalog::read_column::<f64>(row, index)?);
    }
    let has_standbys = catalog::read_column::<bool>(row, METRIC_NAMES.len())?;
    Ok(Measured {
        metrics,
        hidden: if sees_all {
            Vec::new()
        } else {
            hidden_metrics(has_standbys)
        },
    })
}

#[derive(Debug, Default, PartialEq)]
struct Evaluated {
    firing_rules: Vec<AlertRow>,
    clear: u64,
    unknown_rules: Vec<String>,
    unmeasured_rules: Vec<String>,
}

fn evaluate(rules: &[AlertRule], measured: &Measured) -> Evaluated {
    let mut evaluated = Evaluated::default();
    for rule in rules {
        let Some(metric_value) = measured.metrics.get(&rule.metric) else {
            evaluated
                .unknown_rules
                .push(format!("{} uses unknown metric {}", rule.name, rule.metric));
            continue;
        };
        if *metric_value > rule.above {
            evaluated.firing_rules.push(AlertRow {
                name: rule.name.clone(),
                metric: rule.metric.clone(),
                metric_value: *metric_value,
                above: rule.above,
                severity: rule.severity.clone(),
            });
        } else if measured.hidden.contains(&rule.metric.as_str()) {
            evaluated.unmeasured_rules.push(format!(
                "{} uses {}, which this role cannot see for other sessions",
                rule.name, rule.metric
            ));
        } else {
            evaluated.clear = evaluated.clear.saturating_add(1);
        }
    }
    evaluated
}

pub fn alerts(call: Call, _args: super::health::NoArgs) -> BoxFuture<'static, Outcome> {
    Box::pin(async move {
        let stored = call.context.alert_rules.current();
        let hidden = super::monitoring::hidden_statistics(call.engine()).await?;
        let measured = measure(&call, hidden.is_none()).await?;
        let evaluated = evaluate(&stored.rules, &measured);
        let mut metrics = measured.metrics;
        metrics.retain(|name, _| !measured.hidden.contains(&name.as_str()));
        let payload = AlertReport {
            rule_count: stored.rules.len() as u64,
            firing_rules: evaluated.firing_rules,
            clear: evaluated.clear,
            unknown_rules: evaluated.unknown_rules,
            unmeasured_rules: evaluated.unmeasured_rules,
            metrics,
        };
        let place = if call.context.transport == Transport::Http {
            format!("{RULES_FILE} in the data directory")
        } else {
            let data_dir = &call.settings().paths.data_dir;
            data_dir.join(RULES_FILE).display().to_string()
        };
        let text = payload.render();
        let mut output = ToolOutput::structured(&payload, text)?;
        let notes = stored.note(&place).into_iter().chain(hidden);
        output.remarks.extend(notes.map(Remark::new));
        Ok(output.into())
    })
}

pub fn routes() -> Result<Vec<Route>> {
    Ok(vec![route::<super::health::NoArgs, AlertReport, _>(
        &tool_specs::PG_ALERTS,
        ALERTS_DESCRIPTION,
        alerts,
    )?])
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::render::verify;

    fn rule(name: &str, metric: &str, above: f64) -> AlertRule {
        AlertRule {
            name: name.to_owned(),
            metric: metric.to_owned(),
            above,
            severity: "warning".to_owned(),
        }
    }

    fn measured(metrics: BTreeMap<String, f64>) -> Measured {
        Measured {
            metrics,
            hidden: Vec::new(),
        }
    }

    #[test]
    fn a_metric_that_is_hidden_from_the_role_is_never_clear() {
        let rules = vec![
            rule("connections", "active_connections", 80.0),
            rule("idle", "idle_in_transaction", 0.0),
            rule("lag", REPLICATION_LAG, 1_024.0),
        ];
        let metrics: BTreeMap<String, f64> = [
            ("active_connections", 1.0),
            ("idle_in_transaction", 1.0),
            (REPLICATION_LAG, 0.0),
        ]
        .into_iter()
        .map(|(name, amount)| (name.to_owned(), amount))
        .collect();
        for (has_standbys, unmeasured, clear) in [(true, 2, 0), (false, 1, 1)] {
            let evaluated = evaluate(
                &rules,
                &Measured {
                    metrics: metrics.clone(),
                    hidden: hidden_metrics(has_standbys),
                },
            );
            assert_eq!(evaluated.firing_rules[0].name, "idle", "what is seen fires");
            assert_eq!(evaluated.unmeasured_rules.len(), unmeasured);
            assert_eq!(evaluated.clear, clear);
        }
    }

    #[test]
    fn rules_that_disappear_stay_in_force_and_are_told_as_a_problem() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join(RULES_FILE);
        let notices = Arc::new(NoticeBoard::in_memory());
        let watched = watch_rules(directory.path(), Arc::clone(&notices)).unwrap();
        let note = watched.current().note(RULES_FILE).unwrap();
        assert!(note.contains("no alert rules are stored"), "{note}");
        std::fs::write(
            &path,
            r#"{"rules":[{"name":"lag","metric":"replication_lag_bytes","above":1.0,"severity":"warning"}]}"#,
        )
        .unwrap();
        assert_eq!(watched.current().rules.len(), 1);
        assert_eq!(watched.current().note(RULES_FILE), None);
        std::fs::remove_file(&path).unwrap();
        assert_eq!(watched.current().rules.len(), 1, "the last rules count");
        assert!(notices.is_failing(&ALERT_RULES));
    }

    #[test]
    fn a_misspelled_key_makes_the_rules_file_damaged() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join(RULES_FILE);
        for text in [
            r#"{"rule":[]}"#,
            "{}",
            r#"{"rules":[{"name":"a","metric":"active_connections","above":1.0,"below":0.5,"severity":"warning"}]}"#,
        ] {
            std::fs::write(&path, text).unwrap();
            assert!(read_rules(&path).is_err(), "{text}");
        }
        let notices = Arc::new(NoticeBoard::in_memory());
        let watched = watch_rules(directory.path(), Arc::clone(&notices)).unwrap();
        let note = watched.current().note(RULES_FILE).unwrap();
        assert!(note.contains("below"), "{note}");
        assert!(
            !note.contains(&directory.path().display().to_string()),
            "{note}"
        );
        assert!(notices.is_failing(&ALERT_RULES));
        std::fs::write(&path, r#"{"rules":[]}"#).unwrap();
        let note = watched.current().note(RULES_FILE).unwrap();
        assert!(note.contains("holds no rule"), "{note}");
    }

    #[test]
    fn the_evaluator_fires_only_rules_whose_metric_exceeds_its_threshold() {
        let rules = vec![
            rule("lag", "replication_lag_bytes", 1_048_576.0),
            rule("connections", "active_connections", 100.0),
            rule("idle", "idle_in_transaction", 0.0),
            rule("missing metric", "not_a_metric", 0.0),
        ];
        let mut metrics = BTreeMap::new();
        metrics.insert("replication_lag_bytes".to_owned(), 2_097_152.0);
        metrics.insert("active_connections".to_owned(), 42.0);
        metrics.insert("idle_in_transaction".to_owned(), 0.0);
        metrics.insert("longest_transaction_seconds".to_owned(), 5.0);
        let Evaluated {
            firing_rules,
            clear,
            unknown_rules,
            ..
        } = evaluate(&rules, &measured(metrics));
        assert_eq!(firing_rules.len(), 1);
        assert_eq!(firing_rules[0].name, "lag");
        assert_eq!(firing_rules[0].metric_value, 2_097_152.0);
        assert_eq!(clear, 2);
        assert_eq!(unknown_rules.len(), 1);
        assert!(unknown_rules[0].contains("not_a_metric"));
    }

    #[test]
    fn a_rule_above_nothing_fires_at_the_threshold_only_when_strictly_greater() {
        let rules = vec![rule("idle", "idle_in_transaction", 0.0)];
        let mut metrics = BTreeMap::new();
        metrics.insert("idle_in_transaction".to_owned(), 0.0);
        let Evaluated {
            firing_rules,
            clear,
            unknown_rules,
            ..
        } = evaluate(&rules, &measured(metrics));
        assert!(firing_rules.is_empty());
        assert_eq!(clear, 1);
        assert!(unknown_rules.is_empty());
    }

    #[test]
    fn the_metrics_statement_parses_as_one_select() {
        let parsed = verify(METRICS_SQL, &["SelectStmt"]).unwrap();
        assert!(parsed.refusals.is_empty());
        assert_eq!(METRIC_NAMES.len(), 4);
    }

    #[test]
    fn a_missing_rules_file_means_no_rules_and_malformed_json_is_config_invalid() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join(RULES_FILE);
        assert_eq!(read_rules(&path).unwrap(), None);
        std::fs::write(&path, b"{ not json").unwrap();
        let error = read_rules(&path).unwrap_err();
        assert_eq!(error.id(), crate::error::ErrorId::ConfigInvalid);
        assert!(error.to_string().contains("alerts"));
    }

    #[test]
    fn a_rules_file_round_trips() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join(RULES_FILE);
        std::fs::write(
            &path,
            br#"{"rules":[{"name":"lag","metric":"replication_lag_bytes","above":1048576.0,"severity":"warning"}]}"#,
        )
        .unwrap();
        let rules = read_rules(&path).unwrap().unwrap();
        assert_eq!(
            rules,
            vec![rule("lag", "replication_lag_bytes", 1_048_576.0)]
        );
    }
}
