use futures_util::future::BoxFuture;

use super::backup_contents::Scope;
use super::change::{
    RequiredPrivilege, connected_role, fetch_text, is_missing_privilege, membership_privilege,
};
use super::{Call, ToolFailure};
use crate::error::Error;
use crate::render::{quote_identifier, quote_literal, split_name};

struct NamedObject {
    kind: String,
    name: String,
}

fn quoted_words(message: &str) -> Vec<String> {
    message
        .split('"')
        .skip(1)
        .step_by(2)
        .map(str::to_owned)
        .collect()
}

fn object_after(message: &str, start: &str) -> Option<NamedObject> {
    let rest = message.strip_prefix(start)?.lines().next()?;
    let (kind, name) = rest.rsplit_once(' ')?;
    Some(NamedObject {
        kind: kind.trim().to_owned(),
        name: name.trim_matches('"').to_owned(),
    })
}

async fn fetch_optional_text(call: &Call, sql: &str) -> Option<String> {
    fetch_text(call, sql, "")
        .await
        .inspect_err(|error| tracing::warn!(%error, "a missing privilege could not be looked up"))
        .ok()
        .flatten()
}

async fn is_true(call: &Call, condition: &str) -> bool {
    fetch_optional_text(call, &format!("SELECT ({condition})::text"))
        .await
        .as_deref()
        == Some("true")
}

fn grant_privilege(privilege: &str, object_sql: &str, role: &str) -> RequiredPrivilege {
    RequiredPrivilege {
        needed: format!("{privilege} on the {object_sql}"),
        statement: String::new(),
    }
    .with_statement(&format!(
        "GRANT {privilege} ON {object_sql} TO {}",
        quote_identifier(role)
    ))
}

impl RequiredPrivilege {
    fn with_statement(mut self, statement: &str) -> Self {
        statement.clone_into(&mut self.statement);
        self
    }
}

fn role_attribute(name: &str, role: &str) -> RequiredPrivilege {
    RequiredPrivilege {
        needed: format!("the {name} attribute"),
        statement: format!("ALTER ROLE {} {name}", quote_identifier(role)),
    }
}

pub(super) fn role_membership(group: &str, role: &str) -> RequiredPrivilege {
    RequiredPrivilege {
        needed: format!("membership in the role `{group}`"),
        statement: format!("GRANT {group} TO {}", quote_identifier(role)),
    }
}

pub(super) fn superuser_privilege(purpose: &str, statement: &str) -> RequiredPrivilege {
    RequiredPrivilege {
        needed: format!("a superuser for {purpose}"),
        statement: statement.to_owned(),
    }
}

fn ownership_or_membership(
    owner: &str,
    is_super: bool,
    object_sql: &str,
    role: &str,
) -> RequiredPrivilege {
    if is_super {
        return RequiredPrivilege {
            needed: format!("ownership of the {}", object_sql.to_ascii_lowercase()),
            statement: format!("ALTER {object_sql} OWNER TO {}", quote_identifier(role)),
        };
    }
    RequiredPrivilege {
        needed: format!(
            "ownership of the {}, which belongs to `{owner}`",
            object_sql.to_ascii_lowercase()
        ),
        ..membership_privilege(owner, role)
    }
}

async fn owner_of(call: &Call, sql: &str) -> Option<(String, bool)> {
    let owner = fetch_optional_text(
        call,
        &format!(
            "SELECT r.rolname || CASE WHEN r.rolsuper THEN '|t' ELSE '|f' END FROM pg_catalog.pg_roles r WHERE r.oid = ({sql})"
        ),
    )
    .await?;
    let (name, is_super) = owner.rsplit_once('|')?;
    Some((name.to_owned(), is_super == "t"))
}

fn required_privileges(kind: &str) -> &'static [&'static str] {
    match kind {
        "InsertStmt" => &["INSERT", "SELECT"],
        "UpdateStmt" => &["UPDATE", "SELECT"],
        "DeleteStmt" => &["DELETE", "SELECT"],
        "MergeStmt" => &["INSERT", "UPDATE", "DELETE", "SELECT"],
        "CopyStmt" => &["INSERT", "SELECT"],
        "TruncateStmt" => &["TRUNCATE"],
        "CreateTrigStmt" => &["TRIGGER"],
        "CreateStmt" | "AlterTableStmt" => &["REFERENCES"],
        _ => &["SELECT"],
    }
}

