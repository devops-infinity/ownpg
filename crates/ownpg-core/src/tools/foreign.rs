use std::collections::BTreeMap;

use futures_util::future::BoxFuture;
use rmcp::model::JsonObject;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::change::{
    self, Probe, Report, RequiredPrivilege, RunOptions, Statement, TypedCall, Undo, next_call,
    no_undo, undo_with,
};
use super::ddl::{Missing, cascade_suffix, if_exists_clause, if_not_exists_clause, scoped_name};
use super::listing::{ListOrChange, field, list_answer, missing_object, read_objects};
use super::{Call, Outcome, Route, ToolFailure, route};
use crate::error::{Error, Result};
use crate::render::{
    expression, identifier_list, quote_identifier, quote_literal, type_name, validate_identifier,
};
use crate::secrets::is_secret_name;
use crate::shape::Caps;
use crate::tool_specs;

const SERVER_DESCRIPTION: &str = "Manage foreign servers, the addresses of other databases that this one reads through foreign tables. create takes a wrapper (postgres_fdw by default) and its options, such as {\"host\": \"db2\", \"port\": \"5432\", \"dbname\": \"shop\"}, and installs the extension of the wrapper when it is missing. alter sets or drops single options. rename, set_owner, and drop change one; a server with foreign tables needs cascade: true. list shows servers, their options, and how many mappings and tables use them. After create: pg_user_mapping holds the login, and pg_foreign_table brings the tables.";
const MAPPING_DESCRIPTION: &str = "Manage user mappings, the login that a local role uses on a foreign server. create and alter take user and password for postgres_fdw, or any options of another wrapper. role is the local role; empty is the connected role, and PUBLIC covers every role without its own mapping. A password is stored by PostgreSQL and appears in no answer, no log, and no dry run. list shows which roles have a mapping.";
const TABLE_DESCRIPTION: &str = "Manage foreign tables, which read and write rows of another server. import brings every table of a remote schema, or the ones in tables, with their columns. create makes one by hand with columns and options, such as {\"schema_name\": \"public\", \"table_name\": \"orders\"}. After either, the answer says whether a row can be read. alter sets or drops options of the table, or of one column. rename, set_owner, and drop change it here and never on the other server. Read rows with pg_run_query and change them with pg_insert, pg_update, and pg_delete, as with any table. list shows table, server, and options.";

type Options = BTreeMap<String, String>;

fn option_name(name: &str) -> Result<String> {
    validate_identifier("options", name.trim())?;
    Ok(quote_identifier(name.trim()))
}

fn option_clause(options: &Options) -> Result<String> {
    if options.is_empty() {
        return Ok(String::new());
    }
    let parts: Vec<String> = options
        .iter()
        .map(|(name, value)| Ok(format!("{} {}", option_name(name)?, quote_literal(value))))
        .collect::<Result<_>>()?;
    Ok(format!(" OPTIONS ({})", parts.join(", ")))
}

fn option_changes(
    old_options: &JsonObject,
    new_options: &Options,
    dropped_names: &[String],
) -> Result<Option<String>> {
    let mut parts = Vec::new();
    for (name, option_value) in new_options {
        parts.push(format!(
            "{} {} {}",
            if old_options.contains_key(name) {
                "SET"
            } else {
                "ADD"
            },
            option_name(name)?,
            quote_literal(option_value)
        ));
    }
    for name in dropped_names {
        parts.push(format!("DROP {}", option_name(name)?));
    }
    Ok((!parts.is_empty()).then(|| format!("OPTIONS ({})", parts.join(", "))))
}

fn option_undo(
    old_options: &JsonObject,
    new_options: &Options,
    dropped_names: &[String],
) -> Option<(JsonObject, Vec<String>)> {
    let mut undo_fields = JsonObject::new();
    let mut added_names = Vec::new();
    for name in new_options.keys().chain(dropped_names) {
        if is_secret_name(name) {
            return None;
        }
        match old_options.get(name) {
            Some(value) => {
                undo_fields.insert(name.clone(), value.clone());
            }
            None => added_names.push(name.clone()),
        }
    }
    Some((undo_fields, added_names))
}

fn options_of(row: &JsonObject) -> JsonObject {
    row.get("options")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default()
}

const fn options_sql() -> &'static str {
    "(SELECT coalesce(pg_catalog.jsonb_object_agg(o.option_name, o.option_value), '{}') FROM pg_catalog.pg_options_to_table"
}

fn catalog_probe(catalog: &str, column: &str, name: &str, is_there: bool) -> Probe {
    Probe {
        sql: format!(
            "SELECT count(*)::text FROM pg_catalog.{catalog} WHERE {column} = {}",
            quote_literal(name)
        ),
        expected: Some(if is_there { "1" } else { "0" }.to_owned()),
        detail: if is_there {
            format!("{catalog} lists `{name}`")
        } else {
            format!("{catalog} no longer lists `{name}`")
        },
    }
}

async fn is_true(call: &Call, condition: &str, transaction: &str) -> Result<bool> {
    let sql = format!("SELECT ({condition})::text");
    Ok(change::fetch_text(call, &sql, transaction)
        .await?
        .as_deref()
        == Some("true"))
}

fn ownership(kind: &str, name: &str, sql_name: &str, role: &str) -> RequiredPrivilege {
    RequiredPrivilege {
        needed: format!("ownership of the {} `{name}`", kind.to_ascii_lowercase()),
        statement: format!(
            "ALTER {kind} {sql_name} OWNER TO {}",
            quote_identifier(role)
        ),
    }
}

