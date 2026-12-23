use futures_util::future::BoxFuture;
use rmcp::model::JsonObject;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::json;

use super::catalog::read_column;
use super::change::{
    self, Change, Probe, Report, RequiredPrivilege, RunOptions, Statement, Undo,
    membership_privilege, next_call, undo_with,
};
use super::ddl::{Missing, cascade_suffix, if_exists_clause, if_not_exists_clause};
use super::write::DryRun;
use super::{AuditFacts, Call, Outcome, Route, ToolOutput, route, text_rows};
use crate::error::{Error, Result};
use crate::render::{quote_identifier, quote_literal, validate_identifier};
use crate::shape::UNTRUSTED_NOTICE;
use crate::tool_specs;

const DESCRIPTION: &str = "Manage the schemas of a database. list shows every schema with its owner, comment, and object count. create makes one, with an owner. rename, set_owner, and drop change one. drop refuses a schema that still holds objects unless cascade is true, and then lists what goes with it; it needs confirm. database works in another database of the server, and transaction runs the change inside an open transaction. Every change answers with a check of its own, the call that undoes it, and useful next calls.";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum SchemaOperation {
    List,
    Create,
    Rename,
    SetOwner,
    Drop,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SchemaArgs {
    pub operation: SchemaOperation,
    #[serde(default)]
    #[schemars(description = "The schema. Empty for list.")]
    pub name: String,
    #[serde(default)]
    #[schemars(description = "rename: the new name.")]
    pub new_name: String,
    #[serde(default)]
    #[schemars(description = "create and set_owner: the role that owns the schema.")]
    pub owner: String,
    #[serde(default)]
    #[schemars(description = "create: an existing schema is no error.")]
    pub if_not_exists: bool,
    #[serde(default)]
    #[schemars(description = "drop: a missing schema is no error.")]
    pub if_exists: bool,
    #[serde(default)]
    #[schemars(
        description = "drop: also drop everything in it and everything that depends on it."
    )]
    pub cascade: bool,
    #[serde(default)]
    pub dry_run: bool,
    #[serde(default)]
    pub confirm: bool,
    #[serde(default)]
    pub transaction: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, JsonSchema)]
pub struct SchemaRow {
    pub name: String,
    pub owner: String,
    pub object_count: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub comment: Option<String>,
    pub is_default: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, JsonSchema)]
pub struct SchemaList {
    pub database: String,
    pub schemas: Vec<SchemaRow>,
    pub notice: &'static str,
}

#[derive(Debug, Clone, PartialEq, Serialize, JsonSchema)]
#[serde(untagged)]
pub enum SchemaOutput {
    List(SchemaList),
    Change(Box<Change>),
    DryRun(DryRun),
}

async fn list_schemas(call: &Call) -> Outcome {
    let rows = call
        .engine()
        .catalog_rows(
            "SELECT n.nspname::text, pg_catalog.pg_get_userbyid(n.nspowner)::text, \
             (SELECT count(*) FROM pg_catalog.pg_class c WHERE c.relnamespace = n.oid AND c.relkind IN ('r', 'p', 'v', 'm', 'S', 'f')) \
             + (SELECT count(*) FROM pg_catalog.pg_proc p WHERE p.pronamespace = n.oid), \
             pg_catalog.obj_description(n.oid, 'pg_namespace') \
             FROM pg_catalog.pg_namespace n WHERE n.nspname NOT LIKE 'pg\\_%' AND n.nspname <> 'information_schema' ORDER BY n.nspname",
            &[],
        )
        .await?;
    let default = call.settings().schema.value.as_str();
    let mut schemas = Vec::new();
    for row in &rows {
        let name: String = read_column(row, 0)?;
        schemas.push(SchemaRow {
            is_default: name == default,
            name,
            owner: read_column(row, 1)?,
            object_count: read_column(row, 2)?,
            comment: read_column(row, 3)?,
        });
    }
    let text = text_rows(
        &[
            ("name", "text"),
            ("owner", "text"),
            ("object_count", "int8"),
            ("comment", "text"),
        ],
        schemas
            .iter()
            .map(|schema| {
                vec![
                    Some(schema.name.clone()),
                    Some(schema.owner.clone()),
                    Some(schema.object_count.to_string()),
                    schema.comment.clone(),
                ]
            })
            .collect(),
        None,
        None,
    );
    let facts = AuditFacts {
        operation: Some("list".to_owned()),
        row_count: Some(schemas.len() as u64),
        ..AuditFacts::default()
    };
    let listed = SchemaList {
        database: call.settings().database.value.clone(),
        schemas,
        notice: UNTRUSTED_NOTICE,
    };
    Ok(ToolOutput::structured(&listed, text)?
        .with_facts(facts)
        .into())
}

fn owner_probe(name: &str, owner: Option<&str>, detail: String) -> Probe {
    Probe {
        sql: format!(
            "SELECT pg_catalog.pg_get_userbyid(nspowner)::text FROM pg_catalog.pg_namespace WHERE nspname = {}",
            quote_literal(name)
        ),
        expected: owner.map(str::to_owned),
        detail,
    }
}

