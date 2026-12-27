use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use axum::Json;
use axum::extract::rejection::JsonRejection;
use axum::extract::{Extension, Path as AxumPath, State};
use axum::http::{HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use rmcp::model::{JsonObject, Prompt, Tool};
use serde_json::{Map, Value, json};
use tokio_util::sync::CancellationToken;

use super::Gatekeeper;
use crate::config::MCP_PATH;
use crate::error::{Error, ErrorId};
use crate::identity::Principal;
use crate::server::prompts::{Plan, unknown_plan};
use crate::server::{Answer, RoundTrip};
use crate::tool_specs::{Obstacle, Standing};
use crate::tools::{Route, ToolFailure};

pub const REST_PREFIX: &str = "/v1";
pub const TOOLS_PATH: &str = "/v1/tools";
pub const TOOL_PATH: &str = "/v1/tools/{name}";
pub const OPENAPI_PATH: &str = "/v1/openapi.json";
pub const CAPABILITIES_PATH: &str = "/v1/capabilities";
pub const SKILL_PATH: &str = "/v1/skill";
pub const PROMPT_PATH: &str = "/v1/prompts/{name}";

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
        .filter(|route| gatekeeper.server.may_call(&principal, route.spec.name))
        .filter_map(|route| tool_entry(route, &route.brief))
        .collect();
    Json(json!({ "tool_count": tools.len(), "tools": tools }))
}

pub async fn get_tool(
    State(gatekeeper): State<Arc<Gatekeeper>>,
    Extension(principal): Extension<Principal>,
    AxumPath(name): AxumPath<String>,
) -> Response {
    let Some(route) = gatekeeper.server.route(&name) else {
        return blocked(gatekeeper.server.why_absent(&name));
    };
    if let Some(obstacle) = gatekeeper.server.obstacle_for(&principal, route.spec) {
        return blocked(obstacle);
    }
    match tool_entry(route, &route.tool) {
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
        return blocked(gatekeeper.server.why_absent(&name));
    };
    if let Some(scope) = route.spec.needed_scope()
        && !principal.allows(scope)
    {
        let error = Error::ScopeInsufficient {
            scope: scope.to_owned(),
        };
        return failure_problem(error.into());
    }
    let arguments: JsonObject = match body {
        Ok(Json(Value::Object(map))) => map,
        Ok(Json(Value::Null)) => JsonObject::new(),
        Ok(Json(_)) => {
            return problem(
                StatusCode::BAD_REQUEST,
                "argument.invalid",
                "the request body must be a JSON object of tool arguments".to_owned(),
                format!("GET {TOOLS_PATH}/{name} lists the arguments of {name}"),
            );
        }
        Err(rejection) => return unread_body(&rejection, &name),
    };
    let request_id = format!("rest-{}", NEXT_REST_CALL.fetch_add(1, Ordering::Relaxed));
    let round_trip = RoundTrip {
        request_state: None,
        input_responses: None,
        can_elicit: false,
        progress: None,
        older_peer: None,
        principal,
    };
    let answer = Arc::clone(&gatekeeper.server)
        .answer_to_the_end(
            name.clone(),
            arguments,
            request_id,
            CancellationToken::new(),
            round_trip,
        )
        .await;
    match answer {
        Some(Answer::Complete(call_result)) => (StatusCode::OK, Json(call_result)).into_response(),
        Some(Answer::InputRequired(_)) => problem(
            StatusCode::CONFLICT,
            "confirmation.required",
            format!("{name} asks for confirmation, which REST cannot prompt for"),
            "Send the same call again with confirm set to true after showing the user the dry run"
                .to_owned(),
        ),
        Some(Answer::Failed(failure)) => failure_problem(failure),
        None => blocked(gatekeeper.server.why_absent(&name)),
    }
}

