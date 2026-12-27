use std::path::Path;
use std::time::Duration;

use futures_util::future::BoxFuture;
use schemars::JsonSchema;
use serde::Deserialize;
use serde_json::{Value, json};

use super::approvals::APPROVALS_TABLE;
use super::change::{self, Change, ChangeOutput, Check, next_call, no_undo, undo_with};
use super::confirm::Verdict;
use super::ddl::scoped_name;
use super::host::{capture_program, connect_to, tail_error};
use super::write::DryRun;
use super::{AuditFacts, Call, Outcome, Route, ToolFailure, ToolOutput, new_database, route};
use crate::audit::Decision;
use crate::error::{Error, Result};
use crate::render::{quote_identifier, quote_literal, validate_identifier};
use crate::shape::UNTRUSTED_NOTICE;
use crate::tool_specs;

const DESCRIPTION: &str = "Copy tables, or a whole schema, from one database of this server into another, with pg_dump and pg_restore on the host. `database` and `schema` name the source, to_database the target, which is made when it is missing. tables limits the copy; data_only and schema_only copy one half, and schema_only prepares a database for a subscription. The copy lands in one transaction, so a failure leaves the target as it was. A table that is there already stops the copy; clean: true drops and copies it, and needs confirm. The answer compares the row counts of both sides. The temporary file is private and deleted at the end.";
const COUNTED_ROWS_CAP: f64 = 5_000_000.0;

const fn default_timeout() -> u64 {
    3_600
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct CopyObjectsArgs {
    #[schemars(
        description = "The database that receives the copy; it is made when it is missing."
    )]
    pub to_database: String,
    #[serde(default)]
    #[schemars(description = "Tables of the schema to copy; empty copies the whole schema.")]
    pub tables: Vec<String>,
    #[serde(default)]
    pub data_only: bool,
    #[serde(default)]
    #[schemars(description = "Copy the definitions without the rows.")]
    pub schema_only: bool,
    #[serde(default)]
    #[schemars(
        description = "Drop the objects in the target first and copy them again; destructive."
    )]
    pub clean: bool,
    #[serde(default)]
    pub no_owner: bool,
    #[serde(default)]
    pub no_privileges: bool,
    #[serde(default = "default_timeout")]
    #[schemars(description = "Seconds before a program is killed (default 3600).")]
    pub timeout_seconds: u64,
    #[serde(default)]
    pub dry_run: bool,
    #[serde(default)]
    pub confirm: bool,
}

struct Plan {
    source: String,
    target: String,
    schema: String,
    tables: Vec<String>,
    timeout: Duration,
}

impl Plan {
    fn dump_arguments(&self, args: &CopyObjectsArgs, file: &Path) -> Vec<String> {
        let schema = quote_identifier(&self.schema);
        let mut arguments = vec![
            connect_to(&self.source),
            "--format=custom".to_owned(),
            "--no-password".to_owned(),
            format!(
                "--exclude-table={schema}.{}",
                quote_identifier(APPROVALS_TABLE)
            ),
            format!("--file={}", file.display()),
        ];
        if self.tables.is_empty() {
            arguments.push(format!("--schema={schema}"));
        }
        for table in &self.tables {
            arguments.push(format!("--table={schema}.{}", quote_identifier(table)));
        }
        for (flag_name, is_set) in [
            ("--data-only", args.data_only),
            ("--schema-only", args.schema_only),
            ("--no-owner", args.no_owner),
            ("--no-privileges", args.no_privileges),
        ] {
            if is_set {
                arguments.push(flag_name.to_owned());
            }
        }
        arguments
    }

    fn restore_arguments(&self, args: &CopyObjectsArgs, file: &Path) -> Vec<String> {
        let mut arguments = vec![
            connect_to(&self.target),
            format!("--schema={}", self.schema),
            "--no-password".to_owned(),
            "--single-transaction".to_owned(),
        ];
        for (flag_name, is_set) in [
            ("--clean", args.clean),
            ("--if-exists", args.clean),
            ("--no-owner", args.no_owner),
            ("--no-privileges", args.no_privileges),
        ] {
            if is_set {
                arguments.push(flag_name.to_owned());
            }
        }
        arguments.push("--".to_owned());
        arguments.push(file.display().to_string());
        arguments
    }

