use crate::lifecycle::{Setup, plain, rig};
use crate::support;

use serde_json::{Value, json};

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_restore_in_place_names_the_schemas_that_stay_in_the_archive() {
    let Some(scratch) = support::scratch().await else {
        return;
    };
    let client = scratch.client().await;
    client
        .batch_execute("CREATE SCHEMA app; CREATE TABLE app.orders (id int)")
        .await
        .unwrap();
    let rig = plain(&scratch).await;
    rig.changed("pg_dump", json!({"file": "app.dump"})).await;
    let refused = rig.failed("pg_restore", json!({"file": "app.dump"})).await;
    assert_eq!(refused["code"], "argument.invalid", "{refused}");
    assert!(
        refused["message"].as_str().unwrap().contains("`app`"),
        "{refused}"
    );
    assert_eq!(
        refused["nextCalls"][0]["arguments"],
        json!({"file": "app.dump", "new_database": "NEW_DATABASE"}),
        "{refused}"
    );
    client
        .batch_execute("CREATE TABLE public.people (id int)")
        .await
        .unwrap();
    rig.changed("pg_dump", json!({"file": "both.dump"})).await;
    client
        .batch_execute("DROP TABLE public.people")
        .await
        .unwrap();
    let restored = rig
        .changed("pg_restore", json!({"file": "both.dump"}))
        .await;
    assert!(
        restored["changed"]
            .as_str()
            .unwrap()
            .contains("the schema `public` of the archive"),
        "{restored}"
    );
    assert!(
        restored["notes"].to_string().contains("tables of `app`"),
        "{restored}"
    );
    rig.finish().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_dropped_database_comes_back_from_its_dump() {
    let Some(scratch) = support::scratch().await else {
        return;
    };
    scratch
        .client()
        .await
        .batch_execute(
            "CREATE SCHEMA app; CREATE TABLE app.orders (id int); INSERT INTO app.orders VALUES (1), (2)",
        )
        .await
        .unwrap();
    let rig = rig(
        &scratch,
        Setup {
            may_wait_for_the_database: true,
            ..Setup::default()
        },
    )
    .await;
    rig.changed("pg_dump", json!({"file": "whole.dump"})).await;
    scratch
        .client_of("postgres")
        .await
        .batch_execute(&format!("DROP DATABASE {} WITH (FORCE)", scratch.database))
        .await
        .unwrap();
    let gone = rig
        .failed("pg_restore", json!({"file": "whole.dump"}))
        .await;
    assert_eq!(gone["code"], "database.not_created", "{gone}");
    let offered = &gone["nextCalls"][0];
    assert_eq!(offered["tool"], "pg_restore", "{gone}");
    assert_eq!(
        offered["arguments"],
        json!({"file": "whole.dump", "new_database": scratch.database}),
        "{gone}"
    );
    let back = rig
        .changed("pg_restore", offered["arguments"].clone())
        .await;
    assert!(back["notes"].to_string().contains("template0"), "{back}");
    let rows = rig
        .done(
            "pg_run_query",
            json!({"sql": "SELECT count(*) FROM app.orders"}),
        )
        .await;
    assert_eq!(rows["rows"][0][0], 2, "{rows}");
    rig.finish().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_file_that_does_not_come_back_as_a_database_says_how_it_does() {
    let Some(scratch) = support::scratch().await else {
        return;
    };
    let rig = plain(&scratch).await;
    let packed = rig
        .failed("pg_dump", json!({"file": "a.sql", "compress": "6"}))
        .await;
    assert!(
        packed["message"].as_str().unwrap().contains("custom"),
        "{packed}"
    );
    let roles = rig
        .changed("pg_dumpall_globals", json!({"file": "roles.sql"}))
        .await;
    assert!(roles["notes"].to_string().contains("psql -f"), "{roles}");
    assert!(
        !roles["nextCalls"].to_string().contains("pg_backup_check"),
        "{roles}"
    );
    let refused = rig
        .failed(
            "pg_restore",
            json!({"file": "roles.sql", "new_database": scratch.other_database("roles")}),
        )
        .await;
    assert_eq!(refused["code"], "argument.invalid", "{refused}");
    assert!(
        refused["message"].as_str().unwrap().contains("psql -f"),
        "{refused}"
    );
    rig.finish().await;
}

fn checks_named<'a>(answer: &'a Value, name: &str) -> Vec<&'a Value> {
    answer["rows"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|row| row["check"] == name)
        .collect()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_plan_names_the_databases_that_a_transfer_leaves_out() {
    let Some(scratch) = support::scratch().await else {
        return;
    };
    let template = scratch.other_database("template");
    let closed = scratch.other_database("closed");
    let maintenance = scratch.client_of("postgres").await;
    for (name, marks) in [
        (&template, "IS_TEMPLATE true"),
        (&closed, "ALLOW_CONNECTIONS false"),
    ] {
        maintenance
            .batch_execute(&format!(
                "CREATE DATABASE {name} TEMPLATE template0 {marks}"
            ))
            .await
            .unwrap();
    }
    let rig = plain(&scratch).await;
    let plan = rig.done("pg_upgrade", json!({"operation": "plan"})).await;
    let left_out = checks_named(&plan, "database that a transfer leaves out");
    let advice = |name: &str| {
        left_out
            .iter()
            .find(|row| row["detail"].as_str().unwrap().contains(name))
            .map(|row| row["next"]["arguments"].clone())
            .unwrap_or_else(|| panic!("{name}: {plan}"))
    };
    assert_eq!(
        advice(&template),
        json!({"operation": "alter", "name": template, "is_template": "off"})
    );
    let open = advice(&closed);
    assert_eq!(
        open,
        json!({"operation": "alter", "name": closed, "allow_connections": "on"})
    );
    rig.done("pg_database", open).await;
    maintenance
        .batch_execute(&format!("ALTER DATABASE {template} IS_TEMPLATE false"))
        .await
        .unwrap();
    let verified = rig
        .done(
            "pg_upgrade",
            json!({"operation": "verify", "expected_version": "9"}),
        )
        .await;
    let version = checks_named(&verified, "version");
    assert_eq!(version[0]["has_passed"], false, "{verified}");
    assert_eq!(verified["rows"].as_array().unwrap().len(), 1, "{verified}");
    rig.finish().await;
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_failed_upgrade_run_says_how_the_old_server_comes_back() {
    use std::os::unix::fs::PermissionsExt as _;
    let Some(scratch) = support::scratch().await else {
        return;
    };
    let programs = crate::calls::private_folder();
    let program = programs.path().join("pg_upgrade");
    std::fs::write(
        &program,
        "#!/bin/sh\n[ \"$1\" = --version ] && echo 'pg_upgrade (PostgreSQL) 99.0' && exit 0\necho 'Performing Upgrade'\necho 'the disk is full'\nexit 1\n",
    )
    .unwrap();
    std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o700)).unwrap();
    let (old, new) = (
        crate::calls::private_folder(),
        crate::calls::private_folder(),
    );
    std::fs::create_dir(old.path().join("global")).unwrap();
    std::fs::write(old.path().join("global/pg_control.old"), "x").unwrap();
    std::fs::write(new.path().join("PG_VERSION"), "99").unwrap();
    let rig = plain(&scratch).await;
    let failed = rig
        .failed(
            "pg_upgrade",
            json!({
                "operation": "run", "method": "link", "confirm": true,
                "old_bindir": programs.path(), "new_bindir": programs.path(),
                "old_datadir": old.path(), "new_datadir": new.path()
            }),
        )
        .await;
    assert!(
        failed["message"]
            .as_str()
            .unwrap()
            .contains("the disk is full"),
        "{failed}"
    );
    let remedy = failed["remedy"].as_str().unwrap();
    for part in ["pg_control.old", "delete the new folder", "send prepare"] {
        assert!(remedy.contains(part), "{part}: {failed}");
    }
    assert_eq!(
        failed["nextCalls"][0]["arguments"]["operation"], "prepare",
        "{failed}"
    );
    rig.finish().await;
}
