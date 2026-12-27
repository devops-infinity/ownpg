use super::super::ddl::table::{
    ColumnArgs, ColumnOperation, ConstraintArgs, ConstraintKind, ConstraintOperation, TableArgs,
    TableOperation,
};
use super::*;
use crate::render::{quote_identifier, split_name};

const TABLE: &str = tool_specs::PG_TABLE.name;
const COLUMN: &str = tool_specs::PG_COLUMN.name;
const CONSTRAINT: &str = tool_specs::PG_CONSTRAINT.name;

fn partition_name(name: &QualifiedName, text: &str) -> QualifiedName {
    let (schema, bare) = split_name(text, &name.schema);
    QualifiedName { schema, name: bare }
}

pub(crate) async fn table_before(
    call: &Call,
    name: &QualifiedName,
    args: &TableArgs,
) -> JsonObject {
    let partition_oid = relation_oid_sql(&partition_name(name, &args.partition));
    read_state(
        call,
        &format!(
            "SELECT pg_catalog.jsonb_build_object('owner', pg_catalog.pg_get_userbyid(c.relowner), 'persistence', c.relpersistence, \
             'bound', (SELECT pg_catalog.pg_get_expr(p.relpartbound, p.oid) FROM pg_catalog.pg_class p WHERE p.oid = {partition_oid}), \
             'is_detach_pending', (SELECT i.inhdetachpending FROM pg_catalog.pg_inherits i WHERE i.inhrelid = {partition_oid} AND i.inhparent = c.oid))::text \
             FROM pg_catalog.pg_class c WHERE c.oid = {}",
            relation_oid_sql(name)
        ),
        &args.transaction,
        args.dry_run,
    )
    .await
}

async fn pending_partitions(call: &Call, table: &QualifiedName) -> Vec<QualifiedName> {
    let sql = format!(
        "SELECT n.nspname::text, c.relname::text FROM pg_catalog.pg_inherits i JOIN pg_catalog.pg_class c ON c.oid = i.inhrelid \
         JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace WHERE i.inhparent = {} AND i.inhdetachpending ORDER BY 1, 2",
        relation_oid_sql(table)
    );
    let rows = crate::engine::outside_the_call(call.engine().catalog_rows(&sql, &[])).await;
    rows.inspect_err(|error| tracing::warn!(%error, "a pending detach could not be looked up"))
        .unwrap_or_default()
        .iter()
        .filter_map(|row| {
            Some(QualifiedName {
                schema: crate::tools::catalog::read_column(row, 0).ok()?,
                name: crate::tools::catalog::read_column(row, 1).ok()?,
            })
        })
        .collect()
}

pub(super) fn pending_detach_note(table: &str, partition: &str, is_by_this_call: bool) -> String {
    let what = if is_by_this_call {
        "The detach is half done"
    } else {
        "An earlier concurrent detach is still half done"
    };
    format!(
        "{what}: queries on `{table}` do not show the rows of `{partition}` any more, and PostgreSQL refuses the next attach or detach on `{table}` until the second half ran. Send finish_detach for `{partition}`; it waits for the transactions that still use the table, which pg_activity shows."
    )
}

pub(crate) async fn with_a_pending_detach(
    call: &Call,
    failure: ToolFailure,
    name: &QualifiedName,
    args: &TableArgs,
    before: &JsonObject,
) -> ToolFailure {
    let is_about_partitions = matches!(
        args.operation,
        TableOperation::AttachPartition
            | TableOperation::DetachPartition
            | TableOperation::FinishDetach
    );
    if args.dry_run || !is_about_partitions {
        return failure;
    }
    let pending = pending_partitions(call, name).await;
    if pending.is_empty() {
        return failure;
    }
    let named = partition_name(name, &args.partition);
    let is_by_this_call = |partition: &QualifiedName| {
        args.operation == TableOperation::DetachPartition
            && args.concurrently
            && *partition == named
            && !is_on(before, "is_detach_pending")
    };
    let has_changed = pending.iter().any(is_by_this_call);
    let calls = pending.iter().map(|partition| {
        call_with(
            call,
            TABLE,
            json!({"operation": "finish_detach", "name": quoted_name(name), "partition": quoted_name(partition), "timeout_seconds": 3600}),
            "ends the half-done detach, with an hour to wait for older transactions",
        )
    });
    let calls = super::super::change::as_values(calls);
    let failure = if has_changed {
        failure.with_changes_left()
    } else {
        failure
    };
    pending
        .iter()
        .fold(failure, |failure, partition| {
            failure.with_note(pending_detach_note(
                &name.display(),
                &partition.display(),
                is_by_this_call(partition),
            ))
        })
        .with_next_calls(calls)
}

