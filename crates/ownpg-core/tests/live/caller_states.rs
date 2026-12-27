use crate::http::{HttpRig, PROTOCOL, TOKEN_READ, TOKEN_WRITE_ONLY, remote, remote_with};
use crate::lifecycle::{Setup, caller, rig};
use crate::support;

use std::time::Duration;

use ownpg_core::config::{AuthMode, FlagLayer, Mode, ToolGroup};
use ownpg_core::identity::Principal;
use serde_json::{Value, json};

struct Answered {
    status: u16,
    headers: reqwest::header::HeaderMap,
    body: Value,
}

async fn answered(request: reqwest::RequestBuilder) -> Answered {
    let answer = request.send().await.unwrap();
    let (status, headers) = (answer.status().as_u16(), answer.headers().clone());
    let text = answer.text().await.unwrap();
    Answered {
        status,
        headers,
        body: serde_json::from_str(&text).unwrap_or(Value::String(text)),
    }
}

async fn mcp(
    remote: &HttpRig,
    token: Option<&str>,
    method: &str,
    name: Option<&str>,
    mut params: Value,
) -> Answered {
    params["_meta"] = json!({
        "io.modelcontextprotocol/protocolVersion": PROTOCOL,
        "io.modelcontextprotocol/clientCapabilities": {}
    });
    let body = json!({"jsonrpc": "2.0", "id": 1, "method": method, "params": params});
    let mut request = remote.post(&body);
    if let Some(name) = name {
        request = request.header("Mcp-Name", name);
    }
    if let Some(token) = token {
        request = request.bearer_auth(token);
    }
    answered(request).await
}

