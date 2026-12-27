use futures_util::future::BoxFuture;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use super::read::facts_for;
use super::{Call, Outcome, Remark, Reply, Route, ToolFailure, ToolOutput, held_locks, route};
use crate::engine::Engine;
use crate::error::{Error, Result};
use crate::render::{quote_identifier, quote_literal, verify};
use crate::shape::ResultSet;
use crate::tool_specs;

const ACTIVITY_DESCRIPTION: &str = "List the client backends of every database from pg_stat_activity: pid, role, database, application, client address, state, wait event, how long the transaction and the current statement have run, and the statement text. A role without pg_read_all_stats sees its own sessions only, and notes says so. Idle sessions are left out unless include_idle is true; min_duration_seconds keeps only statements running at least that long. Sorted by transaction start, oldest first, then pid.";

const LOCKS_DESCRIPTION: &str = "List lock waits and the blocking chain behind them: for every backend waiting on a lock, the pids blocking it (pg_blocking_pids), the lock type, the relation, the mode, how long it has waited, and the statements on both sides. Sorted by wait duration, longest first, then pid. notes names the advisory locks this caller itself holds beyond a call, with the statement that releases each one.";

const REPLICATION_DESCRIPTION: &str = "Report replication: whether this server is in recovery, the connected standbys from pg_stat_replication with their state, sync state, and lag in bytes, the replication slots with their type, activity, and the WAL each one holds, and this database's publications with the actions they publish (state) and what they cover (detail): all tables, whole schemas, and the tables in the schema of the call with their column lists and row filters. Rows are sorted by kind, then name.";

const WAL_DESCRIPTION: &str = "Report WAL and checkpoint activity: the current WAL position, wal records, full page images, and bytes from pg_stat_wal, checkpoint counts and timing from pg_stat_checkpointer (PostgreSQL 17 and later) or pg_stat_bgwriter, and I/O totals from pg_stat_io (PostgreSQL 16 and later). One row per source, sorted by source.";

const INDEXES_HEALTH_DESCRIPTION: &str = "Find indexes in the schema of the call that need attention: invalid ones left by a failed concurrent build, without those that a session builds now, duplicates that cover the same columns as another index on the same table, and unused ones with zero scans since the statistics reset that are neither unique nor a primary key. Each row names the problem, the table, the index, its size, and what to do. Sorted by problem, then size largest first, then index name.";

const BLOAT_DESCRIPTION: &str = "Estimate table and B-tree index bloat in the schema of the call from pg_class and pg_stats without scanning the data. is_na marks rows the estimator cannot judge (no statistics or unsupported types). Name exact_table to scan one table and its B-tree indexes with pgstattuple for exact numbers; that needs the extension installed and fails with extension.missing otherwise. Sorted by wasted bytes, largest first, then name.";

const SETTINGS_DESCRIPTION: &str = "List server settings from pg_settings with value, unit, source, and whether a restart is pending, sorted by name. Without pattern it lists the settings that differ from their default, with that default. pattern filters names with LIKE and adds the description, and `%` lists every setting; changed_only then keeps those that differ from their default.";

const TOP_QUERIES_DESCRIPTION: &str = "List the statements with the highest cost from pg_stat_statements: calls, total and mean execution time, rows, shared block hits and reads, and the normalized statement. order_by picks the ranking column. The extension must be installed in this database; the tool says so when it is absent. Sorted by the chosen column, largest first, then queryid.";

const READS_ALL_STATISTICS_SQL: &str =
    "SELECT pg_catalog.pg_has_role('pg_read_all_stats', 'USAGE')";

pub(crate) async fn hidden_statistics(engine: &Engine) -> Result<Option<String>> {
    let rows = engine.catalog_rows(READS_ALL_STATISTICS_SQL, &[]).await?;
    let reads_all = match rows.first() {
        Some(row) => super::catalog::read_column::<bool>(row, 0)?,
        None => false,
    };
    Ok((!reads_all).then(|| note_of_hidden_statistics(&engine.details().role)))
}

pub(crate) fn note_of_hidden_statistics(role: &str) -> String {
    format!(
        "PostgreSQL shows the role `{role}` the statistics of its own sessions only; an administrator changes that with `GRANT pg_read_all_stats TO {}`",
        quote_identifier(role)
    )
}

pub(crate) async fn with_statistics_note(
    call: &Call,
    outcome: Outcome,
    hides_something: impl Fn(&serde_json::Value) -> bool,
) -> Outcome {
    let Ok(Reply::Output(mut output)) = outcome else {
        return outcome;
    };
    if hides_something(&output.structured) {
        match hidden_statistics(call.engine()).await {
            Ok(note) => output.remarks.extend(note.map(Remark::new)),
            Err(error) => {
                tracing::debug!(%error, "whether the role may read all statistics is not known");
            }
        }
    }
    Ok(output.into())
}

fn has_rows(answer: &serde_json::Value) -> bool {
    answer
        .get("row_count")
        .and_then(serde_json::Value::as_u64)
        .is_some_and(|count| count > 0)
}

pub(crate) fn names_a_standby(answer: &serde_json::Value) -> bool {
    answer
        .get("rows")
        .and_then(serde_json::Value::as_array)
        .into_iter()
        .flatten()
        .any(|row| row.get(0).and_then(serde_json::Value::as_str) == Some("standby"))
}

pub(crate) async fn run_catalog(call: &Call, operation: &str, sql: &str, row_cap: u32) -> Outcome {
    let classification = verify(sql, &["SelectStmt"])?;
    let mut facts = facts_for(&classification);
    facts.operation = Some(operation.to_owned());
    let outcome = call
        .engine()
        .run_read(sql, call.caps(row_cap))
        .await
        .map_err(|error| ToolFailure::from(error).with_facts(facts.clone()))?;
    let facts = facts.with_result(&outcome);
    let text = outcome.render_text();
    Ok(ToolOutput::structured(&outcome, text)?
        .with_facts(facts)
        .into())
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ActivityArgs {
    #[serde(default)]
    pub include_idle: bool,
    #[serde(default)]
    #[schemars(
        description = "Keep statements running at least this many seconds; 0 keeps every one."
    )]
    pub min_duration_seconds: u64,
    #[serde(default)]
    #[schemars(
        description = "Rows per page. 0 uses the configured default (100). The maximum is 1000."
    )]
    pub row_cap: u32,
}

