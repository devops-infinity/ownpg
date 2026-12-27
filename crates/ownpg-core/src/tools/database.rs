use futures_util::future::BoxFuture;
use rmcp::model::JsonObject;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::json;

use super::catalog::read_column;
use super::change::{
    self, Change, Probe, Report, RequiredPrivilege, RunOptions, Statement, TypedCall, Undo,
    membership_privilege, next_call, no_undo, undo_with,
};
use super::ddl::{Missing, Toggle, if_exists_clause, parse_integer};
use super::write::DryRun;
use super::{AuditFacts, Call, Outcome, Route, ToolFailure, ToolOutput, route, text_rows};
use crate::error::{Error, HandleTrouble, Result};
use crate::render::{quote_identifier, quote_literal, validate_identifier};
use crate::shape::UNTRUSTED_NOTICE;
use crate::tool_specs;

const DESCRIPTION: &str = "Manage the databases of the server. list shows every database with its owner, encoding, locale, size, limit, and sessions. create makes one, with an owner, a template, an encoding, a locale, and a connection limit. copy makes new_name from name with all its content. rename, alter (owner, connection limit, template mark, whether it accepts connections, tablespace), and drop change one. alter with only the name records a changed collation version, which an operating system upgrade leaves behind; rebuild the indexes on text first. PostgreSQL cannot copy, rename, move, or drop a database that has sessions or prepared transactions: the answer names them, with the call that ends each one, and drop takes force: true to end the sessions itself. list marks a database that a cut-off drop left invalid; only a drop is left for it. A drop needs confirm. pg_configure sets a setting for one database. Every change answers with a check of its own, the call that undoes it, and useful next calls.";

const FALLBACK_DATABASES: [&str; 2] = ["postgres", "template1"];
const LISTED_SESSIONS: i64 = 20;
const IN_USE_STATE: &str = "55006";
const INVALID_DATABASE_LIMIT: i64 = -2;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum DatabaseOperation {
    List,
    Create,
    Copy,
    Rename,
    Alter,
    Drop,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct DatabaseArgs {
    pub operation: DatabaseOperation,
    #[serde(default)]
    #[schemars(description = "The database. copy: the one to copy from. Empty for list.")]
    pub name: String,
    #[serde(default)]
    #[schemars(description = "copy and rename: the new name.")]
    pub new_name: String,
    #[serde(default)]
    #[schemars(description = "create, copy, and alter: the role that owns the database.")]
    pub owner: String,
    #[serde(default)]
    #[schemars(
        description = "create: the database to start from. Empty uses template1, or template0 when an encoding or a locale is given, because only template0 takes another one."
    )]
    pub template: String,
    #[serde(default)]
    #[schemars(description = "create: the character set, such as UTF8.")]
    pub encoding: String,
    #[serde(default)]
    #[schemars(description = "create: the locale, such as en_US.UTF-8 or C.")]
    pub locale: String,
    #[serde(default)]
    #[schemars(
        description = "create: libc, icu (PostgreSQL 15 and later), or builtin (PostgreSQL 17 and later). icu reads its locale from icu_locale."
    )]
    pub locale_provider: String,
    #[serde(default)]
    #[schemars(description = "create: the ICU locale, such as en-US (PostgreSQL 15 and later).")]
    pub icu_locale: String,
    #[serde(default)]
    #[schemars(description = "create, copy, and alter: the default tablespace.")]
    pub tablespace: String,
    #[serde(default)]
    #[schemars(description = "create, copy, and alter: sessions allowed as text; -1 is no limit.")]
    pub connection_limit: String,
    #[serde(default)]
    #[schemars(description = "create and alter: whether roles with CREATEDB may copy it.")]
    pub is_template: Toggle,
    #[serde(default)]
    #[schemars(description = "create and alter: whether anyone can connect to it.")]
    pub allow_connections: Toggle,
    #[serde(default)]
    #[schemars(description = "drop: end the sessions in the database first.")]
    pub force: bool,
    #[serde(default)]
    #[schemars(description = "drop: a missing database is no error.")]
    pub if_exists: bool,
    #[serde(default = "default_timeout")]
    #[schemars(description = "Seconds before the statement is cancelled (default 3600).")]
    pub timeout_seconds: u64,
    #[serde(default)]
    pub dry_run: bool,
    #[serde(default)]
    pub confirm: bool,
}

const fn default_timeout() -> u64 {
    3_600
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, JsonSchema)]
pub struct DatabaseRow {
    pub name: String,
    pub owner: String,
    pub encoding: String,
    pub locale: String,
    pub locale_provider: String,
    pub is_template: bool,
    pub allow_connections: bool,
    pub connection_limit: i64,
    #[schemars(
        description = "True when a drop was cut off or runs right now: nobody can connect, and only a drop is left."
    )]
    pub is_invalid: bool,
    pub tablespace: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub size_bytes: Option<i64>,
    pub session_count: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub comment: Option<String>,
    pub is_served: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, JsonSchema)]
pub struct DatabaseList {
    pub databases: Vec<DatabaseRow>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub notes: Vec<String>,
    #[serde(rename = "nextCalls", skip_serializing_if = "Vec::is_empty")]
    pub next_calls: Vec<TypedCall>,
    pub notice: &'static str,
}

#[derive(Debug, Clone, PartialEq, Serialize, JsonSchema)]
#[serde(untagged)]
pub enum DatabaseOutput {
    List(DatabaseList),
    Change(Box<Change>),
    DryRun(DryRun),
}

const LIST_SQL: &str = "SELECT d.datname::text, pg_catalog.pg_get_userbyid(d.datdba)::text, \
    pg_catalog.pg_encoding_to_char(d.encoding)::text, d.datcollate::text, \
    CASE coalesce(pg_catalog.to_jsonb(d)->>'datlocprovider', 'c') WHEN 'c' THEN 'libc' WHEN 'i' THEN 'icu' WHEN 'b' THEN 'builtin' ELSE 'other' END, \
    d.datistemplate, d.datallowconn, d.datconnlimit::int8, t.spcname::text, \
    CASE WHEN pg_catalog.has_database_privilege(d.oid, 'CONNECT') OR pg_catalog.pg_has_role('pg_read_all_stats', 'MEMBER') \
         THEN pg_catalog.pg_database_size(d.oid) END, \
    (SELECT count(*) FROM pg_catalog.pg_stat_activity a WHERE a.datid = d.oid), \
    pg_catalog.shobj_description(d.oid, 'pg_database') \
    FROM pg_catalog.pg_database d JOIN pg_catalog.pg_tablespace t ON t.oid = d.dattablespace \
    WHERE $1 = '' OR d.datname = $1 ORDER BY d.datname";

