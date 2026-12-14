use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use axum::Json;
use axum::extract::rejection::JsonRejection;
use axum::extract::{Extension, Path as AxumPath, State};
use axum::http::{StatusCode, header};
use axum::response::{IntoResponse, Response};
use rmcp::model::JsonObject;
use serde_json::{Map, Value, json};
use tokio_util::sync::CancellationToken;

use super::Gatekeeper;
use crate::config::MCP_PATH;
use crate::error::ErrorId;
use crate::identity::Principal;
use crate::server::RoundTrip;
use crate::tools::{Reply, Route, ToolFailure};

pub const REST_PREFIX: &str = "/v1";
pub const TOOLS_PATH: &str = "/v1/tools";
pub const TOOL_PATH: &str = "/v1/tools/{name}";
pub const OPENAPI_PATH: &str = "/v1/openapi.json";
pub const CAPABILITIES_PATH: &str = "/v1/capabilities";
pub const SKILL_PATH: &str = "/v1/skill";

const PROBLEM_CONTENT_TYPE: &str = "application/problem+json";
const MARKDOWN_CONTENT_TYPE: &str = "text/markdown; charset=utf-8";

static NEXT_REST_CALL: AtomicU64 = AtomicU64::new(1);

#[must_use]
pub fn tool_name(path: &str) -> Option<&str> {
    let name = path.strip_prefix(TOOLS_PATH)?.strip_prefix('/')?;
    (!name.is_empty() && !name.contains('/') && !name.contains('%')).then_some(name)
}

pub async fn list_tools(
    State(gatekeeper): State<Arc<Gatekeeper>>,
    Extension(principal): Extension<Principal>,
) -> Json<Value> {
    let tools: Vec<Value> = gatekeeper
        .server
        .routes()
        .iter()
        .filter(|route| {
            principal.allows(route.spec.scope)
                && gatekeeper
                    .server
                    .policy_permits(&principal.name, route.spec.name)
        })
        .filter_map(tool_entry)
        .collect();
    Json(json!({ "tool_count": tools.len(), "tools": tools }))
}

pub async fn get_tool(
    State(gatekeeper): State<Arc<Gatekeeper>>,
    Extension(principal): Extension<Principal>,
    AxumPath(name): AxumPath<String>,
) -> Response {
    let Some(route) = gatekeeper.server.route(&name) else {
        return problem(
            StatusCode::NOT_FOUND,
            "tool.not_found",
            format!("no tool is named {name}"),
            format!("GET {TOOLS_PATH} lists every tool this server answers"),
        );
    };
    if !principal.allows(route.spec.scope) {
        return problem(
            StatusCode::FORBIDDEN,
            "scope.insufficient",
            format!("this caller's token does not grant {}", route.spec.scope),
            "Ask the operator for the grant; do not retry the same request".to_owned(),
        );
    }
    match tool_entry(route) {
        Some(entry) => Json(entry).into_response(),
        None => problem(
            StatusCode::INTERNAL_SERVER_ERROR,
            "protocol.failed",
            format!("the schema of {name} could not be serialized"),
            "This is a server fault; report it".to_owned(),
        ),
    }
}