fn usage(kind: &str, name: &str, role: &str) -> RequiredPrivilege {
    RequiredPrivilege {
        needed: format!("USAGE on the {} `{name}`", kind.to_ascii_lowercase()),
        statement: format!(
            "GRANT USAGE ON {kind} {} TO {}",
            quote_identifier(name),
            quote_identifier(role)
        ),
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ServerOperation {
    List,
    Create,
    Alter,
    Rename,
    SetOwner,
    Drop,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ServerArgs {
    pub operation: ServerOperation,
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    #[schemars(description = "create: the foreign-data wrapper; empty is postgres_fdw.")]
    pub wrapper: String,
    #[serde(default)]
    #[schemars(description = "create and alter: option names with their values.")]
    pub options: Options,
    #[serde(default)]
    #[schemars(description = "alter: option names to take away.")]
    pub options_to_drop: Vec<String>,
    #[serde(default)]
    pub version: String,
    #[serde(default)]
    pub new_name: String,
    #[serde(default)]
    pub owner: String,
    #[serde(default)]
    pub if_not_exists: bool,
    #[serde(default)]
    pub if_exists: bool,
    #[serde(default)]
    pub cascade: bool,
    #[serde(default)]
    pub dry_run: bool,
    #[serde(default)]
    pub confirm: bool,
    #[serde(default)]
    pub transaction: String,
}

async fn read_servers(call: &Call, name: &str) -> Result<Vec<JsonObject>> {
    let named = name.to_owned();
    let sql = format!(
        "SELECT s.srvname::text AS name, w.fdwname::text AS wrapper, pg_catalog.pg_get_userbyid(s.srvowner)::text AS owner, s.srvtype AS type, s.srvversion AS version, \
         {}(s.srvoptions) o) AS options, \
         (SELECT count(*) FROM pg_catalog.pg_user_mappings m WHERE m.srvid = s.oid) AS user_mapping_count, \
         (SELECT count(*) FROM pg_catalog.pg_foreign_table t WHERE t.ftserver = s.oid) AS foreign_table_count \
         FROM pg_catalog.pg_foreign_server s JOIN pg_catalog.pg_foreign_data_wrapper w ON w.oid = s.srvfdw WHERE $1 = '' OR s.srvname = $1 ORDER BY s.srvname",
        options_sql()
    );
    read_objects(call, &sql, &[&named]).await
}

async fn require_server(call: &Call, argument: &str, name: &str) -> Result<JsonObject> {
    read_servers(call, name)
        .await?
        .into_iter()
        .next()
        .ok_or_else(|| missing_object(argument, "foreign server", name))
}

fn server_call(call: &Call, arguments: Value, reason: &str) -> Option<TypedCall> {
    next_call(call, tool_specs::PG_FOREIGN_SERVER.name, arguments, reason)
}

async fn create_server(call: &Call, args: &ServerArgs, run: RunOptions<'_>) -> Outcome {
    let name = args.name.trim();
    let wrapper = match args.wrapper.trim() {
        "" => "postgres_fdw",
        given => given,
    };
    validate_identifier("wrapper", wrapper)?;
    let role = change::connected_role(call).await;
    let literal = quote_literal(wrapper);
    let has_wrapper = is_true(
        call,
        &format!(
            "EXISTS (SELECT 1 FROM pg_catalog.pg_foreign_data_wrapper WHERE fdwname = {literal})"
        ),
        run.transaction,
    )
    .await?;
    let mut statements = Vec::new();
    let mut notes = Vec::new();
    let mut required_privilege = usage("FOREIGN DATA WRAPPER", wrapper, &role);
    if !has_wrapper {
        let is_available = is_true(
            call,
            &format!(
                "EXISTS (SELECT 1 FROM pg_catalog.pg_available_extensions WHERE name = {literal})"
            ),
            run.transaction,
        )
        .await?;
        if !is_available {
            return Err(Error::ArgumentInvalid {
                argument: "wrapper".to_owned(),
                detail: format!(
                    "this database has no foreign-data wrapper `{wrapper}`, and the server has no extension of that name to install; its package has to be installed on the database host first"
                ),
            }
            .into());
        }
        let sql = format!(
            "CREATE EXTENSION IF NOT EXISTS {} SCHEMA {}",
            quote_identifier(wrapper),
            quote_identifier(&call.settings().schema.value)
        );
        required_privilege = super::missing_privileges::superuser_privilege(
            &format!("the extension `{wrapper}`, which reaches other servers"),
            &format!(
                "{sql}; GRANT USAGE ON FOREIGN DATA WRAPPER {} TO {}",
                quote_identifier(wrapper),
                quote_identifier(&role)
            ),
        );
        statements.push(Statement::new(sql, &["CreateExtensionStmt"]));
        notes.push(format!(
            "installed the extension `{wrapper}` as well, because it was missing"
        ));
    }
    let version = match args.version.trim() {
        "" => String::new(),
        version => format!(" VERSION {}", quote_literal(version)),
    };
    let was_there = !read_servers(call, name).await?.is_empty();
    statements.push(Statement::new(
        format!(
            "CREATE SERVER{} {}{version} FOREIGN DATA WRAPPER {}{}",
            if_not_exists_clause(args.if_not_exists),
            quote_identifier(name),
            quote_identifier(wrapper),
            option_clause(&args.options)?
        ),
        &["CreateForeignServerStmt"],
    ));
    let report = Report {
        operation: "create",
        changed: if was_there {
            format!("the foreign server `{name}` was there already, so nothing changed")
        } else {
            format!("created the foreign server `{name}`")
        },
        check: catalog_probe("pg_foreign_server", "srvname", name, true),
        undo: if was_there {
            no_undo("nothing changed, so there is nothing to undo")
        } else {
            undo_with(
                server_call(
                    call,
                    json!({"operation": "drop", "name": name}),
                    "removes the new server",
                ),
                "drop the new server",
            )
        },
        next_calls: vec![
            next_call(
                call,
                tool_specs::PG_USER_MAPPING.name,
                json!({"operation": "create", "server": name, "user": "REMOTE_USER"}),
                "store the login for the other server; add `password`",
            ),
            next_call(
                call,
                tool_specs::PG_FOREIGN_TABLE.name,
                json!({"operation": "import", "server": name, "remote_schema": "public"}),
                "bring the tables of a remote schema here, once the login stands",
            ),
        ],
        notes,
        details: JsonObject::new(),
    };
    change::run(call, run, statements, &required_privilege, report).await
}

pub fn foreign_server(call: Call, args: ServerArgs) -> BoxFuture<'static, Outcome> {
    Box::pin(async move {
        let name = args.name.trim();
        if args.operation == ServerOperation::List {
            return list_answer(
                "foreign servers",
                read_servers(&call, name).await?,
                Vec::new(),
            );
        }
        let mut missing = Missing::new();
        missing.need("name", !name.is_empty());
        missing.finish("foreign server")?;
        validate_identifier("name", name)?;
        let run = RunOptions {
            tool: tool_specs::PG_FOREIGN_SERVER.name,
            dry_run: args.dry_run,
            confirm: args.confirm,
            transaction: &args.transaction,
            timeout: None,
        };
        if args.operation == ServerOperation::Create {
            return create_server(&call, &args, run).await;
        }
        let quoted = quote_identifier(name);
        let role = change::connected_role(&call).await;
        let required_privilege = ownership("SERVER", name, &quoted, &role);
        let found = read_servers(&call, name).await?.into_iter().next();
        let row = match found {
            Some(row) => row,
            None if args.operation == ServerOperation::Drop && args.if_exists => JsonObject::new(),
            None if !args.transaction.trim().is_empty() => JsonObject::new(),
            None => return Err(missing_object("name", "foreign server", name).into()),
        };
        let report = |operation, changed: String, check, undo| Report {
            operation,
            changed,
            check,
            undo,
            next_calls: vec![server_call(
                &call,
                json!({"operation": "list"}),
                "see the servers with their options",
            )],
            notes: Vec::new(),
            details: JsonObject::new(),
        };
        let (statement, report) = match args.operation {
            ServerOperation::Alter => {
                let old_options = options_of(&row);
                let mut clauses = Vec::new();
                if !args.version.trim().is_empty() {
                    clauses.push(format!("VERSION {}", quote_literal(args.version.trim())));
                }
                clauses.extend(option_changes(
                    &old_options,
                    &args.options,
                    &args.options_to_drop,
                )?);
                if clauses.is_empty() {
                    return Err(nothing_to_alter("options, options_to_drop, or version").into());
                }
                let undo = match option_undo(&old_options, &args.options, &args.options_to_drop) {
                    Some((undo_fields, added)) => undo_with(
                        server_call(
                            &call,
                            json!({"operation": "alter", "name": name, "options": undo_fields, "options_to_drop": added}),
                            "sets the old options again",
                        ),
                        "set the old options again",
                    ),
                    None => no_undo(SECRET_IS_NOT_REPEATED),
                };
                (
                    Statement::new(
                        format!("ALTER SERVER {quoted} {}", clauses.join(" ")),
                        &["AlterForeignServerStmt"],
                    ),
                    report(
                        "alter",
                        format!(
                            "changed the foreign server `{name}`; new sessions use the new options"
                        ),
                        options_probe(
                            &format!(
                                "SELECT srvoptions FROM pg_catalog.pg_foreign_server WHERE srvname = {}",
                                quote_literal(name)
                            ),
                            &args.options,
                            &args.options_to_drop,
                        ),
                        undo,
                    ),
                )
            }
            ServerOperation::Rename => {
                let new_name = args.new_name.trim();
                validate_identifier("new_name", new_name)?;
                (
                    Statement::new(
                        format!(
                            "ALTER SERVER {quoted} RENAME TO {}",
                            quote_identifier(new_name)
                        ),
                        &["RenameStmt"],
                    ),
                    report(
                        "rename",
                        format!("renamed the foreign server `{name}` to `{new_name}`"),
                        catalog_probe("pg_foreign_server", "srvname", new_name, true),
                        undo_with(
                            server_call(
                                &call,
                                json!({"operation": "rename", "name": new_name, "new_name": name}),
                                "gives the old name back",
                            ),
                            "rename it back",
                        ),
                    ),
                )
            }
            ServerOperation::SetOwner => {
                let owner = args.owner.trim();
                validate_identifier("owner", owner)?;
                (
                    Statement::new(
                        format!("ALTER SERVER {quoted} OWNER TO {}", quote_identifier(owner)),
                        &["AlterOwnerStmt"],
                    ),
                    report(
                        "set_owner",
                        format!("gave the foreign server `{name}` to `{owner}`"),
                        Probe {
                            sql: format!(
                                "SELECT pg_catalog.pg_get_userbyid(srvowner)::text FROM pg_catalog.pg_foreign_server WHERE srvname = {}",
                                quote_literal(name)
                            ),
                            expected: Some(owner.to_owned()),
                            detail: "pg_foreign_server shows the new owner".to_owned(),
                        },
                        undo_with(
                            server_call(
                                &call,
                                json!({"operation": "set_owner", "name": name, "owner": field(&row, "owner")}),
                                "gives it back to the old owner",
                            ),
                            "give it back to the old owner",
                        ),
                    ),
                )
            }
            ServerOperation::Drop | ServerOperation::List | ServerOperation::Create => {
                let undo = if row.is_empty() {
                    no_undo("nothing changed, so there is nothing to undo")
                } else {
                    let options: JsonObject = options_of(&row)
                        .into_iter()
                        .filter(|(name, _)| !is_secret_name(name))
                        .collect();
                    undo_with(
                        server_call(
                            &call,
                            json!({"operation": "create", "name": name, "wrapper": field(&row, "wrapper"), "options": options}),
                            "makes the server again, without its user mappings and foreign tables",
                        ),
                        "make the server again; its user mappings and foreign tables are gone, and no row on the other server was touched",
                    )
                };
                (
                    Statement::new(
                        format!(
                            "DROP SERVER{} {quoted}{}",
                            if_exists_clause(args.if_exists),
                            cascade_suffix(args.cascade)
                        ),
                        &["DropStmt"],
                    ),
                    report(
                        "drop",
                        if row.is_empty() {
                            format!(
                                "the database had no foreign server `{name}`, so nothing changed"
                            )
                        } else {
                            format!("dropped the foreign server `{name}`")
                        },
                        catalog_probe("pg_foreign_server", "srvname", name, false),
                        undo,
                    ),
                )
            }
        };
        change::run(&call, run, vec![statement], &required_privilege, report).await
    })
}

const SECRET_IS_NOT_REPEATED: &str =
    "set the old values again yourself; a password is among them, and OwnPG never repeats one";

fn nothing_to_alter(what: &str) -> Error {
    Error::ArgumentInvalid {
        argument: "operation".to_owned(),
        detail: format!("alter needs {what}"),
    }
}

fn options_probe(options_of: &str, new_options: &Options, dropped_names: &[String]) -> Probe {
    let names = |names: Vec<&String>| {
        let quoted_names: Vec<String> = names.into_iter().map(|name| quote_literal(name)).collect();
        format!("ARRAY[{}]::text[]", quoted_names.join(", "))
    };
    let new_options: Vec<&String> = new_options.keys().collect();
    let set_option_count = new_options.len();
    Probe {
        sql: format!(
            "SELECT count(*) FILTER (WHERE o.option_name = ANY ({})) || '/' || count(*) FILTER (WHERE o.option_name = ANY ({})) FROM pg_catalog.pg_options_to_table(({options_of})) AS o(option_name, option_value)",
            names(new_options),
            names(dropped_names.iter().collect())
        ),
        expected: Some(format!("{set_option_count}/0")),
        detail: "the catalog holds the options that were set and none that were dropped".to_owned(),
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum MappingOperation {
    List,
    Create,
    Alter,
    Drop,
}

#[derive(Clone, PartialEq, Eq, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct MappingArgs {
    pub operation: MappingOperation,
    #[serde(default)]
    #[schemars(description = "The foreign server. Empty for list shows all.")]
    pub server: String,
    #[serde(default)]
    #[schemars(description = "The local role, or PUBLIC. Empty is the connected role.")]
    pub role: String,
    #[serde(default)]
    #[schemars(description = "The user name on the other server.")]
    pub user: String,
    #[serde(default)]
    #[schemars(
        description = "The password on the other server; it appears in no answer and no log."
    )]
    pub password: String,
    #[serde(default)]
    #[schemars(description = "Further options of the wrapper.")]
    pub options: Options,
    #[serde(default)]
    #[schemars(description = "alter: option names to take away.")]
    pub options_to_drop: Vec<String>,
    #[serde(default)]
    pub if_not_exists: bool,
    #[serde(default)]
    pub if_exists: bool,
    #[serde(default)]
    pub dry_run: bool,
    #[serde(default)]
    pub confirm: bool,
    #[serde(default)]
    pub transaction: String,
}

impl std::fmt::Debug for MappingArgs {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MappingArgs")
            .field("operation", &self.operation)
            .field("server", &self.server)
            .field("role", &self.role)
            .field("user", &self.user)
            .finish_non_exhaustive()
    }
}

