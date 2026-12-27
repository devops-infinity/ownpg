use crate::support;

use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use base64::Engine as _;
use ownpg_core::audit::{Sink, Transport};
use ownpg_core::config::{AuthMode, FlagLayer, HttpFlags, Mode, ToolGroup};
use ownpg_core::connect::ssh::Hints;
use ownpg_core::engine::Engine;
use ownpg_core::identity::Principal;
use ownpg_core::server::{Server, http};
use ring::signature::KeyPair;
use serde_json::{Value, json};

pub(crate) const PROTOCOL: &str = "2026-07-28";
pub(crate) const TOKEN_READ: &str = "reader-token-0123456789abcdef";
const TOKEN_WRITE: &str = "writer-token-0123456789abcdef";
pub(crate) const TOKEN_WRITE_ONLY: &str = "write-only-token-0123456789abcdef";

pub(crate) struct HttpRig {
    pub(crate) base_url: String,
    pub(crate) client: reqwest::Client,
    stop: Option<tokio::sync::oneshot::Sender<()>>,
    task: tokio::task::JoinHandle<ownpg_core::Result<ownpg_core::ExitClass>>,
}

pub(crate) async fn remote(
    scratch: &support::Scratch,
    auth: Option<AuthMode>,
    extra: &[(&str, &str)],
) -> HttpRig {
    remote_with(scratch, auth, extra, vec![ToolGroup::Write]).await
}

pub(crate) async fn remote_with(
    scratch: &support::Scratch,
    auth: Option<AuthMode>,
    extra: &[(&str, &str)],
    tools: Vec<ToolGroup>,
) -> HttpRig {
    let settings = Arc::new(scratch.settings_with(
        FlagLayer {
            schema: Some("app".to_owned()),
            mode: Some(Mode::ReadWrite),
            tools: Some(tools),
            http: HttpFlags {
                enabled: true,
                bind: Some("127.0.0.1:0".to_owned()),
                auth,
            },
            ..FlagLayer::default()
        },
        extra,
    ));
    let engine = Engine::start_pooled(Arc::clone(&settings), Hints::default())
        .await
        .expect("the pooled engine starts");
    assert_eq!(engine.pool_size(), Some(4));
    let server = Arc::new(
        Server::new(
            Arc::new(engine),
            Arc::new(Sink::disabled()),
            Transport::Http,
            Principal::local(None),
        )
        .await
        .expect("the server builds"),
    );
    server.bind_self();
    let environment_token_text = extra
        .iter()
        .find(|(name, _)| *name == "OWNPG_BEARER_TOKENS")
        .map(|(_, value)| (*value).to_owned());
    let gatekeeper = Arc::new(
        http::Gatekeeper::build(
            Arc::clone(&server),
            &settings,
            environment_token_text.as_deref(),
            Principal::local(None),
        )
        .expect("the gatekeeper builds"),
    );
    let router = http::router(Arc::clone(&gatekeeper), &settings);
    let listening = http::Listening::bind("127.0.0.1:0".parse().unwrap())
        .await
        .unwrap();
    let base_url = format!("http://{}", listening.local_addr);
    let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
    let task = tokio::spawn(http::serve(
        listening,
        router,
        gatekeeper,
        async move {
            let _ = stopped.await;
            ownpg_core::server::stdio::StopReason::Terminate
        },
        Duration::from_secs(5),
    ));
    #[allow(deprecated)]
    let _ = rustls::crypto::ring::default_provider().install_default();
    HttpRig {
        base_url,
        client: reqwest::Client::builder().build().unwrap(),
        stop: Some(stop),
        task,
    }
}

impl HttpRig {
    pub(crate) fn call_body(&self, tool: &str, arguments: Value) -> Value {
        json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "tools/call",
            "params": {
                "_meta": {
                    "io.modelcontextprotocol/protocolVersion": PROTOCOL,
                    "io.modelcontextprotocol/clientCapabilities": {}
                },
                "name": tool,
                "arguments": arguments
            }
        })
    }

    pub(crate) fn post(&self, body: &Value) -> reqwest::RequestBuilder {
        let method = body["method"].as_str().unwrap_or("tools/list").to_owned();
        self.client
            .post(format!("{}/mcp", self.base_url))
            .header("MCP-Protocol-Version", PROTOCOL)
            .header("Mcp-Method", method)
            .header("Accept", "application/json, text/event-stream")
            .header("Content-Type", "application/json")
            .body(body.to_string())
    }

    async fn call_tool(
        &self,
        tool: &str,
        token: Option<&str>,
    ) -> (u16, Value, reqwest::header::HeaderMap) {
        let body = self.call_body(tool, json!({}));
        let mut request = self.post(&body).header("Mcp-Name", tool);
        if let Some(token) = token {
            request = request.bearer_auth(token);
        }
        let http_response = request.send().await.unwrap();
        let status = http_response.status().as_u16();
        let headers = http_response.headers().clone();
        let text = http_response.text().await.unwrap();
        let body_json = serde_json::from_str(&text).unwrap_or(Value::String(text));
        (status, body_json, headers)
    }

    pub(crate) async fn finish(mut self) {
        let _ = self.stop.take().unwrap().send(());
        self.task
            .await
            .unwrap()
            .expect("the http server stops cleanly");
    }
}

