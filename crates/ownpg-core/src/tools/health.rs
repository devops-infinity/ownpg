use std::collections::BTreeMap;

use futures_util::future::BoxFuture;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use super::catalog;
use super::monitoring;
use super::{AuditFacts, Call, Outcome, Route, ToolOutput, route};
use crate::config::Origin;
use crate::config::describe::{SettingLine, describe};
use crate::engine::Engine;
use crate::error::{Error, Result};
use crate::notices::{Problem, RunningCall, StoredNotices};
use crate::shape::UNTRUSTED_NOTICE;
use crate::tool_specs;

const HEALTH_DESCRIPTION: &str = "Summarize the health of the connected server and database: connection use against max_connections, the buffer cache hit ratio, the transaction ID age of the database against autovacuum_freeze_max_age, the longest running transaction, sessions idle in a transaction, invalid and unused indexes in the schema of the call, estimated bloat in the schema of the call, replication lag and inactive slots, and the database size. Each check carries a status of ok, warning, critical, or unknown with the measured value and a short explanation. Without pg_read_all_stats PostgreSQL shows a role its own sessions only: a check that needs the others is then unknown, or a warning at least as bad as what is seen, and names the GRANT. A standby that replayed all it received is ok, however long ago the last transaction came. Checks are listed in that fixed order.";

const DOCTOR_DESCRIPTION: &str = "Report how this server is connected and configured: the target and transport, TLS state, server version, connected role and its attributes, database, schema, access mode, loaded tool groups, each setting of OwnPG that is not on its default with where it comes from, the audit log path and a warning when an entry could not be written, problems: what fails, was damaged, lost, or cut off, and what works again, each with its code, level, effect, count, first and last time, who can fix it, and the remedy, open cursor handles, the feature map for this server version, and the absolute path and version of each PostgreSQL host program (pg_dump, pg_dumpall, pg_restore, pg_basebackup, pg_upgrade) or that it was not found. Secrets are never included. It answers from memory while the database is away. Problem codes: alert_rules.unreadable, audit_log.gone, audit_log.unwritten, audit_log.upkeep, backup.due, backup.empty, backup.folder_unreadable, backup_policy.damaged, caller_policy.unknown_tool, caller_policy.unreadable, database.unreachable, files.left_behind, http.unaccepted, internal.error, key_set.unreachable, lock.caller_gone, lock.lost, log_file.unwritten, login.warned, masking_rules.unreadable, metrics.unsent, problems.damaged, problems.unwritten, program.replaced, run_once.damaged, run_once.unwritten, saved_tables.old_form, server.start_failed, sessions.unreleased, settings.access_ignored, settings.ignored, settings.updated, shutdown.unfinished, skill.not_installed, ssh.host_key_unrecorded, token_list.line_ignored, token_list.unreadable, traces.unsent, work.interrupted.";

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct NoArgs {}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum Status {
    Ok,
    Unknown,
    Warning,
    Critical,
}

impl Status {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Ok => "ok",
            Self::Unknown => "unknown",
            Self::Warning => "warning",
            Self::Critical => "critical",
        }
    }

    const fn rank(self) -> u8 {
        match self {
            Self::Ok => 0,
            Self::Unknown => 1,
            Self::Warning => 2,
            Self::Critical => 3,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, JsonSchema)]
pub struct Check {
    pub name: String,
    pub status: Status,
    pub measured: String,
    pub detail: String,
}