const fn is_row_statement(kind: &str) -> bool {
    matches!(
        kind.as_bytes(),
        b"SelectStmt"
            | b"InsertStmt"
            | b"UpdateStmt"
            | b"DeleteStmt"
            | b"MergeStmt"
            | b"CopyStmt"
            | b"ExplainStmt"
            | b"sample"
            | b"TruncateStmt"
            | b"CreateTrigStmt"
    )
}

async fn schema_privilege(
    call: &Call,
    schema: &str,
    privilege: &str,
    role: &str,
) -> Option<RequiredPrivilege> {
    let is_missing = is_true(
        call,
        &format!(
            "EXISTS (SELECT 1 FROM pg_catalog.pg_namespace n WHERE n.nspname = {} AND NOT pg_catalog.has_schema_privilege(n.oid, '{privilege}'))",
            quote_literal(schema)
        ),
    )
    .await;
    is_missing.then(|| {
        grant_privilege(
            privilege,
            &format!("SCHEMA {}", quote_identifier(schema)),
            role,
        )
    })
}

async fn column_privilege(
    call: &Call,
    kind: &str,
    oid: &str,
    quoted: &str,
    role: &str,
) -> Option<RequiredPrivilege> {
    let is_a_read = matches!(kind, "SelectStmt" | "ExplainStmt" | "CopyStmt" | "sample");
    if !is_a_read {
        return None;
    }
    let columns = fetch_optional_text(
        call,
        &format!(
            "SELECT pg_catalog.string_agg(pg_catalog.quote_ident(a.attname), ', ' ORDER BY a.attnum) FROM pg_catalog.pg_attribute a \
             WHERE a.attrelid = {oid}::oid AND a.attnum > 0 AND NOT a.attisdropped \
             AND NOT pg_catalog.has_table_privilege(a.attrelid, 'SELECT') AND pg_catalog.has_column_privilege(a.attrelid, a.attnum, 'SELECT')"
        ),
    )
    .await?;
    Some(RequiredPrivilege {
        needed: format!(
            "SELECT on every column that the call reads; of {quoted} the role may read only {columns}, so a query that names just those works"
        ),
        statement: format!(
            "GRANT SELECT (COLUMN) ON TABLE {quoted} TO {}, with the columns it needs",
            quote_identifier(role)
        ),
    })
}

async fn relation_privilege(
    call: &Call,
    kind: &str,
    schema: &str,
    name: &str,
    role: &str,
) -> Option<RequiredPrivilege> {
    if let Some(required_privilege) = schema_privilege(call, schema, "USAGE", role).await {
        return Some(required_privilege);
    }
    let quoted = format!("{}.{}", quote_identifier(schema), quote_identifier(name));
    let found = fetch_optional_text(
        call,
        &format!(
            "SELECT c.oid::text || '|' || c.relkind::text FROM pg_catalog.pg_class c JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace WHERE n.nspname = {} AND c.relname = {}",
            quote_literal(schema),
            quote_literal(name)
        ),
    )
    .await?;
    let (oid, relkind) = found.split_once('|')?;
    if relkind == "S" {
        return Some(grant_privilege(
            "USAGE",
            &format!("SEQUENCE {quoted}"),
            role,
        ));
    }
    let word = match relkind {
        "v" => "VIEW",
        "m" => "MATERIALIZED VIEW",
        "i" | "I" => "INDEX",
        "f" => "FOREIGN TABLE",
        _ => "TABLE",
    };
    if is_row_statement(kind) || kind == "CreateStmt" {
        for privilege in required_privileges(kind) {
            let is_held = is_true(
                call,
                &format!(
                    "pg_catalog.has_table_privilege({oid}::oid, '{privilege}') OR pg_catalog.has_any_column_privilege({oid}::oid, CASE '{privilege}' WHEN 'DELETE' THEN 'SELECT' WHEN 'TRUNCATE' THEN 'SELECT' WHEN 'TRIGGER' THEN 'SELECT' ELSE '{privilege}' END) AND '{privilege}' NOT IN ('DELETE', 'TRUNCATE', 'TRIGGER')"
                ),
            )
            .await;
            if !is_held {
                return Some(grant_privilege(privilege, &format!("TABLE {quoted}"), role));
            }
        }
        return column_privilege(call, kind, oid, &quoted, role).await;
    }
    let (owner, is_super) = owner_of(
        call,
        &format!("SELECT relowner FROM pg_catalog.pg_class WHERE oid = {oid}::oid"),
    )
    .await?;
    let is_owner = is_true(
        call,
        &format!("pg_catalog.pg_has_role({}, 'USAGE')", quote_literal(&owner)),
    )
    .await;
    (!is_owner)
        .then(|| ownership_or_membership(&owner, is_super, &format!("{word} {quoted}"), role))
}