fn result_of(body: &Value) -> &Value {
    &body["result"]
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_endpoint_answers_calls_and_enforces_the_transport_rules() {
    let Some(scratch) = support::scratch().await else {
        return;
    };
    scratch
        .client()
        .await
        .batch_execute("CREATE SCHEMA app; CREATE TABLE app.t (id int)")
        .await
        .unwrap();
    let remote = remote(&scratch, None, &[]).await;

    let live = remote
        .client
        .get(format!("{}/healthz/live", remote.base_url))
        .send()
        .await
        .unwrap();
    assert_eq!(live.status(), 200);
    let ready = remote
        .client
        .get(format!("{}/healthz/ready", remote.base_url))
        .send()
        .await
        .unwrap();
    assert_eq!(ready.status(), 200);
    assert_eq!(ready.text().await.unwrap(), "ready");

    let (status, body, headers) = remote.call_tool("pg_health", None).await;
    assert_eq!(status, 200, "{body}");
    assert_ne!(result_of(&body)["isError"], true, "{body}");
    assert!(
        result_of(&body)["structuredContent"]["checks"]
            .as_array()
            .unwrap()
            .len()
            >= 7
    );
    assert_eq!(
        headers.get("x-accel-buffering").unwrap().to_str().unwrap(),
        "no"
    );

    let request = json!({
        "jsonrpc": "2.0",
        "id": 2,
        "method": "tools/list",
        "params": {
            "_meta": {
                "io.modelcontextprotocol/protocolVersion": PROTOCOL,
                "io.modelcontextprotocol/clientCapabilities": {}
            }
        }
    });
    let http_response = remote.post(&request).send().await.unwrap();
    let status = http_response.status();
    let text = http_response.text().await.unwrap();
    assert_eq!(status, 200, "{text}");
    let listed: Value = serde_json::from_str(&text).unwrap();
    assert_eq!(result_of(&listed)["ttlMs"], 60_000);
    assert_eq!(result_of(&listed)["cacheScope"], "private");

    let mismatch = json!({
        "jsonrpc": "2.0",
        "id": 3,
        "method": "tools/list",
        "params": {
            "_meta": {
                "io.modelcontextprotocol/protocolVersion": "2025-11-25",
                "io.modelcontextprotocol/clientCapabilities": {}
            }
        }
    });
    let http_response = remote.post(&mismatch).send().await.unwrap();
    assert_eq!(http_response.status(), 400);
    let error: Value = http_response.json().await.unwrap();
    assert_eq!(error["error"]["code"], -32020, "{error}");

    let get = remote
        .client
        .get(format!("{}/mcp", remote.base_url))
        .header("Accept", "text/event-stream")
        .header("MCP-Protocol-Version", PROTOCOL)
        .send()
        .await
        .unwrap();
    assert_eq!(get.status(), 405);
    assert_eq!(get.headers().get("allow").unwrap(), "POST");
    let delete = remote
        .client
        .delete(format!("{}/mcp", remote.base_url))
        .header("MCP-Protocol-Version", PROTOCOL)
        .send()
        .await
        .unwrap();
    assert_eq!(delete.status(), 405);

    let foreign_origin = remote
        .post(&remote.call_body("pg_health", json!({})))
        .header("Origin", "https://evil.example")
        .send()
        .await
        .unwrap();
    assert_eq!(foreign_origin.status(), 403);
    let foreign_host = remote
        .post(&remote.call_body("pg_health", json!({})))
        .header("Host", "evil.example")
        .send()
        .await
        .unwrap();
    assert!(
        [403, 421].contains(&foreign_host.status().as_u16()),
        "{}",
        foreign_host.status()
    );

    for host in [
        "192.168.1.5",
        "10.0.0.8:8765",
        "100.64.1.2",
        "[fd00::5]:8765",
        "nas",
        "db.lan",
        "db.home.arpa",
    ] {
        let local = remote
            .post(&remote.call_body("pg_health", json!({})))
            .header("Mcp-Name", "pg_health")
            .header("Host", host)
            .header("Origin", format!("http://{host}"))
            .send()
            .await
            .unwrap();
        assert_eq!(local.status(), 200, "{host}");
        assert_eq!(
            local
                .headers()
                .get("access-control-allow-origin")
                .and_then(|value| value.to_str().ok()),
            Some(format!("http://{host}").as_str())
        );
    }

    let huge = "x".repeat(1024 * 1024 + 1);
    let oversized = remote
        .client
        .post(format!("{}/mcp", remote.base_url))
        .header("MCP-Protocol-Version", PROTOCOL)
        .header("Accept", "application/json, text/event-stream")
        .header("Content-Type", "application/json")
        .body(huge)
        .send()
        .await
        .unwrap();
    assert_eq!(oversized.status(), 413);

    let metadata = remote
        .client
        .get(format!(
            "{}/.well-known/oauth-protected-resource/mcp",
            remote.base_url
        ))
        .send()
        .await
        .unwrap();
    assert_eq!(metadata.status(), 200);
    let document: Value = metadata.json().await.unwrap();
    assert!(
        document["resource"]
            .as_str()
            .unwrap()
            .starts_with("http://127.0.0.1:")
    );
    assert!(document["resource"].as_str().unwrap().ends_with("/mcp"));
    assert_eq!(document["resource_name"], "OwnPG");
    assert_eq!(document["authorization_servers"], Value::Null);

    for _ in 0..400 {
        let (status, body, _) = remote.call_tool("pg_health", None).await;
        assert_eq!(status, 200, "no request is refused for its number: {body}");
    }
    remote.finish().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn rest_routes_publish_the_registry_and_answer_with_problem_bodies() {
    let Some(scratch) = support::scratch().await else {
        return;
    };
    scratch
        .client()
        .await
        .batch_execute("CREATE SCHEMA app; CREATE TABLE app.t (id int)")
        .await
        .unwrap();
    let remote = remote(&scratch, None, &[]).await;
    let base = &remote.base_url;

    let listed: Value = remote
        .client
        .get(format!("{base}/v1/tools"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(listed["tool_count"].as_u64().unwrap() >= 7, "{listed}");
    assert!(
        listed["tools"]
            .as_array()
            .unwrap()
            .iter()
            .any(|tool| tool["name"] == "pg_run_query"),
        "{listed}"
    );

    let described: Value = remote
        .client
        .get(format!("{base}/v1/tools/pg_run_query"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(described["scope"], "ownpg:read");

    let answered = remote
        .client
        .post(format!("{base}/v1/tools/pg_run_query"))
        .json(&json!({"sql": "SELECT 1 AS one"}))
        .send()
        .await
        .unwrap();
    assert_eq!(answered.status(), 200);
    let answered: Value = answered.json().await.unwrap();
    assert_eq!(answered["structuredContent"]["rows"][0][0], 1);

    for (header, header_value) in [
        ("Host", "metrics.example.com"),
        ("Origin", "https://app.example.com"),
    ] {
        for path in ["/v1/tools", "/metrics", "/metrics/prometheus"] {
            let open = remote
                .client
                .get(format!("{base}{path}"))
                .header(header, header_value)
                .send()
                .await
                .unwrap();
            assert_eq!(open.status(), 403, "{header} {path}");
            let refused: Value = open.json().await.unwrap();
            assert_eq!(refused["code"], "source.refused", "{refused}");
        }
    }

    let unknown = remote
        .client
        .post(format!("{base}/v1/tools/pg_nope"))
        .json(&json!({}))
        .send()
        .await
        .unwrap();
    assert_eq!(unknown.status(), 404);
    assert_eq!(
        unknown.headers().get("content-type").unwrap(),
        "application/problem+json"
    );
    let unknown: Value = unknown.json().await.unwrap();
    assert_eq!(unknown["code"], "tool.not_found");

    let malformed = remote
        .client
        .post(format!("{base}/v1/tools/pg_run_query"))
        .header("content-type", "application/json")
        .body("{")
        .send()
        .await
        .unwrap();
    assert_eq!(malformed.status(), 400);
    let malformed: Value = malformed.json().await.unwrap();
    assert_eq!(malformed["code"], "argument.invalid");

    let skill = remote
        .client
        .get(format!("{base}/v1/skill"))
        .send()
        .await
        .unwrap();
    assert_eq!(skill.status(), 200);
    assert!(
        skill
            .headers()
            .get("content-type")
            .unwrap()
            .to_str()
            .unwrap()
            .starts_with("text/markdown")
    );
    assert!(skill.text().await.unwrap().contains("# OwnPG"));
    for (name, status) in [
        ("diagnose_slow_query", 200),
        ("retire_database", 404),
        ("nope", 404),
    ] {
        let plan = remote
            .client
            .get(format!("{base}/v1/prompts/{name}"))
            .send()
            .await
            .unwrap();
        assert_eq!(plan.status(), status, "{name}");
        assert_eq!(
            plan.text().await.unwrap().contains("Call pg_explain"),
            status == 200
        );
    }

    let openapi: Value = remote
        .client
        .get(format!("{base}/v1/openapi.json"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(openapi["openapi"], "3.1.0");
    assert!(openapi["paths"].get("/v1/tools/pg_run_query").is_some());

    let capabilities: Value = remote
        .client
        .get(format!("{base}/v1/capabilities"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(capabilities["name"], "ownpg");

    remote.finish().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn every_refusal_of_rest_is_a_problem_body_with_its_own_status() {
    let Some(scratch) = support::scratch().await else {
        return;
    };
    let tokens = format!("{TOKEN_READ} read-only reader");
    let remote = remote(
        &scratch,
        Some(AuthMode::Bearer),
        &[
            ("OWNPG_BEARER_TOKENS", tokens.as_str()),
            ("OWNPG_BODY_CAP_BYTES", "2048"),
        ],
    )
    .await;
    let base = &remote.base_url;
    let read = format!("{base}/v1/tools/pg_run_query");
    let request = |request: reqwest::RequestBuilder| async move {
        let answer = request.send().await.unwrap();
        let headers = answer.headers().clone();
        let status = answer.status().as_u16();
        assert_eq!(
            headers.get("content-type").unwrap(),
            "application/problem+json",
            "{status}"
        );
        let body: Value = answer.json().await.unwrap();
        assert_eq!(body["status"], status, "{body}");
        assert!(!body["remedy"].as_str().unwrap().is_empty(), "{body}");
        (status, body["code"].as_str().unwrap().to_owned(), headers)
    };
    let post = |url: &str| remote.client.post(url).bearer_auth(TOKEN_READ);
    let (status, code, headers) = request(remote.client.get(format!("{base}/v1/tools"))).await;
    assert_eq!((status, code.as_str()), (401, "token.missing"));
    assert!(headers.contains_key("www-authenticate"));
    let wrong = remote.client.get(format!("{base}/metrics"));
    let (status, code, _) = request(wrong.bearer_auth("wrong-token-0123456789")).await;
    assert_eq!((status, code.as_str()), (401, "token.invalid"));
    let write = post(&format!("{base}/v1/tools/pg_run_write")).json(&json!({}));
    let (status, code, headers) = request(write).await;
    assert_eq!((status, code.as_str()), (403, "scope.insufficient"));
    assert!(headers.contains_key("www-authenticate"));
    let (status, code, _) = request(post(&read).body("SELECT 1")).await;
    assert_eq!((status, code.as_str()), (415, "request.media_type"));
    let large = json!({"sql": "x".repeat(4096)});
    let (status, code, _) = request(post(&read).json(&large)).await;
    assert_eq!((status, code.as_str()), (413, "request.too_large"));
    let mut last = (401, String::new(), headers);
    for _ in 0..1_000 {
        let guess = remote.client.get(format!("{base}/metrics"));
        last = request(guess.bearer_auth("wrong-token-0123456789")).await;
        if last.0 == 429 {
            break;
        }
    }
    let (status, code, headers) = last;
    assert_eq!((status, code.as_str()), (429, "rate.limited"));
    assert!(headers.contains_key("retry-after"));
    remote.finish().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_call_that_runs_as_a_task_honors_its_run_once_key() {
    let Some(scratch) = support::scratch().await else {
        return;
    };
    scratch
        .client()
        .await
        .batch_execute("CREATE SCHEMA app; CREATE TABLE app.t (id int)")
        .await
        .unwrap();
    let remote = remote_with(&scratch, None, &[], vec![ToolGroup::Maintenance]).await;
    let mut answers = Vec::new();
    for analyze in [false, true] {
        let mut call = remote.call_body(
            "pg_vacuum",
            json!({"tables": ["t"], "analyze": analyze, "run_once_key": "vacuum-key-0001"}),
        );
        let meta = json!({
            "io.modelcontextprotocol/protocolVersion": PROTOCOL,
            "io.modelcontextprotocol/clientCapabilities": {
                "extensions": {"io.modelcontextprotocol/tasks": {}}
            }
        });
        call["params"]["_meta"] = meta.clone();
        let created: Value = remote
            .post(&call)
            .header("Mcp-Name", "pg_vacuum")
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        let task = created["result"]["taskId"]
            .as_str()
            .unwrap_or_else(|| panic!("no task was created: {created}"))
            .to_owned();
        let poll = json!({
            "jsonrpc": "2.0", "id": 2, "method": "tasks/get",
            "params": {"_meta": meta, "taskId": task}
        });
        let mut finished = Value::Null;
        for _ in 0..100 {
            finished = remote
                .post(&poll)
                .header("Mcp-Name", &task)
                .send()
                .await
                .unwrap()
                .json()
                .await
                .unwrap();
            if finished["result"]["status"] == "completed" {
                break;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        assert_eq!(finished["result"]["status"], "completed", "{finished}");
        answers.push(finished["result"]["result"].clone());
    }
    assert_ne!(answers[0]["isError"], true, "{answers:?}");
    assert_eq!(answers[1]["isError"], true, "{answers:?}");
    assert_eq!(
        answers[1]["structuredContent"]["code"], "argument.invalid",
        "{answers:?}"
    );
    remote.finish().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_rest_caller_that_hangs_up_leaves_no_call_half_finished() {
    let Some(scratch) = support::scratch().await else {
        return;
    };
    let locker = scratch.client().await;
    locker
        .batch_execute(
            "CREATE SCHEMA app; CREATE TABLE app.t (id int, note text); INSERT INTO app.t VALUES (1, 'a')",
        )
        .await
        .unwrap();
    locker
        .batch_execute("BEGIN; UPDATE app.t SET note = 'held' WHERE id = 1")
        .await
        .unwrap();
    let remote = remote(&scratch, None, &[]).await;
    let write = || {
        remote
            .client
            .post(format!("{}/v1/tools/pg_update", remote.base_url))
            .json(&json!({
                "table": "t", "set": {"note": "b"}, "filter": "id = 1",
                "run_once_key": "hang-up-key-0001"
            }))
    };
    let hung_up = write().timeout(Duration::from_millis(500)).send().await;
    if let Ok(answered) = hung_up {
        panic!(
            "the write did not wait for the lock: {}",
            answered.text().await.unwrap()
        );
    }
    locker.batch_execute("ROLLBACK").await.unwrap();
    let mut last = Value::Null;
    for _ in 0..50 {
        let answered = write().send().await.unwrap();
        let status = answered.status();
        last = answered.json().await.unwrap();
        if status == 200 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert_eq!(last["structuredContent"]["rows_affected"], 1, "{last}");
    remote.finish().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_caller_policy_hides_and_refuses_tools_it_does_not_allow() {
    let Some(scratch) = support::scratch().await else {
        return;
    };
    let settings = scratch.settings(FlagLayer::default());
    std::fs::create_dir_all(&settings.paths.data_dir).unwrap();
    std::fs::write(
        settings.paths.data_dir.join("callers.json"),
        r#"{"callers": {"local": {"tools": ["pg_health"]}}}"#,
    )
    .unwrap();
    let remote = remote(&scratch, None, &[]).await;

    let listed: Value = remote
        .client
        .get(format!("{}/v1/tools", remote.base_url))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let names: Vec<&str> = listed["tools"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|tool| tool["name"].as_str())
        .collect();
    assert_eq!(names, ["pg_health"], "{listed}");

    let refused = remote
        .client
        .post(format!("{}/v1/tools/pg_run_query", remote.base_url))
        .json(&json!({"sql": "SELECT 1"}))
        .send()
        .await
        .unwrap();
    assert_eq!(refused.status(), 403);
    let body: Value = refused.json().await.unwrap();
    assert_eq!(body["code"], "policy.refused");

    let allowed = remote
        .client
        .post(format!("{}/v1/tools/pg_health", remote.base_url))
        .json(&json!({}))
        .send()
        .await
        .unwrap();
    assert_eq!(allowed.status(), 200);

    remote.finish().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn metrics_reports_the_calls_it_counted() {
    let Some(scratch) = support::scratch().await else {
        return;
    };
    let remote = remote(&scratch, None, &[]).await;
    let (status, body, _) = remote.call_tool("pg_health", None).await;
    assert_eq!(status, 200, "{body}");

    let metrics: Value = remote
        .client
        .get(format!("{}/metrics", remote.base_url))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(metrics["calls"].as_u64().unwrap() >= 1, "{metrics}");
    assert_eq!(metrics["inFlight"], 0);

    remote.finish().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cors_answers_an_allowed_origin_and_omits_an_unlisted_one() {
    let Some(scratch) = support::scratch().await else {
        return;
    };
    let remote = remote(
        &scratch,
        None,
        &[("OWNPG_ALLOWED_ORIGINS", "https://dash.example.com")],
    )
    .await;
    let url = format!("{}/v1/tools", remote.base_url);

    let allowed = remote
        .client
        .get(&url)
        .header("Origin", "https://dash.example.com")
        .send()
        .await
        .unwrap();
    assert_eq!(allowed.status(), 200);
    assert_eq!(
        allowed
            .headers()
            .get("access-control-allow-origin")
            .unwrap()
            .to_str()
            .unwrap(),
        "https://dash.example.com"
    );

    let unlisted = remote
        .client
        .get(&url)
        .header("Origin", "https://evil.example.com")
        .send()
        .await
        .unwrap();
    assert!(
        unlisted
            .headers()
            .get("access-control-allow-origin")
            .is_none()
    );

    let preflight = remote
        .client
        .request(reqwest::Method::OPTIONS, &url)
        .header("Origin", "https://dash.example.com")
        .header("Access-Control-Request-Method", "POST")
        .header("Access-Control-Request-Headers", "content-type")
        .send()
        .await
        .unwrap();
    assert!(preflight.status().is_success());
    assert_eq!(
        preflight
            .headers()
            .get("access-control-allow-origin")
            .unwrap()
            .to_str()
            .unwrap(),
        "https://dash.example.com"
    );

    remote.finish().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_list_the_operator_sets_counts_on_every_route() {
    let Some(scratch) = support::scratch().await else {
        return;
    };
    let remote = remote(
        &scratch,
        None,
        &[
            ("OWNPG_ALLOWED_HOSTS", "localhost,127.0.0.1"),
            ("OWNPG_ALLOWED_ORIGINS", "https://dash.example.com"),
        ],
    )
    .await;
    for path in ["/v1/tools", "/metrics"] {
        for (header, header_value, expected) in [
            ("Host", "evil.example", 403),
            ("Host", "192.168.1.5", 403),
            ("Origin", "http://evil.example", 403),
            ("Origin", "https://dash.example.com", 200),
        ] {
            let answer = remote
                .client
                .get(format!("{}{path}", remote.base_url))
                .header(header, header_value)
                .send()
                .await
                .unwrap();
            assert_eq!(answer.status(), expected, "{path} {header}: {header_value}");
        }
    }
    let local = remote
        .post(&remote.call_body("pg_health", json!({})))
        .header("Mcp-Name", "pg_health")
        .header("Host", "192.168.1.5")
        .send()
        .await
        .unwrap();
    assert!(
        [403, 421].contains(&local.status().as_u16()),
        "{}",
        local.status()
    );
    remote.finish().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_older_client_session_is_accepted_when_allowed() {
    let Some(scratch) = support::scratch().await else {
        return;
    };
    scratch
        .client()
        .await
        .batch_execute("CREATE SCHEMA app; CREATE TABLE app.t (id int)")
        .await
        .unwrap();
    let remote = remote(&scratch, None, &[("OWNPG_OLDER_CLIENT_SESSIONS", "true")]).await;

    let get = remote
        .client
        .get(format!("{}/mcp", remote.base_url))
        .header("Accept", "text/event-stream")
        .send()
        .await
        .unwrap();
    assert_ne!(
        get.status(),
        405,
        "a GET must not be refused once allow_older_client_sessions is on"
    );
    let delete = remote
        .client
        .delete(format!("{}/mcp", remote.base_url))
        .send()
        .await
        .unwrap();
    assert_ne!(
        delete.status(),
        405,
        "a DELETE must not be refused once allow_older_client_sessions is on"
    );

    let (status, body, _) = remote.call_tool("pg_health", None).await;
    assert_eq!(status, 200, "{body}");
    assert_ne!(result_of(&body)["isError"], true, "{body}");

    remote.finish().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_older_client_session_belongs_to_the_caller_that_opened_it() {
    let Some(scratch) = support::scratch().await else {
        return;
    };
    scratch
        .client()
        .await
        .batch_execute("CREATE SCHEMA app; CREATE TABLE app.t (id int)")
        .await
        .unwrap();
    let tokens = format!("{TOKEN_READ} read-only reader;{TOKEN_WRITE} read-write writer");
    let remote = remote(
        &scratch,
        Some(AuthMode::Bearer),
        &[
            ("OWNPG_BEARER_TOKENS", tokens.as_str()),
            ("OWNPG_OLDER_CLIENT_SESSIONS", "true"),
        ],
    )
    .await;
    let initialize = json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "initialize",
        "params": {
            "protocolVersion": "2025-06-18",
            "capabilities": {},
            "clientInfo": {"name": "older", "version": "1.0.0"}
        }
    });
    let opened = remote
        .client
        .post(format!("{}/mcp", remote.base_url))
        .header("Accept", "application/json, text/event-stream")
        .header("Content-Type", "application/json")
        .bearer_auth(TOKEN_READ)
        .body(initialize.to_string())
        .send()
        .await
        .unwrap();
    assert_eq!(opened.status(), 200);
    let session = opened
        .headers()
        .get("mcp-session-id")
        .expect("an older client gets a session id")
        .to_str()
        .unwrap()
        .to_owned();
    let request = json!({"jsonrpc": "2.0", "id": 2, "method": "tools/list"});
    let send = |token: &'static str| {
        remote
            .client
            .post(format!("{}/mcp", remote.base_url))
            .header("Accept", "application/json, text/event-stream")
            .header("Content-Type", "application/json")
            .header("MCP-Protocol-Version", "2025-06-18")
            .header("Mcp-Session-Id", session.as_str())
            .bearer_auth(token)
            .body(request.to_string())
    };
    let borrowed = send(TOKEN_WRITE).send().await.unwrap();
    assert_eq!(borrowed.status(), 404);
    let owned = send(TOKEN_READ).send().await.unwrap();
    assert_ne!(owned.status(), 404);
    let foreign_close = remote
        .client
        .delete(format!("{}/mcp", remote.base_url))
        .header("Mcp-Session-Id", session.as_str())
        .bearer_auth(TOKEN_WRITE)
        .send()
        .await
        .unwrap();
    assert_eq!(foreign_close.status(), 404);
    let own_close = remote
        .client
        .delete(format!("{}/mcp", remote.base_url))
        .header("Mcp-Session-Id", session.as_str())
        .bearer_auth(TOKEN_READ)
        .send()
        .await
        .unwrap();
    assert!(own_close.status().is_success(), "{}", own_close.status());
    let after_close = send(TOKEN_READ).send().await.unwrap();
    assert_eq!(after_close.status(), 404);
    let refused = remote
        .client
        .put(format!("{}/mcp", remote.base_url))
        .bearer_auth(TOKEN_READ)
        .send()
        .await
        .unwrap();
    assert_eq!(refused.status(), 405);
    assert_eq!(refused.headers().get("allow").unwrap(), "GET, POST, DELETE");
    remote.finish().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn bearer_tokens_gate_the_endpoint_and_bind_a_mode() {
    let Some(scratch) = support::scratch().await else {
        return;
    };
    scratch
        .client()
        .await
        .batch_execute("CREATE SCHEMA app; CREATE TABLE app.t (id int)")
        .await
        .unwrap();
    let tokens = format!(
        "{TOKEN_READ} read-only reader;{TOKEN_WRITE} read-write writer;{TOKEN_WRITE_ONLY} write-only writeonly"
    );
    let remote = remote(
        &scratch,
        Some(AuthMode::Bearer),
        &[("OWNPG_BEARER_TOKENS", tokens.as_str())],
    )
    .await;

    let (status, body, headers) = remote.call_tool("pg_health", None).await;
    assert_eq!(status, 401, "{body}");
    let challenge = headers
        .get("www-authenticate")
        .unwrap()
        .to_str()
        .unwrap()
        .to_owned();
    assert!(challenge.starts_with("Bearer "), "{challenge}");
    assert!(
        challenge.contains("resource_metadata=\"http://127.0.0.1:"),
        "{challenge}"
    );
    assert!(
        challenge.contains("/.well-known/oauth-protected-resource/mcp\""),
        "{challenge}"
    );
    assert!(challenge.contains("scope=\"ownpg:read\""), "{challenge}");
    assert!(!challenge.contains("error="), "{challenge}");
    assert!(body.get("error").is_none(), "{body}");
    assert_eq!(body["error_description"], "a bearer token is required");

    let (status, body, _) = remote
        .call_tool("pg_health", Some("wrong-token-0123456789"))
        .await;
    assert_eq!(status, 401, "{body}");
    assert_eq!(body["error"], "invalid_token");

    let (status, body, _) = remote.call_tool("pg_health", Some(TOKEN_READ)).await;
    assert_eq!(status, 200, "{body}");
    assert_ne!(result_of(&body)["isError"], true, "{body}");

    let (status, body, headers) = remote.call_tool("pg_run_write", Some(TOKEN_READ)).await;
    assert_eq!(status, 403, "{body}");
    assert_eq!(body["error"], "insufficient_scope");
    assert!(
        headers
            .get("www-authenticate")
            .unwrap()
            .to_str()
            .unwrap()
            .contains("scope=\"ownpg:write\"")
    );

    let older = json!({
        "jsonrpc": "2.0",
        "id": 9,
        "method": "tools/call",
        "params": {"name": "pg_run_write", "arguments": {"sql": "DELETE FROM t"}}
    });
    let http_response = remote
        .client
        .post(format!("{}/mcp", remote.base_url))
        .header("MCP-Protocol-Version", "2025-11-25")
        .header("Accept", "application/json, text/event-stream")
        .header("Content-Type", "application/json")
        .bearer_auth(TOKEN_READ)
        .body(older.to_string())
        .send()
        .await
        .unwrap();
    let status = http_response.status();
    let text = http_response.text().await.unwrap();
    assert_eq!(status, 200, "{text}");
    let answer: Value = serde_json::from_str(&text).unwrap();
    assert_eq!(result_of(&answer)["isError"], true, "{answer}");
    assert_eq!(
        result_of(&answer)["structuredContent"]["code"],
        "scope.insufficient"
    );

    let body = remote.call_body("pg_run_write", json!({"sql": "DELETE FROM t WHERE id = 1"}));
    let http_response = remote
        .post(&body)
        .header("Mcp-Name", "pg_run_write")
        .bearer_auth(TOKEN_WRITE)
        .send()
        .await
        .unwrap();
    let status = http_response.status();
    let text = http_response.text().await.unwrap();
    assert_eq!(status, 200, "{text}");
    let answer: Value = serde_json::from_str(&text).unwrap();
    assert_ne!(result_of(&answer)["isError"], true, "{answer}");

    let request = json!({
        "jsonrpc": "2.0",
        "id": 4,
        "method": "resources/list",
        "params": {
            "_meta": {
                "io.modelcontextprotocol/protocolVersion": PROTOCOL,
                "io.modelcontextprotocol/clientCapabilities": {}
            }
        }
    });
    let http_response = remote
        .post(&request)
        .bearer_auth(TOKEN_WRITE_ONLY)
        .send()
        .await
        .unwrap();
    assert_eq!(http_response.status(), 403);
    let refused: Value = http_response.json().await.unwrap();
    assert_eq!(refused["error"], "insufficient_scope");
    let http_response = remote
        .post(&request)
        .bearer_auth(TOKEN_READ)
        .send()
        .await
        .unwrap();
    assert_eq!(http_response.status(), 200);

    let older_list = json!({"jsonrpc": "2.0", "id": 5, "method": "resources/list", "params": {}});
    let http_response = remote
        .client
        .post(format!("{}/mcp", remote.base_url))
        .header("MCP-Protocol-Version", "2025-11-25")
        .header("Accept", "application/json, text/event-stream")
        .header("Content-Type", "application/json")
        .bearer_auth(TOKEN_WRITE_ONLY)
        .body(older_list.to_string())
        .send()
        .await
        .unwrap();
    let status = http_response.status();
    let text = http_response.text().await.unwrap();
    assert_eq!(status, 200, "{text}");
    let answer: Value = serde_json::from_str(&text).unwrap();
    assert!(
        answer["error"]["message"]
            .as_str()
            .unwrap()
            .contains("ownpg:read"),
        "{answer}"
    );

    let listen = json!({
        "jsonrpc": "2.0",
        "id": 6,
        "method": "subscriptions/listen",
        "params": {
            "_meta": {
                "io.modelcontextprotocol/protocolVersion": PROTOCOL,
                "io.modelcontextprotocol/clientCapabilities": {}
            },
            "notifications": {"resourcesListChanged": true}
        }
    });
    let http_response = remote
        .post(&listen)
        .bearer_auth(TOKEN_WRITE_ONLY)
        .send()
        .await
        .unwrap();
    assert_eq!(http_response.status(), 403);
    let refused: Value = http_response.json().await.unwrap();
    assert_eq!(refused["error"], "insufficient_scope");
    assert!(
        refused["error_description"]
            .as_str()
            .unwrap()
            .contains("ownpg:read"),
        "{refused}"
    );

    let mut last = 401;
    for _ in 0..1_000 {
        let (status, _, _) = remote
            .call_tool("pg_health", Some("wrong-token-0123456789"))
            .await;
        last = status;
        if status == 429 {
            break;
        }
    }
    assert_eq!(last, 429, "guessing tokens is not throttled");
    let (status, body, _) = remote.call_tool("pg_health", Some(TOKEN_READ)).await;
    assert_eq!(status, 200, "a good token still works: {body}");
    remote.finish().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_read_scoped_token_cannot_use_explain_analyze_to_run_a_write() {
    let Some(scratch) = support::scratch().await else {
        return;
    };
    scratch
        .client()
        .await
        .batch_execute("CREATE SCHEMA app; CREATE TABLE app.t (id int)")
        .await
        .unwrap();
    let tokens = format!("{TOKEN_READ} read-only reader;{TOKEN_WRITE} read-write writer");
    let remote = remote(
        &scratch,
        Some(AuthMode::Bearer),
        &[("OWNPG_BEARER_TOKENS", tokens.as_str())],
    )
    .await;

    let body = remote.call_body(
        "pg_explain",
        json!({"sql": "UPDATE app.t SET id = 0", "analyze": true}),
    );
    let answer: Value = remote
        .post(&body)
        .header("Mcp-Name", "pg_explain")
        .bearer_auth(TOKEN_READ)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(result_of(&answer)["isError"], true, "{answer}");
    assert_eq!(
        result_of(&answer)["structuredContent"]["code"],
        "scope.insufficient",
        "{answer}"
    );

    let body = remote.call_body(
        "pg_explain",
        json!({"sql": "UPDATE app.t SET id = 0", "analyze": true}),
    );
    let http_response = remote
        .post(&body)
        .header("Mcp-Name", "pg_explain")
        .bearer_auth(TOKEN_WRITE)
        .send()
        .await
        .unwrap();
    let status = http_response.status();
    let text = http_response.text().await.unwrap();
    assert_eq!(status, 200, "{text}");
    let answer: Value = serde_json::from_str(&text).unwrap();
    assert_ne!(result_of(&answer)["isError"], true, "{answer}");
    assert_eq!(
        result_of(&answer)["structuredContent"]["rolled_back"],
        true,
        "{answer}"
    );

    remote.finish().await;
}

async fn guess_until_throttled(remote: &HttpRig, forwarded: &str) -> (u16, u16) {
    let body = remote.call_body("pg_health", json!({}));
    let mut first = None;
    let mut last = 401;
    for _ in 0..1_000 {
        let http_response = remote
            .post(&body)
            .header("Mcp-Name", "pg_health")
            .header("X-Forwarded-For", forwarded)
            .bearer_auth("wrong-token-0123456789")
            .send()
            .await
            .unwrap();
        last = http_response.status().as_u16();
        first.get_or_insert(last);
        if last == 429 {
            break;
        }
    }
    (first.unwrap_or(last), last)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn forwarded_addresses_count_only_behind_a_trusted_proxy() {
    let Some(scratch) = support::scratch().await else {
        return;
    };
    scratch
        .client()
        .await
        .batch_execute("CREATE SCHEMA app")
        .await
        .unwrap();
    let tokens = format!("{TOKEN_READ} read-only reader");
    let behind_proxy = remote(
        &scratch,
        Some(AuthMode::Bearer),
        &[
            ("OWNPG_BEARER_TOKENS", tokens.as_str()),
            ("OWNPG_TRUSTED_PROXIES", "127.0.0.1"),
        ],
    )
    .await;
    assert_eq!(
        guess_until_throttled(&behind_proxy, "203.0.113.1").await,
        (401, 429)
    );
    assert_eq!(
        guess_until_throttled(&behind_proxy, "203.0.113.2, 127.0.0.1").await,
        (401, 429),
        "a second forwarded client gets its own bucket"
    );
    let (status, body, _) = behind_proxy.call_tool("pg_health", Some(TOKEN_READ)).await;
    assert_eq!(status, 200, "{body}");
    behind_proxy.finish().await;

    let exposed = remote(
        &scratch,
        Some(AuthMode::Bearer),
        &[("OWNPG_BEARER_TOKENS", tokens.as_str())],
    )
    .await;
    assert_eq!(
        guess_until_throttled(&exposed, "203.0.113.1").await,
        (401, 429)
    );
    let body = exposed.call_body("pg_health", json!({}));
    let http_response = exposed
        .post(&body)
        .header("Mcp-Name", "pg_health")
        .header("X-Forwarded-For", "203.0.113.2")
        .bearer_auth("wrong-token-0123456789")
        .send()
        .await
        .unwrap();
    assert_eq!(
        http_response.status().as_u16(),
        429,
        "a forged forwarded address must not open a fresh bucket"
    );
    exposed.finish().await;
}

struct Issuer {
    key: ring::signature::Ed25519KeyPair,
    jwks_url: String,
    task: tokio::task::JoinHandle<()>,
}

async fn issuer() -> Issuer {
    let rng = ring::rand::SystemRandom::new();
    let pkcs8 = ring::signature::Ed25519KeyPair::generate_pkcs8(&rng).unwrap();
    let key = ring::signature::Ed25519KeyPair::from_pkcs8(pkcs8.as_ref()).unwrap();
    let x = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(key.public_key().as_ref());
    let document = json!({
        "keys": [{"kty": "OKP", "crv": "Ed25519", "kid": "k1", "use": "sig", "x": x}]
    });
    let app = axum::Router::new().route(
        "/jwks.json",
        axum::routing::get(move || {
            let document = document.clone();
            async move {
                (
                    [(axum::http::header::CACHE_CONTROL, "max-age=60")],
                    axum::Json(document),
                )
            }
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address: SocketAddr = listener.local_addr().unwrap();
    let task = tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    Issuer {
        key,
        jwks_url: format!("http://{address}/jwks.json"),
        task,
    }
}

impl Issuer {
    fn token(&self, kid: &str, claims: Value) -> String {
        let header = json!({"alg": "EdDSA", "typ": "JWT", "kid": kid});
        let encode = |json_value: &Value| {
            base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(json_value.to_string())
        };
        let signing_input = format!("{}.{}", encode(&header), encode(&claims));
        let signature = self.key.sign(signing_input.as_bytes());
        format!(
            "{signing_input}.{}",
            base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(signature.as_ref())
        )
    }
}

fn now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn oauth_tokens_are_checked_against_the_issuer_keys() {
    let Some(scratch) = support::scratch().await else {
        return;
    };
    scratch
        .client()
        .await
        .batch_execute("CREATE SCHEMA app")
        .await
        .unwrap();
    let issuer = issuer().await;
    let remote = remote(
        &scratch,
        Some(AuthMode::Oauth),
        &[
            ("OWNPG_OAUTH_ISSUER", "https://issuer.test"),
            ("OWNPG_OAUTH_JWKS_URL", issuer.jwks_url.as_str()),
            ("OWNPG_PUBLIC_URL", "https://db.test/mcp"),
        ],
    )
    .await;
    let audience = "https://db.test/mcp";

    let metadata = remote
        .client
        .get(format!(
            "{}/.well-known/oauth-protected-resource",
            remote.base_url
        ))
        .send()
        .await
        .unwrap();
    let document: Value = metadata.json().await.unwrap();
    assert_eq!(
        document["authorization_servers"],
        json!(["https://issuer.test"])
    );
    assert_eq!(document["resource"], audience);

    let ready = remote
        .client
        .get(format!("{}/healthz/ready", remote.base_url))
        .send()
        .await
        .unwrap();
    assert_eq!(ready.status(), 200);

    let good = issuer.token(
        "k1",
        json!({
            "iss": "https://issuer.test",
            "aud": audience,
            "sub": "alice",
            "exp": now() + 600,
            "scope": "ownpg:read"
        }),
    );
    let (status, body, _) = remote.call_tool("pg_health", Some(&good)).await;
    assert_eq!(status, 200, "{body}");
    assert_ne!(result_of(&body)["isError"], true, "{body}");

    let (status, body, headers) = remote.call_tool("pg_run_write", Some(&good)).await;
    assert_eq!(status, 403, "{body}");
    assert!(
        headers
            .get("www-authenticate")
            .unwrap()
            .to_str()
            .unwrap()
            .contains("insufficient_scope")
    );

    let other_audience = issuer.token(
        "k1",
        json!({"iss": "https://issuer.test", "aud": "https://other.test/mcp", "sub": "alice", "exp": now() + 600, "scope": "ownpg:read"}),
    );
    let (status, body, headers) = remote.call_tool("pg_health", Some(&other_audience)).await;
    assert_eq!(status, 401, "{body}");
    assert!(
        headers
            .get("www-authenticate")
            .unwrap()
            .to_str()
            .unwrap()
            .contains("resource_metadata=")
    );
    assert!(
        body["error_description"]
            .as_str()
            .unwrap()
            .contains("audience")
    );

    let expired = issuer.token(
        "k1",
        json!({"iss": "https://issuer.test", "aud": audience, "sub": "alice", "exp": now() - 600, "scope": "ownpg:read"}),
    );
    let (status, body, _) = remote.call_tool("pg_health", Some(&expired)).await;
    assert_eq!(status, 401, "{body}");
    assert!(
        body["error_description"]
            .as_str()
            .unwrap()
            .contains("expired")
    );

    let unknown_key = issuer.token(
        "k2",
        json!({"iss": "https://issuer.test", "aud": audience, "sub": "alice", "exp": now() + 600, "scope": "ownpg:read"}),
    );
    let (status, body, headers) = remote.call_tool("pg_health", Some(&unknown_key)).await;
    assert_eq!(
        status, 503,
        "a key id that nobody looked up since the last fetch can be a new key: {body}"
    );
    assert!(headers.contains_key("retry-after"), "{headers:?}");

    let other_key = ring::signature::Ed25519KeyPair::from_pkcs8(
        ring::signature::Ed25519KeyPair::generate_pkcs8(&ring::rand::SystemRandom::new())
            .unwrap()
            .as_ref(),
    )
    .unwrap();
    let forged_issuer = Issuer {
        key: other_key,
        jwks_url: issuer.jwks_url.clone(),
        task: tokio::spawn(async {}),
    };
    let forged = forged_issuer.token(
        "k1",
        json!({"iss": "https://issuer.test", "aud": audience, "sub": "mallory", "exp": now() + 600, "scope": "ownpg:read"}),
    );
    let (status, body, _) = remote.call_tool("pg_health", Some(&forged)).await;
    assert_eq!(status, 401, "{body}");
    assert!(
        body["error_description"]
            .as_str()
            .unwrap()
            .contains("signature")
    );

    let (status, body, _) = remote.call_tool("pg_health", Some("not.a.jwt")).await;
    assert_eq!(status, 401, "{body}");

    let nameless = issuer.token(
        "k1",
        json!({"iss": "https://issuer.test", "aud": audience, "exp": now() + 600, "scope": "ownpg:read"}),
    );
    let (status, body, _) = remote.call_tool("pg_health", Some(&nameless)).await;
    assert_eq!(status, 401, "{body}");
    assert!(
        body["error_description"]
            .as_str()
            .unwrap()
            .contains("neither sub nor client_id"),
        "{body}"
    );
    forged_issuer.task.abort();
    remote.finish().await;
    issuer.task.abort();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_unreachable_key_endpoint_fails_closed() {
    let Some(scratch) = support::scratch().await else {
        return;
    };
    scratch
        .client()
        .await
        .batch_execute("CREATE SCHEMA app")
        .await
        .unwrap();
    let closed = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = closed.local_addr().unwrap();
    drop(closed);
    let jwks_url = format!("http://{address}/jwks.json");
    let remote = remote(
        &scratch,
        Some(AuthMode::Oauth),
        &[
            ("OWNPG_OAUTH_ISSUER", "https://issuer.test"),
            ("OWNPG_OAUTH_JWKS_URL", jwks_url.as_str()),
        ],
    )
    .await;
    let ready = remote
        .client
        .get(format!("{}/healthz/ready", remote.base_url))
        .send()
        .await
        .unwrap();
    assert_eq!(ready.status(), 503);
    assert!(ready.text().await.unwrap().contains("key endpoint"));
    let header = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .encode(json!({"alg": "EdDSA", "kid": "k1"}).to_string());
    let payload = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(
        json!({"iss": "https://issuer.test", "aud": format!("{}/mcp", remote.base_url), "exp": now() + 600})
            .to_string(),
    );
    let token = format!("{header}.{payload}.AAAA");
    let (status, body, headers) = remote.call_tool("pg_health", Some(&token)).await;
    assert_eq!(status, 503, "{body}");
    assert_eq!(headers.get("retry-after").unwrap(), "60");
    assert!(headers.get("www-authenticate").is_none());
    assert!(
        body["error_description"]
            .as_str()
            .unwrap()
            .contains("key endpoint")
    );
    remote.finish().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn metrics_are_exported_to_the_configured_collector() {
    let Some(scratch) = support::scratch().await else {
        return;
    };
    scratch
        .client()
        .await
        .batch_execute("CREATE SCHEMA app")
        .await
        .unwrap();
    let _ = tracing_subscriber::fmt()
        .with_env_filter("debug")
        .with_test_writer()
        .try_init();
    let request_count = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let bodies = Arc::new(std::sync::Mutex::new(Vec::<u8>::new()));
    let request_count_in_handler = Arc::clone(&request_count);
    let bodies_in_handler = Arc::clone(&bodies);
    let app = axum::Router::new().route(
        "/v1/metrics",
        axum::routing::post(move |body: axum::body::Bytes| {
            let request_count = Arc::clone(&request_count_in_handler);
            let bodies = Arc::clone(&bodies_in_handler);
            async move {
                request_count.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                bodies.lock().unwrap().extend_from_slice(&body);
                axum::http::StatusCode::OK
            }
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let collector = tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    let endpoint = format!("http://{address}");
    let remote = remote(
        &scratch,
        None,
        &[("OTEL_EXPORTER_OTLP_ENDPOINT", endpoint.as_str())],
    )
    .await;
    let (status, body, _) = remote.call_tool("pg_health", None).await;
    assert_eq!(status, 200, "{body}");
    let (status, _, _) = remote.call_tool("pg_run_write", None).await;
    assert_eq!(status, 200);
    remote.finish().await;
    assert!(
        request_count.load(std::sync::atomic::Ordering::SeqCst) >= 1,
        "no metrics payload reached the collector"
    );
    let exported = String::from_utf8_lossy(&bodies.lock().unwrap()).into_owned();
    for name in [
        "ownpg.calls",
        "db.client.connection.count",
        "db.client.connection.max",
        "db.client.connection.pending_requests",
        "db.client.connection.pool.name",
    ] {
        assert!(exported.contains(name), "{name} was not exported");
    }
    collector.abort();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn readiness_recovers_after_the_database_drops_every_connection() {
    let Some(scratch) = support::scratch().await else {
        return;
    };
    scratch
        .client()
        .await
        .batch_execute("CREATE SCHEMA app")
        .await
        .unwrap();
    let remote = remote(&scratch, None, &[]).await;
    let ready = |remote: &HttpRig| {
        remote
            .client
            .get(format!("{}/healthz/ready", remote.base_url))
            .send()
    };
    assert_eq!(ready(&remote).await.unwrap().status(), 200);
    let watcher = scratch.client().await;
    let terminated: i64 = watcher
        .query_one(
            "SELECT count(pg_terminate_backend(pid)) FROM pg_stat_activity WHERE datname = $1 AND pid <> pg_backend_pid()",
            &[&scratch.database],
        )
        .await
        .unwrap()
        .get(0);
    assert!(terminated >= 1, "{terminated}");
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(ready(&remote).await.unwrap().status(), 200);
    let reopened: i64 = watcher
        .query_one(
            "SELECT count(*) FROM pg_stat_activity WHERE datname = $1 AND pid <> pg_backend_pid()",
            &[&scratch.database],
        )
        .await
        .unwrap()
        .get(0);
    assert!(reopened >= 2, "{reopened}");
    remote.finish().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn readiness_the_opening_and_every_caller_hear_of_an_open_problem_without_its_folder() {
    let Some(scratch) = support::scratch().await else {
        return;
    };
    let remote = remote(&scratch, None, &[]).await;
    let folder = scratch.paths.data_dir.display().to_string();
    std::fs::write(scratch.paths.data_dir.join("callers.json"), "{ not json").unwrap();
    let (_, body, _) = remote.call_tool("pg_health", None).await;
    let answer = &result_of(&body)["structuredContent"];
    assert_eq!(
        answer["problems"][0]["code"], "caller_policy.unreadable",
        "{answer}"
    );
    assert_eq!(answer["problems"][0]["level"], "damaged", "{answer}");
    assert!(!answer.to_string().contains(&folder), "{answer}");
    let ready = remote
        .client
        .get(format!("{}/healthz/ready", remote.base_url))
        .send()
        .await
        .unwrap();
    assert_eq!(ready.status(), 200);
    assert_eq!(
        ready.text().await.unwrap(),
        "ready; open problems: caller_policy.unreadable (damaged); pg_doctor says more"
    );
    let discover = json!({
        "jsonrpc": "2.0", "id": 2, "method": "server/discover",
        "params": { "_meta": {
            "io.modelcontextprotocol/protocolVersion": PROTOCOL,
            "io.modelcontextprotocol/clientCapabilities": {}
        }}
    });
    let opened: Value = serde_json::from_str(
        &remote
            .post(&discover)
            .send()
            .await
            .unwrap()
            .text()
            .await
            .unwrap(),
    )
    .unwrap();
    let instructions = result_of(&opened)["instructions"].as_str().unwrap();
    assert!(
        instructions.starts_with("OwnPG has open problems. Tell the user"),
        "{instructions}"
    );
    let (_, body, _) = remote.call_tool("pg_health", None).await;
    assert_eq!(
        result_of(&body)["structuredContent"]["problems"][0]["code"],
        "caller_policy.unreadable",
        "a damaged part is told once more in a new session: {body}"
    );
    let (_, body, _) = remote.call_tool("pg_health", None).await;
    assert!(
        result_of(&body)["structuredContent"]
            .get("problems")
            .is_none(),
        "{body}"
    );
    remote.finish().await;
}
