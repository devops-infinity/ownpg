use crate::support;

use std::sync::Arc;

use ownpg_core::audit::{Sink, Transport};
use ownpg_core::config::{FlagLayer, Mode};
use ownpg_core::connect::ssh::Hints;
use ownpg_core::engine::Engine;
use ownpg_core::identity::Principal;
use ownpg_core::server::Server;
use rmcp::model::{
    CallToolRequestParams, CallToolResult, ClientCapabilities, ClientConfig, ElicitRequestParams,
    ElicitResult, ElicitationAction, Implementation, ProtocolVersion,
};
use rmcp::service::{RequestContext, RunningService};
use rmcp::{ClientHandler, ClientLifecycleMode, ErrorData, RoleClient};
use serde_json::{Value, json};

#[derive(Debug, Clone)]
struct ConfirmingClient {
    should_proceed: bool,
}

impl ClientHandler for ConfirmingClient {
    async fn create_elicitation(
        &self,
        request: ElicitRequestParams,
        _context: RequestContext<RoleClient>,
    ) -> Result<ElicitResult, ErrorData> {
        let ElicitRequestParams::FormElicitationParams { message, .. } = request else {
            return Ok(ElicitResult::new(ElicitationAction::Cancel));
        };
        assert!(message.contains("destructive"), "{message}");
        Ok(ElicitResult::new(ElicitationAction::Accept)
            .with_content(json!({"proceed": self.should_proceed})))
    }

    fn get_info(&self) -> ClientConfig {
        ClientConfig::new(
            ClientCapabilities::builder().enable_elicitation().build(),
            Implementation::new("write-test", "0"),
        )
        .with_protocol_version(ProtocolVersion::V_2026_07_28)
    }
}

struct Rig<C: rmcp::service::Service<RoleClient>> {
    engine: Arc<Engine>,
    client: RunningService<RoleClient, C>,
    server_task: tokio::task::JoinHandle<ownpg_core::Result<ownpg_core::ExitClass>>,
    audit_directory: std::path::PathBuf,
}

async fn seed_schema(scratch: &support::Scratch) {
    let client = scratch.client().await;
    client
        .batch_execute(
            "CREATE SCHEMA app; \
             CREATE TABLE app.items (id int primary key, name text not null, qty int default 0, tags text[]); \
             INSERT INTO app.items (id, name, qty) VALUES (1, 'one', 1), (2, 'two', 2), (3, 'three', 3); \
             CREATE SCHEMA other; CREATE TABLE other.secrets (id int);",
        )
        .await
        .unwrap();
}

async fn engine_and_audit(scratch: &support::Scratch, mode: Mode) -> (Arc<Engine>, Arc<Sink>) {
    engine_and_audit_with(scratch, mode, &[]).await
}

async fn engine_and_audit_with(
    scratch: &support::Scratch,
    mode: Mode,
    environment_pairs: &[(&str, &str)],
) -> (Arc<Engine>, Arc<Sink>) {
    static AUDIT_SEQUENCE: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
    let sequence = AUDIT_SEQUENCE.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let settings = Arc::new(
        scratch.settings_with(
            FlagLayer {
                schema: Some("app".to_owned()),
                mode: Some(mode),
                audit_path: Some(
                    scratch
                        .paths
                        .data_dir
                        .join(format!("audit-rig-{sequence}.jsonl")),
                ),
                ..FlagLayer::default()
            },
            environment_pairs,
        ),
    );
    let audit = Arc::new(
        Sink::open(&settings.audit, &settings.paths.data_dir, None).expect("the audit sink opens"),
    );
    let engine = Engine::start(Arc::clone(&settings), Hints::default())
        .await
        .expect("the engine starts");
    (Arc::new(engine), audit)
}

async fn rig<C>(
    engine: Arc<Engine>,
    audit: Arc<Sink>,
    principal: &str,
    handler: C,
    lifecycle: ClientLifecycleMode,
) -> Rig<C>
where
    C: rmcp::service::Service<RoleClient>,
{
    let audit_directory = audit
        .path()
        .and_then(|path| path.parent().map(std::path::Path::to_path_buf))
        .unwrap();
    let server = Arc::new(
        Server::new(
            Arc::clone(&engine),
            audit,
            Transport::Stdio,
            Principal::local(Some(principal)),
        )
        .await
        .expect("the server builds"),
    );
    let (client, server_task) = support::connect_stdio(server, handler, lifecycle).await;
    Rig {
        engine,
        client,
        server_task,
        audit_directory,
    }
}