impl Check {
    fn limited_to_what_is_seen(self, hidden: Option<&str>) -> Self {
        let Some(hidden) = hidden else {
            return self;
        };
        if self.status == Status::Ok {
            return Self {
                name: self.name,
                status: Status::Unknown,
                measured: "unknown".to_owned(),
                detail: hidden.to_owned(),
            };
        }
        Self {
            detail: format!("{}. It can be more: {hidden}", self.detail),
            ..self
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, JsonSchema)]
pub struct HealthReport {
    pub database: String,
    pub server_version: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub server_warning: Option<String>,
    pub status: Status,
    pub checks: Vec<Check>,
    pub notice: &'static str,
}

fn worst(checks: &[Check]) -> Status {
    checks
        .iter()
        .map(|check| check.status)
        .max_by_key(|status| status.rank())
        .unwrap_or(Status::Ok)
}

pub async fn public_schema_grants_create(engine: &Engine) -> Result<bool> {
    let rows = engine
        .catalog_rows(
            "SELECT EXISTS (SELECT 1 FROM pg_catalog.pg_namespace n \
             CROSS JOIN LATERAL pg_catalog.aclexplode(n.nspacl) a \
             WHERE n.nspname = 'public' AND a.grantee = 0 AND a.privilege_type = 'CREATE')",
            &[],
        )
        .await?;
    match rows.first() {
        Some(row) => catalog::read_column(row, 0),
        None => Ok(false),
    }
}

pub async fn health_report(engine: &Engine) -> Result<HealthReport> {
    let details = engine.details();
    let scoped = engine.settings().schema.value.clone();
    let hidden = monitoring::hidden_statistics(engine).await?;
    let hidden = hidden.as_deref();
    let mut checks = Vec::new();
    push(&mut checks, check_connections(engine, hidden).await?);
    push(&mut checks, check_cache_hit(engine).await?);
    push(&mut checks, check_xid_age(engine).await?);
    for check in checks_transactions(engine).await? {
        checks.push(check.limited_to_what_is_seen(hidden));
    }
    push(&mut checks, check_invalid_indexes(engine, &scoped).await?);
    push(&mut checks, check_unused_indexes(engine, &scoped).await?);
    push(&mut checks, check_bloat(engine, &scoped).await?);
    push(&mut checks, check_replication(engine, hidden).await?);
    push(&mut checks, check_database_size(engine).await?);
    push(&mut checks, check_waiting_approvals(engine).await?);

    Ok(HealthReport {
        server_warning: engine.features().version_warning(&details.server_version),
        database: details.database,
        server_version: details.server_version,
        status: worst(&checks),
        checks,
        notice: UNTRUSTED_NOTICE,
    })
}

fn push(checks: &mut Vec<Check>, check: Option<Check>) {
    if let Some(check) = check {
        checks.push(check);
    }
}

async fn check_connections(engine: &Engine, hidden: Option<&str>) -> Result<Option<Check>> {
    let rows = engine
        .catalog_rows(
            "SELECT (SELECT count(*) FROM pg_catalog.pg_stat_activity WHERE backend_type = 'client backend')::int8, pg_catalog.current_setting('max_connections')::int8, pg_catalog.current_setting('superuser_reserved_connections')::int8",
            &[],
        )
        .await?;
    let Some(row) = rows.first() else {
        return Ok(None);
    };
    let used: i64 = catalog::read_column(row, 0)?;
    let max: i64 = catalog::read_column(row, 1)?;
    let reserved: i64 = catalog::read_column(row, 2)?;
    let usable = (max - reserved).max(1);
    let ratio = used as f64 / usable as f64;
    let status = if ratio >= 0.95 {
        Status::Critical
    } else if ratio >= 0.80 {
        Status::Warning
    } else {
        Status::Ok
    };
    let check = Check {
        name: "connections".to_owned(),
        status,
        measured: format!("{used} of {usable}"),
        detail: format!(
            "{used} client backends against max_connections {max} minus {reserved} reserved"
        ),
    };
    Ok(Some(check.limited_to_what_is_seen(hidden)))
}

async fn check_cache_hit(engine: &Engine) -> Result<Option<Check>> {
    let rows = engine
        .catalog_rows(
            "SELECT COALESCE(sum(blks_hit), 0)::int8, COALESCE(sum(blks_read), 0)::int8 FROM pg_catalog.pg_stat_database WHERE datname = pg_catalog.current_database()",
            &[],
        )
        .await?;
    let Some(row) = rows.first() else {
        return Ok(None);
    };
    let hit: i64 = catalog::read_column(row, 0)?;
    let read: i64 = catalog::read_column(row, 1)?;
    let total_blocks = hit + read;
    let ratio = if total_blocks == 0 {
        1.0
    } else {
        hit as f64 / total_blocks as f64
    };
    let status = if total_blocks < 10_000 {
        Status::Ok
    } else if ratio < 0.80 {
        Status::Critical
    } else if ratio < 0.90 {
        Status::Warning
    } else {
        Status::Ok
    };
    Ok(Some(Check {
        name: "cache_hit_ratio".to_owned(),
        status,
        measured: format!("{:.3}", ratio),
        detail: format!("{hit} buffer hits and {read} disk reads since the statistics reset"),
    }))
}

async fn check_xid_age(engine: &Engine) -> Result<Option<Check>> {
    let rows = engine
        .catalog_rows(
            "SELECT pg_catalog.age(d.datfrozenxid)::int8, pg_catalog.current_setting('autovacuum_freeze_max_age')::int8, (SELECT max(pg_catalog.age(datfrozenxid)) FROM pg_catalog.pg_database)::int8 FROM pg_catalog.pg_database d WHERE d.datname = pg_catalog.current_database()",
            &[],
        )
        .await?;
    let Some(row) = rows.first() else {
        return Ok(None);
    };
    let age: i64 = catalog::read_column(row, 0)?;
    let freeze_max: i64 = catalog::read_column(row, 1)?;
    let cluster_max: i64 = catalog::read_column(row, 2)?;
    let status = if cluster_max >= 1_500_000_000 {
        Status::Critical
    } else if age >= freeze_max || cluster_max >= 1_000_000_000 {
        Status::Warning
    } else {
        Status::Ok
    };
    Ok(Some(Check {
        name: "transaction_id_age".to_owned(),
        status,
        measured: age.to_string(),
        detail: format!(
            "this database's oldest transaction ID is {age} old; autovacuum freezes at {freeze_max}; the cluster maximum is {cluster_max} and wraparound protection stops writes near 2 billion"
        ),
    }))
}

async fn checks_transactions(engine: &Engine) -> Result<Vec<Check>> {
    let rows = engine
        .catalog_rows(
            "SELECT COALESCE(max(EXTRACT(EPOCH FROM pg_catalog.now() - xact_start)), 0)::float8, (SELECT count(*) FROM pg_catalog.pg_stat_activity WHERE state = 'idle in transaction')::int8 FROM pg_catalog.pg_stat_activity WHERE backend_type = 'client backend' AND xact_start IS NOT NULL",
            &[],
        )
        .await?;
    let Some(row) = rows.first() else {
        return Ok(Vec::new());
    };
    let longest: f64 = catalog::read_column(row, 0)?;
    let idle: i64 = catalog::read_column(row, 1)?;
    let status = if longest >= 3_600.0 {
        Status::Critical
    } else if longest >= 300.0 {
        Status::Warning
    } else {
        Status::Ok
    };
    Ok(vec![
        Check {
            name: "longest_transaction".to_owned(),
            status,
            measured: format!("{longest:.0} s"),
            detail: "the longest open transaction across client backends, including this one"
                .to_owned(),
        },
        Check {
            name: "idle_in_transaction".to_owned(),
            status: if idle > 0 {
                Status::Warning
            } else {
                Status::Ok
            },
            measured: idle.to_string(),
            detail: "sessions holding a transaction open while idle block vacuum and hold locks"
                .to_owned(),
        },
    ])
}

async fn check_invalid_indexes(engine: &Engine, scoped: &str) -> Result<Option<Check>> {
    let rows = engine
        .catalog_rows(&monitoring::invalid_index_count_sql(scoped), &[])
        .await?;
    let Some(row) = rows.first() else {
        return Ok(None);
    };
    let invalid: i64 = catalog::read_column(row, 0)?;
    Ok(Some(Check {
        name: "invalid_indexes".to_owned(),
        status: if invalid > 0 {
            Status::Warning
        } else {
            Status::Ok
        },
        measured: invalid.to_string(),
        detail: format!(
            "indexes in schema {scoped} that a concurrent build left invalid, without those that are built now; pg_indexes_health says for each whether to rebuild it or to drop it"
        ),
    }))
}

async fn check_unused_indexes(engine: &Engine, scoped: &str) -> Result<Option<Check>> {
    let rows = engine
        .catalog_rows(
            &format!(
                "SELECT count(*)::int8, COALESCE(sum(size_bytes), 0)::int8 FROM ({}) AS findings WHERE problem = 'unused'",
                monitoring::indexes_health_sql(scoped, engine.features())
            ),
            &[],
        )
        .await?;
    let Some(row) = rows.first() else {
        return Ok(None);
    };
    let unused: i64 = catalog::read_column(row, 0)?;
    let bytes: i64 = catalog::read_column(row, 1)?;
    Ok(Some(Check {
        name: "unused_indexes".to_owned(),
        status: if unused > 0 && bytes >= 64 * 1024 * 1024 {
            Status::Warning
        } else {
            Status::Ok
        },
        measured: format!("{unused} using {bytes} bytes"),
        detail: format!(
            "indexes in schema {scoped} with zero scans since the statistics reset that are neither unique nor a primary key; pg_indexes_health lists them"
        ),
    }))
}

async fn check_bloat(engine: &Engine, scoped: &str) -> Result<Option<Check>> {
    let rows = engine
        .catalog_rows(
            &format!(
                "SELECT COALESCE(sum(wasted_bytes) FILTER (WHERE NOT is_na), 0)::int8, COALESCE(sum(real_bytes) FILTER (WHERE NOT is_na), 0)::int8, COALESCE(bool_or(is_na), false) FROM ({}) AS bloat",
                monitoring::bloat_sql(scoped)
            ),
            &[],
        )
        .await?;
    let Some(row) = rows.first() else {
        return Ok(None);
    };
    let wasted_bytes: i64 = catalog::read_column(row, 0)?;
    let total_bytes: i64 = catalog::read_column(row, 1)?;
    let is_uncertain: bool = catalog::read_column(row, 2)?;
    let ratio = if total_bytes == 0 {
        0.0
    } else {
        wasted_bytes as f64 / total_bytes as f64
    };
    let status = if ratio >= 0.50 && wasted_bytes >= 1024 * 1024 * 1024 {
        Status::Critical
    } else if ratio >= 0.20 && wasted_bytes >= 64 * 1024 * 1024 {
        Status::Warning
    } else {
        Status::Ok
    };
    Ok(Some(Check {
        name: "bloat".to_owned(),
        status,
        measured: format!("{wasted_bytes} of {total_bytes} bytes"),
        detail: format!(
            "estimated wasted space across tables and B-tree indexes in schema {scoped} from pg_class and pg_stats{}; pg_bloat lists each relation",
            if is_uncertain {
                " (some relations could not be estimated and are left out of the totals)"
            } else {
                ""
            }
        ),
    }))
}

const REPLICATION_SQL: &str = "SELECT pg_catalog.pg_is_in_recovery(), \
     (CASE WHEN pg_catalog.pg_is_in_recovery() THEN pg_catalog.pg_wal_lsn_diff(pg_catalog.pg_last_wal_receive_lsn(), pg_catalog.pg_last_wal_replay_lsn()) END)::int8, \
     (CASE WHEN pg_catalog.pg_is_in_recovery() THEN COALESCE(EXTRACT(EPOCH FROM pg_catalog.now() - pg_catalog.pg_last_xact_replay_timestamp()), 0) ELSE 0 END)::float8, \
     (SELECT count(*) FROM pg_catalog.pg_stat_replication)::int8, \
     (SELECT COALESCE(max(pg_catalog.pg_wal_lsn_diff(sent_lsn, replay_lsn)), 0) FROM pg_catalog.pg_stat_replication)::int8, \
     (SELECT count(*) FROM pg_catalog.pg_replication_slots WHERE NOT active)::int8, \
     (SELECT COALESCE(max(CASE WHEN pg_catalog.pg_is_in_recovery() THEN 0 ELSE pg_catalog.pg_wal_lsn_diff(pg_catalog.pg_current_wal_lsn(), restart_lsn) END), 0) FROM pg_catalog.pg_replication_slots WHERE NOT active)::int8, \
     EXISTS (SELECT 1 FROM pg_catalog.pg_stat_wal_receiver)";
const WARN_WAL_BYTES: i64 = 64 * 1024 * 1024;
const CRITICAL_WAL_BYTES: i64 = 1024 * 1024 * 1024;

#[derive(Debug, Clone, Copy, PartialEq)]
struct StandbyFacts {
    has_receiver: bool,
    unreplayed_bytes: Option<i64>,
    replay_age_seconds: f64,
}

fn standby_state(facts: StandbyFacts) -> (Status, String, String) {
    let StandbyFacts {
        has_receiver,
        unreplayed_bytes,
        replay_age_seconds: age,
    } = facts;
    let behind = unreplayed_bytes.unwrap_or(0).max(0);
    let is_old = |seconds: f64| age >= seconds;
    if !has_receiver && unreplayed_bytes.is_none() {
        return (
            Status::Warning,
            "standby, no WAL receiver".to_owned(),
            format!(
                "this server is a standby and received no WAL from a primary since its start; one that is fed from an archive works like this, and any other needs `primary_conninfo` and a primary that answers. The last replayed transaction is {age:.0} s old"
            ),
        );
    }
    if !has_receiver {
        return (
            if is_old(300.0) {
                Status::Critical
            } else {
                Status::Warning
            },
            "standby, no WAL receiver".to_owned(),
            format!(
                "this server is a standby and lost its primary: no WAL receiver runs, so nothing new arrives. The log of this server names the cause. {behind} bytes are received and not replayed, and the last replayed transaction is {age:.0} s old"
            ),
        );
    }
    let is_behind = behind > 0;
    let status = if behind >= CRITICAL_WAL_BYTES || (is_behind && is_old(300.0)) {
        Status::Critical
    } else if behind >= WARN_WAL_BYTES || (is_behind && is_old(60.0)) {
        Status::Warning
    } else {
        Status::Ok
    };
    let detail = if is_behind {
        format!(
            "this server is a standby; {behind} bytes received but not replayed, last replayed transaction {age:.0} s ago"
        )
    } else {
        format!(
            "this server is a standby and replayed all that it received; the last transaction came {age:.0} s ago"
        )
    };
    (status, format!("standby, {behind} bytes behind"), detail)
}

async fn check_replication(engine: &Engine, hidden: Option<&str>) -> Result<Option<Check>> {
    let rows = engine.catalog_rows(REPLICATION_SQL, &[]).await?;
    let Some(row) = rows.first() else {
        return Ok(None);
    };
    let is_in_recovery: bool = catalog::read_column(row, 0)?;
    if is_in_recovery {
        let (status, measured, detail) = standby_state(StandbyFacts {
            unreplayed_bytes: catalog::read_column(row, 1)?,
            replay_age_seconds: catalog::read_column(row, 2)?,
            has_receiver: catalog::read_column(row, 7)?,
        });
        return Ok(Some(Check {
            name: "replication".to_owned(),
            status,
            measured,
            detail,
        }));
    }
    let standbys: i64 = catalog::read_column(row, 3)?;
    let standby_lag: i64 = catalog::read_column(row, 4)?;
    let inactive_slots: i64 = catalog::read_column(row, 5)?;
    let kept_wal_bytes: i64 = catalog::read_column(row, 6)?;
    let status = if standby_lag >= CRITICAL_WAL_BYTES || kept_wal_bytes >= CRITICAL_WAL_BYTES {
        Status::Critical
    } else if inactive_slots > 0 || standby_lag >= WARN_WAL_BYTES {
        Status::Warning
    } else {
        Status::Ok
    };
    let check = Check {
        name: "replication".to_owned(),
        status,
        measured: format!("primary, {standbys} standbys"),
        detail: format!(
            "{standbys} connected standbys with at most {standby_lag} bytes sent but not replayed; {inactive_slots} inactive replication slots holding {kept_wal_bytes} bytes of WAL; pg_replication lists each one"
        ),
    };
    Ok(Some(
        check.limited_to_what_is_seen(hidden.filter(|_| standbys > 0)),
    ))
}

async fn check_waiting_approvals(engine: &Engine) -> Result<Option<Check>> {
    if !engine.settings().require_migration_approval.value {
        return Ok(None);
    }
    let waiting = super::approvals::requests_waiting(engine).await?;
    Ok(waiting.map(|(count, longest)| Check {
        name: "waiting_approvals".to_owned(),
        status: Status::Warning,
        measured: count.to_string(),
        detail: format!(
            "{count} approval request(s) wait for a decision, the oldest for {longest}; pg_approval with operation list shows them"
        ),
    }))
}

async fn check_database_size(engine: &Engine) -> Result<Option<Check>> {
    let rows = engine
        .catalog_rows(
            "SELECT pg_catalog.pg_database_size(pg_catalog.current_database())::int8",
            &[],
        )
        .await?;
    let Some(row) = rows.first() else {
        return Ok(None);
    };
    let size_bytes: i64 = catalog::read_column(row, 0)?;
    Ok(Some(Check {
        name: "database_size".to_owned(),
        status: Status::Ok,
        measured: format!("{size_bytes} bytes"),
        detail: "total on-disk size of the connected database".to_owned(),
    }))
}

pub fn health(call: Call, _args: NoArgs) -> BoxFuture<'static, Outcome> {
    Box::pin(async move {
        let context = call.context.clone();
        let report = health_report(&context.engine).await?;
        let mut text = format!(
            "{}\nhealth of {} on PostgreSQL {}: {}\n",
            UNTRUSTED_NOTICE,
            report.database,
            report.server_version,
            report.status.as_str()
        );
        for check in &report.checks {
            text.push_str(&format!(
                "  {} [{}] {}: {}\n",
                check.name,
                check.status.as_str(),
                check.measured,
                check.detail
            ));
        }
        Ok(ToolOutput::structured(&report, text)?
            .with_facts(AuditFacts {
                operation: Some("health".to_owned()),
                row_count: Some(report.checks.len() as u64),
                ..AuditFacts::default()
            })
            .into())
    })
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, JsonSchema)]
pub struct AttemptLine {
    pub target: String,
    pub user: String,
    pub outcome: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, JsonSchema)]
