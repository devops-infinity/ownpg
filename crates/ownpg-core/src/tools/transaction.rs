use futures_util::future::BoxFuture;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use super::change::{self, AddedReport, WithChange, next_call};
use super::{AuditFacts, Call, Outcome, Route, ToolFailure, ToolOutput, route};
use crate::engine::HandleStatus;
use crate::error::Error;
use crate::render::validate_identifier;
use crate::tool_specs;

const DESCRIPTION: &str = "Open and control an explicit transaction. begin returns a handle; pass that handle as the transaction argument of the write and DDL tools so their statements run inside it, then commit or rollback. savepoint and rollback_to take a savepoint name. status reports a handle's state (open, expired, committed, rolled_back, lost, or outcome_unknown) and what to do with one that ended. One handle can be open at a time; it is rolled back after the configured idle time and at the time limit of a whole transaction, and a dropped connection marks it lost. Reads work over a second connection meanwhile and see only what is committed; pg_run_query with the handle as `transaction` sees the changes of the transaction.";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum Operation {
    Begin,
    Commit,
    Rollback,
    Savepoint,
    RollbackTo,
    Status,
}

impl Operation {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Begin => "begin",
            Self::Commit => "commit",
            Self::Rollback => "rollback",
            Self::Savepoint => "savepoint",
            Self::RollbackTo => "rollback_to",
            Self::Status => "status",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct TransactionArgs {
    #[schemars(description = "What to do.")]
    pub operation: Operation,
    #[serde(default)]
    #[schemars(
        description = "The handle returned by begin. Required for every operation but begin."
    )]
    pub handle: String,
    #[serde(default)]
    #[schemars(description = "Savepoint name for savepoint and rollback_to.")]
    pub savepoint: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, JsonSchema)]
pub struct TransactionResult {
    pub operation: Operation,
    pub handle: HandleStatus,
}

fn transaction_report(
    call: &Call,
    operation: Operation,
    handle: &str,
    savepoint: &str,
) -> Option<AddedReport> {
    let tool_call = |operation: &str, reason: &str| {
        let mut arguments = serde_json::json!({"operation": operation, "handle": handle});
        if operation == "rollback_to"
            && let Some(fields) = arguments.as_object_mut()
        {
            fields.insert("savepoint".to_owned(), serde_json::json!(savepoint));
        }
        next_call(call, tool_specs::PG_TRANSACTION.name, arguments, reason)
    };
    let done =
        |state: &str| change::known_check(true, format!("PostgreSQL answered that it is {state}"));
    Some(match operation {
        Operation::Status => return None,
        Operation::Begin => AddedReport::new(
            "opened a transaction; send its handle as `transaction` with each call that belongs to it",
            done("open"),
            change::undo_with(tool_call("rollback", "gives it up"), "roll it back"),
        )
        .next(tool_call("commit", "makes its changes permanent")),
        Operation::Commit => AddedReport::new(
            "made every change of the transaction permanent",
            done("committed"),
            change::no_undo("a committed transaction does not come back; undo each change with the call its own answer named"),
        ),
        Operation::Rollback => AddedReport::new(
            "gave up every change of the transaction",
            done("rolled back"),
            change::no_undo("nothing of it was kept, so there is nothing to undo"),
        ),
        Operation::Savepoint => AddedReport::new(
            format!("set the savepoint `{savepoint}`"),
            done("set"),
            change::undo_with(
                tool_call("rollback_to", "gives up what comes after the savepoint"),
                "go back to it",
            ),
        ),
        Operation::RollbackTo => AddedReport::new(
            format!("went back to the savepoint `{savepoint}`"),
            done("at the savepoint"),
            change::no_undo("what came after the savepoint is gone"),
        )
        .next(tool_call("commit", "makes the rest permanent")),
    })
}

pub fn transaction(call: Call, args: TransactionArgs) -> BoxFuture<'static, Outcome> {
    Box::pin(async move {
        let engine = call.engine();
        let principal = call.principal.as_str();
        let needs_handle = args.operation != Operation::Begin;
        if needs_handle && args.handle.trim().is_empty() {
            return Err(Error::ArgumentInvalid {
                argument: "handle".to_owned(),
                detail: "the handle from begin is required".to_owned(),
            }
            .into());
        }
        let facts = AuditFacts {
            operation: Some(args.operation.as_str().to_owned()),
            handle_id: (!args.handle.is_empty()).then(|| args.handle.clone()),
            ..AuditFacts::default()
        };
        let outcome = match args.operation {
            Operation::Begin => engine.begin_transaction(principal).await,
            Operation::Commit => engine.commit(&args.handle, principal).await,
            Operation::Rollback => engine.rollback(&args.handle, principal).await,
            Operation::Savepoint => match validate_identifier("savepoint", &args.savepoint) {
                Ok(()) => {
                    engine
                        .savepoint(&args.handle, principal, &args.savepoint)
                        .await
                }
                Err(error) => Err(error),
            },
            Operation::RollbackTo => match validate_identifier("savepoint", &args.savepoint) {
                Ok(()) => {
                    engine
                        .rollback_to(&args.handle, principal, &args.savepoint)
                        .await
                }
                Err(error) => Err(error),
            },
            Operation::Status => engine.transaction_status(&args.handle, principal).await,
        };
        let handle = outcome.map_err(|error| ToolFailure::from(error).with_facts(facts.clone()))?;
        let text = format!(
            "transaction {} is {}{}{}\n",
            handle.id,
            handle.state.as_str(),
            if handle.savepoints.is_empty() {
                String::new()
            } else {
                format!(", savepoints: {}", handle.savepoints.join(", "))
            },
            if handle.state == crate::engine::HandleState::Open {
                format!(", expires in {} s", handle.expires_in_seconds)
            } else {
                handle
                    .advice
                    .as_ref()
                    .map_or_else(String::new, |advice| format!(". {advice}"))
            }
        );
        let facts = AuditFacts {
            handle_id: Some(handle.id.clone()),
            ..facts
        };
        let transaction_result = TransactionResult {
            operation: args.operation,
            handle,
        };
        let handle_id = transaction_result.handle.id.clone();
        let outcome = Ok(ToolOutput::structured(&transaction_result, text)?
            .with_facts(facts)
            .into());
        let added_report =
            transaction_report(&call, args.operation, &handle_id, args.savepoint.trim());
        match added_report {
            Some(added_report) => change::add_report(&call, outcome, "", added_report).await,
            None => outcome,
        }
    })
}

pub fn routes() -> Result<Vec<Route>, Error> {
    Ok(vec![route::<
        TransactionArgs,
        WithChange<TransactionResult>,
        _,
    >(
        &tool_specs::PG_TRANSACTION,
        DESCRIPTION,
        transaction,
    )?])
}
