pub(super) mod index;
pub(super) mod rights;
pub(super) mod roles;
pub(super) mod routine;
pub(super) mod rows;
pub(super) mod table;
#[cfg(test)]
mod typed_calls;
pub(super) mod types;

use rmcp::model::JsonObject;
use serde_json::{Value, json};

use super::change::{
    AddedReport, Proof, TypedCall, Undo, fetch_text, next_call, no_undo, probe, undo_with,
};
use super::listing::{field, is_on, text_list};
use super::{Call, ToolFailure};
use crate::render::{QualifiedName, quote_literal};
use crate::tool_specs;

const UNREAD: &str = "unread";
pub(super) const GONE_WITH_CASCADE: &str =
    "; what CASCADE dropped beside it does not come back with this call";

pub(super) async fn read_state(
    call: &Call,
    sql: &str,
    transaction: &str,
    is_skipped: bool,
) -> JsonObject {
    if is_skipped {
        return JsonObject::new();
    }
    match fetch_text(call, sql, transaction).await {
        Ok(Some(text)) => serde_json::from_str::<Value>(&text)
            .ok()
            .and_then(|value| value.as_object().cloned())
            .unwrap_or_default(),
        Ok(None) => JsonObject::new(),
        Err(error) => {
            tracing::warn!(%error, "the state before a change could not be read");
            JsonObject::from_iter([(UNREAD.to_owned(), Value::Bool(true))])
        }
    }
}

pub(super) fn unless_unread(added_report: AddedReport, before: &JsonObject) -> AddedReport {
    if !before.contains_key(UNREAD) {
        return added_report;
    }
    AddedReport::new(
        "the statement ran to its end",
        super::change::known_check(true, "PostgreSQL ended the statement without an error"),
        no_undo("the state before could not be read, so OwnPG knows no call that brings it back"),
    )
}

pub(super) fn without_empty_fields(fields: Value) -> Value {
    let mut kept = fields.as_object().cloned().unwrap_or_default();
    kept.retain(|_, field_value| match field_value {
        Value::Null => false,
        Value::String(text) => !text.is_empty(),
        Value::Array(items) => !items.is_empty(),
        Value::Bool(is_set) => *is_set,
        _ => true,
    });
    Value::Object(kept)
}

pub(super) fn call_with(call: &Call, tool: &str, fields: Value, reason: &str) -> Option<TypedCall> {
    next_call(call, tool, without_empty_fields(fields), reason)
}

fn relation_oid_sql(name: &QualifiedName) -> String {
    format!(
        "(SELECT c.oid FROM pg_catalog.pg_class c JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace WHERE n.nspname = {} AND c.relname = {})",
        quote_literal(&name.schema),
        quote_literal(&name.name)
    )
}

pub(super) fn relation_probe(name: &QualifiedName, is_there: bool) -> Proof {
    probe(
        format!("SELECT ({} IS NOT NULL)::text", relation_oid_sql(name)),
        Some(if is_there { "true" } else { "false" }),
        format!(
            "pg_class {} `{}.{}`",
            if is_there { "lists" } else { "no longer lists" },
            name.schema,
            name.name
        ),
    )
}

pub(super) fn with_name(name: &QualifiedName, new_name: &str) -> QualifiedName {
    QualifiedName {
        schema: name.schema.clone(),
        name: new_name.to_owned(),
    }
}

pub(super) fn quoted_name(name: &QualifiedName) -> String {
    name.sql()
}

pub(super) fn unchanged_report(what: &str, check: Proof) -> AddedReport {
    AddedReport::new(
        format!("nothing changed: {what}"),
        check,
        no_undo("nothing changed, so there is nothing to undo"),
    )
}

pub(super) fn renamed_report(
    call: &Call,
    tool: &'static str,
    kind: &str,
    old_name: &str,
    new_name: &str,
    undo_fields: Value,
    check: Proof,
) -> AddedReport {
    AddedReport::new(
        format!("renamed the {kind} `{old_name}` to `{new_name}`"),
        check,
        undo_with(
            call_with(call, tool, undo_fields, "gives it the old name again"),
            "rename it back",
        ),
    )
}

pub(super) fn describe_call(call: &Call, name: &QualifiedName) -> Option<TypedCall> {
    call_with(
        call,
        tool_specs::PG_DESCRIBE.name,
        json!({"name": quoted_name(name)}),
        "see it as it is now",
    )
}

