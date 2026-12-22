use futures_util::future::BoxFuture;
use rmcp::model::JsonObject;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::change::{
    self, Probe, Report, RequiredPrivilege, RunOptions, Statement, TypedCall, membership_privilege,
    next_call, no_undo, undo_with,
};
use super::ddl::{
    Missing, cascade_suffix, if_exists_clause, if_not_exists_clause, parse_integer, scoped_name,
};
use super::listing::{
    ListOrChange, field, list_answer, missing_object, needs_version, read_objects,
};
use super::{Call, Outcome, Route, route};
use crate::error::{Error, Result};
use crate::render::{
    QualifiedName, expression, quote_identifier, quote_literal, validate_identifier,
};
use crate::tool_specs;

const DESCRIPTION: &str = "Manage extended statistics, which tell the planner how columns belong together. Use them when pg_explain shows a row estimate far from the actual rows on a filter or a group over several columns. create takes a table and two or more columns or expressions, or one expression, and the kinds ndistinct, dependencies, and mcv (all when empty). They hold no data until pg_analyze runs on the table. set_target changes how much ANALYZE samples. rename, set_owner, set_schema, and drop change one; list shows them with their columns, kinds, and whether they hold data.";
const KINDS: [&str; 3] = ["ndistinct", "dependencies", "mcv"];

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum StatisticsOperation {
    List,
    Create,
    SetTarget,
    Rename,
    SetOwner,
    SetSchema,
    Drop,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct StatisticsArgs {
    pub operation: StatisticsOperation,
    #[serde(default)]
    #[schemars(
        description = "The statistics object. create may leave it empty from PostgreSQL 16 on."
    )]
    pub name: String,
    #[serde(default)]
    #[schemars(description = "create and list: the table.")]
    pub table: String,
    #[serde(default)]
    pub columns: Vec<String>,
    #[serde(default)]
    #[schemars(description = "create: SQL expressions, such as lower(email).")]
    pub expressions: Vec<String>,
    #[serde(default)]
    #[schemars(description = "create: ndistinct, dependencies, or mcv; empty takes all.")]
    pub kinds: Vec<String>,
    #[serde(default)]
    #[schemars(description = "set_target: 0 to 10000 as text, or -1 for the default.")]
    pub target: String,
    #[serde(default)]
    pub new_name: String,
    #[serde(default)]
    pub owner: String,
    #[serde(default)]
    pub new_schema: String,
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

const LIST_SQL: &str = "SELECT s.stxname::text AS name, n.nspname::text AS schema, t.relname::text AS table, tn.nspname::text AS table_schema, pg_catalog.pg_get_userbyid(s.stxowner)::text AS owner, \
    (SELECT coalesce(pg_catalog.jsonb_agg(a.attname ORDER BY k.place), '[]') FROM pg_catalog.unnest(s.stxkeys::int2[]) WITH ORDINALITY AS k(number, place) JOIN pg_catalog.pg_attribute a ON a.attrelid = s.stxrelid AND a.attnum = k.number) AS columns, \
    pg_catalog.to_jsonb(pg_catalog.pg_get_statisticsobjdef_expressions(s.oid)) AS expressions, \
    (SELECT pg_catalog.jsonb_agg(CASE kind WHEN 'd' THEN 'ndistinct' WHEN 'f' THEN 'dependencies' WHEN 'm' THEN 'mcv' END) FROM pg_catalog.unnest(s.stxkind) AS kind WHERE kind <> 'e') AS kinds, \
    coalesce(s.stxstattarget, -1)::int8 AS target, \
    EXISTS (SELECT 1 FROM pg_catalog.pg_stats_ext e WHERE e.statistics_schemaname = n.nspname AND e.statistics_name = s.stxname AND (e.n_distinct IS NOT NULL OR e.dependencies IS NOT NULL OR e.most_common_vals IS NOT NULL)) AS has_data, \
    pg_catalog.pg_get_statisticsobjdef(s.oid) AS definition \
    FROM pg_catalog.pg_statistic_ext s JOIN pg_catalog.pg_namespace n ON n.oid = s.stxnamespace JOIN pg_catalog.pg_class t ON t.oid = s.stxrelid JOIN pg_catalog.pg_namespace tn ON tn.oid = t.relnamespace \
    WHERE n.nspname = $1 AND ($2 = '' OR s.stxname = $2) AND ($3 = '' OR t.relname = $3) ORDER BY 1";