    fn description(&self) -> String {
        if self.tables.is_empty() {
            format!("the schema `{}`", self.schema)
        } else {
            format!(
                "the table(s) {} of the schema `{}`",
                self.tables.join(", "),
                self.schema
            )
        }
    }
}

fn plan(call: &Call, args: &CopyObjectsArgs) -> Result<Plan> {
    let target = args.to_database.trim();
    validate_identifier("to_database", target)?;
    let source = call.settings().database.value.clone();
    if target == source {
        return Err(Error::ArgumentInvalid {
            argument: "to_database".to_owned(),
            detail: format!(
                "`{target}` is the source as well; inside one database, pg_table with like and pg_run_write with INSERT ... SELECT copy a table"
            ),
        });
    }
    if args.data_only && args.schema_only {
        return Err(Error::ArgumentInvalid {
            argument: "data_only".to_owned(),
            detail: "data_only and schema_only cannot both be set".to_owned(),
        });
    }
    let mut schema = call.settings().schema.value.clone();
    let mut tables = Vec::new();
    for table in &args.tables {
        let named = scoped_name(call, "tables", table)?;
        if named.name == APPROVALS_TABLE {
            return Err(super::approvals::refused_change(call.settings().mode.value));
        }
        if !tables.is_empty() && named.schema != schema {
            return Err(Error::ArgumentInvalid {
                argument: "tables".to_owned(),
                detail: "one call copies the tables of one schema; send a call per schema"
                    .to_owned(),
            });
        }
        schema = named.schema;
        tables.push(named.name);
    }
    Ok(Plan {
        source,
        target: target.to_owned(),
        schema,
        tables,
        timeout: Duration::from_secs(args.timeout_seconds.clamp(1, 86_400)),
    })
}

fn audit_facts(plan: &Plan, decision: Decision) -> AuditFacts {
    AuditFacts {
        operation: Some("copy_objects".to_owned()),
        statement_class: Some("host".to_owned()),
        statement: Some(format!(
            "copy {} from {} to {}",
            plan.description(),
            plan.source,
            plan.target
        )),
        decision: Some(decision),
        ..AuditFacts::default()
    }
}

async fn list_matching_tables(target_call: &Call, plan: &Plan) -> Result<Vec<String>> {
    let mut existing_tables = new_database::plain_tables(target_call, &plan.schema).await?;
    if !plan.tables.is_empty() {
        existing_tables.retain(|table| plan.tables.contains(table));
    }
    Ok(existing_tables)
}

async fn compare(call: &Call, plan: &Plan, args: &CopyObjectsArgs) -> Result<(Check, Value)> {
    let target_call = new_database::call_in_database(call, &plan.target).await?;
    let mut source_tables = list_matching_tables(call, plan).await?;
    source_tables.retain(|table| table != APPROVALS_TABLE);
    let copied = list_matching_tables(&target_call, plan).await?;
    let missing_tables: Vec<&String> = source_tables
        .iter()
        .filter(|table| !copied.contains(table))
        .collect();
    if !missing_tables.is_empty() && !args.data_only {
        return Ok((
            Check {
                has_passed: false,
                detail: format!(
                    "missing in `{}`: {}",
                    plan.target,
                    missing_tables
                        .iter()
                        .map(|table| table.as_str())
                        .collect::<Vec<_>>()
                        .join(", ")
                ),
            },
            Value::Null,
        ));
    }
    let estimate = change::fetch_text(
        call,
        &format!(
            "SELECT coalesce(sum(greatest(c.reltuples, 0)), 0)::text FROM pg_catalog.pg_class c JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace WHERE n.nspname = {} AND c.relkind = 'r'",
            quote_literal(&plan.schema)
        ),
        "",
    )
    .await?
    .and_then(|text| text.parse::<f64>().ok())
    .unwrap_or_default();
    if args.schema_only || estimate > COUNTED_ROWS_CAP {
        return Ok((
            Check {
                has_passed: true,
                detail: format!(
                    "`{}` holds the same {} table(s){}",
                    plan.target,
                    source_tables.len(),
                    if args.schema_only {
                        ", without rows as asked"
                    } else {
                        "; the rows were not counted, because there are millions of them"
                    }
                ),
            },
            json!(copied),
        ));
    }
    let source_rows = new_database::count_table_rows(call, &plan.schema, &source_tables).await?;
    let target_rows =
        new_database::count_table_rows(&target_call, &plan.schema, &source_tables).await?;
    let different_tables: Vec<&String> = source_tables
        .iter()
        .filter(|table| source_rows.get(*table) != target_rows.get(*table))
        .collect();
    let check = if different_tables.is_empty() {
        Check {
            has_passed: true,
            detail: format!(
                "the row counts of {} table(s) are the same in both databases",
                source_tables.len()
            ),
        }
    } else {
        Check {
            has_passed: false,
            detail: format!(
                "the row counts differ for {}; rows that changed during the copy do that too",
                different_tables
                    .iter()
                    .map(|table| table.as_str())
                    .collect::<Vec<_>>()
                    .join(", ")
            ),
        }
    };
    Ok((check, json!(target_rows)))
}

