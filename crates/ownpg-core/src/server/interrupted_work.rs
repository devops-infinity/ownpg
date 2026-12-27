use std::time::Duration;

use rmcp::model::JsonObject;
use serde_json::{Value, json};

use crate::notices::NoticeCall;
use crate::secrets::arguments_without_secrets;
use crate::shape::cut_graphemes;
use crate::tool_specs::{self, ToolSpec};
use crate::tools::run_once;

pub(super) const NOTED_AFTER: Duration = Duration::from_secs(2);
const NAMING_ARGUMENTS: [&str; 10] = [
    "operation",
    "file",
    "directory",
    "version",
    "new_database",
    "to_database",
    "data_directory",
    "name",
    "table",
    "tables",
];
const MAX_ARGUMENT_CHARS: usize = 80;
const MAX_REPEATED_BYTES: usize = 2_048;

pub(super) struct PlannedWork {
    pub(super) text: String,
    pub(super) next_call: Option<NoticeCall>,
    pub(super) is_long: bool,
}

fn is_long(spec: &ToolSpec) -> bool {
    super::tasks::is_task_tool(spec.name)
        || matches!(spec.name, "pg_migration_undo" | "pg_recovery")
}

pub(super) fn plan(spec: &ToolSpec, arguments: &JsonObject, database: &str) -> Option<PlannedWork> {
    let is_long = is_long(spec);
    let is_dry_run = arguments.get("dry_run").and_then(Value::as_bool) == Some(true);
    if (spec.is_read_only && !is_long) || is_dry_run {
        return None;
    }
    let (safe_arguments, had_secrets) = arguments_without_secrets(arguments);
    let named: Vec<String> = NAMING_ARGUMENTS
        .iter()
        .filter_map(|name| shown(safe_arguments.get(*name)?).map(|text| format!("{name} {text}")))
        .collect();
    let detail = if named.is_empty() {
        String::new()
    } else {
        format!(" ({})", named.join(", "))
    };
    Some(PlannedWork {
        text: format!("{}{detail} in the database {database}", spec.name),
        next_call: next_call(spec, &safe_arguments, had_secrets),
        is_long,
    })
}

fn shown(argument: &Value) -> Option<String> {
    let text = match argument {
        Value::String(text) => text.trim().to_owned(),
        Value::Array(items) => items
            .iter()
            .filter_map(Value::as_str)
            .collect::<Vec<_>>()
            .join(" "),
        _ => return None,
    };
    (!text.is_empty()).then(|| cut_graphemes(&text, MAX_ARGUMENT_CHARS))
}

fn text_of<'a>(arguments: &'a JsonObject, name: &str) -> &'a str {
    arguments
        .get(name)
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or_default()
}

fn next_call(spec: &ToolSpec, arguments: &JsonObject, had_secrets: bool) -> Option<NoticeCall> {
    let name = spec.name;
    let mut next = match name {
        "pg_dump" | "pg_dumpall_globals" | "pg_basebackup" | "pg_backup_run" | "pg_vacuum"
        | "pg_upgrade_check"
            if !had_secrets =>
        {
            let mut repeated = arguments.clone();
            repeated.remove(run_once::ARGUMENT);
            NoticeCall::new(
                name,
                &Value::Object(repeated),
                "runs it again; a file it left half-written is removed on its own",
            )
        }
        "pg_restore" if !text_of(arguments, "new_database").is_empty() => NoticeCall::new(
            tool_specs::PG_DATABASE.name,
            &json!({"operation": "drop", "name": text_of(arguments, "new_database")}),
            "removes the database that is only half filled; then restore again",
        ),
        "pg_restore" => NoticeCall::new(
            tool_specs::PG_LIST_OBJECTS.name,
            &json!({}),
            "shows what the restore brought before it ended",
        ),
        "pg_restore_rehearsal" => NoticeCall::new(
            tool_specs::PG_TRIAGE.name,
            &json!({"focus": "lifecycle"}),
            "names the copy of the rehearsal that is still there, with the call that drops it",
        ),
        "pg_copy_objects" => NoticeCall::new(
            tool_specs::PG_LIST_OBJECTS.name,
            &json!({"database": text_of(arguments, "to_database")}),
            "shows what was copied before it ended",
        ),
        "pg_migration_apply" | "pg_migration_undo" => NoticeCall::new(
            tool_specs::PG_MIGRATION_STATUS.name,
            &json!({"directory": text_of(arguments, "directory")}),
            "shows which versions are applied, and which one was started and never finished, with the calls that go on from there",
        ),
        "pg_upgrade" | "pg_recovery" => {
            let mut dry_run = arguments.clone();
            dry_run.remove(run_once::ARGUMENT);
            dry_run.insert("dry_run".to_owned(), json!(true));
            NoticeCall::new(
                name,
                &Value::Object(dry_run),
                "shows what is in the way before it runs again",
            )
        }
        "pg_index" | "pg_reindex" => NoticeCall::new(
            tool_specs::PG_INDEXES_HEALTH.name,
            &json!({}),
            "names an index that was left invalid",
        ),
        "pg_table"
            if text_of(arguments, "operation") == "detach_partition"
                && arguments.get("concurrently") == Some(&Value::Bool(true)) =>
        {
            NoticeCall::new(
                name,
                &json!({
                    "operation": "finish_detach",
                    "name": text_of(arguments, "name"),
                    "partition": text_of(arguments, "partition"),
                }),
                "ends the detach when it stopped halfway; PostgreSQL refuses it when nothing is pending",
            )
        }
        "pg_subscription" | "pg_replication_slot" | "pg_database" | "pg_tablespace" => {
            NoticeCall::new(
                name,
                &json!({"operation": "list"}),
                "shows what is there now",
            )
        }
        _ => return None,
    };
    for place in ["database", "schema"] {
        let given = text_of(arguments, place);
        if !given.is_empty() && takes(&next.tool, place) {
            next.arguments
                .entry(place.to_owned())
                .or_insert_with(|| json!(given));
        }
    }
    (Value::Object(next.arguments.clone()).to_string().len() <= MAX_REPEATED_BYTES).then_some(next)
}

