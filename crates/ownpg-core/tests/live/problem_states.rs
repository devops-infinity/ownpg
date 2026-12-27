use crate::lifecycle::{Rig, Setup, plain, rig};
use crate::support;

use std::path::Path;
use std::time::Duration;

use ownpg_core::config::FlagLayer;
use serde_json::{Value, json};

fn notes_of(answer: &Value) -> String {
    answer["notes"].to_string()
}

async fn told(rig: &Rig, words: &str) -> Value {
    let wait = async {
        loop {
            let answer = rig.done("pg_run_query", json!({"sql": "SELECT 1"})).await;
            if notes_of(&answer).contains(words) {
                return answer;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    };
    tokio::time::timeout(Duration::from_secs(10), wait)
        .await
        .unwrap_or_else(|_| panic!("nobody was told: {words}"))
}

fn with_audit_at(path: &Path, is_on: bool) -> Setup<'static> {
    Setup {
        flags: FlagLayer {
            audit_path: Some(path.to_path_buf()),
            ..FlagLayer::default()
        },
        environment: vec![("OWNPG_AUDIT", is_on.to_string())],
        ..Setup::default()
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_removed_masking_file_is_told_as_it_counts_before_and_after_a_restart() {
    let Some(scratch) = support::scratch().await else {
        return;
    };
    scratch
        .client()
        .await
        .batch_execute(
            "CREATE TABLE people (email text); INSERT INTO people VALUES ('ana@example.com')",
        )
        .await
        .unwrap();
    let file = scratch.paths.data_dir.join("masking.json");
    let query = json!({"sql": "SELECT email FROM people"});
    let first = plain(&scratch).await;
    std::fs::write(
        &file,
        r#"{"columns": [{"column": "email", "strategy": "redact"}]}"#,
    )
    .unwrap();
    let masked = first.done("pg_run_query", query.clone()).await;
    assert_eq!(masked["rows"][0][0], "***", "{masked}");
    std::fs::remove_file(&file).unwrap();
    let gone = first.done("pg_run_query", query.clone()).await;
    assert_eq!(gone["rows"][0][0], "***", "{gone}");
    assert!(
        notes_of(&gone).contains("its last good version stays in force"),
        "{gone}"
    );
    first.finish().await;

    let second = plain(&scratch).await;
    let open = second.done("pg_run_query", query.clone()).await;
    assert_eq!(open["rows"][0][0], "ana@example.com", "{open}");
    let notes = notes_of(&open);
    assert!(notes.contains("nothing of it counts now"), "{open}");
    assert!(!notes.contains("can be read again"), "{open}");
    std::fs::write(&file, r#"{"columns": []}"#).unwrap();
    let solved = second.done("pg_run_query", query).await;
    assert!(notes_of(&solved).contains("can be read again"), "{solved}");
    second.finish().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_masking_rule_that_a_list_leaves_out_is_named_and_a_stale_list_is_refused() {
    let Some(scratch) = support::scratch().await else {
        return;
    };
    let rig = plain(&scratch).await;
    let rule = |column: &str| json!({"column": column, "strategy": "redact"});
    rig.changed(
        "pg_masking_rules_set",
        json!({"columns": [rule("email"), rule("phone")], "confirm": true}),
    )
    .await;
    let tried = rig
        .done(
            "pg_masking_rules_set",
            json!({"columns": [rule("iban")], "dry_run": true}),
        )
        .await;
    assert_eq!(tried["removed"], json!([rule("email"), rule("phone")]));
    assert!(
        notes_of(&tried).contains("leaves out `email` redact, `phone` redact"),
        "{tried}"
    );
    let offered = tried["nextCalls"][0]["arguments"].clone();
    assert_eq!(offered["replaces"], tried["removed"], "{tried}");
    let blind = rig
        .failed(
            "pg_masking_rules_set",
            json!({"columns": [rule("iban")], "confirm": true}),
        )
        .await;
    assert_eq!(blind["code"], "argument.invalid", "{blind}");
    assert!(
        blind["message"]
            .to_string()
            .contains("leaves out `email` redact, `phone` redact"),
        "{blind}"
    );
    assert_eq!(
        blind["nextCalls"][0]["arguments"],
        json!({"columns": [rule("iban")], "dry_run": true}),
        "{blind}"
    );
    let by_somebody_else = rig
        .changed(
            "pg_masking_rules_set",
            json!({"columns": [rule("email"), rule("phone"), rule("tax_id")], "confirm": true}),
        )
        .await;
    assert!(by_somebody_else.get("removed").is_none());
    let refused = rig.failed("pg_masking_rules_set", offered).await;
    assert_eq!(refused["code"], "argument.invalid", "{refused}");
    assert!(
        refused["message"].to_string().contains("`tax_id` redact"),
        "{refused}"
    );
    let kept = rig.done("pg_masking_rules", json!({})).await;
    assert_eq!(kept["columns"].as_array().unwrap().len(), 3, "{kept}");
    let undone = rig.undo(&by_somebody_else).await;
    assert_eq!(undone["removed"], json!([rule("tax_id")]), "{undone}");
    rig.finish().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_audit_log_that_is_emptied_twice_is_told_twice_in_one_session() {
    let Some(scratch) = support::scratch().await else {
        return;
    };
    let folder = tempfile::tempdir().unwrap();
    let log = folder.path().join("audit.jsonl");
    let rig = rig(&scratch, with_audit_at(&log, true)).await;
    for count in 1..=2 {
        rig.done("pg_run_query", json!({"sql": "SELECT 1"})).await;
        let file = std::fs::OpenOptions::new().write(true).open(&log).unwrap();
        file.set_len(0).unwrap();
        let answer = told(&rig, "was emptied or cut short").await;
        let loss = answer["problems"]
            .as_array()
            .unwrap()
            .iter()
            .find(|problem| problem["code"] == "audit_log.gone")
            .unwrap()
            .clone();
        assert_eq!(loss["count"], count, "{answer}");
        assert_eq!(loss["level"], "data_lost", "{answer}");
    }
    rig.finish().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_audit_log_switched_off_after_a_failure_says_what_nobody_recorded() {
    let Some(scratch) = support::scratch().await else {
        return;
    };
    let folder = tempfile::tempdir().unwrap();
    let log = folder.path().join("audit.jsonl");
    std::fs::create_dir(&log).unwrap();
    let first = rig(&scratch, with_audit_at(&log, true)).await;
    let made = first
        .done("pg_schema", json!({"operation": "create", "name": "s"}))
        .await;
    assert!(notes_of(&made).contains("not in the audit log"), "{made}");
    first.finish().await;
    let second = rig(&scratch, with_audit_at(&log, false)).await;
    let answer = told(&second, "the audit log is off now").await;
    let notes = notes_of(&answer);
    assert!(
        notes.contains("not recorded, 1 change among them"),
        "{answer}"
    );
    assert!(!notes.contains("written again"), "{answer}");
    let doctor = second.done("pg_doctor", json!({})).await;
    assert!(
        !doctor["problems"].to_string().contains("\"is_open\":true"),
        "{doctor}"
    );
    second.finish().await;
}
