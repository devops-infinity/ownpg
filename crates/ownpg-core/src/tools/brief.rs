use std::sync::Arc;

use rmcp::model::{JsonObject, Tool, ToolAnnotations};
use serde_json::Value;

use crate::tool_specs::ToolSpec;

const EXPLAINED_TOOLS: [&str; 29] = [
    "pg_backup_run",
    "pg_column",
    "pg_constraint",
    "pg_count",
    "pg_database",
    "pg_delete",
    "pg_describe",
    "pg_dump",
    "pg_explain",
    "pg_grant",
    "pg_guide",
    "pg_index",
    "pg_insert",
    "pg_list_objects",
    "pg_migration_apply",
    "pg_migration_create",
    "pg_migration_plan",
    "pg_migration_status",
    "pg_migration_undo",
    "pg_privileges",
    "pg_restore",
    "pg_role",
    "pg_run_query",
    "pg_run_write",
    "pg_settings",
    "pg_table",
    "pg_transaction",
    "pg_triage",
    "pg_update",
];
const PLAIN_ARGUMENTS: [&str; 22] = [
    super::run_once::ARGUMENT,
    super::DATABASE_ARGUMENT,
    super::SCHEMA_ARGUMENT,
    "transaction",
    "dry_run",
    "confirm",
    "timeout_seconds",
    "row_cap",
    "cursor",
    "owner",
    "if_exists",
    "if_not_exists",
    "jobs",
    "compress",
    "locale",
    "encoding",
    "tablespace",
    "savepoint",
    "handle",
    "format",
    "sql",
    "buffers",
];
const UNSET: &str = "unset";

pub(super) fn brief(spec: &ToolSpec, full: &Tool) -> Tool {
    Tool::new(
        spec.name,
        crate::tool_summaries::summary(spec.name),
        Arc::new(short_input_schema(
            &full.input_schema,
            EXPLAINED_TOOLS.contains(&spec.name),
        )),
    )
    .with_annotations(annotations(spec))
}

fn annotations(spec: &ToolSpec) -> ToolAnnotations {
    let mut hints = ToolAnnotations::new().open_world(false);
    if spec.is_read_only {
        return hints.read_only(true);
    }
    if !spec.is_destructive {
        hints = hints.destructive(false);
    }
    if spec.is_repeat_safe {
        hints = hints.idempotent(true);
    }
    hints
}

fn short_input_schema(full: &JsonObject, is_explained: bool) -> JsonObject {
    let no_definitions = JsonObject::new();
    let definitions = full
        .get("$defs")
        .and_then(Value::as_object)
        .unwrap_or(&no_definitions);
    let mut schema = shortened(full, definitions);
    let properties = schema
        .get_mut("properties")
        .and_then(Value::as_object_mut)
        .into_iter()
        .flatten();
    for (name, property) in properties {
        if !is_explained {
            remove_texts(property);
        } else if let Some(property) = property.as_object_mut() {
            let is_plain = PLAIN_ARGUMENTS.contains(&name.as_str())
                || property
                    .get("description")
                    .and_then(Value::as_str)
                    .is_some_and(repeats_the_name);
            if is_plain {
                property.remove("description");
            }
        }
    }
    schema
}

fn remove_texts(node: &mut Value) {
    let Value::Object(schema) = node else {
        return;
    };
    schema.remove("description");
    for inner in schema
        .get_mut("properties")
        .and_then(Value::as_object_mut)
        .into_iter()
        .flat_map(|properties| properties.values_mut())
    {
        remove_texts(inner);
    }
    for key in ["items", "additionalProperties"] {
        if let Some(inner) = schema.get_mut(key) {
            remove_texts(inner);
        }
    }
    for key in ["anyOf", "oneOf", "allOf"] {
        for choice in schema
            .get_mut(key)
            .and_then(Value::as_array_mut)
            .into_iter()
            .flatten()
        {
            remove_texts(choice);
        }
    }
}

fn repeats_the_name(text: &str) -> bool {
    text.starts_with("rename: the new ")
        || text.ends_with(" name, optionally schema-qualified.")
        || (text.ends_with(" name.") && text.split_whitespace().count() <= 3)
}

fn shortened(schema: &JsonObject, definitions: &JsonObject) -> JsonObject {
    let mut whole = schema.clone();
    let named = whole
        .remove("$ref")
        .and_then(|name| name.as_str().map(str::to_owned))
        .and_then(|name| {
            definitions
                .get(name.trim_start_matches("#/$defs/"))
                .cloned()
        });
    if let Some(Value::Object(definition)) = named {
        for (key, definition_value) in definition {
            whole.entry(key).or_insert(definition_value);
        }
    }
    for key in ["$schema", "$defs", "format", "title"] {
        whole.remove(key);
    }
    if whole.get("default").is_some_and(says_nothing) {
        whole.remove("default");
    }
    if whole.get("minimum").and_then(Value::as_f64) == Some(0.0) {
        whole.remove("minimum");
    }
    if whole.get("additionalProperties") == Some(&Value::Bool(false)) {
        whole.remove("additionalProperties");
    }
    if let Some(Value::Array(values)) = whole.get_mut("enum") {
        values.retain(|definition_value| definition_value != UNSET);
        whole.remove("type");
    }
    if let Some(Value::Object(properties)) = whole.get_mut("properties") {
        for property in properties.values_mut() {
            shorten(property, definitions);
        }
    }
    for key in ["items", "additionalProperties"] {
        if let Some(inner) = whole.get_mut(key) {
            shorten(inner, definitions);
        }
    }
    for key in ["anyOf", "oneOf", "allOf"] {
        if let Some(Value::Array(choices)) = whole.get_mut(key) {
            for choice in choices {
                shorten(choice, definitions);
            }
        }
    }
    whole
}

