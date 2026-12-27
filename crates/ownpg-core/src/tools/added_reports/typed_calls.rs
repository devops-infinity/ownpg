use std::collections::BTreeMap;

use serde_json::Value;

struct Source {
    file: &'static str,
    text: &'static str,
    wrappers: &'static [(&'static str, &'static str)],
}

const SOURCES: &[Source] = &[
    Source {
        file: "database.rs",
        text: include_str!("../database.rs"),
        wrappers: &[],
    },
    Source {
        file: "subscription.rs",
        text: include_str!("../subscription.rs"),
        wrappers: &[("change_call(", "pg_subscription")],
    },
    Source {
        file: "replication_slot.rs",
        text: include_str!("../replication_slot.rs"),
        wrappers: &[("slot_call(", "pg_replication_slot")],
    },
    Source {
        file: "foreign.rs",
        text: include_str!("../foreign.rs"),
        wrappers: &[
            ("server_call(", "pg_foreign_server"),
            ("mapping_call(", "pg_user_mapping"),
            ("table_call(", "pg_foreign_table"),
            ("fn create_fields(", "pg_foreign_table"),
        ],
    },
    Source {
        file: "tablespace.rs",
        text: include_str!("../tablespace.rs"),
        wrappers: &[("tablespace_call(", "pg_tablespace")],
    },
    Source {
        file: "maintenance.rs",
        text: include_str!("../maintenance.rs"),
        wrappers: &[],
    },
    Source {
        file: "statistics.rs",
        text: include_str!("../statistics.rs"),
        wrappers: &[("statistics_call(", "pg_statistics")],
    },
    Source {
        file: "cluster.rs",
        text: include_str!("../cluster.rs"),
        wrappers: &[],
    },
    Source {
        file: "schema.rs",
        text: include_str!("../schema.rs"),
        wrappers: &[("change_schema(", "pg_schema")],
    },
    Source {
        file: "added_reports/mod.rs",
        text: include_str!("mod.rs"),
        wrappers: &[],
    },
    Source {
        file: "added_reports/index.rs",
        text: include_str!("index.rs"),
        wrappers: &[
            ("fn index_recreate_fields(", "pg_index"),
            ("fn view_recreate_fields(", "pg_view"),
        ],
    },
    Source {
        file: "added_reports/rights.rs",
        text: include_str!("rights.rs"),
        wrappers: &[],
    },
    Source {
        file: "added_reports/roles.rs",
        text: include_str!("roles.rs"),
        wrappers: &[("fn membership_undo_fields(", "pg_role")],
    },
    Source {
        file: "added_reports/routine.rs",
        text: include_str!("routine.rs"),
        wrappers: &[
            ("fn routine_recreate_fields(", "pg_routine"),
            ("RoutineOperation::Alter => {", "pg_routine"),
            ("fn trigger_recreate_fields(", "pg_trigger"),
            ("state_call(", "pg_trigger"),
        ],
    },
    Source {
        file: "added_reports/rows.rs",
        text: include_str!("rows.rs"),
        wrappers: &[],
    },
    Source {
        file: "added_reports/table.rs",
        text: include_str!("table.rs"),
        wrappers: &[
            ("undo_fields(", "pg_column"),
            ("fn constraint_recreate_fields(", "pg_constraint"),
        ],
    },
    Source {
        file: "added_reports/types.rs",
        text: include_str!("types.rs"),
        wrappers: &[("fn type_recreate_fields(", "pg_type")],
    },
];

const TOOL_CONSTANT: &str = "tool_specs::PG_";
const LOCAL_WRAPPER: &str = "tool_call(";
const LOCAL_WRAPPER_START: &str = "let tool_call = ";
const OBJECT_START: &str = "json!({";
const NEAR: usize = 60;

#[derive(Default)]
struct TypedObject {
    names: Vec<String>,
    operations: Vec<String>,
}

