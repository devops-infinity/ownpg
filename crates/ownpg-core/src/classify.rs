use std::fmt;

use serde_json::Value;

use crate::config::{Mode, Reach};
use crate::error::{Error, Result};
use crate::newer_syntax;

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
    "SELECT lo_import('/etc/passwd')",
    "SELECT lo_export(1, '/tmp/x')",
    "SELECT * FROM dblink('host=x', 'select 1') AS t(a int)",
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
    "SELECT x.lo_import FROM unnest(ARRAY['/etc/passwd']) AS x",
    "SELECT x.dblink_connect FROM unnest(ARRAY['host=x']) AS x",
    "SELECT x.nextval FROM unnest(ARRAY['s'::regclass]) AS x",
    "EXPLAIN (ANALYZE) SELECT x.pg_terminate_backend FROM unnest(ARRAY[4242]) AS x",
];

const DENIED_FUNCTIONS: [&str; 10] = [
    "lo_import",
    "lo_export",
    "pg_terminate_backend",
    "pg_cancel_backend",
    "pg_reload_conf",
    "pg_rotate_logfile",
    "pg_file_write",
    "pg_file_unlink",
    "pg_file_rename",
    "pg_file_sync",
];

const SET_CONFIG: &str = "set_config";
const HIDDEN_SETTING: &str = "?";

const DBLINK_FUNCTIONS_WITHOUT_A_CONNECTION: [&str; 6] = [
    "dblink_build_sql_insert",
    "dblink_build_sql_update",
    "dblink_build_sql_delete",
    "dblink_get_pkey",
    "dblink_get_connections",
    "dblink_current_query",
];

const SLOT_MOVING_FUNCTIONS: [&str; 2] = [
    "pg_logical_slot_get_changes",
    "pg_logical_slot_get_binary_changes",
];

const KINDS_THAT_NAME_ANY_SCHEMA: [&str; 7] = [
    "GrantStmt",
    "CommentStmt",
    "CreateEnumStmt",
    "CreateRangeStmt",
    "CompositeTypeStmt",
    "CreateTrigStmt",
    "CreateExtensionStmt",
];

const SERVER_STATE_FUNCTIONS: [&str; 51] = [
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
    "pg_restore_extended_stats",
    "pg_clear_extended_stats",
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
    "pg_buffercache_mark_dirty",
    "pg_buffercache_mark_dirty_relation",
    "pg_buffercache_mark_dirty_all",
    "pg_create_advice_stash",
    "pg_drop_advice_stash",
    "pg_set_stashed_advice",
    "pg_start_stash_advice_worker",
    "pg_truncate_visibility_map",
    "heap_force_kill",
    "heap_force_freeze",
    "pg_stat_kcache_reset",
    "pg_qualstats_reset",
];

const WRITE_FUNCTIONS: [&str; 14] = [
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
    "pg_notify",
];

pub(crate) const SESSION_LOCK_FUNCTIONS: [&str; 7] = [
    "pg_advisory_lock",
    "pg_advisory_lock_shared",
    "pg_try_advisory_lock",
    "pg_try_advisory_lock_shared",
    "pg_advisory_unlock",
    "pg_advisory_unlock_shared",
    "pg_advisory_unlock_all",
];

const SESSION_LOCK_BEHIND_A_POOLER: &str = "a transaction pooler gives each transaction another server session, so a session lock could be neither held nor released through it; pg_advisory_xact_lock inside a pg_transaction handle works, and so does a direct connection to PostgreSQL";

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
    pub routine_bodies: Vec<String>,
    pub local_setting: Option<String>,
    pub has_dotted_name: bool,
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
    pub reach: Reach<'a>,
    pub require_qualified_names: bool,
}

