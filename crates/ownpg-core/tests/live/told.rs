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

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn partitions_count_once_in_a_backup_a_restore_and_the_kept_count() {
    let Some(scratch) = support::scratch().await else {
        return;
    };
    scratch
        .client()
        .await
        .batch_execute(
            "CREATE SCHEMA app; CREATE TABLE app.logs (at date NOT NULL) PARTITION BY RANGE (at); \
             CREATE TABLE app.logs_2025 PARTITION OF app.logs FOR VALUES FROM ('2025-01-01') TO ('2026-01-01'); \
             CREATE TABLE app.logs_2026 PARTITION OF app.logs FOR VALUES FROM ('2026-01-01') TO ('2027-01-01'); \
             INSERT INTO app.logs VALUES ('2025-05-05'), ('2026-05-05')",
        )
        .await
        .unwrap();
    let rig = plain(&scratch).await;
    rig.changed(
        "pg_backup_policy_set",
        json!({"schedule_hours": 24, "keep": 1, "format": "custom"}),
    )
    .await;
    let first = rig.changed("pg_backup_run", json!({})).await;
    assert_eq!(first["table_count"], 3, "{first}");
    let asked = rig.failed("pg_backup_run", json!({})).await;
    assert_eq!(asked["code"], "confirmation.required", "{asked}");
    let second = rig.changed("pg_backup_run", json!({"confirm": true})).await;
    assert_eq!(second["pruned"], 1, "{second}");
    let file = second["file"].as_str().unwrap().rsplit('/').next().unwrap();
    let copy = scratch.other_database("copy");
    let restored = rig
        .changed("pg_restore", json!({"file": file, "new_database": copy}))
        .await;
    assert_eq!(restored["check"]["has_passed"], true, "{restored}");
    rig.finish().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_rehearsal_compares_with_what_the_backup_holds() {
    let Some(scratch) = support::scratch().await else {
        return;
    };
    let client = scratch.client().await;
    client
        .batch_execute(
            "CREATE SCHEMA app; CREATE TABLE app.a (id int); CREATE TABLE app.b (id int); CREATE TABLE public.c (id int)",
        )
        .await
        .unwrap();
    let rig = plain(&scratch).await;
    rig.changed(
        "pg_backup_policy_set",
        json!({"schedule_hours": 24, "keep": 9, "format": "custom", "schema": "app"}),
    )
    .await;
    let one = rig.changed("pg_backup_run", json!({})).await;
    client
        .batch_execute("CREATE TABLE app.later (id int)")
        .await
        .unwrap();
    let rehearse = one["nextCalls"]
        .as_array()
        .unwrap()
        .iter()
        .find(|call| call["tool"] == "pg_restore_rehearsal")
        .unwrap();
    let proved = rig
        .changed("pg_restore_rehearsal", rehearse["arguments"].clone())
        .await;
    assert_eq!(proved["is_restored"], true, "{proved}");
    assert_eq!(proved["tables_restored"], 2, "{proved}");
    assert!(
        text(&proved["check"]).contains("has 3 table(s) today"),
        "{proved}"
    );
    rig.finish().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_older_backup_that_nobody_can_describe_is_named() {
    let Some(scratch) = support::scratch().await else {
        return;
    };
    scratch
        .client()
        .await
        .batch_execute("CREATE TABLE a (id int)")
        .await
        .unwrap();
    let rig = plain(&scratch).await;
    let folder = rig.done("pg_backup_status", json!({})).await;
    let folder = std::path::PathBuf::from(folder["directory"].as_str().unwrap());
    std::fs::create_dir_all(&folder).unwrap();
    let old = "ownpg-backup-1790000000000000000.dump";
    std::fs::write(folder.join(old), "-- PostgreSQL database dump\n").unwrap();
    rig.changed(
        "pg_backup_policy_set",
        json!({"schedule_hours": 24, "keep": 1, "format": "plain"}),
    )
    .await;
    assert_eq!(
        rig.done("pg_backup_status", json!({})).await["is_due"],
        true
    );
    let taken = rig.changed("pg_backup_run", json!({})).await;
    assert!(text(&taken["notes"]).contains(old), "{taken}");
    assert_eq!(taken["nextCalls"][0]["tool"], "pg_restore", "{taken}");
    assert!(folder.join(old).exists());
    rig.finish().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn single_tables_restore_into_a_new_database_with_their_schema() {
    let Some(scratch) = support::scratch().await else {
        return;
    };
    scratch
        .client()
        .await
        .batch_execute("CREATE SCHEMA app; CREATE TABLE app.orders (id int); INSERT INTO app.orders VALUES (1)")
        .await
        .unwrap();
    let rig = plain(&scratch).await;
    rig.changed(
        "pg_dump",
        json!({"file": "one.dump", "schema": "app", "tables": ["orders"]}),
    )
    .await;
    let copy = scratch.other_database("copy");
    rig.changed(
        "pg_restore",
        json!({"file": "one.dump", "new_database": copy}),
    )
    .await;
    let counted = rig
        .done(
            "pg_count",
            json!({"table": "orders", "schema": "app", "database": copy, "exact": true}),
        )
        .await;
    assert_eq!(counted["row_count"], 1, "{counted}");
    rig.finish().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_new_column_gets_the_default_and_the_identity_of_the_call() {
    let Some(scratch) = support::scratch().await else {
        return;
    };
    let client = scratch.client().await;
    client
        .batch_execute("CREATE TABLE orders (total int); INSERT INTO orders VALUES (1)")
        .await
        .unwrap();
    let rig = plain(&scratch).await;
    for arguments in [
        json!({"operation": "add", "table": "orders", "column": "state", "data_type": "text", "default": "'new'"}),
        json!({"operation": "add", "table": "orders", "column": "id", "data_type": "bigint", "identity": "always"}),
        json!({"operation": "add", "table": "orders", "column": "twice", "definition": {"data_type": "int", "generated": "total * 2"}}),
    ] {
        rig.changed("pg_column", arguments).await;
    }
    let row = client
        .query_one("SELECT state, id, twice FROM orders", &[])
        .await
        .unwrap();
    assert_eq!(
        (
            row.get::<_, String>(0),
            row.get::<_, i64>(1),
            row.get::<_, i32>(2)
        ),
        ("new".to_owned(), 1, 2)
    );
    rig.finish().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_masking_rule_masks_however_its_column_is_written() {
    let Some(scratch) = support::scratch().await else {
        return;
    };
    scratch
        .client()
        .await
        .batch_execute(
            "CREATE SCHEMA app; CREATE TABLE app.people (id int, email text, \"Full Name\" text); \
             INSERT INTO app.people VALUES (1, 'ana@example.com', 'Ana Real'); \
             CREATE VIEW app.contacts AS SELECT id, email AS reach FROM app.people; \
             CREATE TABLE app.logs (at date NOT NULL, email text) PARTITION BY RANGE (at); \
             CREATE TABLE app.logs_2026 PARTITION OF app.logs FOR VALUES FROM ('2026-01-01') TO ('2027-01-01'); \
             INSERT INTO app.logs VALUES ('2026-05-05', 'ana@example.com')",
        )
        .await
        .unwrap();
    let rig = plain(&scratch).await;
    let refused = rig
        .failed(
            "pg_masking_rules_set",
            json!({"columns": [{"column": "app.people.*", "strategy": "redact"}], "dry_run": true}),
        )
        .await;
    assert!(
        text(&refused["message"]).contains("names no column"),
        "{refused}"
    );
    for (email, name) in [
        ("email", "Full Name"),
        ("people.email", "\"Full Name\""),
        ("app.people.email", "app.people.\"Full Name\""),
        ("\"app\".\"people\".\"email\"", "people.Full Name"),
        ("App.People.EMAIL", "Full Name"),
    ] {
        let rules = json!([{"column": email, "strategy": "redact"}, {"column": name, "strategy": "redact"}, {"column": "emial", "strategy": "redact"}]);
        let tried = rig
            .done(
                "pg_masking_rules_set",
                json!({"columns": rules, "dry_run": true}),
            )
            .await;
        let offered = tried["nextCalls"][0]["arguments"].clone();
        assert_eq!(offered["columns"], rules, "{tried}");
        let set = rig.changed("pg_masking_rules_set", offered).await;
        let read = rig.done("pg_masking_rules", json!({})).await;
        for answer in [&tried, &set, &read] {
            let notes = text(&answer["notes"]);
            assert!(notes.contains("has a column for `emial`,"), "{answer}");
            assert_eq!(
                notes.contains("masks each column `email`"),
                email.contains("people.") || email.contains("\"people\"."),
                "{answer}"
            );
        }
        for sql in [
            "SELECT * FROM app.people",
            "SELECT p.email, p.\"Full Name\" FROM app.people p JOIN app.logs l USING (email)",
            "SELECT * FROM app.people p JOIN app.logs l ON l.email = p.email",
            "SELECT * FROM app.contacts",
            "SELECT * FROM app.logs",
            "SELECT * FROM app.logs_2026",
            "SELECT to_jsonb(p) FROM app.people p",
            "SELECT lower(email) AS x, \"Full Name\" AS y FROM app.people",
            "WITH c AS (SELECT * FROM app.people) SELECT * FROM c",
        ] {
            let answer = rig.done("pg_run_query", json!({"sql": sql})).await;
            let rows = text(&answer["rows"]);
            assert!(rows.contains("***"), "{email}: {sql}: {answer}");
            assert!(
                !rows.contains("example.com") && !rows.contains("Real"),
                "{email}: {sql}: {answer}"
            );
        }
        let sample = rig
            .done("pg_sample", json!({"table": "people", "schema": "app"}))
            .await;
        assert!(!text(&sample["rows"]).contains("Real"), "{sample}");
    }
    rig.finish().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn backups_of_another_or_an_unknown_server_stay_and_do_not_count() {
    let Some(scratch) = support::scratch().await else {
        return;
    };
    scratch
        .client()
        .await
        .batch_execute("CREATE TABLE a (id int)")
        .await
        .unwrap();
    let rig = plain(&scratch).await;
    rig.changed(
        "pg_backup_policy_set",
        json!({"schedule_hours": 24, "keep": 1, "format": "custom"}),
    )
    .await;
    let first = rig.changed("pg_backup_run", json!({})).await;
    let first = std::path::PathBuf::from(first["file"].as_str().unwrap());
    let own = first.parent().unwrap().to_path_buf();
    let server = own.parent().unwrap();
    let server_name = server.file_name().unwrap().to_str().unwrap();
    let (address, identifier) = server_name.rsplit_once('_').unwrap();
    assert!(identifier.len() > 15, "{server_name}");
    let describe = |identifier: Option<&str>| {
        let mut description: Value = serde_json::from_str(
            &std::fs::read_to_string(own.join(format!(
                ".{}.contents.json",
                first.file_name().unwrap().to_str().unwrap()
            )))
            .unwrap(),
        )
        .unwrap();
        match identifier {
            Some(identifier) => description["system_identifier"] = json!(identifier),
            None => {
                description
                    .as_object_mut()
                    .unwrap()
                    .remove("system_identifier");
            }
        }
        description.to_string()
    };
    let earlier = server
        .with_file_name(address)
        .join(own.file_name().unwrap());
    std::fs::create_dir_all(&earlier).unwrap();
    let unknown = "ownpg-backup-1790000000000000000.dump";
    std::fs::copy(&first, earlier.join(unknown)).unwrap();
    std::fs::write(
        earlier.join(format!(".{unknown}.contents.json")),
        describe(None),
    )
    .unwrap();
    let foreign = "ownpg-backup-1790000000000000001.dump";
    std::fs::rename(&first, own.join(foreign)).unwrap();
    std::fs::write(
        own.join(format!(".{foreign}.contents.json")),
        describe(Some("7000000000000000000")),
    )
    .unwrap();
    let status = rig.done("pg_backup_status", json!({})).await;
    assert_eq!(status["is_due"], true, "{status}");
    assert_eq!(status["backup_count"], 2, "{status}");
    assert!(
        !earlier.exists(),
        "the folder of an earlier version is moved"
    );
    let listed = rig.done("pg_backup_list", json!({})).await;
    let entries = text(&listed["backup_entries"]);
    assert!(entries.contains("server unknown"), "{listed}");
    assert!(entries.contains("another server"), "{listed}");
    let mut last = Value::Null;
    for round in 0..3 {
        last = rig.changed("pg_backup_run", json!({"confirm": true})).await;
        assert_eq!(last["pruned"], u64::from(round > 0), "{last}");
        assert!(text(&last["notes"]).contains(unknown), "{last}");
    }
    assert!(own.join(unknown).is_file() && own.join(foreign).is_file());
    assert!(std::path::Path::new(last["file"].as_str().unwrap()).is_file());
    let lost = server
        .with_file_name(format!("{address}_7000000000000000000"))
        .join(own.file_name().unwrap());
    std::fs::create_dir_all(&lost).unwrap();
    std::fs::rename(own.join(foreign), lost.join("lost.dump")).unwrap();
    let listed = rig.done("pg_backup_list", json!({})).await;
    assert!(
        text(&listed["notes"]).contains("7000000000000000000"),
        "{listed}"
    );
    let checked = rig
        .done("pg_backup_check", json!({"file": "lost.dump"}))
        .await;
    assert_eq!(checked["readable"], true, "{checked}");
    let copy = scratch.other_database("copy");
    let restored = rig
        .changed(
            "pg_restore",
            json!({"file": "lost.dump", "new_database": copy}),
        )
        .await;
    assert!(
        text(&restored["notes"]).contains("of another server"),
        "{restored}"
    );
    rig.finish().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs a superuser on a throwaway server"]
async fn the_undo_of_a_grant_or_revoke_gives_exactly_what_was_there() {
    let Some(scratch) = support::scratch().await else {
        return;
    };
    let role = scratch.other_database("rights");
    scratch.at_the_end(format!("DROP ROLE IF EXISTS \"{role}\""));
    let client = scratch.client().await;
    client
        .batch_execute(&format!(
            "CREATE ROLE \"{role}\"; CREATE TABLE people (id int, email text, name text); GRANT SELECT (id, name) ON people TO \"{role}\""
        ))
        .await
        .unwrap();
    let rig = plain(&scratch).await;
    let call = |operation: &str, privileges: Value, columns: Value| json!({"operation": operation, "target": "table", "names": ["people"], "privileges": privileges, "columns": columns, "roles": [role]});
    let held = async || -> String {
        client
            .query_one(
                "SELECT concat_ws(' ', (SELECT string_agg(a.privilege_type, ',' ORDER BY a.privilege_type) FROM pg_class c, aclexplode(c.relacl) a WHERE c.oid = 'people'::regclass AND a.grantee = r.oid), \
                 (SELECT string_agg(t.attname || ':' || a.privilege_type, ',' ORDER BY t.attnum, a.privilege_type) FROM pg_attribute t, aclexplode(t.attacl) a WHERE t.attrelid = 'people'::regclass AND a.grantee = r.oid)) \
                 FROM pg_roles r WHERE r.rolname = $1",
                &[&role],
            )
            .await
            .unwrap()
            .get(0)
    };
    let before = held().await;
    assert_eq!(before, "id:SELECT,name:SELECT");
    let taken = rig
        .changed("pg_grant", call("revoke", json!(["ALL"]), json!([])))
        .await;
    assert_eq!(held().await, "");
    rig.undo(&taken).await;
    assert_eq!(held().await, before);
    client
        .batch_execute(&format!("GRANT UPDATE (email) ON people TO \"{role}\""))
        .await
        .unwrap();
    let mixed = rig
        .changed("pg_grant", call("revoke", json!(["ALL"]), json!([])))
        .await;
    assert_eq!(mixed["undo"]["call"], Value::Null, "{mixed}");
    assert!(
        text(&mixed["undo"]["note"]).contains("UPDATE (email)"),
        "{mixed}"
    );
    client
        .batch_execute(&format!("GRANT SELECT ON people TO \"{role}\""))
        .await
        .unwrap();
    let again = rig
        .changed("pg_grant", call("grant", json!(["SELECT"]), json!([])))
        .await;
    assert_eq!(again["undo"]["call"], Value::Null, "{again}");
    let wider = rig
        .changed(
            "pg_grant",
            call("grant", json!(["SELECT", "INSERT"]), json!([])),
        )
        .await;
    assert!(
        text(&wider["undo"]["note"]).contains("grant that again after it: SELECT on"),
        "{wider}"
    );
    rig.finish().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_missing_right_is_named_with_the_columns_that_are_open_or_the_attribute() {
    let Some(scratch) = support::scratch().await else {
        return;
    };
    scratch
        .client()
        .await
        .batch_execute(
            "CREATE TABLE people (id int, email text); REVOKE ALL ON people FROM CURRENT_USER; GRANT SELECT (id) ON people TO CURRENT_USER; \
             CREATE TABLE hidden (id int); ALTER TABLE hidden ENABLE ROW LEVEL SECURITY; ALTER TABLE hidden FORCE ROW LEVEL SECURITY",
        )
        .await
        .unwrap();
    let rig = plain(&scratch).await;
    let is_superuser: bool = scratch
        .client()
        .await
        .query_one(
            "SELECT rolsuper FROM pg_roles WHERE rolname = current_user",
            &[],
        )
        .await
        .unwrap()
        .get(0);
    if is_superuser {
        eprintln!("a superuser has every right; the test of missing rights is skipped");
        rig.finish().await;
        return;
    }
    for (tool, arguments) in [
        ("pg_run_query", json!({"sql": "SELECT * FROM people"})),
        ("pg_sample", json!({"table": "people"})),
    ] {
        let refused = rig.failed(tool, arguments).await;
        assert!(
            text(&refused["message"]).contains("may read only id"),
            "{refused}"
        );
        assert!(!text(&refused["remedy"]).contains("OWNER"), "{refused}");
    }
    let stopped = rig
        .failed(
            "pg_dump",
            json!({"file": "hidden.dump", "tables": ["hidden"]}),
        )
        .await;
    assert!(text(&stopped["remedy"]).contains("BYPASSRLS"), "{stopped}");
    rig.finish().await;
}