async fn read_statistics(
    call: &Call,
    schema: &str,
    name: &str,
    table: &str,
) -> Result<Vec<JsonObject>> {
    read_objects(
        call,
        LIST_SQL,
        &[&schema.to_owned(), &name.to_owned(), &table.to_owned()],
    )
    .await
}

fn statistics_call(call: &Call, arguments: Value, reason: &str) -> Option<TypedCall> {
    next_call(call, tool_specs::PG_STATISTICS.name, arguments, reason)
}

fn field_probe(
    schema: &str,
    name: &str,
    column_sql: &str,
    expected: Option<&str>,
    detail: String,
) -> Probe {
    Probe {
        sql: format!(
            "SELECT ({column_sql})::text FROM pg_catalog.pg_statistic_ext s JOIN pg_catalog.pg_namespace n ON n.oid = s.stxnamespace WHERE n.nspname = {} AND s.stxname = {}",
            quote_literal(schema),
            quote_literal(name)
        ),
        expected: expected.map(str::to_owned),
        detail,
    }
}

fn exists_probe(schema: &str, name: &str) -> Probe {
    field_probe(
        schema,
        name,
        "s.stxname",
        Some(name),
        format!("pg_statistic_ext lists `{schema}.{name}`"),
    )
}

fn create_sql(
    args: &StatisticsArgs,
    name: Option<&QualifiedName>,
    table: &QualifiedName,
) -> Result<String> {
    let mut terms: Vec<String> = Vec::new();
    for column in &args.columns {
        validate_identifier("columns", column)?;
        terms.push(quote_identifier(column));
    }
    for text in &args.expressions {
        terms.push(format!("({})", expression("expressions", text)?));
    }
    if terms.len() < 2 && args.expressions.is_empty() {
        return Err(Error::ArgumentInvalid {
            argument: "columns".to_owned(),
            detail: "create needs two or more columns or expressions, or one expression".to_owned(),
        });
    }
    let kinds: Vec<String> = args
        .kinds
        .iter()
        .map(|kind| kind.trim().to_ascii_lowercase())
        .collect();
    if let Some(wrong) = kinds.iter().find(|kind| !KINDS.contains(&kind.as_str())) {
        return Err(Error::ArgumentInvalid {
            argument: "kinds".to_owned(),
            detail: format!("`{wrong}` is not one of {}", KINDS.join(", ")),
        });
    }
    if terms.len() == 1 && !kinds.is_empty() {
        return Err(Error::ArgumentInvalid {
            argument: "kinds".to_owned(),
            detail: "PostgreSQL takes no kinds for a single expression".to_owned(),
        });
    }
    Ok(format!(
        "CREATE STATISTICS{}{}{} ON {} FROM {}",
        if_not_exists_clause(args.if_not_exists && name.is_some()),
        name.map_or_else(String::new, |name| format!(" {}", name.sql())),
        if kinds.is_empty() {
            String::new()
        } else {
            format!(" ({})", kinds.join(", "))
        },
        terms.join(", "),
        table.sql()
    ))
}

