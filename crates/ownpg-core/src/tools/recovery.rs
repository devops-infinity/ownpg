use rmcp::model::JsonObject;
use serde_json::{Value, json};

use crate::error::Error;
use crate::identity::Principal;
use crate::tool_specs::{self, ToolSpec};

const RETRY_AFTER_SECS: u64 = 2;

#[must_use]
pub fn suggestions(
    tool: &ToolSpec,
    error: &Error,
    arguments: &JsonObject,
    principal: &Principal,
) -> Vec<Value> {
    match error {
        Error::ServerNotReady { .. } | Error::PoolExhausted { .. } => {
            let mut call = offer(
                tool.name,
                Value::Object(arguments.clone()),
                "the server was busy or not ready; wait and retry this call once",
                principal,
            );
            if let Some(first) = call.first_mut()
                && let Some(object) = first.as_object_mut()
            {
                object.insert("afterSecs".to_owned(), json!(RETRY_AFTER_SECS));
            }
            call
        }
        Error::HandleState { .. } => offer(
            "pg_transaction",
            json!({ "operation": "begin" }),
            "the transaction handle is closed or expired; begin a new one",
            principal,
        ),
        Error::SqlFailed {
            sqlstate: Some(state),
            ..
        } if state.starts_with("42") => offer(
            "pg_list_objects",
            json!({}),
            "the table or column is not in the scoped schema; list the objects first",
            principal,
        ),
        _ => Vec::new(),
    }
}

fn offer(name: &str, arguments: Value, reason: &str, principal: &Principal) -> Vec<Value> {
    call(name, arguments, reason, principal)
        .into_iter()
        .collect()
}

#[must_use]
pub fn call(name: &str, arguments: Value, reason: &str, principal: &Principal) -> Option<Value> {
    let spec = tool_specs::spec(name)?;
    if !principal.allows(spec.scope) {
        return None;
    }
    Some(json!({
        "tool": name,
        "arguments": arguments,
        "reason": reason,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tool_specs::PG_RUN_QUERY;

    fn local() -> Principal {
        Principal::local(Some("rehearsal"))
    }

    #[test]
    fn a_busy_server_offers_the_same_call_after_a_wait() {
        let error = Error::PoolExhausted { waited_seconds: 1 };
        let suggestions = suggestions(&PG_RUN_QUERY, &error, &JsonObject::new(), &local());
        assert_eq!(suggestions.len(), 1);
        assert_eq!(suggestions[0]["tool"], "pg_run_query");
        assert_eq!(suggestions[0]["afterSecs"], 2);
    }

    #[test]
    fn an_expired_handle_offers_a_new_transaction() {
        let error = Error::HandleState {
            handle: "h1".to_owned(),
            state: "closed".to_owned(),
        };
        let suggestions = suggestions(&PG_RUN_QUERY, &error, &JsonObject::new(), &local());
        assert_eq!(suggestions[0]["tool"], "pg_transaction");
        assert_eq!(suggestions[0]["arguments"]["operation"], "begin");
    }

    #[test]
    fn a_missing_relation_offers_the_object_list() {
        let error = Error::SqlFailed {
            message: String::new(),
            sqlstate: Some("42P01".to_owned()),
        };
        let suggestions = suggestions(&PG_RUN_QUERY, &error, &JsonObject::new(), &local());
        assert_eq!(suggestions[0]["tool"], "pg_list_objects");
    }

    #[test]
    fn a_caller_without_the_scope_gets_no_offer() {
        let error = Error::HandleState {
            handle: "h1".to_owned(),
            state: "closed".to_owned(),
        };
        let reader = Principal::from_token(
            "reader".to_owned(),
            crate::identity::PrincipalKind::Bearer,
            vec![crate::tool_specs::SCOPE_READ.to_owned()],
        );
        let suggestions = suggestions(&PG_RUN_QUERY, &error, &JsonObject::new(), &reader);
        assert!(suggestions.is_empty());
    }
}
