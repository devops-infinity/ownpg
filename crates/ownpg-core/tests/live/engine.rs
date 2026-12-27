use crate::support;

use std::sync::Arc;

use ownpg_core::ErrorId;
use ownpg_core::config::FlagLayer;
use ownpg_core::connect::ssh::Hints;
use ownpg_core::engine::Engine;
use ownpg_core::shape::{Caps, Cell, Truncation};

async fn engine_with_rows(scratch: &support::Scratch, rows: i32) -> Engine {
    let client = scratch.client().await;
    client
        .batch_execute(&format!(
            "CREATE SCHEMA app; CREATE TABLE app.big (id int primary key, name text); INSERT INTO app.big SELECT g, 'row ' || g FROM generate_series(1, {rows}) g; ANALYZE app.big;"
        ))
        .await
        .unwrap();
    let settings = scratch.settings(FlagLayer {
        schema: Some("app".to_owned()),
        ..FlagLayer::default()
    });
    Engine::start(Arc::new(settings), Hints::default())
        .await
        .expect("the engine starts")
}

#[tokio::test]
async fn a_large_select_is_paged_through_a_cursor_in_order() {
    let Some(scratch) = support::scratch().await else {
        return;
    };
    let engine = engine_with_rows(&scratch, 250).await;
    let caps = Caps {
        row_cap: 100,
        byte_cap: 1_000_000,
        cell_cap: ownpg_core::shape::CELL_CAP_BYTES,
    };
    let first = engine
        .run_read_paged("SELECT id, name FROM big ORDER BY id", true, caps, "tester")
        .await
        .unwrap();
    assert_eq!(first.row_count, 100);
    assert!(first.truncated);
    assert_eq!(first.truncated_by, Some(Truncation::Rows));
    assert_eq!(first.columns[0].type_name, "int4");
    assert_eq!(first.columns[1].type_name, "text");
    assert_eq!(
        first.rows[0][0].as_ref().map(Cell::text).as_deref(),
        Some("1")
    );
    assert_eq!(
        first.rows[99][0].as_ref().map(Cell::text).as_deref(),
        Some("100")
    );
    assert!(first.estimate.is_some());
    let cursor = first.cursor.clone().expect("a cursor handle");
    assert_eq!(engine.open_cursors().len(), 1);

    let second = engine.fetch(&cursor, caps, "tester").await.unwrap();
    assert_eq!(
        second.rows[0][0].as_ref().map(Cell::text).as_deref(),
        Some("101")
    );
    assert_eq!(second.row_count, 100);
    assert_eq!(second.cursor.as_deref(), Some(cursor.as_str()));

    let third = engine.fetch(&cursor, caps, "tester").await.unwrap();
    assert_eq!(third.row_count, 50);
    assert!(third.cursor.is_none());
    assert!(!third.truncated);
    assert!(engine.open_cursors().is_empty());

    let gone = engine.fetch(&cursor, caps, "tester").await.unwrap_err();
    assert_eq!(gone.id(), ErrorId::HandleState);
}

#[tokio::test]
async fn a_failing_fetch_closes_only_its_own_cursor() {
    let Some(scratch) = support::scratch().await else {
        return;
    };
    let engine = engine_with_rows(&scratch, 250).await;
    let caps = Caps {
        row_cap: 100,
        byte_cap: 1_000_000,
        cell_cap: ownpg_core::shape::CELL_CAP_BYTES,
    };
    let kept = engine
        .run_read_paged("SELECT id FROM big ORDER BY id", true, caps, "alice")
        .await
        .unwrap()
        .cursor
        .expect("alice holds a cursor");
    let failing = engine
        .run_read_paged(
            "SELECT 1 / (id - 150) FROM big ORDER BY id",
            true,
            caps,
            "bob",
        )
        .await
        .unwrap()
        .cursor
        .expect("bob holds a cursor");
    assert_eq!(engine.open_cursors().len(), 2);
    let error = engine.fetch(&failing, caps, "bob").await.unwrap_err();
    assert_eq!(error.id(), ErrorId::SqlFailed);
    let gone = engine.fetch(&failing, caps, "bob").await.unwrap_err();
    assert_eq!(gone.id(), ErrorId::HandleState);
    let next = engine.fetch(&kept, caps, "alice").await.unwrap();
    assert_eq!(
        next.rows[0][0].as_ref().map(Cell::text).as_deref(),
        Some("101")
    );
}

#[tokio::test]
async fn a_small_select_leaves_no_cursor_and_the_transaction_ends() {
    let Some(scratch) = support::scratch().await else {
        return;
    };
    let engine = engine_with_rows(&scratch, 5).await;
    let caps = Caps {
        row_cap: 100,
        byte_cap: 1_000_000,
        cell_cap: ownpg_core::shape::CELL_CAP_BYTES,
    };
    let outcome = engine
        .run_read_paged("SELECT count(*) FROM big", true, caps, "tester")
        .await
        .unwrap();
    assert_eq!(outcome.row_count, 1);
    assert_eq!(
        outcome.rows[0][0].as_ref().map(Cell::text).as_deref(),
        Some("5")
    );
    assert!(outcome.cursor.is_none());
    assert!(engine.open_cursors().is_empty());
    let state = engine
        .run_read("SHOW transaction_read_only", caps)
        .await
        .unwrap();
    assert_eq!(
        state.rows[0][0].as_ref().map(Cell::text).as_deref(),
        Some("on")
    );
}

