use super::super::change::known_check;
use super::super::ddl::publication::{PublicationArgs, PublicationOperation};
use super::super::ddl::types::{
    CommentArgs, CommentTarget, ExtensionArgs, ExtensionOperation, TypeArgs, TypeOperation,
};
use super::*;
use crate::render::quote_identifier;

const TYPE: &str = tool_specs::PG_TYPE.name;
const EXTENSION: &str = tool_specs::PG_EXTENSION.name;
const PUBLICATION: &str = tool_specs::PG_PUBLICATION.name;
const COMMENT: &str = tool_specs::PG_COMMENT.name;

const TYPE_STATE_SQL: &str = "SELECT pg_catalog.jsonb_build_object('kind', t.typtype, 'owner', pg_catalog.pg_get_userbyid(t.typowner), \
     'labels', (SELECT pg_catalog.jsonb_agg(e.enumlabel ORDER BY e.enumsortorder) FROM pg_catalog.pg_enum e WHERE e.enumtypid = t.oid), \
     'attributes', (SELECT pg_catalog.jsonb_agg(pg_catalog.jsonb_build_object('name', a.attname, 'data_type', pg_catalog.format_type(a.atttypid, a.atttypmod)) ORDER BY a.attnum) FROM pg_catalog.pg_attribute a WHERE a.attrelid = t.typrelid AND a.attnum > 0 AND NOT a.attisdropped AND t.typrelid <> 0), \
     'base_type', CASE WHEN t.typtype = 'd' THEN pg_catalog.format_type(t.typbasetype, t.typtypmod) END, 'default', t.typdefault, 'not_null', t.typnotnull, \
     'checks', (SELECT pg_catalog.jsonb_agg(pg_catalog.jsonb_build_object('name', k.conname, 'expression', pg_catalog.pg_get_expr(k.conbin, 0), 'definition', pg_catalog.pg_get_constraintdef(k.oid)) ORDER BY k.conname) FROM pg_catalog.pg_constraint k WHERE k.contypid = t.oid AND k.contype = 'c'))::text \
     FROM pg_catalog.pg_type t JOIN pg_catalog.pg_namespace n ON n.oid = t.typnamespace WHERE ";

fn type_row(name: &QualifiedName) -> String {
    format!(
        "n.nspname = {} AND t.typname = {}",
        quote_literal(&name.schema),
        quote_literal(&name.name)
    )
}

fn type_probe(name: &QualifiedName, is_there: bool) -> Proof {
    probe(
        format!(
            "SELECT (EXISTS (SELECT 1 FROM pg_catalog.pg_type t JOIN pg_catalog.pg_namespace n ON n.oid = t.typnamespace WHERE {}))::text",
            type_row(name)
        ),
        Some(if is_there { "true" } else { "false" }),
        format!(
            "pg_type {} `{}.{}`",
            if is_there { "lists" } else { "no longer lists" },
            name.schema,
            name.name
        ),
    )
}

pub(crate) async fn type_before(call: &Call, name: &QualifiedName, args: &TypeArgs) -> JsonObject {
    read_state(
        call,
        &format!("{TYPE_STATE_SQL}{}", type_row(name)),
        &args.transaction,
        args.dry_run,
    )
    .await
}

fn checks_of(type_state: &JsonObject) -> Vec<Value> {
    type_state
        .get("checks")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default()
}

pub(super) fn type_recreate_fields(name: &QualifiedName, type_state: &JsonObject) -> Option<Value> {
    let checks = checks_of(type_state);
    Some(match field(type_state, "kind") {
        "e" => {
            json!({"operation": "create_enum", "name": quoted_name(name), "labels": text_list(type_state, "labels")})
        }
        "c" => {
            json!({"operation": "create_composite", "name": quoted_name(name), "attributes": type_state["attributes"]})
        }
        "d" if checks.len() < 2 => {
            let check = checks.first();
            let text = |key: &str| {
                check
                    .and_then(|check| check[key].as_str())
                    .unwrap_or_default()
            };
            json!({
                "operation": "create_domain", "name": quoted_name(name), "base_type": field(type_state, "base_type"),
                "default": field(type_state, "default"), "not_null": is_on(type_state, "not_null"),
                "check": text("expression"), "constraint_name": text("name"),
            })
        }
        _ => return None,
    })
}

