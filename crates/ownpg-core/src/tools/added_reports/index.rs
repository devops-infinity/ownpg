use super::super::ddl::index::{
    IndexArgs, IndexOperation, ReindexTarget, SequenceArgs, SequenceOperation, ViewArgs,
    ViewOperation,
};
use super::*;

const INDEX: &str = tool_specs::PG_INDEX.name;
const VIEW: &str = tool_specs::PG_VIEW.name;
const SEQUENCE: &str = tool_specs::PG_SEQUENCE.name;

const INDEX_STATE_SQL: &str = "SELECT pg_catalog.jsonb_build_object('definition', pg_catalog.pg_get_indexdef(i.indexrelid), 'unique', i.indisunique, 'method', m.amname, \
     'table', (SELECT pg_catalog.format('%I.%I', n.nspname, c.relname) FROM pg_catalog.pg_class c JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace WHERE c.oid = i.indrelid), \
     'where', pg_catalog.pg_get_expr(i.indpred, i.indrelid), \
     'columns', (SELECT pg_catalog.jsonb_agg(CASE WHEN i.indkey[k - 1] <> 0 THEN (SELECT CASE WHEN a.attname ~ '^[[:alnum:]_]+$' THEN a.attname::text ELSE pg_catalog.quote_ident(a.attname) END FROM pg_catalog.pg_attribute a WHERE a.attrelid = i.indrelid AND a.attnum = i.indkey[k - 1]) ELSE pg_catalog.pg_get_indexdef(i.indexrelid, k, true) END \
         || CASE WHEN i.indoption[k - 1] & 1 = 1 THEN ' DESC' ELSE '' END \
         || CASE i.indoption[k - 1] & 3 WHEN 2 THEN ' NULLS FIRST' WHEN 1 THEN ' NULLS LAST' ELSE '' END ORDER BY k) FROM pg_catalog.generate_series(1, i.indnkeyatts::integer) k), \
     'include', (SELECT pg_catalog.jsonb_agg(a.attname ORDER BY k) FROM pg_catalog.generate_series(i.indnkeyatts + 1, i.indnatts::integer) k JOIN pg_catalog.pg_attribute a ON a.attrelid = i.indrelid AND a.attnum = i.indkey[k - 1]), \
     'plain', x.reloptions IS NULL AND NOT i.indisexclusion AND NOT EXISTS (SELECT 1 FROM pg_catalog.unnest(i.indclass::oid[]) o(id) JOIN pg_catalog.pg_opclass p ON p.oid = o.id WHERE NOT p.opcdefault) \
         AND NOT EXISTS (SELECT 1 FROM pg_catalog.generate_series(1, i.indnkeyatts::integer) k JOIN pg_catalog.pg_attribute a ON a.attrelid = i.indrelid AND a.attnum = i.indkey[k - 1] WHERE i.indcollation[k - 1] <> a.attcollation))::text \
     FROM pg_catalog.pg_index i JOIN pg_catalog.pg_class x ON x.oid = i.indexrelid JOIN pg_catalog.pg_am m ON m.oid = x.relam WHERE i.indexrelid = ";

pub(crate) async fn index_before(
    call: &Call,
    name: Option<&QualifiedName>,
    args: &IndexArgs,
) -> JsonObject {
    let Some(name) = name else {
        return JsonObject::new();
    };
    read_state(
        call,
        &format!("{INDEX_STATE_SQL}{}", relation_oid_sql(name)),
        &args.transaction,
        args.dry_run,
    )
    .await
}

pub(super) fn index_recreate_fields(
    name: &QualifiedName,
    index_state: &JsonObject,
) -> Option<Value> {
    let method = field(index_state, "method");
    (is_on(index_state, "plain") && ["btree", "hash", "gist", "spgist", "gin", "brin"].contains(&method))
        .then(|| {
            json!({
                "operation": "create", "name": name.name, "table": field(index_state, "table"),
                "columns": text_list(index_state, "columns"), "unique": is_on(index_state, "unique"), "method": method,
                "include_columns": text_list(index_state, "include"), "where_clause": field(index_state, "where"),
                "nulls_not_distinct": field(index_state, "definition").contains("NULLS NOT DISTINCT"),
            })
        })
}

