use std::time::Duration;

use futures_util::future::BoxFuture;
use rmcp::model::JsonObject;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::json;

use super::catalog::read_column;
use super::change::{
    self, ChangeOutput, Probe, Report, RequiredPrivilege, RunOptions, Statement, next_call,
    undo_with,
};
use super::ddl::Missing;
use super::{Call, Outcome, Reply, Route, ToolFailure, route};
use crate::audit::Decision;
use crate::engine::Engine;
use crate::error::{Error, Result};
use crate::render::{quote_identifier, quote_literal, validate_identifier};
use crate::tool_specs;

const DESCRIPTION: &str = "Set or reset one configuration parameter, with the old value, the new value, and whether a restart is needed in the answer. target server writes it with ALTER SYSTEM and reloads the configuration; a parameter that only a restart applies is written and named as waiting, with the line to delete when the server does not start with it. When only the reload is not allowed, the setting stays written and the answer says so. target database and role store a default for new sessions of that database or role (in_database limits a role's default to one database). target transaction runs SET LOCAL inside an open transaction handle, so it ends with that transaction. reload rereads the configuration files and changes nothing else. pg_settings lists the parameters with their values.";

const RELOAD_SQL: &str = "SELECT pg_catalog.pg_reload_conf()";
const RELOAD_CHECKS: usize = 30;
const RELOAD_WAIT: Duration = Duration::from_millis(100);
const WITHHELD: &str = "withheld, because it holds a password";
const QUOTED_LISTS: [&str; 6] = [
    "local_preload_libraries",
    "search_path",
    "session_preload_libraries",
    "shared_preload_libraries",
    "temp_tablespaces",
    "unix_socket_directories",
];

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ConfigureOperation {
    Set,
    Reset,
    Reload,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Deserialize, Serialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ConfigureTarget {
    #[default]
    Server,
    Database,
    Role,
    Transaction,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ConfigureArgs {
    pub operation: ConfigureOperation,
    #[serde(default)]
    pub target: ConfigureTarget,
    #[serde(default)]
    #[schemars(
        description = "target database or role: its name. Empty is the served database or the connected role."
    )]
    pub name: String,
    #[serde(default)]
    #[schemars(description = "target role: keep the default to sessions in this database.")]
    pub in_database: String,
    #[serde(default)]
    #[schemars(description = "The parameter, such as work_mem or auto_explain.log_min_duration.")]
    pub parameter: String,
    #[serde(default)]
    #[schemars(
        description = "set: the value as text, such as 64MB, on, or a comma list for search_path."
    )]
    pub parameter_value: String,
    #[serde(default)]
    #[schemars(
        description = "target server: write the parameter and leave the reload for a later call."
    )]
    pub defer_reload: bool,
    #[serde(default)]
    pub dry_run: bool,
    #[serde(default)]
    #[schemars(description = "target transaction: the handle from pg_transaction begin.")]
    pub transaction: String,
}

pub(super) fn quoted_parameter(parameter: &str) -> Result<String> {
    let parts: Vec<String> = parameter
        .split('.')
        .map(|part| {
            validate_identifier("parameter", part)?;
            Ok(quote_identifier(&part.to_ascii_lowercase()))
        })
        .collect::<Result<_>>()?;
    Ok(parts.join("."))
}

fn is_quoted_list(parameter: &str) -> bool {
    QUOTED_LISTS
        .iter()
        .any(|name| parameter.eq_ignore_ascii_case(name))
}

pub(super) fn value_sql(parameter: &str, text: &str) -> String {
    if !is_quoted_list(parameter) || text.trim().is_empty() {
        return quote_literal(text);
    }
    let parts: Vec<String> = text
        .split(',')
        .map(|part| quote_literal(part.trim().trim_matches('"')))
        .collect();
    parts.join(", ")
}

fn value_without_secret(parameter: &str, stored_value: Option<&str>) -> String {
    match stored_value {
        None => "not set".to_owned(),
        Some(text) if !text.is_empty() && crate::secrets::is_secret_name(parameter) => {
            WITHHELD.to_owned()
        }
        Some(text) => crate::secrets::text_without_secrets(text),
    }
}

