use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicI32, Ordering};
use std::time::Duration;

use futures_util::future::BoxFuture;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use super::added_reports;
use super::added_reports::index::IndexPlace;
use super::catalog;
use super::change::{self, AddedReport, WithChange};
use super::confirm::{Verdict, ask};
use super::ddl::{Toggle, parse_integer, scoped_name};
use super::listing::needs_version;
use super::read::facts_for;
use super::write::dry_run_reply;
use super::{AuditFacts, Call, Outcome, Route, ToolFailure, ToolOutput, route, text_rows};
use crate::audit::Decision;
use crate::error::{Error, Result};
use crate::render::{
    QualifiedName, identifier_list, quote_identifier, quote_literal, validate_identifier, verify,
};
use crate::shape::{ResultSet, UNTRUSTED_NOTICE};
use crate::tool_specs;

const VACUUM_DESCRIPTION: &str = "Run VACUUM on tables of the schema of the call (every table when none is named), with full, freeze, analyze, disable_page_skipping, skip_locked, index_cleanup, truncate, parallel workers, and a buffer usage limit, or run CHECKPOINT with operation checkpoint. operation repack (PostgreSQL 19 and later) rewrites one table without its dead space, in the order of index when one is named; concurrently keeps it readable and writable until a short swap at the end, and needs a primary key or an index as its replica identity. VACUUM runs outside any transaction under its own statement timeout and reports progress when the client sent a progress token. The answer names each table that skip_locked left out. full rewrites the table under an exclusive lock, so nobody reads or writes it until the end.";

const ANALYZE_DESCRIPTION: &str = "Run ANALYZE on tables of the schema of the call (every table when none is named), optionally on named columns of one table, with skip_locked and its own statement timeout. The answer names each table that skip_locked left out.";

const REINDEX_DESCRIPTION: &str = "Rebuild one index, every index of a table, or every index in the schema of the call with REINDEX, concurrently when asked (which runs outside any transaction), under its own statement timeout. When a concurrent run stops, the answer names each unfinished copy it left, with the call that drops it.";

const REFRESH_DESCRIPTION: &str = "Refresh a materialized view in the schema of the call, concurrently when a unique index allows it, under its own statement timeout. with_data: false empties it, and every query on it fails until the next refresh.";

const VACUUM_NEEDS_DESCRIPTION: &str = "Report which tables in the schema of the call need a vacuum or an analyze, using the autovacuum threshold formula (threshold + scale factor times live rows) with per-table reloptions applied, alongside dead and live row counts and the last vacuum and analyze times. On PostgreSQL 19 and later, autovacuum_score is the rank autovacuum gives the table: the highest is next. Sorted by dead rows, largest first, then name.";

const BACKEND_DESCRIPTION: &str = "Cancel the running statement of a backend with pg_cancel_backend, or terminate the backend with pg_terminate_backend. Termination drops that session's connection and needs confirm: true or the confirmation prompt. Both work through pg_signal_backend rules: the target must belong to the same role or the connected role must be a member of pg_signal_backend.";

fn default_statement_timeout() -> u64 {
    600
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Deserialize, Serialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum VacuumOperation {
    #[default]
    Vacuum,
    Repack,
    Checkpoint,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Deserialize, Serialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum IndexCleanup {
    #[default]
    Auto,
    On,
    Off,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct VacuumArgs {
    #[serde(default)]
    pub operation: VacuumOperation,
    #[serde(default)]
    #[schemars(
        description = "Tables to vacuum; empty means every table in the schema of the call. repack: exactly one."
    )]
    pub tables: Vec<String>,
    #[serde(default)]
    #[schemars(description = "repack: order the rows by this index.")]
    pub index: String,
    #[serde(default)]
    #[schemars(description = "repack: leave the table open to others.")]
    pub concurrently: bool,
    #[serde(default)]
    pub full: bool,
    #[serde(default)]
    pub freeze: bool,
    #[serde(default)]
    pub analyze: bool,
    #[serde(default)]
    pub disable_page_skipping: bool,
    #[serde(default)]
    pub skip_locked: bool,
    #[serde(default)]
    pub index_cleanup: IndexCleanup,
    #[serde(default)]
    pub truncate: Toggle,
    #[serde(default)]
    #[schemars(description = "Parallel workers as text; empty leaves the default.")]
    pub parallel: String,
    #[serde(default)]
    #[schemars(
        description = "BUFFER_USAGE_LIMIT such as 256MB (PostgreSQL 16 and later); empty leaves the default."
    )]
    pub buffer_usage_limit: String,
    #[serde(default = "default_statement_timeout")]
    #[schemars(description = "Statement timeout in seconds for this run (default 600).")]
    pub timeout_seconds: u64,
    #[serde(default)]
    pub dry_run: bool,
}

async fn scoped_tables(call: &Call) -> Result<Vec<QualifiedName>> {
    let scoped = call.settings().schema.value.clone();
    let rows = call
        .engine()
        .catalog_rows(
            "SELECT c.relname::text FROM pg_catalog.pg_class c JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace \
             WHERE n.nspname = $1 AND c.relkind IN ('r', 'm') ORDER BY c.relname",
            &[&scoped],
        )
        .await?;
    let mut buffer = Vec::new();
    for row in &rows {
        let name: String = catalog::read_column(row, 0)?;
        buffer.push(QualifiedName {
            schema: scoped.clone(),
            name,
        });
    }
    Ok(buffer)
}

async fn table_list(call: &Call, names: &[String]) -> Result<Vec<QualifiedName>> {
    if names.is_empty() {
        return scoped_tables(call).await;
    }
    names
        .iter()
        .map(|name| scoped_name(call, "tables", name))
        .collect()
}

#[derive(Debug, Clone)]
struct Job {
    sql: String,
    kinds: &'static [&'static str],
    dry_run: bool,
    timeout_seconds: u64,
    progress_sql: Option<&'static str>,
}

