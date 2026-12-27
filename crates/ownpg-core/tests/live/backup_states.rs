use crate::calls::private_folder;
use crate::lifecycle::{Rig, Setup, plain, rig};
use crate::support;

use std::path::{Path, PathBuf};

use ownpg_core::config::{FlagLayer, Mode};
use serde_json::{Value, json};

fn text(part: &Value) -> String {
    part.to_string()
}

fn names_tool(answer: &Value, tool: &str) -> bool {
    answer["nextCalls"]
        .as_array()
        .into_iter()
        .flatten()
        .any(|call| call["tool"] == tool)
}

async fn make_a_table(scratch: &support::Scratch) {
    scratch
        .client()
        .await
        .batch_execute("CREATE TABLE orders (id int); INSERT INTO orders VALUES (1), (2)")
        .await
        .unwrap();
}

async fn backup_folder(rig: &Rig) -> PathBuf {
    let status = rig.done("pg_backup_status", json!({})).await;
    PathBuf::from(status["directory"].as_str().unwrap())
}

fn file_name(answer: &Value) -> String {
    Path::new(answer["file"].as_str().unwrap())
        .file_name()
        .unwrap()
        .to_string_lossy()
        .into_owned()
}

async fn checked(rig: &Rig, file: &str) -> Value {
    rig.done("pg_backup_check", json!({"file": file})).await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_check_tells_each_kind_of_file_as_what_it_is() {
    let Some(scratch) = support::scratch().await else {
        return;
    };
    make_a_table(&scratch).await;
    let rig = plain(&scratch).await;
    let folder = backup_folder(&rig).await;
    rig.changed("pg_dumpall_globals", json!({"file": "roles.sql"}))
        .await;
    let roles = checked(&rig, "roles.sql").await;
    assert_eq!(roles["readable"], true, "{roles}");
    assert!(text(&roles["detail"]).contains("psql -f FILE"), "{roles}");
    rig.changed("pg_dump", json!({"file": "all.sql"})).await;
    let whole = checked(&rig, "all.sql").await;
    assert_eq!(whole["readable"], true, "{whole}");
    assert!(text(&whole["detail"]).contains("new_database"), "{whole}");
    let sql = std::fs::read(folder.join("all.sql")).unwrap();
    std::fs::write(folder.join("half.sql"), &sql[..sql.len().div_euclid(3)]).unwrap();
    let half = checked(&rig, "half.sql").await;
    assert_eq!(half["readable"], false, "{half}");
    assert!(text(&half["detail"]).contains("cut off"), "{half}");
    std::fs::create_dir(folder.join("base1")).unwrap();
    std::fs::write(folder.join("base1/base.tar"), "tar").unwrap();
    let base = checked(&rig, "base1").await;
    assert_eq!(base["kind"], "physical", "{base}");
    assert_eq!(base["readable"], true, "{base}");
    std::fs::write(folder.join("broken.dump"), "PGDMP").unwrap();
    let broken = checked(&rig, "broken.dump").await;
    assert_eq!(broken["readable"], false, "{broken}");
    let refused = rig
        .failed("pg_restore_rehearsal", json!({"file": "base1"}))
        .await;
    assert!(
        text(&refused["message"]).contains("pg_recovery"),
        "{refused}"
    );
    let refused = rig
        .failed("pg_restore_rehearsal", json!({"file": "all.sql"}))
        .await;
    assert!(
        text(&refused["message"]).contains("new_database"),
        "{refused}"
    );
    rig.finish().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_policy_that_can_never_be_met_is_refused() {
    let Some(scratch) = support::scratch().await else {
        return;
    };
    let rig = plain(&scratch).await;
    let refused = rig
        .failed(
            "pg_backup_policy_set",
            json!({"schedule_hours": 0, "keep": 1, "format": "custom"}),
        )
        .await;
    assert!(
        text(&refused["message"]).contains("no interval"),
        "{refused}"
    );
    let refused = rig
        .failed(
            "pg_backup_policy_set",
            json!({"schedule_hours": 24, "keep": 1, "format": "custom", "schema": "billing"}),
        )
        .await;
    assert!(
        text(&refused["message"]).contains("no schema `billing`"),
        "{refused}"
    );
    assert!(!scratch.paths.data_dir.join("backup-policy.json").exists());
    let stored = rig
        .changed(
            "pg_backup_policy_set",
            json!({"schedule_hours": 24, "keep": 1, "format": "custom"}),
        )
        .await;
    assert!(
        text(&stored["changed"]).contains("every server and database"),
        "{stored}"
    );
    std::fs::write(
        scratch.paths.data_dir.join("backup-policy.json"),
        r#"{"schedule_hours": 24, "keep": 1, "format": "custom", "schema": "billing"}"#,
    )
    .unwrap();
    let refused = rig.failed("pg_backup_run", json!({})).await;
    assert_eq!(refused["code"], "argument.invalid", "{refused}");
    assert!(
        text(&refused["message"]).contains("the stored backup policy"),
        "{refused}"
    );
    rig.finish().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_policy_where_no_backup_can_run_is_told_to_the_operator() {
    let Some(scratch) = support::scratch().await else {
        return;
    };
    let no_programs = private_folder();
    for flags in [
        FlagLayer {
            pg_bindir: Some(no_programs.path().to_path_buf()),
            ..FlagLayer::default()
        },
        FlagLayer {
            mode: Some(Mode::WriteOnly),
            ..FlagLayer::default()
        },
    ] {
        let is_write_only = flags.mode.is_some();
        let rig = rig(
            &scratch,
            Setup {
                flags,
                ..Setup::default()
            },
        )
        .await;
        let stored = rig
            .done(
                "pg_backup_policy_set",
                json!({"schedule_hours": 24, "keep": 1, "format": "custom"}),
            )
            .await;
        assert!(
            text(&stored["notes"]).contains("The operator has to act"),
            "{stored}"
        );
        assert!(!names_tool(&stored, "pg_backup_run"), "{stored}");
        let doctor = rig.done("pg_doctor", json!({})).await;
        let due = doctor["problems"]
            .as_array()
            .unwrap()
            .iter()
            .find(|problem| problem["code"] == "backup.due")
            .unwrap_or_else(|| panic!("nothing reminds: {doctor}"));
        assert_eq!(due["who_can_fix"], "operator", "{due}");
        assert!(due["nextCall"].is_null(), "{due}");
        if !is_write_only {
            let planned = rig.failed("pg_backup_run", json!({"dry_run": true})).await;
            assert_eq!(planned["code"], "host_binary.missing", "{planned}");
        }
        rig.finish().await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_deleted_backups_and_the_last_rehearsal_are_named() {
    let Some(scratch) = support::scratch().await else {
        return;
    };
    make_a_table(&scratch).await;
    let rig = plain(&scratch).await;
    rig.changed(
        "pg_backup_policy_set",
        json!({"schedule_hours": 24, "keep": 1, "format": "custom"}),
    )
    .await;
    let first = file_name(&rig.changed("pg_backup_run", json!({})).await);
    let status = rig.done("pg_backup_status", json!({})).await;
    assert!(text(&status["notes"]).contains("ever proven"), "{status}");
    let planned = rig
        .done(
            "pg_restore_rehearsal",
            json!({"file": first, "dry_run": true}),
        )
        .await;
    assert_eq!(planned["dry_run"], true, "{planned}");
    let proved = rig
        .changed("pg_restore_rehearsal", json!({"file": first}))
        .await;
    assert_eq!(proved["is_restored"], true, "{proved}");
    let listed = rig.done("pg_backup_list", json!({})).await;
    assert_eq!(listed["backup_count"], 1, "{listed}");
    let entry = &listed["backup_entries"][0];
    assert_eq!(entry["rehearsal"]["is_restored"], true, "{listed}");
    let status = rig.done("pg_backup_status", json!({})).await;
    assert_eq!(status["last_rehearsal"]["file"], json!(first), "{status}");
    let second = rig.changed("pg_backup_run", json!({"confirm": true})).await;
    assert_eq!(second["pruned"], 1, "{second}");
    assert!(text(&second["notes"]).contains(&first), "{second}");
    rig.changed("pg_dump", json!({"file": "by_hand.dump"}))
        .await;
    let status = rig.done("pg_backup_status", json!({})).await;
    assert_eq!(status["backup_count"], 2, "{status}");
    assert!(
        text(&status["notes"]).contains("the operator deletes them"),
        "{status}"
    );
    let is_audited = rig.audit_lines().iter().any(|line| {
        let line = line.to_string();
        line.contains("deleted beyond the kept count") && line.contains(&first)
    });
    assert!(is_audited, "the audit log names what was deleted");
    rig.finish().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_empty_backup_is_no_problem_any_more_once_the_database_is_empty() {
    let Some(scratch) = support::scratch().await else {
        return;
    };
    let client = scratch.client().await;
    client
        .batch_execute("CREATE SCHEMA app; CREATE TABLE app.orders (id int)")
        .await
        .unwrap();
    let rig = plain(&scratch).await;
    rig.changed(
        "pg_backup_policy_set",
        json!({"schedule_hours": 24, "keep": 9, "format": "custom"}),
    )
    .await;
    let empty = rig.done("pg_backup_run", json!({"schema": "public"})).await;
    assert!(text(&empty["problems"]).contains("backup.empty"), "{empty}");
    client.batch_execute("DROP TABLE app.orders").await.unwrap();
    rig.changed("pg_backup_run", json!({})).await;
    let doctor = rig.done("pg_doctor", json!({})).await;
    let is_open = doctor["problems"]
        .as_array()
        .unwrap()
        .iter()
        .any(|problem| problem["code"] == "backup.empty" && problem["is_open"] == true);
    assert!(!is_open, "{doctor}");
    rig.finish().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_copy_of_a_rehearsal_is_named_right_after_the_cut() {
    let Some(scratch) = support::scratch().await else {
        return;
    };
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let name = format!("ownpg_rehearsal_{now}_{}", std::process::id());
    scratch.at_the_end(format!("DROP DATABASE IF EXISTS {name} WITH (FORCE)"));
    scratch
        .client()
        .await
        .batch_execute(&format!("CREATE DATABASE {name}"))
        .await
        .unwrap();
    let rig = plain(&scratch).await;
    let found = rig.done("pg_triage", json!({"focus": "lifecycle"})).await;
    let check = found["checks"]
        .as_array()
        .unwrap()
        .iter()
        .find(|check| check["name"] == "left_rehearsals")
        .unwrap()
        .clone();
    assert_eq!(check["status"], "warn", "{found}");
    assert!(text(&check["detail"]).contains(&name), "{found}");
    rig.finish().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_role_that_sees_only_its_own_sessions_is_told_so() {
    let Some(scratch) = support::scratch().await else {
        return;
    };
    let sees_all: bool = scratch
        .client()
        .await
        .query_one(
            "SELECT pg_catalog.pg_has_role('pg_read_all_stats', 'USAGE')",
            &[],
        )
        .await
        .unwrap()
        .get(0);
    let rig = plain(&scratch).await;
    std::fs::write(
        scratch.paths.data_dir.join("alerts.json"),
        r#"{"rules": [{"name": "many", "metric": "active_connections", "above": 100000, "severity": "warning"}]}"#,
    )
    .unwrap();
    let health = rig.done("pg_health", json!({})).await;
    let triage = rig.done("pg_triage", json!({"focus": "connections"})).await;
    let alerts = rig.done("pg_alerts", json!({})).await;
    let capacity = rig.done("pg_capacity", json!({})).await;
    let activity = rig.done("pg_activity", json!({})).await;
    let grant = "GRANT pg_read_all_stats TO";
    for answer in [&health, &triage, &alerts, &capacity, &activity] {
        assert_eq!(text(answer).contains(grant), !sees_all, "{answer}");
    }
    assert_eq!(capacity["connections_used"].is_null(), !sees_all);
    let unmeasured = alerts["unmeasured_rules"].as_array().unwrap().len();
    assert_eq!(unmeasured, usize::from(!sees_all), "{alerts}");
    assert_eq!(alerts["clear"], u64::from(sees_all), "{alerts}");
    if !sees_all {
        assert_ne!(health["checks"][0]["status"], "ok", "{health}");
        assert_ne!(triage["verdict"], "healthy", "{triage}");
    }
    rig.finish().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_index_that_a_reindex_left_is_to_be_dropped_and_not_rebuilt() {
    let Some(scratch) = support::scratch().await else {
        return;
    };
    let client = scratch.client().await;
    client
        .batch_execute("CREATE TABLE t (id int); INSERT INTO t VALUES (1), (1)")
        .await
        .unwrap();
    for name in ["t_id_ccnew", "t_id_other"] {
        let failed = client
            .batch_execute(&format!(
                "CREATE UNIQUE INDEX CONCURRENTLY {name} ON t (id)"
            ))
            .await;
        assert!(failed.is_err(), "{name} is unique over a duplicate");
    }
    let rig = plain(&scratch).await;
    let found = rig.done("pg_indexes_health", json!({})).await;
    let advice = |name: &str| {
        found["rows"]
            .as_array()
            .unwrap()
            .iter()
            .find(|row| row[0] == "invalid" && row[2] == name)
            .map(|row| text(&row[4]))
            .unwrap_or_else(|| panic!("{name} is missing: {found}"))
    };
    assert!(advice("t_id_ccnew").contains("pg_index drop"), "{found}");
    assert!(advice("t_id_other").contains("pg_index reindex"), "{found}");
    let triage = rig.done("pg_triage", json!({"focus": "indexes"})).await;
    assert!(
        text(&triage["checks"]).contains("1 of them are copies"),
        "{triage}"
    );
    rig.finish().await;
}
