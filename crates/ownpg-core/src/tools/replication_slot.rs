use futures_util::future::BoxFuture;
use rmcp::model::JsonObject;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::change::{
    self, Probe, Report, RequiredPrivilege, RunOptions, Statement, next_call, no_undo, undo_with,
};
use super::ddl::{Missing, Toggle};
use super::listing::{
    ListOrChange, field, is_on, list_answer, missing_object, needs_version, read_objects,
};
use super::{Call, Outcome, Route, ToolFailure, route};
use crate::error::{Error, Result};
use crate::render::{quote_identifier, quote_literal, validate_identifier};
use crate::tool_specs;

const DESCRIPTION: &str = "Manage the replication slots of the server. A slot keeps the WAL that a standby, a subscription, or a change reader still needs. list shows each one with its positions, the WAL it holds back, and who uses it. create makes a physical slot, or a logical one for this database (plugin pgoutput by default). copy starts a new slot at the position of another. advance moves one forward to a position. drop removes one and gives the WAL free; a slot in use is named with its session. A slot nobody reads fills the disk, so drop what is left over.";

const SELECT: &[&str] = &["SelectStmt"];
const IN_USE_STATE: &str = "55006";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum SlotOperation {
    List,
    Create,
    Copy,
    Advance,
    Drop,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Deserialize, Serialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum SlotKind {
    #[default]
    Logical,
    Physical,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SlotArgs {
    pub operation: SlotOperation,
    #[serde(default)]
    #[schemars(
        description = "The slot: lower case letters, digits, and underscores. Empty for list."
    )]
    pub name: String,
    #[serde(default)]
    pub kind: SlotKind,
    #[serde(default)]
    #[schemars(description = "create logical: the output plugin; empty is pgoutput.")]
    pub plugin: String,
    #[serde(default)]
    pub two_phase: Toggle,
    #[serde(default)]
    #[schemars(description = "create logical, PostgreSQL 17 and later: keep it on the standbys.")]
    pub failover: Toggle,
    #[serde(default)]
    #[schemars(
        description = "create physical: keep WAL from now on, not from the first use (default on)."
    )]
    pub reserve_now: Toggle,
    #[serde(default)]
    #[schemars(description = "copy: the new slot.")]
    pub new_name: String,
    #[serde(default)]
    #[schemars(description = "advance: the position; empty is the current end of the WAL.")]
    pub lsn: String,
    #[serde(default)]
    pub dry_run: bool,
    #[serde(default)]
    pub confirm: bool,
}

fn list_sql(major: i32) -> String {
    let mut columns = vec![
        "s.slot_name::text AS name",
        "s.slot_type::text AS kind",
        "s.plugin::text",
        "s.database::text",
        "s.temporary",
        "s.active",
        "s.active_pid",
        "s.restart_lsn::text",
        "s.confirmed_flush_lsn::text",
        "s.wal_status",
        "s.two_phase",
        "CASE WHEN pg_catalog.pg_is_in_recovery() THEN NULL ELSE pg_catalog.pg_wal_lsn_diff(pg_catalog.pg_current_wal_lsn(), s.restart_lsn)::int8 END AS held_wal_bytes",
    ];
    if major >= 16 {
        columns.push("s.conflicting");
    }
    if major >= 17 {
        columns.extend([
            "s.failover",
            "s.synced",
            "s.invalidation_reason",
            "s.inactive_since::text",
        ]);
    }
    if major >= 19 {
        columns.push("s.slotsync_skip_reason");
    }
    format!(
        "SELECT {} FROM pg_catalog.pg_replication_slots s WHERE $1 = '' OR s.slot_name = $1 ORDER BY s.slot_name",
        columns.join(", ")
    )
}

async fn read_slots(call: &Call, name: &str) -> Result<Vec<JsonObject>> {
    let named = name.to_owned();
    read_objects(call, &list_sql(call.engine().features().major()), &[&named]).await
}

async fn require_slot(call: &Call, name: &str) -> Result<JsonObject> {
    read_slots(call, name)
        .await?
        .into_iter()
        .next()
        .ok_or_else(|| missing_object("name", "replication slot", name))
}