pub(crate) fn type_report(
    call: &Call,
    name: &QualifiedName,
    args: &TypeArgs,
    before: &JsonObject,
) -> AddedReport {
    let shown = format!("{}.{}", name.schema, name.name);
    let tool_call = |fields: Value, reason: &str| {
        let mut fields = fields;
        if let Some(fields_map) = fields.as_object_mut() {
            fields_map
                .entry("name".to_owned())
                .or_insert_with(|| json!(quoted_name(name)));
        }
        call_with(call, TYPE, fields, reason)
    };
    let changed = |what: String, undo_fields: Undo| {
        AddedReport::new(what, type_probe(name, true), undo_fields)
            .detail("before", Value::Object(before.clone()))
    };
    let old_default = field(before, "default");
    let default_back = || {
        if old_default.is_empty() {
            tool_call(
                json!({"operation": "drop_default"}),
                "takes the default away",
            )
        } else {
            tool_call(
                json!({"operation": "set_default", "default": old_default}),
                "sets the old default",
            )
        }
    };
    let see = |added_report: AddedReport| {
        added_report.next(call_with(
            call,
            tool_specs::PG_DESCRIBE.name,
            json!({"name": quoted_name(name), "target": "type"}),
            "see it as it is now",
        ))
    };
    match args.operation {
        TypeOperation::CreateEnum
        | TypeOperation::CreateComposite
        | TypeOperation::CreateDomain
        | TypeOperation::CreateRange => see(AddedReport::new(
            format!("made the type `{shown}`"),
            type_probe(name, true),
            drop_undo(call, TYPE, json!({"operation": "drop", "name": quoted_name(name)}), "type"),
        )),
        TypeOperation::AddValue => AddedReport::new(
            format!("`{shown}` has the value `{}` now", args.label),
            probe(
                format!(
                    "SELECT (EXISTS (SELECT 1 FROM pg_catalog.pg_enum e JOIN pg_catalog.pg_type t ON t.oid = e.enumtypid JOIN pg_catalog.pg_namespace n ON n.oid = t.typnamespace WHERE {} AND e.enumlabel = {}))::text",
                    type_row(name),
                    quote_literal(&args.label)
                ),
                Some("true"),
                "pg_enum lists the value",
            ),
            no_undo("PostgreSQL never drops a value of an enum type; to lose it, make a new type and move the columns over"),
        ),
        TypeOperation::RenameValue => changed(
            format!("renamed the value `{}` of `{shown}` to `{}`", args.label, args.new_label),
            undo_with(
                tool_call(
                    json!({"operation": "rename_value", "label": args.new_label, "new_label": args.label}),
                    "gives it the old name again",
                ),
                "rename it back",
            ),
        ),
        TypeOperation::AddAttribute => changed(
            format!("`{shown}` has the attribute `{}` now", args.attribute.name),
            undo_with(
                tool_call(
                    json!({"operation": "drop_attribute", "attribute": {"name": args.attribute.name}}),
                    "drops it again",
                ),
                "drop the attribute again",
            ),
        ),
        TypeOperation::DropAttribute | TypeOperation::AlterAttribute => {
            let old_part = before
                .get("attributes")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .find(|attribute| attribute["name"] == args.attribute.name.as_str())
                .cloned()
                .unwrap_or(Value::Null);
            let is_drop = args.operation == TypeOperation::DropAttribute;
            let operation = if is_drop { "add_attribute" } else { "alter_attribute" };
            changed(
                format!(
                    "{} the attribute `{}` of `{shown}`",
                    if is_drop { "dropped" } else { "changed" },
                    args.attribute.name
                ),
                undo_with(
                    tool_call(json!({"operation": operation, "attribute": old_part}), "gives it the old type")
                        .filter(|_| !old_part.is_null()),
                    if is_drop {
                        "the values are gone; adding the attribute again brings back its type only"
                    } else {
                        "change the type back"
                    },
                ),
            )
        }
        TypeOperation::SetDefault | TypeOperation::DropDefault => changed(
            format!("changed the default of `{shown}`"),
            undo_with(default_back(), "set the old default again"),
        ),
        TypeOperation::SetNotNull | TypeOperation::DropNotNull => {
            let undo_fields = if is_on(before, "not_null") {
                "set_not_null"
            } else {
                "drop_not_null"
            };
            changed(
                format!("changed whether `{shown}` takes NULL"),
                undo_with(tool_call(json!({"operation": undo_fields}), "sets it back"), "set it back"),
            )
        }
        TypeOperation::AddCheck => changed(
            format!("`{shown}` has a new check"),
            undo_with(
                tool_call(
                    json!({"operation": "drop_constraint", "constraint_name": args.constraint_name}),
                    "drops the check again",
                )
                .filter(|_| !args.constraint_name.trim().is_empty()),
                "drop the check again with drop_constraint; pg_describe shows the name PostgreSQL gave it",
            ),
        ),
        TypeOperation::DropConstraint => {
            let old_part = checks_of(before)
                .into_iter()
                .find(|check| check["name"] == args.constraint_name.trim());
            let text = |key: &str| {
                old_part.as_ref()
                    .and_then(|check| check[key].as_str())
                    .unwrap_or_default()
                    .to_owned()
            };
            changed(
                format!("dropped the check `{}` of `{shown}`", args.constraint_name),
                undo_with(
                    tool_call(
                        json!({"operation": "add_check", "check": text("expression"), "constraint_name": args.constraint_name.trim()}),
                        "adds the check again",
                    )
                    .filter(|_| old_part.is_some()),
                    format!("add it again: {}", text("definition")),
                ),
            )
        }
        TypeOperation::ValidateConstraint => changed(
            format!("every value of `{shown}` fulfills `{}`", args.constraint_name),
            no_undo("a validated check changes no value; there is nothing to undo"),
        ),
        TypeOperation::Rename => {
            let new = with_name(name, &args.new_name);
            renamed_report(
                call,
                TYPE,
                "type",
                &shown,
                &args.new_name,
                json!({"operation": "rename", "name": quoted_name(&new), "new_name": name.name}),
                type_probe(&new, true),
            )
        }
        TypeOperation::SetOwner => changed(
            format!("`{shown}` belongs to `{}` now", args.owner),
            undo_with(
                tool_call(
                    json!({"operation": "set_owner", "owner": field(before, "owner")}),
                    "hands it back to the old owner",
                ),
                "hand it back to the old owner",
            ),
        ),
        TypeOperation::Drop if before.is_empty() => {
            unchanged_report(&format!("there was no type `{shown}`"), type_probe(name, false))
        }
        TypeOperation::Drop => AddedReport::new(
            format!("dropped the type `{shown}`"),
            type_probe(name, false),
            undo_with(
                type_recreate_fields(name, before).and_then(|fields| tool_call(fields, "makes the same type again")),
                format!(
                    "make it again from details.dropped{}",
                    if args.cascade { GONE_WITH_CASCADE } else { "" }
                ),
            ),
        )
        .detail("dropped", Value::Object(before.clone())),
    }
}