async fn skipped_tables(
    call: &Call,
    tables: &[QualifiedName],
    dry_run: bool,
) -> std::result::Result<Vec<String>, ToolFailure> {
    if dry_run {
        return Ok(Vec::new());
    }
    let has_maintain = call.engine().features().supports_maintain_privilege();
    let pairs: Vec<String> = tables
        .iter()
        .map(|table| {
            format!(
                "({}, {})",
                quote_literal(&table.schema),
                quote_literal(&table.name)
            )
        })
        .collect();
    let sql = format!(
        "SELECT pg_catalog.format('%I.%I', n.nspname, c.relname)::text FROM pg_catalog.pg_class c \
         JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace JOIN pg_catalog.pg_database d ON d.datname = pg_catalog.current_database() \
         WHERE (n.nspname::text, c.relname::text) IN ({}) AND NOT pg_catalog.pg_has_role(c.relowner, 'USAGE') \
         AND (c.relisshared OR NOT pg_catalog.pg_has_role(d.datdba, 'USAGE')){} ORDER BY 1",
        pairs.join(", "),
        if has_maintain {
            " AND NOT pg_catalog.has_table_privilege(c.oid, 'MAINTAIN')"
        } else {
            ""
        }
    );
    let rows = call.engine().catalog_rows(&sql, &[]).await?;
    let skipped = rows
        .iter()
        .map(|row| catalog::read_column::<String>(row, 0))
        .collect::<Result<Vec<String>>>()?;
    if skipped.is_empty() || skipped.len() < tables.len() {
        return Ok(skipped);
    }
    let role = change::connected_role(call).await;
    let names = skipped.join(", ");
    let grantee = quote_identifier(&role);
    let (required_privilege, statement) = if has_maintain {
        (
            format!("MAINTAIN on {names}"),
            format!("GRANT MAINTAIN ON TABLE {names} TO {grantee}"),
        )
    } else {
        (
            format!("ownership of {names}"),
            skipped
                .iter()
                .map(|name| format!("ALTER TABLE {name} OWNER TO {grantee}"))
                .collect::<Vec<_>>()
                .join("; "),
        )
    };
    Err(Error::PrivilegeMissing {
        role,
        privilege: required_privilege,
        statement,
    }
    .into())
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct TableMark {
    mark: Option<String>,
    is_named: bool,
}

type WorkMarks = BTreeMap<String, TableMark>;

#[derive(Debug, Clone, PartialEq, Eq)]
struct LockedTable {
    name: String,
    is_named: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum WorkMark {
    VacuumCount,
    AnalyzeCount,
    File,
}

impl WorkMark {
    const fn of_a_vacuum(is_full: bool) -> Self {
        if is_full {
            Self::File
        } else {
            Self::VacuumCount
        }
    }

    const fn sql(self) -> &'static str {
        match self {
            Self::VacuumCount => {
                "CASE WHEN pg_catalog.current_setting('track_counts')::boolean THEN pg_catalog.pg_stat_get_vacuum_count(c.oid) END"
            }
            Self::AnalyzeCount => {
                "CASE WHEN pg_catalog.current_setting('track_counts')::boolean THEN pg_catalog.pg_stat_get_analyze_count(c.oid) END"
            }
            Self::File => "c.relfilenode",
        }
    }
}

fn work_marks_sql(tables: &[QualifiedName], mark: WorkMark) -> String {
    let pairs: Vec<String> = tables
        .iter()
        .map(|table| {
            format!(
                "({}, {})",
                quote_literal(&table.schema),
                quote_literal(&table.name)
            )
        })
        .collect();
    format!(
        "WITH named AS (SELECT g.oid, g.relkind FROM pg_catalog.pg_class g JOIN pg_catalog.pg_namespace m ON m.oid = g.relnamespace \
             WHERE (m.nspname::text, g.relname::text) IN ({})), \
         parts AS (SELECT named.oid FROM named UNION SELECT t.relid::oid FROM named CROSS JOIN LATERAL pg_catalog.pg_partition_tree(named.oid::pg_catalog.regclass) t WHERE named.relkind = 'p') \
         SELECT pg_catalog.format('%I.%I', n.nspname, c.relname)::text, ({})::text, EXISTS (SELECT 1 FROM named WHERE named.oid = c.oid) FROM parts JOIN pg_catalog.pg_class c ON c.oid = parts.oid \
         JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace WHERE c.relkind IN ('r', 'm') ORDER BY 1",
        pairs.join(", "),
        mark.sql()
    )
}

async fn work_marks(call: &Call, sql: &str) -> Result<WorkMarks> {
    call.engine()
        .catalog_rows(sql, &[])
        .await?
        .iter()
        .map(|row| {
            let table_mark = TableMark {
                mark: catalog::read_column(row, 1)?,
                is_named: catalog::read_column(row, 2)?,
            };
            Ok((catalog::read_column(row, 0)?, table_mark))
        })
        .collect()
}

fn untouched(before: &WorkMarks, after: &WorkMarks) -> Vec<LockedTable> {
    before
        .iter()
        .filter(|(name, table_mark)| after.get(*name) == Some(*table_mark))
        .map(|(name, table_mark)| LockedTable {
            name: name.clone(),
            is_named: table_mark.is_named,
        })
        .collect()
}

struct LockWatch {
    sql: String,
    before: WorkMarks,
}

impl LockWatch {
    async fn start(
        call: &Call,
        tables: &[QualifiedName],
        mark: WorkMark,
        is_wanted: bool,
    ) -> Result<Option<Self>> {
        if !is_wanted {
            return Ok(None);
        }
        let sql = work_marks_sql(tables, mark);
        let before = work_marks(call, &sql).await?;
        Ok(Some(Self { sql, before }))
    }

    async fn locked(&self, call: &Call) -> Option<Vec<LockedTable>> {
        if self.before.values().any(|table| table.mark.is_none()) {
            return None;
        }
        let tries = if call.engine().features().major() < 15 {
            MARK_TRIES
        } else {
            1
        };
        let mut locked = Vec::new();
        for attempt in 0..tries {
            if attempt > 0 {
                tokio::time::sleep(MARK_WAIT).await;
            }
            locked = untouched(&self.before, &work_marks(call, &self.sql).await.ok()?);
            if locked.is_empty() {
                break;
            }
        }
        Some(locked)
    }
}

const MARK_TRIES: u32 = 10;
const MARK_WAIT: Duration = Duration::from_millis(200);

fn call_for_the_locked(call: &Call, tool: &str, locked: &[String]) -> Option<change::TypedCall> {
    let mut arguments = call.arguments.clone();
    arguments.remove(super::run_once::ARGUMENT);
    arguments.insert("tables".to_owned(), serde_json::json!(locked));
    change::next_call(
        call,
        tool,
        serde_json::Value::Object(arguments),
        "does the same for the tables that were locked",
    )
}

struct TableWork<'a> {
    tool: &'static str,
    verb: &'static str,
    table_count: usize,
    without_a_right: &'a [String],
    lock_watch: Option<LockWatch>,
}

