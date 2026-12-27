use std::path::Path;

use futures_util::future::BoxFuture;
use rmcp::model::JsonObject;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::catalog::read_column;
use super::change::{
    self, Probe, Report, RequiredPrivilege, RunOptions, Statement, TypedCall, membership_privilege,
    next_call, no_undo, undo_with,
};
use super::ddl::{Missing, if_exists_clause};
use super::listing::{ListOrChange, field, list_answer, missing_object, read_objects};
use super::{Call, Outcome, Route, ToolFailure, route};
use crate::error::{Error, Result};
use crate::render::{quote_identifier, quote_literal, validate_identifier};
use crate::tool_specs;

const DESCRIPTION: &str = "Manage tablespaces, folders on the database host that hold tables, indexes, or whole databases, such as a faster disk. list shows each one with its folder, size, options, the databases that use it, and, in home_of, those whose default it is. create needs an absolute, empty folder on the database host that the PostgreSQL system user owns; OwnPG makes it when it runs there as that user. move puts every table, index, or materialized view of this database that lies in name, and that the connected role may act for, into new_tablespace. alter sets seq_page_cost, random_page_cost, effective_io_concurrency, or maintenance_io_concurrency. rename, set_owner, and drop change one; only an empty tablespace can be dropped, and a refused drop names what is inside with the calls that move it out. pg_database creates or moves a whole database there.";
const OPTIONS: [&str; 4] = [
    "seq_page_cost",
    "random_page_cost",
    "effective_io_concurrency",
    "maintenance_io_concurrency",
];

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum TablespaceOperation {
    List,
    Create,
    Alter,
    Move,
    Rename,
    SetOwner,
    Drop,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Deserialize, Serialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum MovedObjects {
    #[default]
    Tables,
    Indexes,
    MaterializedViews,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct TablespaceArgs {
    pub operation: TablespaceOperation,
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    #[schemars(description = "create: the absolute path of the folder on the database host.")]
    pub location: String,
    #[serde(default)]
    #[schemars(
        description = "create and alter: option names with their values; an empty value resets one."
    )]
    pub options: std::collections::BTreeMap<String, String>,
    #[serde(default)]
    #[schemars(description = "move: where the objects go, such as pg_default.")]
    pub new_tablespace: String,
    #[serde(default)]
    #[schemars(description = "move: which objects to move.")]
    pub object_type: MovedObjects,
    #[serde(default)]
    pub new_name: String,
    #[serde(default)]
    pub owner: String,
    #[serde(default)]
    pub if_exists: bool,
    #[serde(default)]
    pub dry_run: bool,
    #[serde(default)]
    pub confirm: bool,
}

const LIST_SQL: &str = "SELECT t.spcname::text AS name, pg_catalog.pg_get_userbyid(t.spcowner)::text AS owner, \
    NULLIF(pg_catalog.pg_tablespace_location(t.oid), '') AS location, \
    CASE WHEN pg_catalog.has_tablespace_privilege(t.oid, 'CREATE') OR pg_catalog.pg_has_role('pg_read_all_stats', 'USAGE') THEN pg_catalog.pg_tablespace_size(t.oid) END AS size_bytes, \
    (SELECT coalesce(pg_catalog.jsonb_object_agg(o.option_name, o.option_value), '{}') FROM pg_catalog.pg_options_to_table(t.spcoptions) o) AS options, \
    (SELECT coalesce(pg_catalog.jsonb_agg(d.datname ORDER BY d.datname), '[]') FROM pg_catalog.pg_database d WHERE t.spcname <> 'pg_global' AND d.oid IN (SELECT pg_catalog.pg_tablespace_databases(t.oid))) AS databases, \
    (SELECT coalesce(pg_catalog.jsonb_agg(d.datname ORDER BY d.datname), '[]') FROM pg_catalog.pg_database d WHERE d.dattablespace = t.oid) AS home_of \
    FROM pg_catalog.pg_tablespace t WHERE $1 = '' OR t.spcname = $1 ORDER BY t.spcname";

async fn read_tablespaces(call: &Call, name: &str) -> Result<Vec<JsonObject>> {
    let named = name.to_owned();
    read_objects(call, LIST_SQL, &[&named]).await
}