pub(crate) async fn extension_before(call: &Call, args: &ExtensionArgs) -> JsonObject {
    read_state(
        call,
        &format!(
            "SELECT pg_catalog.jsonb_build_object('version', e.extversion, 'schema', n.nspname)::text FROM pg_catalog.pg_extension e JOIN pg_catalog.pg_namespace n ON n.oid = e.extnamespace WHERE e.extname = {}",
            quote_literal(args.name.trim())
        ),
        &args.transaction,
        args.dry_run,
    )
    .await
}

fn with_note(added_report: AddedReport, note: Option<&str>) -> AddedReport {
    match note {
        Some(note) => added_report.note(note),
        None => added_report,
    }
}

pub(crate) fn extension(call: &Call, args: &ExtensionArgs, before: &JsonObject) -> AddedReport {
    let name = args.name.trim();
    let there = |is_there: bool| {
        probe(
            format!(
                "SELECT (EXISTS (SELECT 1 FROM pg_catalog.pg_extension e WHERE e.extname = {}))::text",
                quote_literal(name)
            ),
            Some(if is_there { "true" } else { "false" }),
            "pg_extension shows the new state",
        )
    };
    let old_version = field(before, "version");
    match args.operation {
        ExtensionOperation::Create if !before.is_empty() => unchanged_report(
            &format!("the extension `{name}` was there already, at version {old_version}"),
            there(true),
        ),
        ExtensionOperation::Create | ExtensionOperation::ListAvailable => with_note(AddedReport::new(
            format!("installed the extension `{name}`"),
            there(true),
            drop_undo(call, EXTENSION, json!({"operation": "drop", "name": name}), "extension"),
        )
        .next(if name == "dblink" || name.ends_with("_fdw") {
            call_with(
                call,
                tool_specs::PG_FOREIGN_SERVER.name,
                json!({"operation": "create", "name": "SERVER_NAME", "wrapper": if name == "dblink" { "dblink_fdw" } else { name }}),
                "name the other server",
            )
        } else {
            call_with(
                call,
                tool_specs::PG_DESCRIBE.name,
                json!({"name": name, "target": "extension"}),
                "see what it brings",
            )
        }), super::super::ddl::types::extension_warning(name)),
        ExtensionOperation::Update => AddedReport::new(
            format!("updated the extension `{name}` from version {old_version}"),
            if args.version.trim().is_empty() {
                probe(
                    format!(
                        "SELECT (e.extversion = a.default_version)::text FROM pg_catalog.pg_extension e JOIN pg_catalog.pg_available_extensions a ON a.name = e.extname WHERE e.extname = {}",
                        quote_literal(name)
                    ),
                    Some("true"),
                    "pg_extension shows the newest version of this host",
                )
            } else {
                probe(
                    format!(
                        "SELECT e.extversion FROM pg_catalog.pg_extension e WHERE e.extname = {}",
                        quote_literal(name)
                    ),
                    Some(args.version.trim()),
                    "pg_extension shows the version",
                )
            },
            undo_with(
                call_with(
                    call,
                    EXTENSION,
                    json!({"operation": "update", "name": name, "version": old_version}),
                    "goes back when the extension brings a script for that",
                ),
                "few extensions bring a script for the way back; without one, the call says so and changes nothing",
            ),
        ),
        ExtensionOperation::Drop if before.is_empty() => {
            unchanged_report(&format!("there was no extension `{name}`"), there(false))
        }
        ExtensionOperation::Drop => AddedReport::new(
            format!("dropped the extension `{name}`"),
            there(false),
            undo_with(
                call_with(
                    call,
                    EXTENSION,
                    json!({"operation": "create", "name": name, "version": old_version, "schema": field(before, "schema")}),
                    "installs the same version again",
                ),
                format!(
                    "install it again{}",
                    if args.cascade { GONE_WITH_CASCADE } else { "" }
                ),
            ),
        ),
    }
}

