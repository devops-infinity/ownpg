use futures_util::future::BoxFuture;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use super::added_reports;
use super::catalog;
use super::change;
use super::ddl::{
    Missing, Toggle, cascade_suffix, if_exists_clause, parse_integer, run_ddl, scoped_name,
};
use super::write::execute;
use super::{AuditFacts, Call, Outcome, Route, ToolOutput, route, text_rows};
use crate::classify::Classification;
use crate::error::{Error, Result};
use crate::render::{
    expression, identifier_list, quote_identifier, quote_literal, validate_identifier, verify,
};
use crate::shape::UNTRUSTED_NOTICE;
use crate::tool_specs;

const ROLE_DESCRIPTION: &str = "Create, alter, rename, or drop a role, grant or revoke membership in another role, and set or reset a configuration parameter for a role. Attributes cover login, createdb, createrole, inherit, replication, bypassrls, superuser, connection limit, password, and validity. A password is hashed on this side with SCRAM-SHA-256 before it is sent, so the clear text never reaches the server, its logs, or the audit trail; a value that is already a SCRAM-SHA-256 hash is stored as given. drop is destructive and needs confirm: true or the confirmation prompt, and so does an alter that would lock OwnPG out of the role it signs in with.";

const GRANT_DESCRIPTION: &str = "Grant or revoke privileges on tables, sequences, routines, the schema of the call, the served database, or configuration parameters, including every table or sequence in the schema of the call, on single columns of a table with `columns`, and set default privileges for objects created later. revoke can cascade to dependent grants.";

const POLICY_DESCRIPTION: &str = "Manage row-level security on a table in the schema of the call: create, alter, rename, or drop a policy, and enable, disable, force, or unforce row-level security on the table. A policy names the command it covers, the roles it applies to, whether it is permissive or restrictive, and its USING and WITH CHECK expressions. disable_rls and no_force_rls need confirm, because every role with a privilege on the table, or its owner, then sees every row.";

const PRIVILEGES_DESCRIPTION: &str = "List privileges, or apply a least-privilege template. object lists the grants on one table, view, or sequence, and on its single columns; role lists what a role can do on every table in the schema of the call, with rights on single columns as `SELECT (id, name)`, and which roles it belongs to; defaults lists the default privileges that apply to new objects in the schema of the call, including those set for every schema, optionally for one creating role named in name; template applies the read_only, write_only, or read_write set to a role in one statement (schema usage, table and sequence privileges, default privileges, and the read-only session default), with dry_run showing the statements first.";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum RoleOperation {
    Create,
    Alter,
    Rename,
    Drop,
    GrantMembership,
    RevokeMembership,
    SetConfig,
    ResetConfig,
}

#[derive(Clone, PartialEq, Eq, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct RoleArgs {
    pub operation: RoleOperation,
    #[schemars(description = "Role name.")]
    pub name: String,
    #[serde(default)]
    pub can_login: Toggle,
    #[serde(default)]
    pub superuser: Toggle,
    #[serde(default)]
    pub create_db: Toggle,
    #[serde(default)]
    pub create_role: Toggle,
    #[serde(default)]
    pub inherit: Toggle,
    #[serde(default)]
    pub replication: Toggle,
    #[serde(default)]
    pub bypass_rls: Toggle,
    #[serde(default)]
    #[schemars(description = "Whole number as text, -1 for no limit; empty leaves it unset.")]
    pub connection_limit: String,
    #[serde(default)]
    #[schemars(
        description = "create and alter: the password; it is hashed before it is sent and never logged."
    )]
    pub password: String,
    #[serde(default)]
    #[schemars(description = "alter: remove the password.")]
    pub clear_password: bool,
    #[serde(default)]
    #[schemars(
        description = "create and alter: a timestamp after which the password stops working, or infinity."
    )]
    pub valid_until: String,
    #[serde(default)]
    #[schemars(description = "create: roles the new role is a member of.")]
    pub in_roles: Vec<String>,
    #[serde(default)]
    #[schemars(
        description = "grant_membership and revoke_membership: the role to add the member to."
    )]
    pub group_role: String,
    #[serde(default)]
    #[schemars(description = "grant_membership: WITH ADMIN OPTION.")]
    pub admin_option: bool,
    #[serde(default)]
    #[schemars(description = "grant_membership: the INHERIT option (PostgreSQL 16 and later).")]
    pub inherit_option: Toggle,
    #[serde(default)]
    #[schemars(description = "grant_membership: the SET option (PostgreSQL 16 and later).")]
    pub set_option: Toggle,
    #[serde(default)]
    #[schemars(description = "set_config and reset_config: the parameter name.")]
    pub parameter: String,
    #[serde(default)]
    #[schemars(description = "set_config: the value.")]
    pub parameter_value: String,
    #[serde(default)]
    #[schemars(description = "rename: the new role name.")]
    pub new_name: String,
    #[serde(default)]
    pub if_exists: bool,
    #[serde(default)]
    pub dry_run: bool,
    #[serde(default)]
    pub confirm: bool,
    #[serde(default)]
    pub transaction: String,
}

impl std::fmt::Debug for RoleArgs {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RoleArgs")
            .field("operation", &self.operation)
            .field("name", &self.name)
            .finish_non_exhaustive()
    }
}

const REDACTED_PASSWORD: &str = "'***'";

fn is_stored_form(password: &str) -> bool {
    password.starts_with("SCRAM-SHA-256$")
}

fn password_literal(args: &RoleArgs) -> Option<String> {
    if args.clear_password || args.password.is_empty() {
        return None;
    }
    if args.dry_run {
        return Some(REDACTED_PASSWORD.to_owned());
    }
    let stored = if is_stored_form(&args.password) {
        args.password.clone()
    } else {
        postgres_protocol::password::scram_sha_256(args.password.as_bytes())
    };
    Some(quote_literal(&stored))
}

