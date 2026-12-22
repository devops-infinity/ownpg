use crate::lifecycle::plain;
use crate::support;

use serde_json::json;

const PEOPLE: &str = "CREATE SCHEMA extra; CREATE TABLE people (id int PRIMARY KEY, email text); INSERT INTO people VALUES (1, 'ann'), (2, 'bob'); CREATE TABLE extra.notes (id int PRIMARY KEY, note text); INSERT INTO extra.notes VALUES (1, 'x')";

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_whole_database_goes_into_a_new_one_from_every_kind_of_dump() {
    let Some(scratch) = support::scratch().await else {
        return;
    };
    scratch.client().await.batch_execute(PEOPLE).await.unwrap();
    let rig = plain(&scratch).await;
    for (format, file) in [("custom", "whole.dump"), ("plain", "whole.sql")] {
        let dumped = rig
            .changed(
                "pg_dump",
                json!({"file": file, "format": format, "whole_database": true}),
            )
            .await;
        assert!(dumped["nextCalls"][0]["tool"].is_string(), "{dumped}");
        let name = scratch.other_database(&format!("from_{format}"));
        let restored = rig
            .changed("pg_restore", json!({"file": file, "new_database": name}))
            .await;
        assert_eq!(
            restored["undo"]["call"]["tool"], "pg_database",
            "{restored}"
        );
        let notes = rig
            .done(
                "pg_run_query",
                json!({"sql": "SELECT note FROM extra.notes", "database": name}),
            )
            .await;
        assert_eq!(notes["row_count"], 1, "{notes}");
        let refused = rig
            .failed("pg_restore", json!({"file": file, "new_database": name}))
            .await;
        assert_eq!(refused["code"], "argument.invalid");
        rig.undo(&restored).await;
    }
    let part = scratch.other_database("part");
    rig.changed(
        "pg_restore",
        json!({"file": "whole.dump", "new_database": part, "schemas": ["extra"]}),
    )
    .await;
    let people = rig
        .failed(
            "pg_run_query",
            json!({"sql": "SELECT * FROM public.people", "database": part}),
        )
        .await;
    assert_eq!(people["sqlstate"], "42P01", "{people}");
    rig.finish().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn tables_go_into_another_database_with_equal_counts() {
    let Some(scratch) = support::scratch().await else {
        return;
    };
    scratch.client().await.batch_execute(PEOPLE).await.unwrap();
    let rig = plain(&scratch).await;
    let name = scratch.other_database("copied");
    let dry = rig
        .done(
            "pg_copy_objects",
            json!({"to_database": name, "tables": ["people"], "dry_run": true}),
        )
        .await;
    assert_eq!(dry["dry_run"], true);
    let copied = rig
        .changed(
            "pg_copy_objects",
            json!({"to_database": name, "tables": ["people"]}),
        )
        .await;
    assert_eq!(copied["details"]["copied"]["people"], 2, "{copied}");
    let again = json!({"to_database": name, "tables": ["people"]});
    let refused = rig.failed("pg_copy_objects", again).await;
    assert_eq!(refused["code"], "argument.invalid");
    let asked = rig
        .failed(
            "pg_copy_objects",
            json!({"to_database": name, "tables": ["people"], "clean": true}),
        )
        .await;
    assert_eq!(asked["code"], "confirmation.required", "{asked}");
    rig.changed(
        "pg_copy_objects",
        json!({"to_database": name, "tables": ["people"], "clean": true, "confirm": true}),
    )
    .await;
    rig.undo(&copied).await;
    rig.finish().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_upgrade_is_planned_with_typed_calls_and_checked_afterwards() {
    let Some(scratch) = support::scratch().await else {
        return;
    };
    let rig = plain(&scratch).await;
    let plan = rig.done("pg_upgrade", json!({"operation": "plan"})).await;
    let ways: Vec<&serde_json::Value> = plan["rows"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|row| row.get("way").is_some())
        .collect();
    assert_eq!(ways.len(), 2, "{plan}");
    for way in ways {
        let steps = way["steps"].as_array().unwrap();
        assert!(steps.len() > 5, "{way}");
        for step in steps {
            assert!(step["step"].is_string());
            assert_eq!(
                step["done_by"] == "tool",
                step.get("call").is_some(),
                "{step}"
            );
        }
        assert!(
            steps.iter().any(|step| step["done_by"] == "user"
                && step["command"]
                    .as_str()
                    .is_some_and(|command| command.contains("pg_ctl"))),
            "{way}"
        );
    }
    let after = rig.done("pg_upgrade", json!({"operation": "verify"})).await;
    assert_eq!(after["rows"][0]["check"], "version", "{after}");
    let same = rig
        .failed(
            "pg_upgrade",
            json!({"operation": "transfer", "new_port": scratch.port.to_string()}),
        )
        .await;
    assert!(
        same["message"].as_str().unwrap().contains("connected to"),
        "{same}"
    );
    let status = rig
        .done("pg_recovery", json!({"operation": "status"}))
        .await;
    assert!(status["rows"][0].get("archive_mode").is_some(), "{status}");
    rig.finish().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_dry_run_of_each_new_tool_shows_the_statement_and_never_a_password() {
    let Some(scratch) = support::scratch().await else {
        return;
    };
    scratch.client().await.batch_execute(PEOPLE).await.unwrap();
    let rig = plain(&scratch).await;
    for (tool, arguments, part) in [
        (
            "pg_subscription",
            json!({"operation": "create", "name": "s", "host": "127.0.0.1", "port": "1", "dbname": "x", "user": "u", "password": "hunter2", "publications": ["p"], "dry_run": true}),
            "CREATE SUBSCRIPTION",
        ),
        (
            "pg_replication_slot",
            json!({"operation": "create", "name": "one_slot", "kind": "physical", "dry_run": true}),
            "pg_create_physical_replication_slot",
        ),
        (
            "pg_foreign_server",
            json!({"operation": "create", "name": "far", "wrapper": "postgres_fdw", "options": {"host": "db2"}, "dry_run": true}),
            "CREATE SERVER",
        ),
        (
            "pg_tablespace",
            json!({"operation": "create", "name": "fast", "location": "/nowhere/fast", "dry_run": true}),
            "CREATE TABLESPACE",
        ),
        (
            "pg_statistics",
            json!({"operation": "create", "name": "st", "table": "people", "columns": ["id", "email"], "dry_run": true}),
            "CREATE STATISTICS",
        ),
    ] {
        let dry = rig.done(tool, arguments).await;
        assert_eq!(dry["dry_run"], true, "{tool}: {dry}");
        assert!(dry["sql"].as_str().unwrap().contains(part), "{tool}: {dry}");
        assert!(!dry.to_string().contains("hunter2"), "{tool}: {dry}");
    }
    let refused = rig
        .failed(
            "pg_subscription",
            json!({"operation": "create", "name": "s", "connection": "host=127.0.0.1 port=1 dbname=x user=u password=hunter2", "publications": ["p"]}),
        )
        .await;
    assert!(!refused.to_string().contains("hunter2"), "{refused}");
    let made = rig
        .changed(
            "pg_statistics",
            json!({"operation": "create", "name": "st", "table": "people", "columns": ["id", "email"]}),
        )
        .await;
    rig.undo(&made).await;
    for line in rig.audit_lines() {
        assert!(!line.to_string().contains("hunter2"), "{line}");
    }
    rig.finish().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_published_table_restores_in_parts_and_in_a_rehearsal() {
    let Some(scratch) = support::scratch().await else {
        return;
    };
    let rig = plain(&scratch).await;
    rig.changed(
        "pg_table",
        json!({"operation": "create", "name": "t", "columns": [{"name": "id", "data_type": "int"}]}),
    )
    .await;
    let published = rig
        .changed(
            "pg_publication",
            json!({"operation": "create", "name": "out", "tables": ["t"]}),
        )
        .await;
    assert_eq!(published["undo"]["call"]["arguments"]["name"], "out");
    rig.changed(
        "pg_dump",
        json!({"file": "whole.dump", "format": "custom", "whole_database": true}),
    )
    .await;
    let rehearsed = rig
        .changed("pg_restore_rehearsal", json!({"file": "whole.dump"}))
        .await;
    assert_eq!(rehearsed["is_restored"], true, "{rehearsed}");
    let part = scratch.other_database("part");
    let restored = rig
        .changed(
            "pg_restore",
            json!({"file": "whole.dump", "new_database": part, "schemas": ["public"]}),
        )
        .await;
    assert!(
        restored["notes"].to_string().contains("publications"),
        "{restored}"
    );
    rig.finish().await;
}