fn published_parts_sql(features: crate::engine::Features) -> String {
    if !features.supports_publication_filters() {
        return "'parts', (SELECT pg_catalog.jsonb_agg(pg_catalog.jsonb_build_object('name', n.nspname || '.' || c.relname, 'sql', pg_catalog.format('TABLE %I.%I', n.nspname, c.relname), 'narrowed', false)) \
             FROM pg_catalog.pg_publication_rel r JOIN pg_catalog.pg_class c ON c.oid = r.prrelid JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace WHERE r.prpubid = p.oid)".to_owned();
    }
    let listed = if features.supports_publication_of_all_sequences() {
        " AND NOT r.prexcept"
    } else {
        ""
    };
    let generated = if features.supports_publication_generated_columns() {
        "p.pubgencols = 's'"
    } else {
        "false"
    };
    format!(
        "'generated_columns', {generated}, \
         'schemas', (SELECT pg_catalog.jsonb_agg(pg_catalog.quote_ident(n.nspname) ORDER BY n.nspname) FROM pg_catalog.pg_publication_namespace s JOIN pg_catalog.pg_namespace n ON n.oid = s.pnnspid WHERE s.pnpubid = p.oid), \
         'parts', (SELECT pg_catalog.jsonb_agg(pg_catalog.jsonb_build_object('name', n.nspname || '.' || c.relname, \
             'sql', pg_catalog.format('TABLE %I.%I', n.nspname, c.relname) \
                 || coalesce(' (' || (SELECT pg_catalog.string_agg(pg_catalog.quote_ident(a.attname), ', ' ORDER BY a.attnum) FROM pg_catalog.pg_attribute a WHERE a.attrelid = r.prrelid AND a.attnum = ANY (r.prattrs::int2[])) || ')', '') \
                 || coalesce(' WHERE (' || pg_catalog.pg_get_expr(r.prqual, r.prrelid) || ')', ''), \
             'narrowed', r.prattrs IS NOT NULL OR r.prqual IS NOT NULL) ORDER BY n.nspname, c.relname) \
             FROM pg_catalog.pg_publication_rel r JOIN pg_catalog.pg_class c ON c.oid = r.prrelid JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace WHERE r.prpubid = p.oid{listed})"
    )
}