fn names_in(list: &Value) -> Vec<String> {
    list.as_array()
        .unwrap()
        .iter()
        .map(|entry| entry["name"].as_str().unwrap().to_owned())
        .collect()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_server_without_tokens_answers_no_public_name_on_any_route() {
    let Some(scratch) = support::scratch().await else {
        return;
    };
    let open = remote(&scratch, None, &[]).await;
    for (header, sent) in [("Host", "evil.example"), ("Origin", "https://evil.example")] {
        for path in ["/v1/tools", "/metrics", "/metrics/prometheus"] {
            let url = format!("{}{path}", open.base_url);
            let refused = answered(open.client.get(url).header(header, sent)).await;
            assert_eq!(refused.status, 403, "{header} {path}");
            assert_eq!(refused.body["code"], "source.refused", "{}", refused.body);
        }
        let write = open
            .client
            .post(format!("{}/v1/tools/pg_run_write", open.base_url))
            .header(header, sent)
            .json(&json!({"sql": "CREATE TABLE stolen ()"}));
        assert_eq!(answered(write).await.status, 403, "{header}");
    }
    let local = open.client.get(format!("{}/v1/tools", open.base_url));
    let local = answered(
        local
            .header("Host", "nas.lan")
            .header("Origin", "http://nas.lan:3000"),
    )
    .await;
    assert_eq!(local.status, 200, "{}", local.body);
    let foreign = open
        .post(&open.call_body("pg_health", json!({})))
        .header("Mcp-Name", "pg_health")
        .header("Host", "db.example.com");
    let foreign = answered(foreign).await;
    assert_eq!(foreign.status, 403);
    let told = foreign.body.as_str().unwrap();
    for part in ["Host header", "--auth bearer", "OWNPG_PUBLIC_URL"] {
        assert!(told.contains(part), "{told}");
    }
    let counted = answered(open.client.get(format!("{}/metrics", open.base_url))).await;
    assert!(
        counted.body["httpRejections"].as_u64().unwrap() >= 9,
        "{}",
        counted.body
    );
    open.finish().await;

    let tokens = format!("{TOKEN_READ} read-only reader");
    let signed = remote(
        &scratch,
        Some(AuthMode::Bearer),
        &[("OWNPG_BEARER_TOKENS", tokens.as_str())],
    )
    .await;
    let public = signed
        .client
        .get(format!("{}/v1/tools", signed.base_url))
        .header("Host", "metrics.example.com")
        .bearer_auth(TOKEN_READ);
    assert_eq!(answered(public).await.status, 200);
    signed.finish().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_connection_that_speaks_http_2_is_closed_and_holds_no_place() {
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
    let Some(scratch) = support::scratch().await else {
        return;
    };
    let remote = remote(&scratch, None, &[]).await;
    let address = remote.base_url.trim_start_matches("http://").to_owned();
    let mut socket = tokio::net::TcpStream::connect(address).await.unwrap();
    socket
        .write_all(b"PRI * HTTP/2.0\r\n\r\nSM\r\n\r\n")
        .await
        .unwrap();
    let mut answer = Vec::new();
    let closed =
        tokio::time::timeout(Duration::from_secs(5), socket.read_to_end(&mut answer)).await;
    assert!(closed.is_ok(), "the connection stays open");
    remote.finish().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_write_only_token_sees_its_tools_and_reads_their_guides_everywhere() {
    let Some(scratch) = support::scratch().await else {
        return;
    };
    let tokens = format!("{TOKEN_READ} read-only reader;{TOKEN_WRITE_ONLY} write-only writer");
    let remote = remote_with(
        &scratch,
        Some(AuthMode::Bearer),
        &[("OWNPG_BEARER_TOKENS", tokens.as_str())],
        vec![ToolGroup::Write, ToolGroup::Ddl],
    )
    .await;
    for token in [TOKEN_READ, TOKEN_WRITE_ONLY] {
        let over_mcp = mcp(&remote, Some(token), "tools/list", None, json!({})).await;
        let over_rest = remote.client.get(format!("{}/v1/tools", remote.base_url));
        let over_rest = answered(over_rest.bearer_auth(token)).await;
        let listed = names_in(&over_mcp.body["result"]["tools"]);
        assert_eq!(listed, names_in(&over_rest.body["tools"]));
        assert!(listed.contains(&"pg_guide".to_owned()), "{listed:?}");
        assert_eq!(
            listed.contains(&"pg_table".to_owned()),
            token == TOKEN_WRITE_ONLY
        );
    }
    let token = Some(TOKEN_WRITE_ONLY);
    let guide = |name: &'static str| {
        let params = json!({"name": "pg_guide", "arguments": {"name": name}});
        mcp(&remote, token, "tools/call", Some("pg_guide"), params)
    };
    let own = guide("pg_table").await;
    assert_eq!(own.status, 200, "{}", own.body);
    assert_ne!(own.body["result"]["isError"], true, "{}", own.body);
    let foreign = guide("pg_run_query").await;
    assert_eq!(
        foreign.body["result"]["structuredContent"]["code"], "scope.insufficient",
        "{}",
        foreign.body
    );
    for (uri, is_open) in [
        ("ownpg://tools/pg_table", true),
        ("skill://ownpg/SKILL.md", true),
        ("ownpg://prompts/start_project_database", true),
        ("ownpg://tools/pg_run_query", false),
        ("ownpg://prompts/review_indexes", false),
    ] {
        let read = mcp(
            &remote,
            token,
            "resources/read",
            Some(uri),
            json!({"uri": uri}),
        )
        .await;
        assert_eq!(read.status, 200, "{uri}: {}", read.body);
        assert_eq!(read.body.get("error").is_none(), is_open, "{}", read.body);
        if !is_open {
            assert_eq!(read.body["error"]["data"]["code"], "scope.insufficient");
        }
    }
    let data = format!("postgres://{}/app", scratch.database);
    let refused = mcp(
        &remote,
        token,
        "resources/read",
        Some(&data),
        json!({"uri": data}),
    )
    .await;
    assert_eq!(refused.status, 403, "{}", refused.body);
    let plans = mcp(&remote, token, "prompts/list", None, json!({})).await;
    let plans = names_in(&plans.body["result"]["prompts"]);
    assert_eq!(plans, ["start_project_database", "retire_database"]);
    remote.finish().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_tool_or_plan_that_is_not_loaded_is_told_with_its_cause_on_every_surface() {
    let Some(scratch) = support::scratch().await else {
        return;
    };
    let remote = remote(&scratch, None, &[]).await;
    let over_mcp = mcp(
        &remote,
        None,
        "tools/call",
        Some("pg_locks"),
        json!({"name": "pg_locks", "arguments": {}}),
    )
    .await;
    let error = &over_mcp.body["error"];
    assert_eq!(error["data"]["code"], "tool.not_loaded", "{error}");
    assert!(
        error["message"].as_str().unwrap().contains("`monitoring`"),
        "{error}"
    );
    let get = |path: &str| answered(remote.client.get(format!("{}{path}", remote.base_url)));
    let over_rest = get("/v1/tools/pg_locks").await;
    assert_eq!(over_rest.status, 404);
    assert_eq!(over_rest.body["code"], "tool.not_loaded");
    let remedy = over_rest.body["remedy"].as_str().unwrap();
    assert!(remedy.contains("OWNPG_TOOLS"), "{remedy}");
    let unknown = get("/v1/tools/pg_nope").await;
    assert_eq!(unknown.body["code"], "tool.not_found");
    let plan = get("/v1/prompts/restore_after_loss").await;
    assert_eq!(plan.status, 404);
    assert_eq!(plan.body["code"], "prompt.not_loaded", "{}", plan.body);
    assert!(
        plan.body["detail"]
            .as_str()
            .unwrap()
            .contains("`pg_restore`"),
        "{}",
        plan.body
    );
    let no_plan = get("/v1/prompts/nope").await;
    assert_eq!(no_plan.body["code"], "prompt.not_found");
    let document = get("/v1/openapi.json").await.body;
    assert!(
        document["paths"]
            .get("/v1/prompts/review_indexes")
            .is_some()
    );
    assert!(
        document["paths"]
            .get("/v1/prompts/restore_after_loss")
            .is_none()
    );
    remote.finish().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_guide_in_read_only_mode_says_why_a_plan_cannot_be_followed() {
    let Some(scratch) = support::scratch().await else {
        return;
    };
    let reading = rig(
        &scratch,
        Setup {
            flags: FlagLayer {
                mode: Some(Mode::ReadOnly),
                ..FlagLayer::default()
            },
            ..Setup::default()
        },
    )
    .await;
    for name in ["restore_after_loss", "pg_restore"] {
        let refused = reading.failed("pg_guide", json!({"name": name})).await;
        let told = refused["message"].as_str().unwrap();
        assert!(told.contains("exists"), "{told}");
        assert!(told.contains("read-only mode"), "{told}");
        assert!(told.contains("OWNPG_MODE"), "{told}");
    }
    let unknown = reading.failed("pg_guide", json!({"name": "nope"})).await;
    let told = unknown["message"].as_str().unwrap();
    assert!(told.contains("tune_slow_database"), "{told}");
    assert!(!told.contains("restore_after_loss"), "{told}");
    reading.finish().await;

    let whole = rig(&scratch, Setup::default()).await;
    let writer = caller("writer", &["ownpg:write", "ownpg:ddl"]);
    let (is_done, plan) = whole
        .as_caller(
            writer.clone(),
            "pg_guide",
            json!({"name": "start_project_database"}),
        )
        .await;
    assert!(is_done, "{plan}");
    let text = plan["text"].as_str().unwrap();
    assert!(text.contains("pg_database {"), "{text}");
    for foreign in ["pg_privileges {", "pg_triage {"] {
        assert!(!text.contains(foreign), "not a tool of this caller: {text}");
    }
    let (is_done, refused) = whole
        .as_caller(writer, "pg_guide", json!({"name": "review_indexes"}))
        .await;
    assert!(!is_done);
    assert_eq!(refused["code"], "scope.insufficient", "{refused}");
    whole.finish().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_spent_budget_names_the_seconds_to_wait_on_every_surface() {
    let Some(scratch) = support::scratch().await else {
        return;
    };
    std::fs::create_dir_all(&scratch.paths.data_dir).unwrap();
    std::fs::write(
        scratch.paths.data_dir.join("callers.json"),
        r#"{"callers": {"local": {"tools": ["pg_health", "pg_describe"], "callsPerMinute": 1}}}"#,
    )
    .unwrap();
    let remote = remote(&scratch, None, &[]).await;
    let call = || {
        remote
            .client
            .post(format!("{}/v1/tools/pg_health", remote.base_url))
            .json(&json!({}))
    };
    assert_eq!(answered(call()).await.status, 200);
    let spent = answered(call()).await;
    assert_eq!(spent.status, 429, "{}", spent.body);
    assert_eq!(spent.body["code"], "policy.budget_spent");
    let seconds: u64 = spent.headers["retry-after"]
        .to_str()
        .unwrap()
        .parse()
        .unwrap();
    assert!((1..=61).contains(&seconds), "{seconds}");
    assert_eq!(spent.body["nextCalls"][0]["afterSecs"], seconds);
    let prompt = mcp(
        &remote,
        None,
        "prompts/get",
        Some("review_indexes"),
        json!({"name": "review_indexes", "arguments": {"table": "t"}}),
    )
    .await;
    let error = &prompt.body["error"];
    assert_eq!(error["data"]["code"], "policy.budget_spent", "{error}");
    assert!(error["data"]["afterSecs"].as_u64().unwrap() >= 1, "{error}");
    assert!(
        error["message"].as_str().unwrap().contains("Wait "),
        "{error}"
    );
    let hidden = remote
        .client
        .get(format!("{}/v1/tools/pg_run_write", remote.base_url));
    let hidden = answered(hidden).await;
    assert_eq!(hidden.status, 403);
    assert_eq!(hidden.body["code"], "policy.refused", "{}", hidden.body);
    remote.finish().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_lock_that_went_with_an_idle_session_is_told_in_the_next_answer() {
    let Some(scratch) = support::scratch().await else {
        return;
    };
    let rig = rig(&scratch, Setup::default()).await;
    let in_session = |session: &str| Principal {
        session: Some(session.to_owned()),
        ..Principal::local(Some("ana"))
    };
    let taken = rig
        .as_caller(
            in_session("one"),
            "pg_run_write",
            json!({"sql": "SELECT pg_advisory_lock(77)"}),
        )
        .await;
    assert!(taken.0, "{}", taken.1);
    rig.server()
        .lose_locks_of_idle_sessions(&|owner| owner.session.as_deref() == Some("one"))
        .await;
    let (is_done, next) = rig
        .as_caller(in_session("two"), "pg_health", json!({}))
        .await;
    assert!(is_done, "{next}");
    let lost = next["problems"]
        .as_array()
        .unwrap()
        .iter()
        .find(|problem| problem["code"] == "lock.lost")
        .unwrap_or_else(|| panic!("the lost lock is told: {next}"));
    assert!(lost["message"].as_str().unwrap().contains("77"), "{lost}");
    rig.finish().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_stop_waits_for_a_task_that_still_runs() {
    let Some(scratch) = support::scratch().await else {
        return;
    };
    let client = scratch.client().await;
    client.batch_execute("CREATE SCHEMA app").await.unwrap();
    let folder = tempfile::tempdir().unwrap();
    std::fs::write(
        folder.path().join("0001_slow.sql"),
        "SELECT pg_sleep(1.5);\nCREATE TABLE app.finished (id int);\n",
    )
    .unwrap();
    let remote = remote_with(&scratch, None, &[], vec![ToolGroup::Ddl]).await;
    let mut body = remote.call_body(
        "pg_migration_apply",
        json!({"directory": folder.path(), "version": "0001_slow"}),
    );
    body["params"]["_meta"]["io.modelcontextprotocol/clientCapabilities"] =
        json!({"extensions": {"io.modelcontextprotocol/tasks": {}}});
    let created = answered(remote.post(&body).header("Mcp-Name", "pg_migration_apply")).await;
    assert!(
        created.body["result"]["taskId"].is_string(),
        "{}",
        created.body
    );
    tokio::time::sleep(Duration::from_millis(300)).await;
    remote.finish().await;
    let is_there: bool = client
        .query_one("SELECT to_regclass('app.finished') IS NOT NULL", &[])
        .await
        .unwrap()
        .get(0);
    assert!(
        is_there,
        "the task ran to its end before the server stopped"
    );
}