async fn read_mappings(call: &Call, server: &str) -> Result<Vec<JsonObject>> {
    let named = server.to_owned();
    let sql = format!(
        "SELECT m.srvname::text AS server, CASE WHEN m.umuser = 0 THEN 'PUBLIC' ELSE m.usename::text END AS role, \
         {}(m.umoptions) o) AS options, m.umoptions IS NOT NULL AS has_readable_options \
         FROM pg_catalog.pg_user_mappings m WHERE $1 = '' OR m.srvname = $1 ORDER BY 1, 2",
        options_sql()
    );
    read_objects(call, &sql, &[&named]).await
}

pub fn user_mapping(call: Call, args: MappingArgs) -> BoxFuture<'static, Outcome> {
    Box::pin(async move {
        let server = args.server.trim();
        if args.operation == MappingOperation::List {
            return list_answer(
                "user mappings",
                read_mappings(&call, server).await?,
                Vec::new(),
            );
        }
        let mut missing = Missing::new();
        missing.need("server", !server.is_empty());
        missing.finish("user mapping")?;
        validate_identifier("server", server)?;
        let connected_role = change::connected_role(&call).await;
        let role = match args.role.trim() {
            "" => connected_role.clone(),
            role if role.eq_ignore_ascii_case("public") => "PUBLIC".to_owned(),
            role => role.to_owned(),
        };
        let role_sql = if role == "PUBLIC" {
            role.clone()
        } else {
            validate_identifier("role", &role)?;
            quote_identifier(&role)
        };
        let mut options = args.options.clone();
        for (name, option_value) in [
            ("user", args.user.trim()),
            ("password", args.password.as_str()),
        ] {
            if !option_value.is_empty() {
                options.insert(name.to_owned(), option_value.to_owned());
            }
        }
        let owner = read_servers(&call, server)
            .await?
            .first()
            .map(|row| field(row, "owner").to_owned());
        if owner.is_none() && args.transaction.trim().is_empty() {
            return Err(missing_object("server", "foreign server", server).into());
        }
        let required_privilege = if role == connected_role {
            usage("FOREIGN SERVER", server, &connected_role)
        } else {
            ownership("SERVER", server, &quote_identifier(server), &connected_role)
        };
        let old_mapping = read_mappings(&call, server)
            .await?
            .into_iter()
            .find(|row| field(row, "role") == role);
        let mapping_call = |arguments: Value, reason: &str| {
            next_call(&call, tool_specs::PG_USER_MAPPING.name, arguments, reason)
        };
        let probe = |is_there: bool| Probe {
            sql: format!(
                "SELECT count(*)::text FROM pg_catalog.pg_user_mappings WHERE srvname = {} AND CASE WHEN umuser = 0 THEN 'PUBLIC' ELSE usename::text END = {}",
                quote_literal(server),
                quote_literal(&role)
            ),
            expected: Some(if is_there { "1" } else { "0" }.to_owned()),
            detail: if is_there {
                "pg_user_mappings lists it"
            } else {
                "pg_user_mappings no longer lists it"
            }
            .to_owned(),
        };
        let target = format!("FOR {role_sql} SERVER {}", quote_identifier(server));
        let import = next_call(
            &call,
            tool_specs::PG_FOREIGN_TABLE.name,
            json!({"operation": "import", "server": server, "remote_schema": "public"}),
            "bring the tables of a remote schema here",
        );
        let is_hidden = old_mapping
            .as_ref()
            .is_some_and(|row| row.get("has_readable_options") == Some(&Value::Bool(false)));
        let (statement, report) = match args.operation {
            MappingOperation::Create | MappingOperation::List => {
                let was_there = old_mapping.is_some();
                let changed = if was_there {
                    format!("`{role}` had a mapping for `{server}` already, so nothing changed")
                } else {
                    format!("`{role}` now has a login for the foreign server `{server}`")
                };
                (
                    Statement::new(
                        format!(
                            "CREATE USER MAPPING{} {target}{}",
                            if_not_exists_clause(args.if_not_exists),
                            option_clause(&options)?
                        ),
                        &["CreateUserMappingStmt"],
                    ),
                    Report {
                        operation: "create",
                        changed,
                        check: probe(true),
                        undo: if was_there {
                            no_undo("nothing changed, so there is nothing to undo")
                        } else {
                            undo_with(
                                mapping_call(
                                    json!({"operation": "drop", "server": server, "role": role}),
                                    "removes the new mapping",
                                ),
                                "drop the new mapping",
                            )
                        },
                        next_calls: vec![import],
                        notes: Vec::new(),
                        details: JsonObject::new(),
                    },
                )
            }
            MappingOperation::Alter => {
                let row = old_mapping.unwrap_or_default();
                let old_options = options_of(&row);
                let clause = option_changes(&old_options, &options, &args.options_to_drop)?
                    .ok_or_else(|| {
                        nothing_to_alter("user, password, options, or options_to_drop")
                    })?;
                let undo = match option_undo(&old_options, &options, &args.options_to_drop) {
                    Some((undo_fields, added)) => undo_with(
                        mapping_call(
                            json!({"operation": "alter", "server": server, "role": role, "options": undo_fields, "options_to_drop": added}),
                            "sets the old options again",
                        ),
                        "set the old options again",
                    ),
                    None => no_undo(SECRET_IS_NOT_REPEATED),
                };
                (
                    Statement::new(
                        format!("ALTER USER MAPPING {target} {clause}"),
                        &["AlterUserMappingStmt"],
                    ),
                    Report {
                        operation: "alter",
                        changed: format!(
                            "changed the login of `{role}` for the foreign server `{server}`"
                        ),
                        check: probe(true),
                        undo,
                        next_calls: vec![import],
                        notes: Vec::new(),
                        details: JsonObject::new(),
                    },
                )
            }
            MappingOperation::Drop => (
                Statement::new(
                    format!(
                        "DROP USER MAPPING{} {target}",
                        if_exists_clause(args.if_exists)
                    ),
                    &["DropUserMappingStmt"],
                ),
                Report {
                    operation: "drop",
                    changed: if old_mapping.is_some() {
                        format!("dropped the login of `{role}` for the foreign server `{server}`")
                    } else {
                        format!("`{role}` had no mapping for `{server}`, so nothing changed")
                    },
                    check: probe(false),
                    undo: match &old_mapping {
                        Some(row) => {
                            let kept: JsonObject = options_of(row)
                                .into_iter()
                                .filter(|(name, _)| !is_secret_name(name))
                                .collect();
                            undo_with(
                                mapping_call(
                                    json!({"operation": "create", "server": server, "role": role, "options": kept}),
                                    "makes it again; add the password, because it is left out here",
                                ),
                                "make it again with its password",
                            )
                        }
                        None => no_undo("nothing changed, so there is nothing to undo"),
                    },
                    next_calls: vec![mapping_call(
                        json!({"operation": "list", "server": server}),
                        "see the mappings that are left",
                    )],
                    notes: Vec::new(),
                    details: JsonObject::new(),
                },
            ),
        };
        let run = RunOptions {
            tool: tool_specs::PG_USER_MAPPING.name,
            dry_run: args.dry_run,
            confirm: args.confirm,
            transaction: &args.transaction,
            timeout: None,
        };
        if args.operation == MappingOperation::Alter && is_hidden && !args.dry_run {
            return alter_hidden_login(
                &call,
                run,
                &target,
                &options,
                &args.options_to_drop,
                &required_privilege,
                report,
            )
            .await;
        }
        change::run(&call, run, vec![statement], &required_privilege, report).await
    })
}