fn blocked(obstacle: Obstacle) -> Response {
    let status = match obstacle.standing {
        Standing::DeniedByPolicy | Standing::NoScope(_) => StatusCode::FORBIDDEN,
        Standing::Open | Standing::NotLoaded(_) => StatusCode::NOT_FOUND,
    };
    problem(status, obstacle.code, obstacle.reason, obstacle.remedy)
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

pub async fn prompt(
    State(gatekeeper): State<Arc<Gatekeeper>>,
    Extension(principal): Extension<Principal>,
    AxumPath(name): AxumPath<String>,
) -> Response {
    let plans = gatekeeper.server.plans_for(&principal);
    match plans.with_blanks(&name) {
        Plan::Ready(text) => {
            ([(header::CONTENT_TYPE, MARKDOWN_CONTENT_TYPE)], text).into_response()
        }
        Plan::Blocked(obstacle) => blocked(obstacle),
        Plan::Unknown => blocked(unknown_plan(&name, &plans.ready_names())),
    }
}

const DEFINITIONS: &str = "$defs";
const LOCAL_REFERENCE: &str = "#/$defs/";
const SHARED_REFERENCE: &str = "#/components/schemas/";

fn point_at_the_components(node: &mut Value, tool: &str) {
    match node {
        Value::Object(fields) => {
            if let Some(Value::String(target)) = fields.get_mut("$ref")
                && let Some(name) = target.strip_prefix(LOCAL_REFERENCE)
            {
                *target = format!("{SHARED_REFERENCE}{tool}.{name}");
            }
            fields
                .values_mut()
                .for_each(|field| point_at_the_components(field, tool));
        }
        Value::Array(items) => items
            .iter_mut()
            .for_each(|child| point_at_the_components(child, tool)),
        _ => {}
    }
}

fn published(schema: &JsonObject, owner: &str, schemas: &mut Map<String, Value>) -> Value {
    let mut schema = schema.clone();
    schema.remove("$schema");
    if let Some(Value::Object(definitions)) = schema.remove(DEFINITIONS) {
        for (name, mut definition) in definitions {
            point_at_the_components(&mut definition, owner);
            schemas.insert(format!("{owner}.{name}"), definition);
        }
    }
    let mut schema = Value::Object(schema);
    point_at_the_components(&mut schema, owner);
    schema
}

fn problems(statuses: &[u16]) -> Map<String, Value> {
    statuses
        .iter()
        .map(|status| {
            (
                status.to_string(),
                json!({ "$ref": "#/components/responses/Problem" }),
            )
        })
        .collect()
}

fn operation(id: &str, summary: &str, success: Value, statuses: &[u16]) -> Value {
    let mut responses = problems(statuses);
    responses.insert("200".to_owned(), success);
    json!({ "operationId": id, "summary": summary, "responses": responses })
}

fn json_answer(description: &str, schema: Value) -> Value {
    json!({ "description": description, "content": { "application/json": { "schema": schema } } })
}

fn call_result_schema(output_schema: Value) -> Value {
    json!({
        "type": "object",
        "required": ["content", "structuredContent", "isError"],
        "properties": {
            "resultType": { "type": "string" },
            "content": {
                "type": "array",
                "description": "The same result as text",
                "items": {
                    "type": "object",
                    "required": ["type"],
                    "properties": { "type": { "type": "string" }, "text": { "type": "string" } }
                }
            },
            "structuredContent": output_schema,
            "isError": { "const": false }
        }
    })
}

const GUARDED: [u16; 4] = [401, 403, 429, 503];
const TOOL_CALL: [u16; 13] = [
    400, 401, 403, 404, 408, 409, 413, 415, 422, 429, 500, 502, 503,
];

pub async fn openapi(
    State(gatekeeper): State<Arc<Gatekeeper>>,
    Extension(principal): Extension<Principal>,
) -> Json<Value> {
    let server = &gatekeeper.server;
    let callable = server
        .routes()
        .iter()
        .filter(|route| server.may_call(&principal, route.spec.name));
    Json(document(
        callable,
        &server.plans_for(&principal).ready(),
        gatekeeper.authenticator.requires_token(),
    ))
}

fn document<'a>(
    routes: impl Iterator<Item = &'a Route>,
    plans: &[Prompt],
    requires_token: bool,
) -> Value {
    let object_schema = || json!({ "type": "object" });
    let mut schemas = Map::new();
    let mut paths = Map::new();
    let mut get = |path: &str, id: &str, summary: &str, success: Value| {
        paths.insert(
            path.to_owned(),
            json!({ "get": operation(id, summary, success, &GUARDED) }),
        );
    };
    get(
        TOOLS_PATH,
        "listTools",
        "List every tool this caller may call",
        json_answer(
            "The tool list",
            json!({
                "type": "object",
                "required": ["tool_count", "tools"],
                "properties": {
                    "tool_count": { "type": "integer" },
                    "tools": { "type": "array", "items": { "$ref": "#/components/schemas/Tool" } }
                }
            }),
        ),
    );
    get(
        SKILL_PATH,
        "readSkill",
        "The agent skill",
        json!({ "description": "Markdown guidance", "content": { MARKDOWN_CONTENT_TYPE: { "schema": { "type": "string" } } } }),
    );
    for prompt in plans {
        get(
            &PROMPT_PATH.replace("{name}", &prompt.name),
            &format!("read_{}", prompt.name),
            prompt.title.as_deref().unwrap_or(&prompt.name),
            json!({ "description": "Markdown plan with every call", "content": { MARKDOWN_CONTENT_TYPE: { "schema": { "type": "string" } } } }),
        );
    }
    get(
        CAPABILITIES_PATH,
        "readCapabilities",
        "The server, protocol, and route list",
        json_answer("Capabilities", object_schema()),
    );
    get(
        OPENAPI_PATH,
        "readOpenapi",
        "This document",
        json_answer("The OpenAPI document", object_schema()),
    );
    for route in routes {
        let name = route.spec.name;
        let input_schema = published(
            &route.tool.input_schema,
            &format!("{name}.input"),
            &mut schemas,
        );
        let output_schema = route.tool.output_schema.as_ref().map_or_else(
            || json!({}),
            |schema| published(schema, &format!("{name}.output"), &mut schemas),
        );
        let mut call = operation(
            &format!("call_{name}"),
            route.tool.title.as_deref().unwrap_or(name),
            json_answer("The tool result", call_result_schema(output_schema)),
            &TOOL_CALL,
        );
        if let Some(fields) = call.as_object_mut() {
            fields.insert("description".to_owned(), json!(route.tool.description));
            fields.insert(
                "requestBody".to_owned(),
                json!({ "required": true, "content": { "application/json": { "schema": input_schema } } }),
            );
        }
        paths.insert(
            format!("{TOOLS_PATH}/{name}"),
            json!({
                "get": operation(
                    &format!("describe_{name}"),
                    &format!("Describe {name}"),
                    json_answer("The full guide of the tool", json!({ "$ref": "#/components/schemas/Tool" })),
                    &[401, 403, 404, 429, 500, 503],
                ),
                "post": call,
            }),
        );
    }
    schemas.insert("Problem".to_owned(), problem_schema());
    schemas.insert("Tool".to_owned(), tool_schema());
    let mut document = json!({
        "openapi": "3.1.0",
        "info": {
            "title": "OwnPG",
            "version": crate::VERSION,
            "description": "The databases of one PostgreSQL server as MCP tools and REST routes."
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
            "schemas": schemas
        }
    });
    if requires_token && let Some(fields) = document.as_object_mut() {
        fields.insert("security".to_owned(), json!([{ "bearer": [] }]));
        if let Some(Value::Object(components)) = fields.get_mut("components") {
            components.insert(
                "securitySchemes".to_owned(),
                json!({ "bearer": { "type": "http", "scheme": "bearer" } }),
            );
        }
    }
    document
}