fn role_options(args: &RoleArgs, password: Option<&str>) -> Result<Vec<String>> {
    let mut parts = Vec::new();
    let toggle_option = |toggle: Toggle, yes_text: &str, no_text: &str| -> Option<String> {
        toggle
            .as_bool()
            .map(|is_on| if is_on { yes_text } else { no_text }.to_owned())
    };
    parts.extend(toggle_option(args.can_login, "LOGIN", "NOLOGIN"));
    parts.extend(toggle_option(args.superuser, "SUPERUSER", "NOSUPERUSER"));
    parts.extend(toggle_option(args.create_db, "CREATEDB", "NOCREATEDB"));
    parts.extend(toggle_option(
        args.create_role,
        "CREATEROLE",
        "NOCREATEROLE",
    ));
    parts.extend(toggle_option(args.inherit, "INHERIT", "NOINHERIT"));
    parts.extend(toggle_option(
        args.replication,
        "REPLICATION",
        "NOREPLICATION",
    ));
    parts.extend(toggle_option(args.bypass_rls, "BYPASSRLS", "NOBYPASSRLS"));
    if let Some(limit) = parse_integer("connection_limit", &args.connection_limit)? {
        parts.push(format!("CONNECTION LIMIT {}", limit.max(-1)));
    }
    if args.clear_password {
        parts.push("PASSWORD NULL".to_owned());
    } else if let Some(password) = password {
        parts.push(format!("PASSWORD {password}"));
    }
    if !args.valid_until.trim().is_empty() {
        parts.push(format!(
            "VALID UNTIL {}",
            quote_literal(args.valid_until.trim())
        ));
    }
    Ok(parts)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum OwnSignIn {
    NoLogin,
    NoConnections,
    NoPassword,
    Expired,
    NewPassword,
}

impl OwnSignIn {
    fn of(args: &RoleArgs, is_expired: bool) -> Option<Self> {
        if args.operation != RoleOperation::Alter {
            return None;
        }
        if args.can_login == Toggle::Off {
            return Some(Self::NoLogin);
        }
        if args.connection_limit.trim() == "0" {
            return Some(Self::NoConnections);
        }
        if args.clear_password {
            return Some(Self::NoPassword);
        }
        if is_expired {
            return Some(Self::Expired);
        }
        (!args.password.is_empty()).then_some(Self::NewPassword)
    }

    const fn lockout(self) -> Option<&'static str> {
        match self {
            Self::NoLogin => Some(
                "OwnPG itself signs in with this role; without the right to log in, each new connection of OwnPG is refused, and another role has to give it back",
            ),
            Self::NoConnections => Some(
                "OwnPG itself signs in with this role; with a connection limit of 0, each new connection of OwnPG is refused unless the role is a superuser, and another role has to raise it",
            ),
            Self::NoPassword => Some(
                "OwnPG itself signs in with this role; without a password, each new connection of OwnPG that needs one is refused, and another role has to set one",
            ),
            Self::Expired => Some(
                "OwnPG itself signs in with this role, and the date is in the past; each new connection of OwnPG that needs the password is refused, and another role has to set a later date",
            ),
            Self::NewPassword => None,
        }
    }

    const fn note(self) -> &'static str {
        match self {
            Self::NoPassword => {
                "OwnPG signs in with this role. Its open connections go on, and later ones that need a password are refused. Set one again now with alter and `password`, while one is open, or give OwnPG another role and restart it"
            }
            Self::NoLogin | Self::NoConnections | Self::Expired => {
                "OwnPG signs in with this role. Its open connections go on, and later ones are refused. Send the undo call now, while one is open, or give OwnPG another role and restart it"
            }
            Self::NewPassword => {
                "OwnPG signs in with this role. Its open connections go on, and later ones need the new password. The operator puts it where OwnPG reads it (OWNPG_PASSWORD, `ownpg config set-password PROFILE`, or the .pgpass file) and then restarts OwnPG, or reconnects it with /mcp in Claude Code"
            }
        }
    }
}

async fn own_sign_in_change(call: &Call, args: &RoleArgs) -> Result<Option<OwnSignIn>> {
    if args.operation != RoleOperation::Alter {
        return Ok(None);
    }
    let sign_in_role = change::fetch_text(call, "SELECT session_user::text", "").await?;
    if sign_in_role.as_deref() != Some(args.name.as_str()) {
        return Ok(None);
    }
    let valid_until = args.valid_until.trim();
    let is_expired = if valid_until.is_empty() {
        false
    } else {
        let sql = format!(
            "SELECT ({}::timestamptz <= pg_catalog.now())::text",
            quote_literal(valid_until)
        );
        change::fetch_text(call, &sql, "").await?.as_deref() == Some("true")
    };
    Ok(OwnSignIn::of(args, is_expired))
}