pub(crate) fn table(
    call: &Call,
    name: &QualifiedName,
    args: &TableArgs,
    before: &JsonObject,
) -> AddedReport {
    let shown = format!("{}.{}", name.schema, name.name);
    let tool_call = |fields: Value, reason: &str| call_with(call, TABLE, fields, reason);
    let was_there = !before.is_empty();
    match args.operation {
        TableOperation::Create if args.temporary => AddedReport::new(
            format!("made the temporary table `{}`", name.name),
            probe(
                format!(
                    "SELECT (pg_catalog.to_regclass({}) IS NOT NULL)::text",
                    quote_literal(&format!("pg_temp.{}", quote_identifier(&name.name)))
                ),
                Some("true"),
                "the session sees the temporary table",
            ),
            no_undo("a temporary table goes away with its session"),
        ),
        TableOperation::Create if was_there => unchanged_report(
            &format!("the table `{shown}` was there already"),
            relation_probe(name, true),
        )
        .next(describe_call(call, name)),
        TableOperation::Create => AddedReport::new(
            format!("made the table `{shown}`"),
            relation_probe(name, true),
            drop_undo(
                call,
                TABLE,
                json!({"operation": "drop", "name": quoted_name(name)}),
                "table",
            ),
        )
        .next(describe_call(call, name))
        .next(call_with(
            call,
            tool_specs::PG_INSERT.name,
            json!({"table": quoted_name(name), "rows": [{"COLUMN": "VALUE"}]}),
            "put the first rows in",
        )),
        TableOperation::Drop if !was_there => unchanged_report(
            &format!("there was no table `{shown}`"),
            relation_probe(name, false),
        ),
        TableOperation::Drop => AddedReport::new(
            format!("dropped the table `{shown}`"),
            relation_probe(name, false),
            no_undo(if args.transaction.trim().is_empty() {
                "its rows and its definition are gone; only a dump or a point in time before now holds them"
            } else {
                "pg_transaction rollback brings it back as long as the transaction is open"
            }),
        ),
        TableOperation::Rename => {
            let new = with_name(name, &args.new_name);
            renamed_report(
                call,
                TABLE,
                "table",
                &shown,
                &args.new_name,
                json!({"operation": "rename", "name": quoted_name(&new), "new_name": name.name}),
                relation_probe(&new, true),
            )
            .next(describe_call(call, &new))
        }
        TableOperation::Truncate => AddedReport::new(
            format!("removed every row of `{shown}`"),
            probe(
                format!(
                    "SELECT coalesce(sum(pg_catalog.pg_relation_size(t.relid)), 0)::text FROM pg_catalog.pg_partition_tree({}) t WHERE t.isleaf",
                    relation_oid_sql(name)
                ),
                Some("0"),
                "the table takes no room any more",
            ),
            no_undo("the rows are gone; only a dump or a point in time before now holds them"),
        ),
        TableOperation::SetLogged | TableOperation::SetUnlogged => {
            let is_logged = args.operation == TableOperation::SetLogged;
            let (letter, undo_fields) = if is_logged {
                ("p", "set_unlogged")
            } else {
                ("u", "set_logged")
            };
            let check = probe(
                format!(
                    "SELECT relpersistence::text FROM pg_catalog.pg_class WHERE oid = {}",
                    relation_oid_sql(name)
                ),
                Some(letter),
                "pg_class shows the new persistence",
            );
            if field(before, "persistence") == letter {
                return unchanged_report(&format!("`{shown}` was so already"), check);
            }
            let added_report = AddedReport::new(
                format!(
                    "made `{shown}` {}",
                    if is_logged { "logged" } else { "unlogged" }
                ),
                check,
                undo_with(
                    tool_call(
                        json!({"operation": undo_fields, "name": quoted_name(name)}),
                        "sets it back",
                    ),
                    "set it back",
                ),
            );
            if is_logged {
                added_report
            } else {
                added_report
                    .note("an unlogged table is empty after a crash and does not reach a standby")
            }
        }
        TableOperation::SetOwner => AddedReport::new(
            format!("`{shown}` belongs to `{}` now", args.owner),
            probe(
                format!(
                    "SELECT pg_catalog.pg_get_userbyid(relowner)::text FROM pg_catalog.pg_class WHERE oid = {}",
                    relation_oid_sql(name)
                ),
                Some(&args.owner),
                "pg_class shows the new owner",
            ),
            undo_with(
                tool_call(
                    json!({"operation": "set_owner", "name": quoted_name(name), "owner": field(before, "owner")}),
                    "hands it back to the old owner",
                ),
                "hand it back to the old owner",
            ),
        ),
        TableOperation::AttachPartition
        | TableOperation::DetachPartition
        | TableOperation::FinishDetach => {
            let is_attached = args.operation == TableOperation::AttachPartition;
            let partition = partition_name(name, &args.partition);
            let check = probe(
                format!(
                    "SELECT (EXISTS (SELECT 1 FROM pg_catalog.pg_inherits i WHERE i.inhrelid = {} AND i.inhparent = {}))::text",
                    relation_oid_sql(&partition),
                    relation_oid_sql(name)
                ),
                Some(if is_attached { "true" } else { "false" }),
                "pg_inherits shows the new state",
            );
            let undo_fields = if is_attached {
                json!({"operation": "detach_partition", "name": quoted_name(name), "partition": quoted_name(&partition)})
            } else {
                json!({"operation": "attach_partition", "name": quoted_name(name), "partition": quoted_name(&partition), "bound": field(before, "bound")})
            };
            let added_report = AddedReport::new(
                format!(
                    "{} the partition `{}` {} `{shown}`",
                    if is_attached { "attached" } else { "detached" },
                    partition.name,
                    if is_attached { "to" } else { "from" }
                ),
                check,
                undo_with(
                    tool_call(undo_fields, "puts it back"),
                    "put the partition back as it was",
                ),
            )
            .next(describe_call(call, name));
            if is_attached {
                added_report
            } else {
                added_report.note(format!(
                    "`{}` keeps its rows as a table of its own, and `{shown}` no longer shows them",
                    partition.name
                ))
            }
        }
    }
}