fn logical_sql(
    call: &Call,
    name: &str,
    plugin: &str,
    two_phase: Toggle,
    failover: Toggle,
) -> Result<String> {
    let mut arguments = vec![
        quote_literal(name),
        quote_literal(plugin),
        "false".to_owned(),
        two_phase.as_bool().unwrap_or(false).to_string(),
    ];
    if let Some(is_on) = failover.as_bool() {
        needs_version(call, "failover", "failover", 17)?;
        arguments.push(is_on.to_string());
    }
    Ok(format!(
        "SELECT lsn FROM pg_catalog.pg_create_logical_replication_slot({})",
        arguments.join(", ")
    ))
}

fn drop_sql(name: &str) -> String {
    format!(
        "SELECT pg_catalog.pg_drop_replication_slot({})",
        quote_literal(name)
    )
}

pub(super) async fn create_logical_slot(
    call: &Call,
    name: &str,
    two_phase: Toggle,
    failover: Toggle,
) -> std::result::Result<(), ToolFailure> {
    let sql = logical_sql(call, name, "pgoutput", two_phase, failover)?;
    let made = call
        .engine()
        .run_write(&sql, call.caps(1), &call.principal, None, false)
        .await;
    match made {
        Ok(_) => Ok(()),
        Err(error) => {
            let required_privilege = replication_privilege(call).await;
            Err(change::with_required_privilege(call, error.into(), &required_privilege).await)
        }
    }
}

pub(super) async fn try_drop_slot(call: &Call, name: &str) -> Result<()> {
    call.engine()
        .run_write(&drop_sql(name), call.caps(1), &call.principal, None, false)
        .await
        .map(drop)
}

async fn replication_privilege(call: &Call) -> RequiredPrivilege {
    let role = change::connected_role(call).await;
    RequiredPrivilege {
        needed: "the REPLICATION attribute".to_owned(),
        statement: format!("ALTER ROLE {} REPLICATION", quote_identifier(&role)),
    }
}

fn exists_probe(name: &str, is_there: bool) -> Probe {
    Probe {
        sql: format!(
            "SELECT count(*)::text FROM pg_catalog.pg_replication_slots WHERE slot_name = {}",
            quote_literal(name)
        ),
        expected: Some(if is_there { "1" } else { "0" }.to_owned()),
        detail: if is_there {
            format!("pg_replication_slots lists `{name}`")
        } else {
            format!("pg_replication_slots no longer lists `{name}`")
        },
    }
}

fn slot_call(call: &Call, arguments: Value, reason: &str) -> Option<change::TypedCall> {
    next_call(
        call,
        tool_specs::PG_REPLICATION_SLOT.name,
        arguments,
        reason,
    )
}

fn checked_lsn(text: &str) -> Result<Option<String>> {
    let text = text.trim();
    if text.is_empty() {
        return Ok(None);
    }
    let is_position = text.split_once('/').is_some_and(|(high, low)| {
        [high, low]
            .iter()
            .all(|part| !part.is_empty() && part.chars().all(|digit| digit.is_ascii_hexdigit()))
    });
    if is_position {
        return Ok(Some(text.to_owned()));
    }
    Err(Error::ArgumentInvalid {
        argument: "lsn".to_owned(),
        detail: format!("`{text}` is not a WAL position such as 0/16B3748"),
    })
}

fn recreate_fields(name: &str, slot_row: &JsonObject) -> JsonObject {
    let mut fields = JsonObject::from_iter([
        ("operation".to_owned(), json!("create")),
        ("name".to_owned(), json!(name)),
        ("kind".to_owned(), json!(field(slot_row, "kind"))),
    ]);
    for column in ["plugin", "database"] {
        let given = field(slot_row, column);
        if !given.is_empty() {
            fields.insert(column.to_owned(), json!(given));
        }
    }
    for column in ["two_phase", "failover"] {
        if is_on(slot_row, column) {
            fields.insert(column.to_owned(), json!("on"));
        }
    }
    fields
}