async fn routine_privilege(
    call: &Call,
    name: &str,
    role: &str,
    is_owner_needed: bool,
) -> Option<RequiredPrivilege> {
    let bare = name.rsplit('.').next().unwrap_or(name).trim_matches('"');
    let found = fetch_optional_text(
        call,
        &format!(
            "SELECT p.oid::pg_catalog.regprocedure::text || '|' || p.oid FROM pg_catalog.pg_proc p WHERE p.proname = {} ORDER BY pg_catalog.has_function_privilege(p.oid, 'EXECUTE'), p.oid LIMIT 1",
            quote_literal(bare)
        ),
    )
    .await?;
    let (signature, oid) = found.rsplit_once('|')?;
    if !is_owner_needed {
        return Some(grant_privilege(
            "EXECUTE",
            &format!("ROUTINE {signature}"),
            role,
        ));
    }
    let (owner, is_super) = owner_of(
        call,
        &format!("SELECT proowner FROM pg_catalog.pg_proc WHERE oid = {oid}::oid"),
    )
    .await?;
    Some(ownership_or_membership(
        &owner,
        is_super,
        &format!("ROUTINE {signature}"),
        role,
    ))
}

fn privilege_from_message<'a>(
    call: &'a Call,
    kind: &'a str,
    message: &'a str,
    role: &'a str,
) -> BoxFuture<'a, Option<RequiredPrivilege>> {
    Box::pin(async move {
        if let Some(group) = message
            .strip_prefix("must be able to SET ROLE ")
            .or_else(|| message.strip_prefix("must be member of role "))
        {
            return Some(membership_privilege(group.trim_matches('"'), role));
        }
        if let Some(parameter) = message.strip_prefix("permission denied to set parameter ") {
            let parameter = parameter.trim_matches('"');
            return Some(
                if call.engine().features().supports_parameter_privileges() {
                    grant_privilege(
                        "SET",
                        &format!("PARAMETER {}", quote_identifier(parameter)),
                        role,
                    )
                } else {
                    role_attribute("SUPERUSER", role)
                },
            );
        }
        if let Some(named_object) = object_after(message, "permission denied for ") {
            let schema = call.settings().schema.value.clone();
            let quoted = quote_identifier(&named_object.name);
            return match named_object.kind.as_str() {
                "schema" => {
                    let privilege = if is_true(
                        call,
                        &format!(
                            "pg_catalog.has_schema_privilege({}, 'USAGE')",
                            quote_literal(&named_object.name)
                        ),
                    )
                    .await
                    {
                        "CREATE"
                    } else {
                        "USAGE"
                    };
                    Some(grant_privilege(
                        privilege,
                        &format!("SCHEMA {quoted}"),
                        role,
                    ))
                }
                "database" => Some(grant_privilege(
                    "CREATE",
                    &format!("DATABASE {quoted}"),
                    role,
                )),
                "tablespace" => Some(grant_privilege(
                    "CREATE",
                    &format!("TABLESPACE {quoted}"),
                    role,
                )),
                "foreign server" => Some(grant_privilege(
                    "USAGE",
                    &format!("FOREIGN SERVER {quoted}"),
                    role,
                )),
                "foreign-data wrapper" => Some(grant_privilege(
                    "USAGE",
                    &format!("FOREIGN DATA WRAPPER {quoted}"),
                    role,
                )),
                "language" => Some(grant_privilege(
                    "USAGE",
                    &format!("LANGUAGE {quoted}"),
                    role,
                )),
                "type" => Some(grant_privilege(
                    "USAGE",
                    &format!("TYPE {}", named_object.name),
                    role,
                )),
                "function" | "procedure" | "aggregate" | "routine" => {
                    routine_privilege(call, &named_object.name, role, false).await
                }
                "table" | "view" | "sequence" | "relation" | "materialized view"
                | "foreign table" => {
                    let schema = fetch_optional_text(
                        call,
                        &format!(
                            "SELECT n.nspname::text FROM pg_catalog.pg_class c JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace WHERE c.relname = {} ORDER BY n.nspname = {} DESC, n.nspname LIMIT 1",
                            quote_literal(&named_object.name),
                            quote_literal(&schema)
                        ),
                    )
                    .await
                    .unwrap_or(schema);
                    relation_privilege(call, kind, &schema, &named_object.name, role).await
                }
                _ => None,
            };
        }
        let named_object = object_after(message, "must be owner of ")?;
        match named_object.kind.as_str() {
            "function" | "procedure" | "aggregate" | "routine" => {
                routine_privilege(call, &named_object.name, role, true).await
            }
            word => {
                let (catalog, name, owner) = match word {
                    "schema" => ("pg_namespace", "nspname", "nspowner"),
                    "database" => ("pg_database", "datname", "datdba"),
                    "type" | "domain" => ("pg_type", "typname", "typowner"),
                    "publication" => ("pg_publication", "pubname", "pubowner"),
                    "subscription" => ("pg_subscription", "subname", "subowner"),
                    "extension" => ("pg_extension", "extname", "extowner"),
                    "foreign server" => ("pg_foreign_server", "srvname", "srvowner"),
                    "foreign-data wrapper" => ("pg_foreign_data_wrapper", "fdwname", "fdwowner"),
                    "tablespace" => ("pg_tablespace", "spcname", "spcowner"),
                    "statistics object" => ("pg_statistic_ext", "stxname", "stxowner"),
                    "event trigger" => ("pg_event_trigger", "evtname", "evtowner"),
                    _ => ("pg_class", "relname", "relowner"),
                };
                let bare = named_object
                    .name
                    .rsplit('.')
                    .next()
                    .unwrap_or(&named_object.name)
                    .trim_matches('"');
                let (held_by, is_super) = owner_of(
                    call,
                    &format!(
                        "SELECT {owner} FROM pg_catalog.{catalog} WHERE {name} = {} LIMIT 1",
                        quote_literal(bare)
                    ),
                )
                .await?;
                let object_sql = match word {
                    "statistics object" => format!("STATISTICS {}", named_object.name),
                    "foreign server" => format!("SERVER {}", quote_identifier(bare)),
                    "relation" => format!("TABLE {}", quote_identifier(bare)),
                    other => format!("{} {}", other.to_ascii_uppercase(), named_object.name),
                };
                if word == "extension" {
                    return Some(superuser_privilege(
                        "a change of this extension, or the role that installed it",
                        &membership_privilege(&held_by, role).statement,
                    ));
                }
                Some(ownership_or_membership(
                    &held_by,
                    is_super,
                    &object_sql,
                    role,
                ))
            }
        }
    })
}