fn column_row(table: &QualifiedName, column: &str) -> String {
    format!(
        "FROM pg_catalog.pg_attribute a WHERE a.attrelid = {} AND a.attname = {} AND NOT a.attisdropped",
        relation_oid_sql(table),
        quote_literal(column)
    )
}

const COLUMN_STATE_SQL: &str = "pg_catalog.jsonb_build_object('type', pg_catalog.format_type(a.atttypid, a.atttypmod), 'not_null', a.attnotnull, \
     'identity', a.attidentity, 'generated', a.attgenerated, 'statistics', coalesce(a.attstattarget, -1), 'storage', a.attstorage, 'compression', a.attcompression, \
     'default', (SELECT pg_catalog.pg_get_expr(d.adbin, d.adrelid) FROM pg_catalog.pg_attrdef d WHERE d.adrelid = a.attrelid AND d.adnum = a.attnum))::text";

pub(crate) async fn column_before(
    call: &Call,
    table: &QualifiedName,
    args: &ColumnArgs,
) -> JsonObject {
    read_state(
        call,
        &format!(
            "SELECT {COLUMN_STATE_SQL} {}",
            column_row(table, &args.column)
        ),
        &args.transaction,
        args.dry_run,
    )
    .await
}

fn storage_word(letter: &str) -> &'static str {
    match letter {
        "p" => "plain",
        "e" => "external",
        "m" => "main",
        _ => "extended",
    }
}

fn compression_word(letter: &str) -> &'static str {
    match letter {
        "p" => "pglz",
        "l" => "lz4",
        _ => "default",
    }
}