fn holds_a_secret(parameter: &str, text: &str) -> bool {
    value_without_secret(parameter, Some(text)) != text
}

fn value_probe(args: &ConfigureArgs, value_sql: String, detail: &str) -> Probe {
    let parameter = args.parameter.trim();
    let is_true = |sql: String| Probe {
        sql,
        expected: Some("true".to_owned()),
        detail: detail.to_owned(),
    };
    if args.operation != ConfigureOperation::Set {
        return Probe {
            sql: value_sql,
            expected: None,
            detail: detail.to_owned(),
        };
    }
    if is_quoted_list(parameter) {
        return is_true(format!("SELECT (({value_sql}) IS NOT NULL)::text"));
    }
    if holds_a_secret(parameter, &args.parameter_value) {
        return is_true(format!(
            "SELECT (({value_sql}) = {})::text",
            quote_literal(&args.parameter_value)
        ));
    }
    Probe {
        sql: value_sql,
        expected: Some(args.parameter_value.clone()),
        detail: detail.to_owned(),
    }
}

fn assignment(args: &ConfigureArgs) -> Result<String> {
    let parameter = args.parameter.trim();
    let name = quoted_parameter(parameter)?;
    Ok(match args.operation {
        ConfigureOperation::Set => format!(
            "SET {name} = {}",
            value_sql(parameter, &args.parameter_value)
        ),
        _ => format!("RESET {name}"),
    })
}

fn undo_call(
    call: &Call,
    args: &ConfigureArgs,
    old_value: Option<&str>,
    target_fields: serde_json::Value,
) -> change::Undo {
    let mut arguments = target_fields.as_object().cloned().unwrap_or_default();
    arguments.insert("parameter".to_owned(), json!(args.parameter.trim()));
    if old_value.is_some_and(|text| holds_a_secret(args.parameter.trim(), text)) {
        return undo_with(
            None,
            "set the old value again; it is not shown here, because it holds a password",
        );
    }
    let note = match old_value {
        Some(text) => {
            arguments.insert("operation".to_owned(), json!("set"));
            arguments.insert("parameter_value".to_owned(), json!(text));
            "sets the old value again"
        }
        None => {
            arguments.insert("operation".to_owned(), json!("reset"));
            "takes the entry away again"
        }
    };
    undo_with(
        next_call(
            call,
            tool_specs::PG_CONFIGURE.name,
            serde_json::Value::Object(arguments),
            note,
        ),
        note,
    )
}

fn details(
    args: &ConfigureArgs,
    old_value: Option<&str>,
    new_value: Option<&str>,
    needs_restart: bool,
) -> JsonObject {
    let mut details = JsonObject::new();
    details.insert("parameter".to_owned(), json!(args.parameter.trim()));
    let parameter = args.parameter.trim();
    details.insert(
        "old_value".to_owned(),
        json!(value_without_secret(parameter, old_value)),
    );
    details.insert(
        "new_value".to_owned(),
        json!(value_without_secret(parameter, new_value)),
    );
    details.insert("needs_restart".to_owned(), json!(needs_restart));
    details
}

#[derive(Debug, Default)]
struct ServerValue {
    context: String,
    value: Option<String>,
    source: String,
    is_restart_pending: bool,
}

async fn server_value(engine: &Engine, parameter: &str) -> Result<ServerValue> {
    let name = parameter.to_owned();
    let rows = engine
        .catalog_rows(
            "SELECT context::text, pg_catalog.current_setting(name, true)::text, source::text, pending_restart \
             FROM pg_catalog.pg_settings WHERE pg_catalog.lower(name) = pg_catalog.lower($1)",
            &[&name],
        )
        .await?;
    let Some(row) = rows.first() else {
        return Ok(ServerValue::default());
    };
    Ok(ServerValue {
        context: read_column(row, 0)?,
        value: read_column(row, 1)?,
        source: read_column(row, 2)?,
        is_restart_pending: read_column(row, 3)?,
    })
}

