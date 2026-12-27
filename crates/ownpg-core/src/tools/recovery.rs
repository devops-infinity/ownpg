use rmcp::model::JsonObject;
use serde_json::{Value, json};

use super::{DATABASE_ARGUMENT, SCHEMA_ARGUMENT};
use crate::error::{Error, HandleTrouble};
use crate::tool_specs::{self, TargetLevel, ToolSpec};

const RETRY_AFTER_SECS: u64 = 2;

pub type MayCall<'a> = &'a (dyn Fn(&ToolSpec) -> bool + Sync);

struct Offers<'a> {
    tool: &'a ToolSpec,
    arguments: &'a JsonObject,
    may_call: MayCall<'a>,
}

#[must_use]
pub fn suggestions(
    tool: &ToolSpec,
    error: &Error,
    arguments: &JsonObject,
    may_call: MayCall<'_>,
) -> Vec<Value> {
    let offers = Offers {
        tool,
        arguments,
        may_call,
    };
    match error {
        Error::BudgetSpent { wait_seconds, .. } => {
            offers.same_call_after(*wait_seconds, "the budget of this caller was spent")
        }
        Error::ApprovalRequired {
            subject, checksum, ..
        } => {
            let mut request = json!({ "operation": "request", "subject": subject });
            if !checksum.is_empty()
                && let Some(fields) = request.as_object_mut()
            {
                fields.insert("checksum".to_owned(), json!(checksum));
            }
            offers.offer(
                "pg_approval",
                request,
                "asks for the approval; another caller has to decide it",
            )
        }
        Error::ExtensionMissing { name } => offers.offer(
            "pg_extension",
            json!({ "operation": "create", "name": name }),
            "installs the extension that this tool needs",
        ),
        Error::ExtensionOutdated { name, .. } => offers.offer(
            "pg_extension",
            json!({ "operation": "update", "name": name }),
            "updates the extension to the version this tool needs",
        ),
        Error::ServerNotReady { .. } | Error::PoolExhausted { .. } => {
            offers.same_call_later("the server was busy or not ready")
        }
        Error::ConnectFailed { .. }
            if matches!(
                crate::connect::refusal_state(error),
                Some("53300" | "57P03")
            ) =>
        {
            offers.same_call_later("the server had no room for the connection yet")
        }
        Error::HandleState {
            handle,
            state,
            trouble,
        } => offers.after_a_handle(handle, state, *trouble),
        Error::SqlFailed {
            sqlstate: Some(state),
            message,
        } => offers.after_a_statement(state, message),
        Error::CommitOutcomeUnknown { operation } => offers.after_a_lost_commit(operation),
        Error::DatabaseNotCreated { database } => offers.offer(
            "pg_database",
            json!({ "operation": "create", "name": database }),
            "creates the database this server works in; the next call finds it",
        ),
        Error::ArgumentInvalid { argument, .. } if argument == DATABASE_ARGUMENT => offers.server(
            "pg_run_query",
            json!({ "sql": "SELECT datname FROM pg_catalog.pg_database WHERE datallowconn ORDER BY 1" }),
            "see the databases of this server",
        ),
        Error::ArgumentInvalid { argument, .. }
            if argument == SCHEMA_ARGUMENT && tool.target_level == TargetLevel::Schema =>
        {
            let mut offered = json!({ "object_types": ["schema"] });
            offers.carry(&mut offered, DATABASE_ARGUMENT);
            offers.server(
                "pg_list_objects",
                offered,
                "see the schemas of the database",
            )
        }
        _ => Vec::new(),
    }
}