fn published_tables(before: &JsonObject) -> Vec<&JsonObject> {
    before
        .get("parts")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_object)
        .collect()
}

fn published_parts(before: &JsonObject) -> Vec<String> {
    published_tables(before)
        .into_iter()
        .map(|part| field(part, "sql").to_owned())
        .chain(
            text_list(before, "schemas")
                .into_iter()
                .map(|schema| format!("TABLES IN SCHEMA {schema}")),
        )
        .collect()
}

pub(super) fn publication_definition(name: &str, before: &JsonObject) -> String {
    let mut parts = Vec::new();
    if is_on(before, "for_all_tables") {
        let left_out = text_list(before, "except_tables");
        parts.push(if left_out.is_empty() {
            "ALL TABLES".to_owned()
        } else {
            format!("ALL TABLES EXCEPT (TABLE {})", left_out.join(", "))
        });
    }
    if is_on(before, "for_all_sequences") {
        parts.push("ALL SEQUENCES".to_owned());
    }
    parts.extend(published_parts(before));
    let target = if parts.is_empty() {
        String::new()
    } else {
        format!(" FOR {}", parts.join(", "))
    };
    let mut options = vec![format!(
        "publish = {}",
        quote_literal(field(before, "publish"))
    )];
    if is_on(before, "root") {
        options.push("publish_via_partition_root = true".to_owned());
    }
    if is_on(before, "generated_columns") {
        options.push("publish_generated_columns = stored".to_owned());
    }
    format!(
        "CREATE PUBLICATION {}{target} WITH ({})",
        quote_identifier(name),
        options.join(", ")
    )
}

pub(super) fn beyond_the_tool(before: &JsonObject) -> Option<&'static str> {
    let is_everything = is_on(before, "for_all_tables") || is_on(before, "for_all_sequences");
    let is_narrowed = published_tables(before)
        .into_iter()
        .any(|part| is_on(part, "narrowed"));
    if is_narrowed {
        Some("a row filter or a column list")
    } else if !text_list(before, "schemas").is_empty() {
        Some("a whole schema")
    } else if !is_everything && published_tables(before).is_empty() {
        Some("a publication without a table")
    } else {
        None
    }
}

fn undo_by_statement(what: &str, statement: &str) -> Undo {
    no_undo(format!(
        "pg_publication cannot express {what}, and a call without it would publish something else, so none is offered; this statement brings it back, from a migration file with pg_migration_apply: {statement}"
    ))
}

fn dropped_with_a_filter(
    call: &Call,
    args: &PublicationArgs,
    before: &JsonObject,
) -> Option<String> {
    let names: Vec<String> = args
        .tables
        .iter()
        .filter_map(|table| crate::tools::ddl::scoped_name(call, "tables", table).ok())
        .map(|table| table.display())
        .collect();
    let dropped: Vec<&JsonObject> = published_tables(before)
        .into_iter()
        .filter(|part| names.iter().any(|name| name == field(part, "name")))
        .collect();
    dropped.iter().any(|part| is_on(part, "narrowed")).then(|| {
        let parts: Vec<&str> = dropped.iter().map(|part| field(part, "sql")).collect();
        format!(
            "ALTER PUBLICATION {} ADD {}",
            quote_identifier(&args.name),
            parts.join(", ")
        )
    })
}