fn takes(tool: &str, place: &str) -> bool {
    use tool_specs::TargetLevel::{Schema, Server};
    tool_specs::spec(tool).is_some_and(|spec| {
        spec.target_level != Server && (place == "database" || spec.target_level == Schema)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn planned(tool: &str, arguments: Value) -> Option<PlannedWork> {
        plan(
            tool_specs::spec(tool).unwrap(),
            arguments.as_object().unwrap(),
            "app",
        )
    }

    #[test]
    fn a_long_call_is_named_with_the_call_that_goes_on_from_there() {
        let dump = planned(
            "pg_dump",
            json!({"file": "a.dump", "run_once_key": "job-12345"}),
        )
        .unwrap();
        assert!(dump.is_long);
        assert_eq!(dump.text, "pg_dump (file a.dump) in the database app");
        let next = dump.next_call.unwrap();
        assert_eq!(next.tool, "pg_dump");
        assert_eq!(Value::Object(next.arguments), json!({"file": "a.dump"}));
        let restore = planned(
            "pg_restore",
            json!({"file": "a.dump", "new_database": "copy"}),
        )
        .unwrap();
        let next = restore.next_call.unwrap();
        assert_eq!(next.tool, "pg_database");
        assert_eq!(next.arguments["name"], "copy");
        let migration = planned(
            "pg_migration_apply",
            json!({"directory": "/d", "version": "0001"}),
        )
        .unwrap();
        assert!(migration.is_long);
        let next = migration.next_call.unwrap();
        assert_eq!(next.tool, "pg_migration_status");
        assert!(next.reason.contains("never finished"), "{}", next.reason);
        let write = planned("pg_run_write", json!({"sql": "DELETE FROM t"})).unwrap();
        assert!(!write.is_long);
        assert!(!write.text.contains("DELETE"), "{}", write.text);
        assert!(planned("pg_run_query", json!({"sql": "SELECT 1"})).is_none());
        assert!(planned("pg_dump", json!({"file": "a", "dry_run": true})).is_none());
    }

    #[test]
    fn every_next_call_is_one_its_tool_accepts() {
        let routes = crate::tools::all_routes().unwrap();
        for route in &routes {
            let arguments = json!({
                "file": "a.dump", "directory": "/d", "to_database": "copy", "database": "app",
                "schema": "public"
            });
            let Some(next) = plan(route.spec, arguments.as_object().unwrap(), "app")
                .and_then(|work| work.next_call)
            else {
                continue;
            };
            let target = routes
                .iter()
                .find(|route| route.spec.name == next.tool)
                .unwrap();
            if next.tool == route.spec.name {
                continue;
            }
            for name in next.arguments.keys() {
                let known = &target.tool.input_schema["properties"];
                assert!(known.get(name).is_some(), "{} has no {name}", next.tool);
            }
        }
    }
}
