use std::time::Duration;

use futures_util::future::BoxFuture;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use super::change::{self, AddedReport, WithChange, next_call};
use super::{AuditFacts, Call, Outcome, Route, ToolOutput, route};
use crate::audit::Decision;
use crate::config::Settings;
use crate::error::{Error, Result};
use crate::shape::UNTRUSTED_NOTICE;
use crate::tool_specs;

const CLUSTER_ACTION_DESCRIPTION: &str = "Run a switchover or a failover through the Patroni REST API. The operation is switchover for a planned handover or failover for a forced one, and candidate names the member that should take over. The caller must state the data loss it accepts in rpo_statement and must confirm; an empty statement is refused because a cluster action always risks losing WAL that has not reached the candidate. dry_run checks the arguments and OWNPG_PATRONI_URL and returns the planned request without sending it. Requests go to the base in OWNPG_PATRONI_URL, with OWNPG_PATRONI_TOKEN sent as a bearer token when set. The answer reports whether Patroni accepted the request, the HTTP status, and the response body cut to 2000 characters.";

const BASE_URL_VARIABLE: &str = "OWNPG_PATRONI_URL";
const OPERATION_DETAIL: &str = "use switchover or failover as the operation";
const CANDIDATE_DETAIL: &str = "name the member that should take over";
const RPO_DETAIL: &str = "state the data loss you accept; a cluster action can lose WAL";
const BASE_URL_DETAIL: &str =
    "set it to the Patroni REST API base, for example http://127.0.0.1:8009";
const REQUEST_TIMEOUT: Duration = Duration::from_secs(10);
const BODY_CAP: usize = 2_000;

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ClusterArgs {
    #[schemars(description = "switchover for a planned handover or failover for a forced one.")]
    pub operation: String,
    #[schemars(description = "The Patroni member that should take over.")]
    pub candidate: String,
    #[schemars(description = "The data loss you accept; the call is refused when it is empty.")]
    pub rpo_statement: String,
    #[serde(default)]
    #[schemars(
        description = "Check the arguments and the Patroni address without sending the request."
    )]
    pub dry_run: bool,
    #[serde(default)]
    #[schemars(
        description = "Confirm the cluster action; without it the call is refused and nothing runs."
    )]
    pub confirm: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, JsonSchema)]
pub struct ClusterAction {
    pub operation: String,
    pub candidate: String,
    pub is_accepted: bool,
    pub status: u16,
    pub body: String,
    pub dry_run: bool,
}

impl ClusterAction {
    fn render(&self) -> String {
        format!(
            "{UNTRUSTED_NOTICE}\n{} {}\naccepted: {}\nstatus: {}\n{}",
            self.operation, self.candidate, self.is_accepted, self.status, self.body
        )
    }
}

fn operation_of(text: &str) -> Result<&'static str> {
    match text.trim() {
        "switchover" => Ok("switchover"),
        "failover" => Ok("failover"),
        _ => Err(Error::ArgumentInvalid {
            argument: "operation".to_owned(),
            detail: OPERATION_DETAIL.to_owned(),
        }),
    }
}

fn validate(args: &ClusterArgs) -> Result<&'static str> {
    let operation = operation_of(&args.operation)?;
    if args.candidate.trim().is_empty() {
        return Err(Error::ArgumentInvalid {
            argument: "candidate".to_owned(),
            detail: CANDIDATE_DETAIL.to_owned(),
        });
    }
    if args.rpo_statement.trim().is_empty() {
        return Err(Error::ArgumentInvalid {
            argument: "rpo_statement".to_owned(),
            detail: RPO_DETAIL.to_owned(),
        });
    }
    Ok(operation)
}

fn require_confirm(args: &ClusterArgs, operation: &str) -> Result<()> {
    if args.confirm {
        return Ok(());
    }
    Err(Error::ConfirmationRequired {
        operation: "pg_cluster_action".to_owned(),
        reason: format!(
            "a {operation} through Patroni changes which member is primary and can lose WAL that has not reached the candidate"
        ),
        accepts_dry_run: true,
    })
}

