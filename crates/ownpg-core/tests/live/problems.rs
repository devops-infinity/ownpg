use crate::lifecycle::{Setup, plain, rig};
use crate::support;

use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use ownpg_core::config::{FlagLayer, Mode, Settings, Warning};
use ownpg_core::connect::ssh::Hints;
use ownpg_core::identity::Principal;
use ownpg_core::server::stdio;
use ownpg_core::server::stdio_front::{ReadSettings, StartPlan, StdioFront};
use ownpg_core::{Error, Result};
use rmcp::model::CallToolRequestParams;
use rmcp::service::{NotificationContext, RunningService};
use rmcp::{ClientHandler, RoleClient, ServiceExt};
use serde_json::{Value, json};

#[derive(Clone, Default)]
struct Heard {
    logged: Arc<Mutex<Vec<Value>>>,
    tool_list_changes: Arc<AtomicU32>,
}

impl ClientHandler for Heard {
    #[allow(deprecated)]
    async fn on_logging_message(
        &self,
        params: rmcp::model::LoggingMessageNotificationParam,
        _context: NotificationContext<RoleClient>,
    ) {
        self.logged.lock().unwrap().push(params.data);
    }

    async fn on_tool_list_changed(&self, _context: NotificationContext<RoleClient>) {
        self.tool_list_changes.fetch_add(1, Ordering::Relaxed);
    }
}

fn plan(scratch: &support::Scratch, read_settings: ReadSettings) -> StartPlan {
    StartPlan {
        read_settings,
        hints: Hints::default(),
        principal: Principal::local(Some("tester")),
        data_dir: Some(scratch.paths.data_dir.clone()),
        skill_problems: Vec::new(),
        program: None,
    }
}

async fn session(front: StdioFront) -> (RunningService<RoleClient, Heard>, Heard) {
    let (client_side, server_side) = tokio::io::duplex(1 << 20);
    let (server_read, server_write) = tokio::io::split(server_side);
    tokio::spawn(stdio::serve(Arc::new(front), server_read, server_write));
    let heard = Heard::default();
    let client = heard
        .clone()
        .serve(client_side)
        .await
        .expect("the client handshake completes");
    (client, heard)
}