async fn plan(call: &Call, args: &SlotArgs) -> Result<(Statement, Report)> {
    let name = args.name.trim();
    let report = |operation, changed: String, check, undo| Report {
        operation,
        changed,
        check,
        undo,
        next_calls: vec![slot_call(
            call,
            json!({"operation": "list"}),
            "see every slot and the WAL each one holds back",
        )],
        notes: Vec::new(),
        details: JsonObject::new(),
    };
    let drop_slot_undo = |slot: &str| {
        undo_with(
            slot_call(
                call,
                json!({"operation": "drop", "name": slot}),
                "removes the new slot",
            ),
            "drop the new slot",
        )
    };
    Ok(match args.operation {
        SlotOperation::List | SlotOperation::Create => {
            let (sql, kind) = match args.kind {
                SlotKind::Logical => {
                    let plugin = match args.plugin.trim() {
                        "" => "pgoutput",
                        given => given,
                    };
                    validate_identifier("plugin", plugin)?;
                    (
                        logical_sql(call, name, plugin, args.two_phase, args.failover)?,
                        "logical",
                    )
                }
                SlotKind::Physical => (
                    format!(
                        "SELECT lsn FROM pg_catalog.pg_create_physical_replication_slot({}, {})",
                        quote_literal(name),
                        args.reserve_now.as_bool().unwrap_or(true)
                    ),
                    "physical",
                ),
            };
            let mut made = report(
                "create",
                format!("made the {kind} slot `{name}`"),
                exists_probe(name, true),
                drop_slot_undo(name),
            );
            made.notes.push(
                "the server keeps every WAL file this slot has not read, so drop it when nothing reads it".to_owned(),
            );
            (Statement::new(sql, SELECT), made)
        }
        SlotOperation::Copy => {
            let slot_row = require_slot(call, name).await?;
            let new_name = args.new_name.trim();
            validate_identifier("new_name", new_name)?;
            let function = if field(&slot_row, "kind") == "logical" {
                "pg_copy_logical_replication_slot"
            } else {
                "pg_copy_physical_replication_slot"
            };
            (
                Statement::new(
                    format!(
                        "SELECT lsn FROM pg_catalog.{function}({}, {})",
                        quote_literal(name),
                        quote_literal(new_name)
                    ),
                    SELECT,
                ),
                report(
                    "copy",
                    format!("copied the slot `{name}` to `{new_name}`"),
                    exists_probe(new_name, true),
                    drop_slot_undo(new_name),
                ),
            )
        }
        SlotOperation::Advance => {
            let slot_row = require_slot(call, name).await?;
            let target = checked_lsn(&args.lsn)?.map_or_else(
                || "pg_catalog.pg_current_wal_lsn()".to_owned(),
                |lsn| format!("{}::pg_catalog.pg_lsn", quote_literal(&lsn)),
            );
            let position = if field(&slot_row, "kind") == "logical" {
                "confirmed_flush_lsn"
            } else {
                "restart_lsn"
            };
            let before = field(&slot_row, position).to_owned();
            let mut moved = report(
                "advance",
                format!("moved the slot `{name}` forward from {before}"),
                Probe {
                    sql: format!(
                        "SELECT ({position} >= {}::pg_catalog.pg_lsn)::text FROM pg_catalog.pg_replication_slots WHERE slot_name = {}",
                        quote_literal(if before.is_empty() { "0/0" } else { &before }),
                        quote_literal(name)
                    ),
                    expected: Some("true".to_owned()),
                    detail: "pg_replication_slots shows a position that did not go back".to_owned(),
                },
                no_undo(
                    "a slot never moves back; its reader misses the changes that were passed over",
                ),
            );
            moved
                .details
                .insert("old_position".to_owned(), json!(before));
            (
                Statement::new(
                    format!(
                        "SELECT end_lsn FROM pg_catalog.pg_replication_slot_advance({}, {target})",
                        quote_literal(name)
                    ),
                    SELECT,
                )
                .with_destructive_reason(format!(
                    "the reader of the slot `{name}` never gets the changes that are passed over"
                )),
                moved,
            )
        }
        SlotOperation::Drop => {
            let slot_row = require_slot(call, name).await?;
            (
                Statement::new(drop_sql(name), SELECT).with_destructive_reason(format!(
                    "dropping the slot `{name}` gives up the WAL its reader still needs"
                )),
                report(
                    "drop",
                    format!("dropped the slot `{name}`"),
                    exists_probe(name, false),
                    undo_with(
                        slot_call(
                            call,
                            Value::Object(recreate_fields(name, &slot_row)),
                            "makes a slot of that name that starts now; the old position is gone",
                        ),
                        "make it again; it starts at the current position, and its reader needs a fresh copy",
                    ),
                ),
            )
        }
    })
}

