use crate::calls::migrations;
use crate::lifecycle::{Setup, plain, rig};
use crate::support;

use std::time::Duration;

use serde_json::{Value, json};

fn notes(answer: &Value) -> String {
    answer["notes"].to_string()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn what_drops_nothing_runs_at_once_and_switching_row_security_off_asks() {
    let Some(scratch) = support::scratch().await else {
        return;
    };
    let role = format!("{}_reader", scratch.database);
    let client = scratch.client().await;
    client
        .batch_execute(
            "CREATE TABLE t (id int PRIMARY KEY); CREATE TABLE days (day int) PARTITION BY RANGE (day); \
             CREATE TABLE days_one PARTITION OF days FOR VALUES FROM (0) TO (10); CREATE TABLE u (id int PRIMARY KEY)",
        )
        .await
        .unwrap();
    let rig = plain(&scratch).await;
    let publication = scratch.other_database("pub");
    rig.changed(
        "pg_publication",
        json!({"operation": "create", "name": publication, "tables": ["t", "u"]}),
    )
    .await;
    for (tool, arguments, expected) in [
        (
            "pg_routine",
            json!({"operation": "create", "name": "one", "returns": "int", "language": "sql", "body": "SELECT 1"}),
            "",
        ),
        ("pg_vacuum", json!({"tables": ["t"], "full": true}), ""),
        ("pg_vacuum", json!({"tables": ["t"], "confirm": true}), ""),
        (
            "pg_table",
            json!({"operation": "set_unlogged", "name": "days_one"}),
            "empty after a crash",
        ),
        (
            "pg_table",
            json!({"operation": "detach_partition", "name": "days", "partition": "days_one"}),
            "keeps its rows",
        ),
        (
            "pg_policy",
            json!({"operation": "enable_rls", "table": "t"}),
            "",
        ),
        (
            "pg_publication",
            json!({"operation": "set_tables", "name": publication, "tables": ["t"]}),
            "stops replicating",
        ),
    ] {
        let answer = rig.changed(tool, arguments).await;
        assert!(notes(&answer).contains(expected), "{answer}");
    }
    let disable_rls = json!({"operation": "disable_rls", "table": "t"});
    let asked = rig.failed("pg_policy", disable_rls.clone()).await;
    assert_eq!(asked["code"], "confirmation.required", "{asked}");
    let is_enabled = rig
        .done(
            "pg_run_query",
            json!({"sql": "SELECT relrowsecurity FROM pg_class WHERE oid = 't'::regclass"}),
        )
        .await;
    assert_eq!(is_enabled["rows"][0][0], true, "{is_enabled}");
    let mut confirmed = disable_rls;
    confirmed["confirm"] = json!(true);
    let disabled = rig.changed("pg_policy", confirmed).await;
    assert!(notes(&disabled).contains("sees every row"), "{disabled}");
    rig.changed("pg_policy", json!({"operation": "force_rls", "table": "t"}))
        .await;
    let no_force_rls = json!({"operation": "no_force_rls", "table": "t"});
    let asked = rig.failed("pg_policy", no_force_rls.clone()).await;
    assert_eq!(asked["code"], "confirmation.required", "{asked}");
    let mut confirmed = no_force_rls;
    confirmed["confirm"] = json!(true);
    let unforced = rig.changed("pg_policy", confirmed).await;
    assert!(
        notes(&unforced).contains("owner of the table sees every row"),
        "{unforced}"
    );
    let everything = rig
        .failed(
            "pg_publication",
            json!({"operation": "create", "name": "everything", "for_all_tables": true}),
        )
        .await;
    assert_eq!(everything["code"], "privilege.missing", "{everything}");
    let template = rig
        .failed(
            "pg_privileges",
            json!({"operation": "apply_template", "name": role, "template": "read_only"}),
        )
        .await;
    assert_eq!(template["sqlstate"], "42704", "{template}");
    rig.finish().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_body_nobody_can_read_asks_only_where_it_cannot_be_rolled_back() {
    let Some(scratch) = support::scratch().await else {
        return;
    };
    scratch
        .client()
        .await
        .batch_execute("CREATE TABLE t (id int); INSERT INTO t VALUES (1); CREATE PROCEDURE empty_it() LANGUAGE sql AS 'DELETE FROM t'")
        .await
        .unwrap();
    let rig = plain(&scratch).await;
    for sql in ["DO $$ BEGIN DELETE FROM t; END $$", "CALL empty_it()"] {
        let asked = rig.failed("pg_run_write", json!({ "sql": sql })).await;
        assert_eq!(asked["code"], "confirmation.required", "{asked}");
        let begun = rig
            .done("pg_transaction", json!({"operation": "begin"}))
            .await;
        let handle = begun["handle"]["id"].as_str().unwrap();
        rig.done("pg_run_write", json!({"sql": sql, "transaction": handle}))
            .await;
        let every_row = rig
            .failed(
                "pg_run_write",
                json!({"sql": "DELETE FROM t", "transaction": handle}),
            )
            .await;
        assert_eq!(every_row["code"], "confirmation.required", "{every_row}");
        rig.done(
            "pg_transaction",
            json!({"operation": "rollback", "handle": handle}),
        )
        .await;
        let kept = rig
            .done("pg_count", json!({"table": "t", "exact": true}))
            .await;
        assert_eq!(kept["row_count"], 1, "{kept}");
    }
    rig.finish().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_migration_asks_only_for_what_it_drops() {
    let Some(scratch) = support::scratch().await else {
        return;
    };
    let rig = plain(&scratch).await;
    let folder = migrations(&[
        (
            "0001_people.sql",
            "CREATE TABLE people (id int); INSERT INTO people VALUES (1);",
        ),
        (
            "0001_people.down.sql",
            "ALTER TABLE people RENAME TO old_people;",
        ),
        (
            "0002_gone.sql",
            "CREATE TABLE a (id int); DROP TABLE people;",
        ),
        ("0002_gone.down.sql", "DROP TABLE a;"),
    ]);
    let migration_arguments =
        |version: &str| json!({"directory": folder.path(), "version": version});
    rig.changed("pg_migration_apply", migration_arguments("0001_people"))
        .await;
    let mut planned = migration_arguments("0002_gone");
    planned["dry_run"] = json!(true);
    let planned = rig.done("pg_migration_apply", planned).await;
    assert!(
        notes(&planned).contains("DROP removes an object"),
        "{planned}"
    );
    let asked = rig
        .failed("pg_migration_apply", migration_arguments("0002_gone"))
        .await;
    assert_eq!(asked["code"], "confirmation.required", "{asked}");
    assert!(asked["message"].to_string().contains("DROP"), "{asked}");
    let undone = rig
        .changed("pg_migration_undo", json!({"directory": folder.path()}))
        .await;
    assert_eq!(undone["changed"], "undid 0001_people", "{undone}");
    rig.finish().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_backup_run_asks_only_when_it_deletes_an_older_backup() {
    let Some(scratch) = support::scratch().await else {
        return;
    };
    scratch
        .client()
        .await
        .batch_execute("CREATE TABLE t (id int)")
        .await
        .unwrap();
    let rig = plain(&scratch).await;
    rig.changed(
        "pg_backup_policy_set",
        json!({"schedule_hours": 24, "keep": 1, "format": "custom"}),
    )
    .await;
    let first = rig.changed("pg_backup_run", json!({})).await;
    let name = std::path::Path::new(first["file"].as_str().unwrap())
        .file_name()
        .unwrap()
        .to_string_lossy()
        .into_owned();
    rig.done("pg_restore_rehearsal", json!({"file": name}))
        .await;
    let planned = rig.done("pg_backup_run", json!({"dry_run": true})).await;
    assert!(notes(&planned).contains(&name), "{planned}");
    let asked = rig.failed("pg_backup_run", json!({})).await;
    assert_eq!(asked["code"], "confirmation.required", "{asked}");
    assert!(asked["message"].to_string().contains(&name), "{asked}");
    let second = rig.changed("pg_backup_run", json!({"confirm": true})).await;
    assert_eq!(second["pruned"], 1, "{second}");
    rig.finish().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_notification_goes_out_and_a_sleep_ends_with_the_statement_time() {
    let Some(scratch) = support::scratch().await else {
        return;
    };
    let mut config: tokio_postgres::Config = support::maintenance_dsn().unwrap().parse().unwrap();
    config.dbname(&scratch.database);
    let (listener, mut connection) = config.connect(tokio_postgres::NoTls).await.unwrap();
    let (sender, mut heard) = tokio::sync::mpsc::unbounded_channel();
    tokio::spawn(async move {
        while let Some(Ok(message)) =
            futures_util::future::poll_fn(|context| connection.poll_message(context)).await
        {
            if let tokio_postgres::AsyncMessage::Notification(note) = message {
                let _ = sender.send(note.payload().to_owned());
            }
        }
    });
    listener.batch_execute("LISTEN jobs").await.unwrap();
    let rig = rig(
        &scratch,
        Setup {
            environment: vec![("OWNPG_STATEMENT_TIMEOUT", "1".to_owned())],
            ..Setup::default()
        },
    )
    .await;
    for sql in [
        "NOTIFY jobs, 'one'",
        "SELECT pg_notify('jobs', 'two')",
        "LISTEN jobs",
        "UNLISTEN jobs",
    ] {
        rig.changed("pg_run_write", json!({ "sql": sql })).await;
    }
    let left = rig
        .done(
            "pg_run_query",
            json!({"sql": "SELECT count(*) FROM pg_listening_channels()"}),
        )
        .await;
    assert_eq!(left["rows"][0][0], 0, "{left}");
    for expected in ["one", "two"] {
        let payload = tokio::time::timeout(Duration::from_secs(10), heard.recv())
            .await
            .unwrap();
        assert_eq!(payload.as_deref(), Some(expected));
    }
    let slept = rig
        .done("pg_run_query", json!({"sql": "SELECT pg_sleep(0.05)"}))
        .await;
    assert_eq!(slept["row_count"], 1, "{slept}");
    let stopped = rig
        .failed("pg_run_query", json!({"sql": "SELECT pg_sleep(20)"}))
        .await;
    assert_eq!(stopped["sqlstate"], "57014", "{stopped}");
    rig.finish().await;
}
