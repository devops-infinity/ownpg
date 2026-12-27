use crate::calls::migrations;
use crate::lifecycle::{Rig, Setup, caller, plain, rig};
use crate::support;

use ownpg_core::identity::Principal;
use serde_json::{Value, json};

const WRITER_SCOPES: [&str; 3] = ["ownpg:read", "ownpg:write", "ownpg:ddl"];

fn text(value: &Value) -> String {
    value.to_string()
}

fn tester() -> Principal {
    Principal::local(Some("tester"))
}

async fn send(rig: &Rig, call: &Value) -> (bool, Value) {
    let mut arguments = call["arguments"].clone();
    if call["tool"] != "pg_approval" && call["tool"] != "pg_migration_status" {
        arguments["confirm"] = json!(true);
    }
    rig.as_caller(tester(), call["tool"].as_str().unwrap(), arguments)
        .await
}

fn call_with<'a>(answer: &'a Value, name: &str, value: &str) -> &'a Value {
    answer["nextCalls"]
        .as_array()
        .into_iter()
        .flatten()
        .find(|call| call["arguments"][name] == value)
        .unwrap_or_else(|| panic!("no call with {name} {value}: {answer}"))
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn two_servers_undo_one_version_once() {
    let Some(scratch) = support::scratch().await else {
        return;
    };
    let (first, second) = (plain(&scratch).await, plain(&scratch).await);
    let folder = migrations(&[
        (
            "0001_prices.sql",
            "CREATE TABLE prices (amount int); INSERT INTO prices VALUES (1);",
        ),
        ("0002_cents.sql", "SELECT 1;"),
        (
            "0002_cents.down.sql",
            "UPDATE prices SET amount = amount * 100 WHERE amount > 0; DO $$ BEGIN PERFORM pg_sleep(0.7); END $$;",
        ),
    ]);
    for version in ["0001_prices", "0002_cents"] {
        first
            .changed(
                "pg_migration_apply",
                json!({"directory": folder.path(), "version": version, "confirm": true}),
            )
            .await;
    }
    let undo = json!({"directory": folder.path(), "version": "0002_cents", "confirm": true});
    let (one, two) = tokio::join!(
        first.as_caller(tester(), "pg_migration_undo", undo.clone()),
        second.as_caller(tester(), "pg_migration_undo", undo),
    );
    assert_ne!(
        one.0, two.0,
        "one undoes it, one is refused: {one:?} {two:?}"
    );
    let refused = if one.0 { &two.1 } else { &one.1 };
    assert_eq!(refused["code"], "argument.invalid", "{refused}");
    assert_eq!(
        refused["nextCalls"][0]["tool"], "pg_migration_status",
        "{refused}"
    );
    let amount: i32 = scratch
        .client()
        .await
        .query_one("SELECT amount FROM prices", &[])
        .await
        .unwrap()
        .get(0);
    assert_eq!(amount, 100, "the undo file ran once");
    first.finish().await;
    second.finish().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn two_servers_run_a_file_outside_a_transaction_once() {
    let Some(scratch) = support::scratch().await else {
        return;
    };
    let client = scratch.client().await;
    client
        .batch_execute(
            "CREATE TABLE people (id int); INSERT INTO people SELECT generate_series(1, 1000)",
        )
        .await
        .unwrap();
    let (first, second) = (plain(&scratch).await, plain(&scratch).await);
    let folder = migrations(&[(
        "0001_index.sql",
        "CREATE INDEX CONCURRENTLY ON people (id);",
    )]);
    let apply = json!({"directory": folder.path(), "version": "0001_index", "confirm": true});
    let (one, two) = tokio::join!(
        first.as_caller(tester(), "pg_migration_apply", apply.clone()),
        second.as_caller(tester(), "pg_migration_apply", apply),
    );
    assert!(one.0 || two.0, "{one:?} {two:?}");
    for (is_done, answer) in [&one, &two] {
        if !is_done {
            assert_eq!(answer["code"], "argument.invalid", "{answer}");
        }
    }
    let row = client
        .query_one(
            "SELECT (SELECT count(*) FROM pg_indexes WHERE tablename = 'people'), (SELECT string_agg(state, ',') FROM ownpg_migrations)",
            &[],
        )
        .await
        .unwrap();
    assert_eq!(row.get::<_, i64>(0), 1, "the file ran once");
    assert_eq!(row.get::<_, String>(1), "applied");
    first.finish().await;
    second.finish().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_undo_call_of_a_version_undoes_no_other_one() {
    let Some(scratch) = support::scratch().await else {
        return;
    };
    let rig = plain(&scratch).await;
    let folder = migrations(&[
        ("0001_a.sql", "CREATE TABLE a (id int);"),
        ("0001_a.down.sql", "DROP TABLE a;"),
        ("0002_b.sql", "CREATE TABLE b (id int);"),
        ("0002_b.down.sql", "DROP TABLE b;"),
    ]);
    let apply = |version: &str| json!({"directory": folder.path(), "version": version});
    let first = rig.changed("pg_migration_apply", apply("0001_a")).await;
    rig.changed("pg_migration_apply", apply("0002_b")).await;
    let undo_first = first["undo"]["call"].clone();
    assert_eq!(undo_first["arguments"]["version"], "0001_a", "{first}");
    let (is_done, refused) = send(&rig, &undo_first).await;
    assert!(!is_done, "{refused}");
    assert!(text(&refused["message"]).contains("0002_b"), "{refused}");
    let undo_last = json!({"directory": folder.path(), "version": "0002_b", "confirm": true});
    let undone = rig.changed("pg_migration_undo", undo_last.clone()).await;
    assert_eq!(undone["changed"], "undid 0002_b", "{undone}");
    let repeated = rig.failed("pg_migration_undo", undo_last).await;
    assert!(
        text(&repeated["message"]).contains("nothing ran"),
        "{repeated}"
    );
    let status = rig
        .done("pg_migration_status", json!({"directory": folder.path()}))
        .await;
    assert_eq!(status["applied"], 1, "{status}");
    let asked = rig
        .failed("pg_migration_undo", json!({"directory": folder.path()}))
        .await;
    assert_eq!(asked["code"], "confirmation.required", "{asked}");
    assert!(
        text(&asked["remedy"]).contains("version: 0001_a"),
        "{asked}"
    );
    rig.finish().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_run_that_was_cut_off_shows_as_unfinished_with_both_ways_on() {
    let Some(scratch) = support::scratch().await else {
        return;
    };
    let client = scratch.client().await;
    client
        .batch_execute("CREATE TABLE people (id int, email text)")
        .await
        .unwrap();
    let rig = plain(&scratch).await;
    let folder = migrations(&[
        (
            "0001_a.sql",
            "CREATE INDEX CONCURRENTLY by_id ON people (id);",
        ),
        ("0001_a.down.sql", "DROP INDEX CONCURRENTLY by_id;"),
        (
            "0002_b.sql",
            "CREATE INDEX CONCURRENTLY by_email ON people (email);",
        ),
    ]);
    let directory = json!({"directory": folder.path()});
    let apply = |version: &str| json!({"directory": folder.path(), "version": version});
    rig.changed("pg_migration_apply", apply("0001_a")).await;
    let cut_off = async |version: &str, state: &str| {
        client
            .execute(
                "UPDATE ownpg_migrations SET state = $2, started_at = now() WHERE version = $1",
                &[&version, &state],
            )
            .await
            .unwrap();
    };
    cut_off("0001_a", "applying").await;
    let status = rig.done("pg_migration_status", directory.clone()).await;
    assert_eq!(status["unfinished"], 1, "{status}");
    assert_eq!(status["files"][0]["state"], "unfinished", "{status}");
    let refused = rig.failed("pg_migration_apply", apply("0001_a")).await;
    assert_eq!(refused["code"], "argument.invalid", "{refused}");
    let refused_undo = rig.failed("pg_migration_undo", directory.clone()).await;
    assert_eq!(refused_undo["code"], "argument.invalid", "{refused_undo}");
    let drift = rig.done("pg_migration_drift", directory.clone()).await;
    assert!(text(&drift["note"]).contains("never finished"), "{drift}");
    let (is_done, marked) = send(&rig, call_with(&status, "unfinished", "mark_applied")).await;
    assert!(is_done, "{marked}");
    assert_eq!(marked["check"]["has_passed"], true, "{marked}");
    let settled = rig.done("pg_migration_status", directory.clone()).await;
    assert_eq!(settled["applied"], 1, "{settled}");

    cut_off("0001_a", "applying").await;
    client.batch_execute("DROP INDEX by_id").await.unwrap();
    let status = rig.done("pg_migration_status", directory.clone()).await;
    let (is_done, again) = send(&rig, call_with(&status, "unfinished", "run_again")).await;
    assert!(is_done, "{again}");
    assert_eq!(again["check"]["has_passed"], true, "{again}");

    rig.changed("pg_migration_apply", apply("0002_b")).await;
    cut_off("0001_a", "undoing").await;
    let status = rig.done("pg_migration_status", directory.clone()).await;
    let (is_done, undone) = send(&rig, call_with(&status, "unfinished", "run_again")).await;
    assert!(is_done, "an older unfinished undo can go on: {undone}");
    let status = rig.done("pg_migration_status", directory.clone()).await;
    assert_eq!(status["files"][0]["state"], "pending", "{status}");
    cut_off("0002_b", "undoing").await;
    let status = rig.done("pg_migration_status", directory.clone()).await;
    let (is_done, marked) = send(&rig, call_with(&status, "unfinished", "mark_undone")).await;
    assert!(is_done, "no undo file is needed: {marked}");
    let status = rig.done("pg_migration_status", directory).await;
    assert_eq!(
        (&status["applied"], &status["unfinished"]),
        (&json!(0), &json!(0))
    );
    rig.finish().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_file_that_stopped_halfway_is_unfinished_and_a_clean_stop_leaves_no_mark() {
    let Some(scratch) = support::scratch().await else {
        return;
    };
    let client = scratch.client().await;
    client
        .batch_execute("CREATE TABLE people (id int, email text); INSERT INTO people VALUES (1, 'x'), (2, 'x')")
        .await
        .unwrap();
    let rig = plain(&scratch).await;
    let folder = migrations(&[
        (
            "0001_half.sql",
            "CREATE INDEX CONCURRENTLY by_id ON people (id); CREATE UNIQUE INDEX CONCURRENTLY by_email ON people (email);",
        ),
        (
            "0002_none.sql",
            "CREATE INDEX CONCURRENTLY nowhere_id ON nowhere (id);",
        ),
    ]);
    let apply = |version: &str| json!({"directory": folder.path(), "version": version});
    let stopped = rig.failed("pg_migration_apply", apply("0001_half")).await;
    assert!(text(&stopped["remedy"]).contains("unfinished"), "{stopped}");
    call_with(&stopped, "unfinished", "run_again");
    rig.failed("pg_migration_apply", apply("0002_none")).await;
    let status = rig
        .done("pg_migration_status", json!({"directory": folder.path()}))
        .await;
    assert_eq!(status["files"][0]["state"], "unfinished", "{status}");
    assert_eq!(status["files"][1]["state"], "pending", "{status}");
    rig.finish().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_lock_that_was_in_the_way_does_not_ask_to_correct_the_file() {
    let Some(scratch) = support::scratch().await else {
        return;
    };
    let blocker = scratch.client().await;
    blocker
        .batch_execute("CREATE TABLE held (id int)")
        .await
        .unwrap();
    blocker
        .batch_execute("BEGIN; LOCK TABLE held IN ACCESS EXCLUSIVE MODE")
        .await
        .unwrap();
    let rig = plain(&scratch).await;
    let folder = migrations(&[
        ("0001_first.sql", "SELECT 1;"),
        (
            "0002_held.sql",
            "SET LOCAL lock_timeout = '200ms'; ALTER TABLE held ADD COLUMN a int;",
        ),
    ]);
    let apply = json!({"directory": folder.path(), "version": "0002_held"});
    let waited = rig.failed("pg_migration_apply", apply.clone()).await;
    assert_eq!(waited["sqlstate"], "55P03", "{waited}");
    let remedy = text(&waited["remedy"]);
    assert!(remedy.contains("nothing of it took effect"), "{remedy}");
    assert!(!remedy.contains("correct the file"), "{remedy}");
    blocker.batch_execute("ROLLBACK").await.unwrap();
    let applied = rig.changed("pg_migration_apply", apply).await;
    assert!(
        text(&applied["notes"]).contains("still pending: 0001_first"),
        "{applied}"
    );
    rig.finish().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_approval_names_its_next_step_in_every_state() {
    let Some(scratch) = support::scratch().await else {
        return;
    };
    let rig = rig(
        &scratch,
        Setup {
            environment: vec![("OWNPG_REQUIRE_MIGRATION_APPROVAL", "true".to_owned())],
            ..Setup::default()
        },
    )
    .await;
    let folder = migrations(&[
        ("0001_t.sql", "CREATE TABLE t (id int);"),
        ("0001_t.down.sql", "DROP TABLE t;"),
    ]);
    let apply = |id: &Value, dry_run: bool| json!({"directory": folder.path(), "version": "0001_t", "approval_id": id, "dry_run": dry_run});
    let none = json!("");
    let planned = rig.done("pg_migration_apply", apply(&none, true)).await;
    assert!(
        text(&planned["notes"]).contains("needs an approval"),
        "{planned}"
    );
    let request = call_with(&planned, "operation", "request").clone();
    let unknown = rig
        .failed("pg_migration_apply", apply(&json!("nobody"), false))
        .await;
    call_with(&unknown, "operation", "request");

    let (_, asked) = send(&rig, &request).await;
    assert_eq!(asked["state"], "pending", "{asked}");
    assert!(!text(&asked["nextCalls"]).contains("approved"), "{asked}");
    let id = asked["id"].clone();
    assert!(
        text(&asked["notes"]).contains(id.as_str().unwrap()),
        "{asked}"
    );
    let pending = rig.failed("pg_migration_apply", apply(&id, false)).await;
    assert!(
        text(&pending["message"]).contains("is pending"),
        "{pending}"
    );
    call_with(&pending, "operation", "list");
    let own_list = rig.done("pg_approval", json!({"operation": "list"})).await;
    assert!(own_list["nextCalls"].is_null(), "{own_list}");
    assert!(
        own_list["approvals"][0]["waiting_for"].is_string(),
        "{own_list}"
    );
    let (_, offered) = rig
        .as_caller(
            caller("boss", &WRITER_SCOPES),
            "pg_approval",
            json!({"operation": "list"}),
        )
        .await;
    call_with(&offered, "decision", "denied");
    let approve = call_with(&offered, "decision", "approved").clone();
    let (is_done, approved) = rig
        .as_caller(
            caller("boss", &WRITER_SCOPES),
            "pg_approval",
            approve["arguments"].clone(),
        )
        .await;
    assert!(is_done, "{approved}");
    assert!(
        text(&approved["notes"]).contains("pg_migration_apply"),
        "{approved}"
    );
    let fits = rig.done("pg_migration_apply", apply(&id, true)).await;
    assert_eq!(fits["approval"], id, "{fits}");
    rig.changed("pg_migration_apply", apply(&id, false)).await;

    let undo = |id: &Value, dry_run: bool| json!({"directory": folder.path(), "version": "0001_t", "approval_id": id, "confirm": true, "dry_run": dry_run});
    let planned = rig.done("pg_migration_undo", undo(&none, true)).await;
    assert!(
        text(&planned["notes"]).contains("needs an approval"),
        "{planned}"
    );
    let request = call_with(&planned, "operation", "request").clone();
    assert_eq!(request["arguments"]["subject"], "undo 0001_t", "{planned}");
    let used = rig.failed("pg_migration_undo", undo(&id, false)).await;
    call_with(&used, "subject", "undo 0001_t");
    let (_, asked) = send(&rig, &request).await;
    let deny = json!({"operation": "decide", "id": asked["id"], "decision": "denied"});
    rig.changed("pg_approval", deny).await;
    let denied = rig
        .failed("pg_migration_undo", undo(&asked["id"], false))
        .await;
    assert!(text(&denied["message"]).contains("is denied"), "{denied}");
    call_with(&denied, "operation", "request");
    let bare = rig
        .changed(
            "pg_approval",
            json!({"operation": "request", "subject": "0002_u"}),
        )
        .await;
    assert!(text(&bare["notes"]).contains("names no checksum"), "{bare}");
    let (_, no_scope) = rig
        .as_caller(
            caller("ddl-only", &["ownpg:read", "ownpg:ddl"]),
            "pg_migration_undo",
            undo(&none, false),
        )
        .await;
    assert_eq!(no_scope["code"], "approval.required", "{no_scope}");
    assert!(
        text(&no_scope["remedy"]).contains("ownpg:write"),
        "{no_scope}"
    );
    rig.finish().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_older_table_in_another_database_blocks_nothing() {
    let Some(scratch) = support::scratch().await else {
        return;
    };
    let rig = plain(&scratch).await;
    let name = scratch.other_database("older");
    rig.changed("pg_database", json!({"operation": "create", "name": name}))
        .await;
    scratch
        .client_of(&name)
        .await
        .batch_execute(
            "CREATE TABLE ownpg_migrations (version text PRIMARY KEY, checksum text NOT NULL, applied_at timestamptz NOT NULL DEFAULT now(), fingerprint text NOT NULL, approval_id text NOT NULL DEFAULT '', is_in_transaction boolean NOT NULL DEFAULT true); \
             INSERT INTO ownpg_migrations (version, checksum, fingerprint) VALUES ('0000_old', 'a', 'b')",
        )
        .await
        .unwrap();
    let folder = migrations(&[("0001_t.sql", "CREATE TABLE t (id int);")]);
    let place = json!({"directory": folder.path(), "database": name});
    let status = rig.done("pg_migration_status", place.clone()).await;
    let note = text(&status["note"]);
    assert!(note.contains("nothing has to be done"), "{note}");
    assert!(!note.contains("pg_doctor"), "{note}");
    assert_eq!(status["unfinished"], 0, "{status}");
    let mut apply = place.clone();
    apply["version"] = json!("0001_t");
    rig.changed("pg_migration_apply", apply).await;
    let status = rig.done("pg_migration_status", place).await;
    assert!(
        !text(&status["note"]).contains("earlier release"),
        "{status}"
    );
    assert_eq!(
        (&status["applied"], &status["missing"]),
        (&json!(1), &json!(1))
    );
    rig.finish().await;
}