fn drop_undo(call: &Call, tool: &str, arguments: Value, what: &str) -> Undo {
    undo_with(
        call_with(call, tool, arguments, "drops what this call made"),
        format!("drop the {what} again"),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::render::verify;

    fn json_object(document: Value) -> JsonObject {
        document.as_object().cloned().unwrap()
    }

    fn name(text: &str) -> QualifiedName {
        QualifiedName {
            schema: "app".to_owned(),
            name: text.to_owned(),
        }
    }

    #[test]
    fn a_dropped_constraint_is_added_again_only_when_every_part_can_be_said() {
        let constraint_state = json_object(json!({
            "name": "people_town", "kind": "f", "definition": "FOREIGN KEY (town) REFERENCES app.towns(id) ON DELETE SET NULL",
            "deferrable": true, "deferred": false, "validated": false, "columns": ["town"],
            "references": "app.towns", "references_columns": ["id"], "on_delete": "n", "on_update": "a", "match": "s"
        }));
        let again = table::constraint_recreate_fields(&name("people"), &constraint_state).unwrap();
        assert_eq!(again["kind"], "foreign_key");
        assert_eq!(again["on_delete"], "set_null");
        assert_eq!(again["on_update"], "unset");
        assert_eq!(again["not_valid"], true);
        let args: crate::tools::ddl::table::ConstraintArgs =
            serde_json::from_value(without_empty_fields(again)).unwrap();
        assert_eq!(args.references_columns, ["id"]);
        for definition in ["PRIMARY KEY (id) INCLUDE (a)", "CHECK (a > 0) NOT ENFORCED"] {
            let mut odd = constraint_state.clone();
            odd.insert("definition".to_owned(), json!(definition));
            assert!(table::constraint_recreate_fields(&name("people"), &odd).is_none());
        }
    }

    #[test]
    fn a_dropped_index_view_trigger_type_role_and_routine_give_arguments_the_tool_takes() {
        let index = json_object(json!({
            "plain": true, "method": "gin", "table": "app.t", "columns": ["a DESC", "lower(b)"], "unique": false,
            "include": null, "where": "a > 1", "definition": "CREATE INDEX i ON app.t"
        }));
        let index = index::index_recreate_fields(&name("i"), &index).unwrap();
        serde_json::from_value::<crate::tools::ddl::index::IndexArgs>(without_empty_fields(index))
            .unwrap();
        let odd = json_object(json!({"plain": false, "method": "btree"}));
        assert!(index::index_recreate_fields(&name("i"), &odd).is_none());
        let view = json_object(
            json!({"kind": "v", "query": " SELECT 1;", "options": ["security_invoker=true"]}),
        );
        let view = index::view_recreate_fields(&name("v"), &view, true);
        assert_eq!(view["query"], "SELECT 1");
        assert_eq!(view["security_invoker"], true);
        let trigger =
            json_object(json!({"plain": true, "type": 1 | 2 | 4 | 16, "function": "app.f"}));
        let trigger = routine::trigger_recreate_fields(&name("t"), "x", &trigger).unwrap();
        assert_eq!(trigger["events"], json!(["insert", "update"]));
        assert_eq!(trigger["timing"], "before");
        assert_eq!(trigger["for_each_row"], true);
        let mood = json_object(json!({"kind": "e", "labels": ["good", "bad"]}));
        let mood = types::type_recreate_fields(&name("mood"), &mood).unwrap();
        assert_eq!(mood["labels"], json!(["good", "bad"]));
        let role = json_object(json!({
            "can_login": true, "superuser": false, "inherit": true, "connection_limit": "-1", "valid_until": "infinity", "member_of": ["g"]
        }));
        let role = roles::role_recreate_fields("r", &role);
        assert_eq!(
            role,
            json!({"operation": "create", "name": "r", "can_login": "on", "in_roles": ["g"]})
        );
        let routine = json_object(json!({
            "plain": true, "kind": "function", "language": "sql", "body": "SELECT $1", "returns": "integer", "volatility": "stable",
            "parallel": "safe", "strict": true, "arguments": [{"name": "a", "data_type": "integer", "mode": "in"}]
        }));
        let routine = routine::routine_recreate_fields("app.f", &routine, false).unwrap();
        assert_eq!(routine["strict"], "on");
        serde_json::from_value::<crate::tools::ddl::routine::RoutineArgs>(without_empty_fields(
            routine,
        ))
        .unwrap();
        let table_result =
            json_object(json!({"plain": true, "kind": "function", "returns": "TABLE(a integer)"}));
        assert!(routine::routine_recreate_fields("app.f", &table_result, false).is_none());
    }

    #[test]
    fn a_publication_that_the_tool_cannot_express_is_given_back_as_a_statement() {
        let part = |sql: &str, is_narrowed: bool| json!({"name": "app.people", "sql": sql, "narrowed": is_narrowed});
        let plain = json_object(json!({
            "for_all_tables": false, "publish": "insert, update", "root": false,
            "tables": ["app.people"], "parts": [part("TABLE app.people", false)]
        }));
        assert_eq!(types::beyond_the_tool(&plain), None);
        let mut narrowed = plain.clone();
        narrowed.insert(
            "parts".to_owned(),
            json!([part(
                "TABLE app.people (id, town) WHERE ((tenant = 7))",
                true
            )]),
        );
        assert!(types::beyond_the_tool(&narrowed).is_some());
        let definition = types::publication_definition("Out", &narrowed);
        assert_eq!(
            definition,
            "CREATE PUBLICATION \"Out\" FOR TABLE app.people (id, town) WHERE ((tenant = 7)) WITH (publish = 'insert, update')"
        );
        let mut of_a_schema = plain.clone();
        of_a_schema.insert("schemas".to_owned(), json!(["sales"]));
        assert_eq!(types::beyond_the_tool(&of_a_schema), Some("a whole schema"));
        let empty = json_object(json!({"publish": "insert", "parts": null}));
        assert!(types::beyond_the_tool(&empty).is_some());
        let everything = json_object(json!({"for_all_tables": true, "publish": "insert"}));
        assert_eq!(types::beyond_the_tool(&everything), None);
        for state in [&plain, &narrowed, &of_a_schema, &empty, &everything] {
            let definition = types::publication_definition("p", state);
            assert!(
                verify(&definition, &["CreatePublicationStmt"]).is_ok(),
                "{definition}"
            );
        }
    }

    #[test]
    fn a_half_done_detach_says_who_left_it_and_how_it_ends() {
        for is_by_this_call in [false, true] {
            let note = table::pending_detach_note("app.days", "app.days_one", is_by_this_call);
            assert!(note.contains("finish_detach"), "{note}");
            assert_eq!(note.contains("earlier"), !is_by_this_call, "{note}");
        }
    }

    #[test]
    fn a_half_built_index_is_built_again_and_a_copy_of_a_rebuild_is_only_dropped() {
        let left = |text: &str, is_leftover: bool| index::invalid_index(name(text), is_leftover);
        let known = [left("old", false)];
        let found = || vec![left("old", false), left("i_ccnew", true), left("i", false)];
        let new_ones = index::left_by_this_call(found(), &known, None);
        assert_eq!(new_ones, [left("i_ccnew", true), left("i", false)]);
        let named = index::left_by_this_call(found(), &known, Some(&name("old")));
        assert_eq!(named.len(), 3);
        let notes = index::left_notes(&new_ones);
        assert_eq!(notes.len(), 2, "{notes:?}");
        assert!(notes[0].contains("i_ccnew") && notes[0].contains("drop each one"));
        assert!(notes[1].contains("build them again"), "{notes:?}");
        assert_eq!(index::left_notes(&new_ones[1..]).len(), 1);
        let table = name("t");
        for place in [
            index::IndexPlace::Table(&table),
            index::IndexPlace::BesideIndex(&table),
            index::IndexPlace::Schema("app"),
        ] {
            let (schema, sql) = index::invalid_indexes_in(place);
            assert_eq!(schema, "app");
            assert!(verify(&sql, &["SelectStmt"]).is_ok(), "{place:?}");
        }
    }

    #[test]
    fn a_probe_reads_the_catalog_only() {
        let Proof::Probe(found) = relation_probe(&name("it's"), true) else {
            panic!("a probe is expected");
        };
        assert_eq!(found.expected.as_deref(), Some("true"));
        let parsed = verify(&found.sql, &["SelectStmt"]).unwrap();
        assert_eq!(parsed.class, crate::classify::StatementClass::Read);
        let same = unchanged_report("the table was there", relation_probe(&name("t"), true));
        assert!(same.undo.call.is_none());
    }
}