fn with_the_way_to_an_extension(plan: &Plan, failure: ToolFailure) -> ToolFailure {
    let steps = format!(
        "make the database `{target}` with pg_database when it is not there, add the extension with pg_extension and `database`: `{target}`, and send the same pg_copy_objects call again.",
        target = plan.target
    );
    match new_database::missing_extension_note(&failure.error().to_string(), &steps) {
        Some(note) => failure.with_note(note),
        None => failure,
    }
}

async fn move_rows(
    call: &Call,
    plan: &Plan,
    args: &CopyObjectsArgs,
) -> std::result::Result<(), ToolFailure> {
    let data_dir = &call.settings().paths.data_dir;
    let unwritable = |source| Error::ConfigUnwritable {
        path: data_dir.clone(),
        source,
    };
    crate::config::profile::create_private_directory(data_dir).map_err(unwritable)?;
    let folder = tempfile::Builder::new()
        .prefix(super::leftover_files::COPY_PREFIX)
        .tempdir_in(data_dir)
        .map_err(unwritable)?;
    let _in_use = super::leftover_files::mark_in_use(folder.path());
    let file = folder.path().join("copy.dump");
    for (program, arguments) in [
        ("pg_dump", plan.dump_arguments(args, &file)),
        ("pg_restore", plan.restore_arguments(args, &file)),
    ] {
        let captured = capture_program(call, program, &arguments, plan.timeout).await?;
        if captured.exit_code != Some(0) {
            let failure = ToolFailure::from(tail_error(program, &captured));
            if program == "pg_dump" {
                return Err(super::missing_privileges::with_missing_privilege(call, failure).await);
            }
            return Err(
                match new_database::call_in_database(call, &plan.target).await {
                    Ok(target_call) => {
                        super::missing_privileges::with_missing_privilege(
                            &target_call,
                            with_the_way_to_an_extension(plan, failure),
                        )
                        .await
                    }
                    Err(_) => with_the_way_to_an_extension(plan, failure),
                },
            );
        }
    }
    Ok(())
}

async fn drop_empty_schema(target_call: &Call, schema: &str) -> Result<(), Error> {
    let sql = format!("DROP SCHEMA {}", quote_identifier(schema));
    crate::engine::outside_the_call(target_call.engine().run_write(
        &sql,
        target_call.caps(1),
        &target_call.principal,
        None,
        false,
    ))
    .await
    .map(drop)
}

async fn copy_into_target(
    call: &Call,
    plan: &Plan,
    args: &CopyObjectsArgs,
    decision: Decision,
) -> std::result::Result<bool, ToolFailure> {
    let target_call = new_database::call_in_database(call, &plan.target).await?;
    let has_new_schema = new_database::create_missing_schema(&target_call, &plan.schema).await?;
    let filled = copy_into_schema(call, &target_call, plan, args, decision).await;
    let Err(failure) = filled else {
        return Ok(has_new_schema);
    };
    if !has_new_schema {
        return Err(failure);
    }
    Err(match drop_empty_schema(&target_call, &plan.schema).await {
        Ok(()) => failure,
        Err(error) => failure.with_changes_left().with_note(format!(
            "The schema `{}` that this call made in `{}` is still there, because it could not be dropped ({error}). Look what it holds, and drop it with pg_schema.",
            plan.schema, plan.target
        )),
    })
}