async fn with_slot_reader(call: &Call, failure: ToolFailure, name: &str) -> ToolFailure {
    if failure.sqlstate().as_deref() != Some(IN_USE_STATE) {
        return failure;
    }
    let Some(pid) = require_slot(call, name)
        .await
        .ok()
        .and_then(|row| row.get("active_pid").and_then(Value::as_i64))
    else {
        return failure;
    };
    let facts = failure.facts().clone();
    let end = next_call(
        call,
        tool_specs::PG_BACKEND.name,
        json!({"operation": "terminate", "pid": pid}),
        "ends the session that reads the slot; a subscription or a standby comes back, so stop it at its side first",
    );
    ToolFailure::from(Error::ObjectBusy {
        object: format!("the replication slot `{name}`"),
        sessions: vec![format!("pid {pid}")],
        remedy: crate::error::END_THE_SESSIONS,
    })
    .with_facts(facts)
    .with_next_calls(
        end.and_then(|typed| serde_json::to_value(typed).ok())
            .into_iter()
            .collect(),
    )
}

pub fn replication_slot(call: Call, args: SlotArgs) -> BoxFuture<'static, Outcome> {
    Box::pin(async move {
        let name = args.name.trim();
        if args.operation == SlotOperation::List {
            return list_answer(
                "replication slots",
                read_slots(&call, name).await?,
                Vec::new(),
            );
        }
        let mut missing = Missing::new();
        missing.need("name", !name.is_empty());
        missing.finish("slot")?;
        validate_identifier("name", name)?;
        let required_privilege = replication_privilege(&call).await;
        let (statement, report) = plan(&call, &args).await?;
        let run = RunOptions {
            tool: tool_specs::PG_REPLICATION_SLOT.name,
            dry_run: args.dry_run,
            confirm: args.confirm,
            transaction: "",
            timeout: None,
        };
        match change::run(&call, run, vec![statement], &required_privilege, report).await {
            Err(failure) => Err(with_slot_reader(&call, failure, name).await),
            done => done,
        }
    })
}

pub fn routes() -> Result<Vec<Route>> {
    Ok(vec![route::<SlotArgs, ListOrChange, _>(
        &tool_specs::PG_REPLICATION_SLOT,
        DESCRIPTION,
        replication_slot,
    )?])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_dropped_slot_is_made_again_in_its_own_database_with_its_options() {
        let row = json!({
            "name": "s", "kind": "logical", "plugin": "pgoutput", "database": "crm",
            "two_phase": true, "failover": false
        });
        assert_eq!(
            Value::Object(recreate_fields("s", row.as_object().unwrap())),
            json!({
                "operation": "create", "name": "s", "kind": "logical", "plugin": "pgoutput",
                "database": "crm", "two_phase": "on"
            })
        );
        let physical = json!({"name": "p", "kind": "physical", "plugin": null, "database": null, "two_phase": false});
        assert_eq!(
            Value::Object(recreate_fields("p", physical.as_object().unwrap())),
            json!({"operation": "create", "name": "p", "kind": "physical"})
        );
    }

    #[test]
    fn the_list_and_the_positions_follow_the_version() {
        assert!(!list_sql(15).contains("conflicting"));
        assert!(!list_sql(16).contains("failover"));
        assert!(list_sql(17).contains("s.failover"));
        assert_eq!(
            checked_lsn(" 0/16B3748 ").unwrap().as_deref(),
            Some("0/16B3748")
        );
        assert_eq!(checked_lsn("").unwrap(), None);
        for wrong in ["16B3748", "0/", "x/1", "0/1'; DROP"] {
            assert!(checked_lsn(wrong).is_err(), "{wrong}");
        }
    }
}