async fn newest_index(
    call: &Call,
    table: &QualifiedName,
    transaction: &str,
) -> Option<QualifiedName> {
    let sql = format!(
        "SELECT c.relname::text FROM pg_catalog.pg_index i JOIN pg_catalog.pg_class c ON c.oid = i.indexrelid WHERE i.indrelid = {} ORDER BY c.oid::bigint DESC LIMIT 1",
        relation_oid_sql(table)
    );
    let name = fetch_text(call, &sql, transaction).await.ok().flatten()?;
    Some(with_name(table, &name))
}

fn rebuild_index_call(call: &Call, name: &QualifiedName) -> Option<TypedCall> {
    call_with(
        call,
        INDEX,
        json!({"operation": "reindex", "name": quoted_name(name), "concurrently": true, "timeout_seconds": 3600}),
        "builds the invalid index again, with an hour of time",
    )
}

fn drop_index_call(call: &Call, name: &QualifiedName) -> Option<TypedCall> {
    call_with(
        call,
        INDEX,
        json!({"operation": "drop", "name": quoted_name(name), "concurrently": true}),
        "removes the unfinished index, which every write still has to fill",
    )
}

pub(crate) async fn invalid_indexes(
    call: &Call,
    name: Option<&QualifiedName>,
    table: Option<&QualifiedName>,
    args: &IndexArgs,
) -> Vec<QualifiedName> {
    if args.dry_run || !args.transaction.trim().is_empty() {
        return Vec::new();
    }
    let index_filter = match (table, name) {
        (Some(table), _) => format!("i.indrelid = {}", relation_oid_sql(table)),
        (None, Some(name)) => format!(
            "i.indrelid = (SELECT o.indrelid FROM pg_catalog.pg_index o WHERE o.indexrelid = {})",
            relation_oid_sql(name)
        ),
        (None, None) => return Vec::new(),
    };
    let sql = format!(
        "SELECT n.nspname::text, c.relname::text FROM pg_catalog.pg_index i JOIN pg_catalog.pg_class c ON c.oid = i.indexrelid \
         JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace WHERE NOT i.indisvalid AND c.relkind = 'i' AND {index_filter} \
         AND NOT EXISTS (SELECT 1 FROM pg_catalog.pg_stat_progress_create_index p WHERE p.index_relid = i.indexrelid AND p.pid <> pg_catalog.pg_backend_pid()) ORDER BY 1, 2"
    );
    let rows = crate::engine::outside_the_call(call.engine().catalog_rows(&sql, &[])).await;
    rows.unwrap_or_default()
        .iter()
        .filter_map(|row| {
            Some(QualifiedName {
                schema: crate::tools::catalog::read_column(row, 0).ok()?,
                name: crate::tools::catalog::read_column(row, 1).ok()?,
            })
        })
        .collect()
}

pub(crate) async fn with_invalid_index_calls(
    call: &Call,
    failure: ToolFailure,
    name: Option<&QualifiedName>,
    table: Option<&QualifiedName>,
    args: &IndexArgs,
    known_indexes: &[QualifiedName],
) -> ToolFailure {
    if !args.concurrently || args.operation == IndexOperation::Rename {
        return failure;
    }
    let left_invalid: Vec<QualifiedName> = invalid_indexes(call, name, table, args)
        .await
        .into_iter()
        .filter(|found| {
            name.is_some_and(|name| name.name == found.name)
                || !known_indexes
                    .iter()
                    .any(|known_indexes| known_indexes.name == found.name)
        })
        .collect();
    if left_invalid.is_empty() {
        return failure;
    }
    let is_of_a_reindex = |found: &QualifiedName| {
        args.operation == IndexOperation::Reindex && name.is_none_or(|name| name.name != found.name)
    };
    let calls = left_invalid
        .iter()
        .flat_map(|found| {
            [
                rebuild_index_call(call, found).filter(|_| !is_of_a_reindex(found)),
                drop_index_call(call, found),
            ]
        })
        .flatten()
        .filter_map(|typed| serde_json::to_value(typed).ok())
        .collect();
    failure
        .with_changes_left()
        .with_note(format!(
            "The build stopped and left the invalid index(es) {} behind. No query uses them, and every write still fills them: build them again with more `timeout_seconds`, or drop them.",
            left_invalid.iter().map(quoted_name).collect::<Vec<_>>().join(", ")
        ))
        .with_next_calls(calls)
}