async fn add_tables_report(call: &Call, outcome: Outcome, work: TableWork<'_>) -> Outcome {
    if !change::is_done(&outcome) {
        return outcome;
    }
    let locked = match &work.lock_watch {
        Some(watch) => watch.locked(call).await.map(|locked| {
            locked
                .into_iter()
                .filter(|table| !work.without_a_right.contains(&table.name))
                .collect::<Vec<_>>()
        }),
        None => Some(Vec::new()),
    };
    let locked_count = locked
        .iter()
        .flatten()
        .filter(|table| table.is_named)
        .count();
    let done_count = work
        .table_count
        .saturating_sub(work.without_a_right.len())
        .saturating_sub(locked_count);
    let what = format!("{} {done_count} table(s)", work.verb);
    let mut added_report = added_reports::rows::upkeep(call, work.tool, what);
    if !work.without_a_right.is_empty() {
        added_report = added_report.note(format!(
            "PostgreSQL skipped {}, because this role neither owns them nor may maintain them",
            work.without_a_right.join(", ")
        ));
    }
    added_report = match locked {
        None => added_report.note(
            "`skip_locked` leaves out each table that another session has locked, and `track_counts` is off, so OwnPG cannot tell which ones were left out",
        ),
        Some(locked) if locked.is_empty() => added_report,
        Some(locked) => {
            let names: Vec<String> = locked.into_iter().map(|table| table.name).collect();
            added_report
                .note(format!(
                    "PostgreSQL skipped {}, because another session held a lock there; pg_locks shows who",
                    names.join(", ")
                ))
                .next(call_for_the_locked(call, work.tool, &names))
        }
    };
    change::add_report(call, outcome, "", added_report).await
}

async fn add_upkeep_report(call: &Call, outcome: Outcome, tool: &str, what: String) -> Outcome {
    if !change::is_done(&outcome) {
        return outcome;
    }
    let added_report = added_reports::rows::upkeep(call, tool, what);
    change::add_report(call, outcome, "", added_report).await
}

async fn run_maintenance(call: &Call, job: Job) -> Outcome {
    let Job {
        sql,
        kinds,
        dry_run,
        timeout_seconds,
        progress_sql,
    } = job;
    let classification = verify(&sql, kinds)?;
    let guard = crate::tools::masking::guard(call, &sql, None)
        .await
        .map_err(|error| ToolFailure::from(error).with_facts(facts_for(&classification)))?;
    if dry_run {
        return dry_run_reply(&sql, &classification);
    }
    let mut facts = facts_for(&classification);
    facts.decision = Some(Decision::Allowed);
    let timeout = Duration::from_secs(timeout_seconds.clamp(1, 86_400));
    let engine = call.engine().clone();
    let principal = call.principal.clone();
    let caps = call.caps(0);
    let statement = sql.clone();
    let outside = classification.runs_outside_transaction
        || REPACK_KINDS.contains(&classification.kind.as_str());
    let backend_pid = Arc::new(AtomicI32::new(0));
    let pid_report = Arc::clone(&backend_pid);
    let work = async move {
        engine
            .run_write_reporting_pid(
                &statement,
                caps,
                &principal,
                None,
                outside,
                Some(timeout),
                Some(&pid_report),
            )
            .await
    };
    let statement = match (call.progress.clone(), progress_sql) {
        (Some(progress), Some(progress_sql)) => {
            progress.report(0.0, None, "starting".to_owned()).await;
            let mut work = std::pin::pin!(work);
            let mut ticks = 0f64;
            let outcome = loop {
                let poll = tokio::time::sleep(Duration::from_secs(1));
                tokio::select! {
                    outcome = &mut work => break outcome,
                    () = poll => {
                        ticks += 1.0;
                        let pid = backend_pid.load(Ordering::Relaxed);
                        let rows = if pid == 0 {
                            Vec::new()
                        } else {
                            call.engine().progress_rows(progress_sql, &[&pid]).await.unwrap_or_default()
                        };
                        let message = rows.first().map_or_else(
                            || "running".to_owned(),
                            |row| row.try_get::<_, String>(0).unwrap_or_else(|_| "running".to_owned()),
                        );
                        let done = rows.first().and_then(|row| row.try_get::<_, f64>(1).ok());
                        let total_bytes = rows.first().and_then(|row| row.try_get::<_, f64>(2).ok());
                        match (done, total_bytes) {
                            (Some(done), Some(total_bytes)) if total_bytes > 0.0 => {
                                progress.report(done, Some(total_bytes), message).await;
                            }
                            _ => progress.report(ticks, None, message).await,
                        }
                    }
                }
            };
            call.engine().drop_progress_lane().await;
            outcome
        }
        _ => work.await,
    };
    let statement = statement
        .map_err(|error| ToolFailure::from(guard.shown(error)).with_facts(facts.clone()))?;
    let facts = facts.with_result(&statement);
    let text = statement.render_text();
    Ok(ToolOutput::structured(&statement, text)?
        .with_facts(facts)
        .into())
}