fn payload(candidate: &str, operation: &str) -> serde_json::Value {
    if operation == "failover" {
        serde_json::json!({"candidate": candidate.trim(), "data_loss": "ok"})
    } else {
        serde_json::json!({"candidate": candidate.trim()})
    }
}

fn request_url(base: &str, operation: &str) -> String {
    format!("{}/{operation}", base.trim_end_matches('/'))
}

fn base_url(settings: &Settings) -> Result<String> {
    settings
        .patroni
        .url
        .as_ref()
        .map(|url| url.value.clone())
        .ok_or_else(|| Error::ConfigInvalid {
            setting: BASE_URL_VARIABLE.to_owned(),
            value: String::new(),
            detail: BASE_URL_DETAIL.to_owned(),
        })
}

fn reply(action: &ClusterAction, decision: Decision) -> Outcome {
    let facts = AuditFacts {
        operation: Some(action.operation.clone()),
        statement: Some(crate::shape::cut_graphemes(
            &format!("{} to {}", action.operation, action.candidate),
            crate::audit::SHORT_STATEMENT_CAP,
        )),
        decision: Some(decision),
        ..AuditFacts::default()
    };
    Ok(ToolOutput::structured(action, action.render())?
        .with_facts(facts)
        .into())
}

fn request_failure(error: &reqwest::Error, base: &str, url: &str, operation: &str) -> Error {
    if error.is_connect() || error.is_builder() {
        return Error::ConfigInvalid {
            setting: BASE_URL_VARIABLE.to_owned(),
            value: base.to_owned(),
            detail: format!("the Patroni request to {url} failed: {error}"),
        };
    }
    Error::CommitOutcomeUnknown {
        operation: format!("the {operation} request to Patroni"),
    }
}

pub fn cluster_action(call: Call, args: ClusterArgs) -> BoxFuture<'static, Outcome> {
    Box::pin(async move {
        let operation = validate(&args)?;
        let base = base_url(call.settings())?;
        let url = request_url(&base, operation);
        if args.dry_run {
            let action = ClusterAction {
                operation: operation.to_owned(),
                candidate: args.candidate.trim().to_owned(),
                is_accepted: false,
                status: 0,
                body: format!("dry run: the request to {url} was not sent"),
                dry_run: true,
            };
            return reply(&action, Decision::DryRun);
        }
        require_confirm(&args, operation)?;
        crate::connect::tls::ensure_tls_provider();
        let client = reqwest::Client::builder().timeout(REQUEST_TIMEOUT);
        let client = client.build();
        let client = client.map_err(|error| Error::ConfigInvalid {
            setting: BASE_URL_VARIABLE.to_owned(),
            value: base.clone(),
            detail: format!("the HTTP client could not be built: {error}"),
        })?;
        let mut request = client.post(&url).json(&payload(&args.candidate, operation));
        if let Some(token) = &call.settings().patroni.token {
            request = request.bearer_auth(token.value.expose());
        }
        let answer = request.send().await;
        let answer = answer.map_err(|error| request_failure(&error, &base, &url, operation))?;
        let status = answer.status();
        let body = answer.text().await;
        let body = body.map_err(|error| request_failure(&error, &base, &url, operation))?;
        let action = ClusterAction {
            operation: operation.to_owned(),
            candidate: args.candidate.trim().to_owned(),
            is_accepted: status.is_success(),
            status: status.as_u16(),
            body: crate::shape::cut_graphemes(&body, BODY_CAP),
            dry_run: false,
        };
        let added_report = AddedReport::new(
            format!("asked Patroni for a {operation} to `{}`", action.candidate),
            change::known_check(
                action.is_accepted,
                format!("Patroni answered with status {}", action.status),
            ),
            change::no_undo("a second switchover, to the old primary, brings the old order back"),
        )
        .next(next_call(
            &call,
            tool_specs::PG_TOPOLOGY.name,
            serde_json::json!({}),
            "see which member is primary now",
        ));
        let outcome = reply(&action, Decision::ConfirmedArgument);
        change::add_report(&call, outcome, "", added_report).await
    })
}