fn activity_sql(args: &ActivityArgs) -> String {
    let idle = if args.include_idle {
        ""
    } else {
        " AND state IS DISTINCT FROM 'idle'"
    };
    format!(
        "SELECT pid, usename::text AS role, datname::text AS database, application_name, client_addr::text AS client, backend_type, state, \
             wait_event_type, wait_event, \
             EXTRACT(EPOCH FROM (now() - xact_start))::int8 AS transaction_seconds, \
             EXTRACT(EPOCH FROM (now() - query_start))::int8 AS statement_seconds, \
             {} AS query \
             FROM pg_catalog.pg_stat_activity \
             WHERE backend_type = 'client backend' AND pid <> pg_catalog.pg_backend_pid(){idle} \
             AND COALESCE(EXTRACT(EPOCH FROM (now() - query_start)), 0) >= {} \
             ORDER BY xact_start NULLS LAST, pid",
        redacted_query_sql("query", 500),
        args.min_duration_seconds
    )
}

const LITERAL_MASKS: [(&str, &str); 5] = [
    (r"\$(\w*?)\$.*?\$\1\$", "g"),
    (r"\m[eE]'(?:[^'\\]|\\.|'')*'|'(?:[^']|'')*'", "g"),
    (r"\$([A-Za-z_]\w*)?\$.*$", ""),
    (r"'.*$", ""),
    (
        r"(?<![\w$.])(?:0[xXoObB][0-9A-Fa-f_]+|\d[\d_]*(?:\.\d[\d_]*)?(?:[eE][-+]?\d+)?|\.\d[\d_]*(?:[eE][-+]?\d+)?)",
        "g",
    ),
];

fn masked_literals_sql(column: &str) -> String {
    LITERAL_MASKS
        .iter()
        .fold(column.to_owned(), |inner, (pattern, flags)| {
            format!(
                "regexp_replace({inner}, {}, '?', {})",
                quote_literal(pattern),
                quote_literal(flags)
            )
        })
}

fn redacted_query_sql(column: &str, cap: usize) -> String {
    format!(
        "(CASE WHEN {column} ~* 'password|passwd|secret|credential' THEN 'a credential-bearing statement is withheld here' ELSE left({}, {cap}) END)",
        masked_literals_sql(column)
    )
}

pub fn activity(call: Call, args: ActivityArgs) -> BoxFuture<'static, Outcome> {
    Box::pin(async move {
        let sql = activity_sql(&args);
        let outcome = run_catalog(&call, "activity", &sql, args.row_cap).await;
        with_statistics_note(&call, outcome, |_| true).await
    })
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct LocksArgs {
    #[serde(default)]
    #[schemars(
        description = "Rows per page. 0 uses the configured default (100). The maximum is 1000."
    )]
    pub row_cap: u32,
}

fn locks_sql() -> String {
    format!(
        "SELECT a.pid, pg_catalog.pg_blocking_pids(a.pid)::text AS blocked_by, l.locktype, \
                   l.relation::regclass::text AS relation, l.mode, \
                   EXTRACT(EPOCH FROM (now() - COALESCE(l.waitstart, a.state_change, a.query_start)))::int8 AS waiting_seconds, \
                   {} AS query, \
                   (SELECT string_agg({}, ' | ') FROM pg_catalog.pg_stat_activity b \
                    WHERE b.pid = ANY(pg_catalog.pg_blocking_pids(a.pid))) AS blocking_queries \
                   FROM pg_catalog.pg_stat_activity a \
                   JOIN pg_catalog.pg_locks l ON l.pid = a.pid AND NOT l.granted \
                   WHERE cardinality(pg_catalog.pg_blocking_pids(a.pid)) > 0 \
                   ORDER BY waiting_seconds DESC NULLS LAST, a.pid",
        redacted_query_sql("a.query", 300),
        redacted_query_sql("b.query", 200)
    )
}

pub fn locks(call: Call, args: LocksArgs) -> BoxFuture<'static, Outcome> {
    Box::pin(async move {
        let outcome = run_catalog(&call, "locks", &locks_sql(), args.row_cap).await;
        match with_statistics_note(&call, outcome, has_rows).await {
            Ok(Reply::Output(mut output)) => {
                output.remarks.extend(held_locks::remarks_for(&call));
                Ok(output.into())
            }
            other => other,
        }
    })
}

const REPLICATION_SQL: &str = "SELECT 'server' AS kind, 'in_recovery' AS name, pg_catalog.pg_is_in_recovery()::text AS state, NULL::text AS sync_state, \
                   CASE WHEN pg_catalog.pg_is_in_recovery() THEN pg_catalog.pg_wal_lsn_diff(pg_catalog.pg_last_wal_receive_lsn(), pg_catalog.pg_last_wal_replay_lsn())::int8 ELSE 0 END AS lag_bytes, \
                   NULL::text AS detail \
                   UNION ALL \
                   SELECT 'standby', COALESCE(client_addr::text, application_name), state, sync_state, \
                   CASE WHEN pg_catalog.pg_is_in_recovery() THEN pg_catalog.pg_wal_lsn_diff(pg_catalog.pg_last_wal_replay_lsn(), replay_lsn) ELSE pg_catalog.pg_wal_lsn_diff(pg_catalog.pg_current_wal_lsn(), replay_lsn) END::int8, \
                   'write lag ' || COALESCE(write_lag::text, '-') || ', flush lag ' || COALESCE(flush_lag::text, '-') || ', replay lag ' || COALESCE(replay_lag::text, '-') \
                   FROM pg_catalog.pg_stat_replication \
                   UNION ALL \
                   SELECT 'slot', slot_name::text, CASE WHEN active THEN 'active' ELSE 'inactive' END, slot_type::text, \
                   CASE WHEN pg_catalog.pg_is_in_recovery() THEN pg_catalog.pg_wal_lsn_diff(pg_catalog.pg_last_wal_replay_lsn(), restart_lsn)::int8 ELSE pg_catalog.pg_wal_lsn_diff(pg_catalog.pg_current_wal_lsn(), restart_lsn)::int8 END, \
                   COALESCE(plugin::text, '') || CASE WHEN database IS NULL THEN '' ELSE ' database ' || database::text END \
                   FROM pg_catalog.pg_replication_slots";