async fn extension_privilege(call: &Call, message: &str, role: &str) -> RequiredPrivilege {
    let name = quoted_words(message).first().cloned().unwrap_or_default();
    let is_trusted = is_true(
        call,
        &format!(
            "EXISTS (SELECT 1 FROM pg_catalog.pg_available_extension_versions WHERE name = {} AND trusted)",
            quote_literal(&name)
        ),
    )
    .await;
    let database = quote_identifier(&call.settings().database.value);
    if is_trusted {
        return grant_privilege("CREATE", &format!("DATABASE {database}"), role);
    }
    superuser_privilege(
        &format!("the extension `{name}`, which is not marked as trusted"),
        &format!("CREATE EXTENSION {}", quote_identifier(&name)),
    )
}

async fn role_privilege(call: &Call, message: &str, role: &str) -> RequiredPrivilege {
    let lowered = message.to_ascii_lowercase();
    for name in ["SUPERUSER", "BYPASSRLS", "REPLICATION"] {
        if lowered.contains(&name.to_ascii_lowercase()) {
            return role_attribute(name, role);
        }
    }
    if !is_true(
        call,
        "(SELECT rolcreaterole FROM pg_catalog.pg_roles WHERE rolname = current_user)",
    )
    .await
    {
        return role_attribute("CREATEROLE", role);
    }
    let target = quoted_words(message).last().cloned().unwrap_or_default();
    if target.is_empty() || target == role {
        return role_attribute("SUPERUSER", role);
    }
    RequiredPrivilege {
        needed: format!("the ADMIN option on the role `{target}`"),
        statement: format!(
            "GRANT {} TO {} WITH ADMIN OPTION",
            quote_identifier(&target),
            quote_identifier(role)
        ),
    }
}

