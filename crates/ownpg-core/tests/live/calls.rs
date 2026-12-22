use crate::lifecycle::{Rig, Setup, caller, plain, rig};
use crate::support;

#[cfg(unix)]
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use ownpg_core::config::FlagLayer;
use ownpg_core::connect::ssh::Hints;
use ownpg_core::engine::{Engine, HandleState};
use ownpg_core::shape::Caps;
use serde_json::{Value, json};

const SOON: Duration = Duration::from_secs(2);
const PAGE: Caps = Caps {
    row_cap: 5,
    byte_cap: 100_000,
    cell_cap: ownpg_core::shape::CELL_CAP_BYTES,
};

async fn within<T>(limit: Duration, what: &str, work: impl Future<Output = T>) -> T {
    tokio::time::timeout(limit, work)
        .await
        .unwrap_or_else(|_| panic!("{what} did not answer within {limit:?}"))
}

#[cfg(unix)]
async fn until(what: &str, is_there: impl Fn() -> bool) {
    for _ in 0..600 {
        if is_there() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    panic!("{what} never started");
}

async fn open_transactions(scratch: &support::Scratch, database: &str) -> i64 {
    scratch
        .client()
        .await
        .query_one(
            "SELECT count(*) FROM pg_catalog.pg_stat_activity WHERE datname = $1 AND application_name LIKE 'ownpg/%' AND state LIKE 'idle in transaction%'",
            &[&database],
        )
        .await
        .unwrap()
        .get(0)
}

pub(crate) async fn has_database(scratch: &support::Scratch, name: &str) -> bool {
    !scratch
        .client()
        .await
        .query(
            "SELECT 1 FROM pg_catalog.pg_database WHERE datname = $1",
            &[&name],
        )
        .await
        .unwrap()
        .is_empty()
}

pub(crate) fn migrations(files: &[(&str, &str)]) -> tempfile::TempDir {
    let folder = private_folder();
    for (name, text) in files {
        std::fs::write(folder.path().join(name), text).unwrap();
    }
    folder
}

pub(crate) fn private_folder() -> tempfile::TempDir {
    let folder = tempfile::tempdir().unwrap();
    #[cfg(unix)]
    set_mode(folder.path(), 0o700);
    folder
}

#[cfg(unix)]
fn set_mode(path: &Path, mode: u32) {
    use std::os::unix::fs::PermissionsExt as _;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_cancelled_change_and_migration_leave_no_open_transaction_behind() {
    let Some(scratch) = support::scratch().await else {
        return;
    };
    let other = scratch.other_database("two");
    let client = scratch.client().await;
    for statement in [
        format!("CREATE DATABASE {other}"),
        "CREATE TABLE held (id int)".to_owned(),
    ] {
        client.batch_execute(&statement).await.unwrap();
    }
    let rig = plain(&scratch).await;
    let blocker = scratch.client().await;
    blocker
        .batch_execute(&format!(
            "BEGIN; ALTER DATABASE {other} CONNECTION LIMIT 5; LOCK TABLE held IN ACCESS EXCLUSIVE MODE"
        ))
        .await
        .unwrap();
    let started = Instant::now();
    rig.cancelled_after(
        "pg_database",
        json!({"operation": "alter", "name": other, "connection_limit": "7", "is_template": "on"}),
        Duration::from_millis(500),
    )
    .await;
    let folder = migrations(&[(
        "0001_two.sql",
        "CREATE TABLE made (id int); LOCK TABLE held IN ACCESS EXCLUSIVE MODE;",
    )]);
    rig.cancelled_after(
        "pg_migration_apply",
        json!({"directory": folder.path(), "version": "0001_two", "confirm": true}),
        Duration::from_millis(500),
    )
    .await;
    assert!(started.elapsed() < Duration::from_secs(25));
    assert_eq!(open_transactions(&scratch, &scratch.database).await, 0);
    rig.done(
        "pg_table",
        json!({"operation": "create", "name": "made", "columns": [{"name": "id", "data_type": "int"}]}),
    )
    .await;
    let begun = rig
        .done("pg_transaction", json!({"operation": "begin"}))
        .await;
    rig.done(
        "pg_transaction",
        json!({"operation": "rollback", "handle": begun["handle"]["id"].as_str().unwrap()}),
    )
    .await;
    drop(blocker);
    rig.finish().await;
}

#[cfg(unix)]
struct FakePrograms {
    folder: tempfile::TempDir,
}

#[cfg(unix)]
impl FakePrograms {
    fn new(programs: &[(&str, &str)]) -> Self {
        let folder = private_folder();
        for (name, script) in programs {
            let place = folder.path().join(name);
            std::fs::write(&place, format!("#!/bin/sh\n{script}\n")).unwrap();
            set_mode(&place, 0o700);
        }
        Self { folder }
    }

    async fn rig(&self, scratch: &support::Scratch, output_folder: &Path) -> Rig {
        rig(
            scratch,
            Setup {
                flags: FlagLayer {
                    pg_bindir: Some(self.folder.path().to_path_buf()),
                    output_dir: Some(output_folder.to_path_buf()),
                    ..FlagLayer::default()
                },
                ..Setup::default()
            },
        )
        .await
    }
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_cancelled_restore_drops_the_database_it_made_also_with_a_session_in_it() {
    let Some(scratch) = support::scratch().await else {
        return;
    };
    let name = scratch.other_database("half");
    let output_folder = private_folder();
    std::fs::write(output_folder.path().join("a.dump"), "PGDMP").unwrap();
    let started = output_folder.path().join("started");
    let programs = FakePrograms::new(&[(
        "pg_restore",
        &format!(
            "[ \"$1\" = --list ] && exit 0\necho $$ > {}\nexec sleep 90",
            started.display()
        ),
    )]);
    let rig = programs.rig(&scratch, output_folder.path()).await;
    let visitor = std::sync::Mutex::new(None);
    let visited = async {
        until("the program of the restore", || started.exists()).await;
        *visitor.lock().unwrap() = Some(scratch.client_of(&name).await);
    };
    let answer = rig
        .cancelled_when(
            "pg_restore",
            json!({"file": "a.dump", "new_database": name}),
            visited,
        )
        .await;
    assert!(visitor.lock().unwrap().is_some(), "{answer}");
    assert!(!has_database(&scratch, &name).await, "{answer}");
    rig.finish().await;
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_cancel_stops_the_program_of_a_backup_and_a_copy() {
    let Some(scratch) = support::scratch().await else {
        return;
    };
    scratch
        .client()
        .await
        .batch_execute("CREATE TABLE t (id int)")
        .await
        .unwrap();
    let output_folder = private_folder();
    let alive = output_folder.path().join("alive");
    let programs = FakePrograms::new(&[(
        "pg_dump",
        &format!("echo $$ > {}\nexec sleep 90", alive.display()),
    )]);
    let rig = programs.rig(&scratch, output_folder.path()).await;
    let target = scratch.other_database("copy");
    for (tool, arguments) in [
        ("pg_backup_run", json!({})),
        (
            "pg_copy_objects",
            json!({"to_database": target, "confirm": true}),
        ),
    ] {
        let _ = std::fs::remove_file(&alive);
        let answer = within(
            Duration::from_secs(45),
            tool,
            rig.cancelled_when(
                tool,
                arguments,
                until("the program", || {
                    std::fs::read_to_string(&alive).is_ok_and(|pid| pid.ends_with('\n'))
                }),
            ),
        )
        .await;
        assert_eq!(answer["code"], "call.cancelled", "{tool}: {answer}");
        let pid = std::fs::read_to_string(&alive)
            .unwrap_or_else(|error| panic!("{tool} never started its program: {error}, {answer}"));
        assert!(
            !Path::new("/proc").exists()
                || !PathBuf::from(format!("/proc/{}", pid.trim())).exists(),
            "{tool} left process {pid} behind"
        );
    }
    assert!(!has_database(&scratch, &target).await);
    rig.finish().await;
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_line_that_is_not_utf_8_does_not_end_a_dump() {
    let Some(scratch) = support::scratch().await else {
        return;
    };
    let output_folder = private_folder();
    let programs = FakePrograms::new(&[(
        "pg_dump",
        "for part in \"$@\"; do case $part in --file=*) file=${part#--file=};; esac; done\nprintf 'a \\377 b\\n' >&2\nsleep 1\nprintf 'the end\\n' >&2 || exit 9\necho done > \"$file\"",
    )]);
    let rig = programs.rig(&scratch, output_folder.path()).await;
    let dumped = rig
        .done("pg_dump", json!({"file": "a.dump", "format": "custom"}))
        .await;
    let lines = dumped["stderr_tail"].to_string();
    assert!(lines.contains("the end"), "{dumped}");
    assert!(lines.contains('\u{fffd}'), "{dumped}");
    rig.finish().await;
}

async fn held_table(scratch: &support::Scratch, database: &str) -> tokio_postgres::Client {
    let blocker = scratch.client_of(database).await;
    blocker
        .batch_execute("BEGIN; CREATE TABLE IF NOT EXISTS held (id int); COMMIT; BEGIN; LOCK TABLE held IN ACCESS EXCLUSIVE MODE")
        .await
        .unwrap();
    blocker
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_long_statement_in_another_database_blocks_no_call_and_no_cancel() {
    let Some(scratch) = support::scratch().await else {
        return;
    };
    let other = scratch.other_database("slow");
    scratch
        .client()
        .await
        .batch_execute(&format!("CREATE DATABASE {other}"))
        .await
        .unwrap();
    let rig = rig(
        &scratch,
        Setup {
            environment: vec![("OWNPG_CURSOR_EXPIRY", "2".to_owned())],
            ..Setup::default()
        },
    )
    .await;
    let _blocker = held_table(&scratch, &other).await;
    let long = rig.cancelled_after(
        "pg_run_query",
        json!({"sql": "SELECT count(*) FROM held", "database": other}),
        Duration::from_secs(5),
    );
    let reads = async {
        tokio::time::sleep(Duration::from_millis(2_500)).await;
        within(
            SOON,
            "a read beside it",
            rig.done("pg_run_query", json!({"sql": "SELECT 1"})),
        )
        .await;
        within(
            SOON,
            "a read in the same database",
            rig.done(
                "pg_run_query",
                json!({"sql": "SELECT 1", "database": other}),
            ),
        )
        .await;
    };
    let started = Instant::now();
    let (answer, ()) = tokio::join!(long, reads);
    assert!(
        started.elapsed() < Duration::from_secs(5) + SOON,
        "{answer}"
    );
    rig.finish().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_long_statement_blocks_no_other_call_on_its_database() {
    let Some(scratch) = support::scratch().await else {
        return;
    };
    let rig = plain(&scratch).await;
    let _blocker = held_table(&scratch, &scratch.database).await;
    let long = || {
        rig.cancelled_after(
            "pg_run_query",
            json!({"sql": "SELECT count(*) FROM held"}),
            Duration::from_secs(8),
        )
    };
    let others = async {
        tokio::time::sleep(Duration::from_millis(500)).await;
        for (tool, arguments) in [
            ("pg_locks", json!({})),
            ("pg_activity", json!({})),
            ("pg_doctor", json!({})),
            ("pg_run_query", json!({"sql": "SELECT 1"})),
            (
                "pg_table",
                json!({"operation": "create", "name": "beside", "columns": [{"name": "id", "data_type": "int"}]}),
            ),
        ] {
            within(SOON, tool, rig.done(tool, arguments)).await;
        }
        let begun = within(
            SOON,
            "begin",
            rig.done("pg_transaction", json!({"operation": "begin"})),
        )
        .await;
        let handle = begun["handle"]["id"].as_str().unwrap().to_owned();
        for (tool, arguments) in [
            (
                "pg_run_write",
                json!({"sql": "INSERT INTO beside VALUES (1)", "transaction": handle}),
            ),
            (
                "pg_transaction",
                json!({"operation": "status", "handle": handle}),
            ),
            (
                "pg_transaction",
                json!({"operation": "commit", "handle": handle}),
            ),
        ] {
            within(SOON, tool, rig.done(tool, arguments)).await;
        }
    };
    tokio::join!(long(), long(), others);
    rig.finish().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_transaction_of_a_tool_is_never_offered_to_another_call() {
    let Some(scratch) = support::scratch().await else {
        return;
    };
    for is_pooled in [false, true] {
        let rig = rig(
            &scratch,
            Setup {
                is_pooled,
                ..Setup::default()
            },
        )
        .await;
        let _blocker = held_table(&scratch, &scratch.database).await;
        let table = format!("made_{is_pooled}");
        let folder = migrations(&[(
            "0001_wait.sql",
            &format!("CREATE TABLE {table} (id int); LOCK TABLE held IN ACCESS EXCLUSIVE MODE;"),
        )]);
        let change = rig.cancelled_after(
            "pg_migration_apply",
            json!({"directory": folder.path(), "version": "0001_wait", "confirm": true}),
            Duration::from_secs(4),
        );
        let others = async {
            tokio::time::sleep(Duration::from_millis(1_000)).await;
            within(
                SOON,
                "a write beside the change",
                rig.done(
                    "pg_table",
                    json!({"operation": "create", "name": format!("beside_{is_pooled}"), "columns": [{"name": "id", "data_type": "int"}]}),
                ),
            )
            .await;
            let begun = within(
                SOON,
                "begin beside the change",
                rig.done("pg_transaction", json!({"operation": "begin"})),
            )
            .await;
            let second = rig
                .failed("pg_transaction", json!({"operation": "begin"}))
                .await;
            assert_eq!(second["code"], "handle.state", "{second}");
            let offered = &second["nextCalls"][0]["arguments"];
            assert_eq!(offered["operation"], "commit", "{second}");
            assert_eq!(offered["handle"], begun["handle"]["id"], "{second}");
            rig.done(
                "pg_transaction",
                json!({"operation": "rollback", "handle": begun["handle"]["id"].as_str().unwrap()}),
            )
            .await;
        };
        tokio::join!(change, others);
        rig.finish().await;
    }
}

async fn pooled_engine(scratch: &support::Scratch, size: &str) -> Engine {
    scratch
        .client()
        .await
        .batch_execute("CREATE SCHEMA app; CREATE TABLE app.big AS SELECT g AS id FROM generate_series(1, 40) g")
        .await
        .unwrap();
    let settings = scratch.settings_with(
        FlagLayer {
            schema: Some("app".to_owned()),
            ..FlagLayer::default()
        },
        &[("OWNPG_POOL_SIZE", size)],
    );
    Engine::start_pooled(Arc::new(settings), Hints::default())
        .await
        .expect("the pooled engine starts")
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_read_of_one_caller_keeps_the_cursor_of_another() {
    let Some(scratch) = support::scratch().await else {
        return;
    };
    let engine = pooled_engine(&scratch, "1").await;
    let first = engine
        .run_read_paged("SELECT id FROM big ORDER BY id", true, PAGE, "alice")
        .await
        .unwrap();
    let cursor = first.cursor.unwrap();
    let fetch = async {
        tokio::time::sleep(Duration::from_millis(300)).await;
        engine.fetch(&cursor, PAGE, "alice").await
    };
    let (read, page) = tokio::join!(engine.run_read("SELECT pg_sleep(1)", PAGE), fetch);
    read.expect("the read of bob runs on the only connection");
    assert_eq!(
        page.expect("the cursor of alice is still there").row_count,
        5
    );
    engine.release_everything().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_slow_page_of_one_caller_blocks_no_other_caller() {
    let Some(scratch) = support::scratch().await else {
        return;
    };
    let engine = pooled_engine(&scratch, "3").await;
    let slow = engine
        .run_read_paged(
            "SELECT id, CASE WHEN id > 6 THEN pg_sleep(0.5) END FROM big ORDER BY id",
            true,
            PAGE,
            "alice",
        )
        .await
        .unwrap()
        .cursor
        .unwrap();
    let quick = engine
        .run_read_paged("SELECT id FROM big ORDER BY id", true, PAGE, "bob")
        .await
        .unwrap()
        .cursor
        .unwrap();
    let others = async {
        tokio::time::sleep(Duration::from_millis(300)).await;
        within(
            Duration::from_secs(1),
            "a read",
            engine.run_read("SELECT 1", PAGE),
        )
        .await
        .unwrap();
        within(
            Duration::from_secs(1),
            "a page of bob",
            engine.fetch(&quick, PAGE, "bob"),
        )
        .await
        .unwrap();
    };
    let (page, ()) = tokio::join!(engine.fetch(&slow, PAGE, "alice"), others);
    assert_eq!(page.unwrap().row_count, 5);
    engine.release_everything().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_database_that_opens_slowly_holds_up_only_its_own_callers() {
    let Some(scratch) = support::scratch().await else {
        return;
    };
    let (slow, quick) = (
        scratch.other_database("slow"),
        scratch.other_database("quick"),
    );
    let client = scratch.client().await;
    for name in [&slow, &quick] {
        client
            .batch_execute(&format!("CREATE DATABASE {name}"))
            .await
            .unwrap();
    }
    let rig = plain(&scratch).await;
    client
        .batch_execute(&format!("BEGIN; ALTER DATABASE {slow} RENAME TO {slow}_b"))
        .await
        .unwrap();
    let read = |database: &str| {
        rig.done(
            "pg_run_query",
            json!({"sql": "SELECT 1", "database": database}),
        )
    };
    let others = async {
        tokio::time::sleep(Duration::from_millis(500)).await;
        within(SOON, "another database", read(&quick)).await;
        within(SOON, "the served one", rig.done("pg_doctor", json!({}))).await;
        client.batch_execute("ROLLBACK").await.unwrap();
    };
    let (first, second, ()) = tokio::join!(read(&slow), read(&slow), others);
    assert_eq!(first["row_count"], 1);
    assert_eq!(second["row_count"], 1);
    rig.finish().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_stopped_engine_starts_no_statement_and_still_cleans_up() {
    let Some(scratch) = support::scratch().await else {
        return;
    };
    let settings = Arc::new(scratch.settings(FlagLayer::default()));
    let engine = Engine::start(settings, Hints::default()).await.unwrap();
    let handle = ownpg_core::engine::CALL_ID
        .scope(7, engine.begin_transaction("a"))
        .await
        .unwrap();
    engine.stop_every_call().await.unwrap();
    let refused = ownpg_core::engine::CALL_ID
        .scope(7, engine.commit(&handle.id, "a"))
        .await
        .unwrap_err();
    assert_eq!(refused.id(), ownpg_core::ErrorId::CallCancelled);
    let gone = ownpg_core::engine::outside_the_call(engine.rollback(&handle.id, "a"))
        .await
        .unwrap();
    assert_eq!(gone.state, HandleState::RolledBack);
    engine.release_everything().await.unwrap();
}

fn uses_the_right_programs(rig: &Value) -> bool {
    rig["host_programs"].as_array().is_some_and(|programs| {
        programs
            .iter()
            .any(|program| program["name"] == "pg_dump" && program["path"].is_string())
    })
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_database_name_with_an_equals_sign_goes_through_dump_restore_and_copy() {
    let Some(scratch) = support::scratch().await else {
        return;
    };
    let name = format!("{}_a=b", scratch.database);
    let (copy, back) = (format!("{name}c"), format!("{name}r"));
    for made in [&name, &copy, &back] {
        scratch.at_the_end(format!("DROP DATABASE IF EXISTS \"{made}\" WITH (FORCE)"));
    }
    scratch
        .client()
        .await
        .batch_execute(&format!("CREATE DATABASE \"{name}\""))
        .await
        .unwrap();
    scratch
        .client_of(&name)
        .await
        .batch_execute(
            "CREATE TABLE people (id int PRIMARY KEY); INSERT INTO people VALUES (1), (2)",
        )
        .await
        .unwrap();
    let rig = plain(&scratch).await;
    if !uses_the_right_programs(&rig.done("pg_doctor", json!({})).await) {
        rig.finish().await;
        return;
    }
    rig.changed(
        "pg_dump",
        json!({"file": "a.dump", "format": "custom", "database": name}),
    )
    .await;
    rig.changed(
        "pg_dumpall_globals",
        json!({"file": "roles.sql", "database": name}),
    )
    .await;
    rig.changed(
        "pg_restore",
        json!({"file": "a.dump", "from_database": name, "new_database": back}),
    )
    .await;
    rig.changed(
        "pg_copy_objects",
        json!({"to_database": copy, "database": name, "confirm": true}),
    )
    .await;
    rig.changed(
        "pg_restore_rehearsal",
        json!({"file": "a.dump", "database": name}),
    )
    .await;
    for made in [&copy, &back] {
        let rows = rig
            .done(
                "pg_run_query",
                json!({"sql": "SELECT count(*) FROM people", "database": made}),
            )
            .await;
        assert_eq!(rows["rows"][0][0], 2, "{made}: {rows}");
    }
    rig.finish().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_dump_with_approvals_comes_back_without_them() {
    let Some(scratch) = support::scratch().await else {
        return;
    };
    let rig = plain(&scratch).await;
    scratch
        .client()
        .await
        .batch_execute("CREATE TABLE people (id int); INSERT INTO people VALUES (1)")
        .await
        .unwrap();
    rig.done(
        "pg_approval",
        json!({"operation": "request", "subject": "0001"}),
    )
    .await;
    for (format, file) in [("plain", "a.sql"), ("custom", "a.dump")] {
        rig.changed(
            "pg_dump",
            json!({"file": file, "format": format, "whole_database": true}),
        )
        .await;
        let name = scratch.other_database(format);
        let restored = rig
            .changed("pg_restore", json!({"file": file, "new_database": name}))
            .await;
        assert!(
            restored["notes"].to_string().contains("ownpg_approvals"),
            "{restored}"
        );
        let left = scratch
            .client_of(&name)
            .await
            .query_one(
                "SELECT to_regclass('public.people') IS NOT NULL, to_regclass('public.ownpg_approvals') IS NULL",
                &[],
            )
            .await
            .unwrap();
        assert!(left.get::<_, bool>(0) && left.get::<_, bool>(1), "{format}");
    }
    let refused = rig
        .failed("pg_restore", json!({"file": "a.sql", "confirm": true}))
        .await;
    assert!(
        refused["message"].to_string().contains("new_database"),
        "{refused}"
    );
    let empty = scratch.other_database("empty");
    scratch
        .client()
        .await
        .batch_execute(&format!("CREATE DATABASE {empty}"))
        .await
        .unwrap();
    let into = |dry_run: bool| json!({"file": "a.dump", "from_database": scratch.database, "database": empty, "dry_run": dry_run});
    let planned = rig.done("pg_restore", into(true)).await;
    assert!(
        planned["arguments"].to_string().contains("--use-list="),
        "{planned}"
    );
    let restored = rig.changed("pg_restore", into(false)).await;
    assert!(
        restored["notes"].to_string().contains("ownpg_approvals"),
        "{restored}"
    );
    rig.finish().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_migration_outside_a_transaction_always_has_a_way_on() {
    let Some(scratch) = support::scratch().await else {
        return;
    };
    let client = scratch.client().await;
    client
        .batch_execute("CREATE TABLE people (id int, email text); INSERT INTO people VALUES (1, 'x'), (2, 'x')")
        .await
        .unwrap();
    let rig = plain(&scratch).await;
    let folder = migrations(&[
        (
            "0001_email.sql",
            "CREATE UNIQUE INDEX CONCURRENTLY people_email ON people (email);",
        ),
        (
            "0002_id.sql",
            "CREATE INDEX CONCURRENTLY people_id ON people (id);",
        ),
    ]);
    let apply =
        |version: &str| json!({"directory": folder.path(), "version": version, "confirm": true});
    let stopped = rig.failed("pg_migration_apply", apply("0001_email")).await;
    assert_eq!(stopped["sqlstate"], "23505", "{stopped}");
    assert!(
        stopped["remedy"].to_string().contains("people_email"),
        "{stopped}"
    );
    let calls = stopped["nextCalls"].as_array().unwrap().clone();
    assert_eq!(calls[0]["tool"], "pg_index", "{stopped}");
    assert_eq!(calls[1]["tool"], "pg_migration_apply", "{stopped}");
    client
        .batch_execute("UPDATE people SET email = 'y' WHERE id = 2")
        .await
        .unwrap();
    for call in calls {
        let mut arguments = call["arguments"].clone();
        arguments["confirm"] = json!(true);
        rig.done(call["tool"].as_str().unwrap(), arguments).await;
    }
    let again = rig.done("pg_migration_apply", apply("0001_email")).await;
    assert_eq!(again["is_applied"], true, "{again}");
    assert!(
        again["notes"].to_string().contains("applied already"),
        "{again}"
    );
    client
        .batch_execute(
            "CREATE FUNCTION no() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN RAISE EXCEPTION 'not now'; END $$; CREATE TRIGGER no BEFORE INSERT ON ownpg_migrations FOR EACH ROW EXECUTE FUNCTION no()",
        )
        .await
        .unwrap();
    let unrecorded = rig.failed("pg_migration_apply", apply("0002_id")).await;
    assert!(
        unrecorded["remedy"].to_string().contains("INSERT INTO"),
        "{unrecorded}"
    );
    client
        .batch_execute("DROP TRIGGER no ON ownpg_migrations")
        .await
        .unwrap();
    let call = &unrecorded["nextCalls"][0];
    rig.done(call["tool"].as_str().unwrap(), call["arguments"].clone())
        .await;
    let again = rig.done("pg_migration_apply", apply("0002_id")).await;
    assert!(
        again["notes"].to_string().contains("applied already"),
        "{again}"
    );
    std::fs::write(folder.path().join("0002_id.sql"), "SELECT 1;").unwrap();
    let changed = rig.failed("pg_migration_apply", apply("0002_id")).await;
    assert!(
        changed["message"].to_string().contains("changed after"),
        "{changed}"
    );
    rig.finish().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_index_that_stays_invalid_shows_in_the_check_of_its_migration() {
    let Some(scratch) = support::scratch().await else {
        return;
    };
    let client = scratch.client().await;
    client
        .batch_execute("CREATE TABLE people (email text); INSERT INTO people VALUES ('x'), ('x')")
        .await
        .unwrap();
    client
        .batch_execute("CREATE UNIQUE INDEX CONCURRENTLY people_email ON people (email)")
        .await
        .unwrap_err();
    let rig = plain(&scratch).await;
    let folder = migrations(&[(
        "0001_email.sql",
        "CREATE UNIQUE INDEX CONCURRENTLY IF NOT EXISTS people_email ON people (email);",
    )]);
    let applied = rig
        .done(
            "pg_migration_apply",
            json!({"directory": folder.path(), "version": "0001_email", "confirm": true}),
        )
        .await;
    assert_eq!(applied["check"]["has_passed"], false, "{applied}");
    assert_eq!(
        applied["nextCalls"][0]["arguments"]["operation"], "reindex",
        "{applied}"
    );
    rig.finish().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn drift_counts_names_and_definitions_and_no_internal_numbers() {
    let Some(scratch) = support::scratch().await else {
        return;
    };
    let client = scratch.client().await;
    let rig = plain(&scratch).await;
    let folder = migrations(&[(
        "0001_all.sql",
        "SELECT pg_catalog.set_config('search_path', '', false); CREATE TYPE public.mood AS ENUM ('ok'); CREATE TABLE public.people (id int PRIMARY KEY, email text DEFAULT 'x', mood public.mood); CREATE INDEX people_email ON public.people (email); CREATE VIEW public.names AS SELECT email FROM public.people;",
    )]);
    let directory = json!({"directory": folder.path()});
    rig.changed(
        "pg_migration_apply",
        json!({"directory": folder.path(), "version": "0001_all", "confirm": true}),
    )
    .await;
    let drift = |rig| async move {
        let rig: &Rig = rig;
        rig.done("pg_migration_drift", directory.clone()).await
    };
    let same = drift.clone()(&rig).await;
    assert_eq!(same["has_drifted"], false, "{same}");
    client
        .batch_execute("DROP INDEX people_email; CREATE INDEX people_email ON people (email); DROP VIEW names; CREATE VIEW names AS SELECT email FROM people")
        .await
        .unwrap();
    let same = drift.clone()(&rig).await;
    assert_eq!(same["has_drifted"], false, "{same}");
    client
        .batch_execute("ALTER TABLE people ALTER COLUMN email SET DEFAULT 'y'")
        .await
        .unwrap();
    let moved = drift.clone()(&rig).await;
    assert_eq!(moved["has_drifted"], true, "{moved}");
    client
        .batch_execute("UPDATE ownpg_migrations SET fingerprint = md5('old')")
        .await
        .unwrap();
    let old_drift = drift(&rig).await;
    assert_eq!(old_drift["has_drifted"], false, "{old_drift}");
    assert!(
        old_drift["note"].to_string().contains("another form"),
        "{old_drift}"
    );
    rig.finish().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_foreign_principal_begins_beside_an_open_handle_in_a_pool() {
    let Some(scratch) = support::scratch().await else {
        return;
    };
    let rig = rig(
        &scratch,
        Setup {
            is_pooled: true,
            ..Setup::default()
        },
    )
    .await;
    let scopes = [
        ownpg_core::tool_specs::SCOPE_READ,
        ownpg_core::tool_specs::SCOPE_WRITE,
    ];
    let mut handles = Vec::new();
    for name in ["ann", "bob"] {
        let (is_done, begun) = rig
            .as_caller(
                caller(name, &scopes),
                "pg_transaction",
                json!({"operation": "begin"}),
            )
            .await;
        assert!(is_done, "{begun}");
        handles.push(begun["handle"]["id"].as_str().unwrap().to_owned());
    }
    let (is_done, stolen) = rig
        .as_caller(
            caller("bob", &scopes),
            "pg_transaction",
            json!({"operation": "commit", "handle": handles[0]}),
        )
        .await;
    assert!(!is_done, "{stolen}");
    assert_eq!(
        stolen["nextCalls"][0]["arguments"]["operation"], "begin",
        "{stolen}"
    );
    rig.finish().await;
}