fn problem_schema() -> Value {
    json!({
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
            "sqlstate": { "type": "string" },
            "notes": { "type": "array", "items": { "type": "string" } },
            "problems": { "type": "array", "items": { "type": "object" } },
            "nextCalls": {
                "type": "array",
                "items": {
                    "type": "object",
                    "required": ["tool", "arguments", "reason"],
                    "properties": {
                        "tool": { "type": "string" },
                        "arguments": { "type": "object" },
                        "reason": { "type": "string" },
                        "afterSecs": { "type": "integer" }
                    }
                }
            }
        }
    })
}

fn tool_schema() -> Value {
    json!({
        "type": "object",
        "required": ["name", "inputSchema", "group", "scope", "isReadOnly", "isDestructive", "modes", "rest"],
        "properties": {
            "name": { "type": "string" },
            "title": { "type": "string" },
            "description": { "type": "string" },
            "inputSchema": { "type": "object" },
            "outputSchema": { "type": "object" },
            "annotations": { "type": "object" },
            "group": { "type": ["string", "null"] },
            "scope": { "type": ["string", "null"] },
            "isReadOnly": { "type": "boolean" },
            "isDestructive": { "type": "boolean" },
            "modes": { "type": "array", "items": { "type": "string" } },
            "rest": { "type": "string" }
        }
    })
}