fn stored_entry_sql(parameter: &str) -> String {
    format!(
        "SELECT setting::text FROM pg_catalog.pg_file_settings WHERE pg_catalog.lower(name) = pg_catalog.lower({}) AND sourcefile LIKE '%postgresql.auto.conf' ORDER BY seqno DESC LIMIT 1",
        quote_literal(parameter)
    )
}

async fn alter_system_privilege(call: &Call, parameter: &str) -> RequiredPrivilege {
    let role = change::connected_role(call).await;
    if call.engine().features().supports_parameter_privileges() {
        return RequiredPrivilege {
            needed: format!("ALTER SYSTEM on the parameter `{parameter}`"),
            statement: format!(
                "GRANT ALTER SYSTEM ON PARAMETER {} TO {}",
                quoted_parameter(parameter).unwrap_or_default(),
                quote_identifier(&role)
            ),
        };
    }
    RequiredPrivilege {
        needed: "the SUPERUSER attribute, which ALTER SYSTEM needs before PostgreSQL 15".to_owned(),
        statement: format!("ALTER ROLE {} SUPERUSER", quote_identifier(&role)),
    }
}

fn reload_privilege(role: &str) -> RequiredPrivilege {
    RequiredPrivilege {
        needed: "EXECUTE on the function `pg_reload_conf`".to_owned(),
        statement: format!(
            "GRANT EXECUTE ON FUNCTION pg_catalog.pg_reload_conf() TO {}",
            quote_identifier(role)
        ),
    }
}

async fn write_and_reload_privilege(
    call: &Call,
    args: &ConfigureArgs,
) -> Result<RequiredPrivilege> {
    let write_privilege = alter_system_privilege(call, args.parameter.trim()).await;
    if args.defer_reload {
        return Ok(write_privilege);
    }
    let may_reload = is_true(
        call,
        "SELECT pg_catalog.has_function_privilege('pg_catalog.pg_reload_conf()', 'EXECUTE')::text",
    )
    .await?;
    if may_reload {
        return Ok(write_privilege);
    }
    let load_privilege = reload_privilege(&change::connected_role(call).await);
    Ok(RequiredPrivilege {
        needed: format!("{}, and {}", write_privilege.needed, load_privilege.needed),
        statement: format!(
            "{}; {}",
            write_privilege.statement, load_privilege.statement
        ),
    })
}

fn pending_reload_note(failure: &ToolFailure) -> String {
    let how = match failure.error() {
        Error::PrivilegeMissing {
            privilege,
            statement,
            ..
        } => format!("this role lacks {privilege}; an administrator gives it with: {statement}"),
        other => other.to_string(),
    };
    format!(
        "the setting is written, and the running server does not use it yet, because the reload failed: {how}. pg_configure with operation reload loads it later"
    )
}

async fn manual_undo_note(call: &Call, parameter: &str) -> String {
    let folder = change::fetch_text(
        call,
        "SELECT pg_catalog.current_setting('data_directory', true)::text",
        "",
    )
    .await
    .ok()
    .flatten();
    let config_file = folder.filter(|folder| !folder.is_empty()).map_or_else(
        || "postgresql.auto.conf in the data directory".to_owned(),
        |folder| format!("{folder}/postgresql.auto.conf"),
    );
    format!(
        "when the server does not start with the new value, no tool can reach it: delete the line that starts with `{parameter} =` in {config_file} and start it again"
    )
}

async fn reload(call: &Call) -> std::result::Result<(), ToolFailure> {
    let required_privilege = reload_privilege(&change::connected_role(call).await);
    let signalled = call
        .engine()
        .run_write(RELOAD_SQL, call.caps(1), &call.principal, None, false)
        .await
        .map(|_| ())
        .map_err(ToolFailure::from);
    match signalled {
        Ok(()) => Ok(()),
        Err(failure) => {
            Err(change::with_required_privilege(call, failure, &required_privilege).await)
        }
    }
}

