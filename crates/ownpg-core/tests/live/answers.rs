use crate::lifecycle::{Rig, Setup, plain, rig};
use crate::support;

use ownpg_core::config::{FlagLayer, Mode};
use serde_json::{Value, json};

async fn there_and_back(rig: &Rig, tool: &str, arguments: Value) -> Value {
    let answer = rig.changed(tool, arguments.clone()).await;
    assert!(
        answer["changed"].is_string(),
        "{tool} {arguments}: {answer}"
    );
    assert!(
        answer["undo"]["call"]["tool"].is_string(),
        "{tool} {arguments} names no way back: {answer}"
    );
    rig.undo(&answer).await;
    answer
}

async fn forward(rig: &Rig, tool: &str, arguments: Value) -> Value {
    let answer = rig.changed(tool, arguments).await;
    assert!(answer["undo"]["note"].is_string(), "{answer}");
    answer
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_table_and_its_parts_change_with_a_check_and_come_back() {
    let Some(scratch) = support::scratch().await else {
        return;
    };
    let rig = plain(&scratch).await;
    let columns = json!([
        {"name": "id", "data_type": "bigint", "primary_key": true},
        {"name": "Email", "data_type": "varchar(40)", "default": "'none'"},
        {"name": "age", "data_type": "integer"}
    ]);
    let made = there_and_back(
        &rig,
        "pg_table",
        json!({"operation": "create", "name": "people", "columns": columns}),
    )
    .await;
    assert_eq!(made["undo"]["call"]["arguments"]["operation"], "drop");
    assert_eq!(made["row_count"], 0, "the older fields stay: {made}");
    forward(
        &rig,
        "pg_table",
        json!({"operation": "create", "name": "people", "columns": columns}),
    )
    .await;
    let again = forward(
        &rig,
        "pg_table",
        json!({"operation": "create", "name": "people", "columns": columns, "if_not_exists": true}),
    )
    .await;
    assert!(
        again["undo"].get("call").is_none(),
        "a table that was there is not dropped: {again}"
    );
    for (tool, arguments) in [
        (
            "pg_table",
            json!({"operation": "rename", "name": "people", "new_name": "persons"}),
        ),
        (
            "pg_table",
            json!({"operation": "set_unlogged", "name": "people"}),
        ),
        (
            "pg_column",
            json!({"operation": "add", "table": "people", "column": "note", "data_type": "text"}),
        ),
        (
            "pg_column",
            json!({"operation": "drop", "table": "people", "column": "age"}),
        ),
        (
            "pg_column",
            json!({"operation": "rename", "table": "people", "column": "age", "new_name": "years"}),
        ),
        (
            "pg_column",
            json!({"operation": "alter_type", "table": "people", "column": "Email", "data_type": "text"}),
        ),
        (
            "pg_column",
            json!({"operation": "set_default", "table": "people", "column": "age", "default": "18"}),
        ),
        (
            "pg_column",
            json!({"operation": "drop_default", "table": "people", "column": "Email"}),
        ),
        (
            "pg_column",
            json!({"operation": "set_not_null", "table": "people", "column": "age"}),
        ),
        (
            "pg_column",
            json!({"operation": "set_statistics", "table": "people", "column": "age", "statistics": 200}),
        ),
        (
            "pg_column",
            json!({"operation": "set_storage", "table": "people", "column": "Email", "storage": "external"}),
        ),
        (
            "pg_column",
            json!({"operation": "set_compression", "table": "people", "column": "Email", "compression": "pglz"}),
        ),
        (
            "pg_constraint",
            json!({"operation": "add", "table": "people", "kind": "check", "expression": "age > 0"}),
        ),
        (
            "pg_index",
            json!({"operation": "create", "table": "people", "columns": ["age"]}),
        ),
        (
            "pg_comment",
            json!({"target": "column", "name": "people", "member": "age", "comment": "in years"}),
        ),
        (
            "pg_policy",
            json!({"operation": "enable_rls", "table": "people"}),
        ),
        (
            "pg_policy",
            json!({"operation": "create", "table": "people", "name": "own", "using": "age > 3"}),
        ),
    ] {
        let mut arguments = arguments;
        if tool != "pg_comment" {
            arguments["confirm"] = json!(true);
        }
        there_and_back(&rig, tool, arguments).await;
    }
    let typed = rig
        .done("pg_describe", json!({"name": "people"}))
        .await
        .to_string();
    assert!(typed.contains("character varying(40)"), "{typed}");
    rig.finish().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn what_was_dropped_comes_back_from_its_old_definition() {
    let Some(scratch) = support::scratch().await else {
        return;
    };
    let rig = plain(&scratch).await;
    scratch.client().await.batch_execute(&format!(
            "SET search_path = {}; \
             CREATE TABLE towns (id int PRIMARY KEY, name text); \
             CREATE TABLE people (id int, \"Email\" text, town int, age int, CONSTRAINT people_age CHECK (age > 0 AND age < 200), \
               CONSTRAINT people_town FOREIGN KEY (town) REFERENCES towns (id) ON DELETE SET NULL DEFERRABLE INITIALLY DEFERRED, CONSTRAINT people_mail UNIQUE (\"Email\", id)); \
             CREATE UNIQUE INDEX people_lower ON people (lower(\"Email\"), age DESC NULLS LAST) INCLUDE (town) WHERE age > 18; \
             CREATE VIEW adults AS SELECT id, \"Email\" FROM people WHERE age >= 18; \
             CREATE MATERIALIZED VIEW counted AS SELECT count(*) AS n FROM people; \
             CREATE SEQUENCE numbers INCREMENT 5 START 10 CYCLE MAXVALUE 1000; \
             CREATE FUNCTION touch() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN RETURN NEW; END $$; \
             CREATE FUNCTION plus(a int, b int) RETURNS int LANGUAGE sql IMMUTABLE STRICT AS 'SELECT a + b'; \
             CREATE TRIGGER touched BEFORE INSERT OR UPDATE ON people FOR EACH ROW EXECUTE FUNCTION touch(); \
             CREATE TYPE mood AS ENUM ('good', 'bad'); \
             CREATE TYPE pair AS (a int, b text); \
             CREATE DOMAIN positive AS int DEFAULT 1 CONSTRAINT more CHECK (VALUE > 0); \
             CREATE PUBLICATION {}_pub FOR TABLE people WITH (publish = 'insert, update'); \
             CREATE POLICY own ON people AS RESTRICTIVE FOR SELECT USING (age > 3);",
            "public", scratch.database
        )).await.unwrap();
    let publication = format!("{}_pub", scratch.database);
    for (tool, arguments) in [
        (
            "pg_constraint",
            json!({"operation": "drop", "table": "people", "name": "people_age"}),
        ),
        (
            "pg_constraint",
            json!({"operation": "drop", "table": "people", "name": "people_town"}),
        ),
        (
            "pg_constraint",
            json!({"operation": "drop", "table": "people", "name": "people_mail"}),
        ),
        (
            "pg_constraint",
            json!({"operation": "rename", "table": "people", "name": "people_age", "new_name": "x"}),
        ),
        (
            "pg_index",
            json!({"operation": "drop", "name": "people_lower"}),
        ),
        (
            "pg_index",
            json!({"operation": "rename", "name": "people_lower", "new_name": "x"}),
        ),
        ("pg_view", json!({"operation": "drop", "name": "adults"})),
        (
            "pg_view",
            json!({"operation": "create", "name": "adults", "or_replace": true, "query": "SELECT id, \"Email\" FROM people"}),
        ),
        (
            "pg_view",
            json!({"operation": "drop", "name": "counted", "materialized": true}),
        ),
        (
            "pg_sequence",
            json!({"operation": "alter", "name": "numbers", "increment": "7"}),
        ),
        (
            "pg_sequence",
            json!({"operation": "drop", "name": "numbers"}),
        ),
        (
            "pg_routine",
            json!({"operation": "drop", "name": "plus", "arguments": [{"name": "a", "data_type": "int"}, {"name": "b", "data_type": "int"}]}),
        ),
        (
            "pg_routine",
            json!({"operation": "create", "or_replace": true, "name": "plus", "arguments": [{"name": "a", "data_type": "int"}, {"name": "b", "data_type": "int"}], "returns": "int", "language": "sql", "body": "SELECT a"}),
        ),
        (
            "pg_routine",
            json!({"operation": "alter", "name": "plus", "arguments": [{"name": "a", "data_type": "int"}, {"name": "b", "data_type": "int"}], "volatility": "volatile"}),
        ),
        (
            "pg_trigger",
            json!({"operation": "drop", "table": "people", "name": "touched"}),
        ),
        (
            "pg_trigger",
            json!({"operation": "disable", "table": "people", "name": "touched"}),
        ),
        ("pg_type", json!({"operation": "drop", "name": "mood"})),
        ("pg_type", json!({"operation": "drop", "name": "pair"})),
        ("pg_type", json!({"operation": "drop", "name": "positive"})),
        (
            "pg_type",
            json!({"operation": "set_default", "name": "positive", "default": "5"}),
        ),
        (
            "pg_type",
            json!({"operation": "drop_constraint", "name": "positive", "constraint_name": "more"}),
        ),
        (
            "pg_type",
            json!({"operation": "rename_value", "name": "mood", "label": "bad", "new_label": "sad"}),
        ),
        (
            "pg_publication",
            json!({"operation": "drop", "name": publication}),
        ),
        (
            "pg_publication",
            json!({"operation": "set_tables", "name": publication, "tables": ["towns"]}),
        ),
        (
            "pg_policy",
            json!({"operation": "drop", "table": "people", "name": "own"}),
        ),
        (
            "pg_policy",
            json!({"operation": "alter", "table": "people", "name": "own", "using": "age > 9"}),
        ),
    ] {
        let mut arguments = arguments;
        if tool != "pg_comment" {
            arguments["confirm"] = json!(true);
        }
        there_and_back(&rig, tool, arguments).await;
    }
    let index = rig
        .done(
            "pg_run_query",
            json!({"sql": format!("SELECT pg_get_indexdef('{}.people_lower'::regclass) AS d", "public")}),
        )
        .await
        .to_string();
    for part in [
        "UNIQUE",
        "lower(",
        "age DESC NULLS LAST",
        "INCLUDE (town)",
        "WHERE (age > 18)",
    ] {
        assert!(index.contains(part), "{part}: {index}");
    }
    rig.finish().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn rows_and_upkeep_tell_what_happened_and_what_comes_next() {
    let Some(scratch) = support::scratch().await else {
        return;
    };
    let rig = plain(&scratch).await;
    scratch.client().await.batch_execute(&format!(
            "CREATE TABLE {0}.t (id int PRIMARY KEY, a int); CREATE MATERIALIZED VIEW {0}.m AS SELECT 1 AS a",
            "public"
        )).await.unwrap();
    let inserted = forward(
        &rig,
        "pg_insert",
        json!({"table": "t", "rows": [{"id": 1, "a": 1}, {"id": 2, "a": 2}]}),
    )
    .await;
    assert_eq!(inserted["rows_affected"], 2, "{inserted}");
    assert!(
        inserted["changed"]
            .as_str()
            .unwrap()
            .starts_with("2 row(s) were inserted")
    );
    assert_eq!(inserted["nextCalls"][0]["tool"], "pg_count");
    let none = forward(
        &rig,
        "pg_update",
        json!({"table": "t", "set": {"a": 3}, "filter": "id = 9"}),
    )
    .await;
    assert!(
        none["changed"].as_str().unwrap().starts_with("no row"),
        "{none}"
    );
    let loaded = forward(
        &rig,
        "pg_copy",
        json!({"direction": "in", "table": "t", "data": "3\t3\n"}),
    )
    .await;
    assert_eq!(loaded["rows_loaded"], 1, "{loaded}");
    if scratch.major().await >= 15 {
        forward(
            &rig,
            "pg_merge",
            json!({"table": "t", "rows": [{"id": 3, "a": 9}], "match_on": ["id"]}),
        )
        .await;
    }
    let handle = forward(&rig, "pg_transaction", json!({"operation": "begin"})).await;
    let handle = handle["handle"]["id"].as_str().unwrap().to_owned();
    let deleted = forward(
        &rig,
        "pg_delete",
        json!({"table": "t", "filter": "id = 1", "transaction": handle}),
    )
    .await;
    assert_eq!(
        deleted["undo"]["call"]["arguments"]["operation"],
        "rollback"
    );
    assert_eq!(deleted["nextCalls"][0]["arguments"]["operation"], "commit");
    let local = forward(
        &rig,
        "pg_run_write",
        json!({"sql": "SELECT set_config('app.user_id', '42', true)", "transaction": handle}),
    )
    .await;
    assert!(local.to_string().contains("42"), "{local}");
    let back = &deleted["undo"]["call"];
    forward(&rig, "pg_transaction", back["arguments"].clone()).await;
    let counted = rig
        .done(
            "pg_run_query",
            json!({"sql": "SELECT count(*)::text AS n FROM t"}),
        )
        .await;
    assert_eq!(counted["rows"][0][0], "3", "{counted}");
    for (tool, arguments) in [
        ("pg_vacuum", json!({"tables": ["t"]})),
        ("pg_analyze", json!({"tables": ["t"]})),
        ("pg_reindex", json!({"target": "table", "name": "t"})),
        ("pg_refresh", json!({"view": "m"})),
        (
            "pg_index",
            json!({"operation": "reindex", "target": "table", "table": "t"}),
        ),
        (
            "pg_table",
            json!({"operation": "truncate", "name": "t", "confirm": true}),
        ),
        (
            "pg_table",
            json!({"operation": "drop", "name": "t", "confirm": true}),
        ),
        (
            "pg_run_write",
            json!({"sql": "DO $$ BEGIN PERFORM 1; END $$", "confirm": true}),
        ),
        (
            "pg_masking_rules_set",
            json!({"columns": [{"column": "email", "strategy": "redact"}], "confirm": true}),
        ),
        (
            "pg_backup_policy_set",
            json!({"schedule_hours": 24, "keep": 3, "format": "custom"}),
        ),
    ] {
        forward(&rig, tool, arguments).await;
    }
    let dry = rig
        .done("pg_table", json!({"operation": "create", "name": "x", "columns": [{"name": "a", "data_type": "int"}], "dry_run": true}))
        .await;
    assert_eq!(dry["dry_run"], true);
    assert!(dry.get("undo").is_none(), "{dry}");
    let asked = forward(
        &rig,
        "pg_approval",
        json!({"operation": "request", "subject": "0001_x", "checksum": "a".repeat(64)}),
    )
    .await;
    assert_eq!(asked["state"], "pending");
    rig.finish().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs a superuser on a throwaway server"]
async fn a_role_and_its_privileges_come_back() {
    let Some(scratch) = support::scratch().await else {
        return;
    };
    let rig = plain(&scratch).await;
    let (role, group) = (
        format!("{}_r", scratch.database),
        format!("{}_g", scratch.database),
    );
    scratch.at_the_end(format!("DROP ROLE IF EXISTS {role}, {group}"));
    scratch
        .client()
        .await
        .batch_execute(&format!("CREATE TABLE {}.t (a int)", "public"))
        .await
        .unwrap();
    for name in [&role, &group] {
        forward(
            &rig,
            "pg_role",
            json!({"operation": "create", "name": name, "password": "hunter2-secret"}),
        )
        .await;
    }
    for (tool, arguments) in [
        (
            "pg_role",
            json!({"operation": "alter", "name": role, "can_login": "on", "connection_limit": "3"}),
        ),
        (
            "pg_role",
            json!({"operation": "rename", "name": role, "new_name": format!("{role}x")}),
        ),
        (
            "pg_role",
            json!({"operation": "grant_membership", "name": role, "group_role": group}),
        ),
        (
            "pg_role",
            json!({"operation": "set_config", "name": role, "parameter": "work_mem", "parameter_value": "8MB"}),
        ),
        (
            "pg_grant",
            json!({"operation": "grant", "target": "table", "names": ["t"], "privileges": ["SELECT", "INSERT"], "roles": [role]}),
        ),
        (
            "pg_grant",
            json!({"operation": "grant", "target": "schema", "privileges": ["USAGE"], "roles": [role]}),
        ),
        (
            "pg_grant",
            json!({"operation": "default_grant", "target": "table", "privileges": ["SELECT"], "roles": [role]}),
        ),
    ] {
        let mut arguments = arguments;
        if tool != "pg_comment" {
            arguments["confirm"] = json!(true);
        }
        let answer = there_and_back(&rig, tool, arguments).await;
        assert!(!answer.to_string().contains("hunter2"), "{answer}");
    }
    rig.finish().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_file_of_pg_dump_and_a_wrapped_file_are_applied() {
    let Some(scratch) = support::scratch().await else {
        return;
    };
    let rig = plain(&scratch).await;
    let folder = tempfile::tempdir().unwrap();
    let schema = "public";
    let dump = format!(
        "--\n-- PostgreSQL database dump\n--\n\n\\restrict k\n\nSET statement_timeout = 0;\nSET client_encoding = 'UTF8';\nSET standard_conforming_strings = on;\nSELECT pg_catalog.set_config('search_path', '', false);\nSET check_function_bodies = false;\nSET client_min_messages = warning;\nSET row_security = off;\nSET default_tablespace = '';\nSET default_table_access_method = heap;\n\nCREATE TABLE {schema}.brought (\n    id integer NOT NULL,\n    note text\n);\n\nCOPY {schema}.brought (id, note) FROM stdin;\n1\ta;b 'c\n2\t\\N\n\\.\n\nALTER TABLE ONLY {schema}.brought\n    ADD CONSTRAINT brought_pkey PRIMARY KEY (id);\n\n\\unrestrict k\n"
    );
    std::fs::write(folder.path().join("0001_dump.sql"), dump).unwrap();
    std::fs::write(
        folder.path().join("0002_wrapped.sql"),
        format!("BEGIN;\nCREATE TABLE {schema}.wrapped (a int);\nINSERT INTO {schema}.wrapped VALUES (1);\nCOMMIT;\n"),
    )
    .unwrap();
    for version in ["0001_dump", "0002_wrapped"] {
        rig.changed(
            "pg_migration_apply",
            json!({"directory": folder.path(), "version": version, "confirm": true}),
        )
        .await;
    }
    let held = rig
        .done(
            "pg_run_query",
            json!({"sql": "SELECT id, note FROM brought ORDER BY id"}),
        )
        .await;
    assert_eq!(held["row_count"], 2, "{held}");
    assert!(held.to_string().contains("a;b 'c"), "{held}");
    rig.done("pg_run_query", json!({"sql": "SELECT a FROM wrapped"}))
        .await;
    rig.finish().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_schema_limit_still_holds_for_a_dotted_name_and_a_search_path() {
    let Some(scratch) = support::scratch().await else {
        return;
    };
    let open = plain(&scratch).await;
    open.changed(
        "pg_routine",
        json!({"operation": "create", "name": "\"a.b\"", "returns": "int", "language": "sql", "body": "SELECT 7", "confirm": true}),
    )
    .await;
    let called = open
        .done(
            "pg_run_query",
            json!({"sql": format!("SELECT {}.\"a.b\"() AS n", "public")}),
        )
        .await;
    assert!(called.to_string().contains('7'), "{called}");
    open.finish().await;
    let reading = rig(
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
    let refused = reading
        .failed(
            "pg_run_query",
            json!({"sql": "SELECT set_config('a.b', '1', true)"}),
        )
        .await;
    assert_eq!(refused["code"], "statement.refused");
    for (tool, arguments) in [
        (
            "pg_upgrade",
            json!({"operation": "run", "new_datadir": "/x"}),
        ),
        (
            "pg_upgrade",
            json!({"operation": "transfer", "new_port": "5999"}),
        ),
        (
            "pg_recovery",
            json!({"operation": "create_restore_point", "target_name": "x"}),
        ),
    ] {
        let refused = reading.failed(tool, arguments).await;
        assert_eq!(refused["code"], "statement.refused", "{refused}");
    }
    reading.finish().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_grant_to_everyone_is_read_back_from_each_kind_of_object() {
    let Some(scratch) = support::scratch().await else {
        return;
    };
    let rig = plain(&scratch).await;
    scratch
        .client()
        .await
        .batch_execute(
            "CREATE TABLE t (a int); CREATE SEQUENCE s; CREATE TYPE mood AS ENUM ('a'); \
             CREATE FUNCTION f(a int) RETURNS int LANGUAGE sql AS 'SELECT 1'; REVOKE ALL ON FUNCTION f(int) FROM PUBLIC; REVOKE ALL ON TYPE mood FROM PUBLIC",
        )
        .await
        .unwrap();
    for arguments in [
        json!({"operation": "grant", "target": "table", "names": ["t"], "privileges": ["SELECT", "INSERT"], "roles": ["PUBLIC"]}),
        json!({"operation": "grant", "target": "table", "names": ["t"], "privileges": ["ALL"], "roles": ["PUBLIC"]}),
        json!({"operation": "grant", "target": "table", "names": ["t"], "columns": ["a"], "privileges": ["SELECT", "UPDATE"], "roles": ["PUBLIC"]}),
        json!({"operation": "grant", "target": "sequence", "names": ["s"], "privileges": ["USAGE"], "roles": ["PUBLIC"]}),
        json!({"operation": "grant", "target": "type", "names": ["mood"], "privileges": ["USAGE"], "roles": ["PUBLIC"]}),
        json!({"operation": "grant", "target": "function", "names": ["f"], "argument_types": ["int"], "privileges": ["EXECUTE"], "roles": ["PUBLIC"]}),
        json!({"operation": "grant", "target": "all_tables", "privileges": ["SELECT"], "roles": ["PUBLIC"]}),
        json!({"operation": "default_grant", "target": "table", "privileges": ["SELECT"], "roles": ["PUBLIC"]}),
    ] {
        let mut arguments = arguments;
        arguments["confirm"] = json!(true);
        there_and_back(&rig, "pg_grant", arguments).await;
    }
    rig.finish().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn postgresql_decides_about_dblink_a_wrapper_and_a_server_parameter() {
    let Some(scratch) = support::scratch().await else {
        return;
    };
    let rig = plain(&scratch).await;
    for (tool, arguments) in [
        (
            "pg_extension",
            json!({"operation": "create", "name": "dblink", "confirm": true}),
        ),
        (
            "pg_extension",
            json!({"operation": "create", "name": "postgres_fdw", "confirm": true}),
        ),
    ] {
        let (is_done, answer) = rig
            .as_caller(
                ownpg_core::identity::Principal::local(Some("tester")),
                tool,
                arguments,
            )
            .await;
        if is_done {
            rig.undo(&answer).await;
        } else {
            let is_known = answer["code"] == "privilege.missing"
                || matches!(
                    answer["sqlstate"].as_str(),
                    Some("0A000" | "58P01" | "22023")
                );
            assert!(is_known, "{answer}");
        }
    }
    let dry = rig
        .done(
            "pg_grant",
            json!({"operation": "grant", "target": "parameter", "names": ["log_min_messages", "pg_stat_statements.track"], "privileges": ["SET", "ALTER SYSTEM"], "roles": ["PUBLIC"], "dry_run": true}),
        )
        .await;
    assert!(
        dry["sql"].as_str().unwrap().contains("log_min_messages"),
        "{dry}"
    );
    rig.finish().await;
}