pub struct DoctorReport {
    pub target: String,
    pub via: String,
    pub tls: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tls_warning: Option<String>,
    pub server_version: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub server_warning: Option<String>,
    pub role: String,
    pub role_attributes: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub role_warning: Option<String>,
    pub database: String,
    pub schema: String,
    pub search_path: String,
    pub pooled: bool,
    pub mode: String,
    pub loaded_groups: Vec<String>,
    pub tools: Vec<String>,
    pub settings: Vec<SettingLine>,
    pub settings_on_default: usize,
    pub attempts: Vec<AttemptLine>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub audit_path: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub audit_warning: Option<String>,
    pub problems: Vec<Problem>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub running_calls: Vec<RunningCall>,
    pub open_cursor_count: usize,
    pub features: BTreeMap<String, bool>,
    pub host_programs: Vec<super::host::HostProgram>,
    pub version: String,
}

pub async fn doctor_report(
    engine: &Engine,
    audit_path: Option<&std::path::Path>,
    audit_warning: Option<String>,
    notices: StoredNotices,
) -> Result<DoctorReport> {
    let details = engine.details();
    let settings = engine.settings();
    let role = engine.role().await?;
    let mut attributes = Vec::new();
    if role.superuser {
        attributes.push("superuser".to_owned());
    }
    if role.bypass_rls {
        attributes.push("bypassrls".to_owned());
    }
    if role.create_db {
        attributes.push("createdb".to_owned());
    }
    if role.create_role {
        attributes.push("createrole".to_owned());
    }
    if role.replication {
        attributes.push("replication".to_owned());
    }
    if role.rds_superuser {
        attributes.push("rds_superuser".to_owned());
    }
    for membership in &role.memberships {
        attributes.push(format!("member of {membership}"));
    }
    let (on_default, setting_lines): (Vec<SettingLine>, Vec<SettingLine>) = describe(settings)
        .into_iter()
        .partition(|line| line.origin == Origin::Preset.label());
    let attempts = details
        .attempts
        .iter()
        .map(|attempt| AttemptLine {
            target: attempt.target.clone(),
            user: attempt.user.clone(),
            outcome: match &attempt.outcome {
                Ok(()) => "connected".to_owned(),
                Err(reason) => format!("failed: {reason}"),
            },
        })
        .collect();
    let tls = match (&details.tls, details.is_tls_used) {
        (None, _) => "not applicable (socket)".to_owned(),
        (Some(plan), true) => format!("encrypted, {}", plan.describe()),
        (Some(_), false) => "not encrypted".to_owned(),
    };
    Ok(DoctorReport {
        target: details.target.clone(),
        via: details.via.as_str().to_owned(),
        tls,
        tls_warning: details.tls_warning(),
        server_version: details.server_version.clone(),
        server_warning: engine.features().version_warning(&details.server_version),
        role: role.name.clone(),
        role_attributes: attributes,
        role_warning: role.warning(),
        database: details.database.clone(),
        schema: settings.schema.value.clone(),
        search_path: details.search_path.clone(),
        pooled: details.pooled,
        mode: settings.mode.value.to_string(),
        loaded_groups: settings
            .loaded_groups()
            .iter()
            .map(ToString::to_string)
            .collect(),
        tools: tool_specs::loaded(settings)
            .iter()
            .map(|tool| tool.name.to_owned())
            .collect(),
        settings: setting_lines,
        settings_on_default: on_default.len(),
        attempts,
        audit_path: audit_path.map(|path| path.display().to_string()),
        audit_warning,
        problems: notices.problems,
        running_calls: notices.running_calls,
        open_cursor_count: engine.open_cursors().len(),
        features: engine
            .features()
            .as_map()
            .into_iter()
            .map(|(name, enabled)| (name.to_owned(), enabled))
            .collect(),
        host_programs: super::host::program_report(settings, engine.features().major()).await,
        version: crate::VERSION.to_owned(),
    })
}