async fn read_databases(call: &Call, name: &str) -> Result<Vec<DatabaseRow>> {
    let named = name.to_owned();
    let rows = call.engine().catalog_rows(LIST_SQL, &[&named]).await?;
    rows.iter()
        .map(|row| {
            let name: String = read_column(row, 0)?;
            let connection_limit: i64 = read_column(row, 7)?;
            Ok(DatabaseRow {
                is_served: call.context.databases.is_served(&name),
                name,
                owner: read_column(row, 1)?,
                encoding: read_column(row, 2)?,
                locale: read_column(row, 3)?,
                locale_provider: read_column(row, 4)?,
                is_template: read_column(row, 5)?,
                allow_connections: read_column(row, 6)?,
                connection_limit,
                is_invalid: connection_limit == INVALID_DATABASE_LIMIT,
                tablespace: read_column(row, 8)?,
                size_bytes: read_column(row, 9)?,
                session_count: read_column(row, 10)?,
                comment: read_column(row, 11)?,
            })
        })
        .collect()
}

async fn require_database(call: &Call, name: &str) -> Result<DatabaseRow> {
    read_databases(call, name)
        .await?
        .into_iter()
        .next()
        .ok_or_else(|| Error::ArgumentInvalid {
            argument: "name".to_owned(),
            detail: format!("this server has no database `{name}`"),
        })
}

fn invalid_note(name: &str) -> String {
    format!(
        "the database `{name}` is invalid, because a drop of it was cut off, or runs right now; nobody can connect to it, nothing in it can be read or copied, and only a drop is left"
    )
}

fn finish_the_drop(call: &Call, name: &str) -> Option<TypedCall> {
    next_call(
        call,
        tool_specs::PG_DATABASE.name,
        json!({"operation": "drop", "name": name}),
        "finishes a drop that was cut off; when another session drops it now, it is gone already",
    )
}

fn with_the_drop_of_an_invalid_one(
    call: &Call,
    failure: ToolFailure,
    database: &DatabaseRow,
) -> ToolFailure {
    if !database.is_invalid {
        return failure;
    }
    let calls = change::as_values([finish_the_drop(call, &database.name)]);
    failure
        .with_note(format!("In short, {}.", invalid_note(&database.name)))
        .with_next_calls(calls)
}

async fn list_databases(call: &Call) -> Outcome {
    let databases = read_databases(call, "").await?;
    let rows = databases
        .iter()
        .map(|database| {
            vec![
                Some(database.name.clone()),
                Some(database.owner.clone()),
                Some(database.encoding.clone()),
                Some(database.locale.clone()),
                Some(database.connection_limit.to_string()),
                database.size_bytes.map(|size| size.to_string()),
                Some(database.session_count.to_string()),
                Some(
                    if database.is_served {
                        "served"
                    } else if database.is_invalid {
                        "invalid"
                    } else {
                        ""
                    }
                    .to_owned(),
                ),
            ]
        })
        .collect();
    let mut text = text_rows(
        &[
            ("name", "text"),
            ("owner", "text"),
            ("encoding", "text"),
            ("locale", "text"),
            ("connection_limit", "int8"),
            ("size_bytes", "int8"),
            ("session_count", "int8"),
            ("role", "text"),
        ],
        rows,
        None,
        None,
    );
    let facts = AuditFacts {
        operation: Some("list".to_owned()),
        row_count: Some(databases.len() as u64),
        ..AuditFacts::default()
    };
    let invalid = || databases.iter().filter(|database| database.is_invalid);
    let notes: Vec<String> = invalid()
        .map(|database| invalid_note(&database.name))
        .collect();
    let next_calls: Vec<TypedCall> = invalid()
        .filter_map(|database| finish_the_drop(call, &database.name))
        .collect();
    for note in &notes {
        text.push_str(&format!("note: {note}\n"));
    }
    change::push_next_calls(&mut text, &next_calls);
    let database_list = DatabaseList {
        databases,
        notes,
        next_calls,
        notice: UNTRUSTED_NOTICE,
    };
    Ok(ToolOutput::structured(&database_list, text)?
        .with_facts(facts)
        .into())
}

fn limit_option(text: &str) -> Result<Option<String>> {
    Ok(parse_integer("connection_limit", text)?
        .map(|limit| format!("CONNECTION LIMIT {}", limit.max(-1))))
}

fn mark_options(args: &DatabaseArgs) -> Result<Vec<String>> {
    let mut options = Vec::new();
    if let Some(is_open) = args.allow_connections.as_bool() {
        options.push(format!("ALLOW_CONNECTIONS {is_open}"));
    }
    options.extend(limit_option(&args.connection_limit)?);
    if let Some(is_template) = args.is_template.as_bool() {
        options.push(format!("IS_TEMPLATE {is_template}"));
    }
    Ok(options)
}

fn create_sql(args: &DatabaseArgs, name: &str, template: &str) -> Result<String> {
    let mut options = Vec::new();
    for (argument, keyword, text) in [
        ("owner", "OWNER", args.owner.trim()),
        ("template", "TEMPLATE", template),
        ("tablespace", "TABLESPACE", args.tablespace.trim()),
    ] {
        if !text.is_empty() {
            validate_identifier(argument, text)?;
            options.push(format!("{keyword} = {}", quote_identifier(text)));
        }
    }
    for (keyword, text) in [
        ("ENCODING", args.encoding.trim()),
        ("LOCALE", args.locale.trim()),
        ("ICU_LOCALE", args.icu_locale.trim()),
    ] {
        if !text.is_empty() {
            options.push(format!("{keyword} = {}", quote_literal(text)));
        }
    }
    match args.locale_provider.trim().to_ascii_lowercase().as_str() {
        "" => {}
        provider @ ("libc" | "icu" | "builtin") => {
            options.push(format!("LOCALE_PROVIDER = {provider}"));
        }
        other => {
            return Err(Error::ArgumentInvalid {
                argument: "locale_provider".to_owned(),
                detail: format!("`{other}` is not libc, icu, or builtin"),
            });
        }
    }
    options.extend(mark_options(args)?);
    let with = if options.is_empty() { "" } else { " WITH " };
    Ok(format!(
        "CREATE DATABASE {}{with}{}",
        quote_identifier(name),
        options.join(" ")
    ))
}

fn has_own_locale(args: &DatabaseArgs) -> bool {
    [
        &args.encoding,
        &args.locale,
        &args.locale_provider,
        &args.icu_locale,
    ]
    .iter()
    .any(|text| !text.trim().is_empty())
}