async fn create(call: &Call, args: &StatisticsArgs, run: RunOptions<'_>) -> Outcome {
    let mut missing = Missing::new();
    missing.need("table", !args.table.trim().is_empty());
    missing.finish("create")?;
    let table = scoped_name(call, "table", &args.table)?;
    let name = if args.name.trim().is_empty() {
        needs_version(call, "name", "statistics without a name", 16)?;
        None
    } else {
        Some(scoped_name(call, "name", &args.name)?)
    };
    let sql = create_sql(args, name.as_ref(), &table)?;
    let before = read_statistics(call, &table.schema, "", &table.name).await?;
    let was_there = name
        .as_ref()
        .is_some_and(|name| before.iter().any(|row| field(row, "name") == name.name));
    let role = change::connected_role(call).await;
    let required_privilege = RequiredPrivilege {
        needed: format!("ownership of the table `{}`", table.display()),
        statement: format!(
            "ALTER TABLE {} OWNER TO {}",
            table.sql(),
            quote_identifier(&role)
        ),
    };
    let statements = vec![Statement::new(sql, &["CreateStatsStmt"])];
    let (reply, shown) = change::apply(call, run, statements, &required_privilege).await?;
    let made = match name {
        Some(name) => name,
        None => {
            let found = change::fetch_text(
                call,
                &format!(
                    "SELECT stxname::text FROM pg_catalog.pg_statistic_ext WHERE stxrelid = {}::pg_catalog.regclass ORDER BY oid DESC LIMIT 1",
                    quote_literal(&table.sql())
                ),
                run.transaction,
            )
            .await?;
            QualifiedName {
                schema: table.schema.clone(),
                name: found.unwrap_or_default(),
            }
        }
    };
    let report = Report {
        operation: "create",
        changed: if was_there {
            format!(
                "the statistics `{}` were there already, so nothing changed",
                made.display()
            )
        } else {
            format!(
                "created the statistics `{}` on `{}`",
                made.display(),
                table.display()
            )
        },
        check: exists_probe(&made.schema, &made.name),
        undo: if was_there {
            no_undo("nothing changed, so there is nothing to undo")
        } else {
            undo_with(
                statistics_call(
                    call,
                    json!({"operation": "drop", "name": made.sql()}),
                    "removes the new statistics",
                ),
                "drop them again",
            )
        },
        next_calls: vec![next_call(
            call,
            tool_specs::PG_ANALYZE.name,
            json!({"tables": [table.sql()]}),
            "fill them; the planner uses them from then on",
        )],
        notes: vec!["they hold no data until ANALYZE runs on the table".to_owned()],
        details: JsonObject::from_iter([("name".to_owned(), json!(made.display()))]),
    };
    change::report_change(call, Ok(reply), run.transaction, shown, report).await
}