fn publications_sql(features: crate::engine::Features, scoped: &str) -> String {
    let scoped = quote_literal(scoped);
    let (columns, filter, schemas) = if features.supports_publication_filters() {
        (
            "COALESCE(' (' || (SELECT pg_catalog.string_agg(pg_catalog.quote_ident(a.attname), ', ' ORDER BY a.attnum) \
             FROM pg_catalog.pg_attribute a WHERE a.attrelid = pr.prrelid AND a.attnum = ANY(pr.prattrs::int2[])) || ')', '')",
            "COALESCE(' where ' || pg_catalog.pg_get_expr(pr.prqual, pr.prrelid), '')",
            "(SELECT pg_catalog.string_agg('schema ' || pg_catalog.quote_ident(n.nspname), '; ' ORDER BY n.nspname) \
             FROM pg_catalog.pg_publication_namespace pn JOIN pg_catalog.pg_namespace n ON n.oid = pn.pnnspid WHERE pn.pnpubid = p.oid)",
        )
    } else {
        ("''", "''", "NULL::text")
    };
    let (listed, whole) = if features.supports_publication_of_all_sequences() {
        (
            " AND NOT pr.prexcept",
            "CASE WHEN p.puballsequences THEN 'all sequences' END, \
             (SELECT 'except ' || pg_catalog.string_agg(pg_catalog.format('%I.%I', n.nspname, c.relname), ', ' ORDER BY n.nspname, c.relname) \
              FROM pg_catalog.pg_publication_rel pr JOIN pg_catalog.pg_class c ON c.oid = pr.prrelid \
              JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace WHERE pr.prpubid = p.oid AND pr.prexcept), ",
        )
    } else {
        ("", "")
    };
    let generated = if features.supports_publication_generated_columns() {
        "CASE p.pubgencols WHEN 's' THEN 'stored generated columns' END"
    } else {
        "NULL::text"
    };
    format!(
        "SELECT 'publication', p.pubname::text, \
         pg_catalog.concat_ws(', ', CASE WHEN p.pubinsert THEN 'insert' END, CASE WHEN p.pubupdate THEN 'update' END, \
         CASE WHEN p.pubdelete THEN 'delete' END, CASE WHEN p.pubtruncate THEN 'truncate' END), NULL::text, NULL::int8, \
         pg_catalog.concat_ws('; ', CASE WHEN p.puballtables THEN 'all tables' END, {whole}{schemas}, \
         (SELECT pg_catalog.string_agg(pg_catalog.format('%I.%I', n.nspname, c.relname) || {columns} || {filter}, '; ' ORDER BY n.nspname, c.relname) \
          FROM pg_catalog.pg_publication_rel pr JOIN pg_catalog.pg_class c ON c.oid = pr.prrelid \
          JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace WHERE pr.prpubid = p.oid AND n.nspname = {scoped}{listed}), \
         (SELECT count(*) || CASE WHEN count(*) = 1 THEN ' more table' ELSE ' more tables' END || ' outside the schema of the call' \
          FROM pg_catalog.pg_publication_rel pr \
          JOIN pg_catalog.pg_class c ON c.oid = pr.prrelid JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace \
          WHERE pr.prpubid = p.oid AND n.nspname <> {scoped}{listed} HAVING count(*) > 0), \
         CASE WHEN p.pubviaroot THEN 'via the partition root' END, {generated}) \
         FROM pg_catalog.pg_publication p"
    )
}

fn replication_sql(features: crate::engine::Features, scoped: &str) -> String {
    format!(
        "{REPLICATION_SQL} UNION ALL {} ORDER BY 1, 2",
        publications_sql(features, scoped)
    )
}

pub fn replication(call: Call, _args: super::health::NoArgs) -> BoxFuture<'static, Outcome> {
    Box::pin(async move {
        let sql = replication_sql(call.engine().features(), &call.settings().schema.value);
        let outcome = run_catalog(&call, "replication", &sql, 1_000).await;
        with_statistics_note(&call, outcome, names_a_standby).await
    })
}

fn wal_sql(features: crate::engine::Features) -> String {
    let checkpointer = if features.supports_stat_checkpointer() {
        "SELECT 'checkpointer' AS source, 'timed checkpoints' AS metric, num_timed::text AS value FROM pg_catalog.pg_stat_checkpointer \
             UNION ALL SELECT 'checkpointer', 'requested checkpoints', num_requested::text FROM pg_catalog.pg_stat_checkpointer \
             UNION ALL SELECT 'checkpointer', 'write time ms', write_time::text FROM pg_catalog.pg_stat_checkpointer \
             UNION ALL SELECT 'checkpointer', 'sync time ms', sync_time::text FROM pg_catalog.pg_stat_checkpointer \
             UNION ALL SELECT 'checkpointer', 'buffers written', buffers_written::text FROM pg_catalog.pg_stat_checkpointer"
    } else {
        "SELECT 'bgwriter' AS source, 'timed checkpoints' AS metric, checkpoints_timed::text AS value FROM pg_catalog.pg_stat_bgwriter \
             UNION ALL SELECT 'bgwriter', 'requested checkpoints', checkpoints_req::text FROM pg_catalog.pg_stat_bgwriter \
             UNION ALL SELECT 'bgwriter', 'write time ms', checkpoint_write_time::text FROM pg_catalog.pg_stat_bgwriter \
             UNION ALL SELECT 'bgwriter', 'sync time ms', checkpoint_sync_time::text FROM pg_catalog.pg_stat_bgwriter \
             UNION ALL SELECT 'bgwriter', 'buffers written by checkpoints', buffers_checkpoint::text FROM pg_catalog.pg_stat_bgwriter"
    };
    let image_bytes = if features.server_version_num >= 190_000 {
        "UNION ALL SELECT 'wal', 'full page image bytes', wal_fpi_bytes::text FROM pg_catalog.pg_stat_wal "
    } else {
        ""
    };
    let io = if features.supports_stat_io() {
        " UNION ALL SELECT 'io', backend_type || ' ' || object || ' ' || context || ' reads', sum(reads)::text FROM pg_catalog.pg_stat_io WHERE reads > 0 GROUP BY backend_type, object, context \
              UNION ALL SELECT 'io', backend_type || ' ' || object || ' ' || context || ' writes', sum(writes)::text FROM pg_catalog.pg_stat_io WHERE writes > 0 GROUP BY backend_type, object, context"
    } else {
        ""
    };
    format!(
        "SELECT * FROM ( \
             SELECT 'wal' AS source, CASE WHEN pg_catalog.pg_is_in_recovery() THEN 'replayed lsn' ELSE 'current lsn' END AS metric, \
             (CASE WHEN pg_catalog.pg_is_in_recovery() THEN pg_catalog.pg_last_wal_replay_lsn() ELSE pg_catalog.pg_current_wal_lsn() END)::text AS value \
             UNION ALL SELECT 'wal', 'records', wal_records::text FROM pg_catalog.pg_stat_wal \
             UNION ALL SELECT 'wal', 'full page images', wal_fpi::text FROM pg_catalog.pg_stat_wal \
             UNION ALL SELECT 'wal', 'bytes', wal_bytes::text FROM pg_catalog.pg_stat_wal \
             UNION ALL SELECT 'wal', 'buffers full', wal_buffers_full::text FROM pg_catalog.pg_stat_wal \
             {image_bytes}UNION ALL {checkpointer}{io} \
             ) AS metrics ORDER BY source, metric"
    )
}