fn exists_probe(name: &str, is_there: bool) -> Probe {
    Probe {
        sql: format!(
            "SELECT count(*)::text FROM pg_catalog.pg_database WHERE datname = {}",
            quote_literal(name)
        ),
        expected: Some(if is_there { "1" } else { "0" }.to_owned()),
        detail: if is_there {
            format!("pg_database lists `{name}`")
        } else {
            format!("pg_database no longer lists `{name}`")
        },
    }
}

fn createdb_privilege(role: &str) -> RequiredPrivilege {
    RequiredPrivilege {
        needed: "the CREATEDB attribute".to_owned(),
        statement: format!("ALTER ROLE {} CREATEDB", quote_identifier(role)),
    }
}

fn ownership_privilege(name: &str, role: &str) -> RequiredPrivilege {
    RequiredPrivilege {
        needed: format!("ownership of the database `{name}`"),
        statement: format!(
            "ALTER DATABASE {} OWNER TO {}",
            quote_identifier(name),
            quote_identifier(role)
        ),
    }
}

async fn has_attribute(call: &Call, column: &'static str) -> Result<bool> {
    let sql = format!(
        "SELECT ({column} OR rolsuper)::text FROM pg_catalog.pg_roles WHERE rolname = current_user"
    );
    Ok(change::fetch_text(call, &sql, "").await?.as_deref() == Some("true"))
}

async fn create_privilege(
    call: &Call,
    args: &DatabaseArgs,
    copied: Option<&str>,
) -> Result<RequiredPrivilege> {
    let role = change::connected_role(call).await;
    if !has_attribute(call, "rolcreatedb").await? {
        return Ok(createdb_privilege(&role));
    }
    if let Some(source) = copied {
        let database = require_database(call, source).await?;
        let sql = format!(
            "SELECT pg_catalog.pg_has_role({}, 'MEMBER')::text",
            quote_literal(&database.owner)
        );
        if change::fetch_text(call, &sql, "").await?.as_deref() != Some("true") {
            return Ok(RequiredPrivilege {
                needed: format!("ownership of `{source}`, or its mark as a template"),
                statement: format!(
                    "ALTER DATABASE {} WITH IS_TEMPLATE true",
                    quote_identifier(source)
                ),
            });
        }
    }
    let owner = args.owner.trim();
    if !owner.is_empty() {
        return Ok(membership_privilege(owner, &role));
    }
    if !args.tablespace.trim().is_empty() {
        return Ok(RequiredPrivilege {
            needed: format!("CREATE on the tablespace `{}`", args.tablespace.trim()),
            statement: format!(
                "GRANT CREATE ON TABLESPACE {} TO {}",
                quote_identifier(args.tablespace.trim()),
                quote_identifier(&role)
            ),
        });
    }
    Ok(createdb_privilege(&role))
}

fn first_steps(call: &Call, name: &str, owner: &str) -> Vec<Option<TypedCall>> {
    vec![
        next_call(
            call,
            tool_specs::PG_SCHEMA.name,
            json!({"operation": "create", "name": "app", "database": name}),
            "make a schema for the project; every tool takes this database as `database`",
        ),
        next_call(
            call,
            tool_specs::PG_MIGRATION_CREATE.name,
            json!({"directory": "/absolute/path/to/migrations", "name": "init", "database": name}),
            "start the migration history of the project",
        ),
        next_call(
            call,
            tool_specs::PG_GRANT.name,
            json!({"operation": "grant", "target": "database", "privileges": ["CONNECT"], "roles": ["ROLE"], "database": name}),
            "let the role of the application connect",
        )
        .filter(|_| owner.is_empty()),
    ]
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Purpose {
    KeepTheContent,
    Drop,
}

struct Blocker {
    label: String,
    calls: Vec<Option<TypedCall>>,
}

#[derive(Default)]
struct InUse {
    replication: Vec<Blocker>,
    prepared: Vec<Blocker>,
    sessions: Vec<Blocker>,
}

const fn in_use_remedy(
    has_replication: bool,
    has_prepared: bool,
    has_sessions: bool,
) -> &'static str {
    match (has_replication, has_prepared, has_sessions) {
        (true, false, _) => {
            "Drop these subscriptions and end the readers of these slots, because PostgreSQL drops no database that has them, not even with force. Then send the call again."
        }
        (true, true, _) => {
            "Drop these subscriptions, end the readers of these slots, and end each prepared transaction with COMMIT PREPARED or ROLLBACK PREPARED in pg_run_write, because PostgreSQL drops no database that has them, not even with force. Then send the call again."
        }
        (false, true, false) => {
            "A prepared transaction belongs to no session and waits until somebody ends it. End each one with COMMIT PREPARED or ROLLBACK PREPARED in pg_run_write, in this database and as the role that prepared it or a superuser. Then send the call again. `force: true` does not end one."
        }
        (false, true, true) => {
            "End these sessions with pg_backend. End each prepared transaction with COMMIT PREPARED or ROLLBACK PREPARED in pg_run_write, in this database and as the role that prepared it or a superuser. Then send the call again. `force: true` ends the sessions and no prepared transaction."
        }
        (false, false, _) => crate::error::END_THE_SESSIONS,
    }
}

async fn sessions_in(call: &Call, database: &str) -> Result<Vec<Blocker>> {
    let named = database.to_owned();
    let limit = LISTED_SESSIONS;
    let rows = call
        .engine()
        .catalog_rows(
            "SELECT a.pid::int4, 'pid ' || a.pid || ', role ' || coalesce(a.usename::text, 'unknown') \
                || CASE WHEN coalesce(a.application_name, '') = '' THEN '' ELSE ', application ' || a.application_name END \
                || coalesce(', from ' || pg_catalog.host(a.client_addr), '') || ', ' || coalesce(a.state, a.backend_type, 'unknown') \
             FROM pg_catalog.pg_stat_activity a \
             WHERE a.datname = $1 AND a.pid <> pg_catalog.pg_backend_pid() ORDER BY a.pid LIMIT $2::int8",
            &[&named, &limit],
        )
        .await?;
    rows.iter()
        .map(|row| {
            let pid: i32 = read_column(row, 0)?;
            let label: String = read_column(row, 1)?;
            let ends_it = next_call(
                call,
                tool_specs::PG_BACKEND.name,
                json!({"operation": "terminate", "pid": pid}),
                format!("ends this session ({label})"),
            );
            Ok(Blocker {
                label,
                calls: vec![ends_it],
            })
        })
        .collect()
}