pub fn statistics(call: Call, args: StatisticsArgs) -> BoxFuture<'static, Outcome> {
    Box::pin(async move {
        let default = call.settings().schema.value.clone();
        if args.operation == StatisticsOperation::List {
            let table = if args.table.trim().is_empty() {
                String::new()
            } else {
                scoped_name(&call, "table", &args.table)?.name
            };
            let rows = read_statistics(&call, &default, args.name.trim(), &table).await?;
            return list_answer("extended statistics", rows, Vec::new());
        }
        let run = RunOptions {
            tool: tool_specs::PG_STATISTICS.name,
            dry_run: args.dry_run,
            confirm: args.confirm,
            transaction: &args.transaction,
            timeout: None,
        };
        if args.operation == StatisticsOperation::Create {
            return create(&call, &args, run).await;
        }
        let name = scoped_name(&call, "name", &args.name)?;
        let row = read_statistics(&call, &name.schema, &name.name, "")
            .await?
            .into_iter()
            .next();
        let row = match row {
            Some(row) => row,
            None if args.if_exists || !args.transaction.trim().is_empty() => JsonObject::new(),
            None => {
                return Err(missing_object("name", "statistics object", &name.display()).into());
            }
        };
        let role = change::connected_role(&call).await;
        let mut required_privilege = RequiredPrivilege {
            needed: format!("ownership of the statistics `{}`", name.display()),
            statement: format!(
                "ALTER STATISTICS {} OWNER TO {}",
                name.sql(),
                quote_identifier(&role)
            ),
        };
        let head = format!("ALTER STATISTICS {} ", name.sql());
        let sql_name = name.sql();
        let (operation, changed, statement, check, undo) = match args.operation {
            StatisticsOperation::SetTarget => {
                let target = parse_integer("target", &args.target)?
                    .ok_or_else(|| Error::ArgumentInvalid {
                        argument: "target".to_owned(),
                        detail: "set_target needs a number from 0 to 10000, or -1".to_owned(),
                    })?
                    .clamp(-1, 10_000);
                let old_target = row.get("target").and_then(Value::as_i64).unwrap_or(-1);
                (
                    "set_target",
                    format!(
                        "set the statistics target of `{}` to {target}",
                        name.display()
                    ),
                    Statement::new(
                        format!("{head}SET STATISTICS {target}"),
                        &["AlterStatsStmt"],
                    ),
                    field_probe(
                        &name.schema,
                        &name.name,
                        "coalesce(s.stxstattarget, -1)",
                        Some(&target.to_string()),
                        "pg_statistic_ext shows the new target".to_owned(),
                    ),
                    undo_with(
                        statistics_call(
                            &call,
                            json!({"operation": "set_target", "name": sql_name, "target": old_target.to_string()}),
                            "sets the old target again",
                        ),
                        "set the old target again",
                    ),
                )
            }
            StatisticsOperation::Rename => {
                let new_name = args.new_name.trim();
                validate_identifier("new_name", new_name)?;
                let moved = QualifiedName {
                    schema: name.schema.clone(),
                    name: new_name.to_owned(),
                };
                (
                    "rename",
                    format!(
                        "renamed the statistics `{}` to `{new_name}`",
                        name.display()
                    ),
                    Statement::new(
                        format!("{head}RENAME TO {}", quote_identifier(new_name)),
                        &["RenameStmt"],
                    ),
                    exists_probe(&name.schema, new_name),
                    undo_with(
                        statistics_call(
                            &call,
                            json!({"operation": "rename", "name": moved.sql(), "new_name": name.name}),
                            "gives the old name back",
                        ),
                        "rename them back",
                    ),
                )
            }
            StatisticsOperation::SetOwner => {
                let owner = args.owner.trim();
                validate_identifier("owner", owner)?;
                if field(&row, "owner") == role {
                    required_privilege = membership_privilege(owner, &role);
                }
                (
                    "set_owner",
                    format!("gave the statistics `{}` to `{owner}`", name.display()),
                    Statement::new(
                        format!("{head}OWNER TO {}", quote_identifier(owner)),
                        &["AlterOwnerStmt"],
                    ),
                    field_probe(
                        &name.schema,
                        &name.name,
                        "pg_catalog.pg_get_userbyid(s.stxowner)",
                        Some(owner),
                        "pg_statistic_ext shows the new owner".to_owned(),
                    ),
                    undo_with(
                        statistics_call(
                            &call,
                            json!({"operation": "set_owner", "name": sql_name, "owner": field(&row, "owner")}),
                            "gives them back to the old owner",
                        ),
                        "give them back to the old owner",
                    ),
                )
            }
            StatisticsOperation::SetSchema => {
                let schema = args.new_schema.trim();
                validate_identifier("new_schema", schema)?;
                let moved = scoped_name(
                    &call,
                    "new_schema",
                    &format!(
                        "{}.{}",
                        quote_identifier(schema),
                        quote_identifier(&name.name)
                    ),
                )?;
                (
                    "set_schema",
                    format!(
                        "moved the statistics `{}` to the schema `{schema}`",
                        name.display()
                    ),
                    Statement::new(
                        format!("{head}SET SCHEMA {}", quote_identifier(schema)),
                        &["AlterObjectSchemaStmt"],
                    ),
                    exists_probe(schema, &name.name),
                    undo_with(
                        statistics_call(
                            &call,
                            json!({"operation": "set_schema", "name": moved.sql(), "new_schema": name.schema}),
                            "moves them back",
                        ),
                        "move them back",
                    ),
                )
            }
            _ => (
                "drop",
                if row.is_empty() {
                    format!(
                        "there were no statistics `{}`, so nothing changed",
                        name.display()
                    )
                } else {
                    format!("dropped the statistics `{}`", name.display())
                },
                Statement::new(
                    format!(
                        "DROP STATISTICS{} {sql_name}{}",
                        if_exists_clause(args.if_exists),
                        cascade_suffix(args.cascade)
                    ),
                    &["DropStmt"],
                ),
                field_probe(
                    &name.schema,
                    &name.name,
                    "s.stxname",
                    None,
                    format!("pg_statistic_ext no longer lists `{}`", name.display()),
                ),
                if row.is_empty() {
                    no_undo("nothing changed, so there is nothing to undo")
                } else {
                    let kinds = if row
                        .get("expressions")
                        .and_then(Value::as_array)
                        .is_some_and(|items| items.len() == 1)
                        && row
                            .get("columns")
                            .and_then(Value::as_array)
                            .is_none_or(Vec::is_empty)
                    {
                        json!([])
                    } else {
                        row.get("kinds")
                            .filter(|kinds| kinds.is_array())
                            .cloned()
                            .unwrap_or_else(|| json!([]))
                    };
                    undo_with(
                        statistics_call(
                            &call,
                            json!({
                                "operation": "create", "name": sql_name,
                                "table": format!("{}.{}", quote_identifier(field(&row, "table_schema")), quote_identifier(field(&row, "table"))),
                                "columns": row.get("columns"),
                                "expressions": row.get("expressions").filter(|items| items.is_array()).cloned().unwrap_or_else(|| json!([])),
                                "kinds": kinds
                            }),
                            "makes them again; pg_analyze fills them",
                        ),
                        "make them again and analyze the table",
                    )
                },
            ),
        };
        let report = Report {
            operation,
            changed,
            check,
            undo,
            next_calls: vec![statistics_call(
                &call,
                json!({"operation": "list"}),
                "see the extended statistics of the schema",
            )],
            notes: Vec::new(),
            details: JsonObject::new(),
        };
        change::run(&call, run, vec![statement], &required_privilege, report).await
    })
}