fn identity_word(letter: &str) -> &'static str {
    if letter == "a" {
        "always"
    } else {
        "by_default"
    }
}

pub(crate) fn column(
    call: &Call,
    table: &QualifiedName,
    args: &ColumnArgs,
    before: &JsonObject,
) -> AddedReport {
    let column_path = format!("{}.{}.{}", table.schema, table.name, args.column);
    let was_there = !before.is_empty();
    let undo_fields = |fields: Value, reason: &str| {
        let mut fields = fields;
        if let Some(fields_map) = fields.as_object_mut() {
            fields_map.insert("table".to_owned(), json!(quoted_name(table)));
            fields_map
                .entry("column".to_owned())
                .or_insert_with(|| json!(args.column));
        }
        call_with(call, COLUMN, fields, reason)
    };
    let there = |column: &str, is_there: bool| {
        probe(
            format!(
                "SELECT (EXISTS (SELECT 1 {}))::text",
                column_row(table, column)
            ),
            Some(if is_there { "true" } else { "false" }),
            format!(
                "pg_attribute {} the column `{column}`",
                if is_there { "lists" } else { "no longer lists" }
            ),
        )
    };
    let holds = |condition: String| {
        probe(
            format!(
                "SELECT ({condition})::text {}",
                column_row(table, &args.column)
            ),
            Some("true"),
            "pg_attribute shows the new state",
        )
    };
    let old_default = field(before, "default").to_owned();
    let default_back = || {
        if old_default.is_empty() {
            undo_fields(
                json!({"operation": "drop_default"}),
                "takes the default away again",
            )
        } else {
            undo_fields(
                json!({"operation": "set_default", "default": old_default}),
                "sets the old default again",
            )
        }
    };
    let old_null = is_on(before, "not_null");
    match args.operation {
        ColumnOperation::Add if was_there => {
            unchanged_report(&format!("the column `{column_path}` was there already"), there(&args.column, true))
        }
        ColumnOperation::Add => AddedReport::new(
            format!("added the column `{column_path}`"),
            there(&args.column, true),
            undo_with(undo_fields(json!({"operation": "drop"}), "drops the new column"), "drop the column again"),
        )
        .next(describe_call(call, table)),
        ColumnOperation::Drop if !was_there => {
            unchanged_report(&format!("there was no column `{column_path}`"), there(&args.column, false))
        }
        ColumnOperation::Drop => {
            let is_generated = !field(before, "generated").is_empty();
            AddedReport::new(
                format!("dropped the column `{column_path}`"),
                there(&args.column, false),
                undo_with(
                    undo_fields(
                        json!({"operation": "add", "definition": {
                            "name": args.column, "data_type": field(before, "type"),
                            "default": if is_generated { "" } else { old_default.as_str() },
                            "generated": if is_generated { old_default.as_str() } else { "" }
                        }}),
                        "adds an empty column of the same type and default",
                    ),
                    "the values are gone; adding the column again brings back its type and default only",
                ),
            )
            .detail("dropped", Value::Object(before.clone()))
        }
        ColumnOperation::Rename => renamed_report(
            call,
            COLUMN,
            "column",
            &column_path,
            &args.new_name,
            json!({"operation": "rename", "table": quoted_name(table), "column": args.new_name, "new_name": args.column}),
            there(&args.new_name, true),
        )
        .next(describe_call(call, table)),
        ColumnOperation::AlterType => AddedReport::new(
            format!("the column `{column_path}` was {} and is {} now", field(before, "type"), args.data_type.trim()),
            holds(format!(
                "a.atttypid = pg_catalog.to_regtype({})::oid",
                quote_literal(args.data_type.trim())
            )),
            undo_with(
                undo_fields(
                    json!({"operation": "alter_type", "data_type": field(before, "type"), "using": format!("{}::{}", quote_identifier(&args.column), field(before, "type"))}),
                    "gives it the old type",
                ),
                "change the type back; what the conversion rounded or cut does not come back",
            ),
        )
        .next(call_with(
            call,
            tool_specs::PG_ANALYZE.name,
            json!({"tables": [quoted_name(table)]}),
            "the planner statistics of a rewritten column are gone",
        )),
        ColumnOperation::SetDefault => AddedReport::new(
            format!("the default of `{column_path}` is {} now", args.default.trim()),
            holds("a.atthasdef".to_owned()),
            undo_with(default_back(), "set the old default again"),
        )
        .note("it counts for new rows; the rows that are there keep their value"),
        ColumnOperation::DropDefault => AddedReport::new(
            format!("`{column_path}` has no default any more"),
            holds("NOT a.atthasdef".to_owned()),
            undo_with(default_back(), "set the old default again"),
        ),
        ColumnOperation::SetNotNull | ColumnOperation::DropNotNull => {
            let is_required = args.operation == ColumnOperation::SetNotNull;
            let check = holds(if is_required { "a.attnotnull" } else { "NOT a.attnotnull" }.to_owned());
            if old_null == is_required {
                return unchanged_report(&format!("`{column_path}` was so already"), check);
            }
            AddedReport::new(
                format!("`{column_path}` {} NULL now", if is_required { "refuses" } else { "takes" }),
                check,
                undo_with(
                    undo_fields(
                        json!({"operation": if is_required { "drop_not_null" } else { "set_not_null" }}),
                        "sets it back",
                    ),
                    "set it back",
                ),
            )
        }
        ColumnOperation::AddIdentity => AddedReport::new(
            format!("PostgreSQL numbers `{column_path}` by itself now"),
            holds("a.attidentity <> ''".to_owned()),
            undo_with(undo_fields(json!({"operation": "drop_identity"}), "takes the identity away"), "drop the identity again"),
        ),
        ColumnOperation::DropIdentity => AddedReport::new(
            format!("`{column_path}` has no identity any more"),
            holds("a.attidentity = ''".to_owned()),
            undo_with(
                undo_fields(
                    json!({"operation": "add_identity", "identity": identity_word(field(before, "identity"))}),
                    "makes a new identity",
                ),
                "add an identity again; it starts at 1, so move its sequence past the highest value",
            ),
        ),
        ColumnOperation::SetStatistics => {
            let old_statistics_target = before.get("statistics").and_then(Value::as_i64).unwrap_or(-1);
            AddedReport::new(
                format!("the statistics target of `{column_path}` went from {old_statistics_target} to {}", args.statistics),
                holds(format!("coalesce(a.attstattarget, -1) = {}", args.statistics)),
                undo_with(undo_fields(json!({"operation": "set_statistics", "statistics": old_statistics_target}), "sets the old target"), "set the old target again"),
            )
            .next(call_with(
                call,
                tool_specs::PG_ANALYZE.name,
                json!({"tables": [quoted_name(table)], "columns": [args.column]}),
                "the new target counts from the next ANALYZE on",
            ))
        }
        ColumnOperation::SetStorage => AddedReport::new(
            format!("changed how PostgreSQL stores long values of `{column_path}`"),
            there(&args.column, true),
            undo_with(
                undo_fields(
                    json!({"operation": "set_storage", "storage": storage_word(field(before, "storage"))}),
                    "sets the old storage",
                ),
                "set the old storage again",
            ),
        )
        .note("it counts for new values"),
        ColumnOperation::SetCompression => AddedReport::new(
            format!("new values of `{column_path}` are compressed with {}", args.compression.trim()),
            there(&args.column, true),
            undo_with(
                undo_fields(
                    json!({"operation": "set_compression", "compression": compression_word(field(before, "compression"))}),
                    "sets the old method",
                ),
                "set the old method again",
            ),
        ),
    }
}