fn hide_local_paths(report: &mut DoctorReport) {
    let hidden = crate::config::describe::MASKED;
    for line in &mut report.settings {
        if std::path::Path::new(&line.text).is_absolute() {
            hidden.clone_into(&mut line.text);
        }
    }
    let audit_path = report.audit_path.clone();
    if report.audit_path.is_some() {
        report.audit_path = Some(hidden.to_owned());
    }
    if let (Some(path), Some(warning)) = (audit_path, report.audit_warning.as_mut()) {
        *warning = warning.replace(&path, hidden);
    }
    for program in &mut report.host_programs {
        if program.path.is_some() {
            program.path = Some(hidden.to_owned());
        }
    }
    for problem in &mut report.problems {
        problem.hide_local_folders();
    }
}

pub fn doctor(call: Call, _args: NoArgs) -> BoxFuture<'static, Outcome> {
    Box::pin(async move {
        let context = call.context.clone();
        let mut report = doctor_report(
            &context.engine,
            context.audit.path(),
            context.audit.warning(),
            StoredNotices {
                problems: context.notices.problems_for(&call.principal),
                running_calls: context.notices.running_calls_of(&call.principal),
            },
        )
        .await?;
        if context.transport == crate::audit::Transport::Http {
            hide_local_paths(&mut report);
        }
        let text = render_doctor(&report);
        Ok(ToolOutput::structured(&report, text)?
            .with_facts(AuditFacts {
                operation: Some("doctor".to_owned()),
                ..AuditFacts::default()
            })
            .into())
    })
}