pub(crate) async fn index(
    call: &Call,
    name: Option<&QualifiedName>,
    table: Option<&QualifiedName>,
    args: &IndexArgs,
    before: &JsonObject,
) -> AddedReport {
    let valid = |name: &QualifiedName| {
        probe(
            format!(
                "SELECT i.indisvalid::text FROM pg_catalog.pg_index i WHERE i.indexrelid = {}",
                relation_oid_sql(name)
            ),
            Some("true"),
            format!("pg_index lists `{}` as valid", name.name),
        )
    };
    let found = match (name, table) {
        (Some(name), _) => Some(name.clone()),
        (None, Some(table)) if args.operation == IndexOperation::Create => {
            newest_index(call, table, &args.transaction).await
        }
        (None, _) => None,
    };
    let name = found.as_ref();
    let shown = name.map(|name| name.name.clone()).unwrap_or_default();
    match (args.operation, name) {
        (IndexOperation::Create, Some(name)) if !before.is_empty() => {
            let added_report =
                unchanged_report(&format!("the index `{shown}` was there already"), valid(name));
            if invalid_indexes(call, Some(name), None, args).await.is_empty() {
                added_report
            } else {
                added_report.note(format!(
                    "`{shown}` is invalid, left by a build that stopped, so no query uses it; build it again"
                ))
                .next(rebuild_index_call(call, name))
                .next(drop_index_call(call, name))
            }
        }
        (IndexOperation::Create, Some(name)) => AddedReport::new(
            format!("built the index `{shown}`"),
            valid(name),
            drop_undo(
                call,
                INDEX,
                json!({"operation": "drop", "name": quoted_name(name), "concurrently": args.concurrently}),
                "index",
            ),
        )
        .next(call_with(
            call,
            tool_specs::PG_EXPLAIN.name,
            json!({"sql": "THE QUERY THIS INDEX IS FOR", "analyze": true}),
            "see whether the planner uses it",
        )),
        (IndexOperation::Drop, Some(name)) if before.is_empty() => {
            unchanged_report(&format!("there was no index `{shown}`"), relation_probe(name, false))
        }
        (IndexOperation::Drop, Some(name)) => AddedReport::new(
            format!("dropped the index `{shown}`"),
            relation_probe(name, false),
            undo_with(
                index_recreate_fields(name, before)
                    .and_then(|fields| call_with(call, INDEX, fields, "builds the same index again")),
                format!("build it again: {}", field(before, "definition")),
            ),
        )
        .detail("dropped", json!(field(before, "definition"))),
        (IndexOperation::Rename, Some(name)) => {
            let new = with_name(name, &args.new_name);
            renamed_report(
                call,
                INDEX,
                "index",
                &shown,
                &args.new_name,
                json!({"operation": "rename", "name": quoted_name(&new), "new_name": name.name}),
                relation_probe(&new, true),
            )
        }
        (IndexOperation::Reindex, name) => {
            let is_index = args.target == ReindexTarget::Index;
            let check = match (is_index, name, table) {
                (true, Some(name), _) => valid(name),
                (_, _, Some(table)) => probe(
                    format!(
                        "SELECT coalesce(bool_and(i.indisvalid), true)::text FROM pg_catalog.pg_index i WHERE i.indrelid = {}",
                        relation_oid_sql(table)
                    ),
                    Some("true"),
                    "every index of the table is valid",
                ),
                _ => super::super::change::known_check(true, "PostgreSQL ended REINDEX without an error"),
            };
            AddedReport::new(
                if is_index { format!("built the index `{shown}` anew") } else { "built the indexes of the table anew".to_owned() },
                check,
                no_undo("a rebuilt index holds the same entries; there is nothing to undo"),
            )
        }
        (_, None) => AddedReport::new(
            "changed the index",
            super::super::change::known_check(true, "PostgreSQL ended the statement without an error"),
            no_undo("pg_list_objects shows the name PostgreSQL gave it; drop it with pg_index"),
        ),
    }
}