const VACUUM_PROGRESS_SQL: &str = "SELECT phase::text || ' ' || relid::regclass::text, heap_blks_scanned::float8, heap_blks_total::float8 \
                                   FROM pg_catalog.pg_stat_progress_vacuum WHERE pid = $1";

const REWRITE_PROGRESS_SQL: &str = "SELECT phase::text || ' ' || relid::regclass::text, heap_blks_scanned::float8, heap_blks_total::float8 \
                                    FROM pg_catalog.pg_stat_progress_cluster WHERE pid = $1";

const REPACK_KINDS: [&str; 1] = ["ClusterStmt"];

async fn repack(call: &Call, args: &VacuumArgs) -> Outcome {
    needs_version(call, "operation", "repack", 19)?;
    let has_vacuum_options = args.full
        || args.freeze
        || args.disable_page_skipping
        || args.skip_locked
        || args.index_cleanup != IndexCleanup::Auto
        || args.truncate.as_bool().is_some()
        || !args.parallel.trim().is_empty()
        || !args.buffer_usage_limit.trim().is_empty();
    if has_vacuum_options {
        return Err(Error::ArgumentInvalid {
            argument: "operation".to_owned(),
            detail: "repack takes one table, index, concurrently, and analyze; the other options belong to vacuum".to_owned(),
        }
        .into());
    }
    let [table] = args.tables.as_slice() else {
        return Err(Error::ArgumentInvalid {
            argument: "tables".to_owned(),
            detail: "repack takes exactly one table".to_owned(),
        }
        .into());
    };
    let table = scoped_name(call, "tables", table)?;
    skipped_tables(call, std::slice::from_ref(&table), args.dry_run).await?;
    let options: Vec<&str> = [
        (args.analyze, "ANALYZE"),
        (args.concurrently, "CONCURRENTLY"),
    ]
    .into_iter()
    .filter_map(|(is_chosen, option)| is_chosen.then_some(option))
    .collect();
    let option_sql = if options.is_empty() {
        String::new()
    } else {
        format!(" ({})", options.join(", "))
    };
    let index = args.index.trim();
    let order_sql = if index.is_empty() {
        String::new()
    } else {
        validate_identifier("index", index)?;
        format!(" USING INDEX {}", quote_identifier(index))
    };
    let outcome = run_maintenance(
        call,
        Job {
            sql: format!("REPACK{option_sql} {}{order_sql}", table.sql()),
            kinds: &REPACK_KINDS,
            dry_run: args.dry_run,
            timeout_seconds: args.timeout_seconds,
            progress_sql: Some(REWRITE_PROGRESS_SQL),
        },
    )
    .await;
    add_upkeep_report(
        call,
        outcome,
        "pg_vacuum",
        format!("rewrote `{}` without its dead space", table.display()),
    )
    .await
}

pub fn vacuum(call: Call, args: VacuumArgs) -> BoxFuture<'static, Outcome> {
    Box::pin(async move {
        if args.operation == VacuumOperation::Checkpoint {
            let outcome = run_maintenance(
                &call,
                Job {
                    sql: "CHECKPOINT".to_owned(),
                    kinds: &["CheckPointStmt"],
                    dry_run: args.dry_run,
                    timeout_seconds: args.timeout_seconds,
                    progress_sql: None,
                },
            )
            .await;
            let what = "wrote every changed page to disk".to_owned();
            return add_upkeep_report(&call, outcome, "checkpoint", what).await;
        }
        if args.operation == VacuumOperation::Repack {
            return repack(&call, &args).await;
        }
        let tables = table_list(&call, &args.tables).await?;
        if tables.is_empty() {
            return Err(Error::ArgumentInvalid {
                argument: "tables".to_owned(),
                detail: "the schema of the call holds no table to vacuum".to_owned(),
            }
            .into());
        }
        let skipped = skipped_tables(&call, &tables, args.dry_run).await?;
        let mut options = Vec::new();
        if args.full {
            options.push("FULL".to_owned());
        }
        if args.freeze {
            options.push("FREEZE".to_owned());
        }
        if args.analyze {
            options.push("ANALYZE".to_owned());
        }
        if args.disable_page_skipping {
            options.push("DISABLE_PAGE_SKIPPING".to_owned());
        }
        if args.skip_locked {
            options.push("SKIP_LOCKED".to_owned());
        }
        match args.index_cleanup {
            IndexCleanup::Auto => {}
            IndexCleanup::On => options.push("INDEX_CLEANUP ON".to_owned()),
            IndexCleanup::Off => options.push("INDEX_CLEANUP OFF".to_owned()),
        }
        if let Some(truncate) = args.truncate.as_bool() {
            options.push(format!("TRUNCATE {}", if truncate { "ON" } else { "OFF" }));
        }
        if let Some(workers) = parse_integer("parallel", &args.parallel)? {
            options.push(format!("PARALLEL {}", workers.clamp(0, 1_024)));
        }
        if !args.buffer_usage_limit.trim().is_empty() {
            if !call.engine().features().supports_stat_io() {
                return Err(Error::ArgumentInvalid {
                    argument: "buffer_usage_limit".to_owned(),
                    detail: "BUFFER_USAGE_LIMIT needs PostgreSQL 16 or later".to_owned(),
                }
                .into());
            }
            let limit = args.buffer_usage_limit.trim();
            if !limit
                .chars()
                .all(|character| character.is_ascii_alphanumeric() || character == ' ')
            {
                return Err(Error::ArgumentInvalid {
                    argument: "buffer_usage_limit".to_owned(),
                    detail: "use a size such as 256MB or 0".to_owned(),
                }
                .into());
            }
            options.push(format!("BUFFER_USAGE_LIMIT '{limit}'"));
        }
        let names: Vec<String> = tables.iter().map(QualifiedName::sql).collect();
        let sql = if options.is_empty() {
            format!("VACUUM {}", names.join(", "))
        } else {
            format!("VACUUM ({}) {}", options.join(", "), names.join(", "))
        };
        let mark = WorkMark::of_a_vacuum(args.full);
        let is_watched = args.skip_locked && !args.dry_run;
        let lock_watch = LockWatch::start(&call, &tables, mark, is_watched).await?;
        let outcome = run_maintenance(
            &call,
            Job {
                sql,
                kinds: &["VacuumStmt"],
                dry_run: args.dry_run,
                timeout_seconds: args.timeout_seconds,
                progress_sql: Some(if args.full {
                    REWRITE_PROGRESS_SQL
                } else {
                    VACUUM_PROGRESS_SQL
                }),
            },
        )
        .await;
        let work = TableWork {
            tool: "pg_vacuum",
            verb: "vacuumed",
            table_count: tables.len(),
            without_a_right: &skipped,
            lock_watch,
        };
        add_tables_report(&call, outcome, work).await
    })
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct AnalyzeArgs {
    #[serde(default)]
    #[schemars(
        description = "Tables to analyze; empty means every table in the schema of the call."
    )]
    pub tables: Vec<String>,
    #[serde(default)]
    #[schemars(description = "Columns to analyze, for a single table.")]
    pub columns: Vec<String>,
    #[serde(default)]
    pub skip_locked: bool,
    #[serde(default = "default_statement_timeout")]
    #[schemars(description = "Statement timeout in seconds for this run (default 600).")]
    pub timeout_seconds: u64,
    #[serde(default)]
    pub dry_run: bool,
}