#[must_use]
pub fn render_doctor(report: &DoctorReport) -> String {
    let mut text = String::new();
    text.push_str(&format!("OwnPG {}\n", report.version));
    text.push_str(&format!("target: {} via {}\n", report.target, report.via));
    text.push_str(&format!("tls: {}\n", report.tls));
    if let Some(warning) = &report.tls_warning {
        text.push_str(&format!("warning: {warning}\n"));
    }
    text.push_str(&format!("server: PostgreSQL {}\n", report.server_version));
    if let Some(warning) = &report.server_warning {
        text.push_str(&format!("warning: {warning}\n"));
    }
    text.push_str(&format!(
        "role: {}{}\n",
        report.role,
        if report.role_attributes.is_empty() {
            String::new()
        } else {
            format!(" ({})", report.role_attributes.join(", "))
        }
    ));
    if let Some(warning) = &report.role_warning {
        text.push_str(&format!("warning: {warning}\n"));
    }
    text.push_str(&format!(
        "database: {}, schema: {}, search_path: {}{}\n",
        report.database,
        report.schema,
        report.search_path,
        if report.pooled { " (pooled)" } else { "" }
    ));
    text.push_str(&format!(
        "mode: {}, groups: {}\n",
        report.mode,
        if report.loaded_groups.is_empty() {
            "default only".to_owned()
        } else {
            report.loaded_groups.join(", ")
        }
    ));
    text.push_str(&format!("tools: {} loaded\n", report.tools.len()));
    for setting in &report.settings {
        text.push_str(&format!(
            "setting {} = {} (from {})\n",
            setting.name, setting.text, setting.origin
        ));
    }
    text.push_str(&format!(
        "settings on their default: {}; `ownpg config show` lists them\n",
        report.settings_on_default
    ));
    for attempt in &report.attempts {
        text.push_str(&format!(
            "attempt {} as {}: {}\n",
            attempt.target, attempt.user, attempt.outcome
        ));
    }
    match &report.audit_path {
        Some(path) => text.push_str(&format!("audit: {path}\n")),
        None => text.push_str("audit: off\n"),
    }
    if let Some(warning) = &report.audit_warning {
        text.push_str(&format!("warning: {warning}\n"));
    }
    if report.problems.is_empty() {
        text.push_str("problems: none\n");
    }
    for problem in &report.problems {
        text.push_str(&format!(
            "{}: {}\n",
            if problem.is_open {
                "open problem"
            } else {
                "earlier problem"
            },
            problem.line()
        ));
    }
    for running in &report.running_calls {
        text.push_str(&format!(
            "running since {}: {}\n",
            running.since, running.what
        ));
    }
    text.push_str(&format!("open cursors: {}\n", report.open_cursor_count));
    let features: Vec<String> = report
        .features
        .iter()
        .map(|(name, enabled)| format!("{name}={enabled}"))
        .collect();
    text.push_str(&format!("features: {}\n", features.join(", ")));
    for program in &report.host_programs {
        match (&program.path, &program.version) {
            (Some(path), Some(version)) => {
                let note = program
                    .note
                    .as_ref()
                    .map_or_else(String::new, |note| format!(", {note}"));
                text.push_str(&format!("{}: {path} ({version}{note})\n", program.name));
            }
            (Some(path), None) => {
                text.push_str(&format!(
                    "{}: {path} (the version could not be read)\n",
                    program.name
                ));
            }
            (None, _) => text.push_str(&format!("{}: not found\n", program.name)),
        }
    }
    text
}

