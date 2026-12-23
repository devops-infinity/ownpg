use futures_util::future::BoxFuture;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use super::{Toggle, if_exists_clause, run_ddl, scoped_name};
use crate::error::{Error, Result};
use crate::render::{quote_identifier, quote_literal, validate_identifier};
use crate::tool_specs;
use crate::tools::added_reports;
use crate::tools::change;
use crate::tools::listing::needs_version;
use crate::tools::{Call, Outcome, Route, route};

const PUBLICATION_DESCRIPTION: &str = "Create, alter, rename, or drop a logical replication publication, which belongs to the whole database, not to the schema of the call. create takes for_all_tables or a list of tables in the schema of the call, plus the optional publish list (insert, update, delete, truncate) and publish_via_partition_root. for_all_tables is the one argument on this tool that reaches outside the schema of the call: it publishes every table in every schema of the database, present and future, and needs a superuser connection to do it; a least-privilege connection, the kind this server recommends, gets PostgreSQL's own permission error back instead. add_tables appends to the table list; set_tables replaces the whole table list, so any table left out stops replicating, and drop_tables removes named tables from the list. On PostgreSQL 19 and later, except_tables leaves tables out of for_all_tables, for_all_sequences publishes the values of every sequence, and set_all turns a publication of everything into for_all_tables, for_all_sequences, and except_tables as given. The table list a create or add_tables call names is fixed at that moment; it does not track tables created later, and this tool cannot express PostgreSQL's per-schema or row-filtered publication forms. pg_subscription is the receiving side, in another database or on another server. drop is destructive and needs confirm: true or the confirmation prompt.";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum PublicationOperation {
    Create,
    AddTables,
    SetTables,
    DropTables,
    SetAll,
    Rename,
    SetOwner,
    Drop,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct PublicationArgs {
    pub operation: PublicationOperation,
    #[schemars(description = "Publication name.")]
    pub name: String,
    #[serde(default)]
    #[schemars(
        description = "Publish every table of every schema, present and future; needs a superuser."
    )]
    pub for_all_tables: bool,
    #[serde(default)]
    #[schemars(description = "19 and later: publish every sequence; needs a superuser.")]
    pub for_all_sequences: bool,
    #[serde(default)]
    #[schemars(description = "19 and later: what for_all_tables leaves out.")]
    pub except_tables: Vec<String>,
    #[serde(default)]
    #[schemars(
        description = "Tables in the schema of the call, for create, add_tables, set_tables, and drop_tables."
    )]
    pub tables: Vec<String>,
    #[serde(default)]
    #[schemars(
        description = "create: comma list of insert, update, delete, truncate; empty means all."
    )]
    pub publish: String,
    #[serde(default)]
    #[schemars(
        description = "create only: ship a partitioned table's changes under its root name."
    )]
    pub publish_via_partition_root: Toggle,
    #[serde(default)]
    #[schemars(description = "set_owner: the new owner role.")]
    pub owner: String,
    #[serde(default)]
    #[schemars(description = "rename: the new name.")]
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

fn publish_value(text: &str) -> Result<String> {
    const ALLOWED: [&str; 4] = ["insert", "update", "delete", "truncate"];
    let mut seen_tables = Vec::new();
    for token in text.split(',') {
        let token = token.trim().to_ascii_lowercase();
        if token.is_empty() {
            continue;
        }
        if !ALLOWED.contains(&token.as_str()) {
            return Err(Error::ArgumentInvalid {
                argument: "publish".to_owned(),
                detail: format!("`{token}` is not insert, update, delete, or truncate"),
            });
        }
        seen_tables.push(token);
    }
    if seen_tables.is_empty() {
        return Err(Error::ArgumentInvalid {
            argument: "publish".to_owned(),
            detail: "publish needs at least one of insert, update, delete, truncate".to_owned(),
        });
    }
    Ok(seen_tables.join(", "))
}

fn table_list(call: &Call, tables: &[String]) -> Result<String> {
    if tables.is_empty() {
        return Err(Error::ArgumentInvalid {
            argument: "tables".to_owned(),
            detail: "at least one table is required".to_owned(),
        });
    }
    let mut rendered_tables = Vec::with_capacity(tables.len());
    for table in tables {
        rendered_tables.push(scoped_name(call, "tables", table)?.sql());
    }
    Ok(rendered_tables.join(", "))
}

fn everything(call: &Call, args: &PublicationArgs) -> Result<Option<String>> {
    if args.for_all_sequences {
        needs_version(call, "for_all_sequences", "for_all_sequences", 19)?;
    }
    if !args.except_tables.is_empty() {
        needs_version(call, "except_tables", "except_tables", 19)?;
        if !args.for_all_tables {
            return Err(Error::ArgumentInvalid {
                argument: "except_tables".to_owned(),
                detail: "except_tables leaves tables out of for_all_tables, so send both"
                    .to_owned(),
            });
        }
    }
    let mut parts = Vec::new();
    if args.for_all_tables {
        parts.push(if args.except_tables.is_empty() {
            "ALL TABLES".to_owned()
        } else {
            format!(
                "ALL TABLES EXCEPT (TABLE {})",
                table_list(call, &args.except_tables)?
            )
        });
    }
    if args.for_all_sequences {
        parts.push("ALL SEQUENCES".to_owned());
    }
    Ok((!parts.is_empty()).then(|| parts.join(", ")))
}

