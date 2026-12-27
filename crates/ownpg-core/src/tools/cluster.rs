use std::time::Duration;

use futures_util::future::BoxFuture;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use super::change::{self, AddedReport, TypedCall, WithChange, next_call};
use super::{AuditFacts, Call, Outcome, Route, ToolFailure, ToolOutput, route};
use crate::audit::Decision;
use crate::config::Settings;
use crate::error::{Error, Result};
use crate::secrets::text_without_secrets;
use crate::shape::UNTRUSTED_NOTICE;
use crate::tool_specs;

const CLUSTER_ACTION_DESCRIPTION: &str = "Run a switchover or a failover through the Patroni REST API. The operation is switchover for a planned handover or failover for a forced one, and candidate names the member that should take over. The caller must state the data loss it accepts in rpo_statement and must confirm; an empty statement is refused because a cluster action always risks losing WAL that has not reached the candidate. dry_run checks the arguments and OWNPG_PATRONI_URL and returns the planned request without sending it. Requests go to the base in OWNPG_PATRONI_URL, with OWNPG_PATRONI_TOKEN sent as a bearer token when set. The answer reports whether Patroni accepted the request, the HTTP status, and the response body cut to 2000 characters.";

const BASE_URL_VARIABLE: &str = "OWNPG_PATRONI_URL";
const OPERATION_DETAIL: &str = "use switchover or failover as the operation";
const CANDIDATE_DETAIL: &str = "name the member that should take over";
const RPO_DETAIL: &str = "state the data loss you accept; a cluster action can lose WAL";
const BASE_URL_DETAIL: &str =
    "set it to the Patroni REST API base, for example http://127.0.0.1:8009";
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const REQUEST_TIMEOUT: Duration = Duration::from_secs(60);
const READ_CAP: usize = 65_536;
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

fn shown_cause(error: &reqwest::Error) -> String {
    text_without_secrets(&crate::server::http::with_causes(error))
}

fn request_failure(error: &reqwest::Error, base: &str, operation: &str) -> Error {
    if error.is_connect() || error.is_builder() {
        return Error::ConfigInvalid {
            setting: BASE_URL_VARIABLE.to_owned(),
            value: text_without_secrets(base),
            detail: format!(
                "the {operation} request did not reach Patroni: {}",
                shown_cause(error)
            ),
        };
    }
    Error::CommitOutcomeUnknown {
        operation: format!("the {operation} request to Patroni"),
    }
}

fn see_the_members(call: &Call) -> Option<TypedCall> {
    next_call(
        call,
        tool_specs::PG_TOPOLOGY.name,
        serde_json::json!({}),
        "see which member is primary now",
    )
}

fn with_the_way_on(call: &Call, error: Error) -> ToolFailure {
    if !error.leaves_outcome_unknown() {
        return error.into();
    }
    ToolFailure::from(error)
        .with_note("Patroni goes on with a request that it took. Look at the members now and again in a minute, here or with `patronictl list`, before you ask for the action again.")
        .with_next_calls(change::as_values([see_the_members(call)]))
}

fn http_client() -> Result<reqwest::Client> {
    static ANNOUNCED: std::sync::Once = std::sync::Once::new();
    ANNOUNCED.call_once(|| crate::server::http::announce_proxy("Patroni"));
    crate::connect::tls::ensure_tls_provider();
    reqwest::Client::builder()
        .user_agent(format!("ownpg/{}", crate::VERSION))
        .connect_timeout(CONNECT_TIMEOUT)
        .timeout(REQUEST_TIMEOUT)
        .build()
        .map_err(|error| Error::ProtocolFailed {
            detail: format!(
                "the HTTP client could not be built: {}",
                shown_cause(&error)
            ),
        })
}

async fn capped_body(mut answer: reqwest::Response) -> String {
    let mut body = Vec::new();
    while body.len() < READ_CAP {
        match answer.chunk().await {
            Ok(Some(chunk)) => {
                let room = READ_CAP.saturating_sub(body.len());
                body.extend(chunk.iter().take(room));
            }
            Ok(None) => break,
            Err(error) => {
                return format!(
                    "the rest of the answer could not be read: {}",
                    shown_cause(&error)
                );
            }
        }
    }
    text_without_secrets(&String::from_utf8_lossy(&body))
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
                body: format!(
                    "dry run: the request to {} was not sent",
                    text_without_secrets(&url)
                ),
                dry_run: true,
            };
            return reply(&action, Decision::DryRun);
        }
        require_confirm(&args, operation)?;
        let mut request = http_client()?
            .post(&url)
            .json(&payload(&args.candidate, operation));
        if let Some(token) = &call.settings().patroni.token {
            request = request.bearer_auth(token.value.expose());
        }
        let answer = request
            .send()
            .await
            .map_err(|error| with_the_way_on(&call, request_failure(&error, &base, operation)))?;
        let status = answer.status();
        let body = capped_body(answer).await;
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
        .next(see_the_members(&call));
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
        request_failure(&error, url, "switchover")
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
        let shown = failure_from(&format!("http://admin:hunter2@{address}/switchover"))
            .await
            .to_string();
        assert!(!shown.contains("hunter2"), "{shown}");
        assert!(shown.contains("refused"), "the cause is named: {shown}");
    }

    #[tokio::test]
    async fn a_long_answer_is_read_up_to_the_cap() {
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let serve = async {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut request = [0_u8; 1_024];
            let _ = stream.read(&mut request).await.unwrap();
            let length = READ_CAP * 2;
            let head = format!("HTTP/1.1 200 OK\r\ncontent-length: {length}\r\n\r\n");
            let _ = stream.write_all(head.as_bytes()).await;
            let _ = stream.write_all(&vec![b'x'; length]).await;
        };
        let read = async {
            crate::connect::tls::ensure_tls_provider();
            let client = reqwest::Client::builder().no_proxy().build().unwrap();
            let answer = client
                .get(format!("http://{address}/"))
                .send()
                .await
                .unwrap();
            capped_body(answer).await
        };
        let ((), body) = tokio::join!(serve, read);
        assert_eq!(body.len(), READ_CAP);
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