pub fn routes() -> Result<Vec<Route>, Error> {
    Ok(vec![
        route::<NoArgs, HealthReport, _>(&tool_specs::PG_HEALTH, HEALTH_DESCRIPTION, health)?,
        route::<NoArgs, DoctorReport, _>(&tool_specs::PG_DOCTOR, DOCTOR_DESCRIPTION, doctor)?,
    ])
}

#[cfg(test)]
mod tests {
    use super::*;

    fn check(status: Status) -> Check {
        Check {
            name: "x".to_owned(),
            status,
            measured: String::new(),
            detail: String::new(),
        }
    }

    fn report(audit_warning: Option<String>) -> DoctorReport {
        DoctorReport {
            target: "127.0.0.1:5432".to_owned(),
            via: "tcp".to_owned(),
            tls: "not applicable (socket)".to_owned(),
            tls_warning: None,
            server_version: "18.6".to_owned(),
            server_warning: None,
            role: "app".to_owned(),
            role_attributes: Vec::new(),
            role_warning: None,
            database: "app".to_owned(),
            schema: "app".to_owned(),
            search_path: "app".to_owned(),
            pooled: false,
            mode: "read-only".to_owned(),
            loaded_groups: Vec::new(),
            tools: Vec::new(),
            settings: Vec::new(),
            settings_on_default: 0,
            attempts: Vec::new(),
            audit_path: Some("/tmp/audit.jsonl".to_owned()),
            audit_warning,
            problems: Vec::new(),
            running_calls: Vec::new(),
            open_cursor_count: 0,
            features: BTreeMap::new(),
            host_programs: Vec::new(),
            version: "0.1.0".to_owned(),
        }
    }