fn shorten(node: &mut Value, definitions: &JsonObject) {
    if let Value::Object(schema) = node {
        *schema = shortened(schema, definitions);
    }
}

fn says_nothing(default: &Value) -> bool {
    match default {
        Value::Null | Value::Bool(false) => true,
        Value::String(text) => text.is_empty() || text == UNSET,
        Value::Array(items) => items.is_empty(),
        Value::Object(fields) => fields.is_empty(),
        Value::Bool(true) | Value::Number(_) => false,
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use serde_json::json;

    use super::*;
    use crate::tools::all_routes;

    #[test]
    fn a_short_schema_keeps_every_argument_choice_and_requirement() {
        for route in all_routes().unwrap() {
            let name = route.spec.name;
            let full = Value::Object((*route.tool.input_schema).clone());
            let brief = Value::Object((*route.brief.input_schema).clone());
            let arguments = |schema: &Value| -> BTreeSet<String> {
                schema["properties"]
                    .as_object()
                    .map(|held| held.keys().cloned().collect())
                    .unwrap_or_default()
            };
            assert_eq!(arguments(&full), arguments(&brief), "{name}");
            assert_eq!(full["required"], brief["required"], "{name}");
            let text = brief.to_string();
            assert!(!text.contains("$ref") && !text.contains("$defs"), "{name}");
            for (kind, definition) in full["$defs"].as_object().into_iter().flatten() {
                let choices = definition["enum"].as_array().into_iter().flatten();
                for choice in choices.filter(|choice| **choice != UNSET) {
                    assert!(text.contains(&choice.to_string()), "{name} {kind} {choice}");
                }
            }
        }
    }

    #[test]
    fn a_property_with_the_name_of_a_keyword_stays() {
        let full = json!({
            "$schema": "x", "$defs": {
                "Toggle": {"enum": ["unset", "on", "off"], "type": "string"},
                "Column": {"type": "object", "additionalProperties": false, "properties": {
                    "default": {"type": "string", "default": ""}, "format": {"type": "string"}, "title": {"type": "string"}
                }}
            },
            "type": "object",
            "properties": {
                "columns": {"type": "array", "items": {"$ref": "#/$defs/Column"}, "default": []},
                "cascade": {"$ref": "#/$defs/Toggle", "default": "unset", "description": "Why."},
                "timeout_seconds": {"type": "integer", "format": "uint64", "minimum": 0, "default": 600}
            },
            "required": ["columns"]
        });
        assert_eq!(
            Value::Object(short_input_schema(full.as_object().unwrap(), true)),
            json!({
                "type": "object",
                "required": ["columns"],
                "properties": {
                    "columns": {"type": "array", "items": {"type": "object", "properties": {
                        "default": {"type": "string"}, "format": {"type": "string"}, "title": {"type": "string"}
                    }}},
                    "cascade": {"enum": ["on", "off"], "description": "Why."},
                    "timeout_seconds": {"type": "integer", "default": 600}
                }
            })
        );
        let bare = Value::Object(short_input_schema(full.as_object().unwrap(), false));
        assert_eq!(
            bare["properties"]["cascade"],
            json!({"enum": ["on", "off"]})
        );
    }

    #[test]
    fn an_explained_tool_exists_and_the_others_name_no_argument_text() {
        let routes = all_routes().unwrap();
        for name in EXPLAINED_TOOLS {
            assert!(routes.iter().any(|route| route.spec.name == name), "{name}");
        }
        for route in &routes {
            let texts = Value::Object((*route.brief.input_schema).clone())
                .to_string()
                .matches("\"description\":\"")
                .count();
            let is_explained = EXPLAINED_TOOLS.contains(&route.spec.name);
            assert!(is_explained || texts == 0, "{}", route.spec.name);
        }
    }

    #[test]
    fn a_text_goes_only_when_the_argument_says_the_same() {
        for text in [
            "rename: the new table name.",
            "Table name, optionally schema-qualified.",
            "Role name.",
        ] {
            assert!(repeats_the_name(text), "{text}");
        }
        for text in [
            "copy and rename: the new name.",
            "Whole number as text; empty leaves it unset.",
            "Index name. Optional for create; PostgreSQL names it otherwise.",
        ] {
            assert!(!repeats_the_name(text), "{text}");
        }
    }

    #[test]
    fn every_tool_has_a_summary_and_its_hints() {
        for route in all_routes().unwrap() {
            let name = route.spec.name;
            let summary = crate::tool_summaries::summary(name);
            assert!((20..=320).contains(&summary.len()), "{name}");
            assert!(summary.ends_with('.'), "{name}");
            let hints = route.brief.annotations.as_ref().unwrap();
            assert_eq!(
                hints.read_only_hint.unwrap_or(false),
                route.spec.is_read_only,
                "{name}"
            );
            assert_eq!(hints.open_world_hint, Some(false), "{name}");
            assert_eq!(
                !route.spec.is_read_only && hints.destructive_hint.unwrap_or(true),
                !route.spec.is_read_only && route.spec.is_destructive,
                "{name}"
            );
            assert!(route.brief.output_schema.is_none(), "{name}");
        }
    }
}