async fn wait_for_reload(call: &Call, parameter: &str, before: &ServerValue) -> ServerValue {
    let mut current = ServerValue::default();
    for _ in 0..RELOAD_CHECKS {
        if let Ok(found) = server_value(call.engine(), parameter).await {
            current = found;
            if current.is_restart_pending != before.is_restart_pending
                || current.value != before.value
            {
                break;
            }
        }
        tokio::time::sleep(RELOAD_WAIT).await;
    }
    current
}

async fn change_server(call: &Call, args: &ConfigureArgs) -> Outcome {
    let parameter = args.parameter.trim();
    let sql = format!("ALTER SYSTEM {}", assignment(args)?);
    let before = server_value(call.engine(), parameter).await?;
    let entry_sql = stored_entry_sql(parameter);
    let stored = change::fetch_text(call, &entry_sql, "").await;
    let is_file_readable = stored.is_ok();
    let old_entry = stored.unwrap_or_default();
    let statements = vec![Statement {
        sql,
        kinds: &["AlterSystemStmt"],
        destructive_reason: None,
        is_within_transaction: false,
    }];
    let required_privilege = write_and_reload_privilege(call, args).await?;
    let run = make_run(args, "");
    let (outcome, sql_without_secrets) =
        change::apply(call, run, statements, &required_privilege).await?;
    let is_done = matches!(
        &outcome,
        Reply::Output(output) if output.facts.decision != Some(Decision::DryRun)
    );
    let mut notes = Vec::new();
    let mut current = ServerValue::default();
    let needs_restart = before.context == "postmaster";
    let mut is_loaded = true;
    if is_done {
        if args.defer_reload {
            notes.push(
                "written and not loaded yet; pg_configure with operation reload loads it"
                    .to_owned(),
            );
        } else {
            match reload(call).await {
                Ok(()) => current = wait_for_reload(call, parameter, &before).await,
                Err(failure) => {
                    is_loaded = false;
                    notes.push(pending_reload_note(&failure));
                }
            }
        }
        if needs_restart {
            notes.push(format!(
                "`{parameter}` takes effect when the PostgreSQL server restarts; OwnPG does not restart it"
            ));
            notes.push(manual_undo_note(call, parameter).await);
        }
        if matches!(before.context.as_str(), "backend" | "superuser-backend") {
            notes.push(
                "sessions that are open keep the old value; new ones use the new one".to_owned(),
            );
        }
        if matches!(
            current.source.as_str(),
            "client" | "session" | "database" | "user"
        ) {
            notes.push(format!(
                "the connection of OwnPG has its own value for `{parameter}` (from the {} level), which wins over the server's",
                current.source
            ));
        }
    }
    let check = if !is_file_readable {
        Probe {
            sql: format!(
                "SELECT count(*)::text FROM pg_catalog.pg_settings WHERE pg_catalog.lower(name) = pg_catalog.lower({})",
                quote_literal(parameter)
            ),
            expected: Some("1".to_owned()),
            detail: "PostgreSQL accepted the statement; this role cannot read pg_file_settings, so the file itself was not read".to_owned(),
        }
    } else {
        value_probe(
            args,
            entry_sql,
            if args.operation == ConfigureOperation::Set {
                "postgresql.auto.conf holds the new value"
            } else {
                "postgresql.auto.conf holds no entry for it any more"
            },
        )
    };
    let new_value = match args.operation {
        ConfigureOperation::Set => Some(args.parameter_value.clone()),
        _ => current.value.clone(),
    };
    let report = Report {
        operation: operation_name(args.operation),
        changed: match args.operation {
            ConfigureOperation::Set => format!("set `{parameter}` for the whole server"),
            _ => format!("took the ALTER SYSTEM entry of `{parameter}` away"),
        },
        check,
        undo: undo_call(
            call,
            args,
            old_entry.as_deref(),
            json!({"target": "server"}),
        ),
        next_calls: vec![
            next_call(
                call,
                tool_specs::PG_CONFIGURE.name,
                json!({"operation": "reload"}),
                "load the written setting once the role may do it",
            )
            .filter(|_| !is_loaded),
            next_call(
                call,
                tool_specs::PG_SETTINGS.name,
                json!({"pattern": parameter}),
                "read the value the server uses now",
            ),
        ],
        notes,
        details: details(
            args,
            before.value.as_deref(),
            new_value.as_deref(),
            needs_restart,
        ),
    };
    change::report_change(call, Ok(outcome), "", sql_without_secrets, report).await
}