const HIDDEN_LOGIN: &str = "PostgreSQL shows the options of this login to nobody but its own role and a superuser, so the old values are not known here; set the old login again to go back";

async fn alter_hidden_login(
    call: &Call,
    run: RunOptions<'_>,
    target: &str,
    options: &Options,
    dropped_names: &[String],
    required_privilege: &RequiredPrivilege,
    report: Report,
) -> Outcome {
    let mut assumed_options: JsonObject = options
        .keys()
        .map(|name| (name.clone(), Value::Null))
        .collect();
    loop {
        let clause = option_changes(&assumed_options, options, dropped_names)?
            .ok_or_else(|| nothing_to_alter("user, password, options, or options_to_drop"))?;
        let statement = Statement::new(
            format!("ALTER USER MAPPING {target} {clause}"),
            &["AlterUserMappingStmt"],
        );
        match change::apply(call, run, vec![statement], required_privilege).await {
            Ok((reply, shown)) => {
                let report = Report {
                    undo: no_undo(HIDDEN_LOGIN),
                    ..report
                };
                return change::report_change(call, Ok(reply), run.transaction, shown, report)
                    .await;
            }
            Err(failure) => {
                let missing = missing_option_name(&failure).filter(|name| {
                    assumed_options.contains_key(name) && options.contains_key(name)
                });
                let Some(name) = missing else {
                    return Err(failure);
                };
                assumed_options.remove(&name);
            }
        }
    }
}

