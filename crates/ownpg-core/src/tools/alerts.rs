use std::collections::BTreeMap;
use std::path::Path;
use std::sync::Arc;

use futures_util::future::BoxFuture;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use super::catalog;
use super::{Call, Outcome, Route, ToolOutput, route};
use crate::error::{Error, Result};
use crate::notices::{ALERT_RULES, NoticeBoard};
use crate::shape::UNTRUSTED_NOTICE;
use crate::tool_specs;
use crate::watched_file::WatchedFile;

const ALERTS_DESCRIPTION: &str = "Evaluate the alert rules stored in alerts.json in the data directory against live metrics from this database: replication_lag_bytes (the role-aware replay lag, the receive-to-replay gap on a standby and the largest sent-to-replayed gap across standbys on a primary), active_connections (client backends), idle_in_transaction (sessions holding a transaction open while idle), and longest_transaction_seconds. A rule fires when its metric is greater than its above value. The report carries every rule that fires with its value, and the count that stays clear. A missing rules file means zero rules.";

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
               WHERE backend_type = 'client backend' AND xact_start IS NOT NULL), 0)::float8";

const METRIC_NAMES: [&str; 4] = [
    "replication_lag_bytes",
    "active_connections",
    "idle_in_transaction",
    "longest_transaction_seconds",
];

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct AlertRule {
    pub name: String,
    pub metric: String,
    pub above: f64,
    pub severity: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AlertRulesFile {
    #[serde(default)]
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
    pub metrics: BTreeMap<String, f64>,
}

impl AlertReport {
    fn render(&self, note: &str) -> String {
        let mut text = format!(
            "{UNTRUSTED_NOTICE}\n{} rule(s): {} firing, {} clear\n",
            self.rule_count,
            self.firing_rules.len(),
            self.clear
        );
        if !note.is_empty() {
            text.push_str(note);
            text.push('\n');
        }
        for row in &self.firing_rules {
            text.push_str(&format!(
                "FIRING {}  {} = {} (above {}, severity {})\n",
                row.name, row.metric, row.metric_value, row.above, row.severity
            ));
        }
        for line in &self.unknown_rules {
            text.push_str(&format!("UNKNOWN {line}\n"));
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
    note: String,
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
            Ok(Some(match read_rules(path)? {
                Some(rules) => StoredRules {
                    rules,
                    note: String::new(),
                },
                None => StoredRules {
                    rules: Vec::new(),
                    note: format!("no alert rules at {}", path.display()),
                },
            }))
        },
        Some(|error| StoredRules {
            rules: Vec::new(),
            note: format!("no alert rule counts: {error}"),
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

async fn metrics(call: &Call) -> Result<BTreeMap<String, f64>> {
    let rows = call.engine().catalog_rows(METRICS_SQL, &[]).await?;
    let Some(row) = rows.first() else {
        return Ok(BTreeMap::new());
    };
    let mut metric_values = BTreeMap::new();
    for (index, name) in METRIC_NAMES.iter().enumerate() {
        metric_values.insert((*name).to_owned(), catalog::read_column::<f64>(row, index)?);
    }
    Ok(metric_values)
}

fn evaluate(
    rules: &[AlertRule],
    metrics: &BTreeMap<String, f64>,
) -> (Vec<AlertRow>, u64, Vec<String>) {
    let mut firing_rules = Vec::new();
    let mut unknown_rules = Vec::new();
    for rule in rules {
        let Some(metric_value) = metrics.get(&rule.metric) else {
            unknown_rules.push(format!("{} uses unknown metric {}", rule.name, rule.metric));
            continue;
        };
        if *metric_value > rule.above {
            firing_rules.push(AlertRow {
                name: rule.name.clone(),
                metric: rule.metric.clone(),
                metric_value: *metric_value,
                above: rule.above,
                severity: rule.severity.clone(),
            });
        }
    }
    let clear = rules
        .len()
        .saturating_sub(firing_rules.len())
        .saturating_sub(unknown_rules.len()) as u64;
    (firing_rules, clear, unknown_rules)
}

pub fn alerts(call: Call, _args: super::health::NoArgs) -> BoxFuture<'static, Outcome> {
    Box::pin(async move {
        let stored = call.context.alert_rules.current();
        let StoredRules { rules, note } = stored.as_ref();
        let metrics = metrics(&call).await?;
        let (firing_rules, clear, unknown_rules) = evaluate(rules, &metrics);
        let payload = AlertReport {
            rule_count: rules.len() as u64,
            firing_rules,
            clear,
            unknown_rules,
            metrics,
        };
        let text = payload.render(note);
        Ok(ToolOutput::structured(&payload, text)?.into())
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
        let (firing_rules, clear, unknown_rules) = evaluate(&rules, &metrics);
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
        let (firing_rules, clear, unknown_rules) = evaluate(&rules, &metrics);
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