pub fn wal(call: Call, _args: super::health::NoArgs) -> BoxFuture<'static, Outcome> {
    Box::pin(async move {
        let sql = wal_sql(call.engine().features());
        run_catalog(&call, "wal", &sql, 1_000).await
    })
}

fn is_built_now_sql(index: &str) -> String {
    format!(
        "(EXISTS (SELECT 1 FROM pg_catalog.pg_stat_progress_create_index p \
             WHERE p.index_relid = {index}.indexrelid AND p.pid <> pg_catalog.pg_backend_pid()) \
          OR (NOT pg_catalog.pg_has_role('pg_read_all_stats', 'USAGE') AND EXISTS (SELECT 1 FROM pg_catalog.pg_locks l \
             WHERE l.locktype = 'relation' AND l.granted AND l.pid <> pg_catalog.pg_backend_pid() \
               AND l.database = (SELECT d.oid FROM pg_catalog.pg_database d WHERE d.datname = pg_catalog.current_database()) \
               AND l.relation = {index}.indrelid AND l.mode IN ('ShareUpdateExclusiveLock', 'ShareLock'))))"
    )
}

const LEFT_BY_A_REINDEX: &str = "'_cc(new|old)[0-9]*$'";

pub(crate) fn invalid_indexes_sql(schema: &str) -> String {
    format!(
        "SELECT c.relname::text AS table_name, i.relname::text AS index_name, \
             pg_catalog.pg_relation_size(i.oid)::int8 AS size_bytes, i.relname ~ {LEFT_BY_A_REINDEX} AS is_leftover, \
             CASE WHEN i.relname ~ {LEFT_BY_A_REINDEX} THEN 'a concurrent reindex left this copy behind; drop it with pg_index drop, because a rebuild makes one more copy' \
                  WHEN i.relkind = 'I' THEN 'an index of a partition is missing; attach one of each partition with ALTER INDEX ATTACH PARTITION' \
                  ELSE 'rebuild it with pg_index reindex, or drop it and create it again' END AS advice \
             FROM pg_catalog.pg_index x JOIN pg_catalog.pg_class i ON i.oid = x.indexrelid JOIN pg_catalog.pg_class c ON c.oid = x.indrelid \
             JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace WHERE n.nspname = {} AND NOT x.indisvalid AND NOT {}",
        quote_literal(schema),
        is_built_now_sql("x")
    )
}

pub(crate) fn invalid_index_count_sql(schema: &str) -> String {
    format!(
        "SELECT count(*)::int8, count(*) FILTER (WHERE is_leftover)::int8 FROM ({}) AS invalid",
        invalid_indexes_sql(schema)
    )
}

pub(crate) fn indexes_health_sql(schema: &str, features: crate::engine::Features) -> String {
    let scoped = quote_literal(schema);
    let same_nulls = if features.supports_nulls_not_distinct() {
        " AND y.indnullsnotdistinct = x.indnullsnotdistinct"
    } else {
        ""
    };
    format!(
        "SELECT * FROM ( \
             SELECT 'invalid' AS problem, invalid.table_name, invalid.index_name, invalid.size_bytes, invalid.advice FROM ({}) AS invalid \
             UNION ALL \
             SELECT 'duplicate', c.relname::text, i.relname::text, pg_catalog.pg_relation_size(i.oid)::int8, \
             'same columns as ' || string_agg(o.relname::text, ', ') \
             FROM pg_catalog.pg_index x JOIN pg_catalog.pg_class i ON i.oid = x.indexrelid JOIN pg_catalog.pg_class c ON c.oid = x.indrelid \
             JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace \
             JOIN pg_catalog.pg_index y ON y.indrelid = x.indrelid AND y.indexrelid <> x.indexrelid \
               AND y.indkey::text = x.indkey::text AND y.indclass::text = x.indclass::text \
               AND y.indcollation::text = x.indcollation::text AND i.relam = (SELECT relam FROM pg_catalog.pg_class WHERE oid = y.indexrelid){same_nulls} \
               AND COALESCE(pg_catalog.pg_get_expr(y.indpred, y.indrelid), '') = COALESCE(pg_catalog.pg_get_expr(x.indpred, x.indrelid), '') \
               AND COALESCE(pg_catalog.pg_get_expr(y.indexprs, y.indrelid), '') = COALESCE(pg_catalog.pg_get_expr(x.indexprs, x.indrelid), '') \
             JOIN pg_catalog.pg_class o ON o.oid = y.indexrelid \
             WHERE n.nspname = {scoped} AND NOT x.indisprimary \
               AND NOT EXISTS (SELECT 1 FROM pg_catalog.pg_constraint k WHERE k.conindid = x.indexrelid) \
               AND (y.indisprimary OR EXISTS (SELECT 1 FROM pg_catalog.pg_constraint k WHERE k.conindid = y.indexrelid) \
                 OR (y.indisunique AND NOT x.indisunique) OR (y.indisunique = x.indisunique AND i.relname > o.relname)) \
             GROUP BY c.relname, i.relname, i.oid \
             UNION ALL \
             SELECT 'unused', c.relname::text, i.relname::text, pg_catalog.pg_relation_size(i.oid)::int8, \
             'zero scans since the statistics reset; check the workload before dropping it' \
             FROM pg_catalog.pg_stat_user_indexes s JOIN pg_catalog.pg_index x ON x.indexrelid = s.indexrelid \
             JOIN pg_catalog.pg_class i ON i.oid = s.indexrelid JOIN pg_catalog.pg_class c ON c.oid = s.relid \
             WHERE s.schemaname = {scoped} AND s.idx_scan = 0 AND NOT x.indisunique AND NOT x.indisprimary AND x.indisvalid \
             ) AS findings ORDER BY problem, size_bytes DESC, index_name",
        invalid_indexes_sql(schema)
    )
}

