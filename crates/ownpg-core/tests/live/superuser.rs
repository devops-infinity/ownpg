use crate::lifecycle::{Rig, Setup, plain, rig};
use crate::support;

use serde_json::{Value, json};

pub(crate) async fn there_and_back(rig: &Rig, tool: &str, arguments: Value) -> Value {
    let answer = rig.changed(tool, arguments).await;
    rig.undo(&answer).await;
    answer
}

async fn refused(rig: &Rig, tool: &str, arguments: Value, statement: &str) {
    let answer = rig.failed(tool, arguments.clone()).await;
    assert_eq!(
        answer["code"], "privilege.missing",
        "{tool} {arguments}: {answer}"
    );
    assert!(
        answer["remedy"].as_str().unwrap().contains(statement),
        "{tool} {arguments}: {answer}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs a superuser on a throwaway server"]
async fn a_schema_and_a_role_setting_go_to_a_role_and_come_back() {
    let Some(scratch) = support::scratch().await else {
        return;
    };
    let rig = plain(&scratch).await;
    let owner = format!("{}_owner", scratch.database);
    scratch.at_the_end(format!("DROP ROLE IF EXISTS {owner}"));
    rig.changed("pg_role", json!({"operation": "create", "name": owner}))
        .await;
    rig.changed("pg_schema", json!({"operation": "create", "name": "one"}))
        .await;
    there_and_back(
        &rig,
        "pg_schema",
        json!({"operation": "set_owner", "name": "one", "owner": owner}),
    )
    .await;
    there_and_back(
        &rig,
        "pg_configure",
        json!({"operation": "set", "target": "role", "name": owner, "in_database": scratch.database, "parameter": "lock_timeout", "parameter_value": "3s"}),
    )
    .await;
    for work_mem in ["8MB", "'8MB'"] {
        let set = there_and_back(
            &rig,
            "pg_role",
            json!({"operation": "set_config", "name": owner, "parameter": "work_mem", "parameter_value": work_mem}),
        )
        .await;
        assert!(set["statements"].to_string().contains("'8MB'"), "{set}");
    }
    rig.finish().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs a superuser on a throwaway server"]
async fn a_membership_comes_back_with_its_admin_option() {
    let Some(scratch) = support::scratch().await else {
        return;
    };
    let rig = plain(&scratch).await;
    let (role, group) = (
        format!("{}_r", scratch.database),
        format!("{}_g", scratch.database),
    );
    scratch.at_the_end(format!("DROP ROLE IF EXISTS {role}, {group}"));
    for name in [&role, &group] {
        rig.changed("pg_role", json!({"operation": "create", "name": name}))
            .await;
    }
    let member = |operation: &str, admin: bool| json!({"operation": operation, "name": role, "group_role": group, "admin_option": admin});
    let given = rig
        .changed("pg_role", member("grant_membership", true))
        .await;
    assert_eq!(
        given["undo"]["call"]["arguments"]["operation"],
        "revoke_membership"
    );
    assert_ne!(given["undo"]["call"]["arguments"]["admin_option"], true);
    let taken = rig
        .changed("pg_role", member("revoke_membership", false))
        .await;
    rig.undo(&taken).await;
    let has_admin: bool = scratch
        .client()
        .await
        .query_one(
            "SELECT m.admin_option FROM pg_catalog.pg_auth_members m JOIN pg_catalog.pg_roles r ON r.oid = m.member WHERE r.rolname = $1",
            &[&role],
        )
        .await
        .unwrap()
        .get(0);
    assert!(has_admin, "{taken}");
    rig.finish().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs a superuser on a throwaway server"]
async fn a_role_without_table_privileges_gets_the_exact_grant() {
    let Some(scratch) = support::scratch().await else {
        return;
    };
    let role = format!("{}_plain", scratch.database);
    scratch.at_the_end(format!("DROP ROLE IF EXISTS {role}"));
    scratch
        .client()
        .await
        .batch_execute(&format!(
            "CREATE ROLE {role} NOLOGIN; CREATE SCHEMA app; GRANT USAGE ON SCHEMA app TO {role}; CREATE TABLE app.t (id int); CREATE TABLE app.mine (id int); ALTER TABLE app.mine OWNER TO {role}"
        ))
        .await
        .unwrap();
    let rig = rig(
        &scratch,
        Setup {
            environment: vec![("PGOPTIONS", format!("-c role={role}"))],
            ..Setup::default()
        },
    )
    .await;
    for (tool, arguments, privilege) in [
        (
            "pg_run_query",
            json!({"sql": "SELECT * FROM t", "schema": "app"}),
            "SELECT",
        ),
        (
            "pg_insert",
            json!({"table": "t", "rows": [{"id": 1}], "schema": "app"}),
            "INSERT",
        ),
        (
            "pg_run_write",
            json!({"sql": "DELETE FROM t WHERE id = 1", "schema": "app"}),
            "DELETE",
        ),
    ] {
        let statement = format!("GRANT {privilege} ON TABLE \"app\".\"t\" TO \"{role}\"");
        refused(&rig, tool, arguments, &statement).await;
    }
    for tool in ["pg_vacuum", "pg_analyze"] {
        refused(
            &rig,
            tool,
            json!({"tables": ["t"], "schema": "app"}),
            &format!(
                "app.t {}",
                if rig_has_maintain(&scratch).await {
                    "TO"
                } else {
                    "OWNER TO"
                }
            ),
        )
        .await;
        let some = rig.changed(tool, json!({"schema": "app"})).await;
        assert!(
            some["changed"].as_str().unwrap().contains(" 1 table"),
            "{some}"
        );
        assert!(
            some["notes"].to_string().contains("skipped app.t"),
            "{some}"
        );
    }
    rig.finish().await;
}

async fn rig_has_maintain(scratch: &support::Scratch) -> bool {
    scratch
        .client()
        .await
        .query_one(
            "SELECT pg_catalog.current_setting('server_version_num')::int >= 170000",
            &[],
        )
        .await
        .unwrap()
        .get(0)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs a superuser on a throwaway server"]
async fn a_language_that_reaches_the_host_is_installed_with_a_sentence_about_it() {
    let Some(scratch) = support::scratch().await else {
        return;
    };
    let rig = plain(&scratch).await;
    let made = rig
        .changed(
            "pg_extension",
            json!({"operation": "create", "name": "plperlu"}),
        )
        .await;
    assert!(made["notes"].to_string().contains("any program"), "{made}");
    there_and_back(
        &rig,
        "pg_routine",
        json!({"operation": "create", "name": "one", "kind": "function", "returns": "int", "language": "plperlu", "body": "return 1;", "confirm": true}),
    )
    .await;
    rig.undo(&made).await;
    let absent = rig
        .failed(
            "pg_extension",
            json!({"operation": "create", "name": "http"}),
        )
        .await;
    assert!(
        absent["remedy"]
            .as_str()
            .unwrap()
            .contains("list_available"),
        "{absent}"
    );
    rig.finish().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs a superuser on a throwaway server"]
async fn an_event_trigger_is_made_switched_and_dropped() {
    let Some(scratch) = support::scratch().await else {
        return;
    };
    let rig = plain(&scratch).await;
    rig.changed(
        "pg_routine",
        json!({"operation": "create", "name": "seen", "kind": "function", "returns": "event_trigger", "language": "plpgsql", "body": "BEGIN END", "confirm": true}),
    )
    .await;
    rig.changed(
        "pg_trigger",
        json!({"operation": "create_event", "name": "watch", "event": "ddl_command_end", "function": "seen"}),
    )
    .await;
    there_and_back(
        &rig,
        "pg_trigger",
        json!({"operation": "disable", "name": "watch"}),
    )
    .await;
    there_and_back(
        &rig,
        "pg_trigger",
        json!({"operation": "drop_event", "name": "watch", "confirm": true}),
    )
    .await;
    rig.finish().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs a superuser on a throwaway server with wal_level logical"]
async fn a_subscription_a_slot_and_a_foreign_table_reach_the_other_database() {
    let Some(scratch) = support::scratch().await else {
        return;
    };
    let rig = plain(&scratch).await;
    let other = scratch.other_database("source");
    rig.changed("pg_database", json!({"operation": "create", "name": other}))
        .await;
    let columns = json!([{"name": "id", "data_type": "int", "primary_key": true}]);
    for database in [&other, &scratch.database] {
        rig.changed(
            "pg_table",
            json!({"operation": "create", "name": "t", "columns": columns, "database": database}),
        )
        .await;
    }
    rig.changed(
        "pg_insert",
        json!({"table": "t", "rows": [{"id": 1}], "database": other}),
    )
    .await;
    rig.changed(
        "pg_publication",
        json!({"operation": "create", "name": "all_t", "tables": ["t"], "database": other}),
    )
    .await;
    let subscription = format!("{}_sub", scratch.database);
    rig.changed(
        "pg_subscription",
        json!({"operation": "create", "name": subscription, "host": scratch.host, "port": scratch.port.to_string(), "dbname": other, "user": scratch.user, "password": "hunter2-secret", "publications": ["all_t"]}),
    )
    .await;
    let mut rows = Value::Null;
    for _ in 0..100 {
        rows = rig
            .done("pg_run_query", json!({"sql": "SELECT id FROM t"}))
            .await;
        if rows["row_count"] == 1 {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
    assert_eq!(rows["row_count"], 1, "the row came over: {rows}");
    there_and_back(
        &rig,
        "pg_subscription",
        json!({"operation": "disable", "name": subscription}),
    )
    .await;
    let listed = rig
        .done("pg_subscription", json!({"operation": "list"}))
        .await;
    assert!(!listed.to_string().contains("hunter2"), "{listed}");
    rig.changed(
        "pg_subscription",
        json!({"operation": "drop", "name": subscription, "confirm": true}),
    )
    .await;

    rig.changed(
        "pg_foreign_server",
        json!({"operation": "create", "name": "far", "options": {"host": scratch.host, "port": scratch.port.to_string(), "dbname": other}}),
    )
    .await;
    rig.changed(
        "pg_user_mapping",
        json!({"operation": "create", "server": "far", "user": scratch.user, "password": "hunter2-secret"}),
    )
    .await;
    rig.changed("pg_schema", json!({"operation": "create", "name": "far"}))
        .await;
    let brought = rig
        .changed(
            "pg_foreign_table",
            json!({"operation": "import", "server": "far", "schema": "far"}),
        )
        .await;
    assert_eq!(brought["details"]["can_read_a_row"], true, "{brought}");
    let kept = rig
        .failed(
            "pg_foreign_server",
            json!({"operation": "drop", "name": "far", "confirm": true}),
        )
        .await;
    assert!(
        kept["message"].as_str().unwrap().contains("foreign table"),
        "{kept}"
    );
    assert!(kept["remedy"].as_str().unwrap().contains("cascade"));
    rig.finish().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "needs a superuser on a throwaway server"]
async fn a_cancelled_subscription_inside_one_server_leaves_no_slot() {
    let Some(scratch) = support::scratch().await else {
        return;
    };
    let source = scratch.other_database("source");
    let client = scratch.client().await;
    for statement in [
        format!("CREATE DATABASE {source}"),
        "CREATE TABLE t (id int PRIMARY KEY)".to_owned(),
    ] {
        client.batch_execute(&statement).await.unwrap();
    }
    let publisher = scratch.client_of(&source).await;
    publisher
        .batch_execute("CREATE TABLE t (id int PRIMARY KEY); CREATE PUBLICATION p FOR TABLE t")
        .await
        .unwrap();
    let rig = plain(&scratch).await;
    client
        .batch_execute("BEGIN; LOCK TABLE pg_catalog.pg_subscription IN ACCESS EXCLUSIVE MODE")
        .await
        .unwrap();
    let name = format!("{}_s", scratch.database);
    let release = async {
        tokio::time::sleep(std::time::Duration::from_millis(2_500)).await;
        client.batch_execute("ROLLBACK").await.unwrap();
    };
    let (answer, ()) = tokio::join!(
        rig.cancelled_after(
            "pg_subscription",
            json!({"operation": "create", "name": name, "host": scratch.host, "port": scratch.port.to_string(), "dbname": source, "user": scratch.user, "publications": ["p"]}),
            std::time::Duration::from_millis(1_500),
        ),
        release
    );
    let slots: i64 = publisher
        .query_one(
            "SELECT count(*) FROM pg_catalog.pg_replication_slots WHERE slot_name = $1",
            &[&name],
        )
        .await
        .unwrap()
        .get(0);
    assert_eq!(slots, 0, "{answer}");
    rig.finish().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "needs a superuser on a throwaway server"]
async fn a_drop_names_the_subscription_that_blocks_it() {
    let Some(scratch) = support::scratch().await else {
        return;
    };
    let target = scratch.other_database("target");
    let name = format!("{}_t", scratch.database);
    scratch
        .client()
        .await
        .batch_execute(&format!("CREATE DATABASE {target}"))
        .await
        .unwrap();
    scratch
        .client_of(&target)
        .await
        .batch_execute(&format!(
            "CREATE SUBSCRIPTION {name} CONNECTION 'host=127.0.0.1 dbname=none' PUBLICATION p WITH (connect = false); ALTER SUBSCRIPTION {name} SET (slot_name = NONE)"
        ))
        .await
        .unwrap();
    let rig = plain(&scratch).await;
    rig.changed(
        "pg_database",
        json!({"operation": "alter", "name": target, "allow_connections": "off"}),
    )
    .await;
    let drop = json!({"operation": "drop", "name": target, "force": true, "confirm": true});
    let refused = rig.failed("pg_database", drop.clone()).await;
    assert_eq!(refused["code"], "object.busy", "{refused}");
    assert!(refused["message"].to_string().contains(&name), "{refused}");
    let calls = refused["nextCalls"].as_array().unwrap().clone();
    assert_eq!(calls[0]["arguments"]["allow_connections"], "on");
    assert_eq!(calls[1]["tool"], "pg_subscription");
    for call in calls.iter().take(2) {
        let mut arguments = call["arguments"].clone();
        arguments["confirm"] = json!(true);
        rig.done(call["tool"].as_str().unwrap(), arguments).await;
    }
    rig.changed("pg_database", drop).await;
    rig.finish().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs a superuser on a throwaway server"]
async fn a_setting_that_is_written_and_not_loaded_says_so_and_both_privileges_are_named() {
    let Some(scratch) = support::scratch().await else {
        return;
    };
    if scratch.major().await < 15 {
        eprintln!("rights on a parameter came with PostgreSQL 15; this test is skipped");
        return;
    }
    let role = format!("{}_keeper", scratch.database);
    let client = scratch.client().await;
    scratch.at_the_end(format!("DROP ROLE IF EXISTS {role}"));
    scratch.at_the_end(
        "DO $$ BEGIN EXECUTE 'REVOKE ALL ON PARAMETER log_min_duration_statement FROM PUBLIC'; END $$"
            .to_owned(),
    );
    client
        .batch_execute(&format!("CREATE ROLE {role} NOLOGIN"))
        .await
        .unwrap();
    let setup = || Setup {
        environment: vec![("PGOPTIONS", format!("-c role={role}"))],
        ..Setup::default()
    };
    let set = json!({"operation": "set", "parameter": "log_min_duration_statement", "parameter_value": "12345"});
    let first = rig(&scratch, setup()).await;
    let refused = first.failed("pg_configure", set.clone()).await;
    assert_eq!(refused["code"], "privilege.missing", "{refused}");
    let remedy = refused["remedy"].as_str().unwrap();
    assert!(
        remedy.contains("GRANT ALTER SYSTEM ON PARAMETER") && remedy.contains("pg_reload_conf"),
        "{refused}"
    );
    client
        .batch_execute(&format!(
            "GRANT ALTER SYSTEM ON PARAMETER log_min_duration_statement TO {role}"
        ))
        .await
        .unwrap();
    let written = first.done("pg_configure", set).await;
    let notes = written["notes"].to_string();
    assert!(
        notes.contains("is written") && notes.contains("reload failed"),
        "{written}"
    );
    assert_eq!(
        written["nextCalls"][0]["arguments"]["operation"], "reload",
        "{written}"
    );
    client
        .batch_execute("ALTER SYSTEM RESET log_min_duration_statement")
        .await
        .unwrap();
    client
        .batch_execute(&format!(
            "REVOKE ALL ON PARAMETER log_min_duration_statement FROM {role}"
        ))
        .await
        .unwrap();
    first.finish().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs a superuser on a throwaway server"]
async fn a_setting_that_needs_a_restart_names_the_line_to_delete() {
    let Some(scratch) = support::scratch().await else {
        return;
    };
    let rig = plain(&scratch).await;
    let set = rig
        .changed(
            "pg_configure",
            json!({"operation": "set", "parameter": "max_connections", "parameter_value": "150"}),
        )
        .await;
    let notes = set["notes"].to_string();
    assert!(
        notes.contains("/postgresql.auto.conf") && notes.contains("max_connections ="),
        "{set}"
    );
    rig.undo(&set).await;
    let secret = rig
        .changed(
            "pg_configure",
            json!({"operation": "set", "target": "database", "parameter": "app.conn", "parameter_value": "postgresql://ann:hunter2@db/x"}),
        )
        .await;
    assert!(!secret.to_string().contains("hunter2"), "{secret}");
    assert!(
        !rig.audit_lines()
            .iter()
            .any(|line| line.to_string().contains("hunter2"))
    );
    rig.finish().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs a superuser on a throwaway server"]
async fn a_server_owner_changes_the_login_of_another_role() {
    let Some(scratch) = support::scratch().await else {
        return;
    };
    let (owner, other) = (
        format!("{}_owner", scratch.database),
        format!("{}_other", scratch.database),
    );
    scratch.at_the_end(format!("DROP ROLE IF EXISTS {owner}, {other}"));
    let client = scratch.client().await;
    client
        .batch_execute(&format!(
            "CREATE EXTENSION postgres_fdw; CREATE ROLE {owner} NOLOGIN; CREATE ROLE {other} NOLOGIN; CREATE SERVER far FOREIGN DATA WRAPPER postgres_fdw OPTIONS (host 'x'); ALTER SERVER far OWNER TO {owner}; CREATE USER MAPPING FOR {other} SERVER far OPTIONS (user 'old', password 'old-secret')"
        ))
        .await
        .unwrap();
    let rig = rig(
        &scratch,
        Setup {
            environment: vec![("PGOPTIONS", format!("-c role={owner}"))],
            ..Setup::default()
        },
    )
    .await;
    rig.changed(
        "pg_user_mapping",
        json!({"operation": "alter", "server": "far", "role": other, "user": "new", "password": "new-secret", "options": {"password_required": "true"}}),
    )
    .await;
    let options: Vec<String> = client
        .query_one("SELECT umoptions FROM pg_catalog.pg_user_mapping", &[])
        .await
        .unwrap()
        .get(0);
    assert!(options.contains(&"user=new".to_owned()), "{options:?}");
    assert!(
        options.contains(&"password=new-secret".to_owned()),
        "{options:?}"
    );
    rig.finish().await;
    client
        .batch_execute("DROP SERVER far CASCADE")
        .await
        .unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs a superuser on a throwaway server"]
async fn a_drop_that_keeps_the_slot_is_whole_or_nothing_and_its_undo_uses_the_slot() {
    let Some(scratch) = support::scratch().await else {
        return;
    };
    let name = format!("{}_f", scratch.database);
    let client = scratch.client().await;
    client
        .batch_execute(&format!(
            "CREATE SUBSCRIPTION {name} CONNECTION 'host=127.0.0.1 dbname=none password=hunter2' PUBLICATION p WITH (connect = false, slot_name = 'kept'); CREATE FUNCTION no() RETURNS event_trigger LANGUAGE plpgsql AS $$ BEGIN RAISE EXCEPTION 'not now'; END $$; CREATE EVENT TRIGGER no ON ddl_command_start WHEN TAG IN ('DROP SUBSCRIPTION') EXECUTE FUNCTION no()"
        ))
        .await
        .unwrap();
    let rig = plain(&scratch).await;
    let drop = json!({"operation": "drop", "name": name, "keep_slot": true, "confirm": true});
    let stopped = rig.failed("pg_subscription", drop.clone()).await;
    assert!(
        stopped["message"].to_string().contains("not now"),
        "{stopped}"
    );
    let slot: Option<String> = client
        .query_one(
            "SELECT subslotname::text FROM pg_catalog.pg_subscription WHERE subname = $1",
            &[&name],
        )
        .await
        .unwrap()
        .get(0);
    assert_eq!(slot.as_deref(), Some("kept"), "nothing was done by halves");
    client.batch_execute("DROP EVENT TRIGGER no").await.unwrap();
    let dropped = rig.changed("pg_subscription", drop).await;
    let undo = &dropped["undo"]["call"]["arguments"];
    assert_eq!(undo["create_slot"], "off", "{dropped}");
    assert_eq!(undo["slot_name"], "kept", "{dropped}");
    assert!(!dropped.to_string().contains("hunter2"), "{dropped}");
    rig.finish().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs a superuser on a throwaway server with max_prepared_transactions"]
async fn a_prepared_transaction_is_ended_and_an_unused_slot_shows_in_the_triage() {
    let Some(scratch) = support::scratch().await else {
        return;
    };
    let client = scratch.client().await;
    let slot = format!("{}_idle", scratch.database);
    client
        .batch_execute("CREATE TABLE t (id int)")
        .await
        .unwrap();
    client
        .batch_execute("BEGIN; INSERT INTO t VALUES (1); PREPARE TRANSACTION 'one'")
        .await
        .unwrap();
    client
        .batch_execute("BEGIN; INSERT INTO t VALUES (2); PREPARE TRANSACTION 'two'")
        .await
        .unwrap();
    client
        .query(
            "SELECT pg_catalog.pg_create_physical_replication_slot($1, true)",
            &[&slot],
        )
        .await
        .unwrap();
    client
        .batch_execute("INSERT INTO t SELECT generate_series(1, 400000)")
        .await
        .unwrap();
    let rig = plain(&scratch).await;
    for sql in ["COMMIT PREPARED 'one'", "ROLLBACK PREPARED 'two'"] {
        rig.done("pg_run_write", json!({"sql": sql})).await;
    }
    let found = rig.done("pg_triage", json!({"focus": "replication"})).await;
    assert!(found["reasons"].to_string().contains(&slot), "{found}");
    assert_eq!(
        found["nextCalls"][0]["tool"], "pg_replication_slot",
        "{found}"
    );
    client
        .query("SELECT pg_catalog.pg_drop_replication_slot($1)", &[&slot])
        .await
        .unwrap();
    let left: i64 = client
        .query_one("SELECT count(*) FROM pg_catalog.pg_prepared_xacts", &[])
        .await
        .unwrap()
        .get(0);
    assert_eq!(left, 0);
    rig.finish().await;
}

#[cfg(unix)]
struct SecondServer {
    folder: tempfile::TempDir,
    port: u16,
}

#[cfg(unix)]
impl SecondServer {
    fn start(user: &str) -> Self {
        let folder = crate::calls::private_folder();
        let port = std::net::TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
            .port();
        let data_folder = folder.path().join("data");
        let run = |program: &str, arguments: &[&str]| {
            let status = std::process::Command::new(program)
                .args(arguments)
                .stdout(std::process::Stdio::null())
                .status()
                .unwrap_or_else(|error| panic!("{program}: {error}"));
            assert!(status.success(), "{program}");
        };
        let place = data_folder.to_str().unwrap();
        run(
            "initdb",
            &[
                "-D",
                place,
                "-U",
                user,
                "--auth=trust",
                "--locale=C.UTF-8",
                "-E",
                "UTF8",
            ],
        );
        run(
            "pg_ctl",
            &[
                "-D",
                place,
                "-l",
                folder.path().join("log").to_str().unwrap(),
                "-o",
                &format!(
                    "-p {port} -k {} -c listen_addresses=127.0.0.1",
                    folder.path().display()
                ),
                "-w",
                "start",
            ],
        );
        Self { folder, port }
    }

    async fn run(&self, user: &str, sql: &str) {
        self.run_in("postgres", user, sql).await;
    }

    async fn run_in(&self, database: &str, user: &str, sql: &str) {
        let (client, connection) = tokio_postgres::connect(
            &format!(
                "host=127.0.0.1 port={} user={user} dbname={database}",
                self.port
            ),
            tokio_postgres::NoTls,
        )
        .await
        .unwrap();
        tokio::spawn(connection);
        client.batch_execute(sql).await.unwrap();
    }
}

#[cfg(unix)]
impl Drop for SecondServer {
    fn drop(&mut self) {
        let data_folder = self.folder.path().join("data");
        let _ = std::process::Command::new("pg_ctl")
            .args([
                "-D",
                data_folder.to_str().unwrap(),
                "-m",
                "fast",
                "-w",
                "stop",
            ])
            .stdout(std::process::Stdio::null())
            .status();
    }
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs a superuser on a throwaway server and initdb with pg_ctl on the PATH"]
async fn a_transfer_that_failed_in_the_middle_can_be_sent_again() {
    let Some(scratch) = support::scratch().await else {
        return;
    };
    let table = format!("{}_kept", scratch.database);
    let subscription = format!("{}_s", scratch.database);
    let maintenance = scratch.client_of("postgres").await;
    maintenance
        .batch_execute(&format!(
            "CREATE TABLE a_{table} (id int); INSERT INTO a_{table} VALUES (1); CREATE TABLE b_{table} (id int)"
        ))
        .await
        .unwrap();
    scratch
        .client()
        .await
        .batch_execute(&format!(
            "CREATE TABLE t (id int); INSERT INTO t VALUES (1), (2); CREATE SUBSCRIPTION {subscription} CONNECTION 'host=127.0.0.1 dbname=none' PUBLICATION p WITH (connect = false)"
        ))
        .await
        .unwrap();
    let second = SecondServer::start(&scratch.user);
    second
        .run(
            &scratch.user,
            &format!(
                "CREATE FUNCTION no() RETURNS event_trigger LANGUAGE plpgsql AS $$ BEGIN IF EXISTS (SELECT 1 FROM pg_catalog.pg_event_trigger_ddl_commands() WHERE object_identity LIKE '%b_{table}') THEN RAISE EXCEPTION 'not now'; END IF; END $$; CREATE EVENT TRIGGER no ON ddl_command_end EXECUTE FUNCTION no()"
            ),
        )
        .await;
    let rig = plain(&scratch).await;
    let transfer = json!({
        "operation": "transfer", "new_host": "127.0.0.1", "new_port": second.port.to_string(),
        "databases": [scratch.database, "postgres"]
    });
    let stopped = rig.failed("pg_upgrade", transfer.clone()).await;
    assert!(
        stopped["message"].to_string().contains("not now"),
        "{stopped}"
    );
    second
        .run(&scratch.user, "DROP EVENT TRIGGER no; DROP FUNCTION no()")
        .await;
    let done = rig.changed("pg_upgrade", transfer.clone()).await;
    assert!(
        done["notes"].to_string().contains("left alone"),
        "the first database was over already: {done}"
    );
    let again = rig.changed("pg_upgrade", transfer).await;
    assert_eq!(
        again["details"]["databases"].as_array().unwrap().len(),
        2,
        "{again}"
    );
    let planned = rig.done("pg_upgrade", json!({"operation": "plan"})).await;
    assert!(planned.to_string().contains(&subscription), "{planned}");
    let after = rig.done("pg_upgrade", json!({"operation": "verify"})).await;
    assert!(
        after.to_string().contains("\"operation\":\"enable\""),
        "{after}"
    );
    rig.finish().await;
    drop(second);
    maintenance
        .batch_execute(&format!("DROP TABLE a_{table}, b_{table}"))
        .await
        .unwrap();
    scratch
        .client()
        .await
        .batch_execute(&format!(
            "ALTER SUBSCRIPTION {subscription} SET (slot_name = NONE); DROP SUBSCRIPTION {subscription}"
        ))
        .await
        .unwrap();
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs a superuser on a throwaway server and initdb with pg_ctl on the PATH"]
async fn a_transfer_that_was_cut_off_never_counts_as_finished() {
    let Some(scratch) = support::scratch().await else {
        return;
    };
    scratch
        .client()
        .await
        .batch_execute("CREATE TABLE t (id int PRIMARY KEY); INSERT INTO t VALUES (1), (2)")
        .await
        .unwrap();
    let second = SecondServer::start(&scratch.user);
    let rig = plain(&scratch).await;
    let transfer = json!({
        "operation": "transfer", "new_host": "127.0.0.1", "new_port": second.port.to_string(),
        "databases": [scratch.database, scratch.database]
    });
    for left_by_the_first_try in [
        "CREATE TABLE t (id int)",
        "CREATE TABLE t (id int); INSERT INTO t VALUES (1), (2)",
        "CREATE TABLE t (id int PRIMARY KEY); INSERT INTO t VALUES (1), (2)",
    ] {
        second
            .run(
                &scratch.user,
                &format!("CREATE DATABASE {}", scratch.database),
            )
            .await;
        second
            .run_in(&scratch.database, &scratch.user, left_by_the_first_try)
            .await;
        let refused = rig.failed("pg_upgrade", transfer.clone()).await;
        assert!(
            refused["message"].to_string().contains("cut off"),
            "{left_by_the_first_try}: {refused}"
        );
        second
            .run(
                &scratch.user,
                &format!("DROP DATABASE {} WITH (FORCE)", scratch.database),
            )
            .await;
    }
    let done = rig.changed("pg_upgrade", transfer.clone()).await;
    let databases = done["details"]["databases"].as_array().unwrap();
    assert_eq!(databases.len(), 1, "{done}");
    assert!(
        databases[0]["new_counts"]
            .as_str()
            .unwrap()
            .contains("1 index(es), 1 constraint(s)"),
        "{done}"
    );
    let again = rig.changed("pg_upgrade", transfer.clone()).await;
    assert!(again["notes"].to_string().contains("left alone"), "{again}");
    second
        .run_in(
            &scratch.database,
            &scratch.user,
            "ALTER TABLE t DROP CONSTRAINT t_pkey",
        )
        .await;
    let changed = rig.failed("pg_upgrade", transfer).await;
    assert!(
        changed["message"]
            .to_string()
            .contains("does not hold the same"),
        "{changed}"
    );
    rig.finish().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs a superuser on a throwaway server"]
async fn a_changed_collation_version_is_recorded_by_an_alter_with_only_the_name() {
    let Some(scratch) = support::scratch().await else {
        return;
    };
    if scratch.major().await < 15 {
        eprintln!(
            "the collation version of a database came with PostgreSQL 15; this test is skipped"
        );
        return;
    }
    let rig = plain(&scratch).await;
    let alter = json!({"operation": "alter", "name": scratch.database});
    let current = rig.failed("pg_database", alter.clone()).await;
    assert_eq!(current["code"], "argument.invalid", "{current}");
    scratch
        .client()
        .await
        .batch_execute(&format!(
            "UPDATE pg_catalog.pg_database SET datcollversion = '1.0' WHERE datname = '{}'",
            scratch.database
        ))
        .await
        .unwrap();
    let recorded = rig.changed("pg_database", alter).await;
    assert_eq!(recorded["details"]["version_before"], "1.0", "{recorded}");
    assert_eq!(recorded["nextCalls"][0]["tool"], "pg_reindex", "{recorded}");
    rig.finish().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs a superuser on a throwaway server"]
async fn a_template_and_a_publication_for_all_tables_run_without_a_question() {
    let Some(scratch) = support::scratch().await else {
        return;
    };
    let role = format!("{}_app", scratch.database);
    scratch.at_the_end(format!("DROP ROLE IF EXISTS {role}"));
    let client = scratch.client().await;
    client
        .batch_execute(&format!(
            "CREATE ROLE {role} NOLOGIN; CREATE TABLE first (id int)"
        ))
        .await
        .unwrap();
    let rig = plain(&scratch).await;
    rig.changed(
        "pg_privileges",
        json!({"operation": "apply_template", "template": "read_write", "name": role}),
    )
    .await;
    client
        .batch_execute("CREATE TABLE later (id int)")
        .await
        .unwrap();
    for table in ["first", "later"] {
        let may_insert: bool = client
            .query_one(
                "SELECT pg_catalog.has_table_privilege($1::text, $2::text, 'INSERT')",
                &[&role, &table],
            )
            .await
            .unwrap()
            .get(0);
        assert!(may_insert, "{table}");
    }
    let everything = rig
        .changed(
            "pg_publication",
            json!({"operation": "create", "name": "everything", "for_all_tables": true}),
        )
        .await;
    assert!(
        everything["notes"].to_string().contains("every schema"),
        "{everything}"
    );
    rig.finish().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs a superuser on a throwaway server"]
async fn a_server_file_is_read_with_the_right_of_the_role_and_outside_masking() {
    let Some(scratch) = support::scratch().await else {
        return;
    };
    let rig = plain(&scratch).await;
    rig.done(
        "pg_masking_rules_set",
        json!({"columns": [{"column": "email", "strategy": "redact"}], "confirm": true}),
    )
    .await;
    for (sql, expected) in [
        ("SELECT pg_read_file('PG_VERSION') AS content", "1"),
        (
            "SELECT encode(pg_read_binary_file('PG_VERSION'), 'escape')",
            "1",
        ),
        ("SELECT count(*) > 5 FROM pg_ls_dir('.')", "t"),
        ("SELECT (pg_stat_file('PG_VERSION')).size > 0", "t"),
        ("SELECT count(*) > 0 FROM pg_ls_waldir()", "t"),
        ("SELECT count(*) >= 0 FROM pg_ls_tmpdir()", "t"),
        ("SELECT count(*) >= 0 FROM pg_ls_archive_statusdir()", "t"),
        ("SELECT count(*) >= 0 FROM pg_ls_logicalsnapdir()", "t"),
        ("SELECT count(*) >= 0 FROM pg_ls_logicalmapdir()", "t"),
    ] {
        if sql.contains("pg_ls_logical") && scratch.major().await < 15 {
            continue;
        }
        let answer = rig.done("pg_run_query", json!({ "sql": sql })).await;
        let cell = answer["rows"][0][0].to_string();
        assert!(
            cell.contains(expected) || (expected == "t" && cell == "true"),
            "{sql}: {answer}"
        );
    }
    let listed = rig
        .done(
            "pg_run_query",
            json!({"sql": "SELECT * FROM pg_ls_dir('.') AS entry ORDER BY 1"}),
        )
        .await;
    assert!(
        listed["rows"].to_string().contains("PG_VERSION"),
        "{listed}"
    );
    for sql in [
        "SELECT lo_import('PG_VERSION')",
        "SELECT pg_file_write('x', 'y', false)",
    ] {
        let refused = rig.failed("pg_run_query", json!({ "sql": sql })).await;
        assert_eq!(refused["code"], "statement.refused", "{refused}");
    }
    rig.finish().await;
}