const fn operation_name(operation: ConfigureOperation) -> &'static str {
    match operation {
        ConfigureOperation::Set => "set",
        ConfigureOperation::Reset => "reset",
        ConfigureOperation::Reload => "reload",
    }
}

fn make_run<'a>(args: &ConfigureArgs, transaction: &'a str) -> RunOptions<'a> {
    RunOptions {
        tool: tool_specs::PG_CONFIGURE.name,
        dry_run: args.dry_run,
        confirm: true,
        transaction,
        timeout: None,
    }
}

fn stored_default_sql(parameter: &str, database: Option<&str>, role: Option<&str>) -> String {
    let oid_of = |name: Option<&str>, table: &str, column: &str| {
        name.map_or_else(
            || "0::oid".to_owned(),
            |name| {
                format!(
                    "(SELECT oid FROM pg_catalog.{table} WHERE {column} = {})",
                    quote_literal(name)
                )
            },
        )
    };
    format!(
        "SELECT pg_catalog.substr(entry, pg_catalog.strpos(entry, '=') + 1) FROM pg_catalog.pg_db_role_setting s, pg_catalog.unnest(s.setconfig) AS entry \
         WHERE s.setdatabase = {} AND s.setrole = {} AND pg_catalog.lower(pg_catalog.split_part(entry, '=', 1)) = pg_catalog.lower({})",
        oid_of(database, "pg_database", "datname"),
        oid_of(role, "pg_roles", "rolname"),
        quote_literal(parameter)
    )
}

async fn is_true(call: &Call, sql: &str) -> Result<bool> {
    Ok(change::fetch_text(call, sql, "").await?.as_deref() == Some("true"))
}

fn parameter_privilege(call: &Call, parameter: &str, role: &str) -> RequiredPrivilege {
    if call.engine().features().supports_parameter_privileges() {
        return RequiredPrivilege {
            needed: format!("SET on the parameter `{parameter}`"),
            statement: format!(
                "GRANT SET ON PARAMETER {} TO {}",
                quoted_parameter(parameter).unwrap_or_default(),
                quote_identifier(role)
            ),
        };
    }
    RequiredPrivilege {
        needed: format!("the SUPERUSER attribute, which `{parameter}` needs before PostgreSQL 15"),
        statement: format!("ALTER ROLE {} SUPERUSER", quote_identifier(role)),
    }
}