pub fn indexes_health(call: Call, _args: super::health::NoArgs) -> BoxFuture<'static, Outcome> {
    Box::pin(async move {
        let sql = indexes_health_sql(&call.settings().schema.value, call.engine().features());
        run_catalog(&call, "indexes_health", &sql, 1_000).await
    })
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct BloatArgs {
    #[serde(default)]
    #[schemars(
        description = "A table in the schema of the call to measure exactly with pgstattuple, which scans the table and its B-tree indexes; empty runs the estimator over the whole schema."
    )]
    pub exact_table: String,
    #[serde(default)]
    #[schemars(
        description = "Rows per page. 0 uses the configured default (100). The maximum is 1000."
    )]
    pub row_cap: u32,
}

async fn extension_schema(call: &Call, name: &str) -> Result<String> {
    Ok(installed_extension(call, name).await?.0)
}

async fn installed_extension(call: &Call, name: &str) -> Result<(String, String)> {
    let rows = call
        .engine()
        .catalog_rows(
            "SELECT n.nspname::text, e.extversion::text FROM pg_catalog.pg_extension e JOIN pg_catalog.pg_namespace n ON n.oid = e.extnamespace WHERE e.extname = $1",
            &[&name],
        )
        .await?;
    let Some(row) = rows.first() else {
        return Err(Error::ExtensionMissing {
            name: name.to_owned(),
        });
    };
    Ok((
        super::catalog::read_column::<String>(row, 0)?,
        super::catalog::read_column::<String>(row, 1)?,
    ))
}

fn version_at_least(installed: &str, needed: (u32, u32)) -> bool {
    let mut parts = installed.split('.').map(|part| part.parse::<u32>().ok());
    let major = parts.next().flatten();
    let minor = parts.next().flatten().unwrap_or(0);
    major.is_some_and(|major| (major, minor) >= needed)
}

const STAT_STATEMENTS_NEEDED: &str = "1.8";

fn exact_bloat_sql(extension_schema: &str, table: &crate::render::QualifiedName) -> String {
    let extension = crate::render::quote_identifier(extension_schema);
    let relation = quote_literal(&table.sql());
    let name = quote_literal(&table.name);
    format!(
        "SELECT * FROM ( \
             SELECT 'table' AS kind, {name}::text AS name, table_len::int8 AS real_bytes, (dead_tuple_len + free_space)::int8 AS wasted_bytes, \
             round((dead_tuple_percent + free_percent)::numeric, 1) AS wasted_percent, false AS is_na \
             FROM {extension}.pgstattuple({relation}::regclass) \
             UNION ALL \
             SELECT 'index', i.relname::text, s.index_size::int8, \
             CASE WHEN s.avg_leaf_density = 'NaN' THEN 0 ELSE (s.leaf_pages * pg_catalog.current_setting('block_size')::int8 * (100 - s.avg_leaf_density) / 100)::int8 END, \
             CASE WHEN s.avg_leaf_density = 'NaN' THEN NULL ELSE round((100 - s.avg_leaf_density)::numeric, 1) END, s.avg_leaf_density = 'NaN' \
             FROM pg_catalog.pg_index x JOIN pg_catalog.pg_class i ON i.oid = x.indexrelid \
             JOIN pg_catalog.pg_am am ON am.oid = i.relam \
             CROSS JOIN LATERAL {extension}.pgstatindex(i.oid::regclass) AS s \
             WHERE x.indrelid = {relation}::regclass AND am.amname = 'btree' AND x.indisvalid \
             ) AS bloat ORDER BY wasted_bytes DESC, name"
    )
}