pub async fn call_tool(
    State(gatekeeper): State<Arc<Gatekeeper>>,
    Extension(principal): Extension<Principal>,
    AxumPath(name): AxumPath<String>,
    body: Result<Json<Value>, JsonRejection>,
) -> Response {
    let Some(route) = gatekeeper.server.route(&name) else {
        return problem(
            StatusCode::NOT_FOUND,
            "tool.not_found",
            format!("no tool is named {name}"),
            format!("GET {TOOLS_PATH} lists every tool this server answers"),
        );
    };
    if !principal.allows(route.spec.scope) {
        return problem(
            StatusCode::FORBIDDEN,
            "scope.insufficient",
            format!("this caller's token does not grant {}", route.spec.scope),
            "Ask the operator for the grant; do not retry the same request".to_owned(),
        );
    }
    let arguments: JsonObject = match body {
        Ok(Json(Value::Object(map))) => map,
        Ok(Json(Value::Null)) => JsonObject::new(),
        Ok(Json(_)) => {
            return problem(
                StatusCode::BAD_REQUEST,
                "argument.invalid",
                "the request body must be a JSON object of tool arguments".to_owned(),
                format!("GET {TOOL_PATH} lists the arguments of {name}"),
            );
        }
        Err(rejection) => {
            return problem(
                StatusCode::BAD_REQUEST,
                "argument.invalid",
                rejection.body_text(),
                format!("Send a JSON object body; GET {TOOL_PATH} lists the arguments of {name}"),
            );
        }
    };
    let request_id = format!("rest-{}", NEXT_REST_CALL.fetch_add(1, Ordering::Relaxed));
    let next_arguments = arguments.clone();
    match gatekeeper.server.run_once_check(
        &principal.name,
        &name,
        route.spec.is_read_only,
        &next_arguments,
    ) {
        Ok(None) => {}
        Ok(Some(replay)) => return (StatusCode::OK, Json(replay)).into_response(),
        Err(error) => {
            let failure = ToolFailure::from(error);
            return failure_problem(failure, Vec::new());
        }
    }
    let round_trip = RoundTrip {
        request_state: None,
        input_responses: None,
        can_elicit: false,
        progress: None,
        older_peer: None,
        principal: principal.clone(),
    };
    let outcome = gatekeeper
        .server
        .call(
            &name,
            arguments,
            request_id,
            CancellationToken::new(),
            round_trip,
        )
        .await;
    match outcome {
        Some(Ok(Reply::Output(output))) => {
            match serde_json::to_value(output.into_call_result(gatekeeper.server.result_text())) {
                Ok(result) => {
                    gatekeeper.server.run_once_settle(
                        &principal.name,
                        &name,
                        &next_arguments,
                        result.clone(),
                    );
                    (StatusCode::OK, Json(result)).into_response()
                }
                Err(error) => problem(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "protocol.failed",
                    format!("the result of {name} could not be serialized: {error}"),
                    "This is a server fault; report it".to_owned(),
                ),
            }
        }
        Some(Ok(Reply::InputRequired(_))) => {
            gatekeeper
                .server
                .run_once_abandon(&principal.name, &name, &next_arguments);
            problem(
                StatusCode::CONFLICT,
                "confirmation.required",
                format!("{name} asks for confirmation, which REST cannot prompt for"),
                "Send the same call again with confirm set to true after showing the user the dry run"
                    .to_owned(),
            )
        }
        Some(Err(failure)) => {
            gatekeeper
                .server
                .run_once_abandon(&principal.name, &name, &next_arguments);
            let suggestions = crate::tools::recovery::suggestions(
                route.spec,
                failure.error(),
                &next_arguments,
                &principal,
            );
            failure_problem(failure, suggestions)
        }
        None => problem(
            StatusCode::NOT_FOUND,
            "tool.not_found",
            format!("no tool is named {name}"),
            format!("GET {TOOLS_PATH} lists every tool this server answers"),
        ),
    }
}

pub async fn capabilities(State(gatekeeper): State<Arc<Gatekeeper>>) -> Json<Value> {
    Json(json!({
        "name": "ownpg",
        "version": crate::VERSION,
        "protocolVersions": crate::server::SUPPORTED_VERSIONS
            .iter()
            .map(|version| version.as_str())
            .collect::<Vec<_>>(),
        "transports": ["stdio", "http"],
        "mcp": MCP_PATH,
        "rest": REST_PREFIX,
        "tools": gatekeeper.server.routes().len(),
        "openapi": OPENAPI_PATH,
        "skill": SKILL_PATH,
    }))
}

pub async fn skill() -> Response {
    (
        [(header::CONTENT_TYPE, MARKDOWN_CONTENT_TYPE)],
        crate::skill::markdown(),
    )
        .into_response()
}

pub async fn openapi(State(gatekeeper): State<Arc<Gatekeeper>>) -> Json<Value> {
    let mut paths = Map::new();
    paths.insert(
        TOOLS_PATH.to_owned(),
        json!({
            "get": {
                "summary": "List every tool this caller may call",
                "responses": { "200": { "description": "The tool list" } }
            }
        }),
    );
    paths.insert(
        SKILL_PATH.to_owned(),
        json!({
            "get": {
                "summary": "The agent skill",
                "responses": { "200": { "description": "Markdown guidance", "content": { MARKDOWN_CONTENT_TYPE: {} } } }
            }
        }),
    );
    paths.insert(
        CAPABILITIES_PATH.to_owned(),
        json!({
            "get": {
                "summary": "The server, protocol, and route list",
                "responses": { "200": { "description": "Capabilities" } }
            }
        }),
    );
    for route in gatekeeper.server.routes() {
        let tool = &route.tool;
        let rest = format!("{TOOLS_PATH}/{}", route.spec.name);
        paths.insert(
            rest,
            json!({
                "get": {
                    "summary": format!("Describe {}", route.spec.name),
                    "responses": { "200": { "description": tool.title } }
                },
                "post": {
                    "summary": tool.description,
                    "requestBody": {
                        "required": true,
                        "content": { "application/json": { "schema": tool.input_schema } }
                    },
                    "responses": {
                        "200": { "description": "The tool result", "content": { "application/json": { "schema": tool.output_schema } } },
                        "400": { "$ref": "#/components/responses/Problem" },
                        "403": { "$ref": "#/components/responses/Problem" },
                        "404": { "$ref": "#/components/responses/Problem" },
                        "422": { "$ref": "#/components/responses/Problem" },
                        "503": { "$ref": "#/components/responses/Problem" }
                    }
                }
            }),
        );
    }
    Json(json!({
        "openapi": "3.1.0",
        "info": {
            "title": "OwnPG",
            "version": crate::VERSION,
            "description": "One PostgreSQL database and one schema served as MCP tools and REST routes."
        },
        "servers": [{ "url": "/" }],
        "paths": paths,
        "components": {
            "responses": {
                "Problem": {
                    "description": "An RFC 9457 problem body",
                    "content": { PROBLEM_CONTENT_TYPE: { "schema": { "$ref": "#/components/schemas/Problem" } } }
                }
            },
            "schemas": {
                "Problem": {
                    "type": "object",
                    "required": ["type", "title", "status", "detail", "code", "remedy"],
                    "properties": {
                        "type": { "type": "string" },
                        "title": { "type": "string" },
                        "status": { "type": "integer" },
                        "detail": { "type": "string" },
                        "code": { "type": "string" },
                        "remedy": { "type": "string" },
                        "rule": { "type": "string" },
                        "sqlstate": { "type": "string" }
                    }
                }
            }
        }
    }))
}

