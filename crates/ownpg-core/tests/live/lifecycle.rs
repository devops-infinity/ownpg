use crate::support;

use std::path::Path;
use std::sync::Arc;

use ownpg_core::audit::{Sink, Transport};
use ownpg_core::config::{FlagLayer, Mode};
use ownpg_core::connect::ssh::Hints;
use ownpg_core::engine::Engine;
use ownpg_core::identity::{Principal, PrincipalKind};
use ownpg_core::server::{Answer, RoundTrip, Server};
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;

pub(crate) struct Rig {
    server: Arc<Server>,
    audit: Arc<Sink>,
}

#[derive(Default)]
pub(crate) struct Setup<'a> {
    pub flags: FlagLayer,
    pub environment: Vec<(&'a str, String)>,
    pub is_pooled: bool,
    pub may_wait_for_the_database: bool,
}

pub(crate) async fn plain(scratch: &support::Scratch) -> Rig {
    rig(scratch, Setup::default()).await
}

pub(crate) async fn rig(scratch: &support::Scratch, setup: Setup<'_>) -> Rig {
    let pairs: Vec<(&str, &str)> = setup
        .environment
        .iter()
        .map(|(name, value)| (*name, value.as_str()))
        .collect();
    let settings = Arc::new(scratch.settings_with(setup.flags, &pairs));
    let audit = Arc::new(Sink::open(&settings.audit, &settings.paths.data_dir, None).unwrap());
    let engine = if setup.may_wait_for_the_database {
        Engine::start_to_serve(settings, Hints::default(), setup.is_pooled).await
    } else if setup.is_pooled {
        Engine::start_pooled(settings, Hints::default()).await
    } else {
        Engine::start(settings, Hints::default()).await
    }
    .expect("the engine starts");
    let server = Server::new(
        Arc::new(engine),
        Arc::clone(&audit),
        Transport::Stdio,
        Principal::local(Some("tester")),
    )
    .await
    .expect("the server builds");
    Rig {
        server: Arc::new(server),
        audit,
    }
}

impl Rig {
    pub(crate) async fn as_caller(
        &self,
        principal: Principal,
        tool: &str,
        arguments: Value,
    ) -> (bool, Value) {
        self.with_cancel(principal, tool, arguments, CancellationToken::new())
            .await
    }

    pub(crate) async fn with_cancel(
        &self,
        principal: Principal,
        tool: &str,
        arguments: Value,
        cancel: CancellationToken,
    ) -> (bool, Value) {
        let round_trip = RoundTrip {
            request_state: None,
            input_responses: None,
            can_elicit: false,
            progress: None,
            older_peer: None,
            principal,
        };
        let answer = self
            .server
            .answer(
                tool,
                arguments.as_object().cloned().unwrap_or_default(),
                "test".to_owned(),
                cancel,
                round_trip,
            )
            .await
            .unwrap_or_else(|| panic!("{tool} is not loaded"));
        let call_result = match answer {
            Answer::Complete(call_result) => call_result,
            Answer::Failed(failure) => failure.into_call_result(),
            Answer::InputRequired(_) => panic!("{tool} asked a question"),
        };
        (
            call_result.is_error != Some(true),
            call_result.structured_content.unwrap_or_default(),
        )
    }

    pub(crate) async fn done(&self, tool: &str, arguments: Value) -> Value {
        let (is_done, answer) = self
            .as_caller(Principal::local(Some("tester")), tool, arguments.clone())
            .await;
        assert!(is_done, "{tool} {arguments}: {answer}");
        answer
    }

    pub(crate) async fn changed(&self, tool: &str, arguments: Value) -> Value {
        let answer = self.done(tool, arguments).await;
        assert_eq!(answer["check"]["has_passed"], true, "{answer}");
        self.assert_calls_fit(&answer);
        answer
    }

    fn assert_calls_fit(&self, answer: &Value) {
        let undo = answer["undo"]["call"]
            .as_object()
            .map(|_| &answer["undo"]["call"]);
        for call in answer["nextCalls"]
            .as_array()
            .into_iter()
            .flatten()
            .chain(undo)
        {
            let tool = call["tool"].as_str().unwrap();
            let route = self
                .server
                .route(tool)
                .unwrap_or_else(|| panic!("{tool} is not loaded: {answer}"));
            let schema = Value::Object((*route.tool.input_schema).clone());
            let given = call["arguments"].as_object().unwrap();
            for name in given.keys() {
                assert!(
                    schema["properties"][name].is_object(),
                    "{tool} has no {name}: {answer}"
                );
            }
            for name in schema["required"].as_array().into_iter().flatten() {
                assert!(
                    given.contains_key(name.as_str().unwrap()),
                    "{tool} lacks {name}: {answer}"
                );
            }
        }
    }

    pub(crate) async fn failed(&self, tool: &str, arguments: Value) -> Value {
        let (is_done, answer) = self
            .as_caller(Principal::local(Some("tester")), tool, arguments.clone())
            .await;
        assert!(!is_done, "{tool} {arguments}: {answer}");
        answer
    }

    pub(crate) async fn cancelled_after(
        &self,
        tool: &str,
        arguments: Value,
        delay: std::time::Duration,
    ) -> Value {
        self.cancelled_when(tool, arguments, tokio::time::sleep(delay))
            .await
    }

    pub(crate) async fn cancelled_when(
        &self,
        tool: &str,
        arguments: Value,
        moment: impl Future<Output = ()>,
    ) -> Value {
        let cancel = CancellationToken::new();
        let call = self.with_cancel(
            Principal::local(Some("tester")),
            tool,
            arguments,
            cancel.clone(),
        );
        let stop = async {
            moment.await;
            cancel.cancel();
        };
        let ((is_done, answer), ()) = tokio::join!(call, stop);
        assert!(!is_done, "{tool} was cancelled: {answer}");
        answer
    }