async fn copy_into_schema(
    call: &Call,
    target_call: &Call,
    plan: &Plan,
    args: &CopyObjectsArgs,
    decision: Decision,
) -> std::result::Result<(), ToolFailure> {
    let existing_tables = list_matching_tables(target_call, plan).await?;
    if !existing_tables.is_empty() && !args.clean && !args.data_only {
        return Err(ToolFailure::from(Error::ArgumentInvalid {
            argument: "to_database".to_owned(),
            detail: format!(
                "`{}` holds {} already in the schema `{}`; send clean: true to drop and copy them again, data_only: true to add the rows, or name other tables",
                plan.target,
                existing_tables.join(", "),
                plan.schema
            ),
        })
        .with_facts(audit_facts(plan, Decision::Allowed)));
    }
    move_rows(call, plan, args)
        .await
        .map_err(|failure| failure.with_facts(audit_facts(plan, decision)))
}

async fn execute(call: &Call, plan: &Plan, args: &CopyObjectsArgs, decision: Decision) -> Outcome {
    let is_new = !new_database::exists(call, &plan.target).await?;
    let mut statements = Vec::new();
    if is_new {
        let sql = new_database::create_like_sql(call, &plan.source, &plan.target)
            .await?
            .sql;
        new_database::create(call, &sql).await?;
        statements.push(sql);
    }
    let has_new_schema = match copy_into_target(call, plan, args, decision).await {
        Ok(has_new_schema) => has_new_schema,
        Err(failure) if is_new => {
            return Err(new_database::drop_after_failure(call, &plan.target, failure).await);
        }
        Err(failure) => return Err(failure),
    };
    let (check, rows) = compare(call, plan, args).await.unwrap_or_else(|error| {
        (
            Check {
                has_passed: false,
                detail: format!(
                    "the copy ended without an error, and the check could not run: {error}"
                ),
            },
            Value::Null,
        )
    });
    let undo = if is_new {
        undo_with(
            next_call(
                call,
                tool_specs::PG_DATABASE.name,
                json!({"operation": "drop", "name": plan.target}),
                "removes the database that was made for the copy",
            ),
            "drop the new database",
        )
    } else if has_new_schema {
        undo_with(
            next_call(
                call,
                tool_specs::PG_SCHEMA.name,
                json!({"operation": "drop", "name": plan.schema, "database": plan.target, "cascade": true}),
                "removes the schema that was made for the copy",
            ),
            "drop the copied schema in the target",
        )
    } else if let ([table], false, false) = (plan.tables.as_slice(), args.clean, args.data_only) {
        undo_with(
            next_call(
                call,
                tool_specs::PG_TABLE.name,
                json!({"operation": "drop", "name": table, "database": plan.target, "schema": plan.schema}),
                "drops the copied table in the target",
            ),
            "drop the copied table in the target",
        )
    } else {
        no_undo(if args.clean {
            "nothing brings back what stood in the target before; the copied tables can be dropped there with pg_table"
        } else {
            "no single call takes the copy back; drop the tables in the target with pg_table, or delete the rows"
        })
    };
    let mut notes = super::masking::file_notes(call)
        .into_iter()
        .map(|_| "masking rules are set; the copy holds the real values, and the rules cover the same columns there".to_owned())
        .collect::<Vec<_>>();
    if is_new {
        notes.push(format!(
            "made the database `{}` with the encoding and the locale of `{}`",
            plan.target, plan.source
        ));
    }
    let mut change = Change {
        operation: "copy".to_owned(),
        changed: format!(
            "copied {} from `{}` to `{}`",
            plan.description(),
            plan.source,
            plan.target
        ),
        statements,
        check,
        undo,
        next_calls: vec![
            next_call(
                call,
                tool_specs::PG_LIST_OBJECTS.name,
                json!({"database": plan.target, "schema": plan.schema}),
                "see the copy",
            ),
            next_call(
                call,
                tool_specs::PG_ANALYZE.name,
                json!({"database": plan.target, "schema": plan.schema}),
                "give the planner statistics for the copied tables",
            ),
        ]
        .into_iter()
        .flatten()
        .collect(),
        notes,
        details: serde_json::Map::new(),
        notice: UNTRUSTED_NOTICE,
    };
    if !rows.is_null() {
        change.details.insert("copied".to_owned(), rows);
    }
    let text = change.render();
    Ok(ToolOutput::structured(&change, text)?
        .with_facts(audit_facts(plan, decision))
        .into())
}