const CONSTRAINT_STATE_SQL: &str = "pg_catalog.jsonb_build_object('name', k.conname, 'kind', k.contype, 'definition', pg_catalog.pg_get_constraintdef(k.oid), \
     'deferrable', k.condeferrable, 'deferred', k.condeferred, 'validated', k.convalidated, \
     'expression', CASE WHEN k.contype = 'c' THEN pg_catalog.pg_get_expr(k.conbin, k.conrelid) END, \
     'columns', (SELECT pg_catalog.jsonb_agg(a.attname ORDER BY u.place) FROM pg_catalog.unnest(k.conkey) WITH ORDINALITY u(number, place) JOIN pg_catalog.pg_attribute a ON a.attrelid = k.conrelid AND a.attnum = u.number), \
     'references', (SELECT pg_catalog.format('%I.%I', n.nspname, c.relname) FROM pg_catalog.pg_class c JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace WHERE c.oid = k.confrelid), \
     'references_columns', (SELECT pg_catalog.jsonb_agg(a.attname ORDER BY u.place) FROM pg_catalog.unnest(k.confkey) WITH ORDINALITY u(number, place) JOIN pg_catalog.pg_attribute a ON a.attrelid = k.confrelid AND a.attnum = u.number), \
     'on_delete', k.confdeltype, 'on_update', k.confupdtype, 'match', k.confmatchtype)::text";