#[tokio::test]
async fn a_write_that_slips_past_the_classifier_is_stopped_by_the_read_only_transaction() {
    let Some(scratch) = support::scratch().await else {
        return;
    };
    let engine = engine_with_rows(&scratch, 3).await;
    let caps = Caps {
        row_cap: 10,
        byte_cap: 10_000,
        cell_cap: ownpg_core::shape::CELL_CAP_BYTES,
    };
    let error = engine.run_read("DELETE FROM big", caps).await.unwrap_err();
    assert_eq!(error.id(), ErrorId::SqlFailed);
    assert!(error.to_string().contains("25006"), "{error}");
    let after = engine
        .run_read_paged("SELECT count(*) FROM big", true, caps, "tester")
        .await
        .unwrap();
    assert_eq!(
        after.rows[0][0].as_ref().map(Cell::text).as_deref(),
        Some("3")
    );
}

#[tokio::test]
async fn a_lost_connection_is_reconnected_once_and_cursors_are_gone() {
    let Some(scratch) = support::scratch().await else {
        return;
    };
    let engine = engine_with_rows(&scratch, 300).await;
    let caps = Caps {
        row_cap: 100,
        byte_cap: 1_000_000,
        cell_cap: ownpg_core::shape::CELL_CAP_BYTES,
    };
    let first = engine
        .run_read_paged("SELECT id FROM big ORDER BY id", true, caps, "tester")
        .await
        .unwrap();
    let cursor = first.cursor.clone().unwrap();
    let details = engine.details();
    let killer = scratch.client().await;
    killer
        .execute(
            "SELECT pg_terminate_backend(pid) FROM pg_stat_activity WHERE application_name = $1 AND datname = $2 AND pid <> pg_backend_pid()",
            &[&configured_application_name(&engine), &scratch.database],
        )
        .await
        .unwrap();
    tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    let again = engine
        .run_read_paged("SELECT 1", true, caps, "tester")
        .await
        .expect("the engine reconnects once");
    assert_eq!(
        again.rows[0][0].as_ref().map(Cell::text).as_deref(),
        Some("1")
    );
    let gone = engine.fetch(&cursor, caps, "tester").await.unwrap_err();
    assert_eq!(gone.id(), ErrorId::HandleState);
    assert_eq!(details.database, scratch.database);
}