fn privilege_by_kind<'a>(
    call: &'a Call,
    kind: &'a str,
    relations: &'a [String],
    message: &'a str,
    role: &'a str,
) -> BoxFuture<'a, Option<RequiredPrivilege>> {
    Box::pin(async move {
        let features = call.engine().features();
        match kind {
            "CreateRoleStmt" | "AlterRoleStmt" | "AlterRoleSetStmt" | "DropRoleStmt"
            | "GrantRoleStmt" => return Some(role_privilege(call, message, role).await),
            "CreateExtensionStmt" => return Some(extension_privilege(call, message, role).await),
            "CreateEventTrigStmt" | "AlterEventTrigStmt" => {
                return Some(role_attribute("SUPERUSER", role));
            }
            "CheckPointStmt" => {
                return Some(if features.major() >= 15 {
                    role_membership("pg_checkpoint", role)
                } else {
                    role_attribute("SUPERUSER", role)
                });
            }
            "CreatePublicationStmt" | "AlterPublicationStmt" => {
                let database = quote_identifier(&call.settings().database.value);
                if !is_true(
                    call,
                    "pg_catalog.has_database_privilege(pg_catalog.current_database(), 'CREATE')",
                )
                .await
                {
                    return Some(grant_privilege(
                        "CREATE",
                        &format!("DATABASE {database}"),
                        role,
                    ));
                }
                if message.contains("ALL TABLES") || message.contains("TABLES IN SCHEMA") {
                    return Some(role_attribute("SUPERUSER", role));
                }
            }
            _ => {}
        }
        let lowered = message.to_ascii_lowercase();
        if lowered.contains("replication") && lowered.contains("slot") {
            return Some(role_attribute("REPLICATION", role));
        }
        if lowered.contains("terminate process")
            || lowered.contains("cancel query")
            || lowered.contains("signal_backend")
            || lowered.contains("superuser process")
            || lowered.contains("superuser query")
        {
            return Some(
                if lowered.contains("superuser") && !lowered.contains("member") {
                    role_attribute("SUPERUSER", role)
                } else {
                    role_membership("pg_signal_backend", role)
                },
            );
        }
        let default_schema = call.settings().schema.value.clone();
        for relation in relations {
            let (schema, name) = match relation.split_once('.') {
                Some((schema, name)) => (schema.to_owned(), name.to_owned()),
                None => (default_schema.clone(), split_name(relation, "").1),
            };
            if name == "*" {
                continue;
            }
            if matches!(
                kind,
                "CreateStmt"
                    | "ViewStmt"
                    | "CreateTableAsStmt"
                    | "CreateSeqStmt"
                    | "CreateFunctionStmt"
                    | "IndexStmt"
                    | "CreateStatsStmt"
                    | "CreateForeignTableStmt"
            ) && let Some(required_privilege) =
                schema_privilege(call, &schema, "CREATE", role).await
            {
                return Some(required_privilege);
            }
            if let Some(required_privilege) =
                relation_privilege(call, kind, &schema, &name, role).await
            {
                return Some(required_privilege);
            }
        }
        if kind.starts_with("Create") || kind.contains("Type") || kind == "ViewStmt" {
            return schema_privilege(call, &default_schema, "CREATE", role).await;
        }
        None
    })
}

fn is_wal_sender_refusal(status: &str) -> bool {
    status.contains("permission denied to start WAL sender")
        || status.contains("must be superuser or replication role to start walsender")
}

fn program_error_message(status: &str) -> Option<&str> {
    let message = status.rsplit("ERROR:").next()?.split("; ").next()?.trim();
    [
        "permission denied for ",
        "must be owner of ",
        "must be able to SET ROLE ",
    ]
    .iter()
    .any(|start| message.starts_with(start))
    .then_some(message)
}

async fn program_privilege_error(call: &Call, failure: &ToolFailure) -> Option<Error> {
    let Error::SubprocessFailed { program, status } = failure.error() else {
        return None;
    };
    if is_wal_sender_refusal(status) {
        let role = connected_role(call).await;
        let required_privilege = role_attribute("REPLICATION", &role);
        return Some(Error::PrivilegeMissing {
            role,
            privilege: required_privilege.needed,
            statement: required_privilege.statement,
        });
    }
    if status.contains("affected by row-level security policy") {
        let role = connected_role(call).await;
        let required_privilege = role_attribute("BYPASSRLS", &role);
        return Some(Error::PrivilegeMissing {
            role,
            privilege: format!(
                "{}, because a policy of row level security hides rows from it, and a dump must hold every row ({status})",
                required_privilege.needed
            ),
            statement: required_privilege.statement,
        });
    }
    let message = program_error_message(status)?;
    let role = connected_role(call).await;
    let is_whole_dump = program == "pg_dump"
        && message.starts_with("permission denied for ")
        && !call.arguments.contains_key("tables")
        && Scope::of_call(call, None).schema.is_none();
    if is_whole_dump {
        return Some(Error::PrivilegeMissing {
            statement: format!("GRANT pg_read_all_data TO {}", quote_identifier(&role)),
            role,
            privilege: format!(
                "the right to read every table, which a dump of the whole database needs ({message}); `schema` saves one schema"
            ),
        });
    }
    let kind = if program == "pg_dump" {
        "SelectStmt"
    } else {
        ""
    };
    let required_privilege = privilege_from_message(call, kind, message, &role).await?;
    Some(Error::PrivilegeMissing {
        role,
        privilege: required_privilege.needed,
        statement: required_privilege.statement,
    })
}