pub(crate) fn bloat_sql(schema: &str) -> String {
    let scoped = quote_literal(schema);
    format!(
        "SELECT * FROM ( \
             SELECT 'table' AS kind, tblname AS name, bs * tblpages AS real_bytes, \
             GREATEST((tblpages - est_tblpages_ff) * bs, 0)::int8 AS wasted_bytes, \
             CASE WHEN tblpages > 0 AND tblpages - est_tblpages_ff > 0 THEN round((100.0 * (tblpages - est_tblpages_ff) / tblpages)::numeric, 1) ELSE 0 END AS wasted_percent, \
             is_na \
             FROM ( \
               SELECT ceil(reltuples / ((bs - page_hdr) * fillfactor / (tpl_size * 100))) + ceil(toasttuples / 4) AS est_tblpages_ff, \
               tblpages, fillfactor, bs, tblname, is_na \
               FROM ( \
                 SELECT (4 + tpl_hdr_size + tpl_data_size + (2 * ma) - CASE WHEN tpl_hdr_size % ma = 0 THEN ma ELSE tpl_hdr_size % ma END \
                        - CASE WHEN ceil(tpl_data_size)::int % ma = 0 THEN ma ELSE ceil(tpl_data_size)::int % ma END) AS tpl_size, \
                        bs - page_hdr AS size_per_block, (heappages + toastpages) AS tblpages, heappages, toastpages, reltuples, toasttuples, bs, page_hdr, tblname, fillfactor, is_na \
                 FROM ( \
                   SELECT tbl.relname::text AS tblname, tbl.reltuples, tbl.relpages AS heappages, COALESCE(toast.relpages, 0) AS toastpages, \
                          COALESCE(toast.reltuples, 0) AS toasttuples, \
                          COALESCE(substring(array_to_string(tbl.reloptions, ' ') FROM 'fillfactor=([0-9]+)')::smallint, 100) AS fillfactor, \
                          current_setting('block_size')::numeric AS bs, \
                          CASE WHEN version() ~ 'mingw32' OR version() ~ '64-bit|x86_64|ppc64|ia64|amd64|aarch64' THEN 8 ELSE 4 END AS ma, \
                          24 AS page_hdr, \
                          23 + CASE WHEN MAX(COALESCE(s.null_frac, 0)) > 0 THEN (7 + count(s.attname)) / 8 ELSE 0::int END \
                             + CASE WHEN bool_or(att.attname = 'oid' AND att.attnum < 0) THEN 4 ELSE 0 END AS tpl_hdr_size, \
                          sum((1 - COALESCE(s.null_frac, 0)) * COALESCE(s.avg_width, 0)) AS tpl_data_size, \
                          bool_or(att.atttypid = 'pg_catalog.name'::regtype) OR sum(CASE WHEN att.attnum > 0 THEN 1 ELSE 0 END) <> count(s.attname) OR bool_or(tbl.reltuples < 0) AS is_na \
                   FROM pg_catalog.pg_attribute AS att \
                   JOIN pg_catalog.pg_class AS tbl ON att.attrelid = tbl.oid \
                   JOIN pg_catalog.pg_namespace AS ns ON ns.oid = tbl.relnamespace \
                   LEFT JOIN pg_catalog.pg_stats AS s ON s.schemaname = ns.nspname AND s.tablename = tbl.relname AND s.inherited = false AND s.attname = att.attname \
                   LEFT JOIN pg_catalog.pg_class AS toast ON tbl.reltoastrelid = toast.oid \
                   WHERE NOT att.attisdropped AND tbl.relkind IN ('r', 'm') AND ns.nspname = {scoped} \
                   GROUP BY 1, 2, 3, 4, 5, 6, 7, 8, 9 \
                 ) AS s \
               ) AS s2 \
             ) AS s3 \
             UNION ALL \
             SELECT 'index', idxname, bs * relpages, \
             GREATEST(bs * (relpages - est_pages_ff), 0)::int8, \
             CASE WHEN relpages > 0 AND relpages - est_pages_ff > 0 THEN round((100.0 * (relpages - est_pages_ff) / relpages)::numeric, 1) ELSE 0 END, \
             is_na \
             FROM ( \
               SELECT idxname, bs, relpages, is_na, \
               coalesce(1 + ceil(reltuples / floor((bs - pageopqdata - pagehdr) * fillfactor / (100 * (4 + nulldatahdrwidth)::float))), 0) AS est_pages_ff \
               FROM ( \
                 SELECT idxname, reltuples, relpages, fillfactor, bs, is_na, \
                        ( index_tuple_hdr_bm + maxalign - CASE WHEN index_tuple_hdr_bm % maxalign = 0 THEN maxalign ELSE index_tuple_hdr_bm % maxalign END \
                        + nulldatawidth + maxalign - CASE WHEN nulldatawidth = 0 THEN 0 WHEN nulldatawidth::integer % maxalign = 0 THEN maxalign ELSE nulldatawidth::integer % maxalign END )::numeric AS nulldatahdrwidth, \
                        pagehdr, pageopqdata \
                 FROM ( \
                   SELECT i.idxname, i.reltuples, i.relpages, i.fillfactor, current_setting('block_size')::numeric AS bs, \
                          CASE WHEN version() ~ 'mingw32' OR version() ~ '64-bit|x86_64|ppc64|ia64|amd64|aarch64' THEN 8 ELSE 4 END AS maxalign, \
                          24 AS pagehdr, 16 AS pageopqdata, \
                          CASE WHEN max(coalesce(s.null_frac, 0)) = 0 THEN 8 ELSE 8 + ((32 + 8 - 1) / 8) END AS index_tuple_hdr_bm, \
                          sum((1.0 - coalesce(s.null_frac, 0.0)) * coalesce(s.avg_width, 1024)) AS nulldatawidth, \
                          max(CASE WHEN i.atttypid = 'pg_catalog.name'::regtype THEN 1 ELSE 0 END) > 0 OR bool_or(i.reltuples < 0) AS is_na \
                   FROM ( \
                     SELECT ct.relname AS tblname, ct.relnamespace, ic.idxname, ic.attpos, ic.indkey, ic.indkey[ic.attpos] AS keyno, ic.reltuples, ic.relpages, ic.tbloid, ic.idxoid, ic.fillfactor, \
                            coalesce(a1.attnum, a2.attnum) AS attnum, coalesce(a1.attname, a2.attname) AS attname, coalesce(a1.atttypid, a2.atttypid) AS atttypid, \
                            CASE WHEN a1.attnum IS NULL THEN ic.idxname ELSE ct.relname END AS attrelname \
                     FROM ( \
                       SELECT idxname, reltuples, relpages, tbloid, idxoid, fillfactor, indkey, pg_catalog.generate_series(1, indnatts) AS attpos \
                       FROM ( \
                         SELECT ci.relname AS idxname, ci.reltuples, ci.relpages, i.indrelid AS tbloid, i.indexrelid AS idxoid, \
                                coalesce(substring(array_to_string(ci.reloptions, ' ') FROM 'fillfactor=([0-9]+)')::smallint, 90) AS fillfactor, \
                                i.indnatts, pg_catalog.string_to_array(pg_catalog.textin(pg_catalog.int2vectorout(i.indkey)), ' ')::int[] AS indkey \
                         FROM pg_catalog.pg_index i JOIN pg_catalog.pg_class ci ON ci.oid = i.indexrelid \
                         WHERE ci.relam = (SELECT oid FROM pg_catalog.pg_am WHERE amname = 'btree') AND ci.relpages > 0 \
                       ) AS idx_data \
                     ) AS ic \
                     JOIN pg_catalog.pg_class ct ON ct.oid = ic.tbloid \
                     LEFT JOIN pg_catalog.pg_attribute a1 ON ic.indkey[ic.attpos] <> 0 AND a1.attrelid = ic.tbloid AND a1.attnum = ic.indkey[ic.attpos] \
                     LEFT JOIN pg_catalog.pg_attribute a2 ON ic.indkey[ic.attpos] = 0 AND a2.attrelid = ic.idxoid AND a2.attnum = ic.attpos \
                   ) i \
                   JOIN pg_catalog.pg_namespace n ON n.oid = i.relnamespace \
                   JOIN pg_catalog.pg_stats s ON s.schemaname = n.nspname AND s.tablename = i.attrelname AND s.attname = i.attname AND NOT s.inherited \
                   WHERE n.nspname = {scoped} \
                   GROUP BY 1, 2, 3, 4, 5, 6, 7, 8 \
                 ) AS rows_data_stats \
               ) AS rows_hdr_pdg_stats \
             ) AS relation_stats \
             ) AS bloat ORDER BY wasted_bytes DESC, name"
    )
}

pub fn bloat(call: Call, args: BloatArgs) -> BoxFuture<'static, Outcome> {
    Box::pin(async move {
        if args.exact_table.trim().is_empty() {
            let sql = bloat_sql(&call.settings().schema.value);
            return run_catalog(&call, "bloat", &sql, args.row_cap).await;
        }
        let table = super::ddl::scoped_name(&call, "exact_table", &args.exact_table)?;
        let extension = extension_schema(&call, "pgstattuple").await?;
        let sql = exact_bloat_sql(&extension, &table);
        run_catalog(&call, "bloat", &sql, args.row_cap).await
    })
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SettingsArgs {
    #[serde(default)]
    #[schemars(
        description = "LIKE pattern on the setting name, such as `autovacuum%`; `%` is every setting, and empty is those that differ from their default."
    )]
    pub pattern: String,
    #[serde(default)]
    #[schemars(
        description = "With pattern: keep only settings whose value differs from the default."
    )]
    pub changed_only: bool,
    #[serde(default)]
    #[schemars(
        description = "Rows per page. 0 uses the configured default (100). The maximum is 1000."
    )]
    pub row_cap: u32,
}