fn tablespace_call(call: &Call, arguments: Value, reason: &str) -> Option<TypedCall> {
    next_call(call, tool_specs::PG_TABLESPACE.name, arguments, reason)
}

fn exists_probe(name: &str, is_there: bool) -> Probe {
    Probe {
        sql: format!(
            "SELECT count(*)::text FROM pg_catalog.pg_tablespace WHERE spcname = {}",
            quote_literal(name)
        ),
        expected: Some(if is_there { "1" } else { "0" }.to_owned()),
        detail: if is_there {
            format!("pg_tablespace lists `{name}`")
        } else {
            format!("pg_tablespace no longer lists `{name}`")
        },
    }
}

fn split_options(
    options: &std::collections::BTreeMap<String, String>,
) -> Result<(Vec<String>, Vec<String>)> {
    let mut set_clauses = Vec::new();
    let mut reset_names = Vec::new();
    for (name, option_value) in options {
        let name = name.trim().to_ascii_lowercase();
        if !OPTIONS.contains(&name.as_str()) {
            return Err(Error::ArgumentInvalid {
                argument: "options".to_owned(),
                detail: format!("`{name}` is not one of {}", OPTIONS.join(", ")),
            });
        }
        let option_value = option_value.trim();
        if option_value.is_empty() {
            reset_names.push(name);
            continue;
        }
        if option_value.parse::<f64>().is_err() {
            return Err(Error::ArgumentInvalid {
                argument: "options".to_owned(),
                detail: format!("`{option_value}` for {name} is not a number"),
            });
        }
        set_clauses.push(format!("{name} = {option_value}"));
    }
    Ok((set_clauses, reset_names))
}

#[cfg(unix)]
async fn runs_as_server_user(call: &Call) -> bool {
    use std::os::unix::fs::MetadataExt as _;
    let Ok(Some(folder)) = change::fetch_text(
        call,
        "SELECT pg_catalog.current_setting('data_directory')",
        "",
    )
    .await
    else {
        return false;
    };
    let (Ok(server_folder), Ok(probe)) = (std::fs::metadata(&folder), tempfile::tempfile()) else {
        return false;
    };
    probe
        .metadata()
        .is_ok_and(|own| own.uid() == server_folder.uid())
}

#[cfg(not(unix))]
async fn runs_as_server_user(_call: &Call) -> bool {
    false
}

#[cfg(unix)]
fn make_folder(path: &Path) -> std::io::Result<()> {
    use std::os::unix::fs::DirBuilderExt as _;
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(path)
}

#[cfg(not(unix))]
fn make_folder(path: &Path) -> std::io::Result<()> {
    std::fs::create_dir_all(path)
}

async fn change_privilege(call: &Call, row: &JsonObject, new_owner: &str) -> RequiredPrivilege {
    let role = change::connected_role(call).await;
    if field(row, "owner") == role && !new_owner.is_empty() {
        return membership_privilege(new_owner, &role);
    }
    let name = field(row, "name");
    RequiredPrivilege {
        needed: format!("ownership of the tablespace `{name}`"),
        statement: format!(
            "ALTER TABLESPACE {} OWNER TO {}",
            quote_identifier(name),
            quote_identifier(&role)
        ),
    }
}