impl Offers<'_> {
    fn given(&self, name: &str) -> Option<&str> {
        self.arguments
            .get(name)
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|text| !text.is_empty())
    }

    fn carry(&self, arguments: &mut Value, name: &str) {
        if let (Some(given), Some(object)) = (self.given(name), arguments.as_object_mut()) {
            object
                .entry(name.to_owned())
                .or_insert_with(|| json!(given));
        }
    }

    fn server(&self, name: &str, arguments: Value, reason: &str) -> Vec<Value> {
        tool_specs::spec(name)
            .filter(|spec| (self.may_call)(spec))
            .map(|_| json!({ "tool": name, "arguments": arguments, "reason": reason }))
            .into_iter()
            .collect()
    }

    fn offer(&self, name: &str, mut arguments: Value, reason: &str) -> Vec<Value> {
        let target_level =
            tool_specs::spec(name).map_or(TargetLevel::Server, |spec| spec.target_level);
        if target_level != TargetLevel::Server {
            self.carry(&mut arguments, DATABASE_ARGUMENT);
        }
        if target_level == TargetLevel::Schema {
            self.carry(&mut arguments, SCHEMA_ARGUMENT);
        }
        self.server(name, arguments, reason)
    }

    fn same_call_later(&self, why: &str) -> Vec<Value> {
        self.same_call_after(RETRY_AFTER_SECS, why)
    }

    fn same_call_after(&self, wait_seconds: u64, why: &str) -> Vec<Value> {
        let (arguments, had_secrets) = crate::secrets::arguments_without_secrets(self.arguments);
        let reason = if had_secrets {
            format!("{why}; wait, add the password that is left out here, and retry this call once")
        } else {
            format!("{why}; wait and retry this call once")
        };
        let mut call = self.server(self.tool.name, Value::Object(arguments), &reason);
        if let Some(first) = call.first_mut()
            && let Some(object) = first.as_object_mut()
        {
            object.insert("afterSecs".to_owned(), json!(wait_seconds));
        }
        call
    }

    fn after_a_statement(&self, state: &str, message: &str) -> Vec<Value> {
        let lower = message.to_ascii_lowercase();
        match state {
            "42704" if lower.contains("configuration parameter") => self.offer(
                "pg_settings",
                json!({}),
                "find the exact name of the parameter",
            ),
            "42704" if lower.starts_with("role ") => self.offer(
                "pg_run_query",
                json!({ "sql": "SELECT rolname FROM pg_catalog.pg_roles ORDER BY 1" }),
                "see the roles of this server",
            ),
            "42704" if lower.starts_with("user mapping ") => Vec::new(),
            "42704" if lower.starts_with("extension ") => self.offer(
                "pg_extension",
                json!({ "operation": "list_available" }),
                "see the extensions this server can install",
            ),
            "42883" if lower.starts_with("operator ") => Vec::new(),
            "3F000" => self.offer(
                "pg_list_objects",
                json!({ "object_types": ["schema"] }),
                "see the schemas of the database",
            ),
            "42P01" | "42883" | "42704" => self.offer(
                "pg_list_objects",
                json!({}),
                "the name was not found; list the objects of the schema first",
            ),
            "42703" => self.given("table").map_or_else(Vec::new, |table| {
                self.offer(
                    "pg_describe",
                    json!({ "name": table }),
                    "read the names of the columns",
                )
            }),
            "55P03" | "40P01" => {
                self.offer("pg_locks", json!({}), "see which session holds the lock")
            }
            "57014" if !lower.contains("user request") => {
                self.given("sql").map_or_else(Vec::new, |sql| {
                    self.offer(
                        "pg_explain",
                        json!({ "sql": crate::secrets::text_without_secrets(sql) }),
                        "see where the time goes, without running the statement",
                    )
                })
            }
            "25006" => self.offer(
                "pg_topology",
                json!({}),
                "says whether this server is a standby, and of which primary",
            ),
            "53300" | "57P03" => {
                self.same_call_later("the server had no room for the connection yet")
            }
            "25P02" => self.given("transaction").map_or_else(Vec::new, |handle| {
                self.offer(
                    "pg_transaction",
                    json!({ "operation": "rollback", "handle": handle }),
                    "ends the transaction that a failed statement aborted",
                )
            }),
            _ => Vec::new(),
        }
    }

    fn after_a_lost_commit(&self, operation: &str) -> Vec<Value> {
        let transaction = operation
            .rsplit_once("transaction ")
            .map(|(_, id)| id)
            .filter(|id| !id.is_empty() && id.bytes().all(|byte| byte.is_ascii_digit()));
        transaction.map_or_else(Vec::new, |id| {
            self.offer(
                "pg_run_query",
                json!({ "sql": format!("SELECT pg_catalog.pg_xact_status('{id}'::xid8) AS state") }),
                "says whether that transaction committed or was rolled back",
            )
        })
    }

    fn after_a_handle(&self, handle: &str, state: &str, trouble: HandleTrouble) -> Vec<Value> {
        let transaction = |operation: &str, reason: &str| {
            self.offer(
                "pg_transaction",
                json!({ "operation": operation, "handle": handle }),
                reason,
            )
        };
        match trouble {
            HandleTrouble::Ended | HandleTrouble::TimeLimit | HandleTrouble::OfAnother => self
                .offer(
                    "pg_transaction",
                    json!({ "operation": "begin" }),
                    "this handle cannot be used; begin a transaction of your own",
                ),
            HandleTrouble::StillOpen => {
                let mut calls = transaction("commit", "keeps what the open transaction did");
                calls.extend(transaction("rollback", "gives up what it did"));
                calls
            }
            HandleTrouble::NoSavepoint => {
                transaction("status", "see the savepoints of this transaction")
            }
            HandleTrouble::ChangeLost
            | HandleTrouble::ChangeRunning
            | HandleTrouble::InUse
            | HandleTrouble::AtTheLimit => {
                self.same_call_later("the server was busy with other work")
            }
            HandleTrouble::OutcomeUnknown => self.after_a_lost_commit(state),
            HandleTrouble::Committed
            | HandleTrouble::UnknownHandle
            | HandleTrouble::CursorGone
            | HandleTrouble::CursorsOpen => Vec::new(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tool_specs::PG_RUN_QUERY;

    fn local() -> MayCall<'static> {
        &|_| true
    }

    #[test]
    fn a_busy_server_offers_the_same_call_after_a_wait() {
        let error = Error::PoolExhausted { waited_seconds: 1 };
        let suggestions = suggestions(&PG_RUN_QUERY, &error, &JsonObject::new(), local());
        assert_eq!(suggestions.len(), 1);
        assert_eq!(suggestions[0]["tool"], "pg_run_query");
        assert_eq!(suggestions[0]["afterSecs"], 2);
    }

    #[test]
    fn an_expired_handle_offers_a_new_transaction() {
        let error = Error::HandleState {
            handle: "h1".to_owned(),
            state: "closed".to_owned(),
            trouble: HandleTrouble::Ended,
        };
        let suggestions = suggestions(&PG_RUN_QUERY, &error, &JsonObject::new(), local());
        assert_eq!(suggestions[0]["tool"], "pg_transaction");
        assert_eq!(suggestions[0]["arguments"]["operation"], "begin");
    }

    #[test]
    fn each_state_of_a_handle_offers_what_helps_there() {
        let arguments = json!({"sql": "SELECT 1"}).as_object().cloned().unwrap();
        let offered = |trouble: HandleTrouble| {
            let error = Error::HandleState {
                handle: "h1".to_owned(),
                state: "x".to_owned(),
                trouble,
            };
            suggestions(&PG_RUN_QUERY, &error, &arguments, local())
        };
        let open = offered(HandleTrouble::StillOpen);
        assert_eq!(
            open[0]["arguments"],
            json!({"operation": "commit", "handle": "h1"})
        );
        assert_eq!(open[1]["arguments"]["operation"], "rollback");
        let busy = offered(HandleTrouble::ChangeRunning);
        assert_eq!(busy[0]["tool"], "pg_run_query");
        assert_eq!(busy[0]["arguments"]["sql"], "SELECT 1");
        assert_eq!(busy[0]["afterSecs"], 2);
        let missing = offered(HandleTrouble::NoSavepoint);
        assert_eq!(missing[0]["arguments"]["operation"], "status");
        assert!(offered(HandleTrouble::CursorGone).is_empty());
        assert!(offered(HandleTrouble::Committed).is_empty());
        assert!(offered(HandleTrouble::UnknownHandle).is_empty());
        assert!(offered(HandleTrouble::OutcomeUnknown).is_empty());
        assert_eq!(
            offered(HandleTrouble::TimeLimit)[0]["arguments"]["operation"],
            "begin"
        );
    }

    #[test]
    fn a_missing_relation_offers_the_object_list() {
        let error = Error::SqlFailed {
            message: String::new(),
            sqlstate: Some("42P01".to_owned()),
        };
        let suggestions = suggestions(&PG_RUN_QUERY, &error, &JsonObject::new(), local());
        assert_eq!(suggestions[0]["tool"], "pg_list_objects");
    }

    #[test]
    fn a_wrong_database_or_schema_offers_the_list_and_a_missing_privilege_offers_no_list() {
        let named = |argument: &str| Error::ArgumentInvalid {
            argument: argument.to_owned(),
            detail: String::new(),
        };
        let offered =
            |error: &Error| suggestions(&PG_RUN_QUERY, error, &JsonObject::new(), local());
        assert_eq!(offered(&named("database"))[0]["tool"], "pg_run_query");
        assert_eq!(offered(&named("schema"))[0]["tool"], "pg_list_objects");
        assert!(offered(&named("table")).is_empty());
        let without_schema = suggestions(
            &tool_specs::PG_LOCKS,
            &named("schema"),
            &JsonObject::new(),
            local(),
        );
        assert!(without_schema.is_empty(), "{without_schema:?}");
        let refused = Error::SqlFailed {
            message: String::new(),
            sqlstate: Some("42501".to_owned()),
        };
        assert!(offered(&refused).is_empty());
    }

    #[test]
    fn a_caller_without_the_scope_gets_no_offer() {
        let error = Error::HandleState {
            handle: "h1".to_owned(),
            state: "closed".to_owned(),
            trouble: HandleTrouble::Ended,
        };
        let is_read_tool = |spec: &ToolSpec| spec.scope == crate::tool_specs::SCOPE_READ;
        let suggestions = suggestions(&PG_RUN_QUERY, &error, &JsonObject::new(), &is_read_tool);
        assert!(suggestions.is_empty());
    }

    #[test]
    fn each_failed_statement_offers_what_helps_there_and_nothing_else() {
        let arguments = json!({
            "sql": "SELECT a FROM t", "table": "t", "transaction": "h1",
            "database": "other", "schema": "app"
        })
        .as_object()
        .cloned()
        .unwrap();
        let offered = |state: &str, message: &str| {
            let error = Error::SqlFailed {
                message: message.to_owned(),
                sqlstate: Some(state.to_owned()),
            };
            suggestions(&PG_RUN_QUERY, &error, &arguments, local())
        };
        for (state, message, tool) in [
            ("42P01", "relation \"t\" does not exist", "pg_list_objects"),
            ("42703", "column \"a\" does not exist", "pg_describe"),
            ("42704", "role \"x\" does not exist", "pg_run_query"),
            (
                "42704",
                "unrecognized configuration parameter \"x\"",
                "pg_settings",
            ),
            (
                "55P03",
                "canceling statement due to lock timeout",
                "pg_locks",
            ),
            (
                "57014",
                "canceling statement due to statement timeout",
                "pg_explain",
            ),
            ("25P02", "current transaction is aborted", "pg_transaction"),
            (
                "25006",
                "cannot execute INSERT in a read-only transaction",
                "pg_topology",
            ),
        ] {
            let calls = offered(state, message);
            assert_eq!(calls[0]["tool"], tool, "{state} {message}");
            assert_eq!(calls[0]["arguments"]["database"], "other", "{calls:?}");
        }
        for (state, message) in [
            ("42601", "syntax error at or near \"x\""),
            (
                "42804",
                "column \"a\" is of type integer but expression is of type text",
            ),
            ("42883", "operator does not exist: text = integer"),
            ("57014", "canceling statement due to user request"),
            ("23505", "duplicate key value"),
        ] {
            assert!(offered(state, message).is_empty(), "{state} {message}");
        }
    }

    #[test]
    fn a_lost_commit_offers_the_state_of_its_transaction() {
        let offered = |operation: &str| {
            let error = Error::CommitOutcomeUnknown {
                operation: operation.to_owned(),
            };
            suggestions(&PG_RUN_QUERY, &error, &JsonObject::new(), local())
        };
        let calls = offered("COMMIT of transaction 7421");
        assert!(
            calls[0]["arguments"]["sql"]
                .as_str()
                .unwrap()
                .contains("pg_xact_status('7421'::xid8)")
        );
        assert!(offered("COMMIT").is_empty());
    }

    #[test]
    fn a_database_that_is_not_there_yet_offers_its_creation() {
        let error = Error::DatabaseNotCreated {
            database: "shop".to_owned(),
        };
        let calls = suggestions(&PG_RUN_QUERY, &error, &JsonObject::new(), local());
        assert_eq!(calls[0]["tool"], "pg_database");
        assert_eq!(
            calls[0]["arguments"],
            json!({"operation": "create", "name": "shop"})
        );
    }
}