pub fn statement_count(sql: &str) -> Result<usize> {
    let statements = newer_syntax::split(sql).map_err(|error| Error::StatementUnparsable {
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
    let parsed = newer_syntax::parse(sql).map_err(|error| Error::StatementUnparsable {
        file: None,
        reason: error.to_string(),
    })?;
    let tree = serde_json::to_value(&parsed.result.protobuf).map_err(|error| {
        Error::StatementUnparsable {
            file: None,
            reason: format!("the parse tree could not be read: {error}"),
        }
    })?;
    let fingerprint = parsed.fingerprint(sql);
    let sql_sha256 = crate::hash::sha256_hex(sql.trim().as_bytes());
    let normalized = parsed.normalized(sql);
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
        normalized: crate::secrets::sql_without_secrets(&kind, &normalized),
        runs_outside_transaction: false,
        explain_analyze: false,
        returning: false,
        returns_rows: false,
        cascade_targets: Vec::new(),
        routine_bodies: found.routine_bodies.clone(),
        local_setting: (kind == "VariableSetStmt")
            .then(|| body.get("name").and_then(Value::as_str))
            .flatten()
            .map(str::to_ascii_lowercase),
        has_dotted_name: found.has_dotted_name,
    };
    note_settings(&found, &mut classification);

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
        if kind == "VariableSetStmt" && body.get("is_local").and_then(Value::as_bool) == Some(true)
        {
            strongest = strongest.max(StatementClass::Write);
            continue;
        }
        if statement_kind == "TransactionStmt" && ends_a_prepared_transaction(body) {
            strongest = strongest.max(StatementClass::Write);
            continue;
        }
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

fn ends_a_prepared_transaction(body: &Value) -> bool {
    use pg_query::protobuf::TransactionStmtKind::{
        TransStmtCommitPrepared, TransStmtRollbackPrepared,
    };
    body.get("kind")
        .and_then(Value::as_i64)
        .is_some_and(|kind| {
            [TransStmtCommitPrepared, TransStmtRollbackPrepared]
                .into_iter()
                .any(|ending| i64::from(ending as i32) == kind)
        })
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

fn note_settings(found: &Findings, classification: &mut Classification) {
    let calls = found
        .functions
        .iter()
        .filter(|function| {
            function
                .rsplit('.')
                .next()
                .is_some_and(|name| name.eq_ignore_ascii_case(SET_CONFIG))
        })
        .count();
    if calls == 0 {
        return;
    }
    let are_all_local = found.settings.iter().all(|setting| setting.is_local);
    if calls != found.settings.len() || !are_all_local {
        classification.refusals.push(
            "set_config without `true` as its third argument would change the session for every later call, as SET does; pass true for the open transaction, or use pg_configure for a lasting change"
                .to_owned(),
        );
    }
    let is_path = |setting: &&Setting| {
        matches!(setting.name.as_str(), "search_path" | HIDDEN_SETTING) && !setting.is_empty_path
    };
    classification.local_setting = found
        .settings
        .iter()
        .find(is_path)
        .or_else(|| found.settings.first())
        .filter(|setting| setting.name != "search_path" || !setting.is_empty_path)
        .map(|setting| setting.name.clone());
}

enum FunctionEffect {
    Refused(&'static str),
    Writes,
}

fn effect_of(name: &str) -> Option<FunctionEffect> {
    if DENIED_FUNCTIONS.contains(&name) {
        Some(FunctionEffect::Refused("reaches outside the database"))
    } else if STATISTICS_RESET_FUNCTIONS.contains(&name)
        || SESSION_LOCK_FUNCTIONS.contains(&name)
        || TRANSACTION_LOCK_FUNCTIONS.contains(&name)
        || WRITE_FUNCTIONS.contains(&name)
        || SERVER_STATE_FUNCTIONS.contains(&name)
        || SLOT_MOVING_FUNCTIONS.contains(&name)
        || uses_a_dblink_connection(name)
        || name == SET_CONFIG
    {
        Some(FunctionEffect::Writes)
    } else {
        None
    }
}

fn uses_a_dblink_connection(name: &str) -> bool {
    name.starts_with("dblink") && !DBLINK_FUNCTIONS_WITHOUT_A_CONNECTION.contains(&name)
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) enum GivenText {
    Statement(Value),
    Schema(String),
    Hidden,
}

fn constant_text(node: &Value) -> Option<String> {
    let (kind, body) = node.pointer("/node")?.as_object()?.iter().next()?;
    match kind.as_str() {
        "AConst" => body
            .pointer("/val/Sval/sval")
            .and_then(Value::as_str)
            .map(str::to_owned),
        "TypeCast" | "NamedArgExpr" => constant_text(body.get("arg")?),
        "AExpr" if strings(body.get("name")) == ["||"] => {
            let left = constant_text(body.get("lexpr")?)?;
            Some(left + &constant_text(body.get("rexpr")?)?)
        }
        _ => None,
    }
}

fn is_constant_true(node: &Value) -> bool {
    if let Some(inner) = node.pointer("/node/TypeCast/arg") {
        return is_constant_true(inner);
    }
    node.pointer("/node/AConst/val/Boolval/boolval") == Some(&Value::Bool(true))
        || node
            .pointer("/node/AConst/val/Sval/sval")
            .and_then(Value::as_str)
            .is_some_and(|text| {
                matches!(
                    text.trim().to_ascii_lowercase().as_str(),
                    "t" | "true" | "on" | "yes" | "1"
                )
            })
}

fn single_statement(sql: &str) -> Option<Value> {
    let parsed = newer_syntax::parse(sql).ok()?;
    let tree = serde_json::to_value(&parsed.result.protobuf).ok()?;
    (tree.get("stmts").and_then(Value::as_array)?.len() == 1).then_some(tree)
}

pub(crate) fn given_texts(name: &str, args: &[Value]) -> Option<Vec<GivenText>> {
    let text = |position: usize| args.get(position).and_then(constant_text);
    let parsed = |sql: Option<String>| {
        sql.and_then(|sql| single_statement(&sql))
            .map_or(GivenText::Hidden, GivenText::Statement)
    };
    let table = |position: usize| parsed(text(position).map(|name| format!("TABLE {name}")));
    let is_number = |position: usize| {
        args.get(position)
            .is_some_and(|node| node.pointer("/node/AConst/val/Ival").is_some())
    };
    Some(match name {
        "query_to_xml" | "query_to_xmlschema" | "query_to_xml_and_xmlschema" | "ts_stat" => {
            vec![parsed(text(0))]
        }
        "ts_rewrite" if args.len() == 2 => vec![parsed(text(1))],
        "table_to_xml" | "table_to_xmlschema" | "table_to_xml_and_xmlschema" | "connectby" => {
            vec![table(0)]
        }
        "xpath_table" => vec![table(2)],
        "schema_to_xml" | "schema_to_xmlschema" | "schema_to_xml_and_xmlschema" => {
            vec![text(0).map_or(GivenText::Hidden, GivenText::Schema)]
        }
        "database_to_xml"
        | "database_to_xmlschema"
        | "database_to_xml_and_xmlschema"
        | "cursor_to_xml"
        | "cursor_to_xmlschema" => vec![GivenText::Hidden],
        name if name.starts_with("crosstab") => (0..args.len().min(2))
            .filter(|position| !is_number(*position))
            .map(|position| parsed(text(position)))
            .collect(),
        _ => return None,
    })
}

fn apply_function_classes(
    found: &Findings,
    mut strongest: StatementClass,
    classification: &mut Classification,
) -> StatementClass {
    for function in &found.functions {
        let bare = bare_name(function);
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
    strongest
}

fn finish_destructive_reason(classification: &mut Classification, found: &Findings) {
    if classification.destructive_reason.is_none() && classification.class != StatementClass::Read {
        classification.destructive_reason = found.destructive_reason.clone();
    }
    if classification.destructive_reason.is_none()
        && matches!(classification.kind.as_str(), "DoStmt" | "CallStmt")
    {
        classification.destructive_reason = Some(UNSEEN_BODY.to_owned());
    }
}

fn bare_name(function: &str) -> String {
    function
        .rsplit('.')
        .next()
        .unwrap_or(function)
        .to_ascii_lowercase()
}

impl Classification {
    #[must_use]
    pub fn names_a_session_lock(&self) -> bool {
        self.functions
            .iter()
            .any(|function| SESSION_LOCK_FUNCTIONS.contains(&bare_name(function).as_str()))
    }

    #[must_use]
    pub fn asks_only_for_its_unseen_body(&self) -> bool {
        self.destructive_reason.as_deref() == Some(UNSEEN_BODY)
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
    if scope.require_qualified_names && classification.names_a_session_lock() {
        return Err(refuse(SESSION_LOCK_BEHIND_A_POOLER.to_owned()));
    }
    if scope.reach.is_limit && classification.has_dotted_name {
        return Err(refuse(DOTTED_NAME_REFUSAL.to_owned()));
    }
    if scope.reach.is_limit
        && matches!(
            classification.local_setting.as_deref(),
            Some("search_path" | HIDDEN_SETTING)
        )
    {
        return Err(refuse(format!(
            "a local search_path would leave the schema the operator limited this server to (`{}`)",
            scope.reach.schema
        )));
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
                if !scope.reach.admits(schema)
                    && !KINDS_THAT_NAME_ANY_SCHEMA.contains(&classification.kind.as_str())
                {
                    return Err(refuse(format!(
                        "object outside scoped schema: `{}.{}` (this server serves `{}`)",
                        schema, relation.name, scope.reach.schema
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
            && !scope.reach.admits(schema)
        {
            return Err(refuse(format!(
                "function outside scoped schema: `{}.{}` (this server serves `{}`)",
                schema, qualified.name, scope.reach.schema
            )));
        }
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

pub(crate) fn explain_body(sql: &str) -> Option<Value> {
    let parsed = parse_sql(sql).ok()?;
    (parsed.kind == "ExplainStmt").then_some(parsed.body)
}

pub(crate) fn select_shape(sql: &str) -> Option<(usize, Value)> {
    let parsed = newer_syntax::parse(sql).ok()?;
    let tree = serde_json::to_value(&parsed.result.protobuf).ok()?;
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
const ALTER_DROP_COLUMN: i64 = pg_query::protobuf::AlterTableType::AtDropColumn as i64;
const ALTER_DROP_CONSTRAINT: i64 = pg_query::protobuf::AlterTableType::AtDropConstraint as i64;
const ALTER_COLUMN_TYPE: i64 = pg_query::protobuf::AlterTableType::AtAlterColumnType as i64;
const ALTER_DISABLE_ROW_SECURITY: i64 =
    pg_query::protobuf::AlterTableType::AtDisableRowSecurity as i64;
const ALTER_NO_FORCE_ROW_SECURITY: i64 =
    pg_query::protobuf::AlterTableType::AtNoForceRowSecurity as i64;

fn object_address_type(remove_type: i64) -> Option<&'static str> {
    Some(match remove_type {
        5 => "aggregate",
        8 => "collation",
        13 => "domain",
        16 => "extension",
        17 => "foreign-data wrapper",
        18 => "server",
        19 => "foreign table",
        20 => "function",
        21 => "index",
        24 => "materialized view",
        29 => "policy",
        30 => "procedure",
        31 => "publication",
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
    routine_bodies: Vec<String>,
    cte_names: Vec<String>,
    copies: Vec<CopyDetails>,
    destructive_reason: Option<String>,
    is_returning: bool,
    is_outside_transaction: bool,
    has_dotted_name: bool,
    settings: Vec<Setting>,
}

#[derive(Debug)]
struct Setting {
    name: String,
    is_local: bool,
    is_empty_path: bool,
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
        "InsertStmt" | "UpdateStmt" | "DeleteStmt" | "MergeStmt" | "NotifyStmt" | "ListenStmt"
        | "UnlistenStmt" => Verdict::Class(Write),
        "DoStmt" | "CallStmt" => Verdict::Class(Procedure),
        "VacuumStmt" | "ReindexStmt" | "ClusterStmt" | "CheckPointStmt" | "RefreshMatViewStmt"
        | "AlterSystemStmt" => Verdict::Class(Maintenance),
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
        | "DropTableSpaceStmt"
        | "CreateSubscriptionStmt"
        | "AlterSubscriptionStmt"
        | "DropSubscriptionStmt"
        | "CreateForeignServerStmt"
        | "AlterForeignServerStmt"
        | "CreateFdwStmt"
        | "AlterFdwStmt"
        | "CreateUserMappingStmt"
        | "AlterUserMappingStmt"
        | "DropUserMappingStmt"
        | "ImportForeignSchemaStmt"
        | "CreateForeignTableStmt" => Verdict::Class(Ddl),
        "CreateRoleStmt"
        | "AlterRoleStmt"
        | "AlterRoleSetStmt"
        | "DropRoleStmt"
        | "GrantStmt"
        | "GrantRoleStmt"
        | "AlterDefaultPrivilegesStmt"
        | "DropOwnedStmt"
        | "ReassignOwnedStmt" => Verdict::Class(Roles),
        "VariableSetStmt" => Verdict::Refuse(
            "SET would change the session for every later call; use SET LOCAL inside a transaction, or pg_configure for a lasting change",
        ),
        "DiscardStmt" => Verdict::Refuse("DISCARD resets session state the server relies on"),
        "LoadStmt" => Verdict::Refuse("LOAD loads code into the database server"),
        "TransactionStmt" => Verdict::Refuse(
            "transactions are managed through the pg_transaction tool; COMMIT PREPARED and ROLLBACK PREPARED run with pg_run_write",
        ),
        "DeclareCursorStmt" | "FetchStmt" | "ClosePortalStmt" => {
            Verdict::Refuse("cursors are managed by the server through paging")
        }
        "PrepareStmt" | "ExecuteStmt" | "DeallocateStmt" => {
            Verdict::Refuse("prepared statements are managed by the server")
        }
        "LockStmt" => {
            Verdict::Refuse("LOCK is not available; a transaction handle holds its own locks")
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
                if key != "ImportForeignSchemaStmt" {
                    walk(child, found);
                }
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
        "FuncCall" => {
            push_function(found, child.get("funcname"));
            record_given_texts(child, found);
        }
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
        "CopyStmt" => found.copies.push(copy_details(child)),
        "DoStmt" => {
            let bodies = child
                .get("args")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .filter_map(|option| option.pointer("/node/DefElem"))
                .filter(|option| option.get("defname").and_then(Value::as_str) == Some("as"))
                .filter_map(|option| option.pointer("/arg/node/String/sval"))
                .filter_map(Value::as_str)
                .map(str::to_owned);
            found.routine_bodies.extend(bodies);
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
        "CreateSchemaStmt" => {
            let named = child.get("schemaname").and_then(Value::as_str);
            let owner = child.pointer("/authrole/rolename").and_then(Value::as_str);
            if let Some(name) = named.filter(|name| !name.is_empty()).or(owner) {
                found.relations.push(whole_schema(name));
            }
        }
        "AlterOwnerStmt" if child.get("object_type").and_then(Value::as_i64) == Some(SCHEMA) => {
            if let Some(name) = child
                .pointer("/object/node/String/sval")
                .and_then(Value::as_str)
            {
                found.relations.push(whole_schema(name));
            }
        }
        "RenameStmt" => {
            let text = |path: &str| {
                child
                    .pointer(path)
                    .and_then(Value::as_str)
                    .filter(|text| !text.is_empty())
            };
            if child.get("rename_type").and_then(Value::as_i64) == Some(SCHEMA) {
                for name in ["/subname", "/newname"].into_iter().filter_map(text) {
                    found.relations.push(whole_schema(name));
                }
            }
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

const SCHEMA: i64 = pg_query::protobuf::ObjectType::ObjectSchema as i64;

fn whole_schema(name: &str) -> RelationName {
    RelationName {
        schema: Some(name.to_owned()),
        name: "*".to_owned(),
    }
}

fn record_given_texts(call: &Value, found: &mut Findings) {
    let names = strings(call.get("funcname"));
    let args = call
        .get("args")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or_default();
    if names.last().is_some_and(|name| name == SET_CONFIG) {
        found.settings.push(Setting {
            name: args.first().and_then(constant_text).map_or_else(
                || HIDDEN_SETTING.to_owned(),
                |name| name.to_ascii_lowercase(),
            ),
            is_local: args.get(2).is_some_and(is_constant_true),
            is_empty_path: args.get(1).and_then(constant_text).as_deref() == Some(""),
        });
        return;
    }
    if names.last().is_some_and(|name| name.starts_with("dblink")) {
        found
            .routine_bodies
            .extend(args.iter().filter_map(constant_text));
        return;
    }
    let Some(texts) = names.last().and_then(|name| given_texts(name, args)) else {
        return;
    };
    for text in texts {
        match text {
            GivenText::Statement(tree) => walk(&tree, found),
            GivenText::Schema(schema) => found.relations.push(RelationName {
                schema: Some(schema),
                name: "*".to_owned(),
            }),
            GivenText::Hidden => {}
        }
    }
}

const OBJECTS_OF_THE_DATABASE: [i64; 7] = [
    pg_query::protobuf::ObjectType::ObjectAccessMethod as i64,
    pg_query::protobuf::ObjectType::ObjectEventTrigger as i64,
    pg_query::protobuf::ObjectType::ObjectExtension as i64,
    pg_query::protobuf::ObjectType::ObjectFdw as i64,
    pg_query::protobuf::ObjectType::ObjectForeignServer as i64,
    pg_query::protobuf::ObjectType::ObjectLanguage as i64,
    pg_query::protobuf::ObjectType::ObjectPublication as i64,
];

const OBJECTS_NAMED_UNDER_A_TABLE: [i64; 5] = [
    pg_query::protobuf::ObjectType::ObjectColumn as i64,
    pg_query::protobuf::ObjectType::ObjectTabconstraint as i64,
    pg_query::protobuf::ObjectType::ObjectTrigger as i64,
    pg_query::protobuf::ObjectType::ObjectPolicy as i64,
    pg_query::protobuf::ObjectType::ObjectRule as i64,
];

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
                || (key == "ReindexStmt" && is_whole_reindex(child))
            {
                found.is_outside_transaction = true;
            }
        }
        "PartitionCmd" if child.get("concurrent").and_then(Value::as_bool) == Some(true) => {
            found.is_outside_transaction = true;
        }
        "ClusterStmt" => {
            let is_concurrent =
                option_value(child, "params", "concurrently").is_some_and(|given| !is_off(&given));
            found.is_outside_transaction |=
                is_concurrent || child.get("relation").is_none_or(Value::is_null);
        }
        "AlterDatabaseStmt" => {
            if child
                .get("options")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .any(|option| {
                    option
                        .pointer("/node/DefElem/defname")
                        .and_then(Value::as_str)
                        == Some("tablespace")
                })
            {
                found.is_outside_transaction = true;
            }
        }
        "TransactionStmt" if ends_a_prepared_transaction(child) => {
            found.is_outside_transaction = true;
        }
        "VacuumStmt"
        | "CreatedbStmt"
        | "CreateTableSpaceStmt"
        | "DropTableSpaceStmt"
        | "AlterSystemStmt" => {
            found.is_outside_transaction = true;
            if key == "DropTableSpaceStmt" {
                note_destructive(found, "DROP TABLESPACE removes a tablespace");
            }
        }
        "CreateSubscriptionStmt" => {
            let is_off = |name| {
                option_value(child, "options", name).is_some_and(|option_node| is_off(&option_node))
            };
            found.is_outside_transaction |= !is_off("connect") && !is_off("create_slot");
        }
        "AlterSubscriptionStmt" => {
            found.is_outside_transaction |= alters_the_publisher(child);
        }
        "DropSubscriptionStmt" => {
            found.is_outside_transaction = true;
            note_destructive(
                found,
                "DROP SUBSCRIPTION ends the replication and drops its slot on the publisher",
            );
        }
        "DropUserMappingStmt" => {
            note_destructive(
                found,
                "DROP USER MAPPING removes a login for a foreign server",
            );
        }
        "ImportForeignSchemaStmt" => {
            if let Some(schema) = child.get("local_schema").and_then(Value::as_str) {
                found.relations.push(whole_schema(schema));
            }
        }
        _ => record_destructive_key(key, child, found),
    }
}

fn option_value(statement: &Value, list: &str, name: &str) -> Option<Value> {
    statement
        .get(list)?
        .as_array()?
        .iter()
        .filter_map(|option| option.pointer("/node/DefElem"))
        .find(|option| {
            option
                .get("defname")
                .and_then(Value::as_str)
                .is_some_and(|given| given.eq_ignore_ascii_case(name))
        })
        .map(|option| option.get("arg").cloned().unwrap_or(Value::Null))
}

fn is_off(argument: &Value) -> bool {
    argument_is_false(Some(argument))
}

fn alters_the_publisher(statement: &Value) -> bool {
    use pg_query::protobuf::AlterSubscriptionType as Kind;
    let kind = statement
        .get("kind")
        .and_then(Value::as_i64)
        .and_then(|kind| i32::try_from(kind).ok())
        .and_then(|kind| Kind::try_from(kind).ok());
    match kind {
        Some(Kind::AlterSubscriptionRefresh) => true,
        Some(
            Kind::AlterSubscriptionSetPublication
            | Kind::AlterSubscriptionAddPublication
            | Kind::AlterSubscriptionDropPublication,
        ) => !option_value(statement, "options", "refresh")
            .is_some_and(|option_node| is_off(&option_node)),
        Some(Kind::AlterSubscriptionOptions) => {
            option_value(statement, "options", "failover").is_some()
                || option_value(statement, "options", "two_phase").is_some()
        }
        _ => false,
    }
}

fn is_whole_reindex(statement: &Value) -> bool {
    use pg_query::protobuf::ReindexObjectType::{
        ReindexObjectDatabase, ReindexObjectSchema, ReindexObjectSystem,
    };
    let kind = statement.get("kind").and_then(Value::as_i64);
    [
        ReindexObjectSchema,
        ReindexObjectSystem,
        ReindexObjectDatabase,
    ]
    .into_iter()
    .any(|whole| kind == Some(whole as i64))
}

fn record_destructive_key(key: &str, child: &Value, found: &mut Findings) {
    match key {
        "DropStmt" => {
            if child.get("concurrent").and_then(Value::as_bool) == Some(true) {
                found.is_outside_transaction = true;
            }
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
        _ => {}
    }
}

fn note_destructive(found: &mut Findings, reason: &str) {
    if found.destructive_reason.is_none() {
        found.destructive_reason = Some(reason.to_owned());
    }
}

const UNSEEN_BODY: &str = "nobody can see before the run what its body changes";

const DOTTED_NAME_REFUSAL: &str = "a quoted identifier that contains a dot cannot be checked against the schema the operator limited this server to, so it is refused";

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
    if statement.get("remove_type").and_then(Value::as_i64) == Some(SCHEMA) {
        return object
            .pointer("/node/String/sval")
            .and_then(Value::as_str)
            .map(whole_schema);
    }
    let is_of_the_database = statement
        .get("remove_type")
        .and_then(Value::as_i64)
        .is_some_and(|kind| OBJECTS_OF_THE_DATABASE.contains(&kind));
    if is_of_the_database {
        return None;
    }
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
    if is_constant_expression(node) {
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

fn is_constant_expression(node: &Value) -> bool {
    if node.pointer("/node/AConst").is_some() {
        return true;
    }
    if let Some(cast) = node.pointer("/node/TypeCast") {
        return cast.get("arg").is_some_and(is_constant_expression);
    }
    if let Some(expr) = node.pointer("/node/AExpr") {
        let left = expr.get("lexpr");
        let right = expr.get("rexpr");
        return left.is_none_or(is_constant_expression) && right.is_none_or(is_constant_expression);
    }
    if let Some(expr) = node.pointer("/node/BoolExpr") {
        return expr
            .get("args")
            .and_then(Value::as_array)
            .is_some_and(|args| args.iter().all(is_constant_expression));
    }
    false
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
        ALTER_DISABLE_ROW_SECURITY => {
            Some("ALTER TABLE ... DISABLE ROW LEVEL SECURITY removes a row access boundary")
        }
        ALTER_NO_FORCE_ROW_SECURITY => Some(
            "ALTER TABLE ... NO FORCE ROW LEVEL SECURITY removes the row access boundary of the owner",
        ),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::error::ErrorId;

    const SCOPE: SchemaScope<'static> = SchemaScope {
        reach: Reach::limited_to("app"),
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
    fn row_locks_and_advisory_locks_are_writes_that_still_need_reads() {
        for sql in [
            "SELECT * FROM orders FOR UPDATE",
            "SELECT * FROM orders FOR SHARE SKIP LOCKED",
            "SELECT * FROM (SELECT * FROM orders FOR NO KEY UPDATE) AS locked",
            "SELECT pg_advisory_xact_lock(1)",
            "SELECT pg_try_advisory_xact_lock_shared(1, 2)",
            "SELECT pg_advisory_lock(1)",
            "SELECT PG_CATALOG.PG_TRY_ADVISORY_LOCK(1, 2)",
            "SELECT pg_advisory_unlock_all()",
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
    fn notifications_are_writes_and_a_sleep_is_a_read() {
        for sql in [
            "SELECT pg_notify('chan', 'x')",
            "NOTIFY chan, 'x'",
            "LISTEN chan",
            "UNLISTEN *",
        ] {
            refused(sql, Mode::ReadOnly);
            assert_eq!(allowed(sql, Mode::ReadWrite).class, StatementClass::Write);
        }
        for sql in ["SELECT pg_sleep(1)", "SELECT pg_sleep_for('1 second')"] {
            assert_eq!(allowed(sql, Mode::ReadOnly).class, StatementClass::Read);
        }
    }

    #[test]
    fn a_session_lock_cannot_pass_a_transaction_pooler_and_a_transaction_lock_can() {
        let pooled = SchemaScope {
            reach: Reach::limited_to("app"),
            require_qualified_names: true,
        };
        let refused = authorize(
            &classify_ok("SELECT pg_advisory_lock(1)"),
            Mode::ReadWrite,
            &pooled,
        )
        .unwrap_err();
        assert!(
            refused.to_string().contains("transaction pooler"),
            "{refused}"
        );
        authorize(
            &classify_ok("SELECT pg_advisory_xact_lock(1)"),
            Mode::ReadWrite,
            &pooled,
        )
        .unwrap();
    }

    #[test]
    fn reading_a_server_file_is_a_read_and_writing_one_stays_refused() {
        for sql in [
            "SELECT pg_read_file('postgresql.conf')",
            "SELECT PG_CATALOG.PG_READ_BINARY_FILE('x')",
            "SELECT * FROM pg_ls_dir('.')",
            "SELECT * FROM pg_stat_file('x')",
            "SELECT * FROM pg_ls_logdir()",
            "SELECT * FROM pg_ls_waldir()",
            "SELECT * FROM pg_ls_tmpdir()",
            "SELECT * FROM pg_ls_archive_statusdir()",
            "SELECT * FROM pg_ls_logicalsnapdir()",
            "SELECT * FROM pg_ls_logicalmapdir()",
            "SELECT * FROM pg_ls_replslotdir('s')",
            "SELECT * FROM pg_ls_summariesdir()",
            "SELECT pg_file_read('x', 0, 10)",
            "SELECT pg_file_length('x')",
            "SELECT * FROM pg_logdir_ls() AS entry(at timestamp, name text)",
            "SELECT x.pg_read_file FROM unnest(ARRAY['x']) AS x",
            "EXPLAIN SELECT pg_read_file('x')",
        ] {
            assert_eq!(
                allowed(sql, Mode::ReadOnly).class,
                StatementClass::Read,
                "{sql}"
            );
        }
        for sql in [
            "SELECT pg_file_write('x', 'y', false)",
            "SELECT pg_file_unlink('x')",
            "SELECT pg_file_rename('x', 'y')",
            "SELECT pg_file_sync('x')",
            "SELECT lo_import('/etc/passwd')",
            "SELECT lo_export(1, '/tmp/x')",
        ] {
            let message = refused(sql, Mode::ReadWrite);
            assert!(message.contains("outside the database"), "{sql}: {message}");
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
            "SELECT lo_import('x')",
            "SELECT * FROM other.customers",
            "LOCK TABLE orders",
            "PREPARE p AS SELECT 1",
        ] {
            refused(sql, Mode::ReadWrite);
        }
    }

    #[test]
    fn a_server_setting_and_a_local_one_run_where_writing_is_allowed_and_a_session_one_never() {
        let system = allowed("ALTER SYSTEM SET work_mem = '1GB'", Mode::ReadWrite);
        assert_eq!(system.class, StatementClass::Maintenance);
        assert!(system.runs_outside_transaction);
        let local = allowed("SET LOCAL work_mem = '1GB'", Mode::ReadWrite);
        assert_eq!(local.class, StatementClass::Write);
        assert_eq!(local.local_setting.as_deref(), Some("work_mem"));
        for sql in [
            "ALTER SYSTEM SET work_mem = '1GB'",
            "SET LOCAL work_mem = '1GB'",
        ] {
            refused(sql, Mode::ReadOnly);
        }
        refused("SET work_mem = '1GB'", Mode::ReadWrite);
        refused("SET LOCAL search_path = other", Mode::ReadWrite);
        let open = SchemaScope {
            reach: Reach {
                schema: "app",
                is_limit: false,
            },
            require_qualified_names: false,
        };
        for sql in [
            "SET LOCAL search_path = other",
            "SELECT * FROM other.t",
            "DROP SCHEMA other",
        ] {
            authorize(&classify_ok(sql), Mode::ReadWrite, &open).unwrap();
        }
    }

    #[test]
    fn a_schema_statement_is_held_to_the_limit_of_the_operator() {
        for sql in [
            "CREATE SCHEMA other",
            "CREATE SCHEMA AUTHORIZATION other",
            "DROP SCHEMA app, other",
            "ALTER SCHEMA app RENAME TO other",
            "ALTER SCHEMA other OWNER TO app",
        ] {
            let message = refused(sql, Mode::ReadWrite);
            assert!(
                message.contains("outside scoped schema"),
                "{sql}: {message}"
            );
        }
        allowed("CREATE SCHEMA app", Mode::ReadWrite);
        allowed("DROP SCHEMA app CASCADE", Mode::ReadWrite);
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
            (
                "ALTER TABLE orders ALTER COLUMN a TYPE int USING a::int",
                "USING",
            ),
            (
                "ALTER TABLE orders DISABLE ROW LEVEL SECURITY",
                "removes a row access boundary",
            ),
            (
                "ALTER TABLE orders NO FORCE ROW LEVEL SECURITY",
                "row access boundary of the owner",
            ),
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
            "ALTER TABLE orders SET UNLOGGED",
            "ALTER TABLE orders DETACH PARTITION p",
            "ALTER TABLE orders ENABLE ROW LEVEL SECURITY",
            "ALTER TABLE orders FORCE ROW LEVEL SECURITY",
            "CREATE PUBLICATION p FOR ALL TABLES",
            "ALTER PUBLICATION p SET TABLE orders",
            "ALTER PUBLICATION p DROP TABLE orders",
            "REASSIGN OWNED BY a TO b",
            "CREATE FUNCTION app.f() RETURNS int LANGUAGE sql AS $$ SELECT 1 $$",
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
    fn a_quoted_name_with_a_dot_is_refused_only_under_a_limit() {
        for sql in [
            "SELECT other.\"app.f\"()",
            "CREATE FUNCTION app.\"a.b\"() RETURNS int LANGUAGE sql AS 'SELECT 1'",
        ] {
            let message = refused(sql, Mode::ReadWrite);
            assert!(message.contains("contains a dot"), "{message}");
            authorize(&classify_ok(sql), Mode::ReadWrite, &NO_LIMIT).unwrap();
        }
    }

    const NO_LIMIT: SchemaScope<'static> = SchemaScope {
        reach: Reach {
            schema: "app",
            is_limit: false,
        },
        require_qualified_names: false,
    };

    #[test]
    fn set_config_runs_like_set_local_when_the_call_says_so() {
        let local = allowed(
            "SELECT set_config('app.user_id', '42', true)",
            Mode::ReadWrite,
        );
        assert_eq!(local.class, StatementClass::Write);
        assert_eq!(local.local_setting.as_deref(), Some("app.user_id"));
        refused(
            "SELECT set_config('app.user_id', '42', true)",
            Mode::ReadOnly,
        );
        for sql in [
            "SELECT set_config('app.user_id', '42', false)",
            "SELECT set_config('app.user_id', '42', a) FROM app.t",
            "SELECT set_config('a.b', '1', true), pg_catalog.set_config('a.b', '1', false)",
            "SELECT (x).set_config FROM app.t x",
        ] {
            let message = refused(sql, Mode::ReadWrite);
            assert!(message.contains("third argument"), "{sql}: {message}");
        }
        for sql in [
            "SELECT set_config('search_path', 'other', true)",
            "SELECT set_config('search' || '_path', 'other', true)",
            "SELECT set_config(a, 'other', true) FROM app.t",
        ] {
            let message = refused(sql, Mode::ReadWrite);
            assert!(message.contains("search_path"), "{sql}: {message}");
            authorize(&classify_ok(sql), Mode::ReadWrite, &NO_LIMIT).unwrap();
        }
        allowed(
            "SELECT pg_catalog.set_config('search_path', '', true)",
            Mode::ReadWrite,
        );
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
        ] {
            assert!(
                classify_ok(sql).asks_only_for_its_unseen_body(),
                "{sql} was not flagged even though the classifier cannot see inside its body"
            );
        }
    }

    #[test]
    fn statements_that_cannot_run_inside_a_transaction_are_marked() {
        assert!(classify_ok("CREATE INDEX CONCURRENTLY i ON orders (a)").runs_outside_transaction);
        assert!(classify_ok("REINDEX TABLE CONCURRENTLY orders").runs_outside_transaction);
        assert!(classify_ok("VACUUM orders").runs_outside_transaction);
        for sql in ["COMMIT PREPARED 'a'", "ROLLBACK PREPARED 'a'"] {
            let ending = classify_ok(sql);
            assert_eq!(ending.class, StatementClass::Write, "{sql}");
            assert!(ending.refusals.is_empty() && ending.runs_outside_transaction);
        }
        for sql in ["COMMIT", "PREPARE TRANSACTION 'a'", "BEGIN"] {
            assert!(!classify_ok(sql).refusals.is_empty(), "{sql}");
        }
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
        refused("EXPLAIN SELECT lo_import('x')", Mode::ReadWrite);
    }

    #[test]
    fn a_pooled_scope_requires_qualified_names() {
        let scope = SchemaScope {
            reach: Reach::limited_to("app"),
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
    fn a_filter_that_names_no_column_asks_for_nothing_and_a_constant_one_still_does() {
        for sql in [
            "DELETE FROM orders WHERE length('a') = 1",
            "DELETE FROM orders WHERE random() < 0.5",
            "UPDATE orders SET a = 1 WHERE EXISTS (SELECT 1)",
            "DELETE FROM orders WHERE now() > '2020-01-01'",
        ] {
            assert_eq!(classify_ok(sql).destructive_reason, None, "{sql}");
        }
        for sql in [
            "DELETE FROM orders",
            "DELETE FROM orders WHERE true",
            "DELETE FROM orders WHERE 1 = 1",
            "UPDATE orders SET a = 1",
        ] {
            assert!(classify_ok(sql).destructive_reason.is_some(), "{sql}");
        }
    }

    #[test]
    fn a_grant_a_comment_a_type_a_trigger_or_an_extension_may_name_another_schema() {
        for sql in [
            "GRANT SELECT ON ALL TABLES IN SCHEMA other TO r",
            "GRANT SELECT ON other.t TO r",
            "GRANT USAGE ON SCHEMA other TO r",
            "GRANT EXECUTE ON FUNCTION other.f() TO r",
            "COMMENT ON TABLE other.t IS 'x'",
            "COMMENT ON COLUMN other.t.a IS 'x'",
            "COMMENT ON SCHEMA other IS 'x'",
            "CREATE TYPE other.mood AS ENUM ('a')",
            "CREATE TYPE other.address AS (street text)",
            "CREATE EXTENSION hstore SCHEMA other",
            "CREATE TRIGGER t BEFORE INSERT ON app.orders FOR EACH ROW EXECUTE FUNCTION other.f()",
            "GRANT SELECT ON ALL TABLES IN SCHEMA app TO r",
            "GRANT r TO s",
            "COMMENT ON TABLE app.t IS 'x'",
            "CREATE TYPE mood AS ENUM ('a')",
        ] {
            allowed(sql, Mode::ReadWrite);
            refused(sql, Mode::ReadOnly);
        }
        let message = refused("CREATE TABLE other.t (id int)", Mode::ReadWrite);
        assert!(message.contains("scoped schema"), "{message}");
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
    fn a_write_to_a_system_catalog_or_a_settings_view_is_a_plain_write() {
        for sql in [
            "UPDATE pg_settings SET setting = '64MB' WHERE name = 'work_mem'",
            "UPDATE pg_catalog.pg_settings SET setting = '0' WHERE name = 'statement_timeout'",
            "DELETE FROM pg_catalog.pg_class WHERE oid = 1",
            "COPY pg_catalog.pg_class FROM STDIN",
        ] {
            refused(sql, Mode::ReadOnly);
            assert_eq!(allowed(sql, Mode::ReadWrite).class, StatementClass::Write);
        }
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
    fn a_function_that_runs_text_is_a_read_and_its_literal_is_held_to_the_same_rules() {
        for sql in [
            "SELECT query_to_xml('SELECT * FROM app.orders', true, false, '')",
            "SELECT query_to_xml('SELECT * FROM ' || $1, true, false, '')",
            "SELECT pg_catalog.table_to_xml('app.orders', true, false, '')",
            "SELECT database_to_xml(true, false, '')",
            "SELECT * FROM crosstab('SELECT a, b, c FROM app.t') AS t(a text, b text)",
            "SELECT * FROM crosstab('SELECT a, b, c FROM app.t', 2) AS t(a text, b text)",
            "SELECT * FROM connectby('app.tree', 'id', 'parent', '1', 0) AS t(id int, parent int, level int)",
            "SELECT * FROM ts_stat('SELECT v FROM app.docs')",
            "SELECT ts_rewrite('a & b'::tsquery, 'SELECT t, s FROM app.aliases')",
            "SELECT * FROM xpath_table('id', 'doc', 'app.docs', '/a', 'true') AS t(id int, a text)",
            "SELECT * FROM pg_logical_slot_peek_changes('s', NULL, NULL)",
            "SELECT dblink_get_connections()",
        ] {
            assert_eq!(
                allowed(sql, Mode::ReadOnly).class,
                StatementClass::Read,
                "{sql}"
            );
            allowed(sql, Mode::ReadWrite);
        }
        for (sql, rule) in [
            (
                "SELECT query_to_xml('SELECT * FROM other.customers', true, false, '')",
                "outside scoped schema",
            ),
            (
                "SELECT query_to_xml('SELECT * FROM ' || 'other.customers', true, false, '')",
                "outside scoped schema",
            ),
            (
                "SELECT table_to_xml('other.customers', true, false, '')",
                "outside scoped schema",
            ),
            (
                "SELECT schema_to_xml('other', true, false, '')",
                "outside scoped schema",
            ),
            (
                "SELECT query_to_xml('SELECT lo_import(''/etc/passwd'')', true, false, '')",
                "lo_import",
            ),
        ] {
            let message = refused(sql, Mode::ReadWrite);
            assert!(message.contains(rule), "{sql}: {message}");
        }
    }

    #[test]
    fn a_function_that_writes_past_a_read_only_transaction_needs_a_write_mode() {
        for sql in [
            "SELECT * FROM dblink('host=x', 'select 1') AS t(a int)",
            "SELECT dblink_connect('c', 'host=x')",
            "SELECT dblink_exec('c', 'DELETE FROM t')",
            "SELECT dblink_get_result('c')",
            "SELECT * FROM pg_logical_slot_get_changes('s', NULL, NULL)",
            "SELECT query_to_xml('DELETE FROM app.t WHERE id = 1 RETURNING id', true, false, '')",
            "SELECT pg_promote()",
            "SELECT nextval('app.s')",
            "SELECT setval('app.s', 1)",
        ] {
            refused(sql, Mode::ReadOnly);
            assert_eq!(
                allowed(sql, Mode::ReadWrite).class,
                StatementClass::Write,
                "{sql}"
            );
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