async fn create(call: &Call, args: &TablespaceArgs, run: RunOptions<'_>) -> Outcome {
    let name = args.name.trim();
    let location = args.location.trim();
    if !location.starts_with('/') && !Path::new(location).is_absolute() {
        return Err(Error::ArgumentInvalid {
            argument: "location".to_owned(),
            detail: "create needs the absolute path of an empty folder on the database host"
                .to_owned(),
        }
        .into());
    }
    let (set, _) = split_options(&args.options)?;
    let owner = args.owner.trim();
    let mut sql = format!("CREATE TABLESPACE {}", quote_identifier(name));
    if !owner.is_empty() {
        validate_identifier("owner", owner)?;
        sql.push_str(&format!(" OWNER {}", quote_identifier(owner)));
    }
    sql.push_str(&format!(" LOCATION {}", quote_literal(location)));
    if !set.is_empty() {
        sql.push_str(&format!(" WITH ({})", set.join(", ")));
    }
    let role = change::connected_role(call).await;
    let required_privilege =
        super::missing_privileges::superuser_privilege("a new tablespace", &sql);
    let is_superuser = change::fetch_text(
        call,
        "SELECT rolsuper::text FROM pg_catalog.pg_roles WHERE rolname = current_user",
        "",
    )
    .await?
    .as_deref()
        == Some("true");
    let mut notes = Vec::new();
    let path = Path::new(location);
    let mut is_folder_created = false;
    if !args.dry_run && is_superuser && !path.exists() && runs_as_server_user(call).await {
        is_folder_created = make_folder(path).is_ok();
        if is_folder_created {
            notes.push(format!(
                "made the folder {location}, because it was missing"
            ));
        }
    }
    let given_to = if owner.is_empty() { &role } else { owner };
    let report = Report {
        operation: "create",
        changed: format!("created the tablespace `{name}` in {location}"),
        check: exists_probe(name, true),
        undo: undo_with(
            tablespace_call(
                call,
                json!({"operation": "drop", "name": name}),
                "removes the empty tablespace; its folder stays",
            ),
            "drop the empty tablespace",
        ),
        next_calls: vec![
            next_call(
                call,
                tool_specs::PG_DATABASE.name,
                json!({"operation": "create", "name": "NEW_DATABASE", "tablespace": name}),
                "make a database whose files lie there",
            ),
            tablespace_call(
                call,
                json!({"operation": "move", "name": "pg_default", "new_tablespace": name, "dry_run": true}),
                "show the move of every table of this database",
            ),
        ],
        notes,
        details: JsonObject::from_iter([("owner".to_owned(), json!(given_to))]),
    };
    let statements = vec![Statement::new(sql, &["CreateTableSpaceStmt"])];
    match change::run(call, run, statements, &required_privilege, report).await {
        Err(failure) => {
            if is_folder_created {
                let _ = std::fs::remove_dir(path);
            }
            Err(with_folder_error(failure, location))
        }
        done => done,
    }
}

fn with_folder_error(failure: ToolFailure, location: &str) -> ToolFailure {
    let is_folder_problem = matches!(
        failure.sqlstate().as_deref(),
        Some("58P01" | "42501" | "42809" | "58030")
    ) && matches!(failure.error(), Error::SqlFailed { .. });
    if !is_folder_problem {
        return failure;
    }
    let facts = failure.facts().clone();
    ToolFailure::from(Error::ArgumentInvalid {
        argument: "location".to_owned(),
        detail: format!(
            "PostgreSQL cannot use {location} ({}); on the database host, an administrator runs: install -d -m 700 -o postgres -g postgres {} (with the system user PostgreSQL runs as)",
            failure.error(),
            super::point_in_time::shell_word(location)
        ),
    })
    .with_facts(facts)
}