pub(crate) async fn view_before(call: &Call, name: &QualifiedName, args: &ViewArgs) -> JsonObject {
    read_state(
        call,
        &format!(
            "SELECT pg_catalog.jsonb_build_object('kind', c.relkind, 'query', pg_catalog.pg_get_viewdef(c.oid, true), 'options', coalesce(pg_catalog.to_jsonb(c.reloptions), '[]'))::text \
             FROM pg_catalog.pg_class c WHERE c.relkind IN ('v', 'm') AND c.oid = {}",
            relation_oid_sql(name)
        ),
        &args.transaction,
        args.dry_run,
    )
    .await
}

pub(super) fn view_recreate_fields(
    name: &QualifiedName,
    view_state: &JsonObject,
    should_replace: bool,
) -> Value {
    let options = text_list(view_state, "options");
    let is_on = |wanted: &str| {
        options
            .iter()
            .any(|option| option.eq_ignore_ascii_case(wanted))
    };
    let is_materialized = field(view_state, "kind") == "m";
    json!({
        "operation": "create", "name": quoted_name(name), "materialized": is_materialized,
        "or_replace": should_replace && !is_materialized,
        "query": field(view_state, "query").trim().trim_end_matches(';'),
        "security_invoker": is_on("security_invoker=true") || is_on("security_invoker=on"),
        "check_option": if is_on("check_option=local") { "local" } else if is_on("check_option=cascaded") { "cascaded" } else { "" },
    })
}

pub(crate) fn view(
    call: &Call,
    name: &QualifiedName,
    args: &ViewArgs,
    before: &JsonObject,
) -> AddedReport {
    let word = if args.materialized {
        "materialized view"
    } else {
        "view"
    };
    let shown = format!("{}.{}", name.schema, name.name);
    let tool_call = |fields: Value, reason: &str| call_with(call, VIEW, fields, reason);
    match args.operation {
        ViewOperation::Create if !before.is_empty() && !args.or_replace => unchanged_report(
            &format!("the {word} `{shown}` was there already"),
            relation_probe(name, true),
        ),
        ViewOperation::Create if !before.is_empty() => AddedReport::new(
            format!("replaced the {word} `{shown}`"),
            relation_probe(name, true),
            undo_with(
                tool_call(view_recreate_fields(name, before, true), "puts the old query back"),
                "put the old query back; when the new view has more columns, drop it first",
            ),
        )
        .next(describe_call(call, name)),
        ViewOperation::Create => AddedReport::new(
            format!("made the {word} `{shown}`"),
            relation_probe(name, true),
            drop_undo(
                call,
                VIEW,
                json!({"operation": "drop", "name": quoted_name(name), "materialized": args.materialized}),
                word,
            ),
        )
        .next(describe_call(call, name)),
        ViewOperation::Drop if before.is_empty() => {
            unchanged_report(&format!("there was no {word} `{shown}`"), relation_probe(name, false))
        }
        ViewOperation::Drop => AddedReport::new(
            format!("dropped the {word} `{shown}`"),
            relation_probe(name, false),
            undo_with(
                tool_call(view_recreate_fields(name, before, false), "makes the same view again"),
                format!(
                    "make it again; its grants, comments, and indexes do not come back{}",
                    if args.cascade { GONE_WITH_CASCADE } else { "" }
                ),
            ),
        ),
        ViewOperation::Rename => {
            let new = with_name(name, &args.new_name);
            renamed_report(
                call,
                VIEW,
                word,
                &shown,
                &args.new_name,
                json!({"operation": "rename", "name": quoted_name(&new), "new_name": name.name, "materialized": args.materialized}),
                relation_probe(&new, true),
            )
        }
        ViewOperation::Refresh => AddedReport::new(
            format!("filled the {word} `{shown}` with the rows of now"),
            probe(
                format!("SELECT c.relispopulated::text FROM pg_catalog.pg_class c WHERE c.oid = {}", relation_oid_sql(name)),
                Some(if args.with_data { "true" } else { "false" }),
                "pg_class shows the state of its rows",
            ),
            no_undo("the rows of the last refresh are gone; the view shows what its query gives"),
        ),
    }
}