pub fn role(call: Call, args: RoleArgs) -> BoxFuture<'static, Outcome> {
    Box::pin(async move {
        validate_identifier("name", &args.name)?;
        let name = quote_identifier(&args.name);
        let password = if matches!(args.operation, RoleOperation::Create | RoleOperation::Alter) {
            password_literal(&args)
        } else {
            None
        };
        let (sql, kinds): (String, &[&str]) = match args.operation {
            RoleOperation::Create => {
                let mut options = role_options(&args, password.as_deref())?;
                if !args.in_roles.is_empty() {
                    options.push(format!(
                        "IN ROLE {}",
                        identifier_list("in_roles", &args.in_roles)?
                    ));
                }
                (
                    format!(
                        "CREATE ROLE {name}{}{}",
                        if options.is_empty() { "" } else { " WITH " },
                        options.join(" ")
                    ),
                    &["CreateRoleStmt"],
                )
            }
            RoleOperation::Alter => {
                let options = role_options(&args, password.as_deref())?;
                if options.is_empty() {
                    return Err(Error::ArgumentInvalid {
                        argument: "operation".to_owned(),
                        detail: "alter needs at least one attribute to change".to_owned(),
                    }
                    .into());
                }
                (
                    format!("ALTER ROLE {name} WITH {}", options.join(" ")),
                    &["AlterRoleStmt"],
                )
            }
            RoleOperation::Rename => {
                validate_identifier("new_name", &args.new_name)?;
                (
                    format!(
                        "ALTER ROLE {name} RENAME TO {}",
                        quote_identifier(&args.new_name)
                    ),
                    &["RenameStmt"],
                )
            }
            RoleOperation::Drop => (
                format!("DROP ROLE{} {name}", if_exists_clause(args.if_exists)),
                &["DropRoleStmt"],
            ),
            RoleOperation::GrantMembership | RoleOperation::RevokeMembership => {
                let mut missing = Missing::new();
                missing.need("group_role", !args.group_role.trim().is_empty());
                missing.finish("membership")?;
                validate_identifier("group_role", args.group_role.trim())?;
                let target = quote_identifier(args.group_role.trim());
                if args.operation == RoleOperation::GrantMembership {
                    let mut options = Vec::new();
                    if args.admin_option {
                        options.push("ADMIN OPTION".to_owned());
                    }
                    if let Some(inherit) = args.inherit_option.as_bool() {
                        options.push(format!("INHERIT {inherit}"));
                    }
                    if let Some(set) = args.set_option.as_bool() {
                        options.push(format!("SET {set}"));
                    }
                    (
                        format!(
                            "GRANT {target} TO {name}{}{}",
                            if options.is_empty() { "" } else { " WITH " },
                            options.join(", ")
                        ),
                        &["GrantRoleStmt"],
                    )
                } else {
                    let option = if args.admin_option {
                        "ADMIN OPTION FOR "
                    } else {
                        ""
                    };
                    (
                        format!("REVOKE {option}{target} FROM {name}"),
                        &["GrantRoleStmt"],
                    )
                }
            }
            RoleOperation::SetConfig => {
                let mut missing = Missing::new();
                missing
                    .need("parameter", !args.parameter.trim().is_empty())
                    .need("value", !args.parameter_value.trim().is_empty());
                missing.finish("set_config")?;
                let parameter = args.parameter.trim();
                let given = args.parameter_value.trim();
                let setting_value = given
                    .strip_prefix('\'')
                    .and_then(|rest| rest.strip_suffix('\''))
                    .map_or_else(|| given.to_owned(), |inner| inner.replace("''", "'"));
                (
                    format!(
                        "ALTER ROLE {name} SET {} = {}",
                        super::configure::quoted_parameter(parameter)?,
                        super::configure::value_sql(parameter, &setting_value)
                    ),
                    &["AlterRoleSetStmt"],
                )
            }
            RoleOperation::ResetConfig => {
                let mut missing = Missing::new();
                missing.need("parameter", !args.parameter.trim().is_empty());
                missing.finish("reset_config")?;
                validate_identifier("parameter", args.parameter.trim())?;
                (
                    format!(
                        "ALTER ROLE {name} RESET {}",
                        quote_identifier(args.parameter.trim())
                    ),
                    &["AlterRoleSetStmt"],
                )
            }
        };
        let before = added_reports::roles::role_before(&call, &args).await;
        let own_sign_in = own_sign_in_change(&call, &args).await?;
        let mut classification = verify(&sql, kinds)?;
        if let Some(reason) = own_sign_in.and_then(OwnSignIn::lockout) {
            classification.destructive_reason = Some(reason.to_owned());
        }
        let outcome = execute(
            &call,
            tool_specs::PG_ROLE.name,
            &sql,
            &classification,
            args.dry_run,
            args.confirm,
            &args.transaction,
        )
        .await;
        if !change::is_done(&outcome) {
            return outcome;
        }
        let mut added_report = added_reports::unless_unread(
            added_reports::roles::role(&call, &args, &before),
            &before,
        )
        .ran(&sql);
        if let Some(change) = own_sign_in {
            added_report = added_report.note(change.note());
        }
        change::add_report(&call, outcome, &args.transaction, added_report).await
    })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum GrantOperation {
    Grant,
    Revoke,
    DefaultGrant,
    DefaultRevoke,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum GrantTarget {
    Table,
    AllTables,
    Sequence,
    AllSequences,
    Function,
    Procedure,
    AllRoutines,
    Schema,
    Database,
    Parameter,
    Type,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct GrantArgs {
    pub operation: GrantOperation,
    #[schemars(description = "What kind of object.")]
    pub target: GrantTarget,
    #[serde(default)]
    #[schemars(
        description = "Object names; empty for all_tables, all_sequences, all_routines, schema, and database."
    )]
    pub names: Vec<String>,
    #[schemars(description = "Privileges such as SELECT, INSERT, USAGE, EXECUTE, or ALL.")]
    pub privileges: Vec<String>,
    #[serde(default)]
    #[schemars(
        description = "table: only these columns, with SELECT, INSERT, UPDATE, REFERENCES, or ALL. Empty means the whole table."
    )]
    pub columns: Vec<String>,
    #[schemars(description = "Roles that receive or lose the privileges; PUBLIC is accepted.")]
    pub roles: Vec<String>,
    #[serde(default)]
    pub with_grant_option: bool,
    #[serde(default)]
    #[schemars(description = "revoke: also revoke dependent grants.")]
    pub cascade: bool,
    #[serde(default)]
    #[schemars(
        description = "default_grant and default_revoke: the role whose future objects are affected."
    )]
    pub for_role: String,
    #[serde(default)]
    #[schemars(description = "function and procedure: argument types that identify the overload.")]
    pub argument_types: Vec<String>,
    #[serde(default)]
    pub dry_run: bool,
    #[serde(default)]
    pub confirm: bool,
    #[serde(default)]
    pub transaction: String,
}

fn privilege_list(privileges: &[String], is_maintain_available: bool) -> Result<String> {
    if privileges.is_empty() {
        return Err(Error::ArgumentInvalid {
            argument: "privileges".to_owned(),
            detail: "at least one privilege is required".to_owned(),
        });
    }
    let allowed = [
        "SELECT",
        "INSERT",
        "UPDATE",
        "DELETE",
        "TRUNCATE",
        "REFERENCES",
        "TRIGGER",
        "MAINTAIN",
        "USAGE",
        "EXECUTE",
        "CREATE",
        "CONNECT",
        "TEMPORARY",
        "TEMP",
        "SET",
        "ALTER SYSTEM",
        "ALL",
        "ALL PRIVILEGES",
    ];
    let mut buffer = Vec::new();
    for privilege in privileges {
        let upper = privilege.trim().to_ascii_uppercase();
        if !allowed.contains(&upper.as_str()) {
            return Err(Error::ArgumentInvalid {
                argument: "privileges".to_owned(),
                detail: if upper.contains('(') {
                    format!(
                        "`{privilege}` names columns; send only the privilege here, and the names in `columns`"
                    )
                } else {
                    format!("`{privilege}` is not a privilege name")
                },
            });
        }
        if upper == "MAINTAIN" && !is_maintain_available {
            return Err(Error::ArgumentInvalid {
                argument: "privileges".to_owned(),
                detail: "MAINTAIN exists from PostgreSQL 17 on; this server is older".to_owned(),
            });
        }
        buffer.push(upper);
    }
    Ok(buffer.join(", "))
}