async fn ask(client: &RunningService<RoleClient, Heard>, tool: &'static str) -> (bool, Value) {
    let mut params = CallToolRequestParams::new(tool);
    if tool == "pg_run_query" {
        params = params.with_arguments(json!({"sql": "SELECT 1"}).as_object().cloned().unwrap());
    }
    let answer = client.call_tool(params).await.unwrap();
    (
        answer.is_error != Some(true),
        answer.structured_content.unwrap_or_default(),
    )
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_start_with_a_fault_answers_names_the_fix_and_works_once_the_fault_is_gone() {
    let Some(scratch) = support::scratch().await else {
        return;
    };
    let good = scratch.settings(FlagLayer::default());
    let no_server = scratch.settings(FlagLayer {
        host: Some("127.0.0.1".to_owned()),
        port: Some(1),
        ..FlagLayer::default()
    });
    let stage = Arc::new(AtomicU32::new(0));
    let read_settings: ReadSettings = {
        let stage = Arc::clone(&stage);
        Arc::new(move || -> Result<(Settings, Vec<Warning>)> {
            match stage.load(Ordering::Relaxed) {
                0 => Err(Error::DatabaseMissing),
                1 => Ok((no_server.clone(), Vec::new())),
                _ => Ok((good.clone(), Vec::new())),
            }
        })
    };
    let (client, heard) = session(StdioFront::new(plan(&scratch, read_settings))).await;
    let opened = client.peer_info().unwrap().instructions.clone().unwrap();
    assert!(
        opened.starts_with("OwnPG cannot work yet: no database was named (code database.missing)"),
        "{opened}"
    );
    assert!(opened.contains("OWNPG_DATABASE"), "{opened}");
    assert!(opened.contains("No restart is needed"), "{opened}");
    assert!(client.list_tools(None).await.unwrap().tools.len() > 50);
    let (is_done, first) = ask(&client, "pg_run_query").await;
    assert!(!is_done);
    assert_eq!(first["code"], "database.missing", "{first}");
    assert_eq!(first["problems"][0]["code"], "server.start_failed");
    assert_eq!(first["problems"][0]["who_can_fix"], "operator");
    let skill = client
        .read_resource(rmcp::model::ReadResourceRequestParams::new(
            "skill://ownpg/SKILL.md",
        ))
        .await
        .unwrap();
    assert_eq!(skill.contents.len(), 1);

    stage.store(1, Ordering::Relaxed);
    tokio::time::sleep(Duration::from_millis(1_100)).await;
    let (_, second) = ask(&client, "pg_run_query").await;
    assert_eq!(second["code"], "connect.failed", "{second}");
    let codes = second["problems"].to_string();
    assert!(codes.contains("database.unreachable"), "{second}");
    let (_, again) = ask(&client, "pg_doctor").await;
    assert_eq!(again["code"], "connect.failed", "{again}");
    assert!(
        again["problems"]
            .to_string()
            .contains("server.start_failed"),
        "pg_doctor lists the solved ones too: {again}"
    );

    stage.store(2, Ordering::Relaxed);
    tokio::time::sleep(Duration::from_millis(1_100)).await;
    let (is_done, third) = ask(&client, "pg_run_query").await;
    assert!(is_done, "{third}");
    assert!(
        third["notes"].to_string().contains("OwnPG is connected"),
        "{third}"
    );
    let (_, quiet) = ask(&client, "pg_run_query").await;
    assert!(quiet.get("problems").is_none(), "{quiet}");
    let (_, doctor) = ask(&client, "pg_doctor").await;
    assert!(
        !doctor["problems"].to_string().contains("\"is_open\":true"),
        "{doctor}"
    );
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(heard.tool_list_changes.load(Ordering::Relaxed), 1);
    let logged = heard.logged.lock().unwrap().clone();
    let logged_codes: Vec<&str> = logged
        .iter()
        .filter_map(|problem| problem["code"].as_str())
        .collect();
    assert!(logged_codes.contains(&"database.unreachable"), "{logged:?}");
    assert!(
        logged.iter().any(|problem| problem["level"] == "recovered"),
        "{logged:?}"
    );
    client.cancel().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_damaged_caller_policy_keeps_every_tool_closed_and_opens_with_its_correction() {
    let Some(scratch) = support::scratch().await else {
        return;
    };
    let policy = scratch.paths.data_dir.join("callers.json");
    std::fs::create_dir_all(&scratch.paths.data_dir).unwrap();
    std::fs::write(&policy, r#"{"callers": {"tester""#).unwrap();
    let settings = scratch.settings(FlagLayer::default());
    let read_settings: ReadSettings = Arc::new(move || Ok((settings.clone(), Vec::new())));
    let (client, _) = session(StdioFront::new(plan(&scratch, read_settings))).await;
    let opened = client.peer_info().unwrap().instructions.clone().unwrap();
    assert!(opened.contains("callers.json"), "{opened}");
    let (is_done, closed) = ask(&client, "pg_run_query").await;
    assert!(!is_done, "a mistake in the rules opens nothing");
    assert_eq!(closed["code"], "config.malformed", "{closed}");
    std::fs::write(
        &policy,
        r#"{"callers": {"tester": {"tools": ["pg_run_query", "pg_no_such_tool"]}}}"#,
    )
    .unwrap();
    tokio::time::sleep(Duration::from_millis(1_100)).await;
    let (is_done, open) = ask(&client, "pg_run_query").await;
    assert!(is_done, "{open}");
    let told = open["problems"].to_string();
    assert!(told.contains("caller_policy.unknown_tool"), "{open}");
    assert!(told.contains("pg_no_such_tool"), "{open}");
    client.cancel().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_database_that_goes_away_and_comes_back_is_kept_as_one_problem_with_its_count() {
    let Some(scratch) = support::scratch().await else {
        return;
    };
    let rig = plain(&scratch).await;
    rig.done("pg_run_query", json!({"sql": "SELECT 1"})).await;
    let maintenance = scratch.client_of("postgres").await;
    let allow = async |is_allowed: bool| {
        maintenance
            .batch_execute(&format!(
                "ALTER DATABASE {} ALLOW_CONNECTIONS {is_allowed}",
                scratch.database
            ))
            .await
            .unwrap();
    };
    allow(false).await;
    maintenance
        .execute(
            "SELECT pg_terminate_backend(pid) FROM pg_stat_activity WHERE datname = $1",
            &[&scratch.database],
        )
        .await
        .unwrap();
    let mut failures = 0;
    while failures < 2 {
        let failed = rig.failed("pg_run_query", json!({"sql": "SELECT 1"})).await;
        failures += u32::from(failed["code"] == "connect.failed");
    }
    let doctor = rig.done("pg_doctor", json!({})).await;
    assert_eq!(
        doctor["problems"][0]["code"], "database.unreachable",
        "{doctor}"
    );
    assert_eq!(doctor["problems"][0]["count"], 2, "{doctor}");
    allow(true).await;
    let back = rig.done("pg_run_query", json!({"sql": "SELECT 1"})).await;
    assert!(
        back["notes"].to_string().contains("can be reached again"),
        "{back}"
    );
    rig.finish().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_server_that_only_reads_says_that_a_table_has_the_older_form() {
    let Some(scratch) = support::scratch().await else {
        return;
    };
    scratch
        .client()
        .await
        .batch_execute(
            "CREATE TABLE ownpg_migrations (version text PRIMARY KEY, checksum text NOT NULL, applied_at timestamptz NOT NULL DEFAULT now(), fingerprint text NOT NULL, approval_id text NOT NULL DEFAULT '')",
        )
        .await
        .unwrap();
    let folder = tempfile::tempdir().unwrap();
    let directory = json!({"directory": folder.path().display().to_string()});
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
    let status = reading.done("pg_migration_status", directory.clone()).await;
    assert!(
        status["note"]
            .as_str()
            .unwrap()
            .contains("has the form of an earlier release"),
        "{status}"
    );
    reading.finish().await;
    let writing = plain(&scratch).await;
    let status = writing.done("pg_migration_status", directory).await;
    assert!(
        !status["note"].to_string().contains("earlier release"),
        "{status}"
    );
    writing.finish().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_size_that_the_role_may_not_read_is_no_zero() {
    let Some(scratch) = support::scratch().await else {
        return;
    };
    let rig = plain(&scratch).await;
    let capacity = rig.done("pg_capacity", json!({})).await;
    assert_eq!(
        capacity["wal_bytes"].is_null(),
        capacity["wal_unread"].is_string(),
        "{capacity}"
    );
    rig.finish().await;
}