fn missing_option_name(failure: &ToolFailure) -> Option<String> {
    let Error::SqlFailed {
        sqlstate: Some(state),
        message,
    } = failure.error()
    else {
        return None;
    };
    if state != "42704" {
        return None;
    }
    let (_, rest) = message.split_once('"')?;
    let (name, after) = rest.split_once('"')?;
    after.contains("not found").then(|| name.to_owned())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ForeignTableOperation {
    List,
    Import,
    Create,
    Alter,
    Rename,
    SetOwner,
    Drop,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ForeignColumn {
    pub name: String,
    pub data_type: String,
    #[serde(default)]
    pub not_null: bool,
    #[serde(default)]
    pub default: String,
    #[serde(default)]
    #[schemars(description = "Such as {\"column_name\": \"its name on the other server\"}.")]
    pub options: Options,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ForeignTableArgs {
    pub operation: ForeignTableOperation,
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub server: String,
    #[serde(default)]
    #[schemars(description = "import: the schema on the other server; empty is public.")]
    pub remote_schema: String,
    #[serde(default)]
    #[schemars(
        description = "import: only these remote tables. drop: these foreign tables instead of name."
    )]
    pub tables: Vec<String>,
    #[serde(default)]
    #[schemars(description = "import: every table but these.")]
    pub except_tables: Vec<String>,
    #[serde(default)]
    pub columns: Vec<ForeignColumn>,
    #[serde(default)]
    #[schemars(description = "Options of the table, of the import, or of `column`.")]
    pub options: Options,
    #[serde(default)]
    #[schemars(description = "alter: option names to take away.")]
    pub options_to_drop: Vec<String>,
    #[serde(default)]
    #[schemars(description = "alter: change the options of this column instead of the table.")]
    pub column: String,
    #[serde(default)]
    pub new_name: String,
    #[serde(default)]
    pub owner: String,
    #[serde(default)]
    pub if_not_exists: bool,
    #[serde(default)]
    pub if_exists: bool,
    #[serde(default)]
    pub cascade: bool,
    #[serde(default)]
    pub dry_run: bool,
    #[serde(default)]
    pub confirm: bool,
    #[serde(default)]
    pub transaction: String,
}

const TABLES_SQL: &str = "SELECT c.relname::text AS name, n.nspname::text AS schema, s.srvname::text AS server, pg_catalog.pg_get_userbyid(c.relowner)::text AS owner";

async fn read_foreign_tables(call: &Call, schema: &str, name: &str) -> Result<Vec<JsonObject>> {
    let sql = format!(
        "{TABLES_SQL}, {}(t.ftoptions) o) AS options, \
         (SELECT pg_catalog.jsonb_agg(pg_catalog.jsonb_build_object('name', a.attname, 'data_type', pg_catalog.format_type(a.atttypid, a.atttypmod), 'not_null', a.attnotnull, \
             'options', {}(a.attfdwoptions) o)) ORDER BY a.attnum) \
          FROM pg_catalog.pg_attribute a WHERE a.attrelid = c.oid AND a.attnum > 0 AND NOT a.attisdropped) AS columns \
         FROM pg_catalog.pg_foreign_table t JOIN pg_catalog.pg_class c ON c.oid = t.ftrelid JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace \
         JOIN pg_catalog.pg_foreign_server s ON s.oid = t.ftserver WHERE n.nspname = $1 AND ($2 = '' OR c.relname = $2) ORDER BY 1",
        options_sql(),
        options_sql()
    );
    read_objects(call, &sql, &[&schema.to_owned(), &name.to_owned()]).await
}

fn table_call(call: &Call, arguments: Value, reason: &str) -> Option<TypedCall> {
    next_call(call, tool_specs::PG_FOREIGN_TABLE.name, arguments, reason)
}

fn relation_probe(schema: &str, name: &str, is_there: bool) -> Probe {
    Probe {
        sql: format!(
            "SELECT count(*)::text FROM pg_catalog.pg_class c JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace WHERE c.relkind = 'f' AND n.nspname = {} AND c.relname = {}",
            quote_literal(schema),
            quote_literal(name)
        ),
        expected: Some(if is_there { "1" } else { "0" }.to_owned()),
        detail: if is_there {
            format!("pg_class lists the foreign table `{schema}.{name}`")
        } else {
            format!("pg_class no longer lists the foreign table `{schema}.{name}`")
        },
    }
}

async fn try_to_read(
    call: &Call,
    table: &str,
    transaction: &str,
    details: &mut JsonObject,
    notes: &mut Vec<String>,
) {
    let caps = Caps {
        row_cap: 1,
        byte_cap: 1_024,
        cell_cap: 64,
    };
    let sql = format!("SELECT 1 FROM {table} LIMIT 1");
    let handle_id = Some(transaction.trim()).filter(|handle_id| !handle_id.is_empty());
    let read = match handle_id {
        Some(handle_id) => {
            call.engine()
                .run_write(&sql, caps, &call.principal, Some(handle_id), false)
                .await
        }
        None => call.engine().run_read(&sql, caps).await,
    };
    details.insert("can_read_a_row".to_owned(), json!(read.is_ok()));
    if let Err(error) = read {
        notes.push(format!(
            "the other server did not answer a read of {table}: {}; check the options with pg_foreign_server and the login with pg_user_mapping",
            crate::secrets::text_without_secrets(&error.to_string())
        ));
    }
}

fn read_call(call: &Call, table: &str) -> Option<TypedCall> {
    next_call(
        call,
        tool_specs::PG_RUN_QUERY.name,
        json!({"sql": format!("SELECT * FROM {table} LIMIT 20")}),
        "read rows of the other server",
    )
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FarTrouble {
    NoServer,
    NoLogin,
    LoginRefused,
    NotReached,
}

impl FarTrouble {
    fn of(state: &str, message: &str) -> Option<Self> {
        let lower = message.to_ascii_lowercase();
        let is_about_the_login = ["password", "authentication", "pg_hba", "role "]
            .iter()
            .any(|word| lower.contains(word));
        match state {
            "42704" if lower.starts_with("user mapping ") => Some(Self::NoLogin),
            "42704" if lower.starts_with("server ") => Some(Self::NoServer),
            "2F003" | "28P01" | "28000" => Some(Self::LoginRefused),
            state if !state.starts_with("08") => None,
            _ if is_about_the_login => Some(Self::LoginRefused),
            _ => Some(Self::NotReached),
        }
    }

    const fn note(self) -> &'static str {
        match self {
            Self::NoServer => {
                "The database has no foreign server of that name. pg_foreign_server list shows the servers, and create makes one."
            }
            Self::NoLogin => {
                "This role has no login for the foreign server. Make one with pg_user_mapping create, with the user and the password of the other server, then send the call again."
            }
            Self::LoginRefused => {
                "The other server was reached and refused the login. Set the right user and password with pg_user_mapping alter, then send the call again."
            }
            Self::NotReached => {
                "The other server did not answer. Compare host, port, and dbname in pg_foreign_server list, correct them with alter, then send the call again; the address counts from the PostgreSQL host, not from OwnPG."
            }
        }
    }
}

fn with_far_trouble(call: &Call, failure: ToolFailure, server: &str) -> ToolFailure {
    let trouble = match failure.error() {
        Error::SqlFailed {
            sqlstate: Some(state),
            message,
        } => FarTrouble::of(state, message),
        _ => None,
    };
    let Some(trouble) = trouble else {
        return failure;
    };
    let mapping_call = |arguments: Value, reason: &str| {
        next_call(call, tool_specs::PG_USER_MAPPING.name, arguments, reason)
    };
    let calls = match trouble {
        FarTrouble::NoServer => vec![server_call(
            call,
            json!({"operation": "list"}),
            "see the foreign servers of this database",
        )],
        FarTrouble::NoLogin => vec![mapping_call(
            json!({"operation": "create", "server": server, "user": "REMOTE_USER"}),
            "stores the login of this role; put in the user of the other server, and its password as `password`",
        )],
        FarTrouble::LoginRefused => vec![mapping_call(
            json!({"operation": "alter", "server": server, "user": "REMOTE_USER"}),
            "corrects the login of this role; put in the user of the other server, and its password as `password`",
        )],
        FarTrouble::NotReached => vec![server_call(
            call,
            json!({"operation": "list", "name": server}),
            "see the address that PostgreSQL uses",
        )],
    };
    failure
        .with_note(trouble.note())
        .with_next_calls(change::as_values(calls))
}

fn make_table_run(args: &ForeignTableArgs) -> RunOptions<'_> {
    RunOptions {
        tool: tool_specs::PG_FOREIGN_TABLE.name,
        dry_run: args.dry_run,
        confirm: args.confirm,
        transaction: &args.transaction,
        timeout: None,
    }
}

async fn server_usage_privilege(
    call: &Call,
    server: &str,
    schema: &str,
) -> Result<RequiredPrivilege> {
    let role = change::connected_role(call).await;
    let may_create = is_true(
        call,
        &format!(
            "coalesce((SELECT pg_catalog.has_schema_privilege(oid, 'CREATE') FROM pg_catalog.pg_namespace WHERE nspname = {}), true)",
            quote_literal(schema)
        ),
        "",
    )
    .await?;
    if may_create {
        return Ok(usage("FOREIGN SERVER", server, &role));
    }
    Ok(RequiredPrivilege {
        needed: format!("CREATE on the schema `{schema}`"),
        statement: format!(
            "GRANT CREATE ON SCHEMA {} TO {}",
            quote_identifier(schema),
            quote_identifier(&role)
        ),
    })
}