const COLUMN_PRIVILEGES: [&str; 6] = [
    "SELECT",
    "INSERT",
    "UPDATE",
    "REFERENCES",
    "ALL",
    "ALL PRIVILEGES",
];

fn privileges_on_columns(args: &GrantArgs) -> Result<String> {
    if args.target != GrantTarget::Table
        || !matches!(
            args.operation,
            GrantOperation::Grant | GrantOperation::Revoke
        )
    {
        return Err(Error::ArgumentInvalid {
            argument: "columns".to_owned(),
            detail: "columns go with grant and revoke on the target table".to_owned(),
        });
    }
    let columns = identifier_list("columns", &args.columns)?;
    let mut parts = Vec::new();
    for privilege in &args.privileges {
        let upper = privilege.trim().to_ascii_uppercase();
        if !COLUMN_PRIVILEGES.contains(&upper.as_str()) {
            return Err(Error::ArgumentInvalid {
                argument: "privileges".to_owned(),
                detail: format!(
                    "PostgreSQL has no {upper} on single columns, only SELECT, INSERT, UPDATE, and REFERENCES; send {upper} in a call without `columns`"
                ),
            });
        }
        parts.push(format!("{upper} ({columns})"));
    }
    Ok(parts.join(", "))
}

fn role_list(roles: &[String]) -> Result<String> {
    if roles.is_empty() {
        return Err(Error::ArgumentInvalid {
            argument: "roles".to_owned(),
            detail: "at least one role is required".to_owned(),
        });
    }
    let mut buffer = Vec::new();
    for role in roles {
        if role.trim().eq_ignore_ascii_case("public") {
            buffer.push("PUBLIC".to_owned());
        } else {
            validate_identifier("roles", role.trim())?;
            buffer.push(quote_identifier(role.trim()));
        }
    }
    Ok(buffer.join(", "))
}

fn grant_target_object(call: &Call, args: &GrantArgs, schema: &str) -> Result<String> {
    let named = |kind: &str| -> Result<String> {
        if args.names.is_empty() {
            return Err(Error::ArgumentInvalid {
                argument: "names".to_owned(),
                detail: format!("{kind} needs at least one name"),
            });
        }
        let names: Result<Vec<String>> = args
            .names
            .iter()
            .map(|name| scoped_name(call, "names", name).map(|scoped| scoped.sql()))
            .collect();
        Ok(names?.join(", "))
    };
    let routine_signatures = |word: &str| -> Result<String> {
        if args.names.is_empty() {
            return Err(Error::ArgumentInvalid {
                argument: "names".to_owned(),
                detail: format!("{word} needs at least one name"),
            });
        }
        let types: Result<Vec<String>> = args
            .argument_types
            .iter()
            .map(|t| crate::render::type_name("argument_types", t))
            .collect();
        let types = types?.join(", ");
        let names: Result<Vec<String>> = args
            .names
            .iter()
            .map(|name| {
                scoped_name(call, "names", name).map(|scoped| format!("{}({types})", scoped.sql()))
            })
            .collect();
        Ok(names?.join(", "))
    };
    match args.target {
        GrantTarget::Table => Ok(format!("TABLE {}", named("table")?)),
        GrantTarget::AllTables => Ok(format!("ALL TABLES IN SCHEMA {schema}")),
        GrantTarget::Sequence => Ok(format!("SEQUENCE {}", named("sequence")?)),
        GrantTarget::AllSequences => Ok(format!("ALL SEQUENCES IN SCHEMA {schema}")),
        GrantTarget::Function => Ok(format!("FUNCTION {}", routine_signatures("function")?)),
        GrantTarget::Procedure => Ok(format!("PROCEDURE {}", routine_signatures("procedure")?)),
        GrantTarget::AllRoutines => Ok(format!("ALL ROUTINES IN SCHEMA {schema}")),
        GrantTarget::Schema => Ok(format!("SCHEMA {schema}")),
        GrantTarget::Database => Ok(format!(
            "DATABASE {}",
            quote_identifier(&call.settings().database.value)
        )),
        GrantTarget::Parameter => {
            identifier_list("names", &args.names)?;
            let parameters: Vec<String> = args
                .names
                .iter()
                .map(|name| quote_identifier(name.trim()))
                .collect();
            Ok(format!("PARAMETER {}", parameters.join(", ")))
        }
        GrantTarget::Type => Ok(format!("TYPE {}", named("type")?)),
    }
}

fn grant_statement(
    args: &GrantArgs,
    privileges_sql: &str,
    target_object: &str,
    roles_sql: &str,
) -> (String, &'static [&'static str]) {
    (
        format!(
            "GRANT {privileges_sql} ON {target_object} TO {roles_sql}{}",
            if args.with_grant_option {
                " WITH GRANT OPTION"
            } else {
                ""
            }
        ),
        &["GrantStmt"],
    )
}

fn revoke_statement(
    args: &GrantArgs,
    privileges_sql: &str,
    target_object: &str,
    roles_sql: &str,
) -> (String, &'static [&'static str]) {
    (
        format!(
            "REVOKE {}{privileges_sql} ON {target_object} FROM {roles_sql}{}",
            if args.with_grant_option {
                "GRANT OPTION FOR "
            } else {
                ""
            },
            cascade_suffix(args.cascade)
        ),
        &["GrantStmt"],
    )
}

fn default_grant_statement(
    args: &GrantArgs,
    privileges_sql: &str,
    roles_sql: &str,
    schema: &str,
) -> Result<(String, &'static [&'static str])> {
    default_privileges_statement(args, privileges_sql, roles_sql, schema, true)
}

fn default_revoke_statement(
    args: &GrantArgs,
    privileges_sql: &str,
    roles_sql: &str,
    schema: &str,
) -> Result<(String, &'static [&'static str])> {
    default_privileges_statement(args, privileges_sql, roles_sql, schema, false)
}