pub fn analyze(call: Call, args: AnalyzeArgs) -> BoxFuture<'static, Outcome> {
    Box::pin(async move {
        let tables = table_list(&call, &args.tables).await?;
        if tables.is_empty() {
            return Err(Error::ArgumentInvalid {
                argument: "tables".to_owned(),
                detail: "the schema of the call holds no table to analyze".to_owned(),
            }
            .into());
        }
        if !args.columns.is_empty() && tables.len() != 1 {
            return Err(Error::ArgumentInvalid {
                argument: "columns".to_owned(),
                detail: "columns apply to exactly one table".to_owned(),
            }
            .into());
        }
        let skipped = skipped_tables(&call, &tables, args.dry_run).await?;
        let mut names: Vec<String> = tables.iter().map(QualifiedName::sql).collect();
        if !args.columns.is_empty()
            && let Some(first) = names.first_mut()
        {
            first.push_str(&format!(
                " ({})",
                identifier_list("columns", &args.columns)?
            ));
        }
        let options = if args.skip_locked {
            " (SKIP_LOCKED)"
        } else {
            ""
        };
        let sql = format!("ANALYZE{options} {}", names.join(", "));
        let is_watched = args.skip_locked && !args.dry_run;
        let lock_watch =
            LockWatch::start(&call, &tables, WorkMark::AnalyzeCount, is_watched).await?;
        let outcome = run_maintenance(
            &call,
            Job {
                sql,
                kinds: &["VacuumStmt"],
                dry_run: args.dry_run,
                timeout_seconds: args.timeout_seconds,
                progress_sql: None,
            },
        )
        .await;
        let work = TableWork {
            tool: "pg_analyze",
            verb: "collected the planner statistics of",
            table_count: tables.len(),
            without_a_right: &skipped,
            lock_watch,
        };
        add_tables_report(&call, outcome, work).await
    })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Deserialize, Serialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ReindexScope {
    #[default]
    Index,
    Table,
    Schema,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ReindexArgs {
    #[serde(default)]
    pub target: ReindexScope,
    #[serde(default)]
    #[schemars(description = "Index or table name; empty for the schema of the call.")]
    pub name: String,
    #[serde(default)]
    pub concurrently: bool,
    #[serde(default = "default_statement_timeout")]
    #[schemars(description = "Statement timeout in seconds for this run (default 600).")]
    pub timeout_seconds: u64,
    #[serde(default)]
    pub dry_run: bool,
}

pub fn reindex(call: Call, args: ReindexArgs) -> BoxFuture<'static, Outcome> {
    Box::pin(async move {
        let concurrently = if args.concurrently {
            " CONCURRENTLY"
        } else {
            ""
        };
        let schema = call.settings().schema.value.clone();
        let name = match args.target {
            ReindexScope::Schema => None,
            _ => Some(scoped_name(&call, "name", &args.name)?),
        };
        let (word, target, place) = match (args.target, &name) {
            (ReindexScope::Index, Some(index)) => {
                ("INDEX", index.sql(), IndexPlace::BesideIndex(index))
            }
            (_, Some(table)) => ("TABLE", table.sql(), IndexPlace::Table(table)),
            (_, None) => (
                "SCHEMA",
                quote_identifier(&schema),
                IndexPlace::Schema(&schema),
            ),
        };
        let sql = format!("REINDEX {word}{concurrently} {target}");
        let can_leave_a_copy = args.concurrently && !args.dry_run;
        let known_indexes = if can_leave_a_copy {
            added_reports::index::invalid_indexes(&call, place).await
        } else {
            Vec::new()
        };
        let outcome = run_maintenance(
            &call,
            Job {
                sql,
                kinds: &["ReindexStmt"],
                dry_run: args.dry_run,
                timeout_seconds: args.timeout_seconds,
                progress_sql: None,
            },
        )
        .await;
        if can_leave_a_copy && let Err(failure) = outcome {
            let index = name.as_ref().filter(|_| args.target == ReindexScope::Index);
            return Err(added_reports::index::with_left_indexes(
                &call,
                failure,
                place,
                index,
                &known_indexes,
            )
            .await);
        }
        add_upkeep_report(
            &call,
            outcome,
            "pg_reindex",
            "built the indexes anew".to_owned(),
        )
        .await
    })
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct RefreshArgs {
    #[schemars(description = "The materialized view, optionally schema-qualified.")]
    pub view: String,
    #[serde(default)]
    pub concurrently: bool,
    #[serde(default = "default_with_data")]
    pub with_data: bool,
    #[serde(default = "default_statement_timeout")]
    #[schemars(description = "Statement timeout in seconds for this run (default 600).")]
    pub timeout_seconds: u64,
    #[serde(default)]
    pub dry_run: bool,
}

const fn default_with_data() -> bool {
    true
}

pub fn refresh(call: Call, args: RefreshArgs) -> BoxFuture<'static, Outcome> {
    Box::pin(async move {
        let view = scoped_name(&call, "view", &args.view)?;
        let sql = format!(
            "REFRESH MATERIALIZED VIEW{} {}{}",
            if args.concurrently {
                " CONCURRENTLY"
            } else {
                ""
            },
            view.sql(),
            if args.with_data {
                " WITH DATA"
            } else {
                " WITH NO DATA"
            }
        );
        let outcome = run_maintenance(
            &call,
            Job {
                sql,
                kinds: &["RefreshMatViewStmt"],
                dry_run: args.dry_run,
                timeout_seconds: args.timeout_seconds,
                progress_sql: None,
            },
        )
        .await;
        if args.with_data || !change::is_done(&outcome) {
            let what = format!("filled `{}` with the rows of now", view.name);
            return add_upkeep_report(&call, outcome, "pg_refresh", what).await;
        }
        let what = format!("emptied `{}`, because `with_data` was false", view.name);
        let fill_call = added_reports::index::fill_call(&call, &view, "");
        let mut emptied = added_reports::rows::upkeep(&call, "pg_refresh", what)
            .note(format!(
                "`{}` {}",
                view.name,
                added_reports::index::NOT_FILLED
            ))
            .next(fill_call.clone());
        emptied.undo = change::undo_with(
            fill_call,
            "fill it again; it gets the rows its query gives now, not the old ones",
        );
        change::add_report(&call, outcome, "", emptied).await
    })
}