pub(crate) async fn constraint_before(
    call: &Call,
    table: &QualifiedName,
    args: &ConstraintArgs,
) -> JsonObject {
    read_state(
        call,
        &format!(
            "SELECT {CONSTRAINT_STATE_SQL} FROM pg_catalog.pg_constraint k WHERE k.conrelid = {} AND k.conname = {}",
            relation_oid_sql(table),
            quote_literal(args.name.trim())
        ),
        &args.transaction,
        args.dry_run || args.name.trim().is_empty(),
    )
    .await
}

async fn newest_constraint(call: &Call, table: &QualifiedName, args: &ConstraintArgs) -> String {
    if !args.name.trim().is_empty() {
        return args.name.trim().to_owned();
    }
    let letter = match args.kind {
        ConstraintKind::PrimaryKey => "p",
        ConstraintKind::Unique => "u",
        ConstraintKind::ForeignKey => "f",
        ConstraintKind::Exclude => "x",
        ConstraintKind::NotNull => "n",
        ConstraintKind::Check | ConstraintKind::Unset => "c",
    };
    let sql = format!(
        "SELECT k.conname::text FROM pg_catalog.pg_constraint k WHERE k.conrelid = {} AND k.contype = '{letter}' ORDER BY k.oid::bigint DESC LIMIT 1",
        relation_oid_sql(table)
    );
    fetch_text(call, &sql, &args.transaction)
        .await
        .ok()
        .flatten()
        .unwrap_or_default()
}

fn action(letter: &str) -> &'static str {
    match letter {
        "r" => "restrict",
        "c" => "cascade",
        "n" => "set_null",
        "d" => "set_default",
        _ => "unset",
    }
}

pub(super) fn constraint_recreate_fields(
    table: &QualifiedName,
    constraint_state: &JsonObject,
) -> Option<Value> {
    let kind = match field(constraint_state, "kind") {
        "p" => "primary_key",
        "u" => "unique",
        "c" => "check",
        "f" => "foreign_key",
        _ => return None,
    };
    let is_plain = !field(constraint_state, "definition").contains("WITHOUT OVERLAPS")
        && !field(constraint_state, "definition").contains("PERIOD ")
        && !field(constraint_state, "definition").contains("NOT ENFORCED")
        && !field(constraint_state, "definition").contains("INCLUDE (")
        && !field(constraint_state, "definition").contains("SET NULL (")
        && !field(constraint_state, "definition").contains("SET DEFAULT (");
    is_plain.then(|| {
        let mut fields = json!({
            "operation": "add", "table": quoted_name(table), "name": field(constraint_state, "name"), "kind": kind,
            "deferrable": is_on(constraint_state, "deferrable"), "initially_deferred": is_on(constraint_state, "deferred"),
            "not_valid": matches!(kind, "check" | "foreign_key") && !is_on(constraint_state, "validated"),
            "nulls_not_distinct": field(constraint_state, "definition").contains("NULLS NOT DISTINCT"),
        });
        if let Some(fields_map) = fields.as_object_mut() {
            if kind == "check" {
                fields_map.insert("expression".to_owned(), json!(field(constraint_state, "expression")));
            } else {
                fields_map.insert("columns".to_owned(), json!(text_list(constraint_state, "columns")));
            }
            if kind == "foreign_key" {
                fields_map.insert("references".to_owned(), json!(field(constraint_state, "references")));
                fields_map.insert(
                    "references_columns".to_owned(),
                    json!(text_list(constraint_state, "references_columns")),
                );
                fields_map.insert(
                    "on_delete".to_owned(),
                    json!(action(field(constraint_state, "on_delete"))),
                );
                fields_map.insert(
                    "on_update".to_owned(),
                    json!(action(field(constraint_state, "on_update"))),
                );
                fields_map.insert("match_full".to_owned(), json!(field(constraint_state, "match") == "f"));
            }
        }
        fields
    })
}