async fn import(call: &Call, args: &ForeignTableArgs) -> Outcome {
    let server = args.server.trim();
    let schema = call.settings().schema.value.clone();
    let remote = match args.remote_schema.trim() {
        "" => "public",
        given => given,
    };
    validate_identifier("remote_schema", remote)?;
    if !args.tables.is_empty() && !args.except_tables.is_empty() {
        return Err(Error::ArgumentInvalid {
            argument: "except_tables".to_owned(),
            detail: "send tables or except_tables, not both".to_owned(),
        }
        .into());
    }
    let only = if !args.tables.is_empty() {
        format!(" LIMIT TO ({})", identifier_list("tables", &args.tables)?)
    } else if !args.except_tables.is_empty() {
        format!(
            " EXCEPT ({})",
            identifier_list("except_tables", &args.except_tables)?
        )
    } else {
        String::new()
    };
    let transaction = args.transaction.trim();
    let names_sql = format!(
        "SELECT coalesce(pg_catalog.jsonb_agg(c.relname ORDER BY c.relname), '[]')::text FROM pg_catalog.pg_class c JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace WHERE c.relkind = 'f' AND n.nspname = {}",
        quote_literal(&schema)
    );
    let names = |text: Option<String>| -> Vec<String> {
        text.and_then(|text| serde_json::from_str(&text).ok())
            .unwrap_or_default()
    };
    let before = names(change::fetch_text(call, &names_sql, transaction).await?);
    let required_privilege = server_usage_privilege(call, server, &schema).await?;
    let sql = format!(
        "IMPORT FOREIGN SCHEMA {}{only} FROM SERVER {} INTO {}{}",
        quote_identifier(remote),
        quote_identifier(server),
        quote_identifier(&schema),
        option_clause(&args.options)?
    );
    let statements = vec![Statement::new(sql, &["ImportForeignSchemaStmt"])];
    let (reply, shown) = change::apply(call, make_table_run(args), statements, &required_privilege)
        .await
        .map_err(|failure| with_far_trouble(call, failure, server))?;
    let mut details = JsonObject::new();
    let mut notes = Vec::new();
    let mut imported_tables = Vec::new();
    if change::did_run(&reply) {
        imported_tables = names(change::fetch_text(call, &names_sql, transaction).await?);
        imported_tables.retain(|name| !before.contains(name));
        details.insert("tables".to_owned(), json!(imported_tables));
        if let Some(first) = imported_tables.first() {
            let table = format!("{}.{}", quote_identifier(&schema), quote_identifier(first));
            try_to_read(call, &table, transaction, &mut details, &mut notes).await;
        } else {
            notes.push(format!(
                "the remote schema `{remote}` gave no table; the login on the other server may lack the right to see them, or `tables` names none that exists"
            ));
        }
    }
    let quoted_names: Vec<String> = imported_tables
        .iter()
        .map(|name| quote_literal(name))
        .collect();
    let report = Report {
        operation: "import",
        changed: format!(
            "brought {} foreign table(s) from `{remote}` on `{server}` into the schema `{schema}`",
            imported_tables.len()
        ),
        check: Probe {
            sql: format!(
                "SELECT count(*)::text FROM pg_catalog.pg_class c JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace WHERE c.relkind = 'f' AND n.nspname = {} AND c.relname = ANY (ARRAY[{}]::text[])",
                quote_literal(&schema),
                quoted_names.join(", ")
            ),
            expected: Some(imported_tables.len().to_string()),
            detail: "pg_class lists every table that was brought in".to_owned(),
        },
        undo: if imported_tables.is_empty() {
            no_undo("nothing came in, so there is nothing to undo")
        } else {
            undo_with(
                table_call(
                    call,
                    json!({"operation": "drop", "tables": imported_tables}),
                    "takes the foreign tables away; the other server keeps its rows",
                ),
                "drop the new foreign tables",
            )
        },
        next_calls: vec![
            imported_tables.first().and_then(|first| {
                read_call(
                    call,
                    &format!("{}.{}", quote_identifier(&schema), quote_identifier(first)),
                )
            }),
            table_call(
                call,
                json!({"operation": "list"}),
                "see the foreign tables with their columns",
            ),
        ],
        notes,
        details,
    };
    change::report_change(call, Ok(reply), transaction, shown, report).await
}

fn column_sql(column: &ForeignColumn) -> Result<String> {
    validate_identifier("columns", &column.name)?;
    let mut sql = format!(
        "{} {}{}",
        quote_identifier(&column.name),
        type_name("columns", &column.data_type)?,
        option_clause(&column.options)?
    );
    if !column.default.trim().is_empty() {
        sql.push_str(&format!(
            " DEFAULT {}",
            expression("default", &column.default)?
        ));
    }
    if column.not_null {
        sql.push_str(" NOT NULL");
    }
    Ok(sql)
}

async fn create_table(call: &Call, args: &ForeignTableArgs) -> Outcome {
    let table = scoped_name(call, "name", &args.name)?;
    let server = args.server.trim();
    let mut missing = Missing::new();
    missing.need("columns", !args.columns.is_empty());
    missing.finish("create")?;
    let columns: Vec<String> = args.columns.iter().map(column_sql).collect::<Result<_>>()?;
    let was_there = !read_foreign_tables(call, &table.schema, &table.name)
        .await?
        .is_empty();
    let required_privilege = server_usage_privilege(call, server, &table.schema).await?;
    let sql = format!(
        "CREATE FOREIGN TABLE{} {} ({}) SERVER {}{}",
        if_not_exists_clause(args.if_not_exists),
        table.sql(),
        columns.join(", "),
        quote_identifier(server),
        option_clause(&args.options)?
    );
    let statements = vec![Statement::new(sql, &["CreateForeignTableStmt"])];
    let (reply, shown) = change::apply(call, make_table_run(args), statements, &required_privilege)
        .await
        .map_err(|failure| with_far_trouble(call, failure, server))?;
    let mut details = JsonObject::new();
    let mut notes = Vec::new();
    if change::did_run(&reply) {
        try_to_read(
            call,
            &table.sql(),
            &args.transaction,
            &mut details,
            &mut notes,
        )
        .await;
    }
    let report = Report {
        operation: "create",
        changed: if was_there {
            format!(
                "the foreign table `{}` was there already, so nothing changed",
                table.display()
            )
        } else {
            format!("created the foreign table `{}`", table.display())
        },
        check: relation_probe(&table.schema, &table.name, true),
        undo: if was_there {
            no_undo("nothing changed, so there is nothing to undo")
        } else {
            undo_with(
                table_call(
                    call,
                    json!({"operation": "drop", "name": table.sql()}),
                    "takes the foreign table away; the other server keeps its rows",
                ),
                "drop the foreign table",
            )
        },
        next_calls: vec![read_call(call, &table.sql())],
        notes,
        details,
    };
    change::report_change(call, Ok(reply), &args.transaction, shown, report).await
}