fn settings_sql(args: &SettingsArgs) -> String {
    let pattern = args.pattern.trim();
    if pattern.is_empty() {
        return "SELECT name, setting, unit, boot_val AS default_setting, source, pending_restart \
                FROM pg_catalog.pg_settings WHERE setting IS DISTINCT FROM boot_val \
                AND NOT (source = 'default' AND name IN ('data_directory_mode', 'log_file_mode', 'unix_socket_permissions')) ORDER BY name"
            .to_owned();
    }
    let changed = if args.changed_only {
        " AND setting IS DISTINCT FROM boot_val"
    } else {
        ""
    };
    format!(
        "SELECT name, setting, unit, source, pending_restart, category, short_desc \
         FROM pg_catalog.pg_settings WHERE name LIKE {}{changed} ORDER BY name",
        quote_literal(pattern)
    )
}

pub fn settings(call: Call, args: SettingsArgs) -> BoxFuture<'static, Outcome> {
    Box::pin(async move {
        let sql = settings_sql(&args);
        let outcome = run_catalog(&call, "settings", &sql, args.row_cap).await?;
        let super::Reply::Output(mut output) = outcome else {
            return Ok(outcome);
        };
        if args.pattern.trim().is_empty() {
            output.remarks.push(super::Remark::new(
                "these settings differ from their default; `pattern`, such as `autovacuum%`, shows the others by name, and `%` shows every one; a row with the source client or session is what this connection of OwnPG set for itself, not the server",
            ));
        }
        Ok(super::Reply::Output(output))
    })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Deserialize, Serialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum TopQueriesOrder {
    #[default]
    TotalTime,
    MeanTime,
    Calls,
    Rows,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct TopQueriesArgs {
    #[serde(default)]
    pub order_by: TopQueriesOrder,
    #[serde(default)]
    #[schemars(
        description = "Rows per page. 0 uses the configured default (100). The maximum is 1000."
    )]
    pub row_cap: u32,
}

fn top_queries_sql(extension_schema: &str, order_by: TopQueriesOrder) -> String {
    let order = match order_by {
        TopQueriesOrder::TotalTime => "total_exec_time_ms DESC NULLS LAST",
        TopQueriesOrder::MeanTime => "mean_exec_time_ms DESC NULLS LAST",
        TopQueriesOrder::Calls => "calls DESC",
        TopQueriesOrder::Rows => "rows DESC",
    };
    format!(
        "SELECT queryid::text, sum(calls)::int8 AS calls, round(sum(total_exec_time)::numeric, 2) AS total_exec_time_ms, \
         round((sum(total_exec_time) / NULLIF(sum(calls), 0))::numeric, 3) AS mean_exec_time_ms, sum(rows)::int8 AS rows, \
         sum(shared_blks_hit)::int8 AS shared_blks_hit, sum(shared_blks_read)::int8 AS shared_blks_read, \
         min({}) AS query \
         FROM {}.pg_stat_statements WHERE dbid = (SELECT oid FROM pg_catalog.pg_database WHERE datname = current_database()) \
         GROUP BY queryid \
         ORDER BY {order}, queryid",
        redacted_query_sql("query", 500),
        crate::render::quote_identifier(extension_schema)
    )
}

pub fn top_queries(call: Call, args: TopQueriesArgs) -> BoxFuture<'static, Outcome> {
    Box::pin(async move {
        let (extension_schema, installed) =
            installed_extension(&call, "pg_stat_statements").await?;
        if !version_at_least(&installed, (1, 8)) {
            return Err(Error::ExtensionOutdated {
                name: "pg_stat_statements".to_owned(),
                installed,
                needed: STAT_STATEMENTS_NEEDED.to_owned(),
            }
            .into());
        }
        let sql = top_queries_sql(&extension_schema, args.order_by);
        let mut classification = verify(&sql, &["SelectStmt"])?;
        classification.relations.clear();
        let mut facts = facts_for(&classification);
        facts.operation = Some("top_queries".to_owned());
        let outcome = call
            .engine()
            .run_read(&sql, call.caps(args.row_cap))
            .await
            .map_err(|error| ToolFailure::from(error).with_facts(facts.clone()))?;
        let facts = facts.with_result(&outcome);
        let text = outcome.render_text();
        let answer = Ok(ToolOutput::structured(&outcome, text)?
            .with_facts(facts)
            .into());
        with_statistics_note(&call, answer, has_rows).await
    })
}