fn default_privileges_statement(
    args: &GrantArgs,
    privileges_sql: &str,
    roles_sql: &str,
    schema: &str,
    is_grant: bool,
) -> Result<(String, &'static [&'static str])> {
    let kind = match args.target {
        GrantTarget::Table | GrantTarget::AllTables => "TABLES",
        GrantTarget::Sequence | GrantTarget::AllSequences => "SEQUENCES",
        GrantTarget::Function | GrantTarget::Procedure | GrantTarget::AllRoutines => "ROUTINES",
        GrantTarget::Type => "TYPES",
        GrantTarget::Schema | GrantTarget::Database | GrantTarget::Parameter => {
            return Err(Error::ArgumentInvalid {
                argument: "target".to_owned(),
                detail: "default privileges cover tables, sequences, routines, and types"
                    .to_owned(),
            });
        }
    };
    let for_role = if args.for_role.trim().is_empty() {
        String::new()
    } else {
        validate_identifier("for_role", args.for_role.trim())?;
        format!("FOR ROLE {} ", quote_identifier(args.for_role.trim()))
    };
    let sql = if is_grant {
        format!(
            "ALTER DEFAULT PRIVILEGES {for_role}IN SCHEMA {schema} GRANT {privileges_sql} ON {kind} TO {roles_sql}"
        )
    } else {
        format!(
            "ALTER DEFAULT PRIVILEGES {for_role}IN SCHEMA {schema} REVOKE {privileges_sql} ON {kind} FROM {roles_sql}"
        )
    };
    Ok((sql, &["AlterDefaultPrivilegesStmt"]))
}

pub fn grant(call: Call, args: GrantArgs) -> BoxFuture<'static, Outcome> {
    Box::pin(async move {
        let scoped = call.settings().schema.value.clone();
        let schema = quote_identifier(&scoped);
        let mut privileges_sql = privilege_list(
            &args.privileges,
            call.engine().features().supports_maintain_privilege(),
        )?;
        if !args.columns.is_empty() {
            privileges_sql = privileges_on_columns(&args)?;
        }
        let roles_sql = role_list(&args.roles)?;
        let has_object = matches!(
            args.operation,
            GrantOperation::Grant | GrantOperation::Revoke
        );
        let target_object = if has_object {
            grant_target_object(&call, &args, &schema)?
        } else {
            String::new()
        };
        let (sql, kinds) = match args.operation {
            GrantOperation::Grant => {
                grant_statement(&args, &privileges_sql, &target_object, &roles_sql)
            }
            GrantOperation::Revoke => {
                revoke_statement(&args, &privileges_sql, &target_object, &roles_sql)
            }
            GrantOperation::DefaultGrant => {
                default_grant_statement(&args, &privileges_sql, &roles_sql, &schema)?
            }
            GrantOperation::DefaultRevoke => {
                default_revoke_statement(&args, &privileges_sql, &roles_sql, &schema)?
            }
        };
        let held = added_reports::rights::held_before(&call, &args).await;
        let outcome = run_ddl(
            &call,
            "pg_grant",
            sql.clone(),
            kinds,
            args.dry_run,
            args.confirm,
            &args.transaction,
        )
        .await;
        if !change::is_done(&outcome) {
            return outcome;
        }
        let added_report = added_reports::roles::grant(&call, &args, &held)
            .await
            .ran(&sql);
        change::add_report(&call, outcome, &args.transaction, added_report).await
    })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum PolicyOperation {
    Create,
    Alter,
    Rename,
    Drop,
    EnableRls,
    DisableRls,
    ForceRls,
    NoForceRls,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Deserialize, Serialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum PolicyCommand {
    #[default]
    All,
    Select,
    Insert,
    Update,
    Delete,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct PolicyArgs {
    pub operation: PolicyOperation,
    #[schemars(description = "The table, optionally schema-qualified.")]
    pub table: String,
    #[serde(default)]
    #[schemars(description = "Policy name (not for the rls operations).")]
    pub name: String,
    #[serde(default)]
    pub command: PolicyCommand,
    #[serde(default)]
    #[schemars(description = "Roles the policy applies to; empty means PUBLIC.")]
    pub roles: Vec<String>,
    #[serde(default)]
    #[schemars(description = "create: a restrictive policy instead of a permissive one.")]
    pub restrictive: bool,
    #[serde(default)]
    #[schemars(description = "The USING expression.")]
    pub using: String,
    #[serde(default)]
    #[schemars(description = "The WITH CHECK expression.")]
    pub with_check: String,
    #[serde(default)]
    #[schemars(description = "rename: the new policy name.")]
    pub new_name: String,
    #[serde(default)]
    pub if_exists: bool,
    #[serde(default)]
    pub dry_run: bool,
    #[serde(default)]
    pub confirm: bool,
    #[serde(default)]
    pub transaction: String,
}

pub fn policy(call: Call, args: PolicyArgs) -> BoxFuture<'static, Outcome> {
    Box::pin(async move {
        let table = scoped_name(&call, "table", &args.table)?;
        let named = |field: &str| -> Result<String> {
            let mut missing = Missing::new();
            missing.need("name", !args.name.trim().is_empty());
            missing.finish(field)?;
            validate_identifier("name", args.name.trim())?;
            Ok(quote_identifier(args.name.trim()))
        };
        let clauses = |include_command: bool| -> Result<String> {
            let mut buffer = String::new();
            if include_command {
                buffer.push_str(match args.command {
                    PolicyCommand::All => " FOR ALL",
                    PolicyCommand::Select => " FOR SELECT",
                    PolicyCommand::Insert => " FOR INSERT",
                    PolicyCommand::Update => " FOR UPDATE",
                    PolicyCommand::Delete => " FOR DELETE",
                });
            }
            if !args.roles.is_empty() {
                buffer.push_str(&format!(" TO {}", role_list(&args.roles)?));
            }
            if !args.using.trim().is_empty() {
                buffer.push_str(&format!(" USING ({})", expression("using", &args.using)?));
            }
            if !args.with_check.trim().is_empty() {
                buffer.push_str(&format!(
                    " WITH CHECK ({})",
                    expression("with_check", &args.with_check)?
                ));
            }
            Ok(buffer)
        };
        let (sql, kinds): (String, &[&str]) = match args.operation {
            PolicyOperation::Create => (
                format!(
                    "CREATE POLICY {} ON {}{}{}",
                    named("create")?,
                    table.sql(),
                    if args.restrictive {
                        " AS RESTRICTIVE"
                    } else {
                        " AS PERMISSIVE"
                    },
                    clauses(true)?
                ),
                &["CreatePolicyStmt"],
            ),
            PolicyOperation::Alter => {
                let body = clauses(false)?;
                if body.is_empty() {
                    return Err(Error::ArgumentInvalid {
                        argument: "operation".to_owned(),
                        detail: "alter needs roles, using, or with_check".to_owned(),
                    }
                    .into());
                }
                (
                    format!("ALTER POLICY {} ON {}{body}", named("alter")?, table.sql()),
                    &["AlterPolicyStmt"],
                )
            }
            PolicyOperation::Rename => {
                validate_identifier("new_name", &args.new_name)?;
                (
                    format!(
                        "ALTER POLICY {} ON {} RENAME TO {}",
                        named("rename")?,
                        table.sql(),
                        quote_identifier(&args.new_name)
                    ),
                    &["RenameStmt"],
                )
            }
            PolicyOperation::Drop => (
                format!(
                    "DROP POLICY{} {} ON {}",
                    if_exists_clause(args.if_exists),
                    named("drop")?,
                    table.sql()
                ),
                &["DropStmt"],
            ),
            PolicyOperation::EnableRls => (
                format!("ALTER TABLE {} ENABLE ROW LEVEL SECURITY", table.sql()),
                &["AlterTableStmt"],
            ),
            PolicyOperation::DisableRls => (
                format!("ALTER TABLE {} DISABLE ROW LEVEL SECURITY", table.sql()),
                &["AlterTableStmt"],
            ),
            PolicyOperation::ForceRls => (
                format!("ALTER TABLE {} FORCE ROW LEVEL SECURITY", table.sql()),
                &["AlterTableStmt"],
            ),
            PolicyOperation::NoForceRls => (
                format!("ALTER TABLE {} NO FORCE ROW LEVEL SECURITY", table.sql()),
                &["AlterTableStmt"],
            ),
        };
        let before = added_reports::roles::policy_before(&call, &table, &args).await;
        let outcome = run_ddl(
            &call,
            "pg_policy",
            sql.clone(),
            kinds,
            args.dry_run,
            args.confirm,
            &args.transaction,
        )
        .await;
        if !change::is_done(&outcome) {
            return outcome;
        }
        let added_report = added_reports::unless_unread(
            added_reports::roles::policy(&call, &table, &args, &before),
            &before,
        )
        .ran(&sql);
        change::add_report(&call, outcome, &args.transaction, added_report).await
    })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum PrivilegesOperation {
    ListObject,
    ListRole,
    ListDefaults,
    ApplyTemplate,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Deserialize, Serialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum Template {
    #[default]
    Unset,
    ReadOnly,
    WriteOnly,
    ReadWrite,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct PrivilegesArgs {
    pub operation: PrivilegesOperation,
    #[serde(default)]
    #[schemars(
        description = "object: the table, view, or sequence; role and template: the role; defaults: the creating role, or empty for every role."
    )]
    pub name: String,
    #[serde(default)]
    #[schemars(description = "template: read_only, write_only, or read_write.")]
    pub template: Template,
    #[serde(default)]
    pub dry_run: bool,
    #[serde(default)]
    pub transaction: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, JsonSchema)]
pub struct RolePrivilegeRow {
    pub table: String,
    pub privileges: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, JsonSchema)]
