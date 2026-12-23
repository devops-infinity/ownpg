use crate::calls::{has_database, migrations, private_folder};
use crate::lifecycle::{Rig, Setup, caller, plain, rig};
use crate::support;

use std::time::{Duration, Instant};

use ownpg_core::engine::Readiness;
use ownpg_core::shape::Caps;
use serde_json::{Value, json};

const PAGE: Caps = Caps {
    row_cap: 2,
    byte_cap: 100_000,
    cell_cap: ownpg_core::shape::CELL_CAP_BYTES,
};

fn offered(answer: &Value, tool: &str) -> bool {
    answer["nextCalls"]
        .as_array()
        .into_iter()
        .flatten()
        .any(|call| call["tool"] == tool)
}

async fn follow(rig: &Rig, call: &Value) -> Value {
    let mut arguments = call["arguments"].clone();
    if arguments["operation"] == "drop" {
        arguments["confirm"] = json!(true);
    }
    rig.done(call["tool"].as_str().unwrap(), arguments).await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_server_starts_for_a_database_that_its_first_call_creates() {
    let Some(scratch) = support::scratch().await else {
        return;
    };
    for is_pooled in [false, true] {
        let name = scratch.other_database(if is_pooled { "pooled" } else { "new" });
        let rig = rig(
            &scratch,
            Setup {
                environment: vec![("OWNPG_DATABASE", name.clone())],
                is_pooled,
                may_wait_for_the_database: true,
                ..Setup::default()
            },
        )
        .await;
        assert_eq!(rig.engine().readiness().await, Readiness::Absent);
        for (tool, arguments) in [
            ("pg_run_query", json!({"sql": "SELECT 1"})),
            ("pg_list_objects", json!({})),
            ("pg_run_write", json!({"sql": "INSERT INTO t VALUES (1)"})),
        ] {
            let told = rig.failed(tool, arguments).await;
            assert_eq!(told["code"], "database.not_created", "{told}");
            assert_eq!(
                told["nextCalls"][0]["arguments"],
                json!({"operation": "create", "name": name}),
                "{told}"
            );
        }
        let told = rig.failed("pg_run_query", json!({"sql": "SELECT 1"})).await;
        follow(&rig, &told["nextCalls"][0]).await;
        let read = rig
            .done("pg_run_query", json!({"sql": "SELECT current_database()"}))
            .await;
        assert_eq!(read["rows"][0][0], name.as_str(), "{read}");
        rig.done(
            "pg_table",
            json!({"operation": "create", "name": "t", "columns": [{"name": "id", "data_type": "int"}]}),
        )
        .await;
        assert_eq!(rig.engine().readiness().await, Readiness::Ready);
        rig.finish().await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_run_once_key_counts_after_a_restart_and_a_dry_run_leaves_it_free() {
    let Some(scratch) = support::scratch().await else {
        return;
    };
    scratch
        .client()
        .await
        .batch_execute("CREATE TABLE t (id int)")
        .await
        .unwrap();
    let insert = |dry_run: bool| json!({"table": "t", "rows": [{"id": 7}], "run_once_key": "restart-key-0001", "dry_run": dry_run});
    let first = plain(&scratch).await;
    first.done("pg_insert", insert(true)).await;
    first.done("pg_insert", insert(false)).await;
    first.done("pg_insert", insert(false)).await;
    first.finish().await;
    let second = plain(&scratch).await;
    let told = second.failed("pg_insert", insert(false)).await;
    assert_eq!(told["code"], "run_once.answered", "{told}");
    let rows = second
        .done("pg_run_query", json!({"sql": "SELECT id FROM t"}))
        .await;
    assert_eq!(rows["row_count"], 1, "{rows}");
    second.finish().await;
    let folder = scratch.paths.data_dir.join("run-once");
    for directory_entry in std::fs::read_dir(folder).unwrap() {
        let path = directory_entry.unwrap().path();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600, "{}", path.display());
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_function_leaves_no_setting_and_ends_no_cursor_and_only_a_write_keeps_its_lock() {
    let Some(scratch) = support::scratch().await else {
        return;
    };
    scratch
        .client()
        .await
        .batch_execute(
            "CREATE FUNCTION leave() RETURNS int LANGUAGE plpgsql AS $$ BEGIN PERFORM pg_catalog.pg_advisory_lock_shared(4711); PERFORM pg_catalog.set_config('statement_timeout', '1ms', false); RETURN 1; END $$",
        )
        .await
        .unwrap();
    let watcher = scratch.client().await;
    let locks = async || -> i64 {
        watcher
            .query_one(
                "SELECT count(*) FROM pg_catalog.pg_locks l JOIN pg_catalog.pg_database d ON d.oid = l.database WHERE l.locktype = 'advisory' AND d.datname = pg_catalog.current_database()",
                &[],
            )
            .await
            .unwrap()
            .get(0)
    };
    for is_pooled in [false, true] {
        let rig = rig(
            &scratch,
            Setup {
                is_pooled,
                ..Setup::default()
            },
        )
        .await;
        let engine = rig.engine();
        engine.run_read("SELECT leave()", PAGE).await.unwrap();
        assert_eq!(locks().await, 0, "after a read, pooled {is_pooled}");
        engine
            .run_write("SELECT leave()", PAGE, "tester", None, false)
            .await
            .unwrap();
        assert_eq!(
            locks().await,
            1,
            "a write keeps its lock, pooled {is_pooled}"
        );
        let release = "SELECT pg_advisory_unlock_shared(4711)";
        engine
            .run_write(release, PAGE, "tester", None, false)
            .await
            .unwrap();
        assert_eq!(locks().await, 0, "after the release, pooled {is_pooled}");
        let handle = engine.begin_transaction("tester").await.unwrap();
        engine
            .run_write("SELECT leave()", PAGE, "tester", Some(&handle.id), false)
            .await
            .unwrap();
        engine.commit(&handle.id, "tester").await.unwrap();
        assert_eq!(
            locks().await,
            1,
            "the lock outlives the commit, pooled {is_pooled}"
        );
        engine
            .run_write(release, PAGE, "tester", None, false)
            .await
            .unwrap();
        let page = engine
            .run_read_paged(
                "SELECT leave(), g FROM generate_series(1, 10) g",
                true,
                PAGE,
                "tester",
            )
            .await
            .unwrap();
        let cursor = page.cursor.expect("more rows are left");
        engine.run_read("SELECT leave()", PAGE).await.unwrap();
        let next = engine.fetch(&cursor, PAGE, "tester").await.unwrap();
        assert_eq!(next.row_count, 2);
        engine.close_cursor(&cursor, "tester").await.unwrap();
        assert_eq!(locks().await, 0, "after a cursor, pooled {is_pooled}");
        engine
            .run_read("SELECT pg_catalog.pg_sleep(0.05)", PAGE)
            .await
            .expect("the statement timeout of the function is gone");
        rig.finish().await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_rows_of_a_copy_in_a_migration_keep_to_the_time_of_the_call() {
    let Some(scratch) = support::scratch().await else {
        return;
    };
    scratch
        .client()
        .await
        .batch_execute(
            "CREATE TABLE t (id int); CREATE FUNCTION slow() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN PERFORM pg_catalog.pg_sleep(1); RETURN NEW; END $$; CREATE TRIGGER slow BEFORE INSERT ON t FOR EACH ROW EXECUTE FUNCTION slow()",
        )
        .await
        .unwrap();
    let rig = plain(&scratch).await;
    let rows: String = (0..20).map(|id| format!("{id}\n")).collect();
    let folder = migrations(&[(
        "0001_rows.sql",
        &format!("COPY public.t (id) FROM stdin;\n{rows}\\.\n"),
    )]);
    let started = Instant::now();
    let stopped = rig
        .failed(
            "pg_migration_apply",
            json!({"directory": folder.path(), "version": "0001_rows", "confirm": true, "timeout_seconds": 2}),
        )
        .await;
    assert_eq!(stopped["sqlstate"], "57014", "{stopped}");
    assert!(started.elapsed() < Duration::from_secs(10));
    rig.finish().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_migration_that_stops_halfway_keeps_its_key_and_shows_in_the_audit_log() {
    let Some(scratch) = support::scratch().await else {
        return;
    };
    scratch
        .client()
        .await
        .batch_execute("CREATE TABLE people (id int, email text); INSERT INTO people VALUES (1, 'x'), (2, 'x')")
        .await
        .unwrap();
    let rig = plain(&scratch).await;
    let folder = migrations(&[
        (
            "0001_half.sql",
            "CREATE INDEX CONCURRENTLY people_id ON people (id); CREATE UNIQUE INDEX CONCURRENTLY people_email ON people (email);",
        ),
        ("0002_bad.sql", "CREATE TABLE made (id int); SELECT 1 / 0;"),
    ]);
    let apply = |version: &str, key: &str| json!({"directory": folder.path(), "version": version, "confirm": true, "run_once_key": key});
    let stopped = rig
        .failed("pg_migration_apply", apply("0001_half", "half-key-0001"))
        .await;
    assert_eq!(stopped["sqlstate"], "23505", "{stopped}");
    let again = rig
        .failed("pg_migration_apply", apply("0001_half", "half-key-0001"))
        .await;
    assert_eq!(again["code"], "commit.outcome_unknown", "{again}");
    let whole = apply("0002_bad", "whole-key-0001");
    rig.failed("pg_migration_apply", whole.clone()).await;
    let again = rig.failed("pg_migration_apply", whole).await;
    assert_eq!(again["sqlstate"], "22012", "the key is free: {again}");
    let lines = rig.audit_lines();
    let migration_arguments = |version: &str| {
        lines
            .iter()
            .find(|line| line["statement"].to_string().contains(version))
            .unwrap_or_else(|| panic!("no line for {version}: {lines:?}"))
    };
    assert_eq!(migration_arguments("0001_half")["outcome"], "23505");
    assert!(
        migration_arguments("0001_half")["relations"]
            .to_string()
            .contains("people")
    );
    assert!(migration_arguments("0002_bad")["statement_hash"].is_string());
    rig.finish().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_audit_log_names_each_statement_of_a_change() {
    let Some(scratch) = support::scratch().await else {
        return;
    };
    let rig = plain(&scratch).await;
    let name = scratch.other_database("two");
    rig.changed("pg_database", json!({"operation": "create", "name": name}))
        .await;
    rig.changed(
        "pg_database",
        json!({"operation": "alter", "name": name, "connection_limit": "7", "owner": scratch.user}),
    )
    .await;
    let lines = rig.audit_lines();
    let last = lines.last().unwrap()["statement"].to_string();
    assert!(
        last.contains("CONNECTION LIMIT") && last.contains("OWNER TO"),
        "{last}"
    );
    rig.finish().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn no_answer_offers_a_tool_that_the_caller_policy_forbids() {
    let Some(scratch) = support::scratch().await else {
        return;
    };
    std::fs::create_dir_all(&scratch.paths.data_dir).unwrap();
    std::fs::write(
        scratch.paths.data_dir.join("callers.json"),
        json!({"callers": {"narrow": {"tools": ["pg_run_query", "pg_schema"]}}}).to_string(),
    )
    .unwrap();
    let rig = plain(&scratch).await;
    let scopes = ["ownpg:read", "ownpg:ddl"];
    let missing = json!({"sql": "SELECT * FROM nowhere"});
    for (name, is_offered) in [("narrow", false), ("wide", true)] {
        let (_, answer) = rig
            .as_caller(caller(name, &scopes), "pg_run_query", missing.clone())
            .await;
        assert_eq!(answer["sqlstate"], "42P01", "{answer}");
        assert_eq!(offered(&answer, "pg_list_objects"), is_offered, "{answer}");
        let made = json!({"operation": "create", "name": format!("s_{name}")});
        let (is_done, answer) = rig
            .as_caller(caller(name, &scopes), "pg_schema", made)
            .await;
        assert!(is_done, "{answer}");
        assert_eq!(offered(&answer, "pg_table"), is_offered, "{answer}");
    }
    rig.finish().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_index_build_that_runs_out_of_time_names_its_way_out() {
    let Some(scratch) = support::scratch().await else {
        return;
    };
    let client = scratch.client().await;
    client
        .batch_execute(
            "CREATE FUNCTION slow(int) RETURNS int IMMUTABLE LANGUAGE plpgsql AS $$ BEGIN PERFORM pg_catalog.pg_sleep(0.3); RETURN $1; END $$; CREATE TABLE t (id int); INSERT INTO t SELECT generate_series(1, 20)",
        )
        .await
        .unwrap();
    let rig = plain(&scratch).await;
    let build = |seconds: u64| json!({"operation": "create", "name": "t_slow", "table": "t", "columns": ["slow(id)"], "concurrently": true, "if_not_exists": true, "timeout_seconds": seconds});
    let stopped = rig.failed("pg_index", build(1)).await;
    assert_eq!(stopped["sqlstate"], "57014", "{stopped}");
    assert!(
        stopped["remedy"].to_string().contains("t_slow"),
        "{stopped}"
    );
    assert_eq!(
        stopped["nextCalls"][0]["arguments"]["operation"], "reindex",
        "{stopped}"
    );
    let there = rig.done("pg_index", build(30)).await;
    assert_eq!(there["check"]["has_passed"], false, "{there}");
    assert!(there["notes"].to_string().contains("invalid"), "{there}");
    let drop = stopped["nextCalls"][1].clone();
    assert_eq!(drop["arguments"]["operation"], "drop", "{stopped}");
    follow(&rig, &drop).await;
    rig.changed("pg_index", build(30)).await;
    rig.finish().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_approval_waits_for_no_reader_and_can_be_taken_back_until_it_is_used() {
    let Some(scratch) = support::scratch().await else {
        return;
    };
    let rig = plain(&scratch).await;
    let empty = rig.done("pg_approval", json!({"operation": "list"})).await;
    assert_eq!(empty["approvals"], json!([]), "{empty}");
    let folder = migrations(&[("0001_t.sql", "CREATE TABLE t (id int);")]);
    let plan = rig
        .done("pg_migration_plan", json!({"directory": folder.path()}))
        .await;
    let checksum = plan["pending_entries"][0]["checksum"].clone();
    let ask = json!({"operation": "request", "subject": "0001_t", "checksum": checksum});
    let asked = rig.changed("pg_approval", ask.clone()).await;
    let reader = scratch.client().await;
    reader
        .batch_execute("BEGIN; SELECT * FROM ownpg_approvals")
        .await
        .unwrap();
    let started = Instant::now();
    let scopes = ["ownpg:read", "ownpg:write", "ownpg:ddl"];
    let decide =
        |id: &Value, decision: &str| json!({"operation": "decide", "id": id, "decision": decision});
    let own = rig
        .failed("pg_approval", decide(&asked["id"], "approved"))
        .await;
    assert!(
        own["message"].to_string().contains("system user"),
        "over stdio no token exists: {own}"
    );
    let (is_done, approved) = rig
        .as_caller(
            caller("boss", &scopes),
            "pg_approval",
            decide(&asked["id"], "approved"),
        )
        .await;
    assert!(is_done, "{approved}");
    assert!(
        started.elapsed() < Duration::from_secs(3),
        "no lock was waited for"
    );
    reader.batch_execute("ROLLBACK").await.unwrap();
    let undo = &approved["undo"]["call"];
    assert_eq!(undo["arguments"]["decision"], "denied", "{approved}");
    follow(&rig, undo).await;
    let apply = |id: &Value| json!({"directory": folder.path(), "version": "0001_t", "approval_id": id, "confirm": true});
    let refused = rig.failed("pg_migration_apply", apply(&asked["id"])).await;
    assert!(
        refused["message"].to_string().contains("denied"),
        "{refused}"
    );
    let undo_request =
        json!({"operation": "request", "subject": "undo 0001_t", "checksum": checksum});
    let asked = rig.changed("pg_approval", undo_request).await;
    let (_, approved) = rig
        .as_caller(
            caller("boss", &scopes),
            "pg_approval",
            decide(&asked["id"], "approved"),
        )
        .await;
    assert_eq!(
        approved["nextCalls"][0]["tool"], "pg_migration_undo",
        "{approved}"
    );
    rig.finish().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_changed_a_missing_and_a_drifted_history_name_the_way_on() {
    let Some(scratch) = support::scratch().await else {
        return;
    };
    let rig = plain(&scratch).await;
    let folder = migrations(&[
        ("0001_a.sql", "CREATE TABLE a (id int);"),
        ("0002_b.sql", "CREATE TABLE b (id int);"),
        ("0002_b.down.sql", "DROP TABLE b;"),
    ]);
    let directory = json!({"directory": folder.path()});
    for version in ["0001_a", "0002_b"] {
        rig.done(
            "pg_migration_apply",
            json!({"directory": folder.path(), "version": version, "confirm": true}),
        )
        .await;
    }
    std::fs::write(
        folder.path().join("0001_a.sql"),
        "CREATE TABLE a2 (id int);",
    )
    .unwrap();
    std::fs::remove_file(folder.path().join("0002_b.sql")).unwrap();
    std::fs::write(folder.path().join("0003_c.sql"), "CREATE TABLE c (id int,").unwrap();
    std::fs::write(folder.path().join("0004_d.sql"), "CREATE TABLE d (id int);").unwrap();
    let status = rig.done("pg_migration_status", directory.clone()).await;
    assert!(offered(&status, "pg_migration_create"), "{status}");
    assert!(offered(&status, "pg_migration_undo"), "{status}");
    let plan = rig.done("pg_migration_plan", directory.clone()).await;
    let pending_entries = plan["pending_entries"].as_array().unwrap();
    assert_eq!(
        pending_entries.len(),
        2,
        "one bad file hides no other: {plan}"
    );
    assert!(pending_entries[0]["problem"].is_string(), "{plan}");
    assert!(pending_entries[1]["problem"].is_null(), "{plan}");
    let undone = rig
        .done(
            "pg_migration_undo",
            json!({"directory": folder.path(), "confirm": true}),
        )
        .await;
    assert!(undone["changed"].to_string().contains("0002_b"), "{undone}");
    scratch
        .client()
        .await
        .batch_execute("CREATE TABLE by_hand (id int)")
        .await
        .unwrap();
    let drift = rig.done("pg_migration_drift", directory).await;
    assert_eq!(drift["has_drifted"], true, "{drift}");
    assert!(offered(&drift, "pg_migration_create"), "{drift}");
    rig.finish().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_rehearsal_that_was_cut_off_shows_in_the_triage() {
    let Some(scratch) = support::scratch().await else {
        return;
    };
    let name = format!("ownpg_rehearsal_1_{}", std::process::id());
    scratch.at_the_end(format!("DROP DATABASE IF EXISTS {name} WITH (FORCE)"));
    scratch
        .client()
        .await
        .batch_execute(&format!("CREATE DATABASE {name}"))
        .await
        .unwrap();
    let rig = plain(&scratch).await;
    let found = rig.done("pg_triage", json!({"focus": "lifecycle"})).await;
    let check = found["checks"]
        .as_array()
        .unwrap()
        .iter()
        .find(|check| check["name"] == "left_rehearsals")
        .unwrap()
        .clone();
    assert_eq!(check["status"], "warn", "{found}");
    assert!(check["detail"].to_string().contains(&name), "{found}");
    assert!(offered(&found, "pg_database"), "{found}");
    assert!(has_database(&scratch, &name).await);
    rig.finish().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn damaged_files_in_the_data_folder_name_the_tool_that_mends_them() {
    let Some(scratch) = support::scratch().await else {
        return;
    };
    let output_folder = private_folder();
    let rig = rig(
        &scratch,
        Setup {
            flags: ownpg_core::config::FlagLayer {
                output_dir: Some(output_folder.path().to_path_buf()),
                ..ownpg_core::config::FlagLayer::default()
            },
            ..Setup::default()
        },
    )
    .await;
    let place = |name: &str| scratch.paths.data_dir.join(name);
    std::fs::write(place("masking.json"), "{ not json").unwrap();
    std::fs::write(place("backup-policy.json"), "{ not json").unwrap();
    let read = rig.failed("pg_run_query", json!({"sql": "SELECT 1"})).await;
    assert!(
        read["remedy"].to_string().contains("pg_masking_rules_set"),
        "{read}"
    );
    let dump = rig.done("pg_dump", json!({"file": "a.sql"})).await;
    assert!(
        dump["notes"].to_string().contains("cannot be read"),
        "{dump}"
    );
    let found = rig.done("pg_triage", json!({"focus": "lifecycle"})).await;
    assert!(
        found["notes"]
            .to_string()
            .contains("the backup policy was damaged"),
        "{found}"
    );
    assert!(!place("backup-policy.json").exists());
    rig.done(
        "pg_masking_rules_set",
        json!({"columns": [], "confirm": true}),
    )
    .await;
    rig.done("pg_run_query", json!({"sql": "SELECT 1"})).await;
    rig.finish().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_request_that_is_too_long_fails_alone_over_stdio() {
    use tokio::io::{AsyncBufReadExt as _, AsyncWriteExt as _, BufReader};
    let Some(scratch) = support::scratch().await else {
        return;
    };
    let rig = plain(&scratch).await;
    let (client_side, server_side) = tokio::io::duplex(1 << 20);
    let (server_read, server_write) = tokio::io::split(server_side);
    let task = tokio::spawn(ownpg_core::server::stdio::serve(
        std::sync::Arc::new(ownpg_core::server::stdio_front::StdioFront::of(
            std::sync::Arc::clone(rig.server()),
        )),
        server_read,
        server_write,
    ));
    let (client_read, mut client_write) = tokio::io::split(client_side);
    let mut lines = BufReader::new(client_read).lines();
    let request = |id: u32, sql: &str| {
        json!({
            "jsonrpc": "2.0", "id": id, "method": "tools/call",
            "params": {
                "_meta": {
                    "io.modelcontextprotocol/protocolVersion": "2026-07-28",
                    "io.modelcontextprotocol/clientCapabilities": {},
                    "io.modelcontextprotocol/clientInfo": {"name": "raw-test", "version": "0"}
                },
                "name": "pg_run_query", "arguments": {"sql": sql}
            }
        })
        .to_string()
    };
    let long = format!("SELECT '{}'", "x".repeat(17 * 1024 * 1024));
    let mut answers = Vec::new();
    for (id, sql) in [(1, "SELECT 1"), (2, long.as_str()), (3, "SELECT 3")] {
        let line = format!("{}\n", request(id, sql));
        client_write.write_all(line.as_bytes()).await.unwrap();
        let answer = tokio::time::timeout(Duration::from_secs(30), lines.next_line())
            .await
            .expect("an answer")
            .unwrap()
            .expect("the server still runs");
        answers.push(serde_json::from_str::<Value>(&answer).unwrap());
    }
    assert_eq!(answers[1]["id"], 2, "{}", answers[1]);
    assert!(answers[1]["error"].is_object(), "{}", answers[1]);
    assert_eq!(answers[2]["id"], 3, "{}", answers[2]);
    assert!(answers[2]["result"].is_object(), "{}", answers[2]);
    drop(client_write);
    drop(lines);
    task.await.unwrap().unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_busy_pool_is_ready_and_a_due_backup_offers_the_run_that_takes_it() {
    let Some(scratch) = support::scratch().await else {
        return;
    };
    let rig = rig(
        &scratch,
        Setup {
            environment: vec![
                ("OWNPG_POOL_SIZE", "1".to_owned()),
                ("OWNPG_CONNECT_TIMEOUT", "2".to_owned()),
            ],
            is_pooled: true,
            ..Setup::default()
        },
    )
    .await;
    let handle = rig.engine().begin_transaction("tester").await.unwrap();
    assert_eq!(rig.engine().readiness().await, Readiness::Busy);
    rig.engine().rollback(&handle.id, "tester").await.unwrap();
    assert_eq!(rig.engine().readiness().await, Readiness::Ready);
    rig.done(
        "pg_backup_policy_set",
        json!({"schedule_hours": 24, "keep": 2, "format": "custom"}),
    )
    .await;
    let backup_list = rig.done("pg_backup_list", json!({})).await;
    let folder = backup_list["directory"].as_str().unwrap();
    std::fs::write(std::path::Path::new(folder).join("notes.txt"), "no backup").unwrap();
    let found = rig.done("pg_triage", json!({"focus": "lifecycle"})).await;
    let call = found["nextCalls"]
        .as_array()
        .unwrap()
        .iter()
        .find(|call| call["tool"] == "pg_backup_run")
        .unwrap_or_else(|| panic!("no backup is offered: {found}"));
    assert_ne!(call["arguments"]["dry_run"], true, "{found}");
    rig.finish().await;
}