pub fn routes() -> Result<Vec<Route>> {
    Ok(vec![route::<ClusterArgs, WithChange<ClusterAction>, _>(
        &tool_specs::PG_CLUSTER_ACTION,
        CLUSTER_ACTION_DESCRIPTION,
        cluster_action,
    )?])
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(operation: &str) -> ClusterArgs {
        ClusterArgs {
            operation: operation.to_owned(),
            candidate: "db2".to_owned(),
            rpo_statement: "no committed transaction is lost".to_owned(),
            dry_run: false,
            confirm: true,
        }
    }

    #[test]
    fn the_payload_names_the_candidate_and_accepts_data_loss_only_on_failover() {
        assert_eq!(
            payload(" db2 ", "switchover"),
            serde_json::json!({"candidate": "db2"})
        );
        assert_eq!(
            payload("db2", "failover"),
            serde_json::json!({"candidate": "db2", "data_loss": "ok"})
        );
    }

    async fn failure_from(url: &str) -> Error {
        crate::connect::tls::ensure_tls_provider();
        let client = reqwest::Client::builder()
            .no_proxy()
            .timeout(Duration::from_millis(200))
            .build()
            .unwrap();
        let error = client.post(url).send().await.unwrap_err();
        request_failure(&error, url, url, "switchover")
    }

    #[tokio::test]
    async fn a_request_that_patroni_received_but_never_answered_has_an_unknown_outcome() {
        let silent = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = silent.local_addr().unwrap();
        let lost = failure_from(&format!("http://{address}/switchover")).await;
        assert_eq!(lost.id().as_str(), "commit.outcome_unknown");
        drop(silent);
        let refused = failure_from(&format!("http://{address}/switchover")).await;
        assert_eq!(refused.id().as_str(), "config.invalid");
    }

    #[test]
    fn the_url_joins_the_base_without_doubling_the_slash() {
        assert_eq!(
            request_url("http://127.0.0.1:8009", "switchover"),
            "http://127.0.0.1:8009/switchover"
        );
        assert_eq!(
            request_url("http://127.0.0.1:8009/", "failover"),
            "http://127.0.0.1:8009/failover"
        );
    }

    #[test]
    fn the_guard_checks_the_operation_candidate_rpo_and_confirmation_in_order() {
        let mut attempt = args("promote");
        attempt.candidate = String::new();
        attempt.rpo_statement = String::new();
        attempt.confirm = false;
        let refused = validate(&attempt).unwrap_err();
        assert!(
            matches!(&refused, Error::ArgumentInvalid { argument, .. } if argument.as_str() == "operation"),
            "{refused}"
        );
        attempt.operation = "switchover".to_owned();
        let refused = validate(&attempt).unwrap_err();
        assert!(
            matches!(&refused, Error::ArgumentInvalid { argument, .. } if argument.as_str() == "candidate"),
            "{refused}"
        );
        attempt.candidate = "db2".to_owned();
        let refused = validate(&attempt).unwrap_err();
        assert!(
            matches!(
                &refused,
                Error::ArgumentInvalid { argument, .. } if argument.as_str() == "rpo_statement"
            ),
            "{refused}"
        );
        attempt.rpo_statement = "zero".to_owned();
        assert!(matches!(validate(&attempt), Ok("switchover")));
        assert!(matches!(validate(&args("failover")), Ok("failover")));
        attempt.confirm = false;
        let refused = require_confirm(&attempt, "switchover").unwrap_err();
        assert!(
            matches!(
                &refused,
                Error::ConfirmationRequired { operation, accepts_dry_run, .. }
                    if operation.as_str() == "pg_cluster_action" && *accepts_dry_run
            ),
            "{refused}"
        );
        assert!(refused.remedy().contains("dry_run"));
        attempt.confirm = true;
        assert!(require_confirm(&attempt, "switchover").is_ok());
    }
}