#[serde(untagged)]
pub enum PrivilegesOutput {
    Object(ObjectPrivileges),
    Role(RolePrivileges),
    Defaults(DefaultPrivileges),
    Rows(crate::shape::ResultSet),
    DryRun(crate::tools::write::DryRun),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, JsonSchema)]
pub struct RolePrivileges {
    pub role: String,
    pub has_schema_usage: bool,
    pub member_roles: Vec<String>,
    pub tables: Vec<RolePrivilegeRow>,
    pub notice: &'static str,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, JsonSchema)]
pub struct DefaultPrivileges {
    pub schema: String,
    pub defaults: Vec<catalog::DefaultPrivilegeRow>,
    pub row_count: usize,
    pub notice: &'static str,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, JsonSchema)]
pub struct ObjectPrivileges {
    pub target: String,
    pub rows: Vec<catalog::PrivilegeRow>,
    pub row_count: usize,
    pub notice: &'static str,
}

#[must_use]
pub fn template_statements(template: Template, role: &str, schema: &str) -> Vec<String> {
    let role = quote_identifier(role);
    let schema = quote_identifier(schema);
    let mut statements = vec![format!("GRANT USAGE ON SCHEMA {schema} TO {role}")];
    match template {
        Template::Unset | Template::ReadOnly => {
            statements.push(format!(
                "GRANT SELECT ON ALL TABLES IN SCHEMA {schema} TO {role}"
            ));
            statements.push(format!(
                "GRANT SELECT ON ALL SEQUENCES IN SCHEMA {schema} TO {role}"
            ));
            statements.push(format!(
                "ALTER DEFAULT PRIVILEGES IN SCHEMA {schema} GRANT SELECT ON TABLES TO {role}"
            ));
            statements.push(format!(
                "ALTER DEFAULT PRIVILEGES IN SCHEMA {schema} GRANT SELECT ON SEQUENCES TO {role}"
            ));
            statements.push(format!(
                "ALTER ROLE {role} SET default_transaction_read_only = on"
            ));
            statements.push(format!("ALTER ROLE {role} SET search_path = ''"));
            statements.push(format!("GRANT pg_read_all_stats TO {role}"));
        }
        Template::WriteOnly => {
            statements.push(format!(
                "GRANT INSERT, UPDATE, DELETE ON ALL TABLES IN SCHEMA {schema} TO {role}"
            ));
            statements.push(format!(
                "GRANT USAGE ON ALL SEQUENCES IN SCHEMA {schema} TO {role}"
            ));
            statements.push(format!(
                "ALTER DEFAULT PRIVILEGES IN SCHEMA {schema} GRANT INSERT, UPDATE, DELETE ON TABLES TO {role}"
            ));
            statements.push(format!(
                "ALTER DEFAULT PRIVILEGES IN SCHEMA {schema} GRANT USAGE ON SEQUENCES TO {role}"
            ));
        }
        Template::ReadWrite => {
            statements.push(format!(
                "GRANT SELECT, INSERT, UPDATE, DELETE ON ALL TABLES IN SCHEMA {schema} TO {role}"
            ));
            statements.push(format!(
                "GRANT USAGE, SELECT ON ALL SEQUENCES IN SCHEMA {schema} TO {role}"
            ));
            statements.push(format!(
                "GRANT EXECUTE ON ALL ROUTINES IN SCHEMA {schema} TO {role}"
            ));
            statements.push(format!(
                "ALTER DEFAULT PRIVILEGES IN SCHEMA {schema} GRANT SELECT, INSERT, UPDATE, DELETE ON TABLES TO {role}"
            ));
            statements.push(format!(
                "ALTER DEFAULT PRIVILEGES IN SCHEMA {schema} GRANT USAGE, SELECT ON SEQUENCES TO {role}"
            ));
            statements.push(format!(
                "ALTER DEFAULT PRIVILEGES IN SCHEMA {schema} GRANT EXECUTE ON ROUTINES TO {role}"
            ));
        }
    }
    statements
}

#[must_use]
pub fn template_block(statements: &[String]) -> String {
    let body: Vec<String> = statements
        .iter()
        .map(|statement| format!("    EXECUTE {};", quote_literal(statement)))
        .collect();
    format!(
        "DO $ownpg_template$\nBEGIN\n{}\nEND\n$ownpg_template$",
        body.join("\n")
    )
}

pub fn privileges(call: Call, args: PrivilegesArgs) -> BoxFuture<'static, Outcome> {
    Box::pin(async move {
        let scoped = call.settings().schema.value.clone();
        match args.operation {
            PrivilegesOperation::ListObject => {
                let relation =
                    catalog::resolve_relation(call.engine(), "name", args.name.trim()).await?;
                let rows = catalog::describe_privileges(call.engine(), &relation).await?;
                let text = text_rows(
                    &[
                        ("grantee", "text"),
                        ("privilege", "text"),
                        ("grantable", "bool"),
                        ("grantor", "text"),
                    ],
                    rows.iter()
                        .map(|row| {
                            vec![
                                Some(row.grantee.clone()),
                                Some(row.privilege.clone()),
                                Some(row.grantable.to_string()),
                                Some(row.grantor.clone()),
                            ]
                        })
                        .collect(),
                    None,
                    None,
                );
                let privileges = ObjectPrivileges {
                    target: format!("{}.{}", relation.schema, relation.name),
                    row_count: rows.len(),
                    rows,
                    notice: UNTRUSTED_NOTICE,
                };
                Ok(ToolOutput::structured(&privileges, text)?
                    .with_facts(AuditFacts {
                        operation: Some("object".to_owned()),
                        row_count: Some(privileges.row_count as u64),
                        ..AuditFacts::default()
                    })
                    .into())
            }
            PrivilegesOperation::ListRole => {
                validate_identifier("name", args.name.trim())?;
                let role = args.name.trim().to_owned();
                let profile = catalog::describe_role(call.engine(), &role).await?;
                let rows = call
                    .engine()
                    .catalog_rows(
                        "SELECT pg_catalog.has_schema_privilege($1, $2, 'USAGE')",
                        &[&role, &scoped],
                    )
                    .await?;
                let has_schema_usage: bool = rows
                    .first()
                    .map_or(Ok(false), |row| catalog::read_column(row, 0))?;
                let rows = call
                    .engine()
                    .catalog_rows(
                        "SELECT c.relname::text, \
                         ARRAY(SELECT p FROM unnest(ARRAY['SELECT','INSERT','UPDATE','DELETE','TRUNCATE','REFERENCES','TRIGGER']) AS p \
                               WHERE pg_catalog.has_table_privilege($1, c.oid, p)) \
                         || ARRAY(SELECT p || ' (' || string_agg(pg_catalog.quote_ident(a.attname), ', ' ORDER BY a.attnum) || ')' \
                                  FROM unnest(ARRAY['SELECT','INSERT','UPDATE','REFERENCES']) AS p \
                                  JOIN pg_catalog.pg_attribute a ON a.attrelid = c.oid AND a.attnum > 0 AND NOT a.attisdropped \
                                  WHERE NOT pg_catalog.has_table_privilege($1, c.oid, p) \
                                    AND pg_catalog.has_column_privilege($1, c.oid, a.attnum, p) \
                                  GROUP BY p ORDER BY p) \
                         FROM pg_catalog.pg_class c JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace \
                         WHERE n.nspname = $2 AND c.relkind IN ('r', 'p', 'v', 'm', 'f') ORDER BY c.relname",
                        &[&role, &scoped],
                    )
                    .await?;
                let mut tables = Vec::new();
                for row in &rows {
                    tables.push(RolePrivilegeRow {
                        table: catalog::read_column(row, 0)?,
                        privileges: catalog::read_column(row, 1)?,
                    });
                }
                let text = text_rows(
                    &[("table", "text"), ("privileges", "text[]")],
                    tables
                        .iter()
                        .map(|row| vec![Some(row.table.clone()), Some(row.privileges.join(","))])
                        .collect(),
                    None,
                    None,
                );
                let privileges = RolePrivileges {
                    role,
                    has_schema_usage,
                    member_roles: profile.member_roles,
                    tables,
                    notice: UNTRUSTED_NOTICE,
                };
                let text = format!(
                    "role {} usage on {}: {}, member of: {}\n{}",
                    privileges.role,
                    scoped,
                    privileges.has_schema_usage,
                    if privileges.member_roles.is_empty() {
                        "nothing".to_owned()
                    } else {
                        privileges.member_roles.join(", ")
                    },
                    text
                );
                Ok(ToolOutput::structured(&privileges, text)?
                    .with_facts(AuditFacts {
                        operation: Some("role".to_owned()),
                        row_count: Some(privileges.tables.len() as u64),
                        ..AuditFacts::default()
                    })
                    .into())
            }
            PrivilegesOperation::ListDefaults => {
                let creator = args.name.trim();
                if !creator.is_empty() {
                    validate_identifier("name", creator)?;
                }
                let mut defaults =
                    catalog::describe_default_privileges(call.engine(), &scoped).await?;
                defaults.retain(|row| creator.is_empty() || row.for_role == creator);
                let text = text_rows(
                    &[
                        ("for_role", "text"),
                        ("schema", "text"),
                        ("object_type", "text"),
                        ("grantee", "text"),
                        ("privilege", "text"),
                        ("grantable", "bool"),
                    ],
                    defaults
                        .iter()
                        .map(|row| {
                            vec![
                                Some(row.for_role.clone()),
                                row.schema.clone(),
                                Some(row.object_type.clone()),
                                Some(row.grantee.clone()),
                                Some(row.privilege.clone()),
                                Some(row.grantable.to_string()),
                            ]
                        })
                        .collect(),
                    None,
                    None,
                );
                let privileges = DefaultPrivileges {
                    schema: scoped,
                    row_count: defaults.len(),
                    defaults,
                    notice: UNTRUSTED_NOTICE,
                };
                Ok(ToolOutput::structured(&privileges, text)?
                    .with_facts(AuditFacts {
                        operation: Some("defaults".to_owned()),
                        row_count: Some(privileges.row_count as u64),
                        ..AuditFacts::default()
                    })
                    .into())
            }
            PrivilegesOperation::ApplyTemplate => {
                if args.template == Template::Unset {
                    return Err(Error::ArgumentInvalid {
                        argument: "template".to_owned(),
                        detail: "template needs read_only, write_only, or read_write".to_owned(),
                    }
                    .into());
                }
                validate_identifier("name", args.name.trim())?;
                let statements = template_statements(args.template, args.name.trim(), &scoped);
                let sql = template_block(&statements);
                let known_block = Classification {
                    destructive_reason: None,
                    ..verify(&sql, &["DoStmt"])?
                };
                let outcome = execute(
                    &call,
                    "pg_privileges",
                    &sql,
                    &known_block,
                    args.dry_run,
                    false,
                    &args.transaction,
                )
                .await;
                if !change::is_done(&outcome) {
                    return outcome;
                }
                let added_report = added_reports::roles::template(&call, &args).ran(&sql);
                change::add_report(&call, outcome, &args.transaction, added_report).await
            }
        }
    })
}

pub fn routes() -> Result<Vec<Route>> {
    Ok(vec![
        route::<RoleArgs, crate::tools::change::WithChange<crate::tools::write::StatementOutput>, _>(
            &tool_specs::PG_ROLE,
            ROLE_DESCRIPTION,
            role,
        )?,
        route::<
            GrantArgs,
            crate::tools::change::WithChange<crate::tools::write::StatementOutput>,
            _,
        >(&tool_specs::PG_GRANT, GRANT_DESCRIPTION, grant)?,
        route::<
            PolicyArgs,
            crate::tools::change::WithChange<crate::tools::write::StatementOutput>,
            _,
        >(&tool_specs::PG_POLICY, POLICY_DESCRIPTION, policy)?,
        route::<PrivilegesArgs, crate::tools::change::WithChange<PrivilegesOutput>, _>(
            &tool_specs::PG_PRIVILEGES,
            PRIVILEGES_DESCRIPTION,
            privileges,
        )?,
    ])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_change_of_the_own_sign_in_is_named_and_a_lockout_asks_first() {
        let sent = |fields: serde_json::Value| {
            let mut all = serde_json::json!({"operation": "alter", "name": "app"});
            for (name, field_value) in fields.as_object().unwrap() {
                all[name] = field_value.clone();
            }
            serde_json::from_value::<RoleArgs>(all).unwrap()
        };
        for (fields, is_expired, found) in [
            (
                serde_json::json!({"can_login": "off", "password": "x"}),
                false,
                Some(OwnSignIn::NoLogin),
            ),
            (
                serde_json::json!({"connection_limit": "0"}),
                false,
                Some(OwnSignIn::NoConnections),
            ),
            (
                serde_json::json!({"clear_password": true}),
                false,
                Some(OwnSignIn::NoPassword),
            ),
            (
                serde_json::json!({"valid_until": "2001-01-01"}),
                true,
                Some(OwnSignIn::Expired),
            ),
            (
                serde_json::json!({"password": "x"}),
                false,
                Some(OwnSignIn::NewPassword),
            ),
            (serde_json::json!({"can_login": "on"}), false, None),
            (serde_json::json!({"create_db": "on"}), false, None),
        ] {
            let args = sent(fields.clone());
            assert_eq!(OwnSignIn::of(&args, is_expired), found, "{fields}");
            if let Some(change) = found {
                assert_eq!(
                    change.lockout().is_none(),
                    change == OwnSignIn::NewPassword,
                    "{fields}"
                );
                assert!(change.note().contains("OwnPG signs in with this role"));
            }
        }
        let created = sent(serde_json::json!({"operation": "create", "password": "x"}));
        assert_eq!(OwnSignIn::of(&created, false), None);
    }

    #[test]
    fn a_ready_hash_is_recognized_and_a_plain_password_is_not() {
        let scram = postgres_protocol::password::scram_sha_256(b"s3cret");
        assert!(scram.starts_with("SCRAM-SHA-256$4096:"), "{scram}");
        assert!(is_stored_form(&scram));
        let md5 = postgres_protocol::password::md5(b"s3cret", "app_reader");
        assert_eq!(md5.len(), 35);
        assert!(!is_stored_form(&md5));
        for plain in [
            "s3cret",
            "md5",
            "md5-not-a-hash-of-the-right-length",
            "scram-sha-256$lower",
        ] {
            assert!(!is_stored_form(plain), "{plain}");
        }
    }

    #[test]
    fn privilege_and_role_lists_are_validated() {
        assert_eq!(
            privilege_list(&["select".to_owned(), "Insert".to_owned()], false).unwrap(),
            "SELECT, INSERT"
        );
        assert!(privilege_list(&["DROP".to_owned()], true).is_err());
        assert!(privilege_list(&["maintain".to_owned()], true).is_ok());
        let older = privilege_list(&["MAINTAIN".to_owned()], false).unwrap_err();
        assert!(older.to_string().contains("PostgreSQL 17"), "{older}");
        assert_eq!(
            role_list(&["public".to_owned(), "app".to_owned()]).unwrap(),
            "PUBLIC, \"app\""
        );
        assert!(role_list(&[]).is_err());
    }

    #[test]
    fn the_read_only_template_matches_the_documented_grants() {
        let statements = template_statements(Template::ReadOnly, "reader", "app");
        assert_eq!(statements.len(), 8);
        assert!(
            statements
                .iter()
                .any(|statement| statement.ends_with("SET search_path = ''"))
        );
        assert!(statements[0].contains("USAGE ON SCHEMA \"app\""));
        assert!(
            statements
                .iter()
                .any(|statement| statement.contains("default_transaction_read_only = on"))
        );
        assert!(
            statements
                .iter()
                .any(|statement| statement.contains("pg_read_all_stats"))
        );
        let block = template_block(&statements);
        assert!(block.starts_with("DO $ownpg_template$"));
        assert!(crate::render::verify(&block, &["DoStmt"]).is_ok());
    }
}
