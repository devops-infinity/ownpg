use super::super::Outcome;
use super::super::Reply;
use super::super::change::known_check;
use super::*;

const ANALYZE_ROW_THRESHOLD: u64 = 10_000;

pub(crate) fn affected(outcome: &Outcome) -> u64 {
    match outcome {
        Ok(Reply::Output(output)) => ["rows_affected", "rows_loaded", "row_count"]
            .iter()
            .find_map(|name| output.structured.get(name).and_then(Value::as_u64))
            .unwrap_or_default(),
        _ => 0,
    }
}

pub(super) fn rollback(call: &Call, transaction: &str) -> Option<TypedCall> {
    call_with(
        call,
        tool_specs::PG_TRANSACTION.name,
        json!({"operation": "rollback", "handle": transaction.trim()}),
        "gives up everything this transaction did",
    )
}

fn rollback_undo(call: &Call, transaction: &str, without: &str) -> Undo {
    if transaction.trim().is_empty() {
        no_undo(without)
    } else {
        undo_with(
            rollback(call, transaction),
            "roll the open transaction back; that gives up its other changes too",
        )
    }
}

fn commit(call: &Call, transaction: &str) -> Option<TypedCall> {
    call_with(
        call,
        tool_specs::PG_TRANSACTION.name,
        json!({"operation": "commit", "handle": transaction.trim()}),
        "makes it permanent",
    )
    .filter(|_| !transaction.trim().is_empty())
}

pub(crate) fn rows(
    call: &Call,
    verb: &str,
    table: Option<&QualifiedName>,
    row_count: u64,
    transaction: &str,
    does_show_old_rows: bool,
) -> AddedReport {
    let table_phrase = table.map_or_else(String::new, |table| {
        format!(" in `{}.{}`", table.schema, table.name)
    });
    let changed = if row_count == 0 {
        format!("no row was {verb}{table_phrase}")
    } else {
        format!("{row_count} row(s) were {verb}{table_phrase}")
    };
    let without = match verb {
        "inserted" | "inserted or found" | "loaded" => {
            "delete the new rows by their key with pg_delete; next time, a pg_transaction handle lets you roll back"
        }
        _ if does_show_old_rows => {
            "each old row is in `old_row` of this answer, so pg_update can set its values again; next time, a pg_transaction handle lets you look first and roll back"
        }
        _ => {
            "the old values are gone; next time, a pg_transaction handle lets you look first and roll back"
        }
    };
    let undo = if row_count == 0 {
        no_undo("no row changed, so there is nothing to undo")
    } else {
        rollback_undo(call, transaction, without)
    };
    let added_report = AddedReport::new(
        changed,
        known_check(
            true,
            format!("PostgreSQL counted {row_count} changed row(s) when the statement ended"),
        ),
        undo,
    )
    .next(commit(call, transaction));
    let Some(table) = table else {
        return added_report;
    };
    let added_report = added_report.next(call_with(
        call,
        tool_specs::PG_COUNT.name,
        json!({"table": quoted_name(table)}),
        "count the rows of the table",
    ));
    if row_count >= ANALYZE_ROW_THRESHOLD {
        added_report.next(call_with(
            call,
            tool_specs::PG_ANALYZE.name,
            json!({"tables": [quoted_name(table)]}),
            "that many rows make the planner statistics old",
        ))
    } else {
        added_report
    }
}

pub(crate) fn free_statement(
    call: &Call,
    kind: &str,
    row_count: u64,
    transaction: &str,
) -> AddedReport {
    let verb = match kind {
        "InsertStmt" => "inserted",
        "UpdateStmt" => "updated",
        "DeleteStmt" => "deleted",
        "MergeStmt" => "merged",
        _ => "",
    };
    if !verb.is_empty() {
        return rows(call, verb, None, row_count, transaction, false);
    }
    let (what, without) = match kind {
        "DoStmt" => (
            "the block ran to its end",
            "OwnPG cannot see what a block changed, so it knows no way back; next time, run it in a pg_transaction handle",
        ),
        "CallStmt" => (
            "the procedure ran to its end",
            "OwnPG cannot see what a procedure changed, so it knows no way back; next time, run it in a pg_transaction handle",
        ),
        "VariableSetStmt" => (
            "the setting counts until the transaction ends",
            "it ends with the transaction",
        ),
        "NotifyStmt" => (
            "the notification goes to every session that listens on the channel, inside a transaction handle at its commit",
            "a notification that was sent cannot be taken back",
        ),
        "ListenStmt" | "UnlistenStmt" => {
            return AddedReport::new(
                "the statement ran, and it has no effect after this call or its transaction ends",
                known_check(true, "PostgreSQL ended the statement without an error"),
                no_undo("the server cleans the connection, so there is nothing to undo"),
            )
            .note("no tool hands out the notifications of a channel; a program that has to receive them needs a connection of its own")
            .next(commit(call, transaction));
        }
        _ => (
            "the statement ran to its end",
            "PostgreSQL gives no way back for this statement; a pg_transaction handle does",
        ),
    };
    AddedReport::new(
        what,
        known_check(true, "PostgreSQL ended the statement without an error"),
        rollback_undo(call, transaction, without),
    )
    .next(commit(call, transaction))
}

pub(crate) fn upkeep(call: &Call, tool: &str, what: impl Into<String>) -> AddedReport {
    let next = match tool {
        "pg_vacuum" => call_with(
            call,
            tool_specs::PG_VACUUM_NEEDS.name,
            json!({}),
            "see which tables still need one",
        ),
        "pg_reindex" => call_with(
            call,
            tool_specs::PG_INDEXES_HEALTH.name,
            json!({}),
            "see whether every index is valid",
        ),
        _ => None,
    };
    AddedReport::new(
        what,
        known_check(true, "PostgreSQL ended the statement without an error"),
        no_undo("it changes no row, so there is nothing to undo"),
    )
    .next(next)
}