fn moved_objects_word(what: MovedObjects) -> (&'static str, &'static str) {
    match what {
        MovedObjects::Tables => ("TABLE", "'r', 'p'"),
        MovedObjects::Indexes => ("INDEX", "'i', 'I'"),
        MovedObjects::MaterializedViews => ("MATERIALIZED VIEW", "'m'"),
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct OwnerShare {
    owner: String,
    object_count: i64,
    is_ours: bool,
}

fn shares_sql(tablespace: &str, kinds: &str) -> String {
    format!(
        "SELECT pg_catalog.pg_get_userbyid(c.relowner)::text AS owner, count(*) AS object_count, pg_catalog.pg_has_role(c.relowner, 'USAGE') AS is_ours \
         FROM pg_catalog.pg_class c JOIN pg_catalog.pg_database d ON d.datname = pg_catalog.current_database() JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace \
         WHERE c.relkind IN ({kinds}) AND n.nspname NOT LIKE 'pg\\_%' \
         AND CASE WHEN c.reltablespace = 0 THEN d.dattablespace ELSE c.reltablespace END = (SELECT oid FROM pg_catalog.pg_tablespace WHERE spcname = {}) \
         GROUP BY c.relowner ORDER BY 1",
        quote_literal(tablespace)
    )
}

async fn read_shares(call: &Call, sql: &str) -> Result<Vec<OwnerShare>> {
    let rows = call.engine().catalog_rows(sql, &[]).await?;
    rows.iter()
        .map(|row| {
            Ok(OwnerShare {
                owner: read_column(row, 0)?,
                object_count: read_column(row, 1)?,
                is_ours: read_column(row, 2)?,
            })
        })
        .collect()
}

fn owned_by_clause(shares: &[OwnerShare]) -> String {
    let owners: Vec<String> = shares
        .iter()
        .filter(|share| share.is_ours)
        .map(|share| quote_identifier(&share.owner))
        .collect();
    if owners.is_empty() {
        "CURRENT_USER".to_owned()
    } else {
        owners.join(", ")
    }
}

fn count_of_ours(shares: &[OwnerShare]) -> i64 {
    shares
        .iter()
        .filter(|share| share.is_ours)
        .map(|share| share.object_count)
        .sum()
}

fn stays_notes(shares: &[OwnerShare], what: &str, name: &str) -> Vec<String> {
    let staying: Vec<String> = shares
        .iter()
        .filter(|share| !share.is_ours)
        .map(|share| format!("{} of `{}`", share.object_count, share.owner))
        .collect();
    if staying.is_empty() {
        return Vec::new();
    }
    vec![format!(
        "these {what} stay in `{name}`, because the connected role may not act for their owners: {}; a superuser or a member of those roles moves them with the same call",
        staying.join(", ")
    )]
}

fn moved_text(moved_count: i64, what: &str, database: &str, name: &str, target: &str) -> String {
    if moved_count == 0 {
        format!("moved none of the {what} of the database `{database}` that lie in `{name}`")
    } else {
        format!(
            "moved {moved_count} of the {what} of the database `{database}` from `{name}` to `{target}`"
        )
    }
}

async fn move_all(
    call: &Call,
    args: &TablespaceArgs,
    row: &JsonObject,
    run: RunOptions<'_>,
) -> Outcome {
    let name = args.name.trim();
    let target = args.new_tablespace.trim();
    validate_identifier("new_tablespace", target)?;
    if name == target {
        return Err(Error::ArgumentInvalid {
            argument: "new_tablespace".to_owned(),
            detail: format!("the objects lie in `{name}` already; name another tablespace"),
        }
        .into());
    }
    let role = change::connected_role(call).await;
    let (word, kinds) = moved_objects_word(args.object_type);
    let database = call.settings().database.value.clone();
    let inside = shares_sql(name, kinds);
    let before = read_shares(call, &inside).await?;
    let object_type = match args.object_type {
        MovedObjects::Tables => "tables",
        MovedObjects::Indexes => "indexes",
        MovedObjects::MaterializedViews => "materialized_views",
    };
    let what = object_type.replace('_', " ");
    let required_privilege = RequiredPrivilege {
        needed: format!("CREATE on the tablespace `{target}`"),
        statement: format!(
            "GRANT CREATE ON TABLESPACE {} TO {}",
            quote_identifier(target),
            quote_identifier(&role)
        ),
    };
    let statements = vec![Statement::new(
        format!(
            "ALTER {word} ALL IN TABLESPACE {} OWNED BY {} SET TABLESPACE {}",
            quote_identifier(field(row, "name")),
            owned_by_clause(&before),
            quote_identifier(target)
        ),
        &["AlterTableMoveAllStmt"],
    )];
    let (reply, shown) = change::apply(call, run, statements, &required_privilege).await?;
    if !change::did_run(&reply) {
        return Ok(reply);
    }
    let after = read_shares(call, &inside)
        .await
        .map_err(|error| ToolFailure::from(error).with_changes_left())?;
    let moved_count = count_of_ours(&before).saturating_sub(count_of_ours(&after));
    let undo = if moved_count == 0 {
        no_undo("nothing moved, so there is nothing to undo")
    } else {
        undo_with(
            tablespace_call(
                call,
                json!({"operation": "move", "name": target, "new_tablespace": name, "object_type": object_type}),
                "moves everything of that kind back, also what was in the target before",
            ),
            "move them back",
        )
    };
    let report = Report {
        operation: "move",
        changed: moved_text(moved_count, &what, &database, name, target),
        check: Probe {
            sql: format!(
                "SELECT coalesce(sum(s.object_count), 0)::text FROM ({inside}) AS s WHERE s.is_ours"
            ),
            expected: Some("0".to_owned()),
            detail: format!("no such object that this role may move is left in `{name}`"),
        },
        undo,
        next_calls: vec![tablespace_call(
            call,
            json!({"operation": "list"}),
            "see the sizes, and which databases still use each tablespace",
        )],
        notes: stays_notes(&after, &what, name),
        details: JsonObject::new(),
    };
    change::report_change(call, Ok(reply), "", shown, report).await
}

fn alter(call: &Call, args: &TablespaceArgs, row: &JsonObject) -> Result<(Vec<Statement>, Report)> {
    let name = args.name.trim();
    let quoted = quote_identifier(name);
    let (set_clauses, reset_names) = split_options(&args.options)?;
    let mut statements = Vec::new();
    if !set_clauses.is_empty() {
        statements.push(Statement::new(
            format!("ALTER TABLESPACE {quoted} SET ({})", set_clauses.join(", ")),
            &["AlterTableSpaceOptionsStmt"],
        ));
    }
    if !reset_names.is_empty() {
        statements.push(Statement::new(
            format!(
                "ALTER TABLESPACE {quoted} RESET ({})",
                reset_names.join(", ")
            ),
            &["AlterTableSpaceOptionsStmt"],
        ));
    }
    if statements.is_empty() {
        return Err(Error::ArgumentInvalid {
            argument: "options".to_owned(),
            detail: format!("alter needs one of {}", OPTIONS.join(", ")),
        });
    }
    let old_options = row.get("options").and_then(Value::as_object);
    let undo_options: JsonObject = args
        .options
        .keys()
        .map(|option| {
            let old_value = old_options
                .and_then(|old_options| old_options.get(option))
                .cloned()
                .unwrap_or_else(|| json!(""));
            (option.clone(), old_value)
        })
        .collect();
    let mut expected_options: Vec<String> = set_clauses
        .iter()
        .map(|part| part.replace(" = ", "="))
        .collect();
    expected_options.sort();
    let quoted_names: Vec<String> = args
        .options
        .keys()
        .map(|option| quote_literal(option))
        .collect();
    Ok((
        statements,
        Report {
            operation: "alter",
            changed: format!("changed the options of the tablespace `{name}`"),
            check: Probe {
                sql: format!(
                    "SELECT coalesce(pg_catalog.string_agg(o.option_name || '=' || o.option_value, ',' ORDER BY o.option_name || '=' || o.option_value COLLATE \"C\"), '') FROM pg_catalog.pg_tablespace t, pg_catalog.pg_options_to_table(t.spcoptions) o WHERE t.spcname = {} AND o.option_name IN ({})",
                    quote_literal(name),
                    quoted_names.join(", ")
                ),
                expected: Some(expected_options.join(",")),
                detail: "pg_tablespace shows the new options".to_owned(),
            },
            undo: undo_with(
                tablespace_call(
                    call,
                    json!({"operation": "alter", "name": name, "options": undo_options}),
                    "sets the old options again",
                ),
                "set the old options again",
            ),
            next_calls: Vec::new(),
            notes: Vec::new(),
            details: JsonObject::new(),
        },
    ))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum WayOut {
    Objects,
    Database,
    DatabaseFromAnother,
}

const fn way_out(is_home: bool, is_served: bool) -> WayOut {
    match (is_home, is_served) {
        (false, _) => WayOut::Objects,
        (true, false) => WayOut::Database,
        (true, true) => WayOut::DatabaseFromAnother,
    }
}

const MOVE_THE_OBJECTS: &str = "Move the objects out first, with one pg_tablespace move per database and per kind (tables, indexes, materialized_views), or drop them. Then send the call again.";
const MOVE_THE_DATABASES: &str = "Move each database that has its home here with pg_database alter and `tablespace: pg_default`, because only that takes its system catalogs along. Move the objects of any other database with one pg_tablespace move per database and per kind (tables, indexes, materialized_views). Then send the call again.";
const MOVE_THE_PARTITIONED: &str = "A partitioned table or index names this tablespace for its new partitions, also when no file lies there. A pg_tablespace move in each database, once for the tables and once for the indexes, changes that. Then send the call again.";

fn moves_out(call: &Call, name: &str, database: &str, kinds: &[&str]) -> Vec<Option<TypedCall>> {
    kinds
        .iter()
        .map(|kind| {
            tablespace_call(
                call,
                json!({"operation": "move", "name": name, "new_tablespace": "pg_default", "object_type": kind, "database": database}),
                &format!("moves the {} of `{database}` out", kind.replace('_', " ")),
            )
        })
        .collect()
}

fn way_out_of(
    call: &Call,
    name: &str,
    database: &str,
    way: WayOut,
) -> (String, Vec<Option<TypedCall>>) {
    match way {
        WayOut::Objects => (
            format!("objects of the database `{database}`"),
            moves_out(
                call,
                name,
                database,
                &["tables", "indexes", "materialized_views"],
            ),
        ),
        WayOut::Database => (
            format!("the whole database `{database}`, whose home it is"),
            vec![next_call(
                call,
                tool_specs::PG_DATABASE.name,
                json!({"operation": "alter", "name": database, "tablespace": "pg_default"}),
                format!(
                    "moves `{database}` to pg_default with its system catalogs; nobody may be connected to it meanwhile"
                ),
            )],
        ),
        WayOut::DatabaseFromAnother => (
            format!("the whole database `{database}`, whose home it is"),
            Vec::new(),
        ),
    }
}

fn with_blocking_databases(
    call: &Call,
    failure: ToolFailure,
    name: &str,
    row: &JsonObject,
) -> ToolFailure {
    let databases = super::listing::text_list(row, "databases");
    if databases.is_empty() {
        let location = field(row, "location");
        return failure.with_note(format!(
            "No database has a file in this tablespace. Look on the database host for files of something else in the folder {location}, take them out, and send the call again."
        ));
    }
    let homes = super::listing::text_list(row, "home_of");
    let ways: Vec<(&String, WayOut)> = databases
        .iter()
        .map(|database| {
            let is_served = call.context.databases.is_served(database);
            (database, way_out(homes.contains(database), is_served))
        })
        .collect();
    let (labels, calls): (Vec<String>, Vec<Vec<Option<TypedCall>>>) = ways
        .iter()
        .map(|(database, way)| way_out_of(call, name, database, *way))
        .unzip();
    let calls = change::as_values(calls.into_iter().flatten());
    let busy = failure.replaced_by(Error::ObjectBusy {
        object: format!("the tablespace `{name}`"),
        sessions: labels,
        remedy: if homes.is_empty() {
            MOVE_THE_OBJECTS
        } else {
            MOVE_THE_DATABASES
        },
    });
    ways.iter()
        .filter(|(_, way)| *way == WayOut::DatabaseFromAnother)
        .fold(busy, |busy, (database, _)| {
            busy.with_note(format!(
                "OwnPG is connected to `{database}`, and PostgreSQL moves no database from inside it: start OwnPG with `--database postgres` for that one call, or run ALTER DATABASE {} SET TABLESPACE pg_default in a session of another database.",
                quote_identifier(database)
            ))
        })
        .with_next_calls(calls)
}

async fn with_partitioned_objects(call: &Call, failure: ToolFailure, name: &str) -> ToolFailure {
    let named = name.to_owned();
    let found = call
        .engine()
        .catalog_rows(
            "SELECT DISTINCT d.datname::text FROM pg_catalog.pg_shdepend s JOIN pg_catalog.pg_database d ON d.oid = s.dbid \
             WHERE s.refclassid = 'pg_catalog.pg_tablespace'::pg_catalog.regclass \
             AND s.refobjid = (SELECT t.oid FROM pg_catalog.pg_tablespace t WHERE t.spcname = $1) ORDER BY 1",
            &[&named],
        )
        .await
        .and_then(|rows| {
            rows.iter()
                .map(|row| read_column::<String>(row, 0))
                .collect::<Result<Vec<String>>>()
        });
    let Ok(databases) = found else {
        return failure;
    };
    if databases.is_empty() {
        return failure;
    }
    let calls = change::as_values(
        databases
            .iter()
            .flat_map(|database| moves_out(call, name, database, &["tables", "indexes"])),
    );
    failure
        .replaced_by(Error::ObjectBusy {
            object: format!("the tablespace `{name}`"),
            sessions: databases
                .iter()
                .map(|database| format!("partitioned objects of the database `{database}`"))
                .collect(),
            remedy: MOVE_THE_PARTITIONED,
        })
        .with_next_calls(calls)
}

async fn with_what_is_inside(
    call: &Call,
    failure: ToolFailure,
    name: &str,
    row: &JsonObject,
) -> ToolFailure {
    match failure.sqlstate().as_deref() {
        Some("55000") => with_blocking_databases(call, failure, name, row),
        Some("2BP01") => with_partitioned_objects(call, failure, name).await,
        _ => failure,
    }
}

pub fn tablespace(call: Call, args: TablespaceArgs) -> BoxFuture<'static, Outcome> {
    Box::pin(async move {
        let name = args.name.trim();
        if args.operation == TablespaceOperation::List {
            return list_answer(
                "tablespaces",
                read_tablespaces(&call, name).await?,
                Vec::new(),
            );
        }
        let mut missing = Missing::new();
        missing.need("name", !name.is_empty());
        missing.finish("tablespace")?;
        validate_identifier("name", name)?;
        let run = RunOptions {
            tool: tool_specs::PG_TABLESPACE.name,
            dry_run: args.dry_run,
            confirm: args.confirm,
            transaction: "",
            timeout: Some(std::time::Duration::from_secs(3_600)),
        };
        if args.operation == TablespaceOperation::Create {
            return create(&call, &args, run).await;
        }
        let row = read_tablespaces(&call, name).await?.into_iter().next();
        let row = match row {
            Some(row) => row,
            None if args.operation == TablespaceOperation::Drop && args.if_exists => {
                JsonObject::new()
            }
            None => return Err(missing_object("name", "tablespace", name).into()),
        };
        let quoted = quote_identifier(name);
        let mut required_privilege = change_privilege(&call, &row, "").await;
        let report = |operation, changed: String, check, undo| Report {
            operation,
            changed,
            check,
            undo,
            next_calls: vec![tablespace_call(
                &call,
                json!({"operation": "list"}),
                "see the tablespaces with their sizes",
            )],
            notes: Vec::new(),
            details: JsonObject::new(),
        };
        let (statements, report) = match args.operation {
            TablespaceOperation::Move => return move_all(&call, &args, &row, run).await,
            TablespaceOperation::Alter => alter(&call, &args, &row)?,
            TablespaceOperation::Rename => {
                let new_name = args.new_name.trim();
                validate_identifier("new_name", new_name)?;
                (
                    vec![Statement::new(
                        format!(
                            "ALTER TABLESPACE {quoted} RENAME TO {}",
                            quote_identifier(new_name)
                        ),
                        &["RenameStmt"],
                    )],
                    report(
                        "rename",
                        format!("renamed the tablespace `{name}` to `{new_name}`"),
                        exists_probe(new_name, true),
                        undo_with(
                            tablespace_call(
                                &call,
                                json!({"operation": "rename", "name": new_name, "new_name": name}),
                                "gives the old name back",
                            ),
                            "rename it back",
                        ),
                    ),
                )
            }
            TablespaceOperation::SetOwner => {
                let owner = args.owner.trim();
                validate_identifier("owner", owner)?;
                required_privilege = change_privilege(&call, &row, owner).await;
                (
                    vec![Statement::new(
                        format!(
                            "ALTER TABLESPACE {quoted} OWNER TO {}",
                            quote_identifier(owner)
                        ),
                        &["AlterOwnerStmt"],
                    )],
                    report(
                        "set_owner",
                        format!("gave the tablespace `{name}` to `{owner}`"),
                        Probe {
                            sql: format!(
                                "SELECT pg_catalog.pg_get_userbyid(spcowner)::text FROM pg_catalog.pg_tablespace WHERE spcname = {}",
                                quote_literal(name)
                            ),
                            expected: Some(owner.to_owned()),
                            detail: "pg_tablespace shows the new owner".to_owned(),
                        },
                        undo_with(
                            tablespace_call(
                                &call,
                                json!({"operation": "set_owner", "name": name, "owner": field(&row, "owner")}),
                                "gives it back to the old owner",
                            ),
                            "give it back to the old owner",
                        ),
                    ),
                )
            }
            _ => {
                let undo = if row.is_empty() {
                    no_undo("nothing changed, so there is nothing to undo")
                } else {
                    undo_with(
                        tablespace_call(
                            &call,
                            json!({"operation": "create", "name": name, "location": field(&row, "location"), "owner": field(&row, "owner"), "options": row.get("options")}),
                            "makes the empty tablespace again in the same folder",
                        ),
                        "make it again; it was empty, so nothing is lost",
                    )
                };
                (
                    vec![Statement::new(
                        format!(
                            "DROP TABLESPACE{} {quoted}",
                            if_exists_clause(args.if_exists)
                        ),
                        &["DropTableSpaceStmt"],
                    )],
                    report(
                        "drop",
                        if row.is_empty() {
                            format!("the server had no tablespace `{name}`, so nothing changed")
                        } else {
                            format!("dropped the tablespace `{name}`; its empty folder stays")
                        },
                        exists_probe(name, false),
                        undo,
                    ),
                )
            }
        };
        let is_drop = report.operation == "drop";
        match change::run(&call, run, statements, &required_privilege, report).await {
            Err(failure) if is_drop => Err(with_what_is_inside(&call, failure, name, &row).await),
            done => done,
        }
    })
}

pub fn routes() -> Result<Vec<Route>> {
    Ok(vec![route::<TablespaceArgs, ListOrChange, _>(
        &tool_specs::PG_TABLESPACE,
        DESCRIPTION,
        tablespace,
    )?])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_move_takes_every_owner_the_role_may_act_for_and_names_the_others() {
        let share = |owner: &str, object_count: i64, is_ours: bool| OwnerShare {
            owner: owner.to_owned(),
            object_count,
            is_ours,
        };
        let shares = [
            share("app", 40, true),
            share("Other", 2, true),
            share("boss", 3, false),
        ];
        assert_eq!(owned_by_clause(&shares), "\"app\", \"Other\"");
        assert_eq!(count_of_ours(&shares), 42);
        let notes = stays_notes(&shares, "tables", "slow");
        assert_eq!(notes.len(), 1);
        assert!(notes[0].contains("3 of `boss`"), "{notes:?}");
        assert_eq!(owned_by_clause(&shares[2..]), "CURRENT_USER");
        assert!(stays_notes(&shares[..2], "tables", "slow").is_empty());
        assert!(moved_text(0, "tables", "shop", "slow", "fast").starts_with("moved none of"));
        assert!(moved_text(42, "tables", "shop", "slow", "fast").starts_with("moved 42 of"));
    }

    #[test]
    fn each_database_in_a_tablespace_has_a_way_out() {
        for (is_home, is_served, way) in [
            (false, false, WayOut::Objects),
            (false, true, WayOut::Objects),
            (true, false, WayOut::Database),
            (true, true, WayOut::DatabaseFromAnother),
        ] {
            assert_eq!(way_out(is_home, is_served), way, "{is_home} {is_served}");
        }
        for remedy in [MOVE_THE_OBJECTS, MOVE_THE_DATABASES, MOVE_THE_PARTITIONED] {
            assert!(remedy.ends_with("Then send the call again."), "{remedy}");
        }
    }

    #[test]
    fn the_statement_of_a_move_with_named_owners_parses() {
        let sql = "ALTER TABLE ALL IN TABLESPACE \"slow\" OWNED BY \"app\", \"Other\" SET TABLESPACE \"fast\"";
        assert_eq!(
            crate::classify::classify(sql).unwrap().kind,
            "AlterTableMoveAllStmt"
        );
    }

    #[test]
    fn options_are_the_four_of_postgresql_and_an_empty_value_resets_one() {
        let options = std::collections::BTreeMap::from([
            ("random_page_cost".to_owned(), "1.1".to_owned()),
            ("seq_page_cost".to_owned(), String::new()),
        ]);
        let (set, reset) = split_options(&options).unwrap();
        assert_eq!(set, ["random_page_cost = 1.1"]);
        assert_eq!(reset, ["seq_page_cost"]);
        for (name, option_value) in [("fast", "1"), ("seq_page_cost", "1); DROP")] {
            let wrong =
                std::collections::BTreeMap::from([(name.to_owned(), option_value.to_owned())]);
            assert!(split_options(&wrong).is_err(), "{name}");
        }
    }
}