    #[test]
    fn the_guide_of_the_doctor_names_every_problem_code() {
        for kind in crate::notices::KINDS {
            assert!(DOCTOR_DESCRIPTION.contains(kind.code), "{}", kind.code);
        }
    }

    #[test]
    fn remote_callers_see_that_a_path_is_set_but_not_where_it_is() {
        let mut shown = report(None);
        shown.settings = vec![
            crate::config::describe::SettingLine {
                name: "config_file".to_owned(),
                text: "/home/alice/.config/ownpg/profiles.toml".to_owned(),
                origin: "preset".to_owned(),
            },
            crate::config::describe::SettingLine {
                name: "mode".to_owned(),
                text: "read-only".to_owned(),
                origin: "flag".to_owned(),
            },
        ];
        shown.host_programs = vec![super::super::host::HostProgram {
            name: "pg_dump".to_owned(),
            path: Some("/opt/pg/bin/pg_dump".to_owned()),
            version: Some("18.6".to_owned()),
            note: None,
        }];
        hide_local_paths(&mut shown);
        assert_eq!(shown.settings[0].text, "set");
        assert_eq!(shown.settings[1].text, "read-only");
        assert_eq!(shown.audit_path.as_deref(), Some("set"));
        assert_eq!(shown.host_programs[0].path.as_deref(), Some("set"));
        assert_eq!(shown.host_programs[0].version.as_deref(), Some("18.6"));
    }

