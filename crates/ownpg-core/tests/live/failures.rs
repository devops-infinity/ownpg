use crate::lifecycle::{Rig, Setup, plain, rig};
use crate::support;

use std::time::Duration;

use ownpg_core::audit::verify_chain;
use ownpg_core::config::FlagLayer;
use ownpg_core::identity::Principal;
use serde_json::{Value, json};

fn notes_of(answer: &Value) -> String {
    answer["notes"].to_string()
}

fn with_audit_at(path: &std::path::Path) -> Setup<'static> {
    Setup {
        flags: FlagLayer {
            audit_path: Some(path.to_path_buf()),
            ..FlagLayer::default()
        },
        ..Setup::default()
    }
}

async fn read(rig: &Rig) -> Value {
    rig.done("pg_run_query", json!({"sql": "SELECT 1"})).await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn work_goes_on_while_the_audit_log_cannot_be_written_and_each_change_says_so() {
    let Some(scratch) = support::scratch().await else {
        return;
    };
    let folder = tempfile::tempdir().unwrap();
    let log = folder.path().join("audit.jsonl");
    let rig = rig(&scratch, with_audit_at(&log)).await;
    rig.done(
        "pg_table",
        json!({"operation": "create", "name": "t", "columns": [{"name": "id", "data_type": "int"}]}),
    )
    .await;
    std::fs::remove_file(&log).unwrap();
    std::fs::create_dir(&log).unwrap();
    for id in [1, 2] {
        let written = rig
            .done("pg_insert", json!({"table": "t", "rows": [{"id": id}]}))
            .await;
        let notes = notes_of(&written);
        assert!(
            notes.contains("this change is not in the audit log: "),
            "{written}"
        );
        assert!(
            !notes.contains(folder.path().to_str().unwrap()),
            "{written}"
        );
    }
    let quiet = read(&rig).await;
    assert!(!notes_of(&quiet).contains("audit"), "{quiet}");
    let (_, other) = rig
        .as_caller(
            Principal::local(Some("ben")),
            "pg_run_query",
            json!({"sql": "SELECT 1"}),
        )
        .await;
    assert!(
        notes_of(&other).contains("the audit log cannot be written, so calls go on"),
        "{other}"
    );
    std::fs::remove_dir(&log).unwrap();
    let recorded = rig
        .done("pg_insert", json!({"table": "t", "rows": [{"id": 3}]}))
        .await;
    assert!(
        !notes_of(&recorded).contains("not in the audit log"),
        "{recorded}"
    );
    let after = read(&rig).await;
    let notes = format!("{}{}", notes_of(&recorded), notes_of(&after));
    assert!(notes.contains("the audit log is written again"), "{notes}");
    rig.finish().await;
    let text = std::fs::read_to_string(&log).unwrap();
    let gap: Value = text
        .lines()
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        .find(|line| line["marker"] == "gap")
        .unwrap();
    assert_eq!(gap["dropped_changes"], 2, "{gap}");
    verify_chain(&log).unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_edited_policy_and_edited_masking_rules_count_at_the_next_call() {
    let Some(scratch) = support::scratch().await else {
        return;
    };
    let rig = plain(&scratch).await;
    let place = |name: &str| scratch.paths.data_dir.join(name);
    read(&rig).await;
    std::fs::write(
        place("callers.json"),
        r#"{"callers": {"tester": {"tools": ["pg_health"]}}}"#,
    )
    .unwrap();
    let refused = rig.failed("pg_run_query", json!({"sql": "SELECT 1"})).await;
    assert_eq!(refused["code"], "policy.refused", "{refused}");
    std::fs::write(place("callers.json"), r#"{"callers": {"tester""#).unwrap();
    let still = rig.failed("pg_run_query", json!({"sql": "SELECT 1"})).await;
    assert_eq!(still["code"], "policy.refused", "{still}");
    assert!(notes_of(&still).contains("last good version"), "{still}");
    std::fs::write(place("callers.json"), r#"{"callers": {}}"#).unwrap();
    rig.done(
        "pg_table",
        json!({"operation": "create", "name": "people", "columns": [{"name": "email", "data_type": "text"}]}),
    )
    .await;
    rig.done(
        "pg_insert",
        json!({"table": "people", "rows": [{"email": "ana@example.com"}]}),
    )
    .await;
    let shown = async || {
        rig.done("pg_run_query", json!({"sql": "SELECT email FROM people"}))
            .await["rows"][0][0]
            .clone()
    };
    assert_eq!(shown().await, "ana@example.com");
    std::fs::write(
        place("masking.json"),
        r#"{"columns": [{"column": "email", "strategy": "redact"}]}"#,
    )
    .unwrap();
    assert_eq!(shown().await, "***");
    std::fs::write(place("masking.json"), r#"{"columns": ["#).unwrap();
    assert_eq!(shown().await, "***", "a broken edit shows nothing new");
    std::fs::remove_file(place("masking.json")).unwrap();
    assert_eq!(shown().await, "***", "a lost file shows nothing new");
    rig.finish().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_table_of_an_earlier_release_has_the_new_form_after_the_start() {
    let Some(scratch) = support::scratch().await else {
        return;
    };
    let client = scratch.client().await;
    client
        .batch_execute(
            "CREATE TABLE ownpg_migrations (version text PRIMARY KEY, checksum text NOT NULL, applied_at timestamptz NOT NULL DEFAULT now(), fingerprint text NOT NULL, approval_id text NOT NULL DEFAULT ''); \
             INSERT INTO ownpg_migrations (version, checksum, fingerprint) VALUES ('001', 'a', 'b'); \
             CREATE SCHEMA other; \
             CREATE TABLE other.ownpg_approvals (id text PRIMARY KEY, subject text NOT NULL, state text NOT NULL DEFAULT 'pending', note text NOT NULL DEFAULT '', requested_at timestamptz NOT NULL DEFAULT now(), decided_at timestamptz); \
             CREATE SCHEMA foreign_tool; \
             CREATE TABLE foreign_tool.ownpg_migrations (name text)",
        )
        .await
        .unwrap();
    let (first, second) = tokio::join!(plain(&scratch), plain(&scratch));
    let columns = async |table: &str| -> Vec<String> {
        client
            .query(
                "SELECT attname::text FROM pg_catalog.pg_attribute WHERE attrelid = $1::text::regclass AND attnum > 0 AND NOT attisdropped ORDER BY attnum",
                &[&table],
            )
            .await
            .unwrap()
            .iter()
            .map(|row| row.get(0))
            .collect()
    };
    assert!(
        columns("ownpg_migrations")
            .await
            .contains(&"is_in_transaction".to_owned())
    );
    let approvals = columns("other.ownpg_approvals").await;
    for name in ["requested_by", "decided_by", "checksum"] {
        assert!(approvals.contains(&name.to_owned()), "{approvals:?}");
    }
    assert_eq!(columns("foreign_tool.ownpg_migrations").await, ["name"]);
    let is_recorded = || {
        [&first, &second]
            .iter()
            .flat_map(|rig| rig.audit_lines())
            .any(|line| line["operation"] == "convert_saved_tables")
    };
    let recorded = tokio::time::timeout(Duration::from_secs(10), async {
        while !is_recorded() {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    });
    assert!(recorded.await.is_ok(), "the conversion is in no audit log");
    first.finish().await;
    second.finish().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_long_call_that_its_caller_left_is_told_at_the_next_one() {
    let Some(scratch) = support::scratch().await else {
        return;
    };
    let rig = plain(&scratch).await;
    rig.cancelled_after(
        "pg_run_write",
        json!({"sql": "DO $$ BEGIN PERFORM pg_sleep(20); END $$", "confirm": true}),
        Duration::from_secs(3),
    )
    .await;
    let (_, other) = rig
        .as_caller(
            Principal::local(Some("ben")),
            "pg_run_query",
            json!({"sql": "SELECT 1"}),
        )
        .await;
    assert!(!notes_of(&other).contains("cut off"), "{other}");
    let doctor = rig.done("pg_doctor", json!({})).await;
    assert!(
        doctor["problems"].to_string().contains("pg_run_write"),
        "{doctor}"
    );
    assert!(notes_of(&doctor).contains("was cut off"), "{doctor}");
    let after = read(&rig).await;
    assert!(!notes_of(&after).contains("cut off"), "once: {after}");
    rig.finish().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_damaged_backup_policy_is_set_aside_and_a_due_backup_is_told_until_it_is_taken() {
    let Some(scratch) = support::scratch().await else {
        return;
    };
    let rig = plain(&scratch).await;
    let policy = scratch.paths.data_dir.join("backup-policy.json");
    std::fs::write(&policy, "{ not json").unwrap();
    let status = rig.done("pg_backup_status", json!({})).await;
    assert!(
        notes_of(&status).contains("is kept as backup-policy.damaged-"),
        "{status}"
    );
    assert!(!policy.exists());
    let stored = rig
        .done(
            "pg_backup_policy_set",
            json!({"schedule_hours": 24, "keep": 2, "format": "custom"}),
        )
        .await;
    let due = async {
        let mut answer = stored;
        loop {
            if notes_of(&answer).contains("a backup of the database") {
                return answer;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
            answer = read(&rig).await;
        }
    };
    let due = tokio::time::timeout(Duration::from_secs(10), due)
        .await
        .expect("the reminder arrives");
    assert!(
        due["nextCalls"].to_string().contains("pg_backup_run"),
        "{due}"
    );
    rig.finish().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_restart_does_not_lose_the_number_of_missing_changes() {
    let Some(scratch) = support::scratch().await else {
        return;
    };
    let folder = tempfile::tempdir().unwrap();
    let log = folder.path().join("audit.jsonl");
    std::fs::create_dir(&log).unwrap();
    let first = rig(&scratch, with_audit_at(&log)).await;
    let made = first
        .done("pg_schema", json!({"operation": "create", "name": "s"}))
        .await;
    assert!(notes_of(&made).contains("not in the audit log"), "{made}");
    first.finish().await;
    std::fs::remove_dir(&log).unwrap();
    let second = rig(&scratch, with_audit_at(&log)).await;
    second.finish().await;
    let text = std::fs::read_to_string(&log).unwrap();
    let gap: Value = text
        .lines()
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        .find(|line| line["marker"] == "gap")
        .unwrap();
    assert_eq!(gap["dropped_changes"], 1, "{gap}");
    verify_chain(&log).unwrap();
}
