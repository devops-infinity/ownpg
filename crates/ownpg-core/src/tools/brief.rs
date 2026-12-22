use std::sync::Arc;

use rmcp::model::{JsonObject, Tool, ToolAnnotations};
use serde_json::Value;

use crate::tool_specs::ToolSpec;

const RUN_ONCE_TEXT: &str = "Same key, same answer: makes a retry safe.";
const UNSET: &str = "unset";

pub(super) fn brief(spec: &ToolSpec, full: &Tool) -> Tool {
    Tool::new(
        spec.name,
        crate::tool_summaries::summary(spec.name),
        Arc::new(short_input_schema(&full.input_schema)),
    )
    .with_title(spec.title)
    .with_annotations(annotations(spec))
}

fn annotations(spec: &ToolSpec) -> ToolAnnotations {
    let hints = ToolAnnotations::new()
        .read_only(spec.is_read_only)
        .open_world(false);
    if spec.is_read_only {
        return hints;
    }
    let hints = hints.destructive(spec.is_destructive);
    if spec.is_repeat_safe {
        hints.idempotent(true)
    } else {
        hints
    }
}

fn short_input_schema(full: &JsonObject) -> JsonObject {
    let no_definitions = JsonObject::new();
    let definitions = full
        .get("$defs")
        .and_then(Value::as_object)
        .unwrap_or(&no_definitions);
    let mut schema = shortened(full, definitions);
    if let Some(properties) = schema.get_mut("properties").and_then(Value::as_object_mut) {
        for (name, text) in [
            (super::run_once::ARGUMENT, Some(RUN_ONCE_TEXT)),
            (super::DATABASE_ARGUMENT, None),
            (super::SCHEMA_ARGUMENT, None),
            ("transaction", None),
            ("dry_run", None),
            ("confirm", None),
            ("timeout_seconds", None),
        ] {
            let Some(property) = properties.get_mut(name).and_then(Value::as_object_mut) else {
                continue;
            };
            match text {
                Some(text) => {
                    property.insert("description".to_owned(), Value::from(text));
                }
                None => {
                    property.remove("description");
                }
            }
        }
    }
    if let Some(properties) = schema.get_mut("properties").and_then(Value::as_object_mut) {
        for property in properties.values_mut().filter_map(Value::as_object_mut) {
            let repeats_the_name = property
                .get("description")
                .and_then(Value::as_str)
                .is_some_and(repeats_the_name);
            if repeats_the_name {
                property.remove("description");
            }
        }
    }
    schema.insert("additionalProperties".to_owned(), Value::Bool(false));
    schema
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
            Value::Object(short_input_schema(full.as_object().unwrap())),
            json!({
                "type": "object",
                "additionalProperties": false,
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
                hints.read_only_hint,
                Some(route.spec.is_read_only),
                "{name}"
            );
            assert_eq!(hints.open_world_hint, Some(false), "{name}");
            assert_eq!(
                hints.destructive_hint,
                (!route.spec.is_read_only).then_some(route.spec.is_destructive),
                "{name}"
            );
            assert!(route.brief.output_schema.is_none(), "{name}");
        }
    }
}