    pub(crate) async fn undo(&self, answer: &Value) -> Value {
        let call = &answer["undo"]["call"];
        let mut arguments = call["arguments"].clone();
        let takes_confirm = !matches!(
            call["tool"].as_str(),
            Some("pg_configure" | "pg_comment" | "pg_transaction")
        );
        if takes_confirm {
            arguments["confirm"] = json!(true);
        }
        self.changed(call["tool"].as_str().expect("a typed undo call"), arguments)
            .await
    }

    pub(crate) const fn server(&self) -> &Arc<Server> {
        &self.server
    }

    pub(crate) fn engine(&self) -> &Arc<Engine> {
        self.server.engine()
    }

    pub(crate) fn tools(&self) -> Vec<&'static str> {
        self.server
            .routes()
            .iter()
            .map(|route| route.spec.name)
            .collect()
    }

    pub(crate) async fn finish(self) {
        self.server.shutdown().await;
    }

    pub(crate) fn audit_lines(&self) -> Vec<Value> {
        self.audit.flush().unwrap();
        let path = self.audit.path().unwrap();
        std::fs::read_to_string(path)
            .unwrap()
            .lines()
            .filter_map(|line| serde_json::from_str(line).ok())
            .collect()
    }
}

pub(crate) fn caller(name: &str, scopes: &[&str]) -> Principal {
    Principal::from_token(
        name.to_owned(),
        PrincipalKind::Bearer,
        scopes.iter().map(|scope| (*scope).to_owned()).collect(),
    )
}

async fn is_superuser(scratch: &support::Scratch) -> bool {
    has_attribute(scratch, "rolsuper").await
}

async fn has_attribute(scratch: &support::Scratch, column: &str) -> bool {
    scratch
        .client()
        .await
        .query_one(
            &format!(
                "SELECT {column} OR rolsuper FROM pg_catalog.pg_roles WHERE rolname = current_user"
            ),
            &[],
        )
        .await
        .unwrap()
        .get(0)
}