async fn prepared_transactions_in(
    call: &Call,
    database: &str,
    purpose: Purpose,
) -> Result<Vec<Blocker>> {
    let named = database.to_owned();
    let limit = LISTED_SESSIONS;
    let rows = call
        .engine()
        .catalog_rows(
            "SELECT p.gid::text, p.owner::text, pg_catalog.to_char(p.prepared, 'YYYY-MM-DD HH24:MI:SSOF') \
             FROM pg_catalog.pg_prepared_xacts p WHERE p.database = $1 ORDER BY p.prepared LIMIT $2::int8",
            &[&named, &limit],
        )
        .await?;
    rows.iter()
        .map(|row| {
            let gid: String = read_column(row, 0)?;
            let owner: String = read_column(row, 1)?;
            let since: String = read_column(row, 2)?;
            let ending = |verb: &str, effect: &str| {
                next_call(
                    call,
                    tool_specs::PG_RUN_WRITE.name,
                    json!({"sql": format!("{verb} PREPARED {}", quote_literal(&gid)), "database": database}),
                    format!("{effect} the prepared transaction {gid}; the program that prepared it may still want to decide this"),
                )
            };
            let mut calls = vec![ending("ROLLBACK", "gives up")];
            if purpose == Purpose::KeepTheContent {
                calls.insert(0, ending("COMMIT", "keeps the changes of"));
            }
            Ok(Blocker {
                label: format!("prepared transaction {gid} of the role {owner} since {since}"),
                calls,
            })
        })
        .collect()
}

async fn replication_blockers(call: &Call, database: &str) -> Result<Vec<Blocker>> {
    let named = database.to_owned();
    let engine = call.engine();
    let subscriptions = engine
        .catalog_rows(
            "SELECT s.subname::text FROM pg_catalog.pg_subscription s JOIN pg_catalog.pg_database d ON d.oid = s.subdbid WHERE d.datname = $1 ORDER BY 1",
            &[&named],
        )
        .await?;
    let slots = engine
        .catalog_rows(
            "SELECT s.slot_name::text, s.active_pid::int4 FROM pg_catalog.pg_replication_slots s WHERE s.database = $1 AND s.active ORDER BY 1",
            &[&named],
        )
        .await?;
    let mut blockers = Vec::new();
    for row in &subscriptions {
        let name = read_column::<String>(row, 0)?;
        blockers.push(Blocker {
            calls: vec![next_call(
                call,
                tool_specs::PG_SUBSCRIPTION.name,
                json!({"operation": "drop", "name": name, "database": database}),
                "ends the subscription and drops its slot on the publisher",
            )],
            label: format!("subscription {name}"),
        });
    }
    for row in &slots {
        let name = read_column::<String>(row, 0)?;
        let pid = read_column::<Option<i32>>(row, 1)?;
        let mut calls: Vec<Option<TypedCall>> = Vec::new();
        calls.extend(pid.map(|pid| {
            next_call(
                call,
                tool_specs::PG_BACKEND.name,
                json!({"operation": "terminate", "pid": pid}),
                "ends the reader of the slot; end its subscription on the other side first, or it comes back",
            )
        }));
        calls.push(next_call(
            call,
            tool_specs::PG_REPLICATION_SLOT.name,
            json!({"operation": "drop", "name": name}),
            "drops the slot",
        ));
        blockers.push(Blocker {
            label: format!("active replication slot {name}"),
            calls,
        });
    }
    Ok(blockers)
}

async fn opening_call(call: &Call, database: &str) -> Result<Option<TypedCall>> {
    let named = database.to_owned();
    let closed = call
        .engine()
        .catalog_rows(
            "SELECT 1 FROM pg_catalog.pg_database WHERE datname = $1 AND NOT datallowconn",
            &[&named],
        )
        .await?;
    if closed.is_empty() {
        return Ok(None);
    }
    Ok(next_call(
        call,
        tool_specs::PG_DATABASE.name,
        json!({"operation": "alter", "name": database, "allow_connections": "on"}),
        "opens the database again, because a subscription and a prepared transaction are ended from inside it",
    ))
}

async fn what_uses(call: &Call, database: &str, purpose: Purpose) -> Result<InUse> {
    Ok(InUse {
        replication: match purpose {
            Purpose::Drop => replication_blockers(call, database).await?,
            Purpose::KeepTheContent => Vec::new(),
        },
        prepared: prepared_transactions_in(call, database, purpose).await?,
        sessions: sessions_in(call, database).await?,
    })
}

fn same_call(call: &Call, reason: &str) -> Option<TypedCall> {
    next_call(
        call,
        tool_specs::PG_DATABASE.name,
        serde_json::Value::Object(call.arguments.clone()),
        reason,
    )
}

fn busy_failure(
    call: &Call,
    failure: ToolFailure,
    database: &str,
    in_use: InUse,
    opening: Option<TypedCall>,
    forced: Option<TypedCall>,
) -> ToolFailure {
    let has_replication = !in_use.replication.is_empty();
    let has_prepared = !in_use.prepared.is_empty();
    let has_sessions = !in_use.sessions.is_empty();
    let last = forced
        .filter(|_| has_replication || has_sessions)
        .or_else(|| {
            same_call(
                call,
                "the same call, once nothing uses the database any more",
            )
        });
    let listed_sessions = if has_replication {
        Vec::new()
    } else {
        in_use.sessions
    };
    let (labels, calls): (Vec<String>, Vec<Vec<Option<TypedCall>>>) = in_use
        .prepared
        .into_iter()
        .chain(in_use.replication)
        .chain(listed_sessions)
        .map(|blocker| (blocker.label, blocker.calls))
        .unzip();
    let calls = [opening]
        .into_iter()
        .chain(calls.into_iter().flatten())
        .chain([last]);
    let calls = change::as_values(calls);
    failure
        .replaced_by(Error::ObjectBusy {
            object: format!("the database `{database}`"),
            sessions: labels,
            remedy: in_use_remedy(has_replication, has_prepared, has_sessions),
        })
        .with_next_calls(calls)
}

async fn with_blockers(
    call: &Call,
    failure: ToolFailure,
    database: &str,
    purpose: Purpose,
    forced: Option<TypedCall>,
) -> ToolFailure {
    if failure.sqlstate().as_deref() != Some(IN_USE_STATE) {
        return failure;
    }
    let Ok(in_use) = what_uses(call, database, purpose).await else {
        return failure;
    };
    let is_ended_from_inside = !in_use.replication.is_empty() || !in_use.prepared.is_empty();
    if !is_ended_from_inside && in_use.sessions.is_empty() {
        let calls = change::as_values([same_call(
            call,
            "nothing uses the database any more, so the same call can work now",
        )]);
        return failure
            .with_note(format!(
                "Whatever used the database `{database}` has left since, so send the same call again."
            ))
            .with_next_calls(calls);
    }
    let opening = if is_ended_from_inside {
        opening_call(call, database).await.ok().flatten()
    } else {
        None
    };
    busy_failure(call, failure, database, in_use, opening, forced)
}