pub(crate) async fn publication_before(call: &Call, args: &PublicationArgs) -> JsonObject {
    let tables = |filter: &str| {
        format!(
            "(SELECT pg_catalog.jsonb_agg(pg_catalog.format('%I.%I', n.nspname, c.relname) ORDER BY 1) FROM pg_catalog.pg_publication_rel r \
             JOIN pg_catalog.pg_class c ON c.oid = r.prrelid JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace WHERE r.prpubid = p.oid{filter})"
        )
    };
    let table_fields = if call
        .engine()
        .features()
        .supports_publication_of_all_sequences()
    {
        format!(
            "'for_all_sequences', p.puballsequences, 'tables', {}, 'except_tables', {}",
            tables(" AND NOT r.prexcept"),
            tables(" AND r.prexcept")
        )
    } else {
        format!("'tables', {}", tables(""))
    };
    let part_fields = published_parts_sql(call.engine().features());
    read_state(
        call,
        &format!(
            "SELECT pg_catalog.jsonb_build_object('for_all_tables', p.puballtables, 'owner', pg_catalog.pg_get_userbyid(p.pubowner), 'root', p.pubviaroot, \
             'publish', pg_catalog.concat_ws(', ', CASE WHEN p.pubinsert THEN 'insert' END, CASE WHEN p.pubupdate THEN 'update' END, CASE WHEN p.pubdelete THEN 'delete' END, CASE WHEN p.pubtruncate THEN 'truncate' END), \
             {table_fields}, {part_fields})::text \
             FROM pg_catalog.pg_publication p WHERE p.pubname = {}",
            quote_literal(&args.name)
        ),
        &args.transaction,
        args.dry_run,
    )
    .await
}

