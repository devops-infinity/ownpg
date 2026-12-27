use crate::lifecycle::{Rig, Setup, plain, rig};
use crate::support;

use ownpg_core::config::FlagLayer;
use serde_json::{Value, json};

fn calls(answer: &Value) -> Vec<Value> {
    answer["nextCalls"].as_array().cloned().unwrap_or_default()
}

async fn send(rig: &Rig, call: &Value, is_confirmed: bool) -> Value {
    let mut arguments = call["arguments"].clone();
    if is_confirmed {
        arguments["confirm"] = json!(true);
    }
    rig.done(call["tool"].as_str().unwrap(), arguments).await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_prepared_transaction_that_holds_a_database_is_named_with_its_end() {
    let Some(scratch) = support::scratch().await else {
        return;
    };
    let client = scratch.client().await;
    let allowed: String = client
        .query_one("SELECT current_setting('max_prepared_transactions')", &[])
        .await
        .unwrap()
        .get(0);
    if allowed == "0" {
        eprintln!("max_prepared_transactions is 0; this test is skipped");
        return;
    }
    let target = scratch.other_database("held");
    let moved = scratch.other_database("moved");
    let rig = plain(&scratch).await;
    rig.changed(
        "pg_database",
        json!({"operation": "create", "name": target}),
    )
    .await;
    let gid = format!("{}_gid", scratch.database);
    scratch
        .client_of(&target)
        .await
        .batch_execute(&format!(
            "CREATE TABLE t (id int); BEGIN; INSERT INTO t VALUES (1); PREPARE TRANSACTION '{gid}'"
        ))
        .await
        .unwrap();
    let rename = json!({"operation": "rename", "name": target, "new_name": moved});
    let refused = rig.failed("pg_database", rename).await;
    assert_eq!(refused["code"], "object.busy", "{refused}");
    assert!(refused["message"].to_string().contains(&gid), "{refused}");
    let offered = calls(&refused);
    assert!(offered[0].to_string().contains("COMMIT PREPARED"));
    assert!(offered[1].to_string().contains("ROLLBACK PREPARED"));
    let drop = json!({"operation": "drop", "name": target, "force": true, "confirm": true});
    let refused = rig.failed("pg_database", drop).await;
    assert!(
        refused["remedy"].to_string().contains("ROLLBACK PREPARED"),
        "{refused}"
    );
    let offered = calls(&refused);
    assert!(!refused.to_string().contains("COMMIT PREPARED '"));
    for call in &offered {
        send(&rig, call, true).await;
    }
    rig.finish().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_closed_database_behind_a_schema_limit_is_opened_and_then_dropped() {
    let Some(scratch) = support::scratch().await else {
        return;
    };
    let target = scratch.other_database("closed");
    let rig = rig(
        &scratch,
        Setup {
            flags: FlagLayer {
                schema: Some("public".to_owned()),
                ..FlagLayer::default()
            },
            ..Setup::default()
        },
    )
    .await;
    rig.changed(
        "pg_database",
        json!({"operation": "create", "name": target}),
    )
    .await;
    rig.changed(
        "pg_database",
        json!({"operation": "alter", "name": target, "allow_connections": "off"}),
    )
    .await;
    let refused = rig
        .failed(
            "pg_database",
            json!({"operation": "drop", "name": target, "dry_run": true}),
        )
        .await;
    assert_eq!(refused["code"], "statement.refused", "{refused}");
    let offered = calls(&refused);
    assert_eq!(offered[0]["arguments"]["allow_connections"], "on");
    send(&rig, &offered[0], false).await;
    let dropped = send(&rig, &offered[1], true).await;
    assert_eq!(dropped["check"]["has_passed"], true, "{dropped}");
    let listed = rig.done("pg_database", json!({"operation": "list"})).await;
    let served = listed["databases"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["is_served"] == true)
        .unwrap();
    assert_eq!(served["is_invalid"], false, "{listed}");
    rig.finish().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs a superuser on a throwaway server"]
async fn a_database_that_a_cut_off_drop_left_is_named_and_dropped_behind_a_schema_limit() {
    let Some(scratch) = support::scratch().await else {
        return;
    };
    let target = scratch.other_database("invalid");
    let rig = rig(
        &scratch,
        Setup {
            flags: FlagLayer {
                schema: Some("public".to_owned()),
                ..FlagLayer::default()
            },
            ..Setup::default()
        },
    )
    .await;
    rig.changed(
        "pg_database",
        json!({"operation": "create", "name": target}),
    )
    .await;
    scratch
        .client()
        .await
        .execute(
            "UPDATE pg_catalog.pg_database SET datconnlimit = -2 WHERE datname = $1",
            &[&target],
        )
        .await
        .unwrap();
    let listed = rig.done("pg_database", json!({"operation": "list"})).await;
    let row = listed["databases"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["name"] == target.as_str())
        .unwrap();
    assert_eq!(row["is_invalid"], true, "{listed}");
    let offered = calls(&listed);
    let drop_call = offered
        .iter()
        .find(|call| call["arguments"]["name"] == target.as_str())
        .unwrap();
    let dropped = send(&rig, drop_call, true).await;
    assert_eq!(dropped["check"]["has_passed"], true, "{dropped}");
    rig.finish().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_concurrent_detach_that_stops_halfway_is_finished_with_the_offered_call() {
    let Some(scratch) = support::scratch().await else {
        return;
    };
    let reader = scratch.client().await;
    reader
        .batch_execute(
            "CREATE TABLE days (id int) PARTITION BY RANGE (id); CREATE TABLE days_one PARTITION OF days FOR VALUES FROM (1) TO (10); \
             CREATE TABLE days_two (id int); INSERT INTO days VALUES (1)",
        )
        .await
        .unwrap();
    reader
        .batch_execute("BEGIN; SELECT count(*) FROM days")
        .await
        .unwrap();
    let rig = plain(&scratch).await;
    let stopped = rig
        .failed(
            "pg_table",
            json!({"operation": "detach_partition", "name": "days", "partition": "days_one", "concurrently": true, "timeout_seconds": 2}),
        )
        .await;
    assert_eq!(stopped["sqlstate"], "57014", "{stopped}");
    assert!(
        stopped["remedy"].to_string().contains("half done"),
        "{stopped}"
    );
    let attach = json!({"operation": "attach_partition", "name": "days", "partition": "days_two", "bound": "FOR VALUES FROM (10) TO (20)"});
    reader.batch_execute("COMMIT").await.unwrap();
    let detach_again = json!({"operation": "detach_partition", "name": "days", "partition": "days_one", "concurrently": true});
    let refused = rig.failed("pg_table", detach_again).await;
    assert!(
        refused["remedy"].to_string().contains("earlier"),
        "{refused}"
    );
    let offered = calls(&stopped);
    assert_eq!(offered[0]["arguments"]["operation"], "finish_detach");
    assert_eq!(
        offered[0]["arguments"],
        calls(&refused)[0]["arguments"],
        "{refused}"
    );
    let finished = send(&rig, &offered[0], false).await;
    assert_eq!(finished["check"]["has_passed"], true, "{finished}");
    rig.changed("pg_table", attach).await;
    rig.undo(&finished).await;
    rig.finish().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_concurrent_reindex_that_stops_names_the_copy_and_its_drop() {
    let Some(scratch) = support::scratch().await else {
        return;
    };
    let writer = scratch.client().await;
    writer
        .batch_execute("CREATE TABLE t (id int); CREATE INDEX t_id ON t (id)")
        .await
        .unwrap();
    writer
        .batch_execute("BEGIN; INSERT INTO t VALUES (1)")
        .await
        .unwrap();
    let rig = plain(&scratch).await;
    let stopped = rig
        .failed(
            "pg_reindex",
            json!({"target": "index", "name": "t_id", "concurrently": true, "timeout_seconds": 2}),
        )
        .await;
    writer.batch_execute("COMMIT").await.unwrap();
    assert!(
        stopped["remedy"].to_string().contains("t_id_ccnew"),
        "{stopped}"
    );
    let offered = calls(&stopped);
    assert_eq!(
        offered.len(),
        1,
        "a copy is dropped, not rebuilt: {stopped}"
    );
    assert_eq!(offered[0]["arguments"]["operation"], "drop", "{stopped}");
    let dropped = send(&rig, &offered[0], true).await;
    assert_eq!(dropped["check"]["has_passed"], true, "{dropped}");
    rig.finish().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_table_that_skip_locked_left_out_is_named_and_not_counted() {
    let Some(scratch) = support::scratch().await else {
        return;
    };
    let holder = scratch.client().await;
    holder
        .batch_execute("CREATE TABLE free (id int); CREATE TABLE held (id int)")
        .await
        .unwrap();
    holder
        .batch_execute("BEGIN; LOCK TABLE held IN ACCESS EXCLUSIVE MODE")
        .await
        .unwrap();
    let rig = plain(&scratch).await;
    for tool in ["pg_vacuum", "pg_analyze"] {
        let answer = rig
            .done(
                tool,
                json!({"tables": ["free", "held"], "skip_locked": true}),
            )
            .await;
        assert!(
            answer["changed"].to_string().contains("1 table(s)"),
            "{answer}"
        );
        assert!(
            answer["notes"].to_string().contains("public.held"),
            "{answer}"
        );
        let again = calls(&answer)
            .into_iter()
            .find(|call| call["tool"] == tool)
            .unwrap_or_else(|| panic!("{tool} is offered again: {answer}"));
        assert_eq!(again["arguments"]["tables"], json!(["public.held"]));
    }
    holder.batch_execute("COMMIT").await.unwrap();
    let answer = rig
        .done(
            "pg_vacuum",
            json!({"tables": ["free", "held"], "skip_locked": true, "full": true}),
        )
        .await;
    assert!(
        answer["changed"].to_string().contains("2 table(s)"),
        "{answer}"
    );
    rig.finish().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_emptied_view_says_so_and_can_be_filled_again() {
    let Some(scratch) = support::scratch().await else {
        return;
    };
    scratch
        .client()
        .await
        .batch_execute("CREATE MATERIALIZED VIEW m AS SELECT 1 AS id")
        .await
        .unwrap();
    let rig = plain(&scratch).await;
    for (tool, arguments) in [
        ("pg_refresh", json!({"view": "m", "with_data": false})),
        (
            "pg_view",
            json!({"operation": "refresh", "name": "m", "materialized": true, "with_data": false}),
        ),
    ] {
        let emptied = rig.changed(tool, arguments).await;
        assert!(
            emptied["changed"].to_string().contains("emptied"),
            "{emptied}"
        );
        rig.undo(&emptied).await;
        let rows = rig
            .done("pg_run_query", json!({"sql": "SELECT id FROM m"}))
            .await;
        assert_eq!(rows["row_count"], 1, "{rows}");
    }
    rig.finish().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_filtered_publication_gives_its_definition_and_no_call_that_publishes_more() {
    let Some(scratch) = support::scratch().await else {
        return;
    };
    if scratch.major().await < 15 {
        eprintln!("row filters came with PostgreSQL 15; this test is skipped");
        return;
    }
    scratch
        .client()
        .await
        .batch_execute(
            "CREATE TABLE people (id int PRIMARY KEY, town text, tenant int); CREATE TABLE towns (id int PRIMARY KEY); \
             CREATE PUBLICATION filtered FOR TABLE people (id, tenant) WHERE (tenant = 7), towns",
        )
        .await
        .unwrap();
    let rig = plain(&scratch).await;
    let kept = rig
        .changed(
            "pg_publication",
            json!({"operation": "drop_tables", "name": "filtered", "tables": ["towns"]}),
        )
        .await;
    rig.undo(&kept).await;
    let dropped = rig
        .changed(
            "pg_publication",
            json!({"operation": "drop", "name": "filtered", "confirm": true}),
        )
        .await;
    assert!(dropped["undo"]["call"].is_null(), "{dropped}");
    let note = dropped["undo"]["note"].as_str().unwrap();
    assert!(
        note.contains("WHERE") && note.contains("tenant = 7"),
        "{note}"
    );
    let statement = dropped["details"]["before"].as_str().unwrap();
    scratch
        .client()
        .await
        .batch_execute(statement)
        .await
        .expect("the definition makes the publication again");
    rig.finish().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_change_that_locks_the_own_role_out_asks_first() {
    let Some(scratch) = support::scratch().await else {
        return;
    };
    let rig = plain(&scratch).await;
    for change in [
        json!({"can_login": "off"}),
        json!({"valid_until": "2001-01-01"}),
        json!({"connection_limit": "0"}),
    ] {
        let mut arguments = change;
        arguments["operation"] = json!("alter");
        arguments["name"] = json!(scratch.user);
        let asked = rig.failed("pg_role", arguments.clone()).await;
        assert_eq!(asked["code"], "confirmation.required", "{asked}");
        assert!(
            asked["message"].to_string().contains("OwnPG itself"),
            "{asked}"
        );
        arguments["dry_run"] = json!(true);
        let shown = rig.done("pg_role", arguments).await;
        assert!(
            shown["destructive_reason"].to_string().contains("signs in"),
            "{shown}"
        );
    }
    rig.finish().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_tablespace_names_its_home_databases_and_refuses_a_move_onto_itself() {
    let Some(scratch) = support::scratch().await else {
        return;
    };
    let rig = plain(&scratch).await;
    let listed = rig
        .done("pg_tablespace", json!({"operation": "list"}))
        .await;
    let is_home = listed["rows"].as_array().unwrap().iter().any(|row| {
        row["home_of"]
            .as_array()
            .unwrap()
            .contains(&json!(scratch.database))
    });
    assert!(is_home, "{listed}");
    let refused = rig
        .failed(
            "pg_tablespace",
            json!({"operation": "move", "name": "pg_default", "new_tablespace": "pg_default"}),
        )
        .await;
    assert_eq!(refused["code"], "argument.invalid", "{refused}");
    rig.finish().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_missing_login_for_a_foreign_server_offers_the_mapping() {
    let Some(scratch) = support::scratch().await else {
        return;
    };
    let is_superuser: bool = scratch
        .client()
        .await
        .query_one(
            "SELECT rolsuper FROM pg_catalog.pg_roles WHERE rolname = current_user",
            &[],
        )
        .await
        .unwrap()
        .get(0);
    if !is_superuser {
        eprintln!("the extension postgres_fdw needs a superuser; this test is skipped");
        return;
    }
    let rig = plain(&scratch).await;
    rig.changed(
        "pg_foreign_server",
        json!({"operation": "create", "name": "far", "options": {"host": "127.0.0.1", "port": "1", "dbname": "x"}}),
    )
    .await;
    let import = json!({"operation": "import", "server": "far"});
    let refused = rig.failed("pg_foreign_table", import.clone()).await;
    assert_eq!(calls(&refused)[0]["tool"], "pg_user_mapping", "{refused}");
    rig.changed(
        "pg_user_mapping",
        json!({"operation": "create", "server": "far", "user": "x", "password": "hunter2"}),
    )
    .await;
    let refused = rig.failed("pg_foreign_table", import).await;
    assert_eq!(calls(&refused)[0]["tool"], "pg_foreign_server", "{refused}");
    assert!(!refused.to_string().contains("hunter2"), "{refused}");
    rig.finish().await;
}