pub(crate) async fn sequence_before(
    call: &Call,
    name: &QualifiedName,
    args: &SequenceArgs,
) -> JsonObject {
    read_state(
        call,
        &format!(
            "SELECT pg_catalog.jsonb_build_object('as_type', pg_catalog.format_type(s.seqtypid, NULL), 'increment', s.seqincrement::text, 'min_value', s.seqmin::text, 'max_value', s.seqmax::text, \
             'start', s.seqstart::text, 'cache', s.seqcache::text, 'cycle', CASE WHEN s.seqcycle THEN 'on' ELSE 'off' END, \
             'last', (SELECT q.last_value::text FROM pg_catalog.pg_sequences q WHERE q.schemaname = {} AND q.sequencename = {}))::text \
             FROM pg_catalog.pg_sequence s WHERE s.seqrelid = {}",
            quote_literal(&name.schema),
            quote_literal(&name.name),
            relation_oid_sql(name)
        ),
        &args.transaction,
        args.dry_run,
    )
    .await
}

pub(crate) fn sequence(
    call: &Call,
    name: &QualifiedName,
    args: &SequenceArgs,
    before: &JsonObject,
) -> AddedReport {
    let shown = format!("{}.{}", name.schema, name.name);
    let again = |operation: &str| {
        let mut fields = before.clone();
        let last = fields.remove("last").unwrap_or(Value::Null);
        fields.insert("operation".to_owned(), json!(operation));
        fields.insert("name".to_owned(), json!(quoted_name(name)));
        if operation == "create" {
            if !last.is_null() {
                fields.insert("start".to_owned(), last);
            }
        } else if !args.restart.trim().is_empty() {
            fields.insert("restart".to_owned(), last);
        }
        Value::Object(fields)
    };
    match args.operation {
        SequenceOperation::Create if !before.is_empty() => unchanged_report(
            &format!("the sequence `{shown}` was there already"),
            relation_probe(name, true),
        ),
        SequenceOperation::Create => AddedReport::new(
            format!("made the sequence `{shown}`"),
            relation_probe(name, true),
            drop_undo(
                call,
                SEQUENCE,
                json!({"operation": "drop", "name": quoted_name(name)}),
                "sequence",
            ),
        )
        .next(describe_call(call, name)),
        SequenceOperation::Alter => AddedReport::new(
            format!("changed the sequence `{shown}`"),
            relation_probe(name, true),
            undo_with(
                call_with(call, SEQUENCE, again("alter"), "sets the old options"),
                "set the old options again; numbers that were handed out stay used",
            ),
        )
        .detail("before", Value::Object(before.clone())),
        SequenceOperation::Drop if before.is_empty() => unchanged_report(
            &format!("there was no sequence `{shown}`"),
            relation_probe(name, false),
        ),
        SequenceOperation::Drop => AddedReport::new(
            format!("dropped the sequence `{shown}`"),
            relation_probe(name, false),
            undo_with(
                call_with(
                    call,
                    SEQUENCE,
                    again("create"),
                    "makes it again from its last value",
                ),
                format!(
                    "make it again from its last value; column defaults that used it need it set again{}",
                    if args.cascade { GONE_WITH_CASCADE } else { "" }
                ),
            ),
        ),
        SequenceOperation::Rename => {
            let new = with_name(name, &args.new_name);
            renamed_report(
                call,
                SEQUENCE,
                "sequence",
                &shown,
                &args.new_name,
                json!({"operation": "rename", "name": quoted_name(&new), "new_name": name.name}),
                relation_probe(&new, true),
            )
        }
    }
}