fn tool_entry(route: &Route) -> Option<Value> {
    let mut tool_value = serde_json::to_value(&route.tool).ok()?;
    let tool_object = tool_value.as_object_mut()?;
    tool_object.insert(
        "group".to_owned(),
        route
            .spec
            .group
            .map_or(Value::Null, |group| json!(group.as_str())),
    );
    tool_object.insert("scope".to_owned(), json!(route.spec.scope));
    tool_object.insert("isReadOnly".to_owned(), json!(route.spec.is_read_only));
    tool_object.insert("isDestructive".to_owned(), json!(route.spec.is_destructive));
    tool_object.insert(
        "modes".to_owned(),
        json!(
            route
                .spec
                .modes
                .iter()
                .map(|mode| mode.as_str())
                .collect::<Vec<_>>()
        ),
    );
    tool_object.insert(
        "rest".to_owned(),
        json!(format!("{TOOLS_PATH}/{}", route.spec.name)),
    );
    Some(tool_value)
}

fn failure_problem(failure: ToolFailure, next_calls: Vec<Value>) -> Response {
    let id = failure.error().id();
    let status = status_for(id);
    let mut body = Map::new();
    body.insert("type".to_owned(), json!("about:blank"));
    body.insert(
        "title".to_owned(),
        json!(status.canonical_reason().unwrap_or("Error")),
    );
    body.insert("status".to_owned(), json!(status.as_u16()));
    body.insert(
        "detail".to_owned(),
        json!(crate::shape::sanitize(&failure.error().to_string())),
    );
    body.insert("code".to_owned(), json!(id.as_str()));
    body.insert(
        "remedy".to_owned(),
        json!(crate::shape::sanitize(&failure.error().remedy())),
    );
    if let Some(rule) = failure.rule() {
        body.insert("rule".to_owned(), json!(crate::shape::sanitize(&rule)));
    }
    if let Some(sqlstate) = failure.sqlstate() {
        body.insert("sqlstate".to_owned(), json!(sqlstate));
    }
    if !next_calls.is_empty() {
        body.insert("nextCalls".to_owned(), Value::Array(next_calls));
    }
    (
        status,
        [(header::CONTENT_TYPE, PROBLEM_CONTENT_TYPE)],
        Json(Value::Object(body)),
    )
        .into_response()
}

fn problem(status: StatusCode, code: &str, detail: String, remedy: String) -> Response {
    let body = json!({
        "type": "about:blank",
        "title": status.canonical_reason().unwrap_or("Error"),
        "status": status.as_u16(),
        "detail": crate::shape::sanitize(&detail),
        "code": code,
        "remedy": crate::shape::sanitize(&remedy),
    });
    (
        status,
        [(header::CONTENT_TYPE, PROBLEM_CONTENT_TYPE)],
        Json(body),
    )
        .into_response()
}

fn status_for(id: ErrorId) -> StatusCode {
    match id {
        ErrorId::ArgumentInvalid => StatusCode::BAD_REQUEST,
        ErrorId::StatementUnparsable
        | ErrorId::StatementMultiple
        | ErrorId::SqlFailed
        | ErrorId::ExtensionMissing
        | ErrorId::ExtensionOutdated => StatusCode::UNPROCESSABLE_ENTITY,
        ErrorId::StatementRefused
        | ErrorId::ScopeInsufficient
        | ErrorId::RoleRefused
        | ErrorId::PolicyRefused => StatusCode::FORBIDDEN,
        ErrorId::ConfirmationRequired | ErrorId::HandleState => StatusCode::CONFLICT,
        ErrorId::CallCancelled => StatusCode::REQUEST_TIMEOUT,
        ErrorId::ConnectFailed
        | ErrorId::TlsFailed
        | ErrorId::SshFailed
        | ErrorId::SshHostKeyUnknown
        | ErrorId::SubprocessFailed => StatusCode::BAD_GATEWAY,
        ErrorId::ServerNotReady
        | ErrorId::PoolExhausted
        | ErrorId::AuditUnwritable
        | ErrorId::AuditDegraded => StatusCode::SERVICE_UNAVAILABLE,
        _ => StatusCode::INTERNAL_SERVER_ERROR,
    }
}