pub fn publication(call: Call, args: PublicationArgs) -> BoxFuture<'static, Outcome> {
    Box::pin(async move {
        validate_identifier("name", &args.name)?;
        let name = quote_identifier(&args.name);
        let (sql, kinds): (String, &[&str]) = match args.operation {
            PublicationOperation::Create => {
                let everything = everything(&call, &args)?;
                if everything.is_some() && !args.tables.is_empty() {
                    return Err(Error::ArgumentInvalid {
                        argument: "tables".to_owned(),
                        detail: "tables cannot stand beside for_all_tables or for_all_sequences"
                            .to_owned(),
                    }
                    .into());
                }
                let target = if let Some(everything) = everything {
                    format!(" FOR {everything}")
                } else if args.tables.is_empty() {
                    return Err(Error::ArgumentInvalid {
                        argument: "tables".to_owned(),
                        detail:
                            "create needs for_all_tables, for_all_sequences, or at least one table"
                                .to_owned(),
                    }
                    .into());
                } else {
                    format!(" FOR TABLE {}", table_list(&call, &args.tables)?)
                };
                let mut with_options = Vec::new();
                if !args.publish.trim().is_empty() {
                    with_options.push(format!(
                        "publish = {}",
                        quote_literal(&publish_value(&args.publish)?)
                    ));
                }
                if let Some(root) = args.publish_via_partition_root.as_bool() {
                    with_options.push(format!("publish_via_partition_root = {root}"));
                }
                let with_clause = if with_options.is_empty() {
                    String::new()
                } else {
                    format!(" WITH ({})", with_options.join(", "))
                };
                (
                    format!("CREATE PUBLICATION {name}{target}{with_clause}"),
                    &["CreatePublicationStmt"],
                )
            }
            PublicationOperation::AddTables => (
                format!(
                    "ALTER PUBLICATION {name} ADD TABLE {}",
                    table_list(&call, &args.tables)?
                ),
                &["AlterPublicationStmt"],
            ),
            PublicationOperation::SetTables => (
                format!(
                    "ALTER PUBLICATION {name} SET TABLE {}",
                    table_list(&call, &args.tables)?
                ),
                &["AlterPublicationStmt"],
            ),
            PublicationOperation::DropTables => (
                format!(
                    "ALTER PUBLICATION {name} DROP TABLE {}",
                    table_list(&call, &args.tables)?
                ),
                &["AlterPublicationStmt"],
            ),
            PublicationOperation::SetAll => {
                needs_version(&call, "operation", "set_all", 19)?;
                let Some(everything) = everything(&call, &args)? else {
                    return Err(Error::ArgumentInvalid {
                        argument: "for_all_tables".to_owned(),
                        detail: "set_all needs for_all_tables or for_all_sequences".to_owned(),
                    }
                    .into());
                };
                (
                    format!("ALTER PUBLICATION {name} SET {everything}"),
                    &["AlterPublicationStmt"],
                )
            }
            PublicationOperation::Rename => {
                validate_identifier("new_name", &args.new_name)?;
                (
                    format!(
                        "ALTER PUBLICATION {name} RENAME TO {}",
                        quote_identifier(&args.new_name)
                    ),
                    &["RenameStmt"],
                )
            }
            PublicationOperation::SetOwner => {
                validate_identifier("owner", &args.owner)?;
                (
                    format!(
                        "ALTER PUBLICATION {name} OWNER TO {}",
                        quote_identifier(&args.owner)
                    ),
                    &["AlterOwnerStmt"],
                )
            }
            PublicationOperation::Drop => (
                format!(
                    "DROP PUBLICATION{} {name}",
                    if_exists_clause(args.if_exists)
                ),
                &["DropStmt"],
            ),
        };
        let before = added_reports::types::publication_before(&call, &args).await;
        let outcome = run_ddl(
            &call,
            "pg_publication",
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
            added_reports::types::publication(&call, &args, &before),
            &before,
        )
        .ran(&sql);
        change::add_report(&call, outcome, &args.transaction, added_report).await
    })
}

pub fn routes() -> Result<Vec<Route>> {
    Ok(vec![route::<
        PublicationArgs,
        crate::tools::change::WithChange<crate::tools::write::StatementOutput>,
        _,
    >(
        &tool_specs::PG_PUBLICATION,
        PUBLICATION_DESCRIPTION,
        publication,
    )?])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn publish_value_accepts_a_known_list_and_refuses_junk() {
        assert_eq!(publish_value("insert, update").unwrap(), "insert, update");
        assert_eq!(publish_value("DELETE").unwrap(), "delete");
        assert!(publish_value("insert, drop").is_err());
        assert!(publish_value("").is_err());
        assert!(publish_value("  ,  ").is_err());
    }
}
