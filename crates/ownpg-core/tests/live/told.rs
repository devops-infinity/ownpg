use crate::lifecycle::plain;
use crate::support;

use serde_json::{Value, json};

fn text(part: &Value) -> String {
    part.to_string()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_backup_holds_every_schema_unless_one_is_named() {
    let Some(scratch) = support::scratch().await else {
        return;
    };
    scratch
        .client()
        .await
        .batch_execute(
            "CREATE SCHEMA app; CREATE TABLE app.orders (id int); CREATE TABLE app.people (id int)",
        )
        .await
        .unwrap();
    let rig = plain(&scratch).await;
    for (tool, arguments) in [
        ("pg_backup_run", json!({})),
        ("pg_dump", json!({"file": "all.dump"})),
    ] {
        let taken = rig.changed(tool, arguments).await;
        assert!(!text(&taken["notes"]).contains("not in it"), "{taken}");
    }
    for (tool, arguments) in [
        ("pg_backup_run", json!({"schema": "public"})),
        ("pg_dump", json!({"file": "one.dump", "schema": "public"})),
    ] {
        let taken = rig.done(tool, arguments).await;
        let notes = text(&taken["notes"]);
        assert!(notes.contains("`public`, which has no table"), "{taken}");
        assert!(notes.contains("`app`"), "{taken}");
    }
    let listed = rig.done("pg_backup_list", json!({})).await;
    let holds = |name: &str| {
        listed["backup_entries"]
            .as_array()
            .unwrap()
            .iter()
            .find(|entry| entry["name"] == name)
            .map(|entry| text(&entry["holds"]))
            .unwrap()
    };
    assert!(holds("all.dump").contains("the whole database"), "{listed}");
    assert!(holds("all.dump").contains("2 table(s)"), "{listed}");
    assert!(holds("one.dump").contains("0 table(s)"), "{listed}");
    let compared = rig
        .changed("pg_restore_rehearsal", json!({"file": "all.dump"}))
        .await;
    assert_eq!(compared["tables_restored"], 2, "{compared}");
    assert_eq!(compared["is_restored"], true, "{compared}");
    rig.finish().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_smaller_or_empty_backup_never_deletes_a_fuller_one() {
    let Some(scratch) = support::scratch().await else {
        return;
    };
    let client = scratch.client().await;
    client
        .batch_execute(
            "CREATE SCHEMA app; CREATE TABLE app.orders (id int); CREATE TABLE app.people (id int)",
        )
        .await
        .unwrap();
    let rig = plain(&scratch).await;
    rig.changed(
        "pg_backup_policy_set",
        json!({"schedule_hours": 24, "keep": 1, "format": "custom"}),
    )
    .await;
    let own = rig.changed("pg_backup_run", json!({"schema": "app"})).await;
    let status = rig.done("pg_backup_status", json!({})).await;
    assert_eq!(
        status["is_due"], true,
        "one schema is not the database: {status}"
    );
    let empty = rig
        .done(
            "pg_backup_run",
            json!({"schema": "public", "confirm": true}),
        )
        .await;
    assert_eq!(empty["pruned"], 0, "{empty}");
    assert_eq!(empty["check"]["has_passed"], false, "{empty}");
    assert!(text(&empty["problems"]).contains("backup.empty"), "{empty}");
    let asked = rig.failed("pg_backup_run", json!({})).await;
    let first = own["file"].as_str().unwrap().rsplit('/').next().unwrap();
    assert!(text(&asked["message"]).contains(first), "{asked}");
    let whole = rig.changed("pg_backup_run", json!({"confirm": true})).await;
    assert_eq!(whole["pruned"], 2, "{whole}");
    assert_eq!(
        rig.done("pg_backup_status", json!({})).await["is_due"],
        false
    );
    client.batch_execute("DROP TABLE app.people").await.unwrap();
    let smaller = rig.changed("pg_backup_run", json!({"confirm": true})).await;
    assert_eq!(smaller["pruned"], 0, "{smaller}");
    assert!(
        text(&smaller["notes"]).contains("hold more tables"),
        "{smaller}"
    );
    rig.finish().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_base_backup_is_found_from_every_database() {
    let Some(scratch) = support::scratch().await else {
        return;
    };
    let rig = plain(&scratch).await;
    let other = scratch.other_database("other");
    rig.changed("pg_database", json!({"operation": "create", "name": other}))
        .await;
    let without = rig
        .done("pg_recovery", json!({"operation": "status"}))
        .await;
    assert_eq!(text(&without["rows"][0]["base_backups"]), "[]", "{without}");
    let backups = rig.done("pg_backup_status", json!({})).await;
    let folder = std::path::Path::new(backups["directory"].as_str().unwrap()).join("base1");
    std::fs::create_dir_all(&folder).unwrap();
    std::fs::write(folder.join("PG_VERSION"), "18\n").unwrap();
    std::fs::write(
        folder.join("backup_label"),
        "START WAL LOCATION: 0/2000028 (file 000000010000000000000002)\nSTART TIME: 2026-01-01 00:00:00 UTC\n",
    )
    .unwrap();
    for arguments in [
        json!({"operation": "status"}),
        json!({"operation": "status", "database": other}),
    ] {
        let status = rig.done("pg_recovery", arguments).await;
        assert_eq!(
            status["rows"][0]["base_backups"][0]["name"], "base1",
            "{status}"
        );
    }
    let missing = rig
        .failed(
            "pg_recovery",
            json!({"operation": "prepare", "backup": "base2", "data_directory": "/nowhere/new"}),
        )
        .await;
    assert!(text(&missing["message"]).contains("`backup`"), "{missing}");
    rig.finish().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_cancel_of_an_idle_session_says_that_nothing_was_stopped() {
    let Some(scratch) = support::scratch().await else {
        return;
    };
    let holder = scratch.client().await;
    holder
        .batch_execute("CREATE TABLE t (id int); BEGIN; LOCK TABLE t")
        .await
        .unwrap();
    let pid: i32 = holder
        .query_one("SELECT pg_backend_pid()", &[])
        .await
        .unwrap()
        .get(0);
    let rig = plain(&scratch).await;
    let cancelled = rig
        .done("pg_backend", json!({"operation": "cancel", "pid": pid}))
        .await;
    assert!(
        text(&cancelled["changed"]).contains("nothing to cancel"),
        "{cancelled}"
    );
    assert_eq!(cancelled["check"]["has_passed"], false, "{cancelled}");
    assert_eq!(
        cancelled["nextCalls"][0]["arguments"]["operation"], "terminate",
        "{cancelled}"
    );
    rig.finish().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs a superuser on a throwaway server"]
async fn a_role_that_owns_something_and_rights_on_columns_are_told_as_they_are() {
    let Some(scratch) = support::scratch().await else {
        return;
    };
    let role = scratch.other_database("reader");
    scratch.at_the_end(format!("DROP ROLE IF EXISTS \"{role}\""));
    scratch
        .client()
        .await
        .batch_execute(&format!(
            "CREATE ROLE \"{role}\"; GRANT \"{role}\" TO CURRENT_USER; GRANT CREATE ON SCHEMA public TO \"{role}\"; CREATE TABLE people (id int, email text, name text); \
             GRANT SELECT (id, name) ON people TO \"{role}\"; CREATE TABLE own (id int); ALTER TABLE own OWNER TO \"{role}\""
        ))
        .await
        .unwrap();
    let rig = plain(&scratch).await;
    let rights = rig
        .done(
            "pg_privileges",
            json!({"operation": "list_role", "name": role}),
        )
        .await;
    let people = rights["tables"]
        .as_array()
        .unwrap()
        .iter()
        .find(|table| table["table"] == "people")
        .unwrap();
    assert_eq!(
        people["privileges"],
        json!(["SELECT (id, name)"]),
        "{rights}"
    );
    let columns = rig
        .failed(
            "pg_grant",
            json!({"operation": "grant", "target": "table", "names": ["people"], "privileges": ["SELECT (id)"], "roles": [role]}),
        )
        .await;
    assert!(text(&columns["message"]).contains("`columns`"), "{columns}");
    let on = |operation: &str, columns: Value| json!({"operation": operation, "target": "table", "names": ["people"], "privileges": ["SELECT"], "columns": columns, "roles": [role]});
    rig.changed("pg_grant", on("grant", json!(["email"]))).await;
    let shown = rig
        .done(
            "pg_privileges",
            json!({"operation": "list_object", "name": "people"}),
        )
        .await;
    assert!(
        text(&shown["rows"]).contains("SELECT (id, email, name)"),
        "{shown}"
    );
    let narrowed = rig
        .changed("pg_grant", on("revoke", json!(["email"])))
        .await;
    rig.undo(&narrowed).await;
    rig.changed("pg_grant", on("revoke", json!(["email"])))
        .await;
    let taken = rig.changed("pg_grant", on("revoke", json!([]))).await;
    assert!(
        text(&taken["notes"]).contains("SELECT (id, name)"),
        "{taken}"
    );
    rig.undo(&taken).await;
    let back = rig
        .done(
            "pg_privileges",
            json!({"operation": "list_role", "name": role}),
        )
        .await;
    assert!(
        text(&back["tables"]).contains("SELECT (id, name)"),
        "{back}"
    );
    rig.changed("pg_grant", on("grant", json!([]))).await;
    let still = rig.changed("pg_grant", on("revoke", json!(["id"]))).await;
    assert!(text(&still["notes"]).contains("still opens"), "{still}");
    rig.changed("pg_grant", on("revoke", json!([]))).await;
    rig.changed("pg_grant", on("grant", json!(["id", "name"])))
        .await;
    let kept = rig
        .failed(
            "pg_role",
            json!({"operation": "drop", "name": role, "confirm": true}),
        )
        .await;
    let remedy = text(&kept["remedy"]);
    assert!(
        remedy.contains("set_owner") && !remedy.contains("cascade"),
        "{kept}"
    );
    let elsewhere = rig
        .failed(
            "pg_run_write",
            json!({"sql": format!("REASSIGN OWNED BY \"{role}\" TO CURRENT_USER")}),
        )
        .await;
    assert!(
        text(&elsewhere["message"]).contains("pg_migration_apply"),
        "{elsewhere}"
    );
    scratch
        .client()
        .await
        .batch_execute(&format!("DROP OWNED BY \"{role}\""))
        .await
        .unwrap();
    rig.finish().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_way_back_and_the_state_are_told_as_they_are() {
    let Some(scratch) = support::scratch().await else {
        return;
    };
    scratch
        .client()
        .await
        .batch_execute(
            "CREATE TABLE stock (id bigint GENERATED ALWAYS AS IDENTITY, amount int) WITH (autovacuum_enabled = off); INSERT INTO stock (amount) VALUES (1)",
        )
        .await
        .unwrap();
    let rig = plain(&scratch).await;
    let looked = rig.done("pg_triage", json!({"table": "stock"})).await;
    assert!(
        text(&looked["reasons"]).contains("never analyzed"),
        "{looked}"
    );
    assert!(
        text(&looked["nextCalls"]).contains("pg_analyze"),
        "{looked}"
    );
    if scratch.major().await >= 18 {
        let changed = rig
            .changed(
                "pg_update",
                json!({"table": "stock", "set": {"amount": 2}, "filter": "amount = 1", "returning_old_new": true}),
            )
            .await;
        assert!(text(&changed["undo"]).contains("old_row"), "{changed}");
    }
    let refused = rig
        .failed(
            "pg_run_write",
            json!({"sql": "INSERT INTO stock (id, amount) VALUES (7, 7)"}),
        )
        .await;
    assert!(
        text(&refused["remedy"]).contains("OVERRIDING SYSTEM VALUE"),
        "{refused}"
    );
    for _ in 0..2 {
        let named = rig
            .done(
                "pg_run_query",
                json!({"sql": "SELECT name FROM pg_cursors"}),
            )
            .await;
        assert_eq!(named["rows"], json!([["ownpg_cursor_1"]]), "{named}");
    }
    let other = scratch.other_database("closed");
    let made = rig
        .changed("pg_database", json!({"operation": "create", "name": other}))
        .await;
    assert!(
        !text(&made["nextCalls"]).contains("\"roles\":[\"app\"]"),
        "{made}"
    );
    let closed = rig
        .changed(
            "pg_database",
            json!({"operation": "alter", "name": other, "allow_connections": "off"}),
        )
        .await;
    assert!(
        text(&closed["notes"]).contains("stay connected"),
        "{closed}"
    );
    rig.undo(&closed).await;
    rig.finish().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_migration_that_fails_says_that_nothing_of_it_stands() {
    let Some(scratch) = support::scratch().await else {
        return;
    };
    let rig = plain(&scratch).await;
    let folder = tempfile::tempdir().unwrap();
    let made = rig
        .changed(
            "pg_migration_create",
            json!({"directory": folder.path(), "name": "two", "sql": "CREATE TABLE a (id int);\nALTER TABLE nowhere ADD COLUMN b int;"}),
        )
        .await;
    let failed = rig
        .failed(
            "pg_migration_apply",
            json!({"directory": folder.path(), "version": made["version"]}),
        )
        .await;
    assert!(
        text(&failed["remedy"]).contains("nothing of it took effect"),
        "{failed}"
    );
    rig.finish().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_guide_explains_a_tool_a_plan_and_the_skill_by_name() {
    let Some(scratch) = support::scratch().await else {
        return;
    };
    let rig = plain(&scratch).await;
    let tool = rig
        .done("pg_guide", json!({"name": "pg_subscription"}))
        .await;
    assert!(
        text(&tool["arguments"]["properties"]["slot_name"]["description"]).contains("slot"),
        "{tool}"
    );
    let plan = rig
        .done(
            "pg_guide",
            json!({"name": "ownpg://prompts/restore_after_loss"}),
        )
        .await;
    assert!(text(&plan["text"]).contains("pg_restore"), "{plan}");
    let skill = rig.done("pg_guide", json!({"name": "skill"})).await;
    assert!(text(&skill["text"]).contains("## Work loop"), "{skill}");
    let unknown = rig.failed("pg_guide", json!({"name": "pg_nothing"})).await;
    assert!(
        text(&unknown["message"]).contains("start_project_database"),
        "{unknown}"
    );
    rig.finish().await;
}