#[derive(Debug, Clone, PartialEq, Serialize, JsonSchema)]
pub struct VacuumNeed {
    pub table: String,
    pub live_rows: i64,
    pub dead_rows: i64,
    pub modified_since_analyze: i64,
    pub vacuum_threshold: i64,
    pub analyze_threshold: i64,
    pub inserted_since_vacuum: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub insert_threshold: Option<i64>,
    pub transaction_id_age: i64,
    pub needs_vacuum: bool,
    pub needs_analyze: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub autovacuum_score: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_vacuum: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_autovacuum: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_analyze: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_autoanalyze: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, JsonSchema)]
pub struct VacuumNeeds {
    pub rows: Vec<VacuumNeed>,
    pub row_count: usize,
    pub truncated: bool,
    pub order: &'static str,
    pub notice: &'static str,
}

fn reloption(name: &str, fallback: &str) -> String {
    format!(
        "COALESCE((SELECT option_value::float8 FROM pg_catalog.pg_options_to_table(c.reloptions) WHERE option_name = '{name}'), {fallback})"
    )
}

const VACUUM_NEEDS_CAP: usize = 1_000;

fn vacuum_needs_sql(features: crate::engine::Features) -> String {
    let unfrozen = if features.server_version_num >= 180_000 {
        "CASE WHEN c.relpages > 0 THEN GREATEST(1 - c.relallfrozen::float8 / c.relpages, 0) ELSE 1 END"
    } else {
        "1"
    };
    let (score, scores) = if features.supports_autovacuum_scores() {
        (
            "sc.score",
            "LEFT JOIN pg_catalog.pg_stat_autovacuum_scores sc ON sc.relid = l.oid ",
        )
    } else {
        ("NULL::float8", "")
    };
    format!(
        "WITH settings AS ( \
SELECT current_setting('autovacuum_vacuum_threshold')::float8 AS vt, current_setting('autovacuum_vacuum_scale_factor')::float8 AS vs, \
current_setting('autovacuum_analyze_threshold')::float8 AS at, current_setting('autovacuum_analyze_scale_factor')::float8 AS ascale, \
current_setting('autovacuum_vacuum_max_threshold', true)::float8 AS mt, \
current_setting('autovacuum_vacuum_insert_threshold', true)::float8 AS it, current_setting('autovacuum_vacuum_insert_scale_factor', true)::float8 AS iscale, \
current_setting('autovacuum_freeze_max_age')::float8 AS fma \
), tables AS ( \
SELECT c.oid, c.relname::text AS name, c.reltuples::float8 AS reltuples, {unfrozen} AS unfrozen, pg_catalog.age(c.relfrozenxid)::int8 AS xid_age, \
{vt} AS vt, {vs} AS vs, {at} AS at, {ascale} AS ascale, {mt} AS mt, {it} AS it, {iscale} AS iscale, {fma} AS fma \
FROM pg_catalog.pg_class c JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace CROSS JOIN settings s \
WHERE n.nspname = $1 AND c.relkind IN ('r', 'm') \
), limits AS ( \
SELECT t.*, \
CASE WHEN t.mt IS NULL OR t.mt < 0 THEN t.vt + t.vs * GREATEST(t.reltuples, 0) ELSE LEAST(t.mt, t.vt + t.vs * GREATEST(t.reltuples, 0)) END AS vacuum_limit, \
t.at + t.ascale * GREATEST(t.reltuples, 0) AS analyze_limit, \
CASE WHEN t.it IS NULL OR t.it < 0 THEN NULL ELSE t.it + COALESCE(t.iscale, 0) * GREATEST(t.reltuples, 0) * t.unfrozen END AS insert_limit \
FROM tables t \
) \
SELECT l.name, COALESCE(st.n_live_tup, 0)::int8, COALESCE(st.n_dead_tup, 0)::int8, COALESCE(st.n_mod_since_analyze, 0)::int8, \
l.vacuum_limit::int8, l.analyze_limit::int8, \
COALESCE(st.n_dead_tup, 0) > l.vacuum_limit OR COALESCE(st.n_ins_since_vacuum, 0) > l.insert_limit IS TRUE OR l.xid_age > l.fma, \
COALESCE(st.n_mod_since_analyze, 0) > l.analyze_limit, \
st.last_vacuum::text, st.last_autovacuum::text, st.last_analyze::text, st.last_autoanalyze::text, \
COALESCE(st.n_ins_since_vacuum, 0)::int8, l.insert_limit::int8, l.xid_age, {score} \
FROM limits l LEFT JOIN pg_catalog.pg_stat_user_tables st ON st.relid = l.oid \
{scores}ORDER BY COALESCE(st.n_dead_tup, 0) DESC, l.name LIMIT {limit}",
        limit = VACUUM_NEEDS_CAP + 1,
        vt = reloption("autovacuum_vacuum_threshold", "s.vt"),
        vs = reloption("autovacuum_vacuum_scale_factor", "s.vs"),
        at = reloption("autovacuum_analyze_threshold", "s.at"),
        ascale = reloption("autovacuum_analyze_scale_factor", "s.ascale"),
        mt = reloption("autovacuum_vacuum_max_threshold", "s.mt"),
        it = reloption("autovacuum_vacuum_insert_threshold", "s.it"),
        iscale = reloption("autovacuum_vacuum_insert_scale_factor", "s.iscale"),
        fma = reloption("autovacuum_freeze_max_age", "s.fma"),
    )
}