async fn change_stored_default(call: &Call, args: &ConfigureArgs) -> Outcome {
    let parameter = args.parameter.trim();
    let role = change::connected_role(call).await;
    let is_role = args.target == ConfigureTarget::Role;
    let served = call.context.databases.served().settings();
    let own_database = served.database.value.clone();
    let name = match args.name.trim() {
        "" if is_role => role.clone(),
        "" => own_database,
        given => given.to_owned(),
    };
    validate_identifier("name", &name)?;
    let database_scope = Some(args.in_database.trim()).filter(|text| !text.is_empty());
    if let Some(database) = database_scope {
        if !is_role {
            return Err(Error::ArgumentInvalid {
                argument: "in_database".to_owned(),
                detail: "it goes with target role; for a database, put its name in `name`"
                    .to_owned(),
            }
            .into());
        }
        validate_identifier("in_database", database)?;
    }
    let quoted = quote_identifier(&name);
    let clause = assignment(args)?;
    let (statement, stored_sql, required_privilege) = if is_role {
        let scope = database_scope.map_or_else(String::new, |database| {
            format!(" IN DATABASE {}", quote_identifier(database))
        });
        let required_privilege = if name == role {
            parameter_privilege(call, parameter, &role)
        } else {
            RequiredPrivilege {
                needed: format!("CREATEROLE with ADMIN OPTION on the role `{name}`"),
                statement: format!(
                    "ALTER ROLE {} CREATEROLE; GRANT {quoted} TO {} WITH ADMIN OPTION",
                    quote_identifier(&role),
                    quote_identifier(&role)
                ),
            }
        };
        (
            Statement {
                sql: format!("ALTER ROLE {quoted}{scope} {clause}"),
                kinds: &["AlterRoleSetStmt"],
                destructive_reason: None,
                is_within_transaction: false,
            },
            stored_default_sql(parameter, database_scope, Some(&name)),
            required_privilege,
        )
    } else {
        let is_owner = is_true(
            call,
            &format!(
                "SELECT pg_catalog.pg_has_role(datdba, 'USAGE')::text FROM pg_catalog.pg_database WHERE datname = {}",
                quote_literal(&name)
            ),
        )
        .await?;
        let required_privilege = if is_owner {
            parameter_privilege(call, parameter, &role)
        } else {
            RequiredPrivilege {
                needed: format!("ownership of the database `{name}`"),
                statement: format!(
                    "ALTER DATABASE {quoted} OWNER TO {}",
                    quote_identifier(&role)
                ),
            }
        };
        (
            Statement {
                sql: format!("ALTER DATABASE {quoted} {clause}"),
                kinds: &["AlterDatabaseSetStmt"],
                destructive_reason: None,
                is_within_transaction: false,
            },
            stored_default_sql(parameter, Some(&name), None),
            required_privilege,
        )
    };
    let transaction = args.transaction.trim();
    let old_value = change::fetch_text(call, &stored_sql, transaction).await?;
    let is_set = args.operation == ConfigureOperation::Set;
    let check = value_probe(
        args,
        stored_sql,
        if is_set {
            "pg_db_role_setting holds the new value"
        } else {
            "pg_db_role_setting holds no entry for it any more"
        },
    );
    let (kind, mut target_fields) = if is_role {
        ("role", json!({"target": "role", "name": name}))
    } else {
        ("database", json!({"target": "database", "name": name}))
    };
    if let (Some(database), Some(fields)) = (database_scope, target_fields.as_object_mut()) {
        fields.insert("in_database".to_owned(), json!(database));
    }
    let report = Report {
        operation: operation_name(args.operation),
        changed: if is_set {
            format!("set the default of `{parameter}` for the {kind} `{name}`")
        } else {
            format!("took the default of `{parameter}` away from the {kind} `{name}`")
        },
        check,
        undo: undo_call(call, args, old_value.as_deref(), target_fields),
        next_calls: Vec::new(),
        notes: vec![
            "sessions that are open keep the old value; new ones use the new one".to_owned(),
        ],
        details: details(
            args,
            old_value.as_deref(),
            is_set.then_some(args.parameter_value.as_str()),
            false,
        ),
    };
    let done = change::run(
        call,
        make_run(args, transaction),
        vec![statement],
        &required_privilege,
        report,
    )
    .await?;
    if transaction.is_empty() && !args.dry_run {
        let touched = if is_role {
            database_scope
        } else {
            Some(name.as_str())
        };
        call.context.databases.refresh(touched).await;
    }
    Ok(done)
}

pub(super) fn refuse_local_search_path(call: &Call) -> Error {
    Error::StatementRefused {
        file: None,
        rule: "the search path of a call comes from its `schema` argument, so a SET LOCAL search_path would not reach the next statement; pass `schema` on each call instead".to_owned(),
        mode: call.settings().mode.value.to_string(),
    }
}