async fn ensure_released(call: &Call, database: &str) -> Result<()> {
    if call.context.databases.release(database).await {
        return Ok(());
    }
    Err(Error::HandleState {
        handle: database.to_owned(),
        state: "in use by another call, a transaction, a cursor, or an advisory lock of this OwnPG server; finish it first".to_owned(),
        trouble: HandleTrouble::InUse,
    })
}

async fn call_in_fallback_database(call: &Call, source: &str) -> Result<Call> {
    let mut last = Error::ProtocolFailed {
        detail: "no other database of the server accepted a connection".to_owned(),
    };
    for name in FALLBACK_DATABASES {
        if name == source {
            continue;
        }
        match call.context.databases.open(name).await {
            Ok(engine) => {
                let mut elsewhere = call.clone();
                elsewhere.context.engine = engine;
                return Ok(elsewhere);
            }
            Err(error) => last = error,
        }
    }
    Err(last)
}

fn refuse_served_database(call: &Call, name: &str, verb: &str, sql: &str) -> Result<()> {
    if !call.context.databases.is_served(name) {
        return Ok(());
    }
    Err(Error::StatementRefused {
        file: None,
        rule: format!(
            "`{name}` is the database this server is connected to, and PostgreSQL cannot {verb} a database from inside it; start OwnPG with `--database postgres` (or any other database) and send the same call there, or run `{sql}` in a session of another database"
        ),
        mode: call.settings().mode.value.to_string(),
    })
}

fn closed_beyond_the_limit(call: &Call, name: &str, schema: &str) -> ToolFailure {
    let calls = change::as_values([
        next_call(
            call,
            tool_specs::PG_DATABASE.name,
            json!({"operation": "alter", "name": name, "allow_connections": "on"}),
            "opens the database, so that OwnPG can see which schemas it holds",
        ),
        next_call(
            call,
            tool_specs::PG_DATABASE.name,
            json!({"operation": "drop", "name": name}),
            "drops it, once it is open and holds only the schema of the limit",
        ),
    ]);
    ToolFailure::from(Error::StatementRefused {
        file: None,
        rule: format!(
            "the operator limited this server to the schema `{schema}`, and the database `{name}` accepts no connections, so OwnPG cannot see whether it holds other schemas; open it with pg_database alter and `allow_connections: on`, then drop it"
        ),
        mode: call.settings().mode.value.to_string(),
    })
    .with_next_calls(calls)
}

async fn refuse_beyond_the_limit(
    call: &Call,
    database: &DatabaseRow,
) -> std::result::Result<(), ToolFailure> {
    let name = database.name.as_str();
    let reach = call.settings().reach();
    if !reach.is_limit || database.is_invalid {
        return Ok(());
    }
    if !database.allow_connections {
        return Err(closed_beyond_the_limit(call, name, reach.schema));
    }
    let engine = call.context.databases.open(name).await?;
    let limit = reach.schema.to_owned();
    let rows = engine
        .catalog_rows(
            "SELECT n.nspname::text FROM pg_catalog.pg_namespace n \
             WHERE n.nspname <> $1 AND n.nspname <> 'information_schema' AND n.nspname NOT LIKE 'pg\\_%' \
             AND EXISTS (SELECT 1 FROM pg_catalog.pg_class c WHERE c.relnamespace = n.oid) ORDER BY 1",
            &[&limit],
        )
        .await?;
    let others: Vec<String> = rows
        .iter()
        .map(|row| read_column(row, 0))
        .collect::<Result<_>>()?;
    if others.is_empty() {
        return Ok(());
    }
    Err(Error::StatementRefused {
        file: None,
        rule: format!(
            "the operator limited this server to the schema `{}`, and the database `{name}` also holds {}",
            reach.schema,
            others.join(", ")
        ),
        mode: call.settings().mode.value.to_string(),
    }
    .into())
}

fn needed_name(args: &DatabaseArgs, operation: &str, needs_new_name: bool) -> Result<()> {
    let mut missing = Missing::new();
    missing.need("name", !args.name.trim().is_empty());
    if needs_new_name {
        missing.need("new_name", !args.new_name.trim().is_empty());
    }
    missing.finish(operation)?;
    validate_identifier("name", args.name.trim())?;
    if needs_new_name {
        validate_identifier("new_name", args.new_name.trim())?;
    }
    Ok(())
}

fn make_run(args: &DatabaseArgs) -> RunOptions<'_> {
    RunOptions {
        tool: tool_specs::PG_DATABASE.name,
        dry_run: args.dry_run,
        confirm: args.confirm,
        transaction: "",
        timeout: Some(std::time::Duration::from_secs(
            args.timeout_seconds.clamp(1, 86_400),
        )),
    }
}

async fn create(call: &Call, args: &DatabaseArgs) -> Outcome {
    needed_name(args, "create", false)?;
    let name = args.name.trim();
    let template = match args.template.trim() {
        "" if has_own_locale(args) => "template0",
        given => given,
    };
    let sql = create_sql(args, name, template)?;
    let copied = Some(template).filter(|name| !matches!(*name, "" | "template0" | "template1"));
    let required_privilege = create_privilege(call, args, copied).await?;
    let source = if template.is_empty() {
        "template1"
    } else {
        template
    };
    if !args.dry_run {
        ensure_released(call, source).await?;
    }
    let report = Report {
        operation: "create",
        changed: format!("created the database `{name}`"),
        check: exists_probe(name, true),
        undo: undo_with(
            next_call(
                call,
                tool_specs::PG_DATABASE.name,
                json!({"operation": "drop", "name": name}),
                "removes the new database",
            ),
            "drop the new database",
        ),
        next_calls: first_steps(call, name, args.owner.trim()),
        notes: Vec::new(),
        details: JsonObject::new(),
    };
    let statements = vec![Statement {
        sql,
        kinds: &["CreatedbStmt"],
        destructive_reason: None,
        is_within_transaction: false,
    }];
    match change::run(
        call,
        make_run(args),
        statements,
        &required_privilege,
        report,
    )
    .await
    {
        Err(failure) => {
            Err(with_blockers(call, failure, source, Purpose::KeepTheContent, None).await)
        }
        done => done,
    }
}