pub(crate) fn publication(call: &Call, args: &PublicationArgs, before: &JsonObject) -> AddedReport {
    let name = args.name.as_str();
    let tool_call = |fields: Value, reason: &str| {
        let mut fields = fields;
        if let Some(fields_map) = fields.as_object_mut() {
            fields_map
                .entry("name".to_owned())
                .or_insert_with(|| json!(name));
        }
        call_with(call, PUBLICATION, fields, reason)
    };
    let there = |name: &str, is_there: bool| {
        probe(
            format!(
                "SELECT (EXISTS (SELECT 1 FROM pg_catalog.pg_publication p WHERE p.pubname = {}))::text",
                quote_literal(name)
            ),
            Some(if is_there { "true" } else { "false" }),
            "pg_publication shows the new state",
        )
    };
    let refresh = "a subscriber sees the new tables after pg_subscription refresh on its side";
    let stops = "a table that is no longer in the publication stops replicating at once, and what changes in it from now on does not reach the subscriber, also not after it is added again";
    match args.operation {
        PublicationOperation::Create => with_note(AddedReport::new(
            format!("made the publication `{name}`"),
            there(name, true),
            drop_undo(
                call,
                PUBLICATION,
                json!({"operation": "drop", "name": name}),
                "publication",
            ),
        ), args.for_all_tables.then_some("it publishes every table of every schema, also those made later; UPDATE and DELETE fail on a published table that has no primary key and no other replica identity"))
        .next(call_with(
            call,
            tool_specs::PG_SUBSCRIPTION.name,
            json!({"operation": "create", "name": "SUBSCRIPTION_NAME", "connection": "host=HOST dbname=DATABASE user=USER", "publications": [name], "database": "THE_OTHER_DATABASE"}),
            "receive its changes in another database",
        )),
        PublicationOperation::SetAll => AddedReport::new(
            format!("the publication `{name}` publishes everything that this call names now"),
            there(name, true),
            undo_with(
                tool_call(
                    json!({
                        "operation": "set_all", "for_all_tables": is_on(before, "for_all_tables"),
                        "for_all_sequences": is_on(before, "for_all_sequences"),
                        "except_tables": text_list(before, "except_tables"),
                    }),
                    "publishes what it published before",
                )
                .filter(|_| is_on(before, "for_all_tables") || is_on(before, "for_all_sequences")),
                if is_on(before, "for_all_tables") || is_on(before, "for_all_sequences") {
                    "set what it published before".to_owned()
                } else {
                    format!("drop it and make it again as it was: {}", publication_definition(name, before))
                },
            ),
        )
        .note(refresh)
        .note(stops),
        PublicationOperation::AddTables => AddedReport::new(
            format!("added {} to the publication `{name}`", args.tables.join(", ")),
            there(name, true),
            undo_with(
                tool_call(json!({"operation": "drop_tables", "tables": args.tables}), "takes them out again"),
                "take the tables out again",
            ),
        )
        .note(refresh),
        PublicationOperation::DropTables => AddedReport::new(
            format!("took {} out of the publication `{name}`", args.tables.join(", ")),
            there(name, true),
            dropped_with_a_filter(call, args, before).map_or_else(
                || {
                    undo_with(
                        tool_call(json!({"operation": "add_tables", "tables": args.tables}), "adds them again"),
                        "add the tables again",
                    )
                },
                |statement| undo_by_statement("a row filter or a column list", &statement),
            ),
        )
        .note(stops),
        PublicationOperation::SetTables => AddedReport::new(
            format!("the publication `{name}` has these tables now: {}", args.tables.join(", ")),
            there(name, true),
            match beyond_the_tool(before) {
                Some(_) if published_parts(before).is_empty() => {
                    no_undo("it held no table before; drop_tables takes out the ones it has now")
                }
                Some(what) => undo_by_statement(
                    what,
                    &format!(
                        "ALTER PUBLICATION {} SET {}",
                        quote_identifier(name),
                        published_parts(before).join(", ")
                    ),
                ),
                None => undo_with(
                    tool_call(
                        json!({"operation": "set_tables", "tables": text_list(before, "tables")}),
                        "sets the old tables",
                    ),
                    "set the old tables again",
                ),
            },
        )
        .note(refresh)
        .note(stops),
        PublicationOperation::Rename => renamed_report(
            call,
            PUBLICATION,
            "publication",
            name,
            &args.new_name,
            json!({"operation": "rename", "name": args.new_name, "new_name": name}),
            there(&args.new_name, true),
        )
        .note("a subscription keeps asking for the old name; change it there with pg_subscription set_publications"),
        PublicationOperation::SetOwner => AddedReport::new(
            format!("the publication `{name}` belongs to `{}` now", args.owner),
            probe(
                format!(
                    "SELECT pg_catalog.pg_get_userbyid(p.pubowner)::text FROM pg_catalog.pg_publication p WHERE p.pubname = {}",
                    quote_literal(name)
                ),
                Some(&args.owner),
                "pg_publication shows the new owner",
            ),
            undo_with(
                tool_call(
                    json!({"operation": "set_owner", "owner": field(before, "owner")}),
                    "hands it back to the old owner",
                ),
                "hand it back to the old owner",
            ),
        ),
        PublicationOperation::Drop if before.is_empty() => {
            unchanged_report(&format!("there was no publication `{name}`"), there(name, false))
        }
        PublicationOperation::Drop => AddedReport::new(
            format!("dropped the publication `{name}`"),
            there(name, false),
            match beyond_the_tool(before).or_else(|| {
                is_on(before, "generated_columns").then_some("the publishing of generated columns")
            }) {
                Some(what) => undo_by_statement(what, &publication_definition(name, before)),
                None => undo_with(
                    tool_call(
                        json!({
                            "operation": "create", "for_all_tables": is_on(before, "for_all_tables"),
                            "for_all_sequences": is_on(before, "for_all_sequences"),
                            "except_tables": text_list(before, "except_tables"),
                            "tables": text_list(before, "tables"), "publish": field(before, "publish"),
                            "publish_via_partition_root": if is_on(before, "root") { "on" } else { "" },
                        }),
                        "makes it again",
                    ),
                    "make it again; its subscribers stop with an error until then",
                ),
            },
        )
        .detail("before", json!(publication_definition(name, before))),
    }
}