pub(super) fn rejected(status: StatusCode, rejection: &super::auth::Rejection) -> Response {
    if let Some(scope) = &rejection.scope {
        let error = Error::ScopeInsufficient {
            scope: scope.clone(),
        };
        return failure_problem(error.into());
    }
    let (code, remedy) = match (rejection.error, status) {
        (_, StatusCode::SERVICE_UNAVAILABLE) => (
            "token.unchecked",
            "Wait the seconds that Retry-After names, then send the same request again",
        ),
        (None, _) => (
            "token.missing",
            "Send the token in the Authorization header, as `Bearer TOKEN`",
        ),
        _ => (
            "token.invalid",
            "Do what `detail` names, then send the request again with a token that this server accepts",
        ),
    };
    problem(
        status,
        code,
        rejection.description.clone(),
        remedy.to_owned(),
    )
}

pub(super) fn rate_limited(seconds: u64) -> Response {
    problem(
        StatusCode::TOO_MANY_REQUESTS,
        "rate.limited",
        "too many attempts from this address".to_owned(),
        format!("Wait {seconds} seconds, then send the same request again"),
    )
}

fn unread_body(rejection: &JsonRejection, name: &str) -> Response {
    let status = rejection.status();
    let (code, remedy) = match status {
        StatusCode::PAYLOAD_TOO_LARGE => (
            "request.too_large",
            "Send a smaller body, or ask the operator to raise OWNPG_BODY_CAP_BYTES".to_owned(),
        ),
        StatusCode::UNSUPPORTED_MEDIA_TYPE => (
            "request.media_type",
            "Send the arguments as JSON with the header Content-Type: application/json".to_owned(),
        ),
        _ => (
            "argument.invalid",
            format!(
                "Send a JSON object body; GET {TOOLS_PATH}/{name} lists the arguments of {name}"
            ),
        ),
    };
    problem(status, code, rejection.body_text(), remedy)
}