async fn copy(call: &Call, args: &DatabaseArgs) -> Outcome {
    needed_name(args, "copy", true)?;
    let (source, name) = (args.name.trim(), args.new_name.trim());
    let is_served = call.context.databases.is_served(source);
    let elsewhere = if is_served && !args.dry_run {
        call_in_fallback_database(call, source).await?
    } else {
        call.clone()
    };
    let call = &elsewhere;
    let copied = require_database(call, source).await?;
    let sql = create_sql(args, name, source)?;
    let required_privilege = create_privilege(call, args, Some(source)).await?;
    if !args.dry_run {
        if !is_served {
            ensure_released(call, source).await?;
        } else if !call.context.databases.served().release_connections().await {
            return Err(Error::HandleState {
                handle: source.to_owned(),
                state: "in use by another call, a transaction, a cursor, or an advisory lock of this OwnPG server; finish it first, because PostgreSQL copies only a database without sessions".to_owned(),
                trouble: HandleTrouble::InUse,
            }
            .into());
        }
    }
    let report = Report {
        operation: "copy",
        changed: format!("copied the database `{source}` to `{name}`"),
        check: exists_probe(name, true),
        undo: undo_with(
            next_call(
                call,
                tool_specs::PG_DATABASE.name,
                json!({"operation": "drop", "name": name}),
                "removes the copy",
            ),
            "drop the copy",
        ),
        next_calls: vec![next_call(
            call,
            tool_specs::PG_LIST_OBJECTS.name,
            json!({"database": name}),
            "see what the copy holds",
        )],
        notes: vec![
            "PostgreSQL does not copy the privileges on the database itself or its ALTER DATABASE settings; pg_grant and pg_configure set them on the copy".to_owned(),
        ],
        details: JsonObject::new(),
    };
    let statements = vec![Statement {
        sql,
        kinds: &["CreatedbStmt"],
        destructive_reason: None,
        is_within_transaction: false,
    }];
    match change::run(
        call,
        make_run(args),
        statements,
        &required_privilege,
        report,
    )
    .await
    {
        Err(failure) => {
            let failure = with_blockers(call, failure, source, Purpose::KeepTheContent, None).await;
            Err(with_the_drop_of_an_invalid_one(call, failure, &copied))
        }
        done => done,
    }
}

async fn rename(call: &Call, args: &DatabaseArgs) -> Outcome {
    needed_name(args, "rename", true)?;
    let (name, new_name) = (args.name.trim(), args.new_name.trim());
    let sql = format!(
        "ALTER DATABASE {} RENAME TO {}",
        quote_identifier(name),
        quote_identifier(new_name)
    );
    refuse_served_database(call, name, "rename", &sql)?;
    require_database(call, name).await?;
    let role = change::connected_role(call).await;
    let required_privilege = if has_attribute(call, "rolcreatedb").await? {
        ownership_privilege(name, &role)
    } else {
        createdb_privilege(&role)
    };
    if !args.dry_run {
        ensure_released(call, name).await?;
    }
    let report = Report {
        operation: "rename",
        changed: format!("renamed the database `{name}` to `{new_name}`"),
        check: exists_probe(new_name, true),
        undo: undo_with(
            next_call(
                call,
                tool_specs::PG_DATABASE.name,
                json!({"operation": "rename", "name": new_name, "new_name": name}),
                "gives the old name back",
            ),
            "rename it back",
        ),
        next_calls: Vec::new(),
        notes: vec![format!(
            "clients and services that connect to `{name}` need the new name"
        )],
        details: JsonObject::new(),
    };
    let statements = vec![Statement {
        sql,
        kinds: &["RenameStmt"],
        destructive_reason: None,
        is_within_transaction: false,
    }];
    match change::run(
        call,
        make_run(args),
        statements,
        &required_privilege,
        report,
    )
    .await
    {
        Err(failure) => {
            Err(with_blockers(call, failure, name, Purpose::KeepTheContent, None).await)
        }
        done => done,
    }
}

fn alter_statements(args: &DatabaseArgs, name: &str) -> Result<Vec<Statement>> {
    let quoted = quote_identifier(name);
    let mut statements = Vec::new();
    let options = mark_options(args)?;
    if !options.is_empty() {
        statements.push(Statement {
            sql: format!("ALTER DATABASE {quoted} WITH {}", options.join(" ")),
            kinds: &["AlterDatabaseStmt"],
            destructive_reason: None,
            is_within_transaction: false,
        });
    }
    let tablespace = args.tablespace.trim();
    if !tablespace.is_empty() {
        validate_identifier("tablespace", tablespace)?;
        statements.push(Statement {
            sql: format!(
                "ALTER DATABASE {quoted} SET TABLESPACE {}",
                quote_identifier(tablespace)
            ),
            kinds: &["AlterDatabaseStmt"],
            destructive_reason: None,
            is_within_transaction: false,
        });
    }
    let owner = args.owner.trim();
    if !owner.is_empty() {
        validate_identifier("owner", owner)?;
        statements.push(Statement {
            sql: format!(
                "ALTER DATABASE {quoted} OWNER TO {}",
                quote_identifier(owner)
            ),
            kinds: &["AlterOwnerStmt"],
            destructive_reason: None,
            is_within_transaction: false,
        });
    }
    if !tablespace.is_empty() && statements.len() > 1 {
        return Err(Error::ArgumentInvalid {
            argument: "tablespace".to_owned(),
            detail: "PostgreSQL moves a database outside a transaction, so the move is its own alter call".to_owned(),
        });
    }
    Ok(statements)
}

fn altered(args: &DatabaseArgs, before: &DatabaseRow) -> Result<(DatabaseRow, JsonObject)> {
    let mut after = before.clone();
    let mut undo_fields = JsonObject::new();
    undo_fields.insert("operation".to_owned(), json!("alter"));
    undo_fields.insert("name".to_owned(), json!(before.name));
    let word = |is_on: bool| json!(if is_on { "on" } else { "off" });
    if !args.owner.trim().is_empty() {
        after.owner = args.owner.trim().to_owned();
        undo_fields.insert("owner".to_owned(), json!(before.owner));
    }
    if let Some(limit) = parse_integer("connection_limit", &args.connection_limit)? {
        after.connection_limit = limit.max(-1);
        undo_fields.insert(
            "connection_limit".to_owned(),
            json!(before.connection_limit.to_string()),
        );
    }
    if let Some(is_template) = args.is_template.as_bool() {
        after.is_template = is_template;
        undo_fields.insert("is_template".to_owned(), word(before.is_template));
    }
    if let Some(is_open) = args.allow_connections.as_bool() {
        after.allow_connections = is_open;
        undo_fields.insert(
            "allow_connections".to_owned(),
            word(before.allow_connections),
        );
    }
    if !args.tablespace.trim().is_empty() {
        after.tablespace = args.tablespace.trim().to_owned();
        undo_fields.insert("tablespace".to_owned(), json!(before.tablespace));
    }
    Ok((after, undo_fields))
}