fn alter_options(
    call: &Call,
    args: &ForeignTableArgs,
    row: &JsonObject,
    table: &crate::render::QualifiedName,
) -> Result<(Statement, Probe, Undo)> {
    let column = args.column.trim();
    let old_options = if column.is_empty() {
        options_of(row)
    } else {
        validate_identifier("column", column)?;
        row.get("columns")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(Value::as_object)
            .find(|options_source| field(options_source, "name") == column)
            .map(options_of)
            .unwrap_or_default()
    };
    let clause = option_changes(&old_options, &args.options, &args.options_to_drop)?
        .ok_or_else(|| nothing_to_alter("options or options_to_drop"))?;
    let column_clause = if column.is_empty() {
        String::new()
    } else {
        format!("ALTER COLUMN {} ", quote_identifier(column))
    };
    let relation = format!("{}::pg_catalog.regclass", quote_literal(&table.sql()));
    let options_source = if column.is_empty() {
        format!("SELECT ftoptions FROM pg_catalog.pg_foreign_table WHERE ftrelid = {relation}")
    } else {
        format!(
            "SELECT attfdwoptions FROM pg_catalog.pg_attribute WHERE attrelid = {relation} AND attname = {}",
            quote_literal(column)
        )
    };
    let undo = match option_undo(&old_options, &args.options, &args.options_to_drop) {
        Some((undo_fields, added)) => undo_with(
            table_call(
                call,
                json!({"operation": "alter", "name": table.sql(), "column": column, "options": undo_fields, "options_to_drop": added}),
                "sets the old options again",
            ),
            "set the old options again",
        ),
        None => no_undo(SECRET_IS_NOT_REPEATED),
    };
    Ok((
        Statement::new(
            format!(
                "ALTER FOREIGN TABLE {} {column_clause}{clause}",
                table.sql()
            ),
            &["AlterTableStmt"],
        ),
        options_probe(&options_source, &args.options, &args.options_to_drop),
        undo,
    ))
}

fn create_fields(row: &JsonObject) -> Value {
    json!({
        "operation": "create", "name": quote_identifier(field(row, "name")), "schema": field(row, "schema"),
        "server": field(row, "server"), "columns": row.get("columns"), "options": options_of(row)
    })
}

fn is_as_imported(row: &JsonObject) -> bool {
    let has_its_name = |options: &JsonObject, option: &str, name: &str, is_needed: bool| {
        options
            .get(option)
            .map_or(!is_needed, |given| given.as_str() == Some(name))
    };
    let columns = row.get("columns").and_then(Value::as_array);
    has_its_name(&options_of(row), "table_name", field(row, "name"), true)
        && columns
            .into_iter()
            .flatten()
            .filter_map(Value::as_object)
            .all(|column| {
                has_its_name(
                    &options_of(column),
                    "column_name",
                    field(column, "name"),
                    false,
                )
            })
}

fn one_import(rows: &[JsonObject]) -> Option<JsonObject> {
    let place = |row: &JsonObject| {
        let remote_schema = options_of(row).get("schema_name")?.as_str()?.to_owned();
        Some((
            field(row, "server").to_owned(),
            field(row, "schema").to_owned(),
            remote_schema,
        ))
    };
    let first = place(rows.first()?)?;
    if !rows
        .iter()
        .all(|row| is_as_imported(row) && place(row).as_ref() == Some(&first))
    {
        return None;
    }
    let (server, schema, remote_schema) = first;
    let tables: Vec<&str> = rows.iter().map(|row| field(row, "name")).collect();
    Some(JsonObject::from_iter([
        ("operation".to_owned(), json!("import")),
        ("server".to_owned(), json!(server)),
        ("schema".to_owned(), json!(schema)),
        ("remote_schema".to_owned(), json!(remote_schema)),
        ("tables".to_owned(), json!(tables)),
    ]))
}

async fn drop_tables(call: &Call, args: &ForeignTableArgs) -> Outcome {
    let given_names: Vec<&String> = if args.tables.is_empty() {
        vec![&args.name]
    } else {
        args.tables.iter().collect()
    };
    let mut names = Vec::new();
    for name in given_names {
        let quoted = if args.tables.is_empty() || name.contains('"') || name.contains('.') {
            name.clone()
        } else {
            quote_identifier(name)
        };
        names.push(scoped_name(call, "name", &quoted)?);
    }
    let mut old_tables = Vec::new();
    for name in &names {
        old_tables.extend(read_foreign_tables(call, &name.schema, &name.name).await?);
    }
    let sql_names: Vec<String> = names.iter().map(|name| name.sql()).collect();
    let role = change::connected_role(call).await;
    let first = names
        .first()
        .ok_or_else(|| missing_object("name", "foreign table", ""))?;
    let undo = match old_tables.as_slice() {
        [] => no_undo("nothing changed, so there is nothing to undo"),
        [row] => undo_with(
            table_call(
                call,
                json!({
                    "operation": "create", "name": first.sql(), "server": field(row, "server"),
                    "columns": row.get("columns"), "options": options_of(row)
                }),
                "makes the foreign table again; the other server kept its rows",
            ),
            "make the foreign table again",
        ),
        rows => match one_import(rows) {
            Some(again) => undo_with(
                table_call(
                    call,
                    Value::Object(again),
                    "brings the tables in again; the other server kept its rows",
                ),
                "import the tables again",
            ),
            None => no_undo(
                "one import cannot bring these tables back, because they come from more than one place or were changed here; make each one again with pg_foreign_table create, from `dropped` in the details",
            ),
        },
    };
    let mut details = JsonObject::new();
    if old_tables.len() > 1 {
        let dropped: Vec<Value> = old_tables.iter().map(create_fields).collect();
        details.insert("dropped".to_owned(), json!(dropped));
    }
    let name_conditions: Vec<String> = names
        .iter()
        .map(|name| {
            format!(
                "({}, {})",
                quote_literal(&name.schema),
                quote_literal(&name.name)
            )
        })
        .collect();
    let report = Report {
        operation: "drop",
        changed: format!(
            "dropped {} foreign table(s); the other server keeps its rows",
            old_tables.len()
        ),
        check: Probe {
            sql: format!(
                "SELECT count(*)::text FROM pg_catalog.pg_class c JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace WHERE (n.nspname::text, c.relname::text) IN ({})",
                name_conditions.join(", ")
            ),
            expected: Some("0".to_owned()),
            detail: "pg_class no longer lists them".to_owned(),
        },
        undo,
        next_calls: vec![table_call(
            call,
            json!({"operation": "list"}),
            "see the foreign tables that are left",
        )],
        notes: Vec::new(),
        details,
    };
    let statements = vec![Statement::new(
        format!(
            "DROP FOREIGN TABLE{} {}{}",
            if_exists_clause(args.if_exists),
            sql_names.join(", "),
            cascade_suffix(args.cascade)
        ),
        &["DropStmt"],
    )];
    let required_privilege = ownership("FOREIGN TABLE", &first.display(), &first.sql(), &role);
    change::run(
        call,
        make_table_run(args),
        statements,
        &required_privilege,
        report,
    )
    .await
}

