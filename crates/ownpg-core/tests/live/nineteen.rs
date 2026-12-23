use crate::lifecycle::{Rig, plain};
use crate::superuser::there_and_back;
use crate::support;

use serde_json::{Value, json};

async fn rig_of_nineteen(scratch: &support::Scratch) -> Option<Rig> {
    if scratch.major().await < 19 {
        eprintln!("the server is older than PostgreSQL 19; its new statements are skipped");
        return None;
    }
    Some(plain(scratch).await)
}

async fn table_with_rows(rig: &Rig, database: &str) {
    rig.changed(
        "pg_table",
        json!({"operation": "create", "name": "t", "database": database, "columns": [
            {"name": "id", "data_type": "int", "primary_key": true},
            {"name": "note", "data_type": "text"}
        ]}),
    )
    .await;
    rig.changed(
        "pg_insert",
        json!({"table": "t", "database": database, "rows": [{"id": 2, "note": "two"}, {"id": 1, "note": null}]}),
    )
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_older_server_names_the_version_that_a_new_argument_needs() {
    let Some(scratch) = support::scratch().await else {
        return;
    };
    let rig = plain(&scratch).await;
    table_with_rows(&rig, &scratch.database).await;
    if scratch.major().await >= 19 {
        return;
    }
    for (tool, arguments) in [
        ("pg_vacuum", json!({"operation": "repack", "tables": ["t"]})),
        (
            "pg_copy",
            json!({"direction": "out", "table": "t", "format": "json"}),
        ),
        (
            "pg_explain",
            json!({"sql": "SELECT 1", "analyze": true, "io": true}),
        ),
        (
            "pg_insert",
            json!({"table": "t", "rows": [{"id": 1}], "on_conflict": "select", "conflict_columns": ["id"], "returning": ["*"]}),
        ),
        (
            "pg_publication",
            json!({"operation": "create", "name": "p", "for_all_sequences": true}),
        ),
    ] {
        let failed = rig.failed(tool, arguments).await;
        assert!(
            failed["message"].to_string().contains("19 or later"),
            "{failed}"
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_new_statements_run_through_the_tools_that_a_caller_knows() {
    let Some(scratch) = support::scratch().await else {
        return;
    };
    let Some(rig) = rig_of_nineteen(&scratch).await else {
        return;
    };
    table_with_rows(&rig, &scratch.database).await;

    for arguments in [
        json!({"operation": "repack", "tables": ["t"]}),
        json!({"operation": "repack", "tables": ["t"], "index": "t_pkey", "analyze": true}),
    ] {
        let rewritten = rig.done("pg_vacuum", arguments).await;
        assert!(
            rewritten["changed"].to_string().contains("rewrote"),
            "{rewritten}"
        );
    }
    let refused = rig
        .failed(
            "pg_vacuum",
            json!({"operation": "repack", "tables": ["t"], "full": true}),
        )
        .await;
    assert_eq!(refused["code"], "argument.invalid", "{refused}");

    let found = rig
        .changed(
            "pg_insert",
            json!({"table": "t", "rows": [{"id": 2, "note": "other"}, {"id": 3, "note": "three"}], "on_conflict": "select", "conflict_columns": ["id"], "returning": ["*"]}),
        )
        .await;
    assert_eq!(found["row_count"], 2, "{found}");
    assert!(found["rows"].to_string().contains("two"), "{found}");
    assert!(
        found["changed"].to_string().contains("inserted or found"),
        "{found}"
    );

    let rows = rig
        .done(
            "pg_copy",
            json!({"direction": "out", "table": "t", "format": "json"}),
        )
        .await;
    let first: Value =
        serde_json::from_str(rows["data"].as_str().unwrap().lines().next().unwrap()).unwrap();
    assert!(first["id"].is_number(), "{rows}");

    let plan = rig
        .done(
            "pg_explain",
            json!({"sql": "SELECT * FROM t", "analyze": true, "io": true}),
        )
        .await;
    assert_eq!(plan["analyzed"], true, "{plan}");

    let filled = rig
        .done(
            "pg_run_query",
            json!({"sql": "SELECT id, last_value(note) IGNORE NULLS OVER (ORDER BY id DESC ROWS BETWEEN UNBOUNDED PRECEDING AND CURRENT ROW) AS note FROM t ORDER BY id"}),
        )
        .await;
    assert_eq!(filled["rows"][0][1], "two", "{filled}");

    let position = rig
        .done(
            "pg_run_query",
            json!({"sql": "SELECT pg_current_wal_flush_lsn()::text AS lsn"}),
        )
        .await;
    let lsn = position["rows"][0][0].as_str().unwrap();
    let waited = rig
        .done(
            "pg_run_query",
            json!({"sql": format!("WAIT FOR LSN '{lsn}' WITH (MODE 'primary_flush', TIMEOUT '2s')")}),
        )
        .await;
    assert_eq!(waited["rows"][0][0], "success", "{waited}");

    let needs = rig.done("pg_vacuum_needs", json!({})).await;
    assert!(needs["rows"][0]["autovacuum_score"].is_number(), "{needs}");
    let wal = rig.done("pg_wal", json!({})).await;
    assert!(wal.to_string().contains("full page image bytes"), "{wal}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs a superuser on a throwaway server with wal_level logical"]
async fn sequences_and_a_foreign_server_replicate_between_two_databases() {
    let Some(scratch) = support::scratch().await else {
        return;
    };
    let Some(rig) = rig_of_nineteen(&scratch).await else {
        return;
    };
    table_with_rows(&rig, &scratch.database).await;
    rig.done(
        "pg_vacuum",
        json!({"operation": "repack", "tables": ["t"], "concurrently": true}),
    )
    .await;

    let source = scratch.other_database("source");
    rig.changed(
        "pg_database",
        json!({"operation": "create", "name": source}),
    )
    .await;
    table_with_rows(&rig, &source).await;
    rig.changed("pg_run_write", json!({"sql": "DELETE FROM t WHERE id > 0"}))
        .await;
    for database in [&source, &scratch.database] {
        for (tool, arguments) in [
            (
                "pg_sequence",
                json!({"operation": "create", "name": "numbers"}),
            ),
            (
                "pg_table",
                json!({"operation": "create", "name": "left_out", "columns": [{"name": "id", "data_type": "int", "primary_key": true}]}),
            ),
        ] {
            let mut arguments = arguments;
            arguments["database"] = json!(database);
            rig.changed(tool, arguments).await;
        }
    }
    rig.changed(
        "pg_run_write",
        json!({"sql": "SELECT setval('numbers', 41)", "database": source}),
    )
    .await;

    there_and_back(
        &rig,
        "pg_publication",
        json!({"operation": "create", "name": "only_numbers", "for_all_sequences": true, "database": source}),
    )
    .await;
    rig.changed(
        "pg_publication",
        json!({"operation": "create", "name": "everything", "for_all_tables": true, "for_all_sequences": true, "except_tables": ["left_out"], "database": source}),
    )
    .await;
    there_and_back(
        &rig,
        "pg_publication",
        json!({"operation": "set_all", "name": "everything", "for_all_tables": true, "database": source}),
    )
    .await;
    let shown = rig
        .done("pg_replication", json!({"database": source}))
        .await;
    let detail = shown["rows"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row.to_string().contains("\"everything\""))
        .unwrap_or_else(|| panic!("{shown}"))
        .to_string();
    assert!(detail.contains("all sequences"), "{detail}");
    assert!(detail.contains("except public.left_out"), "{detail}");
    assert!(!detail.contains("; public.left_out"), "{detail}");

    rig.changed(
        "pg_foreign_server",
        json!({"operation": "create", "name": "publisher", "options": {"host": scratch.host, "port": scratch.port.to_string(), "dbname": source}}),
    )
    .await;
    rig.changed(
        "pg_user_mapping",
        json!({"operation": "create", "server": "publisher", "user": scratch.user, "password": "hunter2-secret"}),
    )
    .await;
    let subscription = format!("{}_sub", scratch.database);
    let created = rig
        .changed(
            "pg_subscription",
            json!({"operation": "create", "name": subscription, "server": "publisher", "publications": ["everything"], "wal_receiver_timeout": "45s"}),
        )
        .await;
    assert!(!created.to_string().contains("hunter2"), "{created}");
    assert_eq!(
        created["details"]["sequences"]["numbers"], "ready",
        "{created}"
    );
    assert_eq!(
        created["details"]["tables"],
        json!({"t": "ready"}),
        "{created}"
    );
    let count = rig
        .done(
            "pg_run_query",
            json!({"sql": "SELECT last_value::int AS last, (SELECT count(*)::int FROM t) AS total FROM numbers"}),
        )
        .await;
    assert_eq!(count["rows"][0], json!([41, 2]), "{count}");

    rig.changed(
        "pg_run_write",
        json!({"sql": "SELECT setval('numbers', 99)", "database": source}),
    )
    .await;
    rig.changed(
        "pg_subscription",
        json!({"operation": "refresh_sequences", "name": subscription}),
    )
    .await;
    let again = rig
        .done(
            "pg_run_query",
            json!({"sql": "SELECT last_value::int AS last FROM numbers"}),
        )
        .await;
    assert_eq!(again["rows"][0][0], 99, "{again}");

    for change in [
        json!({"operation": "alter", "name": subscription, "wal_receiver_timeout": "50s"}),
        json!({"operation": "alter", "name": subscription, "max_retention_duration": "60000"}),
    ] {
        there_and_back(&rig, "pg_subscription", change).await;
    }
    let listed = rig
        .done("pg_subscription", json!({"operation": "list"}))
        .await;
    assert_eq!(listed["rows"][0]["server"], "publisher", "{listed}");
    assert_eq!(listed["rows"][0]["wal_receiver_timeout"], "45s", "{listed}");
    assert_eq!(listed["rows"][0]["sync_error_count"], 0, "{listed}");
    rig.changed(
        "pg_subscription",
        json!({"operation": "drop", "name": subscription, "confirm": true}),
    )
    .await;
    rig.finish().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn programs_older_than_the_server_are_named_with_the_way_out() {
    let Some(scratch) = support::scratch().await else {
        return;
    };
    let rig = plain(&scratch).await;
    let doctor = rig.done("pg_doctor", json!({})).await;
    let programs = doctor["host_programs"].as_array().unwrap();
    let dump = programs
        .iter()
        .find(|program| program["name"] == "pg_dump")
        .unwrap();
    let Some(note) = dump["note"].as_str() else {
        rig.changed("pg_dump", json!({"file": "a.sql"})).await;
        return;
    };
    assert!(note.contains("older than the server"), "{note}");
    let refused = rig.failed("pg_dump", json!({"file": "a.sql"})).await;
    assert_eq!(refused["code"], "subprocess.failed", "{refused}");
    assert!(
        refused["message"]
            .as_str()
            .unwrap()
            .contains("server version: "),
        "{refused}"
    );
    assert!(
        refused["remedy"].as_str().unwrap().contains("pg_bindir"),
        "{refused}"
    );
}