pub fn vacuum_needs(call: Call, _args: super::health::NoArgs) -> BoxFuture<'static, Outcome> {
    Box::pin(async move {
        let scoped = call.settings().schema.value.clone();
        let rows = call
            .engine()
            .catalog_rows(&vacuum_needs_sql(call.engine().features()), &[&scoped])
            .await?;
        let truncated = rows.len() > VACUUM_NEEDS_CAP;
        let mut missing_fields = Vec::new();
        for row in rows.iter().take(VACUUM_NEEDS_CAP) {
            missing_fields.push(VacuumNeed {
                table: catalog::read_column(row, 0)?,
                live_rows: catalog::read_column(row, 1)?,
                dead_rows: catalog::read_column(row, 2)?,
                modified_since_analyze: catalog::read_column(row, 3)?,
                vacuum_threshold: catalog::read_column(row, 4)?,
                analyze_threshold: catalog::read_column(row, 5)?,
                needs_vacuum: catalog::read_column(row, 6)?,
                needs_analyze: catalog::read_column(row, 7)?,
                last_vacuum: catalog::read_column(row, 8)?,
                last_autovacuum: catalog::read_column(row, 9)?,
                last_analyze: catalog::read_column(row, 10)?,
                last_autoanalyze: catalog::read_column(row, 11)?,
                inserted_since_vacuum: catalog::read_column(row, 12)?,
                insert_threshold: catalog::read_column(row, 13)?,
                transaction_id_age: catalog::read_column(row, 14)?,
                autovacuum_score: catalog::read_column(row, 15)?,
            });
        }
        let text = text_rows(
            &[
                ("table", "text"),
                ("live_rows", "int8"),
                ("dead_rows", "int8"),
                ("vacuum_threshold", "int8"),
                ("needs_vacuum", "bool"),
                ("needs_analyze", "bool"),
                ("last_autovacuum", "text"),
            ],
            missing_fields
                .iter()
                .map(|need| {
                    vec![
                        Some(need.table.clone()),
                        Some(need.live_rows.to_string()),
                        Some(need.dead_rows.to_string()),
                        Some(need.vacuum_threshold.to_string()),
                        Some(need.needs_vacuum.to_string()),
                        Some(need.needs_analyze.to_string()),
                        need.last_autovacuum.clone(),
                    ]
                })
                .collect(),
            None,
            None,
        );
        let needs = VacuumNeeds {
            row_count: missing_fields.len(),
            truncated,
            rows: missing_fields,
            order: "dead_rows desc, table",
            notice: UNTRUSTED_NOTICE,
        };
        Ok(ToolOutput::structured(&needs, text)?
            .with_facts(AuditFacts {
                operation: Some("vacuum_needs".to_owned()),
                row_count: Some(needs.row_count as u64),
                ..AuditFacts::default()
            })
            .into())
    })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum BackendOperation {
    Cancel,
    Terminate,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct BackendArgs {
    pub operation: BackendOperation,
    #[schemars(description = "The backend process id from pg_activity.")]
    pub pid: i32,
    #[serde(default)]
    pub dry_run: bool,
    #[serde(default)]
    pub confirm: bool,
}

async fn idle_state(call: &Call, pid: i32) -> Option<String> {
    let sql = format!(
        "SELECT state FROM pg_catalog.pg_stat_activity WHERE pid = {pid} AND state LIKE 'idle%'"
    );
    change::fetch_text(call, &sql, "").await.ok().flatten()
}

fn nothing_to_cancel(call: &Call, pid: i32, state: &str) -> AddedReport {
    let holds_a_transaction = state != "idle";
    let kept = if holds_a_transaction {
        "; its open transaction and the locks of it stay"
    } else {
        ""
    };
    AddedReport::new(
        format!("the backend {pid} runs no statement now, so there was nothing to cancel{kept}"),
        change::known_check(false, format!("the state of the backend is `{state}`")),
        change::no_undo("nothing changed, so there is nothing to undo"),
    )
    .next(
        change::next_call(
            call,
            tool_specs::PG_BACKEND.name,
            serde_json::json!({"operation": "terminate", "pid": pid}),
            "ends the session, which rolls its transaction back and frees its locks",
        )
        .filter(|_| holds_a_transaction),
    )
}

pub fn backend(call: Call, args: BackendArgs) -> BoxFuture<'static, Outcome> {
    Box::pin(async move {
        if args.pid <= 0 {
            return Err(Error::ArgumentInvalid {
                argument: "pid".to_owned(),
                detail: "a positive backend pid is required".to_owned(),
            }
            .into());
        }
        let function = match args.operation {
            BackendOperation::Cancel => "pg_cancel_backend",
            BackendOperation::Terminate => "pg_terminate_backend",
        };
        let sql = format!("SELECT pg_catalog.{function}({}) AS signalled", args.pid);
        let mut classification = verify(&sql, &["SelectStmt"])?;
        classification.refusals.clear();
        if args.operation == BackendOperation::Terminate
            && classification.destructive_reason.is_none()
        {
            classification.destructive_reason = Some(format!(
                "terminating backend {} drops its session",
                args.pid
            ));
        }
        if args.dry_run {
            return dry_run_reply(&sql, &classification);
        }
        let decision = match call.context.gate.check(
            &call,
            "pg_backend",
            &classification,
            args.confirm,
            true,
        )? {
            Verdict::Proceed(decision) => decision,
            Verdict::Ask(result) => return Ok(ask(*result)),
        };
        let mut facts = facts_for(&classification);
        facts.decision = Some(decision);
        let is_end = args.operation == BackendOperation::Terminate;
        let idle = if is_end {
            None
        } else {
            idle_state(&call, args.pid).await
        };
        let rows: ResultSet = call
            .engine()
            .run_write(&sql, call.caps(1), &call.principal, None, false)
            .await
            .map_err(|error| ToolFailure::from(error).with_facts(facts.clone()))?;
        let facts = facts.with_result(&rows);
        let text = rows.render_text();
        let was_reached = change::first_cell_text(&rows).as_deref() == Some("t")
            || change::first_cell_text(&rows).as_deref() == Some("true");
        let outcome = Ok(ToolOutput::structured(&rows, text)?
            .with_facts(facts)
            .into());
        if let Some(state) = idle.filter(|_| was_reached) {
            let added_report = nothing_to_cancel(&call, args.pid, &state);
            return change::add_report(&call, outcome, "", added_report).await;
        }
        let added_report = AddedReport::new(
            format!(
                "asked PostgreSQL to {} the backend {}",
                if is_end { "end" } else { "stop the statement of" },
                args.pid
            ),
            change::known_check(
                was_reached,
                if was_reached {
                    "PostgreSQL sent the signal"
                } else {
                    "PostgreSQL knows no backend with that pid"
                },
            ),
            change::no_undo(if is_end {
                "the session is gone and its open transaction was rolled back; its client connects again"
            } else {
                "the statement was rolled back; its client can send it again"
            }),
        )
        .next(change::next_call(
            &call,
            tool_specs::PG_ACTIVITY.name,
            serde_json::json!({}),
            "see whether it is gone",
        ));
        change::add_report(&call, outcome, "", added_report).await
    })
}