fn read_object(text: &str) -> TypedObject {
    let mut found = TypedObject::default();
    let mut depth = 0_u32;
    let mut name = String::new();
    let mut characters = text.char_indices();
    while let Some((position, character)) = characters.next() {
        match character {
            '"' => {
                let mut word = String::new();
                let mut end = position;
                while let Some((at, inner)) = characters.next() {
                    end = at;
                    match inner {
                        '\\' => word.extend(characters.next().map(|(_, escaped)| escaped)),
                        '"' => break,
                        other => word.push(other),
                    }
                }
                let is_name = depth == 0 && text[end + 1..].trim_start().starts_with(':');
                if is_name {
                    name.clone_from(&word);
                    found.names.push(word);
                } else if name == "operation" {
                    found.operations.push(word);
                }
            }
            '{' | '(' | '[' => depth += 1,
            '}' | ')' | ']' if depth == 0 => break,
            '}' | ')' | ']' => depth -= 1,
            ',' if depth == 0 => name.clear(),
            _ => {}
        }
    }
    found
}

fn tool_of_constant(text: &str) -> String {
    let start = text.find(TOOL_CONSTANT).expect("a tool is named") + "tool_specs::".len();
    text[start..]
        .chars()
        .take_while(|character| character.is_ascii_uppercase() || *character == '_')
        .collect::<String>()
        .to_ascii_lowercase()
}

fn local_constants(text: &str) -> BTreeMap<String, String> {
    text.lines()
        .filter_map(|line| {
            let (name, rest) = line.strip_prefix("const ")?.split_once(": &str = ")?;
            rest.starts_with(TOOL_CONSTANT)
                .then(|| (name.to_owned(), tool_of_constant(rest)))
        })
        .collect()
}

fn nearest_tool(source: &Source, before: &str) -> Option<(usize, String)> {
    let constants = local_constants(source.text);
    let named = constants.iter().filter_map(|(name, tool)| {
        let marker = format!("{name},");
        before.rfind(&marker).map(|at| (at, tool.clone()))
    });
    let wrapped = source
        .wrappers
        .iter()
        .filter_map(|(marker, tool)| before.rfind(marker).map(|at| (at, (*tool).to_owned())));
    let direct = before
        .rfind(TOOL_CONSTANT)
        .map(|at| (at, tool_of_constant(&before[at..])));
    let local = before.rfind(LOCAL_WRAPPER).and_then(|at| {
        let start = before[..at].rfind(LOCAL_WRAPPER_START)?;
        let rest = &source.text[start..];
        let end = rest.find("reason)")?;
        let (_, tool) = constants
            .iter()
            .find(|(name, _)| rest[..end].contains(&format!("{name},")))?;
        Some((at, tool.clone()))
    });
    named.chain(wrapped).chain(direct).chain(local).max()
}

#[test]
fn every_typed_call_names_a_tool_with_arguments_and_an_operation_it_takes() {
    let routes = crate::tools::all_routes().unwrap();
    let mut checked_count = 0;
    for source in SOURCES {
        let text = source.text.split("#[cfg(test)]\nmod tests").next().unwrap();
        for (at, _) in text.match_indices(OBJECT_START) {
            let place = format!("{}:{}", source.file, text[..at].lines().count());
            let object = read_object(&text[at + OBJECT_START.len()..]);
            let is_operation = object.names.iter().any(|name| name == "operation");
            let Some((marker_at, tool)) = nearest_tool(source, &text[..at]) else {
                assert!(!is_operation, "{place}: no tool is known for this call");
                continue;
            };
            let is_near = text[marker_at..at].len() <= NEAR;
            if !is_operation && !is_near {
                continue;
            }
            let route = routes
                .iter()
                .find(|route| route.spec.name == tool)
                .unwrap_or_else(|| panic!("{place}: there is no tool {tool}"));
            for name in &object.names {
                assert!(
                    route.tool.input_schema["properties"][name].is_object(),
                    "{place}: {tool} has no {name}"
                );
            }
            let choices = &route.brief.input_schema["properties"];
            for operation in &object.operations {
                let known = choices["operation"]["enum"].as_array().unwrap();
                assert!(
                    known.contains(&Value::String(operation.clone())),
                    "{place}: {tool} has no operation {operation}"
                );
            }
            checked_count += 1;
        }
    }
    assert!(checked_count > 150, "{checked_count} calls were found");
}