async fn change_transaction(call: &Call, args: &ConfigureArgs) -> Outcome {
    let parameter = args.parameter.trim();
    let transaction = args.transaction.trim();
    let mut missing = Missing::new();
    missing.need("transaction", !transaction.is_empty());
    missing.finish("set in a transaction")?;
    if parameter.eq_ignore_ascii_case("search_path") {
        return Err(refuse_local_search_path(call).into());
    }
    let name = quoted_parameter(parameter)?;
    let is_set = args.operation == ConfigureOperation::Set;
    let sql = if is_set {
        format!(
            "SET LOCAL {name} = {}",
            value_sql(parameter, &args.parameter_value)
        )
    } else {
        format!("SET LOCAL {name} TO DEFAULT")
    };
    let read_sql = format!(
        "SELECT pg_catalog.current_setting({}, true)::text",
        quote_literal(parameter)
    );
    let old_value = change::fetch_text(call, &read_sql, transaction).await?;
    let check = if !is_set {
        Probe {
            sql: format!(
                "SELECT (setting IS NOT DISTINCT FROM reset_val)::text FROM pg_catalog.pg_settings WHERE pg_catalog.lower(name) = pg_catalog.lower({})",
                quote_literal(parameter)
            ),
            expected: Some("true".to_owned()),
            detail: "the transaction uses the default again".to_owned(),
        }
    } else if parameter.contains('.') {
        value_probe(args, read_sql, "the transaction uses the new value")
    } else {
        Probe {
            sql: format!(
                "SELECT source::text FROM pg_catalog.pg_settings WHERE pg_catalog.lower(name) = pg_catalog.lower({})",
                quote_literal(parameter)
            ),
            expected: Some("session".to_owned()),
            detail: "pg_settings shows the value as set by this transaction".to_owned(),
        }
    };
    let role = change::connected_role(call).await;
    let required_privilege = parameter_privilege(call, parameter, &role);
    let undo = undo_call(
        call,
        args,
        old_value.as_deref().filter(|text| !text.is_empty()),
        json!({"target": "transaction", "transaction": transaction}),
    );
    let report = Report {
        operation: operation_name(args.operation),
        changed: format!("set `{parameter}` until the transaction ends"),
        check,
        undo,
        next_calls: Vec::new(),
        notes: Vec::new(),
        details: details(
            args,
            old_value.as_deref(),
            is_set.then_some(args.parameter_value.as_str()),
            false,
        ),
    };
    let statement = Statement {
        sql,
        kinds: &["VariableSetStmt"],
        destructive_reason: None,
        is_within_transaction: false,
    };
    change::run(
        call,
        make_run(args, transaction),
        vec![statement],
        &required_privilege,
        report,
    )
    .await
}

async fn reload_only(call: &Call, args: &ConfigureArgs) -> Outcome {
    let classification = crate::render::verify(RELOAD_SQL, &["SelectStmt"])?;
    if args.dry_run {
        return super::write::dry_run_reply(RELOAD_SQL, &classification);
    }
    let started = change::fetch_text(call, "SELECT pg_catalog.now()::text", "").await?;
    reload(call).await?;
    let report = Report {
        operation: "reload",
        changed: "the server reads its configuration files again".to_owned(),
        check: Probe {
            sql: format!(
                "SELECT (pg_catalog.pg_conf_load_time() >= {}::timestamptz - interval '1 second')::text",
                quote_literal(started.as_deref().unwrap_or("now"))
            ),
            expected: Some("true".to_owned()),
            detail: "pg_conf_load_time shows the new load".to_owned(),
        },
        undo: undo_with(
            None,
            "a reload has no undo; set or reset the parameter that is wrong",
        ),
        next_calls: vec![next_call(
            call,
            tool_specs::PG_SETTINGS.name,
            json!({"changed_only": true}),
            "read the values that differ from the defaults",
        )],
        notes: Vec::new(),
        details: JsonObject::new(),
    };
    for _ in 0..RELOAD_CHECKS {
        if change::run_probe(call, &report.check, "").await.has_passed {
            break;
        }
        tokio::time::sleep(RELOAD_WAIT).await;
    }
    let done = super::ToolOutput::structured(&json!({}), String::new())?
        .with_facts(super::read::facts_for(&classification));
    change::report_change(
        call,
        Ok(done.into()),
        "",
        vec![RELOAD_SQL.to_owned()],
        report,
    )
    .await
}