fn comment_sql(call: &Call, name: Option<&QualifiedName>, args: &CommentArgs) -> Option<String> {
    let member = quote_literal(args.member.trim());
    let plain = quote_literal(args.name.trim());
    let comment_query = |oid: String, catalog: &str| {
        Some(format!(
            "SELECT pg_catalog.obj_description({oid}, '{catalog}')"
        ))
    };
    let shared = |oid: String, catalog: &str| {
        Some(format!(
            "SELECT pg_catalog.shobj_description({oid}, '{catalog}')"
        ))
    };
    let on_table = |catalog: &str, name_column: &str, table_column: &str| {
        name.map(|table| {
            format!(
                "SELECT pg_catalog.obj_description(o.oid, '{catalog}') FROM pg_catalog.{catalog} o WHERE o.{name_column} = {member} AND o.{table_column} = {}",
                relation_oid_sql(table)
            )
        })
    };
    match args.target {
        CommentTarget::Table
        | CommentTarget::Index
        | CommentTarget::View
        | CommentTarget::MaterializedView
        | CommentTarget::Sequence => comment_query(relation_oid_sql(name?), "pg_class"),
        CommentTarget::Column => name.map(|table| {
            format!(
                "SELECT pg_catalog.col_description(a.attrelid, a.attnum) FROM pg_catalog.pg_attribute a WHERE a.attrelid = {} AND a.attname = {member}",
                relation_oid_sql(table)
            )
        }),
        CommentTarget::Function | CommentTarget::Procedure => {
            let signature = format!("{}({})", name?.sql(), args.argument_types.join(", "));
            comment_query(
                format!("pg_catalog.to_regprocedure({})::oid", quote_literal(&signature)),
                "pg_proc",
            )
        }
        CommentTarget::Type | CommentTarget::Domain => comment_query(
            format!("pg_catalog.to_regtype({})::oid", quote_literal(&name?.sql())),
            "pg_type",
        ),
        CommentTarget::Constraint => on_table("pg_constraint", "conname", "conrelid"),
        CommentTarget::Trigger => on_table("pg_trigger", "tgname", "tgrelid"),
        CommentTarget::Policy => on_table("pg_policy", "polname", "polrelid"),
        CommentTarget::Schema => {
            let schema = match args.name.trim() {
                "" => call.settings().schema.value.clone(),
                named => named.to_owned(),
            };
            comment_query(
                format!(
                    "(SELECT n.oid FROM pg_catalog.pg_namespace n WHERE n.nspname = {})",
                    quote_literal(&schema)
                ),
                "pg_namespace",
            )
        }
        CommentTarget::Role => shared(
            format!("(SELECT r.oid FROM pg_catalog.pg_roles r WHERE r.rolname = {plain})"),
            "pg_authid",
        ),
        CommentTarget::Extension => comment_query(
            format!("(SELECT e.oid FROM pg_catalog.pg_extension e WHERE e.extname = {plain})"),
            "pg_extension",
        ),
        CommentTarget::Database => shared(
            "(SELECT d.oid FROM pg_catalog.pg_database d WHERE d.datname = pg_catalog.current_database())"
                .to_owned(),
            "pg_database",
        ),
    }
}

pub(crate) async fn comment_before(
    call: &Call,
    name: Option<&QualifiedName>,
    args: &CommentArgs,
) -> Option<String> {
    if args.dry_run {
        return None;
    }
    fetch_text(call, &comment_sql(call, name, args)?, &args.transaction)
        .await
        .ok()
        .flatten()
}

pub(crate) fn comment(
    call: &Call,
    name: Option<&QualifiedName>,
    args: &CommentArgs,
    before: Option<&str>,
) -> AddedReport {
    let expected_comment = (!args.comment.is_empty()).then_some(args.comment.as_str());
    let check = comment_sql(call, name, args).map_or_else(
        || known_check(true, "PostgreSQL ended the statement without an error"),
        |sql| {
            probe(
                sql,
                expected_comment,
                "the catalog holds the comment as it was sent",
            )
        },
    );
    let mut fields = json!({
        "target": args.target, "name": args.name, "member": args.member,
        "argument_types": args.argument_types,
    });
    if let Some(fields_map) = fields.as_object_mut() {
        fields_map.insert("comment".to_owned(), json!(before.unwrap_or_default()));
    }
    let undo_fields = next_call(call, COMMENT, fields, "sets the old comment");
    AddedReport::new(
        if expected_comment.is_some() {
            "set the comment".to_owned()
        } else {
            "removed the comment".to_owned()
        },
        check,
        undo_with(undo_fields, "set the old comment again"),
    )
}