pub fn routes() -> Result<Vec<Route>> {
    Ok(vec![route::<StatisticsArgs, ListOrChange, _>(
        &tool_specs::PG_STATISTICS,
        DESCRIPTION,
        statistics,
    )?])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_create_takes_columns_expressions_and_kinds() {
        let table = QualifiedName {
            schema: "app".to_owned(),
            name: "places".to_owned(),
        };
        let name = QualifiedName {
            schema: "app".to_owned(),
            name: "city_zip".to_owned(),
        };
        let render = |fields: Value, name: Option<&QualifiedName>| {
            create_sql(&serde_json::from_value(fields).unwrap(), name, &table)
        };
        assert_eq!(
            render(
                json!({"operation": "create", "columns": ["city", "zip"], "kinds": ["MCV"]}),
                Some(&name)
            )
            .unwrap(),
            "CREATE STATISTICS \"app\".\"city_zip\" (mcv) ON \"city\", \"zip\" FROM \"app\".\"places\""
        );
        assert_eq!(
            render(
                json!({"operation": "create", "expressions": ["lower(city)"]}),
                None
            )
            .unwrap(),
            "CREATE STATISTICS ON (lower(city)) FROM \"app\".\"places\""
        );
        for wrong in [
            json!({"operation": "create", "columns": ["city"]}),
            json!({"operation": "create", "columns": ["city", "zip"], "kinds": ["odd"]}),
            json!({"operation": "create", "expressions": ["lower(city)"], "kinds": ["mcv"]}),
        ] {
            assert!(render(wrong.clone(), Some(&name)).is_err(), "{wrong}");
        }
    }
}