pub(crate) async fn constraint(
    call: &Call,
    table: &QualifiedName,
    args: &ConstraintArgs,
    before: &JsonObject,
) -> AddedReport {
    let shown = format!("{}.{}", table.schema, table.name);
    let row = |name: &str| {
        format!(
            "FROM pg_catalog.pg_constraint k WHERE k.conrelid = {} AND k.conname = {}",
            relation_oid_sql(table),
            quote_literal(name)
        )
    };
    let there = |name: &str, is_there: bool| {
        probe(
            format!("SELECT (EXISTS (SELECT 1 {}))::text", row(name)),
            Some(if is_there { "true" } else { "false" }),
            format!(
                "pg_constraint {} `{name}`",
                if is_there { "lists" } else { "no longer lists" }
            ),
        )
    };
    let name = args.name.trim();
    match args.operation {
        ConstraintOperation::Add => {
            let made = newest_constraint(call, table, args).await;
            let added_report = AddedReport::new(
                format!("added the constraint `{made}` to `{shown}`"),
                there(&made, true),
                drop_undo(
                    call,
                    CONSTRAINT,
                    json!({"operation": "drop", "table": quoted_name(table), "name": made}),
                    "constraint",
                ),
            );
            if args.not_valid {
                added_report.next(call_with(
                    call,
                    CONSTRAINT,
                    json!({"operation": "validate", "table": quoted_name(table), "name": made}),
                    "check the rows that were there before, without blocking writes",
                ))
            } else {
                added_report.next(describe_call(call, table))
            }
        }
        ConstraintOperation::Validate => AddedReport::new(
            format!("every row of `{shown}` fulfills `{name}`"),
            probe(
                format!("SELECT k.convalidated::text {}", row(name)),
                Some("true"),
                "pg_constraint shows it as validated",
            ),
            no_undo("a validated constraint changes no row; there is nothing to undo"),
        ),
        ConstraintOperation::Drop if before.is_empty() => {
            unchanged_report(&format!("`{shown}` had no constraint `{name}`"), there(name, false))
        }
        ConstraintOperation::Drop => {
            let again = constraint_recreate_fields(table, before)
                .and_then(|fields| call_with(call, CONSTRAINT, fields, "adds it again"));
            AddedReport::new(
                format!("dropped the constraint `{name}` of `{shown}`"),
                there(name, false),
                undo_with(
                    again,
                    format!(
                        "add it again: {}; it fails when rows broke the rule in between{}",
                        field(before, "definition"),
                        if args.cascade { GONE_WITH_CASCADE } else { "" }
                    ),
                ),
            )
            .detail("dropped", json!(field(before, "definition")))
        }
        ConstraintOperation::Rename => renamed_report(
            call,
            CONSTRAINT,
            "constraint",
            name,
            &args.new_name,
            json!({"operation": "rename", "table": quoted_name(table), "name": args.new_name, "new_name": name}),
            there(&args.new_name, true),
        ),
        ConstraintOperation::Alter => AddedReport::new(
            format!("changed the constraint `{name}` of `{shown}`"),
            there(name, true),
            undo_with(
                is_on(before, "deferrable")
                    .then(|| {
                        call_with(
                            call,
                            CONSTRAINT,
                            json!({"operation": "alter", "table": quoted_name(table), "name": name, "deferrable": true, "initially_deferred": is_on(before, "deferred")}),
                            "sets the old timing",
                        )
                    })
                    .flatten(),
                format!("before, it was: {}", field(before, "definition")),
            ),
        ),
    }
}