async fn owner_of(call: &Call, name: &str, transaction: &str) -> Result<Option<String>> {
    let probe = owner_probe(name, None, String::new());
    change::fetch_text(call, &probe.sql, transaction).await
}

fn create_privilege(call: &Call, role: &str) -> RequiredPrivilege {
    let database = &call.settings().database.value;
    RequiredPrivilege {
        needed: format!("CREATE on the database `{database}`"),
        statement: format!(
            "GRANT CREATE ON DATABASE {} TO {}",
            quote_identifier(database),
            quote_identifier(role)
        ),
    }
}

async fn may_create(call: &Call) -> Result<bool> {
    let sql =
        "SELECT pg_catalog.has_database_privilege(pg_catalog.current_database(), 'CREATE')::text";
    Ok(change::fetch_text(call, sql, "").await?.as_deref() == Some("true"))
}

fn ownership_privilege(name: &str, role: &str) -> RequiredPrivilege {
    RequiredPrivilege {
        needed: format!("ownership of the schema `{name}`"),
        statement: format!(
            "ALTER SCHEMA {} OWNER TO {}",
            quote_identifier(name),
            quote_identifier(role)
        ),
    }
}

fn change_schema(
    call: &Call,
    arguments: serde_json::Value,
    reason: &str,
) -> Option<change::TypedCall> {
    next_call(call, tool_specs::PG_SCHEMA.name, arguments, reason)
}

async fn plan(call: &Call, args: &SchemaArgs) -> Result<(Statement, RequiredPrivilege, Report)> {
    let name = args.name.trim();
    let quoted = quote_identifier(name);
    let role = change::connected_role(call).await;
    let transaction = args.transaction.trim();
    let before = owner_of(call, name, transaction).await?;
    let missing = || Error::ArgumentInvalid {
        argument: "name".to_owned(),
        detail: format!(
            "the database `{}` has no schema `{name}`",
            call.settings().database.value
        ),
    };
    let report = |operation, changed, check, undo, next_calls| Report {
        operation,
        changed,
        check,
        undo,
        next_calls,
        notes: Vec::new(),
        details: JsonObject::new(),
    };
    Ok(match args.operation {
        SchemaOperation::List | SchemaOperation::Create => {
            let owner = args.owner.trim();
            let authorization = if owner.is_empty() {
                String::new()
            } else {
                validate_identifier("owner", owner)?;
                format!(" AUTHORIZATION {}", quote_identifier(owner))
            };
            let sql = format!(
                "CREATE SCHEMA{} {quoted}{authorization}",
                if_not_exists_clause(args.if_not_exists)
            );
            let required_privilege = if owner.is_empty() || !may_create(call).await? {
                create_privilege(call, &role)
            } else {
                membership_privilege(owner, &role)
            };
            let expected = before
                .clone()
                .filter(|_| args.if_not_exists)
                .unwrap_or_else(|| {
                    if owner.is_empty() {
                        role.clone()
                    } else {
                        owner.to_owned()
                    }
                });
            let is_new = before.is_none();
            (
                Statement {
                    sql,
                    kinds: &["CreateSchemaStmt"],
                    destructive_reason: None,
                    is_within_transaction: false,
                },
                required_privilege,
                report(
                    "create",
                    if is_new {
                        format!("created the schema `{name}`")
                    } else {
                        format!("the schema `{name}` was there already, so nothing changed")
                    },
                    owner_probe(
                        name,
                        Some(&expected),
                        format!("pg_namespace lists `{name}` with the owner `{expected}`"),
                    ),
                    if is_new {
                        undo_with(
                            change_schema(
                                call,
                                json!({"operation": "drop", "name": name}),
                                "removes the new schema",
                            ),
                            "drop the new schema",
                        )
                    } else {
                        undo_with(None, "nothing changed, so there is nothing to undo")
                    },
                    vec![
                        next_call(
                            call,
                            tool_specs::PG_TABLE.name,
                            json!({"operation": "create", "name": "items", "schema": name, "columns": [{"name": "id", "data_type": "bigint"}]}),
                            "make the first table in it",
                        ),
                        next_call(
                            call,
                            tool_specs::PG_GRANT.name,
                            json!({"operation": "grant", "target": "schema", "privileges": ["USAGE"], "roles": ["ROLE"], "schema": name}),
                            "let the role of the application use it",
                        )
                        .filter(|_| owner.is_empty()),
                    ],
                ),
            )
        }
        SchemaOperation::Rename => {
            let owner = before.ok_or_else(missing)?;
            let new_name = args.new_name.trim();
            let required_privilege = if owner == role && !may_create(call).await? {
                create_privilege(call, &role)
            } else {
                ownership_privilege(name, &role)
            };
            (
                Statement {
                    sql: format!(
                        "ALTER SCHEMA {quoted} RENAME TO {}",
                        quote_identifier(new_name)
                    ),
                    kinds: &["RenameStmt"],
                    destructive_reason: None,
                    is_within_transaction: false,
                },
                required_privilege,
                report(
                    "rename",
                    format!("renamed the schema `{name}` to `{new_name}`"),
                    owner_probe(
                        new_name,
                        Some(&owner),
                        format!("pg_namespace lists `{new_name}`"),
                    ),
                    undo_with(
                        change_schema(
                            call,
                            json!({"operation": "rename", "name": new_name, "new_name": name}),
                            "gives the old name back",
                        ),
                        "rename it back",
                    ),
                    Vec::new(),
                ),
            )
        }
        SchemaOperation::SetOwner => {
            let old_owner = before.ok_or_else(missing)?;
            let owner = args.owner.trim();
            let required_privilege = if old_owner == role {
                membership_privilege(owner, &role)
            } else {
                ownership_privilege(name, &role)
            };
            (
                Statement {
                    sql: format!("ALTER SCHEMA {quoted} OWNER TO {}", quote_identifier(owner)),
                    kinds: &["AlterOwnerStmt"],
                    destructive_reason: None,
                    is_within_transaction: false,
                },
                required_privilege,
                report(
                    "set_owner",
                    format!("gave the schema `{name}` from `{old_owner}` to `{owner}`"),
                    owner_probe(
                        name,
                        Some(owner),
                        format!("pg_namespace shows the owner `{owner}`"),
                    ),
                    undo_with(
                        change_schema(
                            call,
                            json!({"operation": "set_owner", "name": name, "owner": old_owner}),
                            "gives it back to the old owner",
                        ),
                        "give it back to the old owner",
                    ),
                    Vec::new(),
                ),
            )
        }
        SchemaOperation::Drop => {
            if before.is_none() && !args.if_exists {
                return Err(missing());
            }
            let undo = match &before {
                Some(owner) if !args.cascade => undo_with(
                    change_schema(
                        call,
                        json!({"operation": "create", "name": name, "owner": owner}),
                        "makes the empty schema again",
                    ),
                    "make the empty schema again",
                ),
                Some(_) => Undo {
                    call: None,
                    note: "nothing brings the dropped objects back".to_owned(),
                },
                None => undo_with(None, "nothing changed, so there is nothing to undo"),
            };
            (
                Statement {
                    sql: format!(
                        "DROP SCHEMA{} {quoted}{}",
                        if_exists_clause(args.if_exists),
                        cascade_suffix(args.cascade)
                    ),
                    kinds: &["DropStmt"],
                    destructive_reason: None,
                    is_within_transaction: false,
                },
                ownership_privilege(name, &role),
                report(
                    "drop",
                    if before.is_some() {
                        format!("dropped the schema `{name}`")
                    } else {
                        format!("the database had no schema `{name}`, so nothing changed")
                    },
                    owner_probe(name, None, format!("pg_namespace no longer lists `{name}`")),
                    undo,
                    vec![change_schema(
                        call,
                        json!({"operation": "list"}),
                        "see the schemas that are left",
                    )],
                ),
            )
        }
    })
}