async fn record_the_collation(call: &Call, args: &DatabaseArgs, name: &str) -> Outcome {
    if call.engine().features().major() < 15 {
        return Err(nothing_to_alter().into());
    }
    let database_row_sql = format!(
        "FROM pg_catalog.pg_database d WHERE d.datname = {}",
        quote_literal(name)
    );
    let versions = |column: &str| format!("SELECT {column} {database_row_sql}");
    let stored = change::fetch_text(call, &versions("d.datcollversion"), "").await?;
    let host_version = change::fetch_text(
        call,
        &versions("pg_catalog.pg_database_collation_actual_version(d.oid)"),
        "",
    )
    .await?;
    let (Some(stored), Some(host_version)) = (stored, host_version) else {
        return Err(nothing_to_alter().into());
    };
    if stored == host_version {
        return Err(nothing_to_alter().into());
    }
    let role = change::connected_role(call).await;
    let report = Report {
        operation: "alter",
        changed: format!(
            "recorded the collation version {host_version} of the operating system for the database `{name}`"
        ),
        check: Probe {
            sql: versions(
                "(d.datcollversion IS NOT DISTINCT FROM pg_catalog.pg_database_collation_actual_version(d.oid))::text",
            ),
            expected: Some("true".to_owned()),
            detail: "pg_database holds the version the operating system has".to_owned(),
        },
        undo: no_undo(format!(
            "the database was marked with {stored} before; it only names the version, so nothing has to go back"
        )),
        next_calls: vec![next_call(
            call,
            tool_specs::PG_REINDEX.name,
            json!({"target": "schema", "database": name}),
            "rebuild the indexes on text, when that has not happened since the operating system changed",
        )],
        notes: vec![
            "this records the version and rebuilds nothing; an index on text that is older than the change can give wrong answers until pg_reindex rebuilt it".to_owned(),
        ],
        details: JsonObject::from_iter([
            ("version_before".to_owned(), json!(stored)),
            ("version_now".to_owned(), json!(host_version)),
        ]),
    };
    let statements = vec![Statement::new(
        format!(
            "ALTER DATABASE {} REFRESH COLLATION VERSION",
            quote_identifier(name)
        ),
        &["AlterDatabaseRefreshCollStmt"],
    )];
    change::run(
        call,
        make_run(args),
        statements,
        &ownership_privilege(name, &role),
        report,
    )
    .await
}

fn nothing_to_alter() -> Error {
    Error::ArgumentInvalid {
        argument: "operation".to_owned(),
        detail: "alter needs one of owner, connection_limit, is_template, allow_connections, or tablespace; with only the name it records a changed collation version, and this database has the current one; pg_configure changes a setting of the database".to_owned(),
    }
}

async fn alter(call: &Call, args: &DatabaseArgs) -> Outcome {
    needed_name(args, "alter", false)?;
    let name = args.name.trim();
    let statements = alter_statements(args, name)?;
    if statements.is_empty() {
        require_database(call, name).await?;
        return record_the_collation(call, args, name).await;
    }
    let is_move = !args.tablespace.trim().is_empty();
    if is_move {
        let sql = statements.first().map_or("", |first| first.sql.as_str());
        refuse_served_database(call, name, "move", sql)?;
    }
    let before = require_database(call, name).await?;
    let (after, undo_fields) = altered(args, &before)?;
    let role = change::connected_role(call).await;
    let owner = args.owner.trim();
    let is_owner = before.owner == role || has_attribute(call, "rolsuper").await?;
    let required_privilege = if !is_owner {
        ownership_privilege(name, &role)
    } else if !owner.is_empty() && has_attribute(call, "rolcreatedb").await? {
        membership_privilege(owner, &role)
    } else {
        createdb_privilege(&role)
    };
    if is_move && !args.dry_run {
        ensure_released(call, name).await?;
    }
    let shown = |database: &DatabaseRow| {
        json!({
            "owner": database.owner,
            "connection_limit": database.connection_limit,
            "is_template": database.is_template,
            "allow_connections": database.allow_connections,
            "tablespace": database.tablespace,
        })
    };
    let mut details = JsonObject::new();
    details.insert("before".to_owned(), shown(&before));
    details.insert("after".to_owned(), shown(&after));
    let report = Report {
        operation: "alter",
        changed: format!("changed the database `{name}`"),
        check: Probe {
            sql: format!(
                "SELECT pg_catalog.concat_ws(' ', pg_catalog.pg_get_userbyid(d.datdba), d.datconnlimit, d.datistemplate, d.datallowconn, t.spcname) \
                 FROM pg_catalog.pg_database d JOIN pg_catalog.pg_tablespace t ON t.oid = d.dattablespace WHERE d.datname = {}",
                quote_literal(name)
            ),
            expected: Some(format!(
                "{} {} {} {} {}",
                after.owner,
                after.connection_limit,
                if after.is_template { "t" } else { "f" },
                if after.allow_connections { "t" } else { "f" },
                after.tablespace
            )),
            detail: "pg_database shows the new values".to_owned(),
        },
        undo: undo_with(
            next_call(
                call,
                tool_specs::PG_DATABASE.name,
                serde_json::Value::Object(undo_fields),
                "sets the old values again",
            ),
            "set the old values again",
        ),
        next_calls: Vec::new(),
        notes: (before.allow_connections && !after.allow_connections)
            .then(|| "the sessions that are open now stay connected until they leave; pg_activity with `include_idle: true` shows them".to_owned())
            .into_iter()
            .collect(),
        details,
    };
    match change::run(
        call,
        make_run(args),
        statements,
        &required_privilege,
        report,
    )
    .await
    {
        Err(failure) => {
            let failure = with_blockers(call, failure, name, Purpose::KeepTheContent, None).await;
            Err(with_the_drop_of_an_invalid_one(call, failure, &before))
        }
        done => done,
    }
}