fn tool_entry(route: &Route, tool: &Tool) -> Option<Value> {
    let mut tool_value = serde_json::to_value(tool).ok()?;
    let tool_object = tool_value.as_object_mut()?;
    tool_object.insert(
        "group".to_owned(),
        route
            .spec
            .group
            .map_or(Value::Null, |group| json!(group.as_str())),
    );
    tool_object.insert("scope".to_owned(), json!(route.spec.needed_scope()));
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

fn failure_problem(failure: ToolFailure) -> Response {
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
    body.insert("remedy".to_owned(), json!(failure.remedy()));
    if let Some(rule) = failure.rule() {
        body.insert("rule".to_owned(), json!(crate::shape::sanitize(&rule)));
    }
    if let Some(sqlstate) = failure.sqlstate() {
        body.insert("sqlstate".to_owned(), json!(sqlstate));
    }
    if !failure.next_calls().is_empty() {
        body.insert("nextCalls".to_owned(), json!(failure.next_calls()));
    }
    crate::tools::add_remarks_to_fields(&mut body, failure.remarks());
    let mut answer = (
        status,
        [(header::CONTENT_TYPE, PROBLEM_CONTENT_TYPE)],
        Json(Value::Object(body)),
    )
        .into_response();
    if let Error::BudgetSpent { wait_seconds, .. } | Error::RunOnceFull { wait_seconds, .. } =
        failure.error()
    {
        answer
            .headers_mut()
            .insert(header::RETRY_AFTER, HeaderValue::from(*wait_seconds));
    }
    answer
}

pub(super) fn refused_header(reason: &str) -> String {
    let header = if reason == super::allowlist::ORIGIN_REFUSED {
        "Origin"
    } else {
        "Host"
    };
    format!("the {header} header of this request is not one this server accepts")
}

pub(super) fn source_refused(reason: &str, way_in: String) -> Response {
    problem(
        StatusCode::FORBIDDEN,
        "source.refused",
        refused_header(reason),
        way_in,
    )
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
        | ErrorId::PrivilegeMissing
        | ErrorId::PolicyRefused
        | ErrorId::ApprovalRequired
        | ErrorId::ConfirmationDeclined => StatusCode::FORBIDDEN,
        ErrorId::BudgetSpent => StatusCode::TOO_MANY_REQUESTS,
        ErrorId::ConfirmationRequired | ErrorId::HandleState | ErrorId::ObjectBusy => {
            StatusCode::CONFLICT
        }
        ErrorId::CallCancelled => StatusCode::REQUEST_TIMEOUT,
        ErrorId::ConnectFailed
        | ErrorId::TlsFailed
        | ErrorId::SshFailed
        | ErrorId::SshHostKeyUnknown
        | ErrorId::SubprocessFailed => StatusCode::BAD_GATEWAY,
        ErrorId::DatabaseNotCreated | ErrorId::RunOnceAnswered => StatusCode::CONFLICT,
        ErrorId::ServerNotReady
        | ErrorId::PoolExhausted
        | ErrorId::RunOnceFull
        | ErrorId::AuditUnwritable
        | ErrorId::AuditDegraded => StatusCode::SERVICE_UNAVAILABLE,
        _ => StatusCode::INTERNAL_SERVER_ERROR,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn references(node: &Value, targets: &mut Vec<String>) {
        match node {
            Value::Object(fields) => {
                if let Some(Value::String(target)) = fields.get("$ref") {
                    targets.push(target.clone());
                }
                fields.values().for_each(|field| references(field, targets));
            }
            Value::Array(items) => items.iter().for_each(|child| references(child, targets)),
            _ => {}
        }
    }

    #[test]
    fn every_reference_of_the_document_points_at_something_in_it() {
        let routes = crate::tools::all_routes().unwrap();
        let document = document(routes.iter(), &crate::server::prompts::prompts(), true);
        let mut targets = Vec::new();
        references(&document, &mut targets);
        assert!(targets.len() > routes.len(), "{}", targets.len());
        for target in targets {
            let place = target
                .strip_prefix('#')
                .expect("a reference inside the document");
            assert!(document.pointer(place).is_some(), "{target}");
        }
        let text = document.to_string();
        assert!(!text.contains(DEFINITIONS) && !text.contains("\"$schema\""));
        assert_eq!(document["security"][0]["bearer"], json!([]));
    }

    #[test]
    fn the_document_offers_only_the_plans_that_are_ready() {
        let routes = crate::tools::all_routes().unwrap();
        let ready = crate::server::prompts::ready_prompts(|tool| tool == "pg_describe");
        let document = document(routes.iter(), &ready, false);
        let paths = document["paths"].as_object().unwrap();
        assert!(paths.contains_key("/v1/prompts/review_indexes"));
        assert!(!paths.contains_key("/v1/prompts/restore_after_loss"));
    }

    async fn body_of(answer: Response) -> Value {
        use http_body_util::BodyExt as _;
        let bytes = answer.into_body().collect().await.unwrap().to_bytes();
        serde_json::from_slice(&bytes).unwrap()
    }

    #[tokio::test]
    async fn a_spent_budget_is_a_429_with_the_seconds_to_wait() {
        let spent = Error::BudgetSpent {
            reason: "ana has used its 60 calls for this minute".to_owned(),
            wait_seconds: 42,
        };
        let answer = failure_problem(spent.into());
        assert_eq!(answer.status(), StatusCode::TOO_MANY_REQUESTS);
        assert_eq!(answer.headers()[header::RETRY_AFTER], "42");
        let body = body_of(answer).await;
        assert_eq!(body["code"], "policy.budget_spent");
        assert!(body["remedy"].as_str().unwrap().contains("42 seconds"));
    }

    #[tokio::test]
    async fn a_missing_scope_names_the_operator_and_never_an_identity_provider() {
        let refused = super::super::auth::Rejection::insufficient("ownpg:write");
        let answer = rejected(StatusCode::FORBIDDEN, &refused);
        assert_eq!(answer.status(), StatusCode::FORBIDDEN);
        let body = body_of(answer).await;
        assert_eq!(body["code"], "scope.insufficient");
        let remedy = body["remedy"].as_str().unwrap();
        assert!(remedy.contains("operator"), "{remedy}");
        assert!(!remedy.contains("identity provider"), "{remedy}");
    }

    #[test]
    fn the_document_names_every_status_an_error_can_have() {
        for id in [
            ErrorId::ArgumentInvalid,
            ErrorId::StatementRefused,
            ErrorId::CallCancelled,
            ErrorId::ConfirmationRequired,
            ErrorId::SqlFailed,
            ErrorId::ConnectFailed,
            ErrorId::PoolExhausted,
            ErrorId::ProtocolFailed,
            ErrorId::BudgetSpent,
        ] {
            let status = status_for(id).as_u16();
            assert!(TOOL_CALL.contains(&status), "{} {status}", id.as_str());
        }
    }
}