pub fn with_missing_privilege<'a>(
    call: &'a Call,
    failure: ToolFailure,
) -> BoxFuture<'a, ToolFailure> {
    Box::pin(async move {
        if !is_missing_privilege(failure.error()) {
            return match program_privilege_error(call, &failure).await {
                Some(error) => failure.replaced_by(error),
                None => failure,
            };
        }
        let message = match failure.error() {
            Error::SqlFailed { message, .. } => message.clone(),
            _ => return failure,
        };
        let facts = failure.facts().clone();
        let kind = facts.operation.clone().unwrap_or_default();
        let role = connected_role(call).await;
        let required_privilege = match privilege_from_message(call, &kind, &message, &role).await {
            Some(required_privilege) => required_privilege,
            None => privilege_by_kind(call, &kind, &facts.relations, &message, &role)
                .await
                .unwrap_or_else(|| RequiredPrivilege {
                    needed: format!(
                        "a privilege this call could not name; PostgreSQL said: {message}"
                    ),
                    statement: facts.statement.clone().map_or_else(
                        || {
                            "the same change, as the owner of the object or as a superuser"
                                .to_owned()
                        },
                        |statement| {
                            format!("{statement}, as the owner of the object or as a superuser")
                        },
                    ),
                }),
        };
        failure.replaced_by(Error::PrivilegeMissing {
            role,
            privilege: required_privilege.needed,
            statement: required_privilege.statement,
        })
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_message_names_its_object() {
        let named_object = object_after(
            "permission denied for foreign server far",
            "permission denied for ",
        )
        .unwrap();
        assert_eq!(
            (named_object.kind.as_str(), named_object.name.as_str()),
            ("foreign server", "far")
        );
        let owned = object_after("must be owner of table \"Odd\"", "must be owner of ").unwrap();
        assert_eq!((owned.kind.as_str(), owned.name.as_str()), ("table", "Odd"));
        assert!(object_after("something else", "must be owner of ").is_none());
        assert_eq!(quoted_words("a \"b\" c \"d\""), ["b", "d"]);
    }

    #[test]
    fn a_program_that_needs_replication_is_understood_on_every_version() {
        for status in [
            "code 1: pg_basebackup: error: connection failed: FATAL:  permission denied to start WAL sender",
            "code 1: FATAL:  must be superuser or replication role to start walsender",
        ] {
            assert!(is_wal_sender_refusal(status), "{status}");
        }
        assert!(!is_wal_sender_refusal(
            "code 1: permission denied for table t"
        ));
        assert_eq!(
            program_error_message("code 1: pg_dump: ERROR:  permission denied for table t"),
            Some("permission denied for table t")
        );
        assert_eq!(
            program_error_message(
                "exit 1: pg_dump: error: query failed: ERROR:  permission denied for schema app; pg_dump: detail: Query was: LOCK TABLE app.t"
            ),
            Some("permission denied for schema app")
        );
    }

    #[test]
    fn each_privilege_comes_with_the_statement_that_grants_it() {
        assert_eq!(
            grant_privilege("SELECT", "TABLE \"app\".\"t\"", "me").statement,
            "GRANT SELECT ON TABLE \"app\".\"t\" TO \"me\""
        );
        assert_eq!(
            role_attribute("CREATEROLE", "me").statement,
            "ALTER ROLE \"me\" CREATEROLE"
        );
        let from_admin = ownership_or_membership("postgres", true, "TABLE \"app\".\"t\"", "me");
        assert_eq!(
            from_admin.statement,
            "ALTER TABLE \"app\".\"t\" OWNER TO \"me\""
        );
        let from_role = ownership_or_membership("boss", false, "TABLE \"app\".\"t\"", "me");
        assert_eq!(from_role.statement, "GRANT \"boss\" TO \"me\"");
    }
}