pub fn routes() -> Result<Vec<Route>> {
    Ok(vec![
        route::<VacuumArgs, WithChange<crate::tools::write::StatementOutput>, _>(
            &tool_specs::PG_VACUUM,
            VACUUM_DESCRIPTION,
            vacuum,
        )?,
        route::<AnalyzeArgs, WithChange<crate::tools::write::StatementOutput>, _>(
            &tool_specs::PG_ANALYZE,
            ANALYZE_DESCRIPTION,
            analyze,
        )?,
        route::<ReindexArgs, WithChange<crate::tools::write::StatementOutput>, _>(
            &tool_specs::PG_REINDEX,
            REINDEX_DESCRIPTION,
            reindex,
        )?,
        route::<RefreshArgs, WithChange<crate::tools::write::StatementOutput>, _>(
            &tool_specs::PG_REFRESH,
            REFRESH_DESCRIPTION,
            refresh,
        )?,
        route::<super::health::NoArgs, VacuumNeeds, _>(
            &tool_specs::PG_VACUUM_NEEDS,
            VACUUM_NEEDS_DESCRIPTION,
            vacuum_needs,
        )?,
        route::<BackendArgs, WithChange<crate::tools::write::StatementOutput>, _>(
            &tool_specs::PG_BACKEND,
            BACKEND_DESCRIPTION,
            backend,
        )?,
    ])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_table_whose_mark_did_not_move_was_left_out() {
        let marks = |pairs: &[(&str, &str, bool)]| -> WorkMarks {
            pairs
                .iter()
                .map(|(name, mark, is_named)| {
                    let table_mark = TableMark {
                        mark: Some((*mark).to_owned()),
                        is_named: *is_named,
                    };
                    ((*name).to_owned(), table_mark)
                })
                .collect()
        };
        let before = marks(&[
            ("app.a", "1", true),
            ("app.b", "4", true),
            ("app.p_1", "0", false),
            ("app.gone", "0", true),
        ]);
        let after = marks(&[
            ("app.a", "2", true),
            ("app.b", "4", true),
            ("app.p_1", "0", false),
        ]);
        let locked = |name: &str, is_named: bool| LockedTable {
            name: name.to_owned(),
            is_named,
        };
        assert_eq!(
            untouched(&before, &after),
            [locked("app.b", true), locked("app.p_1", false)]
        );
    }

    #[test]
    fn the_marks_are_read_with_one_read_only_statement() {
        let table = QualifiedName {
            schema: "app".to_owned(),
            name: "it's".to_owned(),
        };
        for mark in [
            WorkMark::of_a_vacuum(false),
            WorkMark::of_a_vacuum(true),
            WorkMark::AnalyzeCount,
        ] {
            let sql = work_marks_sql(std::slice::from_ref(&table), mark);
            let classification = verify(&sql, &["SelectStmt"]).unwrap();
            assert_eq!(
                classification.class,
                crate::classify::StatementClass::Read,
                "{mark:?}"
            );
        }
    }
}
