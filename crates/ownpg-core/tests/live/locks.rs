use crate::lifecycle::{Rig, Setup, plain, rig};
use crate::support;

use std::time::Duration;

use ownpg_core::config::{FlagLayer, Mode};
use ownpg_core::identity::Principal;
use serde_json::{Value, json};

fn caller(name: &str) -> Principal {
    Principal::local(Some(name))
}

fn in_session(name: &str, session: &str) -> Principal {
    Principal {
        session: Some(session.to_owned()),
        ..caller(name)
    }
}

async fn write(rig: &Rig, principal: Principal, sql: &str) -> Value {
    let (is_done, answer) = rig
        .as_caller(principal, "pg_run_write", json!({ "sql": sql }))
        .await;
    assert!(is_done, "{sql}: {answer}");
    answer
}

fn first_cell(answer: &Value) -> String {
    answer["rows"][0][0]
        .as_str()
        .map_or_else(|| answer["rows"][0][0].to_string(), str::to_owned)
}

fn notes_of(answer: &Value) -> String {
    answer["notes"].to_string()
}

async fn is_free(watcher: &tokio_postgres::Client, key: i64) -> bool {
    let is_taken: bool = watcher
        .query_one("SELECT pg_catalog.pg_try_advisory_lock($1)", &[&key])
        .await
        .unwrap()
        .get(0);
    if is_taken {
        watcher
            .execute("SELECT pg_catalog.pg_advisory_unlock($1)", &[&key])
            .await
            .unwrap();
    }
    is_taken
}