async fn change_table(call: &Call, args: &ForeignTableArgs) -> Outcome {
    let table = scoped_name(call, "name", &args.name)?;
    let row = read_foreign_tables(call, &table.schema, &table.name)
        .await?
        .into_iter()
        .next();
    let row = match row {
        Some(row) => row,
        None if !args.transaction.trim().is_empty() => JsonObject::new(),
        None => return Err(missing_object("name", "foreign table", &table.display()).into()),
    };
    let role = change::connected_role(call).await;
    let mut required_privilege = ownership("FOREIGN TABLE", &table.display(), &table.sql(), &role);
    let (operation, changed, statement, check, undo) = match args.operation {
        ForeignTableOperation::Rename => {
            let new_name = args.new_name.trim();
            validate_identifier("new_name", new_name)?;
            let moved = format!(
                "{}.{}",
                quote_identifier(&table.schema),
                quote_identifier(new_name)
            );
            (
                "rename",
                format!(
                    "renamed the foreign table `{}` to `{new_name}`; its name on the other server stays",
                    table.display()
                ),
                Statement::new(
                    format!(
                        "ALTER FOREIGN TABLE {} RENAME TO {}",
                        table.sql(),
                        quote_identifier(new_name)
                    ),
                    &["RenameStmt"],
                ),
                relation_probe(&table.schema, new_name, true),
                undo_with(
                    table_call(
                        call,
                        json!({"operation": "rename", "name": moved, "new_name": table.name}),
                        "gives the old name back",
                    ),
                    "rename it back",
                ),
            )
        }
        ForeignTableOperation::SetOwner => {
            let owner = args.owner.trim();
            validate_identifier("owner", owner)?;
            if field(&row, "owner") == role {
                required_privilege = change::membership_privilege(owner, &role);
            }
            (
                "set_owner",
                format!("gave the foreign table `{}` to `{owner}`", table.display()),
                Statement::new(
                    format!(
                        "ALTER FOREIGN TABLE {} OWNER TO {}",
                        table.sql(),
                        quote_identifier(owner)
                    ),
                    &["AlterTableStmt"],
                ),
                Probe {
                    sql: format!(
                        "SELECT pg_catalog.pg_get_userbyid(relowner)::text FROM pg_catalog.pg_class WHERE oid = {}::pg_catalog.regclass",
                        quote_literal(&table.sql())
                    ),
                    expected: Some(owner.to_owned()),
                    detail: "pg_class shows the new owner".to_owned(),
                },
                undo_with(
                    table_call(
                        call,
                        json!({"operation": "set_owner", "name": table.sql(), "owner": field(&row, "owner")}),
                        "gives it back to the old owner",
                    ),
                    "give it back to the old owner",
                ),
            )
        }
        _ => {
            let (statement, check, undo) = alter_options(call, args, &row, &table)?;
            (
                "alter",
                format!(
                    "changed the options of the foreign table `{}`",
                    table.display()
                ),
                statement,
                check,
                undo,
            )
        }
    };
    let report = Report {
        operation,
        changed,
        check,
        undo,
        next_calls: vec![table_call(
            call,
            json!({"operation": "list"}),
            "see the foreign tables with their options",
        )],
        notes: Vec::new(),
        details: JsonObject::new(),
    };
    change::run(
        call,
        make_table_run(args),
        vec![statement],
        &required_privilege,
        report,
    )
    .await
}

pub fn foreign_table(call: Call, args: ForeignTableArgs) -> BoxFuture<'static, Outcome> {
    Box::pin(async move {
        if args.operation == ForeignTableOperation::List {
            let schema = call.settings().schema.value.clone();
            let rows = read_foreign_tables(&call, &schema, args.name.trim()).await?;
            return list_answer("foreign tables", rows, Vec::new());
        }
        if matches!(
            args.operation,
            ForeignTableOperation::Import | ForeignTableOperation::Create
        ) {
            let server = args.server.trim();
            let mut missing = Missing::new();
            missing.need("server", !server.is_empty());
            missing.finish("foreign table")?;
            validate_identifier("server", server)?;
            if args.transaction.trim().is_empty() {
                require_server(&call, "server", server).await?;
            }
        }
        let answered: std::result::Result<_, ToolFailure> = match args.operation {
            ForeignTableOperation::Import => import(&call, &args).await,
            ForeignTableOperation::Create => create_table(&call, &args).await,
            ForeignTableOperation::Drop => drop_tables(&call, &args).await,
            _ => change_table(&call, &args).await,
        };
        answered
    })
}

pub fn routes() -> Result<Vec<Route>> {
    Ok(vec![
        route::<ServerArgs, ListOrChange, _>(
            &tool_specs::PG_FOREIGN_SERVER,
            SERVER_DESCRIPTION,
            foreign_server,
        )?,
        route::<MappingArgs, ListOrChange, _>(
            &tool_specs::PG_USER_MAPPING,
            MAPPING_DESCRIPTION,
            user_mapping,
        )?,
        route::<ForeignTableArgs, ListOrChange, _>(
            &tool_specs::PG_FOREIGN_TABLE,
            TABLE_DESCRIPTION,
            foreign_table,
        )?,
    ])
}

#[cfg(test)]
mod tests {
    use super::*;

    fn options(pairs: &[(&str, &str)]) -> Options {
        pairs
            .iter()
            .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
            .collect()
    }

    #[test]
    fn an_option_is_added_set_or_dropped_as_the_catalog_needs_it() {
        let old_options = json!({"host": "a", "port": "1"})
            .as_object()
            .cloned()
            .unwrap();
        let set = options(&[("host", "b"), ("dbname", "it's")]);
        let dropped_names = vec!["port".to_owned()];
        assert_eq!(
            option_changes(&old_options, &set, &dropped_names)
                .unwrap()
                .unwrap(),
            "OPTIONS (ADD \"dbname\" 'it''s', SET \"host\" 'b', DROP \"port\")"
        );
        let (undo_fields, added) = option_undo(&old_options, &set, &dropped_names).unwrap();
        assert_eq!(json!(undo_fields), json!({"host": "a", "port": "1"}));
        assert_eq!(added, ["dbname"]);
        assert!(option_undo(&old_options, &options(&[("password", "x")]), &[]).is_none());
        assert_eq!(
            option_changes(&old_options, &Options::new(), &[]).unwrap(),
            None
        );
    }

    #[test]
    fn a_failed_import_names_the_login_or_the_address() {
        for (state, message, found) in [
            (
                "42704",
                "user mapping not found for user \"app\", server \"far\"",
                Some(FarTrouble::NoLogin),
            ),
            (
                "42704",
                "server \"far\" does not exist",
                Some(FarTrouble::NoServer),
            ),
            (
                "08001",
                "could not connect to server \"far\": password authentication failed for user \"x\"",
                Some(FarTrouble::LoginRefused),
            ),
            (
                "08001",
                "could not connect to server \"far\": Connection refused",
                Some(FarTrouble::NotReached),
            ),
            (
                "2F003",
                "password is required",
                Some(FarTrouble::LoginRefused),
            ),
            ("42P07", "relation \"t\" already exists", None),
        ] {
            assert_eq!(FarTrouble::of(state, message), found, "{message}");
            if let Some(trouble) = found {
                assert!(trouble.note().contains("pg_"), "{message}");
            }
        }
    }

    #[test]
    fn several_dropped_tables_come_back_only_when_one_import_brings_exactly_them() {
        let table = |name: &str, server: &str, remote_schema: &str, remote_name: &str| {
            json!({
                "name": name, "schema": "app", "server": server,
                "options": {"schema_name": remote_schema, "table_name": remote_name},
                "columns": [{"name": "id", "data_type": "int", "options": {"column_name": "id"}}]
            })
            .as_object()
            .cloned()
            .unwrap()
        };
        let both = [
            table("a", "far", "shop", "a"),
            table("b", "far", "shop", "b"),
        ];
        let again = one_import(&both).unwrap();
        assert_eq!(again["remote_schema"], "shop");
        assert_eq!(again["tables"], json!(["a", "b"]));
        for odd in [
            table("b", "other", "shop", "b"),
            table("b", "far", "sales", "b"),
            table("b", "far", "shop", "renamed"),
        ] {
            assert!(one_import(&[both[0].clone(), odd]).is_none());
        }
        let mut by_hand = both[1].clone();
        by_hand.insert("options".to_owned(), json!({}));
        assert!(one_import(&[both[0].clone(), by_hand]).is_none());
        let mut other_column = both[1].clone();
        other_column.insert(
            "columns".to_owned(),
            json!([{"name": "number", "data_type": "int", "options": {"column_name": "id"}}]),
        );
        assert!(one_import(&[both[0].clone(), other_column]).is_none());
    }

    #[test]
    fn a_foreign_column_renders_its_options_before_its_constraints() {
        let column = ForeignColumn {
            name: "mail".to_owned(),
            data_type: "text".to_owned(),
            not_null: true,
            default: String::new(),
            options: options(&[("column_name", "email")]),
        };
        assert_eq!(
            column_sql(&column).unwrap(),
            "\"mail\" text OPTIONS (\"column_name\" 'email') NOT NULL"
        );
    }
}