#[tokio::test]
async fn a_connection_lost_during_commit_reports_the_server_side_rollback() {
    let Some(scratch) = support::scratch().await else {
        return;
    };
    let client = scratch.client().await;
    client
        .batch_execute(
            "CREATE SCHEMA app; CREATE TABLE app.slow (id int); CREATE FUNCTION app.pause() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN PERFORM pg_sleep(5); RETURN NULL; END $$; CREATE CONSTRAINT TRIGGER pause_at_commit AFTER INSERT ON app.slow DEFERRABLE INITIALLY DEFERRED FOR EACH ROW EXECUTE FUNCTION app.pause();",
        )
        .await
        .unwrap();
    let settings = scratch.settings(FlagLayer {
        schema: Some("app".to_owned()),
        ..FlagLayer::default()
    });
    let engine = Engine::start(Arc::new(settings), Hints::default())
        .await
        .expect("the engine starts");
    let caps = Caps {
        row_cap: 100,
        byte_cap: 1_000_000,
        cell_cap: ownpg_core::shape::CELL_CAP_BYTES,
    };
    let handle = engine.begin_transaction("tester").await.unwrap();
    engine
        .run_write(
            "INSERT INTO app.slow VALUES (1)",
            caps,
            "tester",
            Some(&handle.id),
            false,
        )
        .await
        .unwrap();
    let application = configured_application_name(&engine);
    let terminate = async {
        for _ in 0..100 {
            let killed: i64 = client
                .query_one(
                    "SELECT count(pg_terminate_backend(pid)) FROM pg_stat_activity WHERE application_name = $1 AND datname = $2 AND wait_event = 'PgSleep'",
                    &[&application, &scratch.database],
                )
                .await
                .unwrap()
                .get(0);
            if killed > 0 {
                return true;
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
        false
    };
    let (outcome, terminated) = tokio::join!(engine.commit(&handle.id, "tester"), terminate);
    assert!(terminated, "the COMMIT never reached the deferred trigger");
    let error = outcome.unwrap_err();
    assert_eq!(error.id(), ErrorId::HandleState, "{error}");
    assert!(
        error.to_string().contains("the server aborted transaction"),
        "{error}"
    );
    let rows: i64 = client
        .query_one("SELECT count(*) FROM app.slow", &[])
        .await
        .unwrap()
        .get(0);
    assert_eq!(rows, 0);
}

fn configured_application_name(engine: &Engine) -> String {
    engine.settings().connection.application_name.value.clone()
}

#[tokio::test]
async fn expired_cursors_are_swept_and_the_transaction_ends() {
    let Some(scratch) = support::scratch().await else {
        return;
    };
    let client = scratch.client().await;
    client
        .batch_execute("CREATE SCHEMA app; CREATE TABLE app.big AS SELECT g AS id FROM generate_series(1, 300) g;")
        .await
        .unwrap();
    let settings = scratch.settings_with(
        FlagLayer {
            schema: Some("app".to_owned()),
            ..FlagLayer::default()
        },
        &[("OWNPG_HANDLE_EXPIRY", "1"), ("OWNPG_CURSOR_EXPIRY", "1")],
    );
    let engine = Engine::start(Arc::new(settings), Hints::default())
        .await
        .unwrap();
    let caps = Caps {
        row_cap: 100,
        byte_cap: 1_000_000,
        cell_cap: ownpg_core::shape::CELL_CAP_BYTES,
    };
    let first = engine
        .run_read_paged("SELECT id FROM big ORDER BY id", true, caps, "tester")
        .await
        .unwrap();
    assert!(first.cursor.is_some());
    tokio::time::sleep(std::time::Duration::from_millis(1_200)).await;
    assert_eq!(engine.sweep().await.unwrap(), 1);
    assert!(engine.open_cursors().is_empty());
    let state = engine
        .run_read_paged("SELECT 1", true, caps, "tester")
        .await
        .unwrap();
    assert_eq!(state.row_count, 1);
}

#[tokio::test]
async fn a_cursor_answers_only_the_principal_that_opened_it() {
    let Some(scratch) = support::scratch().await else {
        return;
    };
    let engine = engine_with_rows(&scratch, 250).await;
    let caps = Caps {
        row_cap: 100,
        byte_cap: 1_000_000,
        cell_cap: ownpg_core::shape::CELL_CAP_BYTES,
    };
    let first = engine
        .run_read_paged("SELECT id FROM big ORDER BY id", true, caps, "alice")
        .await
        .unwrap();
    let cursor = first.cursor.clone().unwrap();
    let refused = engine.fetch(&cursor, caps, "bob").await.unwrap_err();
    assert_eq!(refused.id(), ErrorId::HandleState);
    assert!(
        refused.to_string().contains("another principal"),
        "{refused}"
    );
    let refused = engine.close_cursor(&cursor, "bob").await.unwrap_err();
    assert!(
        refused.to_string().contains("another principal"),
        "{refused}"
    );
    let second = engine.fetch(&cursor, caps, "alice").await.unwrap();
    assert_eq!(second.row_count, 100);
    engine.close_cursor(&cursor, "alice").await.unwrap();
    assert!(engine.open_cursors().is_empty());
}

#[tokio::test]
async fn pooled_mode_pins_every_setting_per_transaction_with_set_local() {
    let Some(scratch) = support::scratch().await else {
        return;
    };
    scratch
        .client()
        .await
        .batch_execute("CREATE SCHEMA app; CREATE TABLE app.big (id int primary key, name text)")
        .await
        .unwrap();
    let settings = scratch.settings_with(
        FlagLayer {
            schema: Some("app".to_owned()),
            ..FlagLayer::default()
        },
        &[("OWNPG_POOLED", "true"), ("OWNPG_STATEMENT_TIMEOUT", "7")],
    );
    let engine = Engine::start(Arc::new(settings), Hints::default())
        .await
        .unwrap();
    assert!(engine.details().pooled);
    let caps = Caps {
        row_cap: 10,
        byte_cap: 100_000,
        cell_cap: ownpg_core::shape::CELL_CAP_BYTES,
    };
    let search_path = engine.run_read("SHOW search_path", caps).await.unwrap();
    assert_eq!(
        search_path.rows[0][0].as_ref().map(Cell::text).as_deref(),
        Some(r#""""#)
    );
    let timeout = engine
        .run_read("SHOW statement_timeout", caps)
        .await
        .unwrap();
    assert_eq!(
        timeout.rows[0][0].as_ref().map(Cell::text).as_deref(),
        Some("7s")
    );
    let encoding = engine.run_read("SHOW client_encoding", caps).await.unwrap();
    assert_eq!(
        encoding.rows[0][0].as_ref().map(Cell::text).as_deref(),
        Some("UTF8")
    );
    let inserted = engine
        .run_write(
            "INSERT INTO app.big (id, name) VALUES (1, 'one') RETURNING id",
            caps,
            "tester",
            None,
            false,
        )
        .await
        .unwrap();
    assert_eq!(
        inserted.rows[0][0].as_ref().map(Cell::text).as_deref(),
        Some("1")
    );
    let handle = engine.begin_transaction("tester").await.unwrap();
    let inside = engine
        .run_write(
            "SHOW statement_timeout",
            caps,
            "tester",
            Some(&handle.id),
            false,
        )
        .await
        .unwrap();
    assert_eq!(
        inside.rows[0][0].as_ref().map(Cell::text).as_deref(),
        Some("7s")
    );
    engine.commit(&handle.id, "tester").await.unwrap();
    let outside: String = scratch
        .client()
        .await
        .query_one("SHOW statement_timeout", &[])
        .await
        .unwrap()
        .get(0);
    assert_ne!(
        outside, "7s",
        "SET LOCAL must not leak past the transaction"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn pooled_handles_give_each_principal_its_own_connection() {
    let Some(scratch) = support::scratch().await else {
        return;
    };
    scratch
        .client()
        .await
        .batch_execute("CREATE SCHEMA app; CREATE TABLE app.big (id int primary key, name text)")
        .await
        .unwrap();
    let settings = scratch.settings(FlagLayer {
        schema: Some("app".to_owned()),
        ..FlagLayer::default()
    });
    let engine = Engine::start_pooled(Arc::new(settings), Hints::default())
        .await
        .unwrap();
    let caps = Caps {
        row_cap: 10,
        byte_cap: 100_000,
        cell_cap: ownpg_core::shape::CELL_CAP_BYTES,
    };
    let alice = engine.begin_transaction("alice").await.unwrap();
    let bob = engine.begin_transaction("bob").await.unwrap();
    assert_ne!(alice.id, bob.id);
    assert_eq!(engine.open_transaction_count(), 2);
    let again = engine.begin_transaction("alice").await.unwrap_err();
    assert!(again.to_string().contains(&alice.id), "{again}");
    engine
        .run_write(
            "INSERT INTO app.big (id, name) VALUES (1, 'alice')",
            caps,
            "alice",
            Some(&alice.id),
            false,
        )
        .await
        .unwrap();
    let stolen = engine
        .run_write("SELECT 1", caps, "bob", Some(&alice.id), false)
        .await
        .unwrap_err();
    assert!(stolen.to_string().contains("another principal"), "{stolen}");
    let plain = engine
        .run_write(
            "INSERT INTO app.big (id, name) VALUES (2, 'carol') RETURNING id",
            caps,
            "carol",
            None,
            false,
        )
        .await
        .unwrap();
    assert_eq!(
        plain.rows[0][0].as_ref().map(Cell::text).as_deref(),
        Some("2")
    );
    let unseen = engine
        .run_read("SELECT count(*) FROM big", caps)
        .await
        .unwrap();
    assert_eq!(
        unseen.rows[0][0].as_ref().map(Cell::text).as_deref(),
        Some("1")
    );
    let saved = engine.savepoint(&alice.id, "alice", "s1").await.unwrap();
    assert_eq!(saved.savepoints, ["s1"]);
    engine.rollback_to(&alice.id, "alice", "s1").await.unwrap();
    let committed = engine.commit(&alice.id, "alice").await.unwrap();
    assert_eq!(committed.statement_count, 1);
    let rolled = engine.rollback(&bob.id, "bob").await.unwrap();
    assert_eq!(rolled.state.as_str(), "rolled_back");
    assert_eq!(engine.open_transaction_count(), 0);
    let status = engine.transaction_status(&alice.id, "alice").await.unwrap();
    assert_eq!(status.state.as_str(), "committed");
    let seen = engine
        .run_read("SELECT count(*) FROM big", caps)
        .await
        .unwrap();
    assert_eq!(
        seen.rows[0][0].as_ref().map(Cell::text).as_deref(),
        Some("2")
    );
    engine.release_everything().await.unwrap();
}

#[tokio::test]
async fn the_second_local_connection_closes_with_the_handle() {
    let Some(scratch) = support::scratch().await else {
        return;
    };
    let engine = engine_with_rows(&scratch, 5).await;
    let caps = Caps {
        row_cap: 10,
        byte_cap: 100_000,
        cell_cap: ownpg_core::shape::CELL_CAP_BYTES,
    };
    let watcher = scratch.client().await;
    let row_count = || async {
        let row = watcher
            .query_one(
                "SELECT count(*)::int4 FROM pg_stat_activity WHERE datname = current_database() AND application_name LIKE 'ownpg/%'",
                &[],
            )
            .await
            .unwrap();
        row.get::<_, i32>(0)
    };
    assert_eq!(row_count().await, 1);
    let handle = engine.begin_transaction("tester").await.unwrap();
    let read = engine
        .run_read("SELECT count(*) FROM big", caps)
        .await
        .unwrap();
    assert_eq!(
        read.rows[0][0].as_ref().map(Cell::text).as_deref(),
        Some("5")
    );
    assert_eq!(
        row_count().await,
        2,
        "the read opened the second connection"
    );
    engine.commit(&handle.id, "tester").await.unwrap();
    for _ in 0..50 {
        if row_count().await == 1 {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
    assert_eq!(
        row_count().await,
        1,
        "the second connection closes with the handle"
    );
}

#[tokio::test]
async fn pooled_mode_runs_vacuum_outside_the_transaction_block() {
    let Some(scratch) = support::scratch().await else {
        return;
    };
    scratch
        .client()
        .await
        .batch_execute("CREATE SCHEMA app; CREATE TABLE app.big (id int primary key, name text)")
        .await
        .unwrap();
    let settings = scratch.settings_with(
        FlagLayer {
            schema: Some("app".to_owned()),
            ..FlagLayer::default()
        },
        &[("OWNPG_POOLED", "true")],
    );
    let engine = Engine::start(Arc::new(settings), Hints::default())
        .await
        .unwrap();
    let caps = Caps {
        row_cap: 10,
        byte_cap: 100_000,
        cell_cap: ownpg_core::shape::CELL_CAP_BYTES,
    };
    engine
        .run_write("VACUUM app.big", caps, "tester", None, true)
        .await
        .expect("VACUUM runs bare in pooled mode");
    let wrapped = engine
        .run_write("VACUUM app.big", caps, "tester", None, false)
        .await
        .unwrap_err();
    assert_eq!(wrapped.id(), ErrorId::SqlFailed, "{wrapped}");
}

#[tokio::test]
async fn a_failed_copy_inside_a_handle_leaves_the_handle_usable_and_committable() {
    let Some(scratch) = support::scratch().await else {
        return;
    };
    let engine = engine_with_rows(&scratch, 3).await;
    let caps = Caps {
        row_cap: 10,
        byte_cap: 100_000,
        cell_cap: ownpg_core::shape::CELL_CAP_BYTES,
    };
    let handle = engine.begin_transaction("tester").await.unwrap();
    let failed = engine
        .copy_in(
            "COPY app.big (id, name) FROM STDIN",
            b"not-a-number\tx\n",
            "tester",
            Some(&handle.id),
            None,
        )
        .await
        .unwrap_err();
    assert_eq!(failed.id(), ErrorId::SqlFailed, "{failed}");
    let inserted = engine
        .run_write(
            "INSERT INTO app.big (id, name) VALUES (10, 'ten') RETURNING id",
            caps,
            "tester",
            Some(&handle.id),
            false,
        )
        .await
        .expect("the handle is still usable after the failed COPY");
    assert_eq!(
        inserted.rows[0][0].as_ref().map(Cell::text).as_deref(),
        Some("10")
    );
    let committed = engine.commit(&handle.id, "tester").await.unwrap();
    assert_eq!(committed.state.as_str(), "committed");
    let seen = engine
        .run_read("SELECT count(*) FROM big", caps)
        .await
        .unwrap();
    assert_eq!(
        seen.rows[0][0].as_ref().map(Cell::text).as_deref(),
        Some("4")
    );
}

#[tokio::test]
async fn a_handle_opens_beside_a_live_cursor_and_close_releases_the_cursor() {
    let Some(scratch) = support::scratch().await else {
        return;
    };
    let engine = engine_with_rows(&scratch, 30).await;
    let caps = Caps {
        row_cap: 5,
        byte_cap: 100_000,
        cell_cap: ownpg_core::shape::CELL_CAP_BYTES,
    };
    let page = engine
        .run_read_paged("SELECT id FROM big ORDER BY id", true, caps, "tester")
        .await
        .unwrap();
    let cursor = page.cursor.clone().expect("a cursor for the paged read");
    let beside = engine.begin_transaction("tester").await.unwrap();
    let next = engine.fetch(&cursor, caps, "tester").await.unwrap();
    assert_eq!(next.row_count, 5);
    engine.rollback(&beside.id, "tester").await.unwrap();
    let stranger = engine
        .close_cursor(&cursor, "someone-else")
        .await
        .unwrap_err();
    assert_eq!(stranger.id(), ErrorId::HandleState);
    engine.close_cursor(&cursor, "tester").await.unwrap();
    let gone = engine.fetch(&cursor, caps, "tester").await.unwrap_err();
    assert_eq!(gone.id(), ErrorId::HandleState);
    let handle = engine.begin_transaction("tester").await.unwrap();
    engine.rollback(&handle.id, "tester").await.unwrap();
}

#[tokio::test]
async fn the_cursor_cap_is_refused_rather_than_silently_downgraded() {
    let Some(scratch) = support::scratch().await else {
        return;
    };
    let engine = engine_with_rows(&scratch, 30).await;
    let caps = Caps {
        row_cap: 5,
        byte_cap: 100_000,
        cell_cap: ownpg_core::shape::CELL_CAP_BYTES,
    };
    let mut cursors = Vec::new();
    for _ in 0..8 {
        let page = engine
            .run_read_paged("SELECT id FROM big ORDER BY id", true, caps, "tester")
            .await
            .unwrap();
        cursors.push(page.cursor.expect("a cursor"));
    }
    let refused = engine
        .run_read_paged("SELECT id FROM big ORDER BY id", true, caps, "tester")
        .await
        .unwrap_err();
    assert_eq!(refused.id(), ErrorId::HandleState, "{refused}");
    assert!(refused.to_string().contains("cap"), "{refused}");
    let plain = engine
        .run_read("SELECT count(*) FROM big", caps)
        .await
        .expect("reads without a cursor still run");
    assert_eq!(
        plain.rows[0][0].as_ref().map(Cell::text).as_deref(),
        Some("30")
    );
    for cursor in cursors {
        engine.close_cursor(&cursor, "tester").await.unwrap();
    }
}

#[tokio::test]
async fn the_status_of_a_handle_is_only_shown_to_its_owner() {
    let Some(scratch) = support::scratch().await else {
        return;
    };
    let engine = engine_with_rows(&scratch, 1).await;
    let handle = engine.begin_transaction("alice").await.unwrap();
    let peek = engine
        .transaction_status(&handle.id, "bob")
        .await
        .unwrap_err();
    assert_eq!(peek.id(), ErrorId::HandleState);
    assert!(peek.to_string().contains("another principal"), "{peek}");
    let own = engine
        .transaction_status(&handle.id, "alice")
        .await
        .unwrap();
    assert_eq!(own.principal, "alice");
    engine.rollback(&handle.id, "alice").await.unwrap();
    let closed = engine.transaction_status(&handle.id, "bob").await.unwrap();
    assert_eq!(closed.state.as_str(), "rolled_back");
    assert!(closed.principal.is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn abandoned_pooled_cursors_are_released_by_the_sweep() {
    let Some(scratch) = support::scratch().await else {
        return;
    };
    scratch
        .client()
        .await
        .batch_execute("CREATE SCHEMA app; CREATE TABLE app.big (id int primary key); INSERT INTO app.big SELECT g FROM generate_series(1, 40) g")
        .await
        .unwrap();
    let settings = scratch.settings_with(
        FlagLayer {
            schema: Some("app".to_owned()),
            ..FlagLayer::default()
        },
        &[
            ("OWNPG_CURSOR_EXPIRY", "1"),
            ("OWNPG_HANDLE_EXPIRY", "1"),
            ("OWNPG_POOL_SIZE", "2"),
            ("OWNPG_CONNECT_TIMEOUT", "2"),
        ],
    );
    let engine = Engine::start_pooled(Arc::new(settings), Hints::default())
        .await
        .unwrap();
    let caps = Caps {
        row_cap: 5,
        byte_cap: 100_000,
        cell_cap: ownpg_core::shape::CELL_CAP_BYTES,
    };
    for principal in ["a", "b"] {
        engine
            .run_read_paged("SELECT id FROM app.big ORDER BY id", true, caps, principal)
            .await
            .unwrap();
    }
    let third = engine
        .run_read_paged("SELECT id FROM app.big ORDER BY id", true, caps, "c")
        .await
        .expect("a pinned lane with room is reused instead of exhausting the pool");
    assert!(third.cursor.is_some());
    tokio::time::sleep(std::time::Duration::from_millis(1_500)).await;
    let swept = engine.sweep().await.unwrap();
    assert!(swept >= 3, "{swept}");
    assert!(engine.open_cursors().is_empty());
    let handle = engine.begin_transaction("a").await.unwrap();
    engine.rollback(&handle.id, "a").await.unwrap();
    engine.release_everything().await.unwrap();
}

#[tokio::test]
async fn a_call_with_its_own_timeout_outlives_a_shorter_transaction_timeout() {
    let Some(scratch) = support::scratch().await else {
        return;
    };
    scratch
        .client()
        .await
        .batch_execute("CREATE SCHEMA app")
        .await
        .unwrap();
    let settings = scratch.settings_with(
        FlagLayer {
            schema: Some("app".to_owned()),
            ..FlagLayer::default()
        },
        &[("OWNPG_TRANSACTION_TIMEOUT", "1")],
    );
    let engine = Engine::start(Arc::new(settings), Hints::default())
        .await
        .expect("the engine starts");
    if !engine.features().supports_transaction_timeout() {
        eprintln!("this server does not support transaction_timeout; the test is skipped");
        return;
    }
    let caps = Caps {
        row_cap: 10,
        byte_cap: 1_000_000,
        cell_cap: ownpg_core::shape::CELL_CAP_BYTES,
    };
    engine
        .run_write_reporting_pid(
            "SELECT pg_sleep(2)",
            caps,
            "tester",
            None,
            false,
            Some(std::time::Duration::from_secs(10)),
            None,
        )
        .await
        .expect("the per-call timeout lifts the transaction timeout for this call");
    let restored = engine
        .run_read("SHOW transaction_timeout", caps)
        .await
        .unwrap();
    assert_eq!(
        restored.rows[0][0].as_ref().map(Cell::text).as_deref(),
        Some("1s")
    );
}

async fn engine_with_transaction_timeout(scratch: &support::Scratch, seconds: &str) -> Engine {
    scratch
        .client()
        .await
        .batch_execute("CREATE SCHEMA app; CREATE TABLE app.t (id int)")
        .await
        .unwrap();
    let settings = scratch.settings_with(
        FlagLayer {
            schema: Some("app".to_owned()),
            ..FlagLayer::default()
        },
        &[("OWNPG_TRANSACTION_TIMEOUT", seconds)],
    );
    Engine::start(Arc::new(settings), Hints::default())
        .await
        .expect("the engine starts")
}

#[tokio::test]
async fn a_busy_handle_still_expires_at_the_transaction_timeout() {
    let Some(scratch) = support::scratch().await else {
        return;
    };
    let engine = engine_with_transaction_timeout(&scratch, "1").await;
    let caps = Caps {
        row_cap: 10,
        byte_cap: 1_000_000,
        cell_cap: ownpg_core::shape::CELL_CAP_BYTES,
    };
    let handle = engine.begin_transaction("tester").await.unwrap();
    for id in 1..=2 {
        engine
            .run_write(
                &format!("INSERT INTO app.t VALUES ({id})"),
                caps,
                "tester",
                Some(&handle.id),
                false,
            )
            .await
            .expect("the handle is inside its lifetime");
        tokio::time::sleep(std::time::Duration::from_millis(600)).await;
    }
    let late = engine
        .run_write(
            "INSERT INTO app.t VALUES (3)",
            caps,
            "tester",
            Some(&handle.id),
            false,
        )
        .await
        .unwrap_err();
    assert_eq!(late.id(), ErrorId::HandleState, "{late}");
    assert!(late.to_string().contains("expired"), "{late}");
    let rows: i64 = scratch
        .client()
        .await
        .query_one("SELECT count(*) FROM app.t", &[])
        .await
        .unwrap()
        .get(0);
    assert_eq!(rows, 0);
}

#[tokio::test]
async fn a_long_call_inside_a_handle_leaves_time_to_commit() {
    let Some(scratch) = support::scratch().await else {
        return;
    };
    let engine = engine_with_transaction_timeout(&scratch, "1").await;
    let caps = Caps {
        row_cap: 10,
        byte_cap: 1_000_000,
        cell_cap: ownpg_core::shape::CELL_CAP_BYTES,
    };
    let handle = engine.begin_transaction("tester").await.unwrap();
    engine
        .run_write_reporting_pid(
            "INSERT INTO app.t SELECT 1 FROM pg_sleep(2)",
            caps,
            "tester",
            Some(&handle.id),
            false,
            Some(std::time::Duration::from_secs(10)),
            None,
        )
        .await
        .expect("the per-call timeout lifts the transaction timeout for this call");
    let committed = engine.commit(&handle.id, "tester").await.unwrap();
    assert_eq!(committed.state, ownpg_core::engine::HandleState::Committed);
    let rows: i64 = scratch
        .client()
        .await
        .query_one("SELECT count(*) FROM app.t", &[])
        .await
        .unwrap()
        .get(0);
    assert_eq!(rows, 1);
}

#[tokio::test]
async fn open_handles_leave_one_pooled_connection_free_for_other_calls() {
    let Some(scratch) = support::scratch().await else {
        return;
    };
    scratch
        .client()
        .await
        .batch_execute("CREATE SCHEMA app")
        .await
        .unwrap();
    let settings = scratch.settings_with(
        FlagLayer {
            schema: Some("app".to_owned()),
            mode: Some(ownpg_core::config::Mode::ReadWrite),
            http: ownpg_core::config::HttpFlags {
                enabled: true,
                bind: Some("127.0.0.1:0".to_owned()),
                auth: None,
            },
            ..FlagLayer::default()
        },
        &[("OWNPG_POOL_SIZE", "2")],
    );
    let engine = Engine::start_pooled(Arc::new(settings), Hints::default())
        .await
        .expect("the pooled engine starts");
    assert_eq!(engine.pool_size(), Some(2));
    let at_rest = engine
        .pool_status()
        .expect("a pooled engine reports its pool");
    assert_eq!((at_rest.max, at_rest.used, at_rest.waiting), (2, 0, 0));
    let caps = Caps {
        row_cap: 10,
        byte_cap: 1_000_000,
        cell_cap: ownpg_core::shape::CELL_CAP_BYTES,
    };
    engine.begin_transaction("alice").await.unwrap();
    let holding = engine.pool_status().unwrap();
    assert_eq!(holding.used, 1, "{holding:?}");
    let refused = engine.begin_transaction("bob").await.unwrap_err();
    assert_eq!(refused.id(), ErrorId::HandleState);
    let read = engine.run_read("SELECT 1", caps).await.unwrap();
    assert_eq!(read.row_count, 1);
}

const SMALL: Caps = Caps {
    row_cap: 10,
    byte_cap: 100_000,
    cell_cap: ownpg_core::shape::CELL_CAP_BYTES,
};

fn only_cell(rows: &ownpg_core::shape::ResultSet) -> Option<String> {
    rows.rows
        .first()
        .and_then(|row| row.first())
        .and_then(|cell| cell.as_ref().map(Cell::text))
}

#[tokio::test]
async fn a_commit_never_reports_success_for_a_transaction_whose_connection_was_replaced() {
    let Some(scratch) = support::scratch().await else {
        return;
    };
    let engine = engine_with_rows(&scratch, 3).await;
    let handle = engine.begin_transaction("tester").await.unwrap();
    engine
        .run_write(
            "INSERT INTO app.big VALUES (10, 'ten')",
            SMALL,
            "tester",
            Some(&handle.id),
            false,
        )
        .await
        .unwrap();
    let killer = scratch.client().await;
    killer
        .execute(
            "SELECT pg_terminate_backend(pid) FROM pg_stat_activity WHERE application_name = $1 AND datname = $2 AND pid <> pg_backend_pid()",
            &[&configured_application_name(&engine), &scratch.database],
        )
        .await
        .unwrap();
    tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    assert_eq!(
        engine.readiness().await,
        ownpg_core::engine::Readiness::Ready
    );
    let refused = engine.commit(&handle.id, "tester").await.unwrap_err();
    assert_eq!(refused.id(), ErrorId::HandleState, "{refused}");
    assert!(
        refused.remedy().contains("send the statements again"),
        "{}",
        refused.remedy()
    );
    let seen = engine
        .run_read("SELECT count(*) FROM big", SMALL)
        .await
        .unwrap();
    assert_eq!(only_cell(&seen).as_deref(), Some("3"));
}

#[tokio::test]
async fn the_sweeper_leaves_the_settings_and_locks_of_an_open_transaction_alone() {
    let Some(scratch) = support::scratch().await else {
        return;
    };
    let engine = engine_with_rows(&scratch, 1).await;
    let handle = engine.begin_transaction("tester").await.unwrap();
    for sql in [
        "SELECT set_config('app.tenant', '7', true)",
        "SELECT pg_advisory_lock(42)",
    ] {
        engine
            .run_write(sql, SMALL, "tester", Some(&handle.id), false)
            .await
            .unwrap();
    }
    engine.sweep().await.unwrap();
    let tenant = engine
        .run_write(
            "SELECT current_setting('app.tenant', true)",
            SMALL,
            "tester",
            Some(&handle.id),
            false,
        )
        .await
        .unwrap();
    assert_eq!(only_cell(&tenant).as_deref(), Some("7"));
    let watcher = scratch.client().await;
    let is_free: bool = watcher
        .query_one("SELECT pg_try_advisory_lock(42)", &[])
        .await
        .unwrap()
        .get(0);
    assert!(!is_free, "the lock of the open transaction was released");
    engine.rollback(&handle.id, "tester").await.unwrap();
}

#[tokio::test]
async fn a_second_commit_says_that_the_work_is_saved() {
    let Some(scratch) = support::scratch().await else {
        return;
    };
    let engine = engine_with_rows(&scratch, 1).await;
    let handle = engine.begin_transaction("tester").await.unwrap();
    engine.commit(&handle.id, "tester").await.unwrap();
    let again = engine.commit(&handle.id, "tester").await.unwrap_err();
    assert!(again.to_string().contains("committed"), "{again}");
    assert!(again.remedy().contains("saved"), "{}", again.remedy());
    let status = engine
        .transaction_status(&handle.id, "tester")
        .await
        .unwrap();
    assert!(status.advice.unwrap().contains("send none of them again"));
    let stranger = engine
        .commit("0123456789abcdef", "tester")
        .await
        .unwrap_err();
    assert!(
        stranger.remedy().contains("Read the rows"),
        "{}",
        stranger.remedy()
    );
}

#[tokio::test]
async fn a_read_in_a_transaction_sees_its_changes_and_changes_nothing() {
    let Some(scratch) = support::scratch().await else {
        return;
    };
    let engine = engine_with_rows(&scratch, 2).await;
    let handle = engine.begin_transaction("tester").await.unwrap();
    engine
        .run_write(
            "INSERT INTO app.big VALUES (10, 'ten')",
            SMALL,
            "tester",
            Some(&handle.id),
            false,
        )
        .await
        .unwrap();
    let count = "SELECT count(*) FROM big";
    let inside = engine
        .read_in_handle(&handle.id, "tester", count, SMALL)
        .await
        .unwrap();
    assert_eq!(only_cell(&inside).as_deref(), Some("3"));
    let outside = engine.run_read(count, SMALL).await.unwrap();
    assert_eq!(only_cell(&outside).as_deref(), Some("2"));
    let refused = engine
        .read_in_handle(&handle.id, "tester", "DELETE FROM big", SMALL)
        .await
        .unwrap_err();
    assert!(refused.to_string().contains("read-only"), "{refused}");
    engine.commit(&handle.id, "tester").await.unwrap();
    let after = engine.run_read(count, SMALL).await.unwrap();
    assert_eq!(only_cell(&after).as_deref(), Some("3"));
}

#[tokio::test]
async fn each_page_of_a_read_says_which_row_it_starts_from() {
    let Some(scratch) = support::scratch().await else {
        return;
    };
    let engine = engine_with_rows(&scratch, 25).await;
    let first = engine
        .run_read_paged("SELECT id FROM big ORDER BY id", true, SMALL, "tester")
        .await
        .unwrap();
    assert_eq!(first.first_row, Some(1));
    let cursor = first.cursor.clone().unwrap();
    let second = engine.fetch(&cursor, SMALL, "tester").await.unwrap();
    assert_eq!(second.first_row, Some(11));
    let last = engine.fetch(&cursor, SMALL, "tester").await.unwrap();
    assert_eq!(last.first_row, Some(21));
    assert_eq!(last.row_count, 5);
}