pub fn configure(call: Call, args: ConfigureArgs) -> BoxFuture<'static, Outcome> {
    Box::pin(async move {
        if args.operation == ConfigureOperation::Reload {
            return reload_only(&call, &args).await;
        }
        let mut missing = Missing::new();
        missing.need("parameter", !args.parameter.trim().is_empty());
        missing.finish(operation_name(args.operation))?;
        match args.target {
            ConfigureTarget::Server => change_server(&call, &args).await,
            ConfigureTarget::Database | ConfigureTarget::Role => {
                change_stored_default(&call, &args).await
            }
            ConfigureTarget::Transaction => change_transaction(&call, &args).await,
        }
    })
}

pub fn routes() -> Result<Vec<Route>> {
    Ok(vec![route::<ConfigureArgs, ChangeOutput, _>(
        &tool_specs::PG_CONFIGURE,
        DESCRIPTION,
        configure,
    )?])
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::render::verify;

    fn args(fields: serde_json::Value) -> ConfigureArgs {
        serde_json::from_value(fields).unwrap()
    }

    #[test]
    fn a_list_is_quoted_item_by_item_and_other_values_stay_one_text() {
        assert_eq!(value_sql("search_path", "app, \"$user\""), "'app', '$user'");
        assert_eq!(value_sql("work_mem", "64MB"), "'64MB'");
        assert_eq!(
            value_sql("log_destination", "stderr, csvlog"),
            "'stderr, csvlog'"
        );
        assert_eq!(
            quoted_parameter("Auto_Explain.log_min_duration").unwrap(),
            "\"auto_explain\".\"log_min_duration\""
        );
        assert!(quoted_parameter("").is_err());
    }

    #[test]
    fn each_target_renders_a_statement_of_its_own_kind() {
        let set =
            args(json!({"operation": "set", "parameter": "work_mem", "parameter_value": "8MB"}));
        let clause = assignment(&set).unwrap();
        for (head, kind) in [
            ("ALTER SYSTEM", "AlterSystemStmt"),
            ("ALTER DATABASE \"a\"", "AlterDatabaseSetStmt"),
            ("ALTER ROLE \"a\" IN DATABASE \"b\"", "AlterRoleSetStmt"),
        ] {
            verify(&format!("{head} {clause}"), &[kind]).unwrap();
        }
        let system = verify(&format!("ALTER SYSTEM {clause}"), &["AlterSystemStmt"]).unwrap();
        assert!(system.runs_outside_transaction);
        let reset = args(json!({"operation": "reset", "parameter": "work_mem"}));
        assert_eq!(assignment(&reset).unwrap(), "RESET \"work_mem\"");
    }

    #[test]
    fn a_value_with_a_password_is_never_shown() {
        for (parameter, parameter_value) in [
            ("primary_conninfo", "host=a password=hunter2"),
            (
                "primary_conninfo",
                "postgresql://ann:hunter2@db.example/app",
            ),
            ("app.api_token", "hunter2"),
        ] {
            assert!(!value_without_secret(parameter, Some(parameter_value)).contains("hunter2"));
            let set = args(
                json!({"operation": "set", "parameter": parameter, "parameter_value": parameter_value}),
            );
            let probe = value_probe(&set, "SELECT 1".to_owned(), "x");
            assert_eq!(probe.expected.as_deref(), Some("true"), "{parameter}");
            let sql = format!("ALTER DATABASE \"a\" {}", assignment(&set).unwrap());
            let value_without_secret =
                crate::secrets::sql_without_secrets("AlterDatabaseSetStmt", &sql);
            assert!(
                !value_without_secret.contains("hunter2"),
                "{value_without_secret}"
            );
        }
        assert_eq!(value_without_secret("work_mem", Some("8MB")), "8MB");
        assert_eq!(
            value_without_secret("password_encryption", Some("scram-sha-256")),
            "scram-sha-256"
        );
        assert_eq!(value_without_secret("work_mem", None), "not set");
    }
}