    #[test]
    fn a_degraded_audit_log_is_reported_next_to_the_audit_path() {
        let healthy = render_doctor(&report(None));
        assert!(healthy.contains("audit: /tmp/audit.jsonl\n"), "{healthy}");
        assert!(!healthy.contains("warning:"), "{healthy}");
        let json = serde_json::to_value(report(None)).unwrap();
        assert!(json.get("audit_warning").is_none(), "{json}");

        let degraded = render_doctor(&report(Some(
            "the audit log is degraded: 2 entries could not be written".to_owned(),
        )));
        assert!(
            degraded.contains(
                "audit: /tmp/audit.jsonl\nwarning: the audit log is degraded: 2 entries could not be written\n"
            ),
            "{degraded}"
        );
    }

    #[test]
    fn a_role_that_sees_its_own_sessions_only_never_reads_ok() {
        let hidden = Some("the role sees its own sessions only");
        let seen = |status: Status| check(status).limited_to_what_is_seen(hidden);
        assert_eq!(seen(Status::Ok).status, Status::Unknown);
        assert!(seen(Status::Ok).detail.contains("own sessions only"));
        for status in [Status::Warning, Status::Critical] {
            let told = seen(status);
            assert_eq!(told.status, status, "what is seen is true");
            assert!(told.detail.contains("own sessions only"));
        }
        assert_eq!(
            check(Status::Ok).limited_to_what_is_seen(None),
            check(Status::Ok)
        );
        assert_eq!(
            worst(&[check(Status::Ok), check(Status::Unknown)]),
            Status::Unknown
        );
        assert_eq!(
            worst(&[check(Status::Warning), check(Status::Unknown)]),
            Status::Warning
        );
    }

    #[test]
    fn a_standby_is_judged_by_what_it_has_not_replayed() {
        for has_receiver in [true, false] {
            for unreplayed_bytes in [
                None,
                Some(0),
                Some(1),
                Some(WARN_WAL_BYTES),
                Some(CRITICAL_WAL_BYTES),
            ] {
                for replay_age_seconds in [0.0, 60.0, 300.0, 90_000.0] {
                    let facts = StandbyFacts {
                        has_receiver,
                        unreplayed_bytes,
                        replay_age_seconds,
                    };
                    let (status, measured, detail) = standby_state(facts);
                    let behind = unreplayed_bytes.unwrap_or(0);
                    if !has_receiver {
                        assert!(measured.contains("no WAL receiver"), "{facts:?}");
                        assert_ne!(status, Status::Ok, "{facts:?}");
                    } else if behind == 0 {
                        assert_eq!(status, Status::Ok, "an idle primary: {facts:?}");
                    } else if replay_age_seconds >= 300.0 || behind >= CRITICAL_WAL_BYTES {
                        assert_eq!(status, Status::Critical, "{facts:?}");
                    }
                    assert!(!detail.is_empty());
                }
            }
        }
    }

    #[test]
    fn the_overall_status_is_the_worst_check() {
        assert_eq!(worst(&[]), Status::Ok);
        assert_eq!(
            worst(&[check(Status::Ok), check(Status::Warning)]),
            Status::Warning
        );
        assert_eq!(
            worst(&[
                check(Status::Warning),
                check(Status::Critical),
                check(Status::Ok)
            ]),
            Status::Critical
        );
    }
}