pub fn routes() -> Result<Vec<Route>> {
    Ok(vec![
        route::<ActivityArgs, ResultSet, _>(
            &tool_specs::PG_ACTIVITY,
            ACTIVITY_DESCRIPTION,
            activity,
        )?,
        route::<LocksArgs, ResultSet, _>(&tool_specs::PG_LOCKS, LOCKS_DESCRIPTION, locks)?,
        route::<super::health::NoArgs, ResultSet, _>(
            &tool_specs::PG_REPLICATION,
            REPLICATION_DESCRIPTION,
            replication,
        )?,
        route::<super::health::NoArgs, ResultSet, _>(&tool_specs::PG_WAL, WAL_DESCRIPTION, wal)?,
        route::<super::health::NoArgs, ResultSet, _>(
            &tool_specs::PG_INDEXES_HEALTH,
            INDEXES_HEALTH_DESCRIPTION,
            indexes_health,
        )?,
        route::<BloatArgs, ResultSet, _>(&tool_specs::PG_BLOAT, BLOAT_DESCRIPTION, bloat)?,
        route::<SettingsArgs, ResultSet, _>(
            &tool_specs::PG_SETTINGS,
            SETTINGS_DESCRIPTION,
            settings,
        )?,
        route::<TopQueriesArgs, ResultSet, _>(
            &tool_specs::PG_TOP_QUERIES,
            TOP_QUERIES_DESCRIPTION,
            top_queries,
        )?,
    ])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extension_versions_compare_as_major_minor_pairs() {
        assert!(version_at_least("1.8", (1, 8)));
        assert!(version_at_least("1.10", (1, 8)));
        assert!(version_at_least("2.0", (1, 8)));
        assert!(!version_at_least("1.7", (1, 8)));
        assert!(!version_at_least("garbage", (1, 8)));
        let error = Error::ExtensionOutdated {
            name: "pg_stat_statements".to_owned(),
            installed: "1.7".to_owned(),
            needed: "1.8".to_owned(),
        };
        assert_eq!(error.id(), crate::error::ErrorId::ExtensionOutdated);
        assert!(
            error
                .remedy()
                .contains("ALTER EXTENSION pg_stat_statements UPDATE")
        );
    }

    #[test]
    fn every_monitoring_statement_parses_as_one_select() {
        let activity = activity_sql(&ActivityArgs {
            include_idle: false,
            min_duration_seconds: 5,
            row_cap: 0,
        });
        assert!(activity.contains(">= 5"));
        let changed = settings_sql(&SettingsArgs {
            pattern: "work_%".to_owned(),
            changed_only: true,
            row_cap: 0,
        });
        assert!(changed.contains("name LIKE 'work_%' AND setting IS DISTINCT"));
        let overview = settings_sql(&SettingsArgs {
            pattern: " ".to_owned(),
            changed_only: false,
            row_cap: 0,
        });
        assert!(overview.contains("boot_val AS default_setting"));
        assert!(overview.contains("'log_file_mode'"));
        let older_server = wal_sql(crate::engine::Features::from_version(150_000));
        let new = wal_sql(crate::engine::Features::from_version(180_000));
        assert!(older_server.contains("pg_stat_bgwriter"));
        assert!(new.contains("pg_stat_checkpointer"));
        assert!(new.contains("pg_stat_io"));
        for statement in [
            activity,
            changed,
            overview,
            older_server,
            new,
            locks_sql(),
            replication_sql(crate::engine::Features::from_version(140_000), "app"),
            replication_sql(crate::engine::Features::from_version(180_000), "it's"),
            top_queries_sql("public", TopQueriesOrder::MeanTime),
            indexes_health_sql("app", crate::engine::Features::from_version(140_000)),
            indexes_health_sql("app", crate::engine::Features::from_version(180_000)),
            invalid_indexes_sql("it's"),
            invalid_index_count_sql("app"),
            READS_ALL_STATISTICS_SQL.to_owned(),
            bloat_sql("app"),
        ] {
            let parsed = verify(&statement, &["SelectStmt"]).unwrap();
            assert!(parsed.refusals.is_empty(), "{statement}");
        }
    }

    #[test]
    fn an_index_that_is_built_now_is_no_leftover_and_a_leftover_is_dropped() {
        let sql = indexes_health_sql("app", crate::engine::Features::from_version(180_000));
        for sign in [
            "pg_stat_progress_create_index",
            "pg_catalog.pg_locks",
            "'_cc(new|old)[0-9]*$'",
            "drop it with pg_index drop",
        ] {
            assert!(sql.contains(sign), "{sign}");
        }
    }

    #[test]
    fn hidden_statistics_are_named_with_the_grant_that_shows_them() {
        let note = note_of_hidden_statistics("app reader");
        assert!(
            note.contains("`GRANT pg_read_all_stats TO \"app reader\"`"),
            "{note}"
        );
        let standby =
            serde_json::json!({"rows": [["server", "in_recovery"], ["standby", "10.0.0.2"]]});
        assert!(names_a_standby(&standby));
        assert!(!names_a_standby(
            &serde_json::json!({"rows": [["server", "x"]]})
        ));
        assert!(has_rows(&serde_json::json!({"row_count": 1})));
        assert!(!has_rows(&serde_json::json!({"row_count": 0})));
    }

    #[test]
    fn a_credential_bearing_query_is_withheld_from_activity_locks_and_top_queries() {
        let activity = activity_sql(&ActivityArgs {
            include_idle: true,
            min_duration_seconds: 0,
            row_cap: 0,
        });
        assert!(activity.contains("a credential-bearing statement is withheld here"));
        assert!(activity.contains("~* 'password|passwd|secret|credential'"));
        let locks = locks_sql();
        assert!(locks.contains("a credential-bearing statement is withheld here"));
        assert!(
            locks
                .matches("~* 'password|passwd|secret|credential'")
                .count()
                == 2
        );
        let queries = redacted_query_sql("query", 500);
        assert!(queries.contains("a credential-bearing statement is withheld here"));
    }

    #[tokio::test]
    async fn literals_are_masked_in_live_query_text_before_it_is_cut() {
        let Some(dsn) = std::env::var("OWNPG_TEST_DSN")
            .ok()
            .filter(|text| !text.trim().is_empty())
        else {
            eprintln!("OWNPG_TEST_DSN is not set; the live database test is skipped");
            return;
        };
        let (client, connection) = tokio_postgres::connect(&dsn, tokio_postgres::NoTls)
            .await
            .unwrap();
        tokio::spawn(connection);
        let cases = [
            (
                "SELECT * FROM t WHERE email = 'alice@example.com' AND id = 42",
                "SELECT * FROM t WHERE email = ? AND id = ?",
            ),
            (
                "UPDATE t SET note = 'it''s' WHERE code = E'a\\'b' AND flag = B'101'",
                "UPDATE t SET note = ? WHERE code = ? AND flag = B?",
            ),
            (
                "SELECT $$sec'ret$$, $tag$x $$ y$tag$, 'cost $$'",
                "SELECT ?, ?, ?",
            ),
            (
                "SELECT * FROM t WHERE token = 'abc-cut-by-the-server",
                "SELECT * FROM t WHERE token = ?",
            ),
            (
                "SELECT * FROM t WHERE body = $body$cut by the server",
                "SELECT * FROM t WHERE body = ?",
            ),
            (
                "SELECT * FROM t1 WHERE a = $1 AND b = 0x1F AND c = 1_000.5e3 AND d = .5 LIMIT 10",
                "SELECT * FROM t1 WHERE a = $1 AND b = ? AND c = ? AND d = ? LIMIT ?",
            ),
        ];
        for (case_input, case_expected) in cases {
            let masked: String = client
                .query_one(
                    &format!("SELECT {}", masked_literals_sql("$1::text")),
                    &[&case_input],
                )
                .await
                .unwrap()
                .get(0);
            assert_eq!(masked, case_expected, "{case_input}");
        }
    }
}