async fn drop_database(call: &Call, args: &DatabaseArgs) -> Outcome {
    needed_name(args, "drop", false)?;
    let name = args.name.trim();
    let sql = format!(
        "DROP DATABASE{} {}{}",
        if_exists_clause(args.if_exists),
        quote_identifier(name),
        if args.force { " WITH (FORCE)" } else { "" }
    );
    refuse_served_database(call, name, "drop", &sql)?;
    let found = read_databases(call, name).await?.into_iter().next();
    let mut details = JsonObject::new();
    match &found {
        Some(database) => {
            refuse_beyond_the_limit(call, database).await?;
            details.insert("size_bytes".to_owned(), json!(database.size_bytes));
            details.insert("owner".to_owned(), json!(database.owner));
        }
        None if args.if_exists => {}
        None => {
            require_database(call, name).await?;
        }
    }
    if !args.dry_run {
        ensure_released(call, name).await?;
    }
    let role = change::connected_role(call).await;
    let report = Report {
        operation: "drop",
        changed: if found.is_some() {
            format!("dropped the database `{name}` with everything in it")
        } else {
            format!("the server had no database `{name}`, so nothing changed")
        },
        check: exists_probe(name, false),
        undo: Undo {
            call: None,
            note: "nothing brings a dropped database back".to_owned(),
        },
        next_calls: vec![next_call(
            call,
            tool_specs::PG_DATABASE.name,
            json!({"operation": "list"}),
            "see the databases that are left",
        )],
        notes: Vec::new(),
        details,
    };
    let forced = next_call(
        call,
        tool_specs::PG_DATABASE.name,
        json!({"operation": "drop", "name": name, "force": true}),
        "ends every session in the database and drops it",
    );
    let statements = vec![Statement {
        sql,
        kinds: &["DropdbStmt"],
        destructive_reason: None,
        is_within_transaction: false,
    }];
    let required_privilege = ownership_privilege(name, &role);
    let mut tries = 0;
    let ended = loop {
        let ended = change::run(
            call,
            make_run(args),
            statements.clone(),
            &required_privilege,
            report.clone(),
        )
        .await;
        match &ended {
            Err(failure) if tries < WORKER_TRIES && is_held_by_a_worker(failure) => {
                tries += 1;
                tokio::time::sleep(WORKER_WAIT).await;
            }
            _ => break ended,
        }
    };
    match ended {
        Err(failure) => Err(with_blockers(call, failure, name, Purpose::Drop, forced).await),
        done => done,
    }
}

const WORKER_TRIES: u32 = 25;
const WORKER_WAIT: std::time::Duration = std::time::Duration::from_millis(200);

fn is_held_by_a_worker(failure: &ToolFailure) -> bool {
    matches!(failure.error(), Error::SqlFailed { message, .. } if change::is_about_other_session(message))
}

pub fn database(call: Call, args: DatabaseArgs) -> BoxFuture<'static, Outcome> {
    Box::pin(async move {
        match args.operation {
            DatabaseOperation::List => list_databases(&call).await,
            DatabaseOperation::Create => create(&call, &args).await,
            DatabaseOperation::Copy => copy(&call, &args).await,
            DatabaseOperation::Rename => rename(&call, &args).await,
            DatabaseOperation::Alter => alter(&call, &args).await,
            DatabaseOperation::Drop => drop_database(&call, &args).await,
        }
    })
}

pub fn routes() -> Result<Vec<Route>> {
    Ok(vec![route::<DatabaseArgs, DatabaseOutput, _>(
        &tool_specs::PG_DATABASE,
        DESCRIPTION,
        database,
    )?])
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::render::verify;

    fn args(fields: serde_json::Value) -> DatabaseArgs {
        serde_json::from_value(fields).unwrap()
    }

    #[test]
    fn a_create_renders_each_option_and_a_locale_starts_from_template0() {
        let given = args(json!({
            "operation": "create", "name": "shop", "owner": "Shop Owner", "encoding": "UTF8",
            "locale": "C", "connection_limit": "5", "is_template": "on", "allow_connections": "on"
        }));
        assert!(has_own_locale(&given));
        let sql = create_sql(&given, "shop", "template0").unwrap();
        assert_eq!(
            sql,
            "CREATE DATABASE \"shop\" WITH OWNER = \"Shop Owner\" TEMPLATE = \"template0\" ENCODING = 'UTF8' LOCALE = 'C' ALLOW_CONNECTIONS true CONNECTION LIMIT 5 IS_TEMPLATE true"
        );
        assert!(
            verify(&sql, &["CreatedbStmt"])
                .unwrap()
                .runs_outside_transaction
        );
        let plain = args(json!({"operation": "create", "name": "shop"}));
        assert!(!has_own_locale(&plain));
        assert_eq!(
            create_sql(&plain, "shop", "").unwrap(),
            "CREATE DATABASE \"shop\""
        );
        let odd = args(json!({"operation": "create", "name": "x", "locale_provider": "odd"}));
        assert!(create_sql(&odd, "x", "").is_err());
    }

    #[test]
    fn an_alter_remembers_the_values_that_undo_it() {
        let before = DatabaseRow {
            name: "shop".to_owned(),
            owner: "a".to_owned(),
            encoding: "UTF8".to_owned(),
            locale: "C".to_owned(),
            locale_provider: "libc".to_owned(),
            is_template: false,
            allow_connections: true,
            connection_limit: -1,
            is_invalid: false,
            tablespace: "pg_default".to_owned(),
            size_bytes: None,
            session_count: 0,
            comment: None,
            is_served: false,
        };
        let given = args(json!({
            "operation": "alter", "name": "shop", "owner": "b", "connection_limit": "9", "is_template": "on"
        }));
        let (after, undo_fields) = altered(&given, &before).unwrap();
        assert_eq!(
            (
                after.owner.as_str(),
                after.connection_limit,
                after.is_template
            ),
            ("b", 9, true)
        );
        assert_eq!(undo_fields["owner"], "a");
        assert_eq!(undo_fields["connection_limit"], "-1");
        assert_eq!(undo_fields["is_template"], "off");
        let statements = alter_statements(&given, "shop").unwrap();
        assert_eq!(statements.len(), 2);
        assert!(statements[1].sql.ends_with("OWNER TO \"b\""));
        let nothing = args(json!({"operation": "alter", "name": "shop"}));
        assert!(alter_statements(&nothing, "shop").unwrap().is_empty());
        let both = args(json!({
            "operation": "alter", "name": "shop", "owner": "b", "tablespace": "fast"
        }));
        assert!(alter_statements(&both, "shop").is_err());
    }

    #[test]
    fn the_remedy_names_a_step_for_each_thing_that_uses_a_database() {
        for has_replication in [false, true] {
            for has_prepared in [false, true] {
                for has_sessions in [false, true] {
                    let remedy = in_use_remedy(has_replication, has_prepared, has_sessions);
                    let facts =
                        format!("{has_replication} {has_prepared} {has_sessions}: {remedy}");
                    assert!(remedy.contains("send the call again"), "{facts}");
                    assert_eq!(
                        remedy.contains("ROLLBACK PREPARED"),
                        has_prepared,
                        "{facts}"
                    );
                    assert_eq!(remedy.contains("subscriptions"), has_replication, "{facts}");
                    if has_sessions && !has_replication {
                        assert!(remedy.contains("pg_backend"), "{facts}");
                    }
                }
            }
        }
    }
}