pub fn copy_objects(call: Call, args: CopyObjectsArgs) -> BoxFuture<'static, Outcome> {
    Box::pin(async move {
        let plan = plan(&call, &args)?;
        let shown_file = Path::new("PRIVATE_TEMPORARY_FILE");
        let command = format!(
            "pg_dump {}\npg_restore {}",
            plan.dump_arguments(&args, shown_file).join(" "),
            plan.restore_arguments(&args, shown_file).join(" ")
        );
        let reason = args.clean.then(|| {
            format!(
                "clean drops {} in the database `{}` before it is copied again",
                plan.description(),
                plan.target
            )
        });
        let classification = super::host::synthetic_classification(
            tool_specs::PG_COPY_OBJECTS.name,
            &command,
            reason,
        );
        if args.dry_run {
            let dry_run = DryRun {
                dry_run: true,
                sql: command.clone(),
                kind: classification.kind.clone(),
                class: "host".to_owned(),
                destructive_reason: classification.destructive_reason.clone(),
                cascade_targets: Vec::new(),
                fingerprint: classification.fingerprint.clone(),
                notice: UNTRUSTED_NOTICE,
            };
            let text = format!("dry run: nothing was copied\n{command}\n");
            return Ok(ToolOutput::structured(&dry_run, text)?
                .with_facts(audit_facts(&plan, Decision::DryRun))
                .into());
        }
        let decision = match call.context.gate.check(
            &call,
            tool_specs::PG_COPY_OBJECTS.name,
            &classification,
            args.confirm,
            true,
        )? {
            Verdict::Proceed(decision) => decision,
            Verdict::Ask(result) => return Ok(super::Reply::InputRequired(*result)),
        };
        execute(&call, &plan, &args, decision).await
    })
}

pub fn routes() -> Result<Vec<Route>> {
    Ok(vec![route::<CopyObjectsArgs, ChangeOutput, _>(
        &tool_specs::PG_COPY_OBJECTS,
        DESCRIPTION,
        copy_objects,
    )?])
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_plan() -> Plan {
        Plan {
            source: "a".to_owned(),
            target: "b".to_owned(),
            schema: "App".to_owned(),
            tables: vec!["orders".to_owned()],
            timeout: Duration::from_secs(1),
        }
    }

    #[test]
    fn a_copy_that_lacks_an_extension_names_the_way_to_it() {
        let told = |status: &str| {
            with_the_way_to_an_extension(
                &sample_plan(),
                ToolFailure::from(Error::SubprocessFailed {
                    program: "pg_restore".to_owned(),
                    status: status.to_owned(),
                }),
            )
            .remedy()
        };
        let told_of_a_type = told("code 1: ERROR:  type \"public.citext\" does not exist");
        assert!(
            told_of_a_type.contains("pg_extension and `database`: `b`"),
            "{told_of_a_type}"
        );
        let told_of_a_role = told("code 1: ERROR:  role \"ann\" does not exist");
        assert!(!told_of_a_role.contains("pg_extension"), "{told_of_a_role}");
    }

    #[test]
    fn the_programs_leave_the_approvals_out_and_land_in_one_transaction() {
        let args: CopyObjectsArgs =
            serde_json::from_value(json!({"to_database": "b", "clean": true})).unwrap();
        let plan = sample_plan();
        let file = Path::new("/x/copy.dump");
        let dump = plan.dump_arguments(&args, file);
        assert!(dump.contains(&"--exclude-table=\"App\".\"ownpg_approvals\"".to_owned()));
        assert!(dump.contains(&"--table=\"App\".\"orders\"".to_owned()));
        let restore = plan.restore_arguments(&args, file);
        for wanted in [
            "--schema=App",
            "--single-transaction",
            "--clean",
            "--if-exists",
        ] {
            assert!(restore.contains(&wanted.to_owned()), "{wanted}");
        }
    }
}