impl<C: rmcp::service::Service<RoleClient>> Rig<C> {
    async fn call(&self, tool: &str, arguments: Value) -> CallToolResult {
        let argument_map = arguments.as_object().cloned().unwrap_or_default();
        self.client
            .call_tool(CallToolRequestParams::new(tool.to_owned()).with_arguments(argument_map))
            .await
            .expect("the call returns a result")
    }

    async fn finish(self) {
        drop(self.client);
        self.server_task
            .await
            .unwrap()
            .expect("the server stops cleanly");
        drop(self.engine);
    }
}

fn structured(call_result: &CallToolResult) -> Value {
    call_result
        .structured_content
        .clone()
        .unwrap_or(Value::Null)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_typed_write_tools_insert_update_delete_merge_and_copy() {
    let Some(scratch) = support::scratch().await else {
        return;
    };
    seed_schema(&scratch).await;
    let (engine, audit) = engine_and_audit(&scratch, Mode::ReadWrite).await;
    let rig = rig(engine, audit, "writer", (), ClientLifecycleMode::Initialize).await;

    let inserted = rig
        .call(
            "pg_insert",
            json!({"table": "items", "rows": [{"id": 4, "name": "four", "tags": ["a", "b"]}, {"id": 5, "name": "five", "qty": 5}], "returning": ["id", "qty"]}),
        )
        .await;
    assert_ne!(inserted.is_error, Some(true), "{inserted:?}");
    let body = structured(&inserted);
    assert_eq!(body["rows_affected"], 2);
    assert_eq!(body["rows"][0][0], "4");
    assert_eq!(body["rows"][0][1], Value::Null);
    assert_eq!(body["rows"][1][1], "5");

    let dry = rig
        .call(
            "pg_insert",
            json!({"table": "items", "rows": [{"id": 9, "name": "nine"}], "dry_run": true}),
        )
        .await;
    let body = structured(&dry);
    assert_eq!(body["dry_run"], true);
    assert!(
        body["sql"]
            .as_str()
            .unwrap()
            .starts_with("INSERT INTO \"app\".\"items\"")
    );

    let upsert = rig
        .call(
            "pg_insert",
            json!({"table": "items", "rows": [{"id": 4, "name": "four again", "qty": 44}], "on_conflict": "update", "conflict_columns": ["id"], "returning": ["*"]}),
        )
        .await;
    assert_ne!(upsert.is_error, Some(true), "{upsert:?}");
    assert_eq!(structured(&upsert)["rows"][0][1], "four again");

    let updated = rig
        .call(
            "pg_update",
            json!({"table": "items", "set": {"qty": 10}, "filter": "id <= 2", "returning": ["id", "qty"]}),
        )
        .await;
    assert_ne!(updated.is_error, Some(true), "{updated:?}");
    assert_eq!(structured(&updated)["rows_affected"], 2);

    let deleted = rig
        .call(
            "pg_delete",
            json!({"table": "items", "filter": "id = 5", "returning": ["name"]}),
        )
        .await;
    assert_eq!(structured(&deleted)["rows"][0][0], "five");

    let major = scratch.major().await;
    if major >= 15 {
        let returning = if major >= 17 {
            json!(["id"])
        } else {
            json!([])
        };
        let merged = rig
            .call(
                "pg_merge",
                json!({"table": "items", "rows": [{"id": 3, "name": "three merged", "qty": 33}, {"id": 6, "name": "six", "qty": 6}], "match_on": ["id"], "returning": returning}),
            )
            .await;
        assert_ne!(merged.is_error, Some(true), "{merged:?}");
        assert_eq!(structured(&merged)["rows_affected"], 2);

        let partial = rig
            .call(
                "pg_merge",
                json!({"table": "items", "rows": [{"id": 3, "qty": 34}, {"id": 6, "name": "six renamed"}], "match_on": ["id"]}),
            )
            .await;
        assert_ne!(partial.is_error, Some(true), "{partial:?}");
        let kept = rig
            .call(
                "pg_run_query",
                json!({"sql": "SELECT name, qty FROM items WHERE id IN (3, 6) ORDER BY id"}),
            )
            .await;
        let kept = structured(&kept);
        assert_eq!(kept["rows"][0][0], "three merged");
        assert_eq!(kept["rows"][0][1], 34);
        assert_eq!(kept["rows"][1][0], "six renamed");
        assert_eq!(kept["rows"][1][1], 6);
    }

    let uneven_upsert = rig
        .call(
            "pg_insert",
            json!({"table": "items", "rows": [{"id": 3, "name": "x", "qty": 1}, {"id": 6, "qty": 2}], "on_conflict": "update", "conflict_columns": ["id"]}),
        )
        .await;
    assert_eq!(structured(&uneven_upsert)["code"], "argument.invalid");

    let raw = rig
        .call(
            "pg_run_write",
            json!({"sql": "INSERT INTO items (id, name) VALUES (7, 'seven') RETURNING id"}),
        )
        .await;
    assert_ne!(raw.is_error, Some(true), "{raw:?}");
    assert_eq!(structured(&raw)["rows"][0][0], "7");

    let read_refused = rig.call("pg_run_write", json!({"sql": "SELECT 1"})).await;
    assert_eq!(read_refused.is_error, Some(true));
    assert!(
        structured(&read_refused)["rule"]
            .as_str()
            .unwrap()
            .contains("pg_run_query")
    );

    let ddl_refused = rig
        .call(
            "pg_run_write",
            json!({"sql": "ALTER TABLE items ADD COLUMN x int"}),
        )
        .await;
    assert_eq!(structured(&ddl_refused)["code"], "statement.refused");

    let outside = rig
        .call(
            "pg_insert",
            json!({"table": "other.secrets", "rows": [{"id": 1}]}),
        )
        .await;
    assert_eq!(structured(&outside)["code"], "statement.refused");

    let injected = rig
        .call(
            "pg_delete",
            json!({"table": "items", "filter": "id = 1); DROP TABLE items; --"}),
        )
        .await;
    assert_eq!(injected.is_error, Some(true), "{injected:?}");

    let loaded = rig
        .call(
            "pg_copy",
            json!({"direction": "in", "table": "items", "columns": ["id", "name", "qty"], "format": "csv", "header": true, "data": "id,name,qty\n20,twenty,20\n21,twenty one,21\n"}),
        )
        .await;
    assert_ne!(loaded.is_error, Some(true), "{loaded:?}");
    assert_eq!(structured(&loaded)["rows_loaded"], 2);

    let dumped = rig
        .call(
            "pg_copy",
            json!({"direction": "out", "query": "SELECT id, name FROM items WHERE id >= 20 ORDER BY id", "format": "csv", "header": true}),
        )
        .await;
    assert_ne!(dumped.is_error, Some(true), "{dumped:?}");
    let text = structured(&dumped)["data"].as_str().unwrap().to_owned();
    assert!(
        text.starts_with("id,name\n20,twenty\n21,twenty one\n"),
        "{text}"
    );

    let binary = rig
        .call(
            "pg_copy",
            json!({"direction": "out", "table": "items", "format": "binary"}),
        )
        .await;
    assert_eq!(structured(&binary)["code"], "argument.invalid");

    let row_count = rig
        .call("pg_run_query", json!({"sql": "SELECT count(*) FROM items"}))
        .await;
    let expected_rows = if major >= 15 { 8 } else { 7 };
    assert_eq!(structured(&row_count)["rows"][0][0], expected_rows);
    rig.finish().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn destructive_statements_need_confirm_without_elicitation_and_are_prompted_with_it() {
    let Some(scratch) = support::scratch().await else {
        return;
    };
    seed_schema(&scratch).await;
    let (engine, audit) = engine_and_audit(&scratch, Mode::ReadWrite).await;
    let older = rig(
        Arc::clone(&engine),
        Arc::clone(&audit),
        "writer",
        (),
        ClientLifecycleMode::Initialize,
    )
    .await;
    let refused = older.call("pg_delete", json!({"table": "items"})).await;
    assert_eq!(refused.is_error, Some(true));
    let body = structured(&refused);
    assert_eq!(body["code"], "confirmation.required");
    assert!(body["remedy"].as_str().unwrap().contains("confirm"));
    let raw = older
        .call(
            "pg_run_write",
            json!({"sql": "UPDATE items SET qty = 0 WHERE true"}),
        )
        .await;
    assert_eq!(structured(&raw)["code"], "confirmation.required");
    let confirmed = older
        .call(
            "pg_update",
            json!({"table": "items", "set": {"qty": 0}, "confirm": true}),
        )
        .await;
    assert_ne!(confirmed.is_error, Some(true), "{confirmed:?}");
    assert_eq!(structured(&confirmed)["rows_affected"], 3);
    older.finish().await;

    let declining = rig(
        Arc::clone(&engine),
        Arc::clone(&audit),
        "writer",
        ConfirmingClient {
            should_proceed: false,
        },
        ClientLifecycleMode::Discover {
            preferred_versions: vec![ProtocolVersion::V_2026_07_28],
        },
    )
    .await;
    let declined = declining.call("pg_delete", json!({"table": "items"})).await;
    assert_eq!(declined.is_error, Some(true), "{declined:?}");
    assert_eq!(structured(&declined)["code"], "confirmation.declined");
    declining.finish().await;

    let accepting = rig(
        Arc::clone(&engine),
        Arc::clone(&audit),
        "writer",
        ConfirmingClient {
            should_proceed: true,
        },
        ClientLifecycleMode::Discover {
            preferred_versions: vec![ProtocolVersion::V_2026_07_28],
        },
    )
    .await;
    let accepted = accepting.call("pg_delete", json!({"table": "items"})).await;
    assert_ne!(accepted.is_error, Some(true), "{accepted:?}");
    assert_eq!(structured(&accepted)["rows_affected"], 3);
    let audit_directory = accepting.audit_directory.clone();
    accepting.finish().await;

    let audit_file = std::fs::read_dir(&audit_directory)
        .unwrap()
        .flatten()
        .map(|directory_entry| directory_entry.path())
        .find(|path| {
            path.extension()
                .is_some_and(|extension| extension == "jsonl")
        })
        .unwrap();
    let log_text = std::fs::read_to_string(audit_file).unwrap();
    assert!(
        log_text.contains("\"decision\":\"confirmed_argument\""),
        "{log_text}"
    );
    assert!(
        log_text.contains("\"decision\":\"confirmed_elicitation\""),
        "{log_text}"
    );
    assert!(log_text.contains("\"decision\":\"refused\""), "{log_text}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn transaction_handles_commit_roll_back_and_refuse_other_principals() {
    let Some(scratch) = support::scratch().await else {
        return;
    };
    seed_schema(&scratch).await;
    let (engine, audit) = engine_and_audit(&scratch, Mode::ReadWrite).await;
    let alice = rig(
        Arc::clone(&engine),
        Arc::clone(&audit),
        "alice",
        (),
        ClientLifecycleMode::Initialize,
    )
    .await;
    let begun = alice
        .call("pg_transaction", json!({"operation": "begin"}))
        .await;
    assert_ne!(begun.is_error, Some(true), "{begun:?}");
    let handle = structured(&begun)["handle"]["id"]
        .as_str()
        .unwrap()
        .to_owned();

    let inside = alice
        .call(
            "pg_insert",
            json!({"table": "items", "rows": [{"id": 50, "name": "fifty"}], "transaction": handle}),
        )
        .await;
    assert_ne!(inside.is_error, Some(true), "{inside:?}");

    let invisible = alice
        .call(
            "pg_run_query",
            json!({"sql": "SELECT count(*) FROM items WHERE id = 50"}),
        )
        .await;
    assert_eq!(structured(&invisible)["rows"][0][0], 0);

    let without_handle = alice
        .call(
            "pg_insert",
            json!({"table": "items", "rows": [{"id": 51, "name": "fifty one"}]}),
        )
        .await;
    assert_eq!(structured(&without_handle)["code"], "handle.state");

    let saved = alice
        .call(
            "pg_transaction",
            json!({"operation": "savepoint", "handle": handle, "savepoint": "before_more"}),
        )
        .await;
    assert_eq!(structured(&saved)["handle"]["savepoints"][0], "before_more");
    alice
        .call(
            "pg_insert",
            json!({"table": "items", "rows": [{"id": 52, "name": "fifty two"}], "transaction": handle}),
        )
        .await;
    let back = alice
        .call(
            "pg_transaction",
            json!({"operation": "rollback_to", "handle": handle, "savepoint": "before_more"}),
        )
        .await;
    assert_ne!(back.is_error, Some(true), "{back:?}");

    let bob = rig(
        Arc::clone(&engine),
        Arc::clone(&audit),
        "bob",
        (),
        ClientLifecycleMode::Initialize,
    )
    .await;
    let stolen = bob
        .call(
            "pg_transaction",
            json!({"operation": "commit", "handle": handle}),
        )
        .await;
    assert_eq!(structured(&stolen)["code"], "handle.state");
    assert!(
        structured(&stolen)["message"]
            .as_str()
            .unwrap()
            .contains("another principal")
    );

    let committed = alice
        .call(
            "pg_transaction",
            json!({"operation": "commit", "handle": handle}),
        )
        .await;
    assert_eq!(structured(&committed)["handle"]["state"], "committed");
    let visible = alice
        .call(
            "pg_run_query",
            json!({"sql": "SELECT id FROM items WHERE id >= 50 ORDER BY id"}),
        )
        .await;
    let body = structured(&visible);
    assert_eq!(body["row_count"], 1);
    assert_eq!(body["rows"][0][0], 50);

    let again = alice
        .call(
            "pg_transaction",
            json!({"operation": "commit", "handle": handle}),
        )
        .await;
    let body = structured(&again);
    assert_eq!(body["code"], "handle.state");
    assert!(body["message"].as_str().unwrap().contains("committed"));

    let status = alice
        .call(
            "pg_transaction",
            json!({"operation": "status", "handle": handle}),
        )
        .await;
    assert_eq!(structured(&status)["handle"]["state"], "committed");

    let second = alice
        .call("pg_transaction", json!({"operation": "begin"}))
        .await;
    let second_handle = structured(&second)["handle"]["id"]
        .as_str()
        .unwrap()
        .to_owned();
    alice
        .call(
            "pg_delete",
            json!({"table": "items", "filter": "id = 50", "transaction": second_handle}),
        )
        .await;
    let rolled = alice
        .call(
            "pg_transaction",
            json!({"operation": "rollback", "handle": second_handle}),
        )
        .await;
    assert_eq!(structured(&rolled)["handle"]["state"], "rolled_back");
    let still_there = alice
        .call(
            "pg_run_query",
            json!({"sql": "SELECT count(*) FROM items WHERE id = 50"}),
        )
        .await;
    assert_eq!(structured(&still_there)["rows"][0][0], 1);
    alice.finish().await;
    bob.finish().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn write_only_mode_refuses_reads_and_runs_writes() {
    let Some(scratch) = support::scratch().await else {
        return;
    };
    seed_schema(&scratch).await;
    let (engine, audit) = engine_and_audit(&scratch, Mode::WriteOnly).await;
    let rig = rig(engine, audit, "writer", (), ClientLifecycleMode::Initialize).await;
    let refused = rig
        .call("pg_run_write", json!({"sql": "SELECT * FROM items"}))
        .await;
    assert_eq!(structured(&refused)["code"], "statement.refused");
    let inserted = rig
        .call(
            "pg_run_write",
            json!({"sql": "INSERT INTO items (id, name) VALUES (30, 'thirty') RETURNING id"}),
        )
        .await;
    assert_ne!(inserted.is_error, Some(true), "{inserted:?}");
    assert_eq!(structured(&inserted)["rows"][0][0], "30");
    let missing = rig
        .client
        .call_tool(CallToolRequestParams::new("pg_run_query"))
        .await;
    assert!(missing.is_err());
    rig.finish().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn masking_follows_the_value_through_returning_a_copy_and_a_write() {
    let Some(scratch) = support::scratch().await else {
        return;
    };
    seed_schema(&scratch).await;
    let client = scratch.client().await;
    client
        .batch_execute(
            "CREATE TABLE app.parent (id int, name text, shout text GENERATED ALWAYS AS (upper(name)) STORED); \
             CREATE TABLE app.child () INHERITS (app.parent); \
             INSERT INTO app.parent (id, name) VALUES (1, 'needle-parent'), (2, NULL); \
             INSERT INTO app.child (id, name) VALUES (3, 'needle-child'); \
             UPDATE app.items SET name = 'needle-' || id",
        )
        .await
        .unwrap();
    let (engine, audit) = engine_and_audit(&scratch, Mode::ReadWrite).await;
    let rig = rig(engine, audit, "writer", (), ClientLifecycleMode::Initialize).await;
    let rules = |columns: serde_json::Value| json!({"columns": columns, "confirm": true});
    let set = rig
        .call(
            "pg_masking_rules_set",
            rules(json!([{ "column": "name", "strategy": "last4" }])),
        )
        .await;
    assert_ne!(set.is_error, Some(true), "{set:?}");
    let run = async |tool: &str, arguments: serde_json::Value| {
        let reply = rig.call(tool, arguments.clone()).await;
        assert_ne!(reply.is_error, Some(true), "{tool} {arguments}: {reply:?}");
        assert!(
            !format!("{reply:?}").contains("needle"),
            "{tool} {arguments}: {reply:?}"
        );
        structured(&reply).clone()
    };
    let returned = run(
        "pg_update",
        json!({"table": "items", "set": {"qty": 9}, "filter": "name = 'needle-1'", "returning": ["name"]}),
    )
    .await;
    assert_eq!(returned["rows"][0][0], "***le-1");
    let computed = run(
        "pg_run_write",
        json!({"sql": "UPDATE items SET qty = 8 WHERE id = 1 RETURNING substr(name, 2) AS part"}),
    )
    .await;
    assert_eq!(computed["rows"][0][0], "***");
    let copied = run(
        "pg_run_write",
        json!({"sql": "INSERT INTO items (id, name, qty) SELECT id + 100, name, length(name) FROM items RETURNING *"}),
    )
    .await;
    assert_eq!(copied["rows_affected"], 3, "{copied}");
    assert!(
        copied["notes"].to_string().contains("`qty` of `items`"),
        "{copied}"
    );
    let table = run(
        "pg_copy",
        json!({"direction": "out", "table": "items", "columns": ["id", "name"], "format": "csv", "header": true}),
    )
    .await;
    let copied_text = table["data"].as_str().unwrap();
    assert!(
        copied_text.starts_with("id,name\n") && copied_text.contains("\n1,***le-1\n"),
        "{copied_text}"
    );
    let query = run(
        "pg_copy",
        json!({"direction": "out", "query": "SELECT upper(name) AS a, name || '!' AS b, qty FROM items WHERE id = 2 ORDER BY name"}),
    )
    .await;
    assert_eq!(query["data"], "***LE-2\t***\t2\n", "{query}");
    assert_eq!(query["notes"].as_array().unwrap().len(), 2, "{query}");
    let inherited = run("pg_copy", json!({"direction": "out", "table": "parent"})).await;
    assert_eq!(inherited["data"], "1\t***rent\n2\t\\N\n", "{inherited}");
    let plain = run(
        "pg_copy",
        json!({"direction": "out", "table": "items", "columns": ["id", "qty"], "format": "csv"}),
    )
    .await;
    assert!(plain.get("notes").is_none(), "{plain}");
    let cleared = rig
        .call(
            "pg_masking_rules_set",
            json!({"columns": [], "replaces": [{ "column": "name", "strategy": "last4" }], "confirm": true}),
        )
        .await;
    assert_ne!(cleared.is_error, Some(true), "{cleared:?}");
    rig.finish().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_unparsed_statement_is_reported_by_a_dry_run_and_never_runs_in_any_mode() {
    let Some(scratch) = support::scratch().await else {
        return;
    };
    seed_schema(&scratch).await;
    let sql = "UPDATE items SET qty = qty + 10 WHERE id = 1 RETURNING WITH (OLD AS o, NEW AS n) o.qty, n.qty,";
    let (engine, audit) = engine_and_audit(&scratch, Mode::ReadWrite).await;
    let read_write = rig(engine, audit, "writer", (), ClientLifecycleMode::Initialize).await;
    let dry = read_write
        .call("pg_run_write", json!({"sql": sql, "dry_run": true}))
        .await;
    assert_ne!(dry.is_error, Some(true), "{dry:?}");
    assert_eq!(structured(&dry)["kind"], "unparsed");
    assert_eq!(structured(&dry)["class"], "unknown");
    let unconfirmed = read_write.call("pg_run_write", json!({"sql": sql})).await;
    assert_eq!(structured(&unconfirmed)["code"], "statement.unparsable");
    let confirmed = read_write
        .call("pg_run_write", json!({"sql": sql, "confirm": true}))
        .await;
    assert_eq!(confirmed.is_error, Some(true), "{confirmed:?}");
    assert_eq!(structured(&confirmed)["code"], "statement.unparsable");
    let chained = read_write
        .call(
            "pg_run_write",
            json!({"sql": format!("{sql}; DROP TABLE items"), "confirm": true}),
        )
        .await;
    assert_eq!(chained.is_error, Some(true), "{chained:?}");
    let untouched = read_write
        .call(
            "pg_run_query",
            json!({"sql": "SELECT count(*), sum(qty) FROM items"}),
        )
        .await;
    assert_eq!(structured(&untouched)["rows"][0][0], 3);
    assert_eq!(structured(&untouched)["rows"][0][1], 6);
    let audit_directory = read_write.audit_directory.clone();
    read_write.finish().await;
    let audit_file = std::fs::read_dir(&audit_directory)
        .unwrap()
        .flatten()
        .map(|directory_entry| directory_entry.path())
        .find(|path| {
            path.extension()
                .is_some_and(|extension| extension == "jsonl")
        })
        .unwrap();
    let log_text = std::fs::read_to_string(audit_file).unwrap();
    assert!(
        log_text.contains("\"operation\":\"unparsed\""),
        "{log_text}"
    );
    assert!(log_text.contains("\"decision\":\"refused\""), "{log_text}");
    assert!(
        !log_text.contains("\"decision\":\"unparsed\""),
        "{log_text}"
    );

    let (engine, audit) = engine_and_audit(&scratch, Mode::WriteOnly).await;
    let write_only = rig(engine, audit, "writer", (), ClientLifecycleMode::Initialize).await;
    let refused = write_only
        .call("pg_run_write", json!({"sql": sql, "confirm": true}))
        .await;
    assert_eq!(structured(&refused)["code"], "statement.unparsable");
    write_only.finish().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_write_builder_cannot_reach_outside_its_schema_through_a_filter_subquery() {
    let Some(scratch) = support::scratch().await else {
        return;
    };
    seed_schema(&scratch).await;
    let (engine, audit) = engine_and_audit(&scratch, Mode::ReadWrite).await;
    let rig = rig(engine, audit, "writer", (), ClientLifecycleMode::Initialize).await;
    let escape = rig
        .call(
            "pg_delete",
            json!({
                "table": "items",
                "filter": "id IN (SELECT id FROM other.secrets)",
                "confirm": true
            }),
        )
        .await;
    assert_eq!(escape.is_error, Some(true), "{escape:?}");
    assert_eq!(structured(&escape)["code"], "statement.refused");
    rig.finish().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_unparsed_statement_cannot_smuggle_ddl_through_the_write_tool() {
    let Some(scratch) = support::scratch().await else {
        return;
    };
    seed_schema(&scratch).await;
    let sql =
        "CREATE TABLE app.smuggled (id int, doubled int GENERATED ALWAYS AS (id * 2) VIRTUAL,)";
    let (engine, audit) = engine_and_audit(&scratch, Mode::ReadWrite).await;
    let rig = rig(engine, audit, "writer", (), ClientLifecycleMode::Initialize).await;
    let dry = rig
        .call("pg_run_write", json!({"sql": sql, "dry_run": true}))
        .await;
    assert_ne!(dry.is_error, Some(true), "{dry:?}");
    assert_eq!(structured(&dry)["kind"], "unparsed");
    assert_eq!(structured(&dry)["class"], "unknown");
    let refused = rig
        .call("pg_run_write", json!({"sql": sql, "confirm": true}))
        .await;
    assert_eq!(refused.is_error, Some(true), "{refused:?}");
    assert_eq!(structured(&refused)["code"], "statement.unparsable");
    let created = rig
        .call(
            "pg_run_query",
            json!({
                "sql": "SELECT count(*) FROM pg_catalog.pg_class WHERE relname = 'smuggled'"
            }),
        )
        .await;
    assert_eq!(structured(&created)["rows"][0][0], 0);
    rig.finish().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_do_body_from_free_form_sql_asks_first() {
    let Some(scratch) = support::scratch().await else {
        return;
    };
    seed_schema(&scratch).await;
    let (engine, audit) = engine_and_audit(&scratch, Mode::ReadWrite).await;
    let rig = rig(engine, audit, "writer", (), ClientLifecycleMode::Initialize).await;
    let unconfirmed = rig
        .call(
            "pg_run_write",
            json!({"sql": "DO $$ BEGIN DELETE FROM app.items; END $$"}),
        )
        .await;
    assert_eq!(unconfirmed.is_error, Some(true), "{unconfirmed:?}");
    assert_eq!(structured(&unconfirmed)["code"], "confirmation.required");
    rig.finish().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_write_cancelled_while_it_waits_never_runs() {
    let Some(scratch) = support::scratch().await else {
        return;
    };
    seed_schema(&scratch).await;
    let (engine, audit) = engine_and_audit(&scratch, Mode::ReadWrite).await;
    let rig = rig(engine, audit, "writer", (), ClientLifecycleMode::Initialize).await;
    let peer = rig.client.peer().clone();
    let blocker = scratch.client().await;
    blocker
        .batch_execute("BEGIN; LOCK TABLE app.items IN SHARE MODE")
        .await
        .unwrap();
    let queued = peer
        .send_cancellable_request(
            rmcp::model::ClientRequest::CallToolRequest(rmcp::model::CallToolRequest::new(
                CallToolRequestParams::new("pg_insert").with_arguments(
                    json!({"table": "items", "rows": [{"id": 9001, "name": "never"}]})
                        .as_object()
                        .cloned()
                        .unwrap(),
                ),
            )),
            rmcp::service::PeerRequestOptions::no_options(),
        )
        .await
        .unwrap();
    tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    queued
        .cancel(Some("the user gave up".to_owned()))
        .await
        .unwrap();
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    blocker.batch_execute("COMMIT").await.unwrap();
    let landed: i64 = scratch
        .client()
        .await
        .query_one("SELECT count(*) FROM app.items WHERE id = 9001", &[])
        .await
        .unwrap()
        .get(0);
    assert_eq!(landed, 0, "the cancelled insert still ran");
    let next = rig
        .call(
            "pg_insert",
            json!({"table": "items", "rows": [{"id": 9002, "name": "after"}]}),
        )
        .await;
    assert_ne!(next.is_error, Some(true), "{next:?}");
    rig.finish().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn json_cells_arrive_as_json_values_and_lossy_ones_stay_text() {
    let Some(scratch) = support::scratch().await else {
        return;
    };
    seed_schema(&scratch).await;
    let (engine, audit) = engine_and_audit(&scratch, Mode::ReadWrite).await;
    let rig = rig(engine, audit, "reader", (), ClientLifecycleMode::Initialize).await;
    let reply = rig
        .call(
            "pg_run_query",
            json!({"sql": "SELECT '{\"a\": [1, 2], \"b\": {\"c\": \"x\\\"y\"}}'::jsonb AS doc, json_build_object('k', 'v') AS built, '{\"price\": 12345678901234567.89}'::jsonb AS exact"}),
        )
        .await;
    assert_ne!(reply.is_error, Some(true), "{reply:?}");
    let body = reply.structured_content.unwrap();
    assert_eq!(body["columns"][0]["type"], "jsonb");
    assert_eq!(body["rows"][0][0], json!({"a": [1, 2], "b": {"c": "x\"y"}}));
    assert_eq!(body["rows"][0][1], json!({"k": "v"}));
    assert_eq!(
        body["rows"][0][2],
        json!("{\"price\": 12345678901234567.89}")
    );
    let serialized = serde_json::to_string(&body["rows"][0][0]).unwrap();
    assert!(!serialized.contains("\\\"a\\\""), "{serialized}");
    rig.finish().await;
}