async fn becomes_free(watcher: &tokio_postgres::Client, key: i64) -> bool {
    for _ in 0..100 {
        if is_free(watcher, key).await {
            return true;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    false
}

fn pooled(size: &str) -> Setup<'_> {
    Setup {
        environment: vec![("OWNPG_POOL_SIZE", size.to_owned())],
        is_pooled: true,
        ..Setup::default()
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_session_lock_lasts_until_its_caller_releases_it() {
    let Some(scratch) = support::scratch().await else {
        return;
    };
    let watcher = scratch.client().await;
    for setup in [Setup::default(), pooled("1")] {
        let is_pooled = setup.is_pooled;
        let rig = rig(&scratch, setup).await;
        let ana = || caller("ana");
        let taken = write(&rig, ana(), "SELECT pg_advisory_lock(42)").await;
        let note = notes_of(&taken);
        assert!(note.contains("holds the advisory lock 42"), "{taken}");
        assert!(note.contains("SELECT pg_advisory_unlock(42)"), "{taken}");
        let offered = taken["nextCalls"]
            .as_array()
            .unwrap()
            .iter()
            .find(|call| call["tool"] == "pg_run_write")
            .unwrap()
            .clone();
        assert!(!is_free(&watcher, 42).await, "pooled {is_pooled}");
        for _ in 0..3 {
            let (is_done, read) = rig
                .as_caller(ana(), "pg_run_query", json!({"sql": "SELECT 1"}))
                .await;
            assert!(is_done, "{read}");
            assert!(!notes_of(&read).contains("advisory"), "{read}");
        }
        rig.engine().sweep().await.unwrap();
        assert!(!is_free(&watcher, 42).await, "pooled {is_pooled}");
        let again = write(&rig, ana(), "SELECT pg_try_advisory_lock(42)").await;
        assert_eq!(first_cell(&again), "t", "it is the same session: {again}");
        write(&rig, ana(), "SELECT pg_advisory_unlock(42)").await;
        assert!(!is_free(&watcher, 42).await, "it was taken twice");
        let (is_done, released) = rig
            .as_caller(ana(), "pg_run_write", offered["arguments"].clone())
            .await;
        assert!(is_done, "{released}");
        assert_eq!(first_cell(&released), "t", "{released}");
        assert!(!notes_of(&released).contains("holds"), "{released}");
        assert!(is_free(&watcher, 42).await, "pooled {is_pooled}");
        rig.finish().await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_lock_of_one_caller_neither_blocks_nor_shows_to_another() {
    let Some(scratch) = support::scratch().await else {
        return;
    };
    let watcher = scratch.client().await;
    let rig = rig(&scratch, pooled("1")).await;
    write(&rig, caller("ana"), "SELECT pg_advisory_lock(7)").await;
    let status = rig.engine().pool_status().unwrap();
    assert_eq!(status.used, 0, "the lock takes no place in the pool");
    let ben_read = rig
        .as_caller(caller("ben"), "pg_run_query", json!({"sql": "SELECT 1"}))
        .await;
    assert!(ben_read.0, "{}", ben_read.1);
    let ben_unlock = write(&rig, caller("ben"), "SELECT pg_advisory_unlock(7)").await;
    assert_eq!(first_cell(&ben_unlock), "f", "{ben_unlock}");
    let ben_try = write(&rig, caller("ben"), "SELECT pg_try_advisory_lock(7)").await;
    assert_eq!(first_cell(&ben_try), "f", "{ben_try}");
    write(&rig, caller("ben"), "SELECT pg_advisory_unlock_all()").await;
    assert!(!is_free(&watcher, 7).await);
    for tool in ["pg_locks", "pg_triage"] {
        let (_, for_ana) = rig.as_caller(caller("ana"), tool, json!({})).await;
        assert!(
            for_ana.to_string().contains("the advisory lock 7"),
            "{for_ana}"
        );
        let (_, for_ben) = rig.as_caller(caller("ben"), tool, json!({})).await;
        assert!(
            !for_ben.to_string().contains("the advisory lock 7"),
            "{for_ben}"
        );
    }
    let (_, doctor) = rig.as_caller(caller("ben"), "pg_doctor", json!({})).await;
    assert!(
        !doctor.to_string().contains("the advisory lock 7"),
        "{doctor}"
    );
    write(&rig, caller("ana"), "SELECT pg_advisory_unlock_all()").await;
    assert!(is_free(&watcher, 7).await);
    rig.finish().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_lock_outlives_a_transaction_and_can_be_released_in_one() {
    let Some(scratch) = support::scratch().await else {
        return;
    };
    let watcher = scratch.client().await;
    for setup in [Setup::default(), pooled("2")] {
        let rig = rig(&scratch, setup).await;
        for ending in ["commit", "rollback"] {
            let begun = rig
                .done("pg_transaction", json!({"operation": "begin"}))
                .await;
            let handle = begun["handle"]["id"].clone();
            let taken = rig
                .done(
                    "pg_run_write",
                    json!({"sql": "SELECT pg_advisory_lock_shared(1, -5)", "transaction": handle}),
                )
                .await;
            assert!(
                notes_of(&taken).contains("SELECT pg_advisory_unlock_shared(1, -5)"),
                "{taken}"
            );
            let ended = rig
                .done(
                    "pg_transaction",
                    json!({"operation": ending, "handle": handle}),
                )
                .await;
            assert!(notes_of(&ended).contains("(1, -5) (shared)"), "{ended}");
            let begun = rig
                .done("pg_transaction", json!({"operation": "begin"}))
                .await;
            let handle = begun["handle"]["id"].clone();
            let released = rig
                .done(
                    "pg_run_write",
                    json!({"sql": "SELECT pg_advisory_unlock_shared(1, -5)", "transaction": handle}),
                )
                .await;
            assert_eq!(first_cell(&released), "t", "{released}");
            rig.done(
                "pg_transaction",
                json!({"operation": "commit", "handle": handle}),
            )
            .await;
            let left: i64 = watcher
                .query_one(
                    "SELECT count(*) FROM pg_catalog.pg_locks l JOIN pg_catalog.pg_database d ON d.oid = l.database WHERE l.locktype = 'advisory' AND d.datname = pg_catalog.current_database()",
                    &[],
                )
                .await
                .unwrap()
                .get(0);
            assert_eq!(left, 0, "{ending}");
        }
        rig.finish().await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_lock_from_a_block_is_named_and_one_that_the_server_ended_is_told_to_its_caller() {
    let Some(scratch) = support::scratch().await else {
        return;
    };
    let watcher = scratch.client().await;
    let rig = rig(&scratch, pooled("2")).await;
    let taken = rig
        .done(
            "pg_run_write",
            json!({"sql": "DO $$ BEGIN PERFORM pg_catalog.pg_advisory_lock(k) FROM generate_series(1, 2) k; END $$", "confirm": true}),
        )
        .await;
    assert!(
        notes_of(&taken).contains("the advisory locks 1, 2"),
        "{taken}"
    );
    assert!(!is_free(&watcher, 2).await);
    watcher
        .execute(
            "SELECT pg_catalog.pg_terminate_backend(l.pid) FROM pg_catalog.pg_locks l JOIN pg_catalog.pg_database d ON d.oid = l.database WHERE l.locktype = 'advisory' AND l.objid = 1 AND d.datname = pg_catalog.current_database()",
            &[],
        )
        .await
        .unwrap();
    assert!(becomes_free(&watcher, 2).await);
    let told = async {
        loop {
            let read = rig.done("pg_run_query", json!({"sql": "SELECT 1"})).await;
            if notes_of(&read).contains("was cut off") {
                return read;
            }
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
    };
    let told = tokio::time::timeout(Duration::from_secs(20), told)
        .await
        .expect("the caller hears that the locks are gone");
    assert!(notes_of(&told).contains("PostgreSQL released it"), "{told}");
    let (_, other) = rig
        .as_caller(caller("ben"), "pg_run_query", json!({"sql": "SELECT 1"}))
        .await;
    assert!(!notes_of(&other).contains("advisory"), "{other}");
    rig.finish().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_lock_ends_with_the_session_of_its_caller_and_with_the_server() {
    let Some(scratch) = support::scratch().await else {
        return;
    };
    let watcher = scratch.client().await;
    let rig = rig(&scratch, pooled("2")).await;
    write(
        &rig,
        in_session("ana", "one"),
        "SELECT pg_advisory_lock(11)",
    )
    .await;
    write(
        &rig,
        in_session("ana", "two"),
        "SELECT pg_advisory_lock(12)",
    )
    .await;
    let other = write(
        &rig,
        in_session("ana", "two"),
        "SELECT pg_advisory_unlock(11)",
    )
    .await;
    assert_eq!(first_cell(&other), "f", "another session is another caller");
    rig.server()
        .release_locks_of_ended_sessions(&|owner| owner.session.as_deref() == Some("one"))
        .await;
    assert!(becomes_free(&watcher, 11).await);
    assert!(!is_free(&watcher, 12).await);
    rig.finish().await;
    assert!(becomes_free(&watcher, 12).await);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn read_only_mode_takes_no_lock_and_leaves_a_server_file_to_postgresql() {
    let Some(scratch) = support::scratch().await else {
        return;
    };
    let reader = rig(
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
    let refused = reader
        .failed("pg_run_query", json!({"sql": "SELECT pg_advisory_lock(1)"}))
        .await;
    assert_eq!(refused["code"], "statement.refused", "{refused}");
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
        for sql in [
            "SELECT pg_read_file('PG_VERSION')",
            "SELECT * FROM pg_ls_dir('.')",
        ] {
            let denied = reader.failed("pg_run_query", json!({ "sql": sql })).await;
            assert_eq!(denied["code"], "privilege.missing", "{denied}");
        }
    }
    reader.finish().await;
    let writer = plain(&scratch).await;
    let sent = writer
        .failed("pg_run_query", json!({"sql": "SELECT pg_advisory_lock(1)"}))
        .await;
    assert!(sent.to_string().contains("pg_run_write"), "{sent}");
    writer.finish().await;
}