const CHANGING_TOOLS: [&str; 7] = [
    "pg_database",
    "pg_schema",
    "pg_configure",
    "pg_migration_create",
    "pg_migration_apply",
    "pg_migration_undo",
    "pg_run_write",
];

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_plain_start_loads_every_tool_and_read_only_loads_none_that_changes_the_database() {
    let Some(scratch) = support::scratch().await else {
        return;
    };
    let open = plain(&scratch).await;
    let tool_names: Vec<&str> = ownpg_core::tool_specs::TOOLS
        .iter()
        .map(|spec| spec.name)
        .collect();
    assert_eq!(open.tools(), tool_names);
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
    let loaded = reading.tools();
    for name in CHANGING_TOOLS {
        assert!(!loaded.contains(&name), "{name}");
    }
    for name in [
        "pg_run_query",
        "pg_activity",
        "pg_dump",
        "pg_migration_status",
    ] {
        assert!(loaded.contains(&name), "{name}");
    }
    let refused = reading
        .failed("pg_run_query", json!({"sql": "CREATE DATABASE x"}))
        .await;
    assert_eq!(refused["code"], "statement.refused");
    reading.finish().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_database_lives_its_whole_life_with_a_check_and_a_way_back() {
    let Some(scratch) = support::scratch().await else {
        return;
    };
    let rig = plain(&scratch).await;
    let name = scratch.other_database("life");
    let moved = scratch.other_database("moved");
    let copied = scratch.other_database("copied");

    let dry = rig
        .done(
            "pg_database",
            json!({"operation": "create", "name": name, "dry_run": true}),
        )
        .await;
    assert_eq!(dry["dry_run"], true);
    let created = rig
        .changed(
            "pg_database",
            json!({"operation": "create", "name": name, "connection_limit": "20", "locale": "C", "encoding": "UTF8"}),
        )
        .await;
    assert_eq!(created["undo"]["call"]["arguments"]["operation"], "drop");
    assert!(
        created["nextCalls"].as_array().unwrap().len() >= 2,
        "{created}"
    );
    let listed = rig.done("pg_database", json!({"operation": "list"})).await;
    let row = listed["databases"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["name"] == name.as_str())
        .unwrap()
        .clone();
    assert_eq!(row["connection_limit"], 20);
    assert_eq!(row["locale"], "C");

    rig.changed(
        "pg_schema",
        json!({"operation": "create", "name": "shop", "database": name}),
    )
    .await;
    rig.done(
        "pg_table",
        json!({"operation": "create", "name": "items", "database": name, "schema": "shop",
               "columns": [{"name": "id", "data_type": "int"}, {"name": "email", "data_type": "text"}]}),
    )
    .await;
    rig.done(
        "pg_insert",
        json!({"table": "items", "database": name, "schema": "shop", "rows": [{"id": 1, "email": "ann@example.com"}]}),
    )
    .await;

    let altered = rig
        .changed(
            "pg_database",
            json!({"operation": "alter", "name": name, "connection_limit": "7", "is_template": "on"}),
        )
        .await;
    assert_eq!(altered["details"]["before"]["connection_limit"], 20);
    assert_eq!(altered["details"]["after"]["connection_limit"], 7);
    let back = rig.undo(&altered).await;
    assert_eq!(back["details"]["after"]["connection_limit"], 20);
    assert_eq!(back["details"]["after"]["is_template"], false);

    let copy = rig
        .changed(
            "pg_database",
            json!({"operation": "copy", "name": name, "new_name": copied}),
        )
        .await;
    assert_eq!(copy["undo"]["call"]["arguments"]["name"], copied.as_str());
    let rows = rig
        .done(
            "pg_run_query",
            json!({"sql": "SELECT id FROM items", "database": copied, "schema": "shop"}),
        )
        .await;
    assert_eq!(rows["rows"][0][0], 1);

    let renamed = rig
        .changed(
            "pg_database",
            json!({"operation": "rename", "name": name, "new_name": moved}),
        )
        .await;
    rig.undo(&renamed).await;

    let unasked = rig
        .failed("pg_database", json!({"operation": "drop", "name": name}))
        .await;
    assert_eq!(unasked["code"], "confirmation.required");
    let guest = scratch.client_of(&name).await;
    let busy = rig
        .failed(
            "pg_database",
            json!({"operation": "drop", "name": name, "confirm": true}),
        )
        .await;
    assert_eq!(busy["code"], "object.busy", "{busy}");
    let calls = busy["nextCalls"].as_array().unwrap();
    assert_eq!(calls[0]["tool"], "pg_backend");
    assert_eq!(calls.last().unwrap()["arguments"]["force"], true);
    let dropped = rig
        .changed(
            "pg_database",
            json!({"operation": "drop", "name": name, "force": true, "confirm": true}),
        )
        .await;
    assert!(dropped["undo"]["call"].is_null());
    drop(guest);
    rig.changed(
        "pg_database",
        json!({"operation": "drop", "name": copied, "confirm": true}),
    )
    .await;

    let served = rig
        .failed(
            "pg_database",
            json!({"operation": "drop", "name": scratch.database, "confirm": true}),
        )
        .await;
    assert!(
        served["rule"]
            .as_str()
            .unwrap()
            .contains("--database postgres"),
        "{served}"
    );
    let absent = rig
        .failed(
            "pg_run_query",
            json!({"sql": "SELECT 1", "database": "ownpg_test_never_there"}),
        )
        .await;
    assert_eq!(absent["code"], "argument.invalid", "{absent}");
    rig.finish().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_served_database_can_be_copied_and_stays_usable() {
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
        let copied = scratch.other_database(if is_pooled { "pooled" } else { "single" });
        rig.done("pg_run_query", json!({"sql": "SELECT 1"})).await;
        rig.changed(
            "pg_database",
            json!({"operation": "copy", "name": scratch.database, "new_name": copied}),
        )
        .await;
        rig.done("pg_run_query", json!({"sql": "SELECT 1"})).await;
        rig.done(
            "pg_run_query",
            json!({"sql": "SELECT 1", "database": copied}),
        )
        .await;
        rig.changed(
            "pg_database",
            json!({"operation": "drop", "name": copied, "confirm": true}),
        )
        .await;
        rig.finish().await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn handles_cursors_masking_audit_and_the_approvals_rule_hold_in_another_database() {
    let Some(scratch) = support::scratch().await else {
        return;
    };
    let name = scratch.other_database("reach");
    for is_pooled in [false, true] {
        let rig = rig(
            &scratch,
            Setup {
                is_pooled,
                ..Setup::default()
            },
        )
        .await;
        rig.changed("pg_database", json!({"operation": "create", "name": name}))
            .await;
        rig.changed(
            "pg_schema",
            json!({"operation": "create", "name": "App Data", "database": name}),
        )
        .await;
        let place = |mut arguments: Value| {
            arguments["database"] = json!(name);
            arguments["schema"] = json!("App Data");
            arguments
        };
        rig.done(
            "pg_table",
            place(json!({"operation": "create", "name": "users", "columns": [
                {"name": "id", "data_type": "int"}, {"name": "email", "data_type": "text"}]})),
        )
        .await;

        let begun = rig
            .done(
                "pg_transaction",
                json!({"operation": "begin", "database": name}),
            )
            .await;
        let handle = begun["handle"]["id"].as_str().unwrap().to_owned();
        rig.done(
            "pg_run_write",
            json!({"sql": "INSERT INTO users SELECT g, 'u' || g || '@example.com' FROM generate_series(1, 150) g",
                   "schema": "App Data", "transaction": handle}),
        )
        .await;
        let elsewhere = rig
            .failed(
                "pg_run_write",
                json!({"sql": "SELECT 1", "database": scratch.database, "transaction": handle}),
            )
            .await;
        assert!(
            elsewhere["message"].as_str().unwrap().contains(&name),
            "{elsewhere}"
        );
        rig.done(
            "pg_transaction",
            json!({"operation": "commit", "handle": handle}),
        )
        .await;

        rig.done(
            "pg_masking_rules_set",
            json!({"columns": [{"column": "email", "strategy": "redact"}], "confirm": true}),
        )
        .await;
        let first = rig
            .done(
                "pg_run_query",
                place(json!({"sql": "SELECT id, email AS contact FROM users ORDER BY id"})),
            )
            .await;
        assert_eq!(first["rows"][0][1], "***", "{first}");
        let second = rig
            .done("pg_run_query", json!({"cursor": first["cursor"]}))
            .await;
        assert_eq!(second["rows"][0][0], 101);
        assert_eq!(second["rows"][0][1], "***", "{second}");
        rig.done(
            "pg_masking_rules_set",
            json!({"columns": [], "replaces": [{"column": "email", "strategy": "redact"}], "confirm": true}),
        )
        .await;

        let guarded = rig
            .failed(
                "pg_table",
                place(
                    json!({"operation": "create", "name": "ownpg_approvals", "columns": [
                    {"name": "id", "data_type": "text"}]}),
                ),
            )
            .await;
        assert_eq!(guarded["code"], "statement.refused", "{guarded}");
        let hidden = rig
            .failed(
                "pg_run_write",
                place(json!({"sql": "DO $$ BEGIN UPDATE ownpg_approvals SET state = 'approved'; END $$", "confirm": true})),
            )
            .await;
        assert!(
            hidden["rule"].as_str().unwrap().contains("pg_approval"),
            "{hidden}"
        );

        let nowhere = rig
            .failed(
                "pg_run_query",
                json!({"sql": "SELECT 1", "database": name, "schema": "nowhere"}),
            )
            .await;
        assert_eq!(nowhere["code"], "argument.invalid", "{nowhere}");
        let default = rig
            .done(
                "pg_run_query",
                json!({"sql": "SELECT current_schema(), current_database()"}),
            )
            .await;
        assert_eq!(default["rows"][0][0], "public");
        assert_eq!(default["rows"][0][1], scratch.database.as_str());
        rig.changed(
            "pg_database",
            json!({"operation": "drop", "name": name, "confirm": true}),
        )
        .await;
        let server = Arc::clone(&rig.server);
        server.shutdown().await;
        let lines = rig.audit_lines();
        let insert = lines
            .iter()
            .find(|line| line["tool"] == "pg_run_write")
            .unwrap();
        assert_eq!(insert["database"], name.as_str(), "{insert}");
        assert_eq!(insert["schema"], "App Data", "{insert}");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn every_schema_is_open_until_the_operator_names_one() {
    let Some(scratch) = support::scratch().await else {
        return;
    };
    scratch
        .client()
        .await
        .batch_execute(
            "CREATE SCHEMA app; CREATE SCHEMA other; CREATE TABLE other.t (id int); CREATE TABLE app.t (id int); \
             INSERT INTO other.t VALUES (7); CREATE VIEW other.v AS SELECT * FROM app.t",
        )
        .await
        .unwrap();
    let open = plain(&scratch).await;
    let read = open
        .done("pg_run_query", json!({"sql": "SELECT id FROM other.t"}))
        .await;
    assert_eq!(read["rows"][0][0], 7);
    let cascade = open
        .done(
            "pg_table",
            json!({"operation": "drop", "name": "app.t", "cascade": true, "dry_run": true}),
        )
        .await;
    assert!(
        cascade["cascade_targets"].to_string().contains("other.v"),
        "{cascade}"
    );
    open.finish().await;

    let limited = rig(
        &scratch,
        Setup {
            flags: FlagLayer {
                schema: Some("app".to_owned()),
                ..FlagLayer::default()
            },
            ..Setup::default()
        },
    )
    .await;
    for (tool, arguments) in [
        ("pg_run_query", json!({"sql": "SELECT id FROM other.t"})),
        (
            "pg_run_query",
            json!({"sql": "SELECT 1", "schema": "other"}),
        ),
        (
            "pg_schema",
            json!({"operation": "drop", "name": "other", "cascade": true, "confirm": true}),
        ),
        ("pg_schema", json!({"operation": "create", "name": "third"})),
        (
            "pg_schema",
            json!({"operation": "rename", "name": "app", "new_name": "third"}),
        ),
    ] {
        let refused = limited.failed(tool, arguments.clone()).await;
        assert_eq!(
            refused["code"], "statement.refused",
            "{arguments}: {refused}"
        );
    }
    let wide = scratch.other_database("wide");
    limited
        .changed("pg_database", json!({"operation": "create", "name": wide}))
        .await;
    scratch
        .client_of(&wide)
        .await
        .batch_execute("CREATE SCHEMA other; CREATE TABLE other.t (id int)")
        .await
        .unwrap();
    let kept = limited
        .failed(
            "pg_database",
            json!({"operation": "drop", "name": wide, "confirm": true}),
        )
        .await;
    assert!(
        kept["rule"].as_str().unwrap().contains("also holds other"),
        "{kept}"
    );
    limited.finish().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_schema_is_created_renamed_handed_over_and_dropped() {
    let Some(scratch) = support::scratch().await else {
        return;
    };
    let rig = plain(&scratch).await;
    let created = rig
        .changed("pg_schema", json!({"operation": "create", "name": "one"}))
        .await;
    rig.undo(&created).await;
    rig.changed("pg_schema", json!({"operation": "create", "name": "one"}))
        .await;
    let renamed = rig
        .changed(
            "pg_schema",
            json!({"operation": "rename", "name": "one", "new_name": "two"}),
        )
        .await;
    rig.undo(&renamed).await;
    let listed = rig.done("pg_schema", json!({"operation": "list"})).await;
    assert!(listed.to_string().contains("\"one\""), "{listed}");

    let begun = rig
        .done("pg_transaction", json!({"operation": "begin"}))
        .await;
    let handle = begun["handle"]["id"].clone();
    let inside = rig
        .changed(
            "pg_schema",
            json!({"operation": "create", "name": "passing", "transaction": handle}),
        )
        .await;
    assert!(inside["notes"].to_string().contains("commit"), "{inside}");
    rig.done(
        "pg_table",
        json!({"operation": "create", "name": "t", "schema": "passing", "transaction": handle,
               "columns": [{"name": "id", "data_type": "int"}]}),
    )
    .await;
    rig.done(
        "pg_transaction",
        json!({"operation": "rollback", "handle": handle}),
    )
    .await;
    let gone = rig
        .failed(
            "pg_schema",
            json!({"operation": "drop", "name": "passing", "confirm": true}),
        )
        .await;
    assert_eq!(gone["code"], "argument.invalid");

    rig.done(
        "pg_table",
        json!({"operation": "create", "name": "t", "schema": "one",
               "columns": [{"name": "id", "data_type": "int"}]}),
    )
    .await;
    let full = rig
        .failed(
            "pg_schema",
            json!({"operation": "drop", "name": "one", "confirm": true}),
        )
        .await;
    assert_eq!(full["sqlstate"], "2BP01", "{full}");
    let dry = rig
        .done(
            "pg_schema",
            json!({"operation": "drop", "name": "one", "cascade": true, "dry_run": true}),
        )
        .await;
    assert!(
        dry["cascade_targets"].to_string().contains("one.t"),
        "{dry}"
    );
    rig.changed(
        "pg_schema",
        json!({"operation": "drop", "name": "one", "cascade": true, "confirm": true}),
    )
    .await;
    rig.finish().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_setting_goes_to_a_database_a_role_and_a_transaction_and_comes_back() {
    let Some(scratch) = support::scratch().await else {
        return;
    };
    let rig = plain(&scratch).await;
    let set = rig
        .changed(
            "pg_configure",
            json!({"operation": "set", "target": "database", "parameter": "work_mem", "parameter_value": "9MB"}),
        )
        .await;
    assert_eq!(set["details"]["old_value"], "not set");
    assert_eq!(set["details"]["new_value"], "9MB");
    assert_eq!(set["details"]["needs_restart"], false);
    let shown = rig
        .done("pg_run_query", json!({"sql": "SHOW work_mem"}))
        .await;
    assert_eq!(shown["rows"][0][0], "9MB", "{shown}");
    let again = rig
        .changed(
            "pg_configure",
            json!({"operation": "set", "target": "database", "name": scratch.database, "parameter": "work_mem", "parameter_value": "11MB"}),
        )
        .await;
    assert_eq!(again["details"]["old_value"], "9MB");
    let back = rig.undo(&again).await;
    assert_eq!(back["details"]["new_value"], "9MB");
    rig.changed(
        "pg_configure",
        json!({"operation": "set", "target": "database", "parameter": "search_path", "parameter_value": "app, public"}),
    )
    .await;

    let role = format!("{}_role", scratch.database);
    let for_role = json!({"operation": "set", "target": "role", "name": role, "in_database": scratch.database,
        "parameter": "lock_timeout", "parameter_value": "3s", "dry_run": true});
    let dry = rig.done("pg_configure", for_role).await;
    assert_eq!(
        dry["sql"],
        format!(
            "ALTER ROLE \"{role}\" IN DATABASE \"{}\" SET \"lock_timeout\" = '3s'",
            scratch.database
        )
    );
    let begun = rig
        .done("pg_transaction", json!({"operation": "begin"}))
        .await;
    let handle = begun["handle"]["id"].clone();
    let local = rig
        .changed(
            "pg_configure",
            json!({"operation": "set", "target": "transaction", "transaction": handle, "parameter": "work_mem", "parameter_value": "33MB"}),
        )
        .await;
    assert_eq!(local["details"]["old_value"], "9MB");
    rig.undo(&local).await;
    rig.done(
        "pg_run_write",
        json!({"sql": "SET LOCAL statement_timeout = '20s'", "transaction": handle}),
    )
    .await;
    let path = rig
        .failed(
            "pg_run_write",
            json!({"sql": "SET LOCAL search_path = other", "transaction": handle}),
        )
        .await;
    assert!(
        path["rule"].as_str().unwrap().contains("`schema`"),
        "{path}"
    );
    rig.done(
        "pg_transaction",
        json!({"operation": "commit", "handle": handle}),
    )
    .await;
    let without = rig
        .failed(
            "pg_run_write",
            json!({"sql": "SET LOCAL statement_timeout = '20s'"}),
        )
        .await;
    assert!(
        without["rule"].as_str().unwrap().contains("pg_transaction"),
        "{without}"
    );
    let session = rig
        .failed(
            "pg_run_write",
            json!({"sql": "SET statement_timeout = '20s'"}),
        )
        .await;
    assert!(
        session["rule"].as_str().unwrap().contains("pg_configure"),
        "{session}"
    );
    rig.finish().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs a superuser on a throwaway server"]
async fn a_server_setting_is_written_loaded_and_taken_back() {
    let Some(scratch) = support::scratch().await else {
        return;
    };
    let parameter = "log_parameter_max_length";
    let client = scratch.client().await;
    let before = client
        .query_opt(
            "SELECT setting FROM pg_catalog.pg_file_settings WHERE name = $1 AND sourcefile LIKE '%postgresql.auto.conf'",
            &[&parameter],
        )
        .await
        .unwrap();
    assert!(
        before.is_none(),
        "this server has its own entry for {parameter}"
    );
    scratch.at_the_end("SELECT pg_catalog.pg_reload_conf()".to_owned());
    scratch.at_the_end(format!("ALTER SYSTEM RESET {parameter}"));
    let rig = plain(&scratch).await;
    let set = rig
        .changed(
            "pg_configure",
            json!({"operation": "set", "parameter": parameter, "parameter_value": "4096"}),
        )
        .await;
    assert_eq!(set["details"]["needs_restart"], false, "{set}");
    assert_eq!(set["undo"]["call"]["arguments"]["operation"], "reset");
    let shown: String = client
        .query_one(&format!("SHOW {parameter}"), &[])
        .await
        .unwrap()
        .get(0);
    assert_eq!(shown, "4kB");
    rig.undo(&set).await;
    rig.changed("pg_configure", json!({"operation": "reload"}))
        .await;
    let left = client
        .query_opt(
            "SELECT 1 FROM pg_catalog.pg_file_settings WHERE name = $1 AND sourcefile LIKE '%postgresql.auto.conf'",
            &[&parameter],
        )
        .await
        .unwrap();
    assert!(left.is_none());
    rig.finish().await;
}

async fn assert_missing(rig: &Rig, tool: &str, arguments: Value, privilege: &str, statement: &str) {
    let refused = rig.failed(tool, arguments.clone()).await;
    assert_eq!(
        refused["code"], "privilege.missing",
        "{arguments}: {refused}"
    );
    let message = refused["message"].as_str().unwrap();
    assert!(message.contains(privilege), "{refused}");
    let remedy = refused["remedy"].as_str().unwrap();
    assert!(remedy.contains(statement), "{refused}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_missing_privilege_is_answered_with_its_name_and_the_statement() {
    let Some(scratch) = support::scratch().await else {
        return;
    };
    if is_superuser(&scratch).await {
        eprintln!("the test role is a superuser, so it lacks no privilege; this test is skipped");
        return;
    }
    let role = scratch.user.clone();
    let client = scratch.client().await;
    client
        .batch_execute(&format!(
            "REVOKE CREATE ON DATABASE {} FROM \"{role}\", PUBLIC",
            scratch.database
        ))
        .await
        .unwrap();
    let rig = plain(&scratch).await;
    let parameter = "log_parameter_max_length";
    let has_parameter_rights = scratch.major().await >= 15;
    assert_missing(
        &rig,
        "pg_schema",
        json!({"operation": "create", "name": "denied"}),
        "CREATE on the database",
        &format!(
            "GRANT CREATE ON DATABASE \"{}\" TO \"{role}\"",
            scratch.database
        ),
    )
    .await;
    assert_missing(
        &rig,
        "pg_configure",
        json!({"operation": "set", "parameter": parameter, "parameter_value": "1"}),
        if has_parameter_rights {
            "ALTER SYSTEM on the parameter"
        } else {
            "SUPERUSER attribute"
        },
        &if has_parameter_rights {
            format!("GRANT ALTER SYSTEM ON PARAMETER \"{parameter}\" TO \"{role}\"")
        } else {
            format!("ALTER ROLE \"{role}\" SUPERUSER")
        },
    )
    .await;
    assert_missing(
        &rig,
        "pg_configure",
        json!({"operation": "reload"}),
        "pg_reload_conf",
        "GRANT EXECUTE ON FUNCTION pg_catalog.pg_reload_conf()",
    )
    .await;
    assert_missing(
        &rig,
        "pg_configure",
        json!({"operation": "set", "target": "database", "parameter": parameter, "parameter_value": "1"}),
        if has_parameter_rights {
            "SET on the parameter"
        } else {
            "SUPERUSER attribute"
        },
        &if has_parameter_rights {
            format!("GRANT SET ON PARAMETER \"{parameter}\" TO \"{role}\"")
        } else {
            format!("ALTER ROLE \"{role}\" SUPERUSER")
        },
    )
    .await;
    assert_missing(
        &rig,
        "pg_database",
        json!({"operation": "alter", "name": scratch.database, "owner": "pg_monitor"}),
        "membership in the role `pg_monitor`",
        &format!("GRANT \"pg_monitor\" TO \"{role}\""),
    )
    .await;
    rig.finish().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs a superuser on a throwaway server"]
async fn a_role_without_privileges_learns_which_one_it_lacks() {
    let Some(scratch) = support::scratch().await else {
        return;
    };
    let role = format!("{}_plain", scratch.database);
    scratch.at_the_end(format!("DROP ROLE IF EXISTS {role}"));
    let client = scratch.client().await;
    client
        .batch_execute(&format!("CREATE ROLE {role} NOLOGIN"))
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
    let who = rig
        .done("pg_run_query", json!({"sql": "SELECT current_user"}))
        .await;
    assert_eq!(who["rows"][0][0], role.as_str());
    let new_database = scratch.other_database("denied");
    let has_parameter_rights = scratch.major().await >= 15;
    for (tool, arguments, right, statement) in [
        (
            "pg_database",
            json!({"operation": "create", "name": new_database}),
            "CREATEDB".to_owned(),
            format!("ALTER ROLE \"{role}\" CREATEDB"),
        ),
        (
            "pg_database",
            json!({"operation": "alter", "name": scratch.database, "connection_limit": "5"}),
            "ownership".to_owned(),
            format!("OWNER TO \"{role}\""),
        ),
        (
            "pg_schema",
            json!({"operation": "create", "name": "denied"}),
            "CREATE on the database".to_owned(),
            format!(
                "GRANT CREATE ON DATABASE \"{}\" TO \"{role}\"",
                scratch.database
            ),
        ),
        (
            "pg_configure",
            json!({"operation": "set", "parameter": "log_parameter_max_length", "parameter_value": "1"}),
            if has_parameter_rights {
                "ALTER SYSTEM on the parameter".to_owned()
            } else {
                "SUPERUSER attribute".to_owned()
            },
            if has_parameter_rights {
                format!(
                    "GRANT ALTER SYSTEM ON PARAMETER \"log_parameter_max_length\" TO \"{role}\""
                )
            } else {
                format!("ALTER ROLE \"{role}\" SUPERUSER")
            },
        ),
        (
            "pg_configure",
            json!({"operation": "reload"}),
            "pg_reload_conf".to_owned(),
            "GRANT EXECUTE ON FUNCTION pg_catalog.pg_reload_conf()".to_owned(),
        ),
        (
            "pg_configure",
            json!({"operation": "set", "target": "database", "parameter": "work_mem", "parameter_value": "5MB"}),
            "ownership".to_owned(),
            format!("OWNER TO \"{role}\""),
        ),
    ] {
        let refused = rig.failed(tool, arguments.clone()).await;
        assert_eq!(
            refused["code"], "privilege.missing",
            "{arguments}: {refused}"
        );
        assert!(
            refused["message"].as_str().unwrap().contains(&right),
            "{refused}"
        );
        assert!(
            refused["remedy"].as_str().unwrap().contains(&statement),
            "{refused}"
        );
    }
    client
        .batch_execute(&format!("ALTER ROLE {role} CREATEDB"))
        .await
        .unwrap();
    rig.changed(
        "pg_database",
        json!({"operation": "create", "name": new_database}),
    )
    .await;
    rig.changed(
        "pg_database",
        json!({"operation": "drop", "name": new_database, "confirm": true}),
    )
    .await;
    rig.finish().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn scopes_and_the_caller_policy_hold_for_the_lifecycle_tools() {
    let Some(scratch) = support::scratch().await else {
        return;
    };
    std::fs::create_dir_all(&scratch.paths.data_dir).unwrap();
    std::fs::write(
        scratch.paths.data_dir.join("callers.json"),
        json!({"callers": {"narrow": {"tools": ["pg_run_query"]}}}).to_string(),
    )
    .unwrap();
    let rig = plain(&scratch).await;
    let name = scratch.other_database("scoped");
    rig.changed("pg_database", json!({"operation": "create", "name": name}))
        .await;
    let refused = async |principal: Principal, tool: &str, arguments: Value| {
        let (is_done, answer) = rig.as_caller(principal, tool, arguments).await;
        assert!(!is_done, "{answer}");
        answer
    };
    let list_arguments = json!({"operation": "list"});
    let reader = refused(
        caller("reader", &["ownpg:read"]),
        "pg_database",
        list_arguments.clone(),
    )
    .await;
    assert_eq!(reader["code"], "scope.insufficient");
    let keeper = refused(
        caller("keeper", &["ownpg:maintenance"]),
        "pg_configure",
        json!({"operation": "set", "target": "database", "parameter": "work_mem", "parameter_value": "5MB"}),
    )
    .await;
    assert!(
        keeper["message"].as_str().unwrap().contains("ownpg:ddl"),
        "{keeper}"
    );
    let narrow = refused(
        caller("narrow", &["ownpg:read", "ownpg:ddl"]),
        "pg_database",
        list_arguments,
    )
    .await;
    assert_eq!(narrow["code"], "policy.refused");
    let (is_done, read) = rig
        .as_caller(
            caller("narrow", &["ownpg:read"]),
            "pg_run_query",
            json!({"sql": "SELECT current_database()", "database": name}),
        )
        .await;
    assert!(is_done, "{read}");
    assert_eq!(read["rows"][0][0], name.as_str());
    let write = refused(
        caller("reader", &["ownpg:read"]),
        "pg_run_write",
        json!({"sql": "SELECT 1", "database": name}),
    )
    .await;
    assert_eq!(write["code"], "scope.insufficient");
    rig.finish().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_migration_goes_there_and_back_and_no_backup_is_taken_or_asked_for() {
    let Some(scratch) = support::scratch().await else {
        return;
    };
    let rig = plain(&scratch).await;
    let name = scratch.other_database("moves");
    rig.changed("pg_database", json!({"operation": "create", "name": name}))
        .await;
    let folder = tempfile::tempdir().unwrap();
    let directory = folder.path().join("migrations");
    let place = |mut arguments: Value| {
        arguments["directory"] = json!(directory.display().to_string());
        arguments["database"] = json!(name);
        arguments
    };
    let first = rig
        .done(
            "pg_migration_create",
            place(json!({"name": "add notes", "sql":
                "CREATE TABLE notes (id int, body text); INSERT INTO notes VALUES (1, 'a'); \
                 SET LOCAL lock_timeout = '2s'; UPDATE notes SET body = 'b'; \
                 DO $$ BEGIN INSERT INTO notes VALUES (2, 'c'); END $$; \
                 CREATE TABLE gone (id int); DROP TABLE gone",
                "undo_sql": "DROP TABLE notes"})),
        )
        .await;
    assert_eq!(first["version"], "0001_add_notes", "{first}");
    assert!(first["notes"].is_null(), "{first}");
    let second = rig
        .done(
            "pg_migration_create",
            place(json!({"name": "index notes", "sql": "CREATE INDEX CONCURRENTLY notes_id ON notes (id)",
                         "undo_sql": "DROP INDEX CONCURRENTLY notes_id"})),
        )
        .await;
    assert_eq!(second["version"], "0002_index_notes");

    let applied = rig
        .changed(
            "pg_migration_apply",
            place(json!({"version": "0001_add_notes", "confirm": true})),
        )
        .await;
    assert_eq!(applied["is_in_transaction"], true);
    let alone = rig
        .changed(
            "pg_migration_apply",
            place(json!({"version": "0002_index_notes", "confirm": true})),
        )
        .await;
    assert_eq!(alone["is_in_transaction"], false);
    let status = rig.done("pg_migration_status", place(json!({}))).await;
    assert_eq!(status["applied"], 2, "{status}");
    assert_eq!(status["files"][1]["is_in_transaction"], false);
    assert_eq!(status["files"][0]["has_undo"], true);
    let steady = rig.done("pg_migration_drift", place(json!({}))).await;
    assert_eq!(steady["has_drifted"], false, "{steady}");

    let unasked = rig.failed("pg_migration_undo", place(json!({}))).await;
    assert_eq!(unasked["code"], "confirmation.required");
    let back = rig
        .changed("pg_migration_undo", place(json!({"confirm": true})))
        .await;
    assert_eq!(back["changed"], "undid 0002_index_notes");
    let rows = rig
        .done(
            "pg_run_query",
            json!({"sql": "SELECT count(*) FROM notes", "database": name}),
        )
        .await;
    assert_eq!(rows["rows"][0][0], 2);
    let steady = rig.done("pg_migration_drift", place(json!({}))).await;
    assert_eq!(steady["has_drifted"], false, "{steady}");
    rig.changed(
        "pg_migration_apply",
        place(json!({"version": "0002_index_notes", "confirm": true})),
    )
    .await;

    std::fs::write(
        directory.join("0003_bad.sql"),
        "CREATE TABLE extra (id int)",
    )
    .unwrap();
    std::fs::write(
        directory.join("0003_bad.down.sql"),
        "DROP TABLE never_there",
    )
    .unwrap();
    rig.changed(
        "pg_migration_apply",
        place(json!({"version": "0003_bad", "confirm": true})),
    )
    .await;
    let stuck = rig
        .failed("pg_migration_undo", place(json!({"confirm": true})))
        .await;
    assert_eq!(stuck["sqlstate"], "42P01", "{stuck}");
    std::fs::remove_file(directory.join("0003_bad.down.sql")).unwrap();
    let missing = rig
        .failed(
            "pg_migration_undo",
            place(json!({"to_version": "0001_add_notes", "confirm": true})),
        )
        .await;
    assert!(
        missing["message"]
            .as_str()
            .unwrap()
            .contains("0003_bad.down.sql"),
        "{missing}"
    );
    std::fs::write(directory.join("0003_bad.down.sql"), "DROP TABLE extra").unwrap();
    let both = rig
        .changed(
            "pg_migration_undo",
            place(json!({"to_version": "0001_add_notes", "confirm": true})),
        )
        .await;
    assert_eq!(both["changed"], "undid 0003_bad, 0002_index_notes");

    std::fs::write(
        directory.join("0004_mixed.sql"),
        "CREATE TABLE mixed (id int); CREATE INDEX CONCURRENTLY mixed_id ON mixed (id)",
    )
    .unwrap();
    let mixed = rig
        .failed(
            "pg_migration_apply",
            place(json!({"version": "0004_mixed", "confirm": true})),
        )
        .await;
    assert!(
        mixed["rule"]
            .as_str()
            .unwrap()
            .contains("a file of its own"),
        "{mixed}"
    );

    rig.changed(
        "pg_database",
        json!({"operation": "drop", "name": name, "confirm": true}),
    )
    .await;
    assert!(
        !scratch.paths.data_dir.join("output").exists(),
        "a dump was written without being asked for"
    );
    let health = rig.done("pg_health", json!({})).await;
    let triage = rig.done("pg_triage", json!({})).await;
    for answer in [&health, &triage, &applied, &back] {
        assert!(!answer.to_string().contains("backup"), "{answer}");
    }
    let listed = rig.done("pg_backup_list", json!({})).await;
    assert!(
        !listed["note"].as_str().unwrap().contains("take"),
        "{listed}"
    );
    rig.finish().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_do_block_runs_leaves_no_setting_behind_and_hides_its_text_while_rules_exist() {
    let Some(scratch) = support::scratch().await else {
        return;
    };
    let rig = plain(&scratch).await;
    scratch
        .client()
        .await
        .batch_execute("CREATE TABLE people (id int, email text); INSERT INTO people VALUES (1, 'ann@example.com')")
        .await
        .unwrap();
    let before = rig
        .done("pg_run_query", json!({"sql": "SELECT current_setting('statement_timeout'), current_setting('search_path')"}))
        .await;
    rig.done(
        "pg_run_write",
        json!({"sql": "DO $$ BEGIN PERFORM set_config('statement_timeout', '1234', false); PERFORM set_config('search_path', 'pg_catalog', false); END $$", "confirm": true}),
    )
    .await;
    let after = rig
        .done("pg_run_query", json!({"sql": "SELECT current_setting('statement_timeout'), current_setting('search_path')"}))
        .await;
    assert_eq!(before["rows"], after["rows"]);
    rig.done(
        "pg_run_write",
        json!({"sql": "DO $$ BEGIN PERFORM set_config('work_mem', '1234kB', false); END $$", "confirm": true}),
    )
    .await;
    let begun = rig
        .done("pg_transaction", json!({"operation": "begin"}))
        .await;
    let handle = begun["handle"]["id"].clone();
    let inside = rig
        .done(
            "pg_run_write",
            json!({"sql": "INSERT INTO people SELECT 2, current_setting('work_mem') RETURNING email", "transaction": handle}),
        )
        .await;
    assert_ne!(inside["rows"][0][0], "1234kB", "{inside}");
    rig.done(
        "pg_transaction",
        json!({"operation": "rollback", "handle": handle}),
    )
    .await;
    let leak = json!({"sql": "DO $$ DECLARE found text; BEGIN SELECT email INTO found FROM people; RAISE EXCEPTION 'value %', found; END $$", "confirm": true});
    let open = rig.failed("pg_run_write", leak.clone()).await;
    assert!(
        open["message"]
            .as_str()
            .unwrap()
            .contains("ann@example.com"),
        "{open}"
    );
    rig.done(
        "pg_masking_rules_set",
        json!({"columns": [{"column": "email", "strategy": "redact"}], "confirm": true}),
    )
    .await;
    let hidden = rig.failed("pg_run_write", leak).await;
    assert!(!hidden.to_string().contains("ann@example.com"), "{hidden}");
    assert_eq!(hidden["sqlstate"], "P0001");
    rig.finish().await;
}

#[cfg(unix)]
fn mode_of(path: &Path) -> u32 {
    use std::os::unix::fs::PermissionsExt;
    std::fs::metadata(path).unwrap().permissions().mode() & 0o777
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_dump_runs_while_rules_exist_and_lands_in_a_folder_of_its_database() {
    let Some(scratch) = support::scratch().await else {
        return;
    };
    let rig = plain(&scratch).await;
    let name = scratch.other_database("dumped");
    rig.changed("pg_database", json!({"operation": "create", "name": name}))
        .await;
    scratch
        .client_of(&name)
        .await
        .batch_execute("CREATE TABLE people (id int, email text); INSERT INTO people VALUES (1, 'ann@example.com')")
        .await
        .unwrap();
    rig.done(
        "pg_masking_rules_set",
        json!({"columns": [{"column": "email", "strategy": "redact"}], "confirm": true}),
    )
    .await;
    for (tool, arguments) in [
        ("pg_dump", json!({"file": "a.sql", "database": name})),
        ("pg_backup_run", json!({"database": name})),
        (
            "pg_dumpall_globals",
            json!({"file": "globals.sql", "database": name}),
        ),
    ] {
        let dumped = rig.done(tool, arguments).await;
        assert!(
            dumped["notes"][0].as_str().unwrap().contains("real values"),
            "{dumped}"
        );
        assert!(!dumped.to_string().contains("ann@example.com"), "{dumped}");
    }
    let output_folder = scratch.paths.data_dir.join("output");
    let file = walk(&output_folder)
        .into_iter()
        .find(|path| path.ends_with(format!("{name}/a.sql")))
        .unwrap();
    assert!(
        std::fs::read_to_string(&file)
            .unwrap()
            .contains("ann@example.com")
    );
    assert_eq!(mode_of(&file), 0o600);
    assert_eq!(mode_of(file.parent().unwrap()), 0o700);
    assert_eq!(mode_of(&output_folder), 0o700);
    rig.finish().await;
}

fn walk(directory: &Path) -> Vec<std::path::PathBuf> {
    let mut files = Vec::new();
    for directory_entry in std::fs::read_dir(directory).unwrap() {
        let path = directory_entry.unwrap().path();
        if path.is_dir() {
            files.extend(walk(&path));
        } else {
            files.push(path);
        }
    }
    files
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_host_tool_without_its_program_loads_and_says_what_is_missing() {
    let Some(scratch) = support::scratch().await else {
        return;
    };
    let empty = tempfile::tempdir().unwrap();
    let rig = rig(
        &scratch,
        Setup {
            flags: FlagLayer {
                pg_bindir: Some(empty.path().to_path_buf()),
                ..FlagLayer::default()
            },
            ..Setup::default()
        },
    )
    .await;
    assert!(rig.tools().contains(&"pg_dump"));
    let missing = rig.failed("pg_dump", json!({"file": "a.sql"})).await;
    assert_eq!(missing["code"], "host_binary.missing");
    assert!(
        missing["remedy"].as_str().unwrap().contains("pg_copy"),
        "{missing}"
    );
    rig.finish().await;
}