fn check_names(args: &SchemaArgs) -> Result<()> {
    let mut missing = Missing::new();
    missing.need("name", !args.name.trim().is_empty());
    let operation = match args.operation {
        SchemaOperation::List => "list",
        SchemaOperation::Create => "create",
        SchemaOperation::Rename => {
            missing.need("new_name", !args.new_name.trim().is_empty());
            "rename"
        }
        SchemaOperation::SetOwner => {
            missing.need("owner", !args.owner.trim().is_empty());
            "set_owner"
        }
        SchemaOperation::Drop => "drop",
    };
    missing.finish(operation)?;
    validate_identifier("name", args.name.trim())?;
    if args.operation == SchemaOperation::Rename {
        validate_identifier("new_name", args.new_name.trim())?;
    }
    if args.operation == SchemaOperation::SetOwner {
        validate_identifier("owner", args.owner.trim())?;
    }
    Ok(())
}

pub fn schema(call: Call, args: SchemaArgs) -> BoxFuture<'static, Outcome> {
    Box::pin(async move {
        if args.operation == SchemaOperation::List {
            return list_schemas(&call).await;
        }
        check_names(&args)?;
        let (statement, required_privilege, report) = plan(&call, &args).await?;
        let run = RunOptions {
            tool: tool_specs::PG_SCHEMA.name,
            dry_run: args.dry_run,
            confirm: args.confirm,
            transaction: args.transaction.trim(),
            timeout: None,
        };
        change::run(&call, run, vec![statement], &required_privilege, report).await
    })
}

pub fn routes() -> Result<Vec<Route>> {
    Ok(vec![route::<SchemaArgs, SchemaOutput, _>(
        &tool_specs::PG_SCHEMA,
        DESCRIPTION,
        schema,
    )?])
}
