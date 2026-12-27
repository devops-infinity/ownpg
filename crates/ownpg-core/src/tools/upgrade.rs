use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::Duration;

use futures_util::future::BoxFuture;
use rmcp::model::JsonObject;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::approvals::APPROVALS_TABLE;
use super::change::{self, Change, Check, TypedCall, Undo, next_call, no_undo};
use super::confirm::Verdict;
use super::ddl::parse_integer;
use super::host::{
    Captured, TransferMethod, UpgradeCheckArgs, absolute_directory, capture_offline,
    capture_on_other_server, capture_with_login, connect_to, output_dir, private_bindir,
    private_file, program_in, refuse_beyond_the_limit, short_socket_folder, tail_error,
    upgrade_arguments,
};
use super::leftover_files::{
    UPGRADE_ERRORS, UPGRADE_OUTPUT, UPGRADE_PREFIX, UPGRADE_SOCKETS, note_the_socket_folder,
};
use super::listing::{ListOrChange, Listing, field, is_on, read_objects, text_list};
use super::new_database::call_in_database;
use super::point_in_time::{
    ServerFile, checked_data_directory, free_port, has_running_server, server_file, setting_name,
    shell_quoted, shell_word,
};
use super::write::DryRun;
use super::{AuditFacts, Call, Outcome, Reply, Route, ToolFailure, ToolOutput, route};
use crate::audit::Decision;
use crate::classify::Classification;
use crate::config::{Settings, SslMode};
use crate::error::{Error, PROGRAM_TIMED_OUT, Result};
use crate::render::{quote_identifier, quote_literal, validate_identifier};
use crate::shape::UNTRUSTED_NOTICE;
use crate::tool_specs;

const DESCRIPTION: &str = "Move the whole server to a new major version. plan looks at the server and gives two worked ways, step by step, with the typed call or the command of each step and the checks before: pg_upgrade (fast, both servers stopped) and dump and restore into the new server (the old one keeps running and stays untouched). prepare makes the new, empty data folder with initdb, in the encoding, locale, and checksum state of the old one. run runs pg_upgrade once both servers are stopped; a cancel counts only until pg_upgrade starts, because a half-moved folder is worse than a late answer. transfer copies the roles and every database that is open and no template into the new server that you started, compares both sides, and names what it left out; it gives the stored password only to a server that proves who it is, by SCRAM or a verified certificate. verify checks the server you are connected to: its version against expected_version, extensions, statistics, indexes, and collations. It never starts or stops a server; the plan names those steps with their commands. link and swap give up the old folder, so run asks for confirm there.";

const VERSION_TIMEOUT: Duration = Duration::from_secs(20);
const COUNTED_ROWS_CAP: f64 = 5_000_000.0;
const FIRST_MAJOR_WITH_CHECKSUMS_ON: i32 = 18;
const PLACEHOLDER_BINDIR: &str = "/absolute/path/of/the/new/bin";
const PLACEHOLDER_DATADIR: &str = "/absolute/path/of/the/new/data";
const PLACEHOLDER_OLD_BINDIR: &str = "/absolute/path/of/the/old/bin";
const PLACEHOLDER_OLD_DATADIR: &str = "/absolute/path/of/the/old/data";
const SETTINGS_OF_THE_NEW_SERVER: [&str; 4] = [
    "data_directory",
    "hba_file",
    "ident_file",
    "external_pid_file",
];

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum UpgradeOperation {
    Plan,
    Prepare,
    Run,
    Transfer,
    Verify,
}

impl UpgradeOperation {
    const fn as_str(self) -> &'static str {
        match self {
            Self::Plan => "plan",
            Self::Prepare => "prepare",
            Self::Run => "run",
            Self::Transfer => "transfer",
            Self::Verify => "verify",
        }
    }
}

const fn default_timeout() -> u64 {
    86_400
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct UpgradeArgs {
    pub operation: UpgradeOperation,
    #[serde(default)]
    #[schemars(
        description = "The program folder of the new version; empty takes the one on the PATH."
    )]
    pub new_bindir: String,
    #[serde(default)]
    #[schemars(description = "The new data folder. prepare: a new or empty folder.")]
    pub new_datadir: String,
    #[serde(default)]
    #[schemars(
        description = "The program folder of the old version; empty reads it from the old data folder."
    )]
    pub old_bindir: String,
    #[serde(default)]
    #[schemars(description = "The old data folder; empty asks the connected server.")]
    pub old_datadir: String,
    #[serde(default)]
    #[schemars(
        description = "transfer: the host or socket folder of the new server; empty takes the socket of the server in new_datadir, else the host of the old one."
    )]
    pub new_host: String,
    #[serde(default)]
    #[schemars(
        description = "transfer: the port of the new server; empty reads it from new_datadir."
    )]
    pub new_port: String,
    #[serde(default)]
    #[schemars(
        description = "prepare and run: the first superuser of the old cluster; empty lets prepare find it, and run takes the role that OwnPG signs in as. transfer: the login on the new server."
    )]
    pub user: String,
    #[serde(default)]
    #[schemars(
        description = "verify: the major version that the server has to be, such as 19; empty compares nothing."
    )]
    pub expected_version: String,
    #[serde(default)]
    #[schemars(
        description = "run: how the data files reach the new folder; copy and clone keep the old one usable."
    )]
    pub method: TransferMethod,
    #[serde(default)]
    #[schemars(description = "transfer: only these databases; empty takes every one.")]
    pub databases: Vec<String>,
    #[serde(default)]
    #[schemars(description = "Parallel jobs as text; empty keeps one.")]
    pub jobs: String,
    #[serde(default = "default_timeout")]
    #[schemars(description = "Seconds before one program is killed (default 86400).")]
    pub timeout_seconds: u64,
    #[serde(default)]
    pub dry_run: bool,
    #[serde(default)]
    pub confirm: bool,
}

impl UpgradeArgs {
    fn bindir(&self) -> Result<Option<PathBuf>> {
        let given = self.new_bindir.trim();
        if given.is_empty() {
            return Ok(None);
        }
        private_bindir("new_bindir", absolute_directory("new_bindir", given)?).map(Some)
    }

    fn timeout(&self) -> Duration {
        Duration::from_secs(self.timeout_seconds.clamp(1, 604_800))
    }
}

fn invalid(argument: &str, detail: impl Into<String>) -> Error {
    Error::ArgumentInvalid {
        argument: argument.to_owned(),
        detail: detail.into(),
    }
}

fn or_placeholder<'a>(text: &'a str, placeholder: &'a str) -> &'a str {
    if text.trim().is_empty() {
        placeholder
    } else {
        text.trim()
    }
}

pub(super) fn major_of(version_line: &str) -> Option<i32> {
    version_line
        .split_whitespace()
        .find_map(|word| {
            word.split(|character: char| !character.is_ascii_digit())
                .next()
                .filter(|digits| !digits.is_empty())
        })?
        .parse()
        .ok()
}

fn bindir_of(datadir: &Path) -> Option<PathBuf> {
    let options_text = std::fs::read_to_string(datadir.join("postmaster.opts")).ok()?;
    let program = PathBuf::from(options_text.split(" \"").next()?.trim());
    program
        .parent()
        .filter(|folder| folder.is_absolute() && folder.is_dir())
        .map(Path::to_path_buf)
}

#[cfg(unix)]
fn owner_of(path: &Path) -> Option<u32> {
    use std::os::unix::fs::MetadataExt as _;
    std::fs::metadata(path).ok().map(|held| held.uid())
}

#[cfg(not(unix))]
fn owner_of(_path: &Path) -> Option<u32> {
    None
}

fn is_own_folder(call: &Call, folder: &Path) -> bool {
    let data_dir = &call.settings().paths.data_dir;
    if crate::config::profile::create_private_directory(data_dir).is_err() {
        return false;
    }
    owner_of(folder).is_some_and(|owner| owner_of(data_dir) == Some(owner))
}

#[derive(Debug, Clone, Default)]
struct OldServer {
    major: i32,
    version: String,
    datadir: String,
    bindir: String,
    install_user: String,
    databases: Vec<String>,
    left_out: Vec<LeftOut>,
    row: JsonObject,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct LeftOut {
    name: String,
    is_template: bool,
    is_closed: bool,
    is_invalid: bool,
}

impl LeftOut {
    fn from_row(row: &JsonObject) -> Self {
        Self {
            name: field(row, "name").to_owned(),
            is_template: is_on(row, "is_template"),
            is_closed: is_on(row, "is_closed"),
            is_invalid: is_on(row, "is_invalid"),
        }
    }

    const fn mark(&self) -> &'static str {
        if self.is_invalid {
            "the rest of a drop that was cut off"
        } else if self.is_closed {
            "it takes no connections"
        } else {
            "it is a template"
        }
    }

    fn advice(&self) -> String {
        let name = &self.name;
        if self.is_invalid {
            format!(
                "`{name}` is the rest of a drop that was cut off, and nothing can connect to it: neither way takes it, so drop it first"
            )
        } else if self.is_closed {
            format!(
                "`{name}` takes no connections: pg_upgrade refuses to run while it is there, and transfer leaves it out, so open it, or drop it when nobody needs it"
            )
        } else {
            format!(
                "`{name}` is marked as a template: pg_upgrade takes it along, and transfer leaves it out, so take the mark off before a transfer and set it again on the new server"
            )
        }
    }

    fn remedy_arguments(&self) -> Value {
        if self.is_invalid {
            return json!({"operation": "drop", "name": self.name});
        }
        let mut arguments = json!({"operation": "alter", "name": self.name});
        if let Some(fields) = arguments.as_object_mut() {
            if self.is_closed {
                fields.insert("allow_connections".to_owned(), json!("on"));
            }
            if self.is_template {
                fields.insert("is_template".to_owned(), json!("off"));
            }
        }
        arguments
    }
}

fn shown_left_out(left_out: &[LeftOut]) -> String {
    left_out
        .iter()
        .map(|database| format!("`{}` ({})", database.name, database.mark()))
        .collect::<Vec<_>>()
        .join(", ")
}

impl OldServer {
    fn count_of(&self, name: &str) -> i64 {
        self.row
            .get(name)
            .and_then(Value::as_i64)
            .unwrap_or_default()
    }
}

const SERVER_SQL: &str = "SELECT pg_catalog.current_setting('server_version') AS version, \
     (SELECT s.setting FROM pg_catalog.pg_settings s WHERE s.name = 'data_directory') AS data_directory, \
     (SELECT s.setting FROM pg_catalog.pg_settings s WHERE s.name = 'data_checksums') AS checksums, \
     (SELECT s.setting::bigint FROM pg_catalog.pg_settings s WHERE s.name = 'wal_segment_size') AS wal_segment_size, \
     (SELECT r.rolname::text FROM pg_catalog.pg_roles r WHERE r.oid = 10) AS install_user, \
     (SELECT r.rolsuper FROM pg_catalog.pg_roles r WHERE r.rolname = current_user) AS is_superuser, \
     (SELECT count(*) FROM pg_catalog.pg_prepared_xacts) AS prepared_transactions, \
     (SELECT count(*) FROM pg_catalog.pg_replication_slots s WHERE s.slot_type = 'logical') AS logical_slots, \
     (SELECT count(*) FROM pg_catalog.pg_stat_replication) AS readers, \
     (SELECT coalesce(sum(CASE WHEN pg_catalog.has_database_privilege(d.oid, 'CONNECT') THEN pg_catalog.pg_database_size(d.oid) END), 0)::bigint FROM pg_catalog.pg_database d) AS bytes, \
     (SELECT count(*) FROM pg_catalog.pg_tablespace t WHERE t.spcname NOT LIKE 'pg\\_%') AS tablespaces, \
     (SELECT coalesce(pg_catalog.jsonb_agg(d.datname::text ORDER BY d.datname), '[]') FROM pg_catalog.pg_database d WHERE d.datallowconn AND NOT d.datistemplate AND d.datconnlimit <> -2) AS databases, \
     (SELECT coalesce(pg_catalog.jsonb_agg(pg_catalog.jsonb_build_object('name', d.datname::text, 'is_template', d.datistemplate, 'is_closed', NOT d.datallowconn, 'is_invalid', d.datconnlimit = -2) ORDER BY d.datname), '[]') \
      FROM pg_catalog.pg_database d WHERE d.datname NOT IN ('template0', 'template1') AND (d.datistemplate OR NOT d.datallowconn OR d.datconnlimit = -2)) AS left_out, \
     (SELECT coalesce(pg_catalog.jsonb_agg(b.name ORDER BY b.name), '[]') FROM ( \
       SELECT 'the encoding MULE_INTERNAL of the database ' || pg_catalog.quote_ident(d.datname) AS name FROM pg_catalog.pg_database d WHERE pg_catalog.pg_encoding_to_char(d.encoding) = 'MULE_INTERNAL' \
       UNION ALL SELECT 'the line break in the name of the database ' || pg_catalog.quote_literal(d.datname) FROM pg_catalog.pg_database d WHERE d.datname ~ E'[\\r\\n]' \
       UNION ALL SELECT 'the line break in the name of the role ' || pg_catalog.quote_literal(r.rolname) FROM pg_catalog.pg_roles r WHERE r.rolname ~ E'[\\r\\n]' \
       UNION ALL SELECT 'the line break in the name of the tablespace ' || pg_catalog.quote_literal(t.spcname) FROM pg_catalog.pg_tablespace t WHERE t.spcname ~ E'[\\r\\n]') b) AS blocked_from_19, \
     (SELECT pg_catalog.to_jsonb(d) - 'datacl' FROM pg_catalog.pg_database d WHERE d.datname = 'template0') AS template, \
     (SELECT pg_catalog.pg_encoding_to_char(d.encoding)::text FROM pg_catalog.pg_database d WHERE d.datname = 'template0') AS encoding";

async fn old_server(call: &Call, args: &UpgradeArgs) -> Result<OldServer> {
    let row = read_objects(call, SERVER_SQL, &[])
        .await?
        .into_iter()
        .next()
        .unwrap_or_default();
    let datadir = match args.old_datadir.trim() {
        "" => field(&row, "data_directory").to_owned(),
        given => given.to_owned(),
    };
    let bindir = match args.old_bindir.trim() {
        "" => bindir_of(Path::new(&datadir))
            .map(|folder| folder.display().to_string())
            .unwrap_or_default(),
        given => given.to_owned(),
    };
    Ok(OldServer {
        major: call.engine().features().major(),
        version: field(&row, "version").to_owned(),
        datadir,
        bindir,
        install_user: field(&row, "install_user").to_owned(),
        databases: text_list(&row, "databases"),
        left_out: nested_rows(&row, "left_out")
            .iter()
            .map(LeftOut::from_row)
            .collect(),
        row,
    })
}

fn nested_rows(row: &JsonObject, name: &str) -> Vec<JsonObject> {
    as_rows(
        row.get(name)
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default(),
    )
}

async fn version_in(call: &Call, bindir: Option<&Path>, program: &str) -> Result<(PathBuf, i32)> {
    let path = program_in(call.settings(), bindir, program)?;
    let captured = capture_offline(
        &path,
        &["--version".to_owned()],
        None,
        None,
        VERSION_TIMEOUT,
    )
    .await?;
    let major = major_of(&captured.stdout).ok_or_else(|| tail_error(program, &captured))?;
    Ok((path, major))
}

fn checked(
    name: &str,
    has_passed: bool,
    detail: impl Into<String>,
    next: Option<TypedCall>,
) -> Value {
    let mut check = json!({"check": name, "has_passed": has_passed, "detail": detail.into()});
    if let (Some(fields), Some(next)) = (check.as_object_mut(), next) {
        fields.insert("next".to_owned(), json!(next));
    }
    check
}

async fn missing_extensions(
    call: &Call,
    bindir: Option<&Path>,
    names: &[String],
) -> Option<Vec<String>> {
    let program = program_in(call.settings(), bindir, "pg_config").ok()?;
    let captured = capture_offline(
        &program,
        &["--sharedir".to_owned()],
        None,
        None,
        VERSION_TIMEOUT,
    )
    .await
    .ok()?;
    let folder = PathBuf::from(captured.stdout.trim()).join("extension");
    folder.is_dir().then(|| {
        names
            .iter()
            .filter(|name| !folder.join(format!("{name}.control")).is_file())
            .cloned()
            .collect()
    })
}

const DATABASE_SQL: &str = "SELECT (SELECT coalesce(pg_catalog.jsonb_agg(e.extname::text ORDER BY e.extname), '[]') FROM pg_catalog.pg_extension e) AS extensions, \
     (SELECT coalesce(pg_catalog.jsonb_agg(c.oid::pg_catalog.regclass::text || '.' || a.attname ORDER BY 1), '[]') \
      FROM pg_catalog.pg_attribute a JOIN pg_catalog.pg_class c ON c.oid = a.attrelid JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace \
      JOIN pg_catalog.pg_type t ON t.oid = a.atttypid \
      WHERE a.attnum > 0 AND NOT a.attisdropped AND c.relkind IN ('r', 'm', 'i') AND n.nspname NOT LIKE 'pg\\_%' AND n.nspname <> 'information_schema' \
      AND t.typnamespace = 'pg_catalog'::pg_catalog.regnamespace \
      AND t.typname IN ('regcollation', 'regconfig', 'regdictionary', 'regnamespace', 'regoper', 'regoperator', 'regproc', 'regprocedure')) AS columns, \
     (SELECT coalesce(pg_catalog.jsonb_agg(DISTINCT x.indexrelid::pg_catalog.regclass::text), '[]') FROM pg_catalog.pg_index x \
      CROSS JOIN LATERAL pg_catalog.unnest(x.indclass::pg_catalog.oid[]) AS k(class) JOIN pg_catalog.pg_opclass o ON o.oid = k.class \
      WHERE o.opcname IN ('gist_inet_ops', 'gist_cidr_ops')) AS address_indexes, \
     (SELECT coalesce(pg_catalog.jsonb_agg(s.subname::text ORDER BY s.subname), '[]') FROM pg_catalog.pg_subscription s \
      JOIN pg_catalog.pg_database d ON d.oid = s.subdbid WHERE d.datname = pg_catalog.current_database()) AS subscriptions";

async fn checks_before(
    call: &Call,
    old_server: &OldServer,
    bindir: Option<&Path>,
) -> (Vec<Value>, Option<i32>) {
    let mut checks = Vec::new();
    let new = version_in(call, bindir, "pg_upgrade").await;
    let has_programs = matches!(&new, Ok((_, major)) if *major > old_server.major);
    checks.push(match &new {
        Ok((path, major)) => checked(
            "programs of the new version",
            has_programs,
            if has_programs {
                format!("{} is of PostgreSQL {major}", path.display())
            } else {
                format!(
                    "{} is of PostgreSQL {major}, and the server runs {}; install the newer version and name its folder in new_bindir",
                    path.display(),
                    old_server.major
                )
            },
            None,
        ),
        Err(error) => checked(
            "programs of the new version",
            false,
            format!("{error}; install the new version and name its folder in new_bindir"),
            None,
        ),
    });
    let mut extensions: Vec<String> = Vec::new();
    let mut columns: Vec<String> = Vec::new();
    let mut unread_databases: Vec<String> = Vec::new();
    let mut subscriptions: Vec<String> = Vec::new();
    let mut blocked_from_19 = text_list(&old_server.row, "blocked_from_19");
    for database in &old_server.databases {
        let rows = match call_in_database(call, database).await {
            Ok(database_call) => read_objects(&database_call, DATABASE_SQL, &[]).await,
            Err(error) => Err(error),
        };
        let Some(row) = rows.ok().and_then(|rows| rows.into_iter().next()) else {
            unread_databases.push(database.clone());
            continue;
        };
        subscriptions.extend(
            text_list(&row, "subscriptions")
                .into_iter()
                .map(|name| format!("{database}: {name}")),
        );
        blocked_from_19.extend(
            text_list(&row, "address_indexes")
                .into_iter()
                .map(|index| format!("the index {index} in {database}, whose inet or cidr class of btree_gist misses rows")),
        );
        extensions.extend(text_list(&row, "extensions"));
        columns.extend(
            text_list(&row, "columns")
                .into_iter()
                .map(|column| format!("{database}: {column}")),
        );
    }
    extensions.sort();
    extensions.dedup();
    if has_programs {
        checks.push(match missing_extensions(call, bindir, &extensions).await {
            Some(missing) if missing.is_empty() => checked(
                "extensions",
                true,
                format!("the new version has the files of {}", extensions.join(", ")),
                None,
            ),
            Some(missing) => checked(
                "extensions",
                false,
                format!(
                    "install these extensions for the new version first: {}",
                    missing.join(", ")
                ),
                None,
            ),
            None => checked(
                "extensions",
                true,
                format!(
                    "pg_config of the new version is not here, so look yourself that it has {}",
                    extensions.join(", ")
                ),
                None,
            ),
        });
    }
    let prepared = old_server.count_of("prepared_transactions");
    checks.push(checked(
        "prepared transactions",
        prepared == 0,
        if prepared == 0 {
            "there is none".to_owned()
        } else {
            format!("{prepared} prepared transaction(s) are open, and neither way takes them along; in the database of each one, send COMMIT PREPARED 'gid' or ROLLBACK PREPARED 'gid' with pg_run_write")
        },
        next_call(
            call,
            tool_specs::PG_RUN_QUERY.name,
            json!({"sql": "SELECT gid, database, owner, prepared FROM pg_catalog.pg_prepared_xacts ORDER BY prepared"}),
            "see their names, their databases, and who made them",
        )
        .filter(|_| prepared > 0),
    ));
    checks.push(checked(
        "columns that pg_upgrade cannot move",
        columns.is_empty(),
        if columns.is_empty() {
            "no column has such a type".to_owned()
        } else {
            format!(
                "change the type of these columns to text, or take the way with dump and restore: {}",
                columns.join(", ")
            )
        },
        None,
    ));
    if old_server.major < 19 && matches!(&new, Ok((_, major)) if *major >= 19) {
        checks.push(checked(
            "what PostgreSQL 19 no longer takes",
            blocked_from_19.is_empty(),
            if blocked_from_19.is_empty() {
                "nothing here uses it; after the move, rebuild the indexes over full text search, pg_trgm, and fuzzystrmatch in each database whose locale comes from ICU or from PostgreSQL itself".to_owned()
            } else {
                format!("change these first: {}", blocked_from_19.join("; "))
            },
            None,
        ));
    }
    let slots = old_server.count_of("logical_slots");
    let are_slots_kept = slots == 0 || old_server.major >= 17;
    checks.push(checked(
        "logical replication slots",
        are_slots_kept,
        match (slots, are_slots_kept) {
            (0, _) => "there is none".to_owned(),
            (_, true) => format!("pg_upgrade keeps the {slots} slot(s); dump and restore does not"),
            _ => format!("neither way keeps the {slots} slot(s) of this version; make them again on the new server and refresh their subscriptions"),
        },
        next_call(
            call,
            tool_specs::PG_REPLICATION_SLOT.name,
            json!({"operation": "list"}),
            "see the slots",
        )
        .filter(|_| slots > 0),
    ));
    if !subscriptions.is_empty() {
        checks.push(checked(
            "subscriptions",
            true,
            format!(
                "dump and restore brings these subscriptions over switched off, so that two servers never follow with one slot, and pg_upgrade to 16 or older does the same: {}. After the move, switch each one off here, then send pg_subscription enable on the new server; the operation after names the calls",
                subscriptions.join(", ")
            ),
            None,
        ));
    }
    let is_here =
        !old_server.datadir.is_empty() && is_own_folder(call, Path::new(&old_server.datadir));
    checks.push(checked(
        "who can run it",
        is_here,
        if is_here {
            format!("OwnPG runs as the owner of {}, so it can run pg_upgrade itself", old_server.datadir)
        } else if old_server.datadir.is_empty() {
            "this role may not read data_directory; name it in old_datadir, or let a member of pg_read_all_settings connect".to_owned()
        } else {
            format!(
                "{} is not on this host or belongs to another user; that user runs prepare and run, and transfer works from here",
                old_server.datadir
            )
        },
        None,
    ));
    if !unread_databases.is_empty() {
        checks.push(checked(
            "databases that could not be read",
            false,
            unread_databases.join(", "),
            None,
        ));
    }
    checks.extend(old_server.left_out.iter().map(|database| {
        checked(
            "database that a transfer leaves out",
            false,
            database.advice(),
            next_call(
                call,
                tool_specs::PG_DATABASE.name,
                database.remedy_arguments(),
                "lets the move take this database, or removes what cannot move",
            ),
        )
    }));
    let connected_user = call.engine().details().user;
    checks.extend(check_of_the_superuser(
        &old_server.install_user,
        &connected_user,
    ));
    let new_major = new.ok().map(|(_, major)| major).filter(|_| has_programs);
    (checks, new_major)
}

fn check_of_the_superuser(install_user: &str, connected_user: &str) -> Option<Value> {
    (!install_user.is_empty() && install_user != connected_user).then(|| {
        checked(
            "who pg_upgrade signs in as",
            false,
            format!(
                "pg_upgrade works only as `{install_user}`, the first superuser of the cluster, and OwnPG signs in as `{connected_user}`: the calls below name `{install_user}`, and pg_hba.conf of both folders has to let that role in over the local socket without a password"
            ),
            None,
        )
    })
}

fn tool_step(what: &str, call: Option<TypedCall>, otherwise: &str) -> Value {
    match call {
        Some(call) => json!({"done_by": "tool", "step": what, "call": call}),
        None => json!({"done_by": "user", "step": what, "command": otherwise}),
    }
}

fn user_step(what: &str, command: &str) -> Value {
    json!({"done_by": "user", "step": what, "command": command})
}

struct UpgradePaths {
    old_bindir: String,
    old_datadir: String,
    new_bindir: String,
    new_datadir: String,
    port: String,
    method: TransferMethod,
    user: String,
}

impl UpgradePaths {
    fn program(&self, name: &str) -> String {
        shell_quoted(&format!("{}/{name}", self.new_bindir))
    }

    fn start_new(&self, options: &str) -> String {
        let data_folder = shell_quoted(&self.new_datadir);
        format!(
            "{} -D {data_folder} {options}-l {data_folder}/server.log -w start",
            self.program("pg_ctl")
        )
    }

    fn stop_old(&self) -> String {
        format!(
            "{} -D {} -m fast -w stop",
            shell_quoted(&format!("{}/pg_ctl", self.old_bindir)),
            shell_quoted(&self.old_datadir)
        )
    }
}

fn with_operation(mut arguments: Value, operation: &str) -> Value {
    if let Some(fields) = arguments.as_object_mut() {
        fields.insert("operation".to_owned(), json!(operation));
    }
    arguments
}

fn verify_arguments(new_major: Option<i32>) -> Value {
    let mut arguments = json!({"operation": "verify"});
    if let (Some(fields), Some(major)) = (arguments.as_object_mut(), new_major) {
        fields.insert("expected_version".to_owned(), json!(major.to_string()));
    }
    arguments
}

fn worked_ways(
    call: &Call,
    paths: &UpgradePaths,
    is_own_folder: bool,
    new_major: Option<i32>,
) -> Vec<Value> {
    let upgrade = |arguments: Value, reason: &str| {
        next_call(call, tool_specs::PG_UPGRADE.name, arguments, reason)
    };
    let mut first_steps = Vec::new();
    if new_major.is_none() {
        first_steps.push(user_step(
            "install the new version beside the old one, with the package manager that installed the old one",
            "",
        ));
    }
    let prepare = tool_step(
        "make the new, empty data folder",
        upgrade(
            json!({"operation": "prepare", "new_bindir": paths.new_bindir, "new_datadir": paths.new_datadir}),
            "initdb with the encoding, locale, and checksum state of the old server",
        )
        .filter(|_| is_own_folder),
        &format!(
            "as the owner of {}: {} -D {}",
            paths.old_datadir,
            paths.program("initdb"),
            shell_quoted(&paths.new_datadir)
        ),
    );
    let folders = json!({
        "old_bindir": paths.old_bindir, "new_bindir": paths.new_bindir,
        "old_datadir": paths.old_datadir, "new_datadir": paths.new_datadir, "method": paths.method,
        "user": paths.user
    });
    let command_line = format!(
        "{} -U {} -b {} -B {} -d {} -D {}{}",
        paths.program("pg_upgrade"),
        shell_quoted(&paths.user),
        shell_quoted(&paths.old_bindir),
        shell_quoted(&paths.new_bindir),
        shell_quoted(&paths.old_datadir),
        shell_quoted(&paths.new_datadir),
        paths
            .method
            .flag_name()
            .map(|flag_name| format!(" {flag_name}"))
            .unwrap_or_default()
    );
    let run = with_operation(folders.clone(), "run");
    let verify = || {
        tool_step(
            "check the new server",
            upgrade(
                verify_arguments(new_major),
                "the version, extensions, statistics, indexes, and collations of the new server",
            ),
            "ownpg serve on the new server, then pg_upgrade verify",
        )
    };
    let connect = user_step(
        "connect OwnPG to the new server",
        "when the new server has another port, set it with --port, OWNPG_PORT, or `port` in the profile; then reconnect the MCP server, or restart `ownpg serve --http`",
    );
    let settings = user_step(
        "carry your own settings over to the new data folder",
        &format!(
            "compare postgresql.conf, postgresql.auto.conf, pg_hba.conf, and pg_ident.conf in {} with those in {}",
            shell_quoted(&paths.old_datadir),
            shell_quoted(&paths.new_datadir)
        ),
    );
    let delete_old_server =
        |command: String| user_step("when all is well, delete the old server", &command);
    let mut in_place = first_steps.clone();
    in_place.extend([
        prepare.clone(),
        tool_step(
            "check both folders while the old server still runs",
            next_call(
                call,
                tool_specs::PG_UPGRADE_CHECK.name,
                {
                    let mut check = folders.clone();
                    if let Some(fields) = check.as_object_mut() {
                        fields.insert("new_port".to_owned(), json!(paths.port));
                    }
                    check
                },
                "pg_upgrade --check changes nothing",
            )
            .filter(|_| is_own_folder),
            &format!("{command_line} --check"),
        ),
        user_step(
            "stop the applications and the old server; when a service manager runs it, stop its service instead",
            &paths.stop_old(),
        ),
        tool_step(
            "run pg_upgrade",
            upgrade(run, "moves every database into the new folder")
                .filter(|_| is_own_folder && call.settings().mode.value.allows_writes()),
            &command_line,
        ),
        settings.clone(),
        user_step(
            "start the new server on the port of the old one, or its service",
            &paths.start_new(""),
        ),
        connect.clone(),
        verify(),
        delete_old_server(
            "delete_old_cluster.sh in the folder that the run step names, or remove the package of the old version"
                .to_owned(),
        ),
    ]);
    let mut by_dump = first_steps;
    by_dump.extend([
        prepare,
        settings,
        user_step(
            "start the new server beside the old one",
            &paths.start_new(&format!("-o '-p {}' ", paths.port)),
        ),
        user_step(
            "stop the applications from writing, so that nothing is lost between the copy and the switch",
            "",
        ),
        tool_step(
            "copy the roles and every database, and compare both sides",
            upgrade(
                json!({"operation": "transfer", "new_bindir": paths.new_bindir, "new_datadir": paths.new_datadir, "new_port": paths.port}),
                "the old server stays as it is",
            )
            .filter(|_| call.settings().mode.value.allows_writes()),
            &format!(
                "{} | {} -p {} postgres",
                paths.program("pg_dumpall"),
                paths.program("psql"),
                paths.port
            ),
        ),
        user_step(
            "stop the old server, then give the new one its port, or point the applications at the new port",
            &paths.stop_old(),
        ),
        connect,
        verify(),
        delete_old_server(format!("delete {} by hand", shell_quoted(&paths.old_datadir))),
    ]);
    vec![
        json!({
            "way": "pg_upgrade",
            "good_for": "a large server on this host; minutes of downtime, almost none with method link, clone, or swap",
            "undo": if matches!(paths.method, TransferMethod::Link | TransferMethod::Swap) {
                "once the new server has started, the old folder cannot be used again"
            } else {
                "start the old server again; its folder is not changed"
            },
            "steps": in_place
        }),
        json!({
            "way": "dump_and_restore",
            "good_for": "a move to another host, encoding, or locale, or a server whose files you cannot reach",
            "undo": "keep using the old server; nothing in it is changed",
            "steps": by_dump
        }),
    ]
}

fn numbered(ways: &[Value]) -> String {
    let mut text = String::new();
    for way in ways {
        text.push_str(&format!(
            "way: {} ({})\n",
            way["way"].as_str().unwrap_or_default(),
            way["good_for"].as_str().unwrap_or_default()
        ));
        for (count_of, step) in way["steps"].as_array().into_iter().flatten().enumerate() {
            let how = match step.get("call") {
                Some(call) => format!(
                    "{} {}",
                    call["tool"].as_str().unwrap_or_default(),
                    call["arguments"]
                ),
                None => step["command"].as_str().unwrap_or_default().to_owned(),
            };
            text.push_str(&format!(
                "  {}. [{}] {}: {how}\n",
                count_of.saturating_add(1),
                step["done_by"].as_str().unwrap_or_default(),
                step["step"].as_str().unwrap_or_default()
            ));
        }
    }
    text
}

fn checks_text(checks: &[Value]) -> String {
    checks
        .iter()
        .map(|check| {
            format!(
                "{}: {} ({})\n",
                if check["has_passed"] == true {
                    "ok"
                } else {
                    "look"
                },
                check["check"].as_str().unwrap_or_default(),
                check["detail"].as_str().unwrap_or_default()
            )
        })
        .collect()
}

fn as_rows(documents: Vec<Value>) -> Vec<JsonObject> {
    documents
        .into_iter()
        .filter_map(|document| document.as_object().cloned())
        .collect()
}

fn listed(
    kind: &'static str,
    operation: &str,
    rows: Vec<Value>,
    notes: Vec<String>,
    mut text: String,
) -> Outcome {
    for note in &notes {
        text.push_str(&format!("note: {note}\n"));
    }
    let listed = Listing {
        kind,
        row_count: rows.len(),
        rows: as_rows(rows),
        notes,
        notice: UNTRUSTED_NOTICE,
    };
    Ok(ToolOutput::structured(&listed, text)?
        .with_facts(AuditFacts {
            operation: Some(operation.to_owned()),
            row_count: Some(listed.row_count as u64),
            ..AuditFacts::default()
        })
        .into())
}

async fn plan(call: &Call, args: &UpgradeArgs) -> Outcome {
    let source_server = old_server(call, args).await?;
    let bindir = args.bindir()?;
    let (mut checks, new_major) = checks_before(call, &source_server, bindir.as_deref()).await;
    let found_bindir = match &bindir {
        Some(folder) => folder.display().to_string(),
        None if new_major.is_some() => program_in(call.settings(), None, "pg_upgrade")
            .ok()
            .and_then(|path| path.parent().map(|folder| folder.display().to_string()))
            .unwrap_or_default(),
        None => String::new(),
    };
    let paths = UpgradePaths {
        old_bindir: or_placeholder(&source_server.bindir, PLACEHOLDER_OLD_BINDIR).to_owned(),
        old_datadir: or_placeholder(&source_server.datadir, PLACEHOLDER_OLD_DATADIR).to_owned(),
        new_bindir: or_placeholder(&found_bindir, PLACEHOLDER_BINDIR).to_owned(),
        new_datadir: or_placeholder(&args.new_datadir, PLACEHOLDER_DATADIR).to_owned(),
        port: free_port(&args.new_port)?.to_string(),
        method: args.method,
        user: or_placeholder(
            &args.user,
            or_placeholder(&source_server.install_user, "postgres"),
        )
        .to_owned(),
    };
    let is_own_folder =
        !source_server.datadir.is_empty() && is_own_folder(call, Path::new(&source_server.datadir));
    let ways = worked_ways(call, &paths, is_own_folder, new_major);
    let mut notes = vec![format!(
        "the server runs PostgreSQL {} with {} database(s) and {} MB",
        source_server.version,
        source_server.databases.len(),
        source_server.count_of("bytes") >> 20
    )];
    if source_server.count_of("readers") > 0 {
        notes.push("standbys or other readers follow this server; they do not move along, so make them again from the new server".to_owned());
    }
    if source_server.count_of("tablespaces") > 0 {
        notes.push(
            "the tablespaces keep their folders; both versions can use one folder at the same time"
                .to_owned(),
        );
    }
    if source_server.row.get("is_superuser") != Some(&Value::Bool(true)) {
        notes.push(format!(
            "both ways need a superuser; connect as {}",
            or_placeholder(&source_server.install_user, "the install user")
        ));
    }
    let text = format!("{}{}", checks_text(&checks), numbered(&ways));
    checks.extend(ways);
    listed("upgrade plan", "plan", checks, notes, text)
}

async fn gate(
    call: &Call,
    args: &UpgradeArgs,
    command: &str,
    reason: Option<String>,
) -> std::result::Result<std::result::Result<AuditFacts, Reply>, ToolFailure> {
    let classification: Classification =
        super::host::synthetic_classification(tool_specs::PG_UPGRADE.name, command, reason);
    let facts = AuditFacts {
        operation: Some(args.operation.as_str().to_owned()),
        statement_class: Some("host".to_owned()),
        statement_hash: Some(classification.fingerprint.clone()),
        statement: Some(crate::shape::cut_graphemes(
            command,
            crate::audit::SHORT_STATEMENT_CAP,
        )),
        ..AuditFacts::default()
    };
    if args.dry_run {
        let dry_run = DryRun {
            dry_run: true,
            sql: command.to_owned(),
            kind: classification.kind.clone(),
            class: "host".to_owned(),
            destructive_reason: classification.destructive_reason.clone(),
            cascade_targets: Vec::new(),
            fingerprint: classification.fingerprint.clone(),
            notice: UNTRUSTED_NOTICE,
        };
        let text = format!("dry run: nothing ran\n{command}\n");
        return Ok(Err(ToolOutput::structured(&dry_run, text)?
            .with_facts(AuditFacts {
                decision: Some(Decision::DryRun),
                ..facts
            })
            .into()));
    }
    Ok(
        match call.context.gate.check(
            call,
            tool_specs::PG_UPGRADE.name,
            &classification,
            args.confirm,
            true,
        )? {
            Verdict::Proceed(decision) => Ok(AuditFacts {
                decision: Some(decision),
                ..facts
            }),
            Verdict::Ask(result) => Err(Reply::InputRequired(*result)),
        },
    )
}

struct FinishedOperation {
    operation: UpgradeOperation,
    changed: String,
    check: Check,
    undo: Undo,
    next: Vec<Option<TypedCall>>,
    notes: Vec<String>,
    details: Value,
}

fn finished_reply(done: FinishedOperation, facts: AuditFacts) -> Outcome {
    let change = Change {
        operation: done.operation.as_str().to_owned(),
        changed: done.changed,
        statements: Vec::new(),
        check: done.check,
        undo: done.undo,
        next_calls: done.next.into_iter().flatten().collect(),
        notes: done.notes,
        details: done.details.as_object().cloned().unwrap_or_default(),
        notice: UNTRUSTED_NOTICE,
    };
    let text = change.render();
    Ok(ToolOutput::structured(&change, text)?
        .with_facts(facts)
        .into())
}

fn initdb_arguments(
    old_server: &OldServer,
    new_major: i32,
    data_folder: &Path,
    user: &str,
) -> Vec<String> {
    let template = old_server
        .row
        .get("template")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    let mut arguments = vec![
        format!("--pgdata={}", data_folder.display()),
        format!("--username={user}"),
        format!("--encoding={}", field(&old_server.row, "encoding")),
        format!("--lc-collate={}", field(&template, "datcollate")),
        format!("--lc-ctype={}", field(&template, "datctype")),
        "--auth-local=peer".to_owned(),
        "--auth-host=scram-sha-256".to_owned(),
        "--no-instructions".to_owned(),
    ];
    let locale = match field(&template, "datlocale") {
        "" => field(&template, "daticulocale"),
        named => named,
    };
    match field(&template, "datlocprovider") {
        "i" => arguments.extend([
            "--locale-provider=icu".to_owned(),
            format!("--icu-locale={locale}"),
        ]),
        "b" => arguments.extend([
            "--locale-provider=builtin".to_owned(),
            format!("--builtin-locale={locale}"),
        ]),
        _ => {}
    }
    let segment = old_server.count_of("wal_segment_size") >> 20;
    if segment > 0 {
        arguments.push(format!("--wal-segsize={segment}"));
    }
    if field(&old_server.row, "checksums") == "on" {
        arguments.push("--data-checksums".to_owned());
    } else if new_major >= FIRST_MAJOR_WITH_CHECKSUMS_ON {
        arguments.push("--no-data-checksums".to_owned());
    }
    arguments
}

fn allow_os_user(
    data_folder: &Path,
    install_user: &str,
    os_user: Option<&str>,
) -> Result<Vec<String>> {
    let Some(os_user) = os_user.filter(|name| *name != install_user) else {
        return Ok(Vec::new());
    };
    let unwritable = |path: &Path| {
        let path = path.to_path_buf();
        move |source| Error::ConfigUnwritable { path, source }
    };
    let quoted = |name: &str| format!("\"{}\"", name.replace('"', "\"\""));
    let hba = data_folder.join("pg_hba.conf");
    let text = std::fs::read_to_string(&hba).map_err(|source| Error::ConfigUnreadable {
        path: hba.clone(),
        source,
    })?;
    let text: String = text
        .lines()
        .map(|line| {
            if line.starts_with("local") && line.trim_end().ends_with("peer") {
                format!("{} map=ownpg\n", line.trim_end())
            } else {
                format!("{line}\n")
            }
        })
        .collect();
    std::fs::write(&hba, text).map_err(unwritable(&hba))?;
    let ident_path = data_folder.join("pg_ident.conf");
    let mut ident_text = match std::fs::read_to_string(&ident_path) {
        Ok(text) => text,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(source) => {
            return Err(Error::ConfigUnreadable {
                path: ident_path,
                source,
            });
        }
    };
    ident_text.push_str(&format!(
        "ownpg {} {}\nownpg /^(.*)$ \\1\n",
        quoted(os_user),
        quoted(install_user)
    ));
    std::fs::write(&ident_path, ident_text).map_err(unwritable(&ident_path))?;
    Ok(vec![format!(
        "the operating system user {os_user} may sign in as {install_user} over the local socket, by the map `ownpg` in pg_ident.conf"
    )])
}

fn os_user(owned_folder: &Path) -> Option<String> {
    ["USER", "LOGNAME"]
        .iter()
        .filter_map(|name| std::env::var(name).ok())
        .find(|name| !name.is_empty())
        .or_else(|| {
            let accounts = std::fs::read_to_string("/etc/passwd").ok()?;
            account_name(&accounts, owner_of(owned_folder)?)
        })
}

fn account_name(accounts: &str, id: u32) -> Option<String> {
    accounts.lines().find_map(|line| {
        let mut fields = line.split(':');
        let name = fields.next()?;
        (fields.nth(1)?.parse::<u32>().ok()? == id).then(|| name.to_owned())
    })
}

async fn prepare(call: &Call, args: &UpgradeArgs) -> Outcome {
    let bindir = args.bindir()?;
    let (initdb, new_major) = version_in(call, bindir.as_deref(), "initdb").await?;
    let source_server = old_server(call, args).await?;
    if new_major < source_server.major {
        return Err(invalid(
            "new_bindir",
            format!(
                "{} is of PostgreSQL {new_major}, older than the server ({}); name the folder of the new version",
                initdb.display(),
                source_server.major
            ),
        )
        .into());
    }
    if args.new_datadir.trim().is_empty() {
        return Err(invalid("new_datadir", "name the new or empty folder to prepare").into());
    }
    let data_folder = checked_data_directory(&args.new_datadir).map_err(|error| match error {
        Error::ArgumentInvalid { detail, .. } => invalid("new_datadir", detail),
        other => other,
    })?;
    let user = match args.user.trim() {
        "" => or_placeholder(&source_server.install_user, "postgres").to_owned(),
        given => given.to_owned(),
    };
    validate_identifier("user", &user)?;
    let mut arguments = initdb_arguments(&source_server, new_major, &data_folder, &user);
    let command = format!("{} {}", initdb.display(), arguments.join(" "));
    let facts = match gate(call, args, &command, None).await? {
        Ok(facts) => facts,
        Err(reply) => return Ok(reply),
    };
    let password = call
        .settings()
        .connection
        .password
        .as_ref()
        .map(|password| password.value.expose().to_owned());
    let mut notes = Vec::new();
    let password_file = match password {
        Some(password) if call.engine().details().user == user => {
            let file = private_file(
                call,
                super::leftover_files::INITDB_PREFIX,
                &format!("{password}\n"),
            )?;
            arguments.push(format!("--pwfile={}", file.path().display()));
            notes.push(format!(
                "{user} has the same password in the new cluster as in the connected one"
            ));
            Some(file)
        }
        _ => None,
    };
    let captured = capture_offline(
        &initdb,
        &arguments,
        None,
        Some(&call.cancel),
        args.timeout(),
    )
    .await?;
    drop(password_file);
    if captured.exit_code != Some(0) {
        return Err(ToolFailure::from(tail_error("initdb", &captured)).with_facts(facts));
    }
    notes.extend(allow_os_user(
        &data_folder,
        &user,
        os_user(&data_folder).as_deref(),
    )?);
    notes.push("nothing was started".to_owned());
    let written_version =
        std::fs::read_to_string(data_folder.join("PG_VERSION")).unwrap_or_default();
    let new_bindir = initdb
        .parent()
        .map(|folder| folder.display().to_string())
        .unwrap_or_default();
    finished_reply(
        FinishedOperation {
            operation: args.operation,
            changed: format!(
                "made the empty data folder {} for PostgreSQL {new_major}",
                data_folder.display()
            ),
            check: Check {
                has_passed: written_version.trim() == new_major.to_string(),
                detail: format!(
                    "{} holds PG_VERSION {}",
                    data_folder.display(),
                    written_version.trim()
                ),
            },
            undo: no_undo(format!(
                "it changed no database; delete {} when it is not needed",
                data_folder.display()
            )),
            next: vec![
                next_call(
                    call,
                    tool_specs::PG_UPGRADE_CHECK.name,
                    json!({
                        "old_bindir": or_placeholder(&source_server.bindir, PLACEHOLDER_OLD_BINDIR),
                        "new_bindir": new_bindir,
                        "old_datadir": or_placeholder(&source_server.datadir, PLACEHOLDER_OLD_DATADIR),
                        "new_datadir": data_folder.display().to_string(), "new_port": free_port("")?.to_string(), "method": args.method, "user": user
                    }),
                    "check the way with pg_upgrade",
                ),
                next_call(
                    call,
                    tool_specs::PG_UPGRADE.name,
                    json!({"operation": "plan", "new_bindir": new_bindir, "new_datadir": data_folder.display().to_string(), "method": args.method}),
                    "see the steps that follow",
                ),
            ],
            notes,
            details: json!({"data_directory": data_folder.display().to_string(), "version": new_major}),
        },
        facts,
    )
}

fn stopped_folder(argument: &str, folder: &str, bindir: &str) -> Result<PathBuf> {
    let path = absolute_directory(argument, folder)?;
    let detail = match server_file(&path) {
        ServerFile::None => return Ok(path),
        ServerFile::Running => format!(
            "a server runs in {}, and pg_upgrade needs both stopped; stop its service, or run: {}",
            path.display(),
            stop_command(bindir, &path)
        ),
        ServerFile::LeftBehind => format!(
            "the server in {} did not stop cleanly, because its postmaster.pid is still there and no such process runs; pg_upgrade needs a clean stop, so start this server once, which repairs it, and stop it: {} and then {}",
            path.display(),
            start_command(bindir, &path),
            stop_command(bindir, &path)
        ),
    };
    Err(invalid(argument, detail))
}

fn start_command(bindir: &str, folder: &Path) -> String {
    let folder = folder.display().to_string();
    format!(
        "{} -D {} -l {} -w start",
        shell_word(&format!("{bindir}/pg_ctl")),
        shell_word(&folder),
        shell_word(&format!("{folder}/server.log"))
    )
}

fn stop_command(bindir: &str, folder: &Path) -> String {
    format!(
        "{} -D {} -m fast -w stop",
        shell_word(&format!("{bindir}/pg_ctl")),
        shell_word(&folder.display().to_string())
    )
}

pub(super) fn servers_still_running<'a>(
    paths: impl IntoIterator<Item = (&'a Path, &'a str)>,
) -> Option<String> {
    let running_servers: Vec<String> = paths
        .into_iter()
        .filter(|(folder, _)| has_running_server(folder))
        .map(|(folder, bindir)| {
            format!(
                "{} (stop it with {})",
                folder.display(),
                stop_command(bindir, folder)
            )
        })
        .collect();
    (!running_servers.is_empty()).then(|| {
        format!(
            "A server that pg_upgrade started still runs in {}. Stop it before the next try.",
            running_servers.join(" and in ")
        )
    })
}

fn own_settings(folder: &Path) -> (Vec<String>, Option<String>) {
    let mut names: Vec<String> = Vec::new();
    let mut unread = Vec::new();
    for file in ["postgresql.conf", "postgresql.auto.conf"] {
        match std::fs::read_to_string(folder.join(file)) {
            Ok(text) => names.extend(
                text.lines()
                    .filter_map(setting_name)
                    .filter(|name| !SETTINGS_OF_THE_NEW_SERVER.contains(&name.as_str())),
            ),
            Err(error) => unread.push(format!("{file} ({error})")),
        }
    }
    names.sort();
    names.dedup();
    let note = (!unread.is_empty()).then(|| {
        format!(
            "details.settings_of_the_old_server is not complete, because the old folder gave no {}; carry over the settings of the real file by hand",
            unread.join(" and no ")
        )
    });
    (names, note)
}

fn upgrade_undo(method: TransferMethod, old_folder: &str) -> Undo {
    no_undo(match method {
        TransferMethod::Copy | TransferMethod::Clone | TransferMethod::CopyFileRange => format!(
            "the old folder was not changed: stop the new server, start the old one in {old_folder} again, and delete the new folder"
        ),
        TransferMethod::Link => format!(
            "until the new server starts, take the ending .old off {old_folder}/global/pg_control and start the old one; after that the old folder is unsafe to use"
        ),
        TransferMethod::Swap => {
            "swap moved the files out of the old folder, so only a backup brings the old server back"
                .to_owned()
        }
    })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ControlFile {
    Present,
    Renamed,
    Missing,
}

impl ControlFile {
    fn of(folder: &Path) -> Self {
        let place = folder.join("global");
        if place.join("pg_control").is_file() {
            Self::Present
        } else if place.join("pg_control.old").is_file() {
            Self::Renamed
        } else {
            Self::Missing
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum NewFolder {
    Unused,
    Used,
    Gone,
}

impl NewFolder {
    fn after(folder: &Path, output: &str) -> Self {
        if !folder.join("PG_VERSION").is_file() {
            Self::Gone
        } else if output.contains("Performing Upgrade") {
            Self::Used
        } else {
            Self::Unused
        }
    }
}

fn steps_after_a_failed_run(
    method: TransferMethod,
    control: ControlFile,
    new: NewFolder,
    old_bindir: &str,
    folders: (&Path, &Path),
) -> Vec<String> {
    let (old_folder, new_folder) = folders;
    let control_path = format!("{}/global/pg_control", old_folder.display());
    let rename = format!(
        "`mv {} {}`",
        shell_word(&format!("{control_path}.old")),
        shell_word(&control_path)
    );
    let mut steps = vec![match (control, method) {
        (ControlFile::Present, _) => {
            "the old server is whole, because pg_upgrade had not begun with its files".to_owned()
        }
        (ControlFile::Renamed, TransferMethod::Link) => format!(
            "the old server is whole, because the new one never started; pg_upgrade only took its name off the control file, so put it back with {rename}"
        ),
        (ControlFile::Renamed, TransferMethod::Swap) => {
            "do not start the old server as it is, because swap had begun to move its files out; bring its folder back from a backup first".to_owned()
        }
        (
            ControlFile::Renamed,
            TransferMethod::Copy | TransferMethod::Clone | TransferMethod::CopyFileRange,
        ) => format!(
            "global/pg_control of the old server has the ending .old from an earlier run with link or swap; put it back with {rename} only when that run was one with link and its new server never started, else bring the folder back from a backup"
        ),
        (ControlFile::Missing, _) => {
            "the old folder has no global/pg_control, so it is not whole; bring it back from a backup".to_owned()
        }
    }];
    if new == NewFolder::Unused {
        steps.push(
            "the new folder is still empty and can be used again: remove the reason of the failure, then send the same run again while both servers are stopped".to_owned(),
        );
        return steps;
    }
    if new == NewFolder::Used {
        steps.push(format!(
            "delete the new folder {}, because pg_upgrade needs an empty one",
            new_folder.display()
        ));
    }
    steps.push(format!(
        "start the old server, which prepare reads: {}",
        start_command(old_bindir, old_folder)
    ));
    steps.push(format!(
        "send prepare for {}, remove the reason of the failure, stop the old server with {}, and send the same run again",
        new_folder.display(),
        stop_command(old_bindir, old_folder)
    ));
    steps
}

fn numbered_steps(steps: &[String]) -> String {
    let listed: Vec<String> = steps
        .iter()
        .enumerate()
        .map(|(position, step)| format!("{}. {step}.", position.saturating_add(1)))
        .collect();
    format!("The way back and on: {}", listed.join(" "))
}

fn status_of_a_failed_run(captured: &Captured, lines: &[String], logs: &Path) -> String {
    let code = match captured.exit_code {
        Some(code) => format!("code {code}"),
        None if captured.timed_out => {
            format!("no code: {PROGRAM_TIMED_OUT}, in the middle of its work")
        }
        None => "a signal".to_owned(),
    };
    let start = lines.len().saturating_sub(6);
    let last_lines: Vec<&str> = lines.iter().skip(start).map(String::as_str).collect();
    format!(
        "{code}; {}; the logs are in {}",
        last_lines.join(" / "),
        logs.display()
    )
}

async fn run(call: &Call, args: &UpgradeArgs) -> Outcome {
    let bindir = args.bindir()?;
    let (program, new_major) = version_in(call, bindir.as_deref(), "pg_upgrade").await?;
    let old_datadir = match args.old_datadir.trim() {
        "" => old_server(call, args)
            .await
            .map(|old_folder| old_folder.datadir)
            .unwrap_or_default(),
        given => given.to_owned(),
    };
    if old_datadir.is_empty() {
        return Err(invalid(
            "old_datadir",
            "the old server is stopped or keeps its folder to itself, so name the folder here",
        )
        .into());
    }
    let old_bindir = match args.old_bindir.trim() {
        "" => bindir_of(Path::new(&old_datadir))
            .map(|folder| folder.display().to_string())
            .ok_or_else(|| {
                invalid(
                    "old_bindir",
                    "it could not be read from postmaster.opts; name the folder",
                )
            })?,
        given => given.to_owned(),
    };
    let old_folder = stopped_folder("old_datadir", &old_datadir, &old_bindir)?;
    let new_bindir = program
        .parent()
        .map(|folder| folder.display().to_string())
        .unwrap_or_default();
    let new_folder = stopped_folder("new_datadir", &args.new_datadir, &new_bindir)?;
    let user = match args.user.trim() {
        "" => call.engine().details().user,
        given => given.to_owned(),
    };
    let mut arguments = upgrade_arguments(
        call.settings(),
        &UpgradeCheckArgs {
            old_bindir: old_bindir.clone(),
            new_bindir: new_bindir.clone(),
            old_datadir: old_folder.display().to_string(),
            new_datadir: new_folder.display().to_string(),
            old_port: String::new(),
            new_port: String::new(),
            user: user.clone(),
            method: args.method,
            jobs: args.jobs.clone(),
            timeout_seconds: args.timeout_seconds,
            dry_run: args.dry_run,
        },
        &user,
    )?;
    let command = format!("{} {}", program.display(), arguments.join(" "));
    let reason = matches!(args.method, TransferMethod::Link | TransferMethod::Swap).then(|| {
        format!(
            "with this method the old server in {} cannot be used again once the new one has started",
            old_folder.display()
        )
    });
    let facts = match gate(call, args, &command, reason).await? {
        Ok(facts) => facts,
        Err(reply) => return Ok(reply),
    };
    let work = output_dir(call).await?.join(format!(
        "{UPGRADE_PREFIX}{new_major}-{}",
        time::OffsetDateTime::now_utc().unix_timestamp()
    ));
    crate::config::profile::create_private_directory(&work).map_err(|source| {
        Error::ConfigUnwritable {
            path: work.clone(),
            source,
        }
    })?;
    let sockets = if cfg!(windows) {
        None
    } else {
        Some(short_socket_folder()?)
    };
    if let Some(folder) = &sockets {
        note_the_socket_folder(&work, folder.path()).map_err(|source| Error::ConfigUnwritable {
            path: work.clone(),
            source,
        })?;
    }
    arguments.extend(
        sockets
            .iter()
            .map(|folder| format!("--socketdir={}", folder.path().display())),
    );
    if call.cancel.is_cancelled() {
        return Err(Error::CallCancelled.into());
    }
    let captured =
        capture_with_login(call, &program, &arguments, &work, sockets, args.timeout()).await?;
    let output = if captured.stdout.trim().is_empty() {
        &captured.stderr
    } else {
        &captured.stdout
    };
    let lines = super::tail_lines(output, 40);
    if captured.exit_code != Some(0) {
        let logs = Some(new_folder.join("pg_upgrade_output.d"))
            .filter(|logs| logs.is_dir())
            .unwrap_or(work);
        let new_state = NewFolder::after(&new_folder, &captured.stdout);
        let mut failure = ToolFailure::from(Error::SubprocessFailed {
            program: "pg_upgrade".to_owned(),
            status: status_of_a_failed_run(&captured, &lines, &logs),
        })
        .with_facts(facts);
        if let Some(note) = servers_still_running([
            (old_folder.as_path(), old_bindir.as_str()),
            (new_folder.as_path(), new_bindir.as_str()),
        ]) {
            failure = failure.with_note(note);
        }
        let steps = steps_after_a_failed_run(
            args.method,
            ControlFile::of(&old_folder),
            new_state,
            &old_bindir,
            (&old_folder, &new_folder),
        );
        let again = json!({
            "new_bindir": new_bindir, "new_datadir": new_folder.display().to_string(), "user": user,
            "old_bindir": old_bindir, "old_datadir": old_folder.display().to_string(), "method": args.method
        });
        let (operation, reason) = if new_state == NewFolder::Unused {
            (
                "run",
                "the same run again, once the reason of the failure is gone",
            )
        } else {
            (
                "prepare",
                "makes the new folder again, once the old one is deleted and the old server runs",
            )
        };
        let next = next_call(
            call,
            tool_specs::PG_UPGRADE.name,
            with_operation(again, operation),
            reason,
        )
        .and_then(|typed| serde_json::to_value(typed).ok());
        return Err(failure
            .with_note(numbered_steps(&steps))
            .with_next_calls(next.into_iter().collect()));
    }
    let mut scripts: Vec<String> = std::fs::read_dir(&work)
        .into_iter()
        .flatten()
        .filter_map(std::result::Result::ok)
        .filter(|directory_entry| {
            let name = directory_entry.file_name();
            name != UPGRADE_OUTPUT && name != UPGRADE_ERRORS && name != UPGRADE_SOCKETS
        })
        .map(|directory_entry| directory_entry.path().display().to_string())
        .collect();
    scripts.sort();
    let (old_settings, unread_settings) = own_settings(&old_folder);
    let data_folder = shell_word(&new_folder.display().to_string());
    let pg_ctl = shell_word(&format!("{new_bindir}/pg_ctl"));
    finished_reply(
        FinishedOperation {
            operation: args.operation,
            changed: format!(
                "moved the server in {} to PostgreSQL {new_major} in {}",
                old_folder.display(),
                new_folder.display()
            ),
            check: Check {
                has_passed: captured.stdout.contains("Upgrade Complete"),
                detail: "pg_upgrade ended without an error and says Upgrade Complete".to_owned(),
            },
            undo: upgrade_undo(args.method, &old_folder.display().to_string()),
            next: vec![next_call(
                call,
                tool_specs::PG_UPGRADE.name,
                verify_arguments(Some(new_major)),
                "check the new server once you started it and connected OwnPG to it",
            )],
            notes: [
                "nothing was started: carry over your settings (details.settings_of_the_old_server names them), pg_hba.conf, and pg_ident.conf, because the new folder lets in only what prepare wrote; then start the new server with details.commands.start, or its service".to_owned(),
                "run each .sql file of details.files with psql on the new server; delete_old_cluster.sh removes the old one when all is well".to_owned(),
            ]
            .into_iter()
            .chain(unread_settings)
            .collect(),
            details: json!({
                "commands": {
                    "start": format!("{pg_ctl} -D {data_folder} -l {data_folder}/server.log -w start"),
                    "stop": format!("{pg_ctl} -D {data_folder} -m fast -w stop"),
                },
                "files": scripts,
                "settings_of_the_old_server": old_settings,
                "output": lines,
            }),
        },
        facts,
    )
}

struct NewServer<'a> {
    call: &'a Call,
    bindir: Option<PathBuf>,
    variables: Vec<(&'static str, String)>,
    timeout: Duration,
}

impl NewServer<'_> {
    fn port(&self) -> &str {
        self.variables
            .iter()
            .find(|(name, _)| *name == "PGPORT")
            .map_or("", |(_, port)| port.as_str())
    }

    async fn program(&self, name: &str, arguments: &[String], is_new: bool) -> Result<Captured> {
        let path = program_in(self.call.settings(), self.bindir.as_deref(), name)?;
        let variables: &[(&str, String)] = if is_new { &self.variables } else { &[] };
        capture_on_other_server(self.call, &path, arguments, variables, None, self.timeout).await
    }

    async fn succeeds(&self, name: &str, arguments: &[String], is_new: bool) -> Result<Captured> {
        let captured = self.program(name, arguments, is_new).await?;
        if captured.exit_code == Some(0) {
            Ok(captured)
        } else {
            Err(tail_error(name, &captured))
        }
    }

    async fn sql(&self, database: &str, sql: &str) -> Result<String> {
        let arguments = psql_arguments(database, &format!("--command={sql}"), true);
        let captured = self.succeeds("psql", &arguments, true).await?;
        Ok(captured.stdout.trim().to_owned())
    }
}

fn psql_arguments(database: &str, what: &str, should_stop_at_error: bool) -> Vec<String> {
    vec![
        connect_to(database),
        "--no-psqlrc".to_owned(),
        "--no-password".to_owned(),
        "--no-align".to_owned(),
        "--tuples-only".to_owned(),
        "--quiet".to_owned(),
        format!("--set=ON_ERROR_STOP={}", u8::from(should_stop_at_error)),
        what.to_owned(),
    ]
}

const IDENTITY_SQL: &str = "SELECT pg_catalog.pg_postmaster_start_time()::text || ' ' || pg_catalog.current_setting('port')";

const HELD_IN_THE_TABLES: [(&str, &str); 3] = [
    (
        "index(es)",
        "pg_catalog.pg_index i JOIN pg_catalog.pg_class c ON c.oid = i.indrelid AND i.indisvalid AND i.indisready AND c.relkind IN ('r', 'm')",
    ),
    (
        "constraint(s)",
        "pg_catalog.pg_constraint k JOIN pg_catalog.pg_class c ON c.oid = k.conrelid AND k.conparentid = 0 AND k.contype IN ('c', 'f', 'p', 'u', 'x')",
    ),
    (
        "trigger(s)",
        "pg_catalog.pg_trigger t JOIN pg_catalog.pg_class c ON c.oid = t.tgrelid AND NOT t.tgisinternal AND NOT c.relispartition",
    ),
];

fn count_sql(has_rows: bool) -> String {
    let own = format!(
        "n.nspname NOT LIKE 'pg\\_%' AND n.nspname <> 'information_schema' AND c.relname <> {} AND NOT EXISTS (SELECT 1 FROM pg_catalog.pg_depend d WHERE d.classid = 'pg_catalog.pg_class'::pg_catalog.regclass AND d.objid = c.oid AND d.deptype = 'e')",
        quote_literal(APPROVALS_TABLE)
    );
    let held_in_the_tables: String = HELD_IN_THE_TABLES
        .iter()
        .map(|(name, source)| {
            format!(
                " || ', ' || (SELECT count(*) FROM {source} JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace WHERE {own})::text || ' {name}'"
            )
        })
        .collect();
    let rows = if has_rows {
        "(pg_catalog.regexp_match(pg_catalog.query_to_xml(pg_catalog.format('SELECT count(*) AS c FROM ONLY %I.%I', n.nspname, c.relname), false, true, '')::text, '<c>([0-9]+)</c>'))[1]::bigint"
    } else {
        "0::bigint"
    };
    format!(
        "SELECT count(*)::text || ' table(s)' || CASE WHEN {has_rows} THEN ' and ' || coalesce(sum(held.rows), 0)::text || ' row(s)' ELSE ', whose rows were not counted' END{held_in_the_tables} FROM (SELECT {rows} AS rows FROM pg_catalog.pg_class c JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace WHERE c.relkind = 'r' AND {own}) held"
    )
}

const ESTIMATE_SQL: &str = "SELECT coalesce(sum(greatest(c.reltuples, 0)), 0)::text FROM pg_catalog.pg_class c JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace WHERE c.relkind = 'r' AND n.nspname NOT LIKE 'pg\\_%'";

fn running_server_address(folder: &Path) -> Option<(String, String)> {
    let text = std::fs::read_to_string(folder.join("postmaster.pid")).ok()?;
    let mut lines = text.lines().skip(3).map(|line| line.trim().to_owned());
    let port = lines.next()?;
    Some((port, lines.next().unwrap_or_default()))
}

fn new_server_variables(args: &UpgradeArgs) -> Result<Vec<(&'static str, String)>> {
    let folder = args.new_datadir.trim();
    let running = if folder.is_empty() {
        None
    } else {
        running_server_address(&absolute_directory("new_datadir", folder)?)
    };
    let (found_port, socket_folder) = running.unwrap_or_default();
    let given_host = args.new_host.trim();
    let host = if given_host.is_empty() {
        socket_folder.as_str()
    } else {
        given_host
    };
    let given_port = args.new_port.trim();
    let port = if given_port.is_empty() {
        found_port.as_str()
    } else {
        given_port
    };
    let port = parse_integer("new_port", port)?
        .filter(|port| (1..=65_535).contains(port))
        .ok_or_else(|| {
            invalid(
                "new_port",
                "transfer needs the new server running: start it with the command of plan, then name its folder in new_datadir, or its port here",
            )
        })?;
    let mut variables = vec![("PGPORT", port.to_string())];
    if !host.is_empty() {
        if host.contains(char::is_whitespace) || host.contains(['=', '\'', '"', ',']) {
            return Err(invalid(
                "new_host",
                "use one host name, address, or socket folder",
            ));
        }
        variables.push(("PGHOST", host.to_owned()));
        let is_loopback = host.starts_with('/')
            || host.eq_ignore_ascii_case("localhost")
            || host
                .parse::<std::net::IpAddr>()
                .is_ok_and(|address| address.is_loopback());
        if is_loopback {
            variables.push(("PGSSLMODE", "prefer".to_owned()));
            variables.push(("PGCHANNELBINDING", "prefer".to_owned()));
        }
    }
    let user = args.user.trim();
    if !user.is_empty() {
        validate_identifier("user", user)?;
        variables.push(("PGUSER", user.to_owned()));
    }
    Ok(variables)
}

const FIRST_MAJOR_THAT_REFUSES_METHODS: i32 = 16;
const NO_BARE_PASSWORD: &str = "!password,!md5";
const METHOD_REFUSED: &str = "authentication method requirement";

fn has_proven_itself(settings: &Settings, variables: &[(&'static str, String)]) -> bool {
    let is_replaced = variables.iter().any(|(name, _)| *name == "PGSSLMODE");
    !is_replaced && settings.connection.sslmode.value == SslMode::VerifyFull
}

fn password_rule(has_proof: bool, client_major: i32) -> Option<(&'static str, String)> {
    if has_proof {
        None
    } else if client_major >= FIRST_MAJOR_THAT_REFUSES_METHODS {
        Some(("PGREQUIREAUTH", NO_BARE_PASSWORD.to_owned()))
    } else {
        Some(("PGPASSFILE", String::new()))
    }
}

fn dump_arguments(database: &str, folder: &Path, jobs: i64) -> Vec<String> {
    vec![
        connect_to(database),
        "--format=directory".to_owned(),
        "--no-password".to_owned(),
        format!("--exclude-table=*.{APPROVALS_TABLE}"),
        format!("--jobs={jobs}"),
        format!("--file={}", folder.display()),
    ]
}

fn restore_arguments(is_maintenance: bool, folder: &Path, jobs: i64) -> Vec<String> {
    let mut arguments = vec!["--dbname=postgres".to_owned(), "--no-password".to_owned()];
    if is_maintenance {
        arguments.push("--single-transaction".to_owned());
    } else {
        arguments.extend([
            "--exit-on-error".to_owned(),
            format!("--jobs={jobs}"),
            "--create".to_owned(),
        ]);
    }
    arguments.extend(["--".to_owned(), folder.display().to_string()]);
    arguments
}

const SHOWN_ROLE_ERRORS: usize = 20;

fn unexpected_role_errors(stderr: &str) -> Vec<String> {
    let mut errors: Vec<String> = stderr
        .lines()
        .filter(|line| line.contains("ERROR:") && !line.contains("already exists"))
        .map(|line| {
            line.split_once("ERROR:")
                .map_or(line, |(_, message)| message)
                .trim()
                .to_owned()
        })
        .collect();
    let hidden = errors.len().saturating_sub(SHOWN_ROLE_ERRORS);
    if hidden > 0 {
        errors.truncate(SHOWN_ROLE_ERRORS);
        errors.push(format!("{hidden} more error(s) of this kind"));
    }
    errors
}

async fn copy_roles(new: &NewServer<'_>, folder: &Path) -> Result<Vec<String>> {
    let file = folder.join("roles.sql");
    let arguments = |has_passwords: bool| {
        let mut arguments = vec![
            "--globals-only".to_owned(),
            "--no-password".to_owned(),
            format!("--file={}", file.display()),
        ];
        if !has_passwords {
            arguments.push("--no-role-passwords".to_owned());
        }
        arguments
    };
    let mut notes = Vec::new();
    if new
        .program("pg_dumpall", &arguments(true), false)
        .await?
        .exit_code
        != Some(0)
    {
        new.succeeds("pg_dumpall", &arguments(false), false).await?;
        notes.push("only a superuser reads the password hashes, so the roles came without passwords; set each one with pg_role".to_owned());
    }
    let what = format!("--file={}", file.display());
    let loaded = new
        .program("psql", &psql_arguments("postgres", &what, false), true)
        .await?;
    if loaded.exit_code != Some(0) {
        return Err(tail_error("psql", &loaded));
    }
    notes.extend(
        unexpected_role_errors(&loaded.stderr)
            .into_iter()
            .map(|error| format!("a role or tablespace did not come over: {error}")),
    );
    Ok(notes)
}

async fn compare_row_counts(new: &NewServer<'_>, database: &str) -> Result<Value> {
    let source_call = call_in_database(new.call, database).await?;
    let estimate = change::fetch_text(&source_call, ESTIMATE_SQL, "")
        .await?
        .and_then(|text| text.parse::<f64>().ok())
        .unwrap_or_default();
    let are_rows_counted = estimate <= COUNTED_ROWS_CAP;
    let sql = count_sql(are_rows_counted);
    let old_counts = change::fetch_text(&source_call, &sql, "")
        .await?
        .unwrap_or_default();
    let new_counts = new.sql(database, &sql).await?;
    Ok(json!({
        "database": database, "old_counts": old_counts, "new_counts": new_counts,
        "is_same": old_counts == new_counts, "are_rows_counted": are_rows_counted
    }))
}

const FINISHED_MOVES_FILE: &str = "moved-databases.json";
const KEPT_MOVES: usize = 1_000;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct FinishedMove {
    server: String,
    oid: String,
    database: String,
}

fn finished_moves(data_dir: &Path) -> Vec<FinishedMove> {
    let path = data_dir.join(FINISHED_MOVES_FILE);
    let bytes = match std::fs::read(&path) {
        Ok(bytes) => bytes,
        Err(error) => {
            if error.kind() != std::io::ErrorKind::NotFound {
                tracing::warn!(%error, path = %path.display(), "the list of the moved databases could not be read");
            }
            return Vec::new();
        }
    };
    serde_json::from_slice(&bytes).unwrap_or_else(|error| {
        tracing::warn!(%error, path = %path.display(), "the list of the moved databases is damaged, so no database counts as moved");
        Vec::new()
    })
}

fn note_finished_move(data_dir: &Path, finished: FinishedMove) -> Result<()> {
    crate::config::profile::create_private_directory(data_dir).map_err(|source| {
        Error::ConfigUnwritable {
            path: data_dir.to_path_buf(),
            source,
        }
    })?;
    let mut moves = finished_moves(data_dir);
    if moves.contains(&finished) {
        return Ok(());
    }
    let beyond = moves.len().saturating_add(1).saturating_sub(KEPT_MOVES);
    moves.drain(..beyond);
    moves.push(finished);
    super::write_private_json(
        &data_dir.join(FINISHED_MOVES_FILE),
        &moves,
        "list of the moved databases",
    )
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
struct DatabasesThere {
    server: String,
    oids: BTreeMap<String, String>,
}

impl DatabasesThere {
    async fn read(new: &NewServer<'_>) -> Result<Self> {
        let text = new.sql("postgres", DATABASES_THERE_SQL).await?;
        serde_json::from_str(&text).map_err(|error| Error::ProtocolFailed {
            detail: format!("the databases of the new server could not be read: {error}"),
        })
    }

    fn finished_move(&self, database: &str) -> Option<FinishedMove> {
        Some(FinishedMove {
            server: self.server.clone(),
            oid: self.oids.get(database)?.clone(),
            database: database.to_owned(),
        })
    }
}

const DATABASES_THERE_SQL: &str = "SELECT pg_catalog.jsonb_build_object('server', (SELECT s.system_identifier::text FROM pg_catalog.pg_control_system() s), \
     'oids', (SELECT pg_catalog.jsonb_object_agg(d.datname::text, d.oid::text) FROM pg_catalog.pg_database d))::text";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Standing {
    ToMove,
    Moved,
    Unfinished,
    Changed,
}

const fn standing(
    is_there: bool,
    is_one_transaction: bool,
    is_noted_as_finished: bool,
    is_same: bool,
) -> Standing {
    if !is_there {
        Standing::ToMove
    } else if !is_noted_as_finished && !is_one_transaction {
        Standing::Unfinished
    } else if is_same {
        Standing::Moved
    } else {
        Standing::Changed
    }
}

fn refused_copies(unfinished: &[String], changed: &[String], port: &str) -> Option<String> {
    let mut parts = Vec::new();
    if !unfinished.is_empty() {
        parts.push(format!(
            "the new server has {} already, and OwnPG has no note that the copy was finished, as after a transfer that was cut off, so rows, indexes, or constraints can be missing",
            unfinished.join(", ")
        ));
    }
    if !changed.is_empty() {
        parts.push(format!(
            "the new server has {} already, and it does not hold the same as here",
            changed.join(", ")
        ));
    }
    if parts.is_empty() {
        return None;
    }
    let mut named = unfinished.iter().chain(changed);
    let has_postgres = named.any(|name| name == "postgres");
    if unfinished
        .iter()
        .chain(changed)
        .any(|name| name != "postgres")
    {
        parts.push(format!(
            "drop it there, with `dropdb` or DROP DATABASE on port {port}"
        ));
    }
    if has_postgres {
        parts.push(format!(
            "the database postgres stays, so drop only what lies in it on port {port}"
        ));
    }
    parts.push(
        "then send the same call again, or name the other databases in `databases`".to_owned(),
    );
    Some(parts.join("; "))
}

struct UnmovedDatabase {
    error: Error,
    is_over: bool,
    left: String,
}

impl From<Error> for UnmovedDatabase {
    fn from(error: Error) -> Self {
        Self {
            error,
            is_over: false,
            left: "nothing of it was left on the new server".to_owned(),
        }
    }
}

impl UnmovedDatabase {
    fn status(&self, database: &str, over_already: &[&str]) -> String {
        let over_already = if over_already.is_empty() {
            "no other database is over yet".to_owned()
        } else {
            format!("over already: {}", over_already.join(", "))
        };
        let start = if self.is_over {
            format!("the database `{database}` came over whole, and a step after it failed")
        } else {
            format!("the database `{database}` did not come over")
        };
        format!(
            "{start}: {}; {over_already}; {}, and the old server is unchanged, so fix the reason and send the same call again; what is over already is left alone",
            self.error, self.left
        )
    }
}

async fn finish_the_copy(new: &NewServer<'_>, database: &str) -> Result<Value> {
    new.sql(database, "ANALYZE").await?;
    compare_row_counts(new, database).await
}

async fn move_database(
    new: &NewServer<'_>,
    database: &str,
    folder: &Path,
    jobs: i64,
) -> std::result::Result<(Value, Option<String>), UnmovedDatabase> {
    const MADE_BY_ANOTHER: &str = "a database of that name was made there in the meantime, not by this call, and it was left alone";
    let dump_folder = folder.join("database");
    let is_maintenance = database == "postgres";
    new.succeeds(
        "pg_dump",
        &dump_arguments(database, &dump_folder, jobs),
        false,
    )
    .await?;
    let is_there = !is_maintenance && DatabasesThere::read(new).await?.oids.contains_key(database);
    let restored = if is_there {
        Err(invalid("databases", MADE_BY_ANOTHER))
    } else {
        new.succeeds(
            "pg_restore",
            &restore_arguments(is_maintenance, &dump_folder, jobs),
            true,
        )
        .await
        .map(drop)
    };
    let shown_folder = dump_folder.display().to_string();
    let removed = super::off_the_runtime(move || std::fs::remove_dir_all(&dump_folder)).await?;
    if let Err(error) = removed {
        crate::notices::failing_outside(
            crate::notices::FILE_SWEEP
                .report("a temporary dump with the rows of a moved database could not be removed")
                .because(&format!("{shown_folder}: {error}")),
        );
    }
    if let Err(error) = restored {
        if is_maintenance {
            return Err(error.into());
        }
        if is_there || was_made_by_another(&error, database) {
            return Err(UnmovedDatabase {
                error,
                is_over: false,
                left: MADE_BY_ANOTHER.to_owned(),
            });
        }
        let sql = format!(
            "DROP DATABASE IF EXISTS {} WITH (FORCE)",
            quote_identifier(database)
        );
        let dropped = crate::engine::outside_the_call(new.sql("postgres", &sql)).await;
        return Err(match dropped {
            Ok(_) => error.into(),
            Err(drop_error) => UnmovedDatabase {
                error,
                is_over: false,
                left: format!(
                    "a half filled database `{database}` is still on the new server, because it could not be dropped ({drop_error}), so drop it there first"
                ),
            },
        });
    }
    let noted = match DatabasesThere::read(new).await {
        Ok(there) => there.finished_move(database).map_or(Ok(()), |finished| {
            note_finished_move(&new.call.settings().paths.data_dir, finished)
        }),
        Err(error) => Err(error),
    };
    let note = noted.err().map(|error| {
        format!(
            "`{database}` came over whole, and OwnPG could not note that ({error}), so the same call asks to drop it on the new server first"
        )
    });
    match finish_the_copy(new, database).await {
        Ok(counts) => Ok((counts, note)),
        Err(error) => Err(UnmovedDatabase {
            error,
            is_over: true,
            left: note.unwrap_or_else(|| "its copy on the new server stays".to_owned()),
        }),
    }
}

fn was_made_by_another(error: &Error, database: &str) -> bool {
    error
        .to_string()
        .contains(&format!("database \"{database}\" already exists"))
}

struct TransferPlan {
    to_move: Vec<String>,
    already_moved: Vec<Value>,
    left_out: Vec<LeftOut>,
}

fn wanted_databases(source_server: &OldServer, given: &[String]) -> Result<Vec<String>> {
    if given.is_empty() {
        return Ok(source_server.databases.clone());
    }
    let mut wanted: Vec<String> = Vec::new();
    for name in given {
        if let Some(left_out) = source_server
            .left_out
            .iter()
            .find(|left_out| left_out.name == *name)
        {
            return Err(invalid("databases", left_out.advice()));
        }
        if !source_server.databases.contains(name) {
            return Err(invalid(
                "databases",
                format!(
                    "there is no database `{name}`; the server has {}",
                    source_server.databases.join(", ")
                ),
            ));
        }
        if !wanted.contains(name) {
            wanted.push(name.clone());
        }
    }
    Ok(wanted)
}

async fn databases_to_move(
    call: &Call,
    args: &UpgradeArgs,
    new: &NewServer<'_>,
) -> Result<TransferPlan> {
    let source_server = old_server(call, args).await?;
    let there = DatabasesThere::read(new).await?;
    let moves = finished_moves(&call.settings().paths.data_dir);
    let mut plan = TransferPlan {
        to_move: Vec::new(),
        already_moved: Vec::new(),
        left_out: Vec::new(),
    };
    let (mut unfinished, mut changed) = (Vec::new(), Vec::new());
    for name in wanted_databases(&source_server, &args.databases)? {
        let is_maintenance = name == "postgres";
        let is_there = if is_maintenance {
            new.sql("postgres", HOLDS_SOMETHING_SQL).await? == "true"
        } else {
            there.oids.contains_key(&name)
        };
        let is_noted = there
            .finished_move(&name)
            .is_some_and(|finished| moves.contains(&finished));
        let counts = if is_there && (is_maintenance || is_noted) {
            compare_row_counts(new, &name).await?
        } else {
            Value::Null
        };
        let is_same = counts.get("is_same") == Some(&Value::Bool(true));
        match standing(is_there, is_maintenance, is_noted, is_same) {
            Standing::ToMove => plan.to_move.push(name),
            Standing::Moved => plan.already_moved.push(counts),
            Standing::Unfinished => unfinished.push(name),
            Standing::Changed => changed.push(name),
        }
    }
    if let Some(detail) = refused_copies(&unfinished, &changed, new.port()) {
        return Err(invalid("databases", detail));
    }
    if args.databases.is_empty() {
        plan.left_out = source_server.left_out;
    }
    Ok(plan)
}

const HOLDS_SOMETHING_SQL: &str = "SELECT (EXISTS (SELECT 1 FROM pg_catalog.pg_class c JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace WHERE n.nspname NOT LIKE 'pg\\_%' AND n.nspname <> 'information_schema' AND NOT EXISTS (SELECT 1 FROM pg_catalog.pg_depend d WHERE d.classid = 'pg_catalog.pg_class'::pg_catalog.regclass AND d.objid = c.oid AND d.deptype = 'e')) \
     OR EXISTS (SELECT 1 FROM pg_catalog.pg_namespace n WHERE n.nspname NOT LIKE 'pg\\_%' AND n.nspname NOT IN ('information_schema', 'public')))::text";

fn sign_in_failure(error: Error, args: &UpgradeArgs, client_major: i32) -> Error {
    match error {
        Error::SubprocessFailed { program, status } if status.contains(METHOD_REFUSED) => {
            Error::SubprocessFailed {
                program,
                status: format!(
                    "{status}; that form hands the password to a server that has not proven who it is, so nothing was sent: on the new server set `password_encryption = 'scram-sha-256'`, set the password of the role again, and use `scram-sha-256` in pg_hba.conf, or connect with sslmode verify-full, or send new_datadir when it runs on this host"
                ),
            }
        }
        Error::SubprocessFailed { program, status }
            if client_major < FIRST_MAJOR_THAT_REFUSES_METHODS
                && status.contains("no password supplied") =>
        {
            Error::SubprocessFailed {
                program,
                status: format!(
                    "{status}; the programs of PostgreSQL {client_major} cannot check that the new server proves who it is, so the stored password was not sent: name the programs of 16 or newer in new_bindir, connect with sslmode verify-full, or send new_datadir when it runs on this host"
                ),
            }
        }
        Error::SubprocessFailed { program, status }
            if !args.user.trim().is_empty() && status.contains("no password supplied") =>
        {
            Error::SubprocessFailed {
                program,
                status: format!(
                    "{status}; the stored password belongs to the role that OwnPG connects as and is not tried for `{}`: leave `user` out and give that role the same password on the new server, or send new_datadir when it runs on this host",
                    args.user.trim()
                ),
            }
        }
        Error::SubprocessFailed { program, status }
            if args.new_datadir.trim().is_empty()
                && args.new_host.trim().is_empty()
                && (status.contains("password") || status.contains("authentication")) =>
        {
            Error::SubprocessFailed {
                program,
                status: format!(
                    "{status}; send new_datadir as well when the new server runs on this host, so the sign-in goes over its local socket and needs no password"
                ),
            }
        }
        other => other,
    }
}

fn check_of_the_transfer(moved_databases: &[Value], left_out: &[LeftOut]) -> Check {
    let named = |field_name: &str| -> Vec<&str> {
        moved_databases
            .iter()
            .filter(|row| row[field_name] != true)
            .filter_map(|row| row["database"].as_str())
            .collect()
    };
    let (different_databases, uncounted_databases) = (named("is_same"), named("are_rows_counted"));
    let mut parts = vec![if different_databases.is_empty() {
        format!(
            "{} database(s) hold the same on both servers, by the number of their tables, rows, indexes, constraints, and triggers",
            moved_databases.len()
        )
    } else {
        format!("the counts differ in {}", different_databases.join(", "))
    }];
    if !uncounted_databases.is_empty() {
        parts.push(format!(
            "the rows of {} were not counted, because there are millions of them",
            uncounted_databases.join(", ")
        ));
    }
    if !left_out.is_empty() {
        parts.push(format!(
            "not copied, and lost with the old server: {}",
            shown_left_out(left_out)
        ));
    }
    Check {
        has_passed: different_databases.is_empty() && left_out.is_empty(),
        detail: parts.join("; "),
    }
}

async fn transfer(call: &Call, args: &UpgradeArgs) -> Outcome {
    refuse_beyond_the_limit(call.settings())?;
    let bindir = args.bindir()?;
    let mut variables = new_server_variables(args)?;
    let (_, client_major) = version_in(call, bindir.as_deref(), "psql").await?;
    variables.extend(password_rule(
        has_proven_itself(call.settings(), &variables),
        client_major,
    ));
    let new = NewServer {
        call,
        bindir,
        variables,
        timeout: args.timeout(),
    };
    let jobs = parse_integer("jobs", &args.jobs)?.unwrap_or(1).clamp(1, 64);
    let new_version = new
        .sql(
            "postgres",
            "SELECT pg_catalog.current_setting('server_version_num')",
        )
        .await
        .map_err(|error| sign_in_failure(error, args, client_major))?;
    let new_major = new_version
        .parse::<i32>()
        .unwrap_or_default()
        .div_euclid(10_000);
    let old_major = call.engine().features().major();
    if new_major < old_major {
        return Err(invalid(
            "new_port",
            format!(
                "the server there runs PostgreSQL {new_major}, older than this one ({old_major})"
            ),
        )
        .into());
    }
    let old_identity = change::fetch_text(call, IDENTITY_SQL, "")
        .await?
        .unwrap_or_default();
    let new_identity = new.sql("postgres", IDENTITY_SQL).await?;
    if old_identity == new_identity {
        return Err(invalid(
            "new_port",
            "this is the server you are connected to; start the new one on a port of its own and name that",
        )
        .into());
    }
    let TransferPlan {
        to_move: databases,
        already_moved,
        left_out,
    } = databases_to_move(call, args, &new).await?;
    let shown = Path::new("PRIVATE_TEMPORARY_FOLDER");
    let mut commands = vec![
        "pg_dumpall --globals-only (old server)".to_owned(),
        "psql --file=roles.sql (new server)".to_owned(),
    ];
    for database in &databases {
        commands.push(format!(
            "pg_dump {} (old server)",
            dump_arguments(database, shown, jobs).join(" ")
        ));
        commands.push(format!(
            "pg_restore {} (new server)",
            restore_arguments(database == "postgres", shown, jobs).join(" ")
        ));
        commands.push(format!("ANALYZE in {database} (new server)"));
    }
    if !left_out.is_empty() {
        commands.push(format!("not copied: {}", shown_left_out(&left_out)));
    }
    let facts = match gate(call, args, &commands.join("\n"), None).await? {
        Ok(facts) => facts,
        Err(reply) => return Ok(reply),
    };
    let failed = |error: Error| ToolFailure::from(error).with_facts(facts.clone());
    let output_folder = output_dir(call).await?;
    let folder = tempfile::Builder::new()
        .prefix(super::leftover_files::TRANSFER_PREFIX)
        .tempdir_in(&output_folder)
        .map_err(|source| {
            failed(Error::ConfigUnwritable {
                path: output_folder.clone(),
                source,
            })
        })?;
    let _in_use = super::leftover_files::mark_in_use(folder.path());
    let mut notes = copy_roles(&new, folder.path()).await.map_err(failed)?;
    if super::masking::may_hide_something(call) {
        notes.push("masking rules are set; the new server holds the real values, and the rules of this OwnPG cover the same columns there".to_owned());
    }
    if !already_moved.is_empty() {
        notes.push(format!(
            "over already from an earlier transfer, with the same content, and left alone: {}",
            already_moved
                .iter()
                .filter_map(|row| row.get("database").and_then(Value::as_str))
                .collect::<Vec<_>>()
                .join(", ")
        ));
    }
    let mut moved_databases: Vec<Value> = already_moved;
    for database in &databases {
        match move_database(&new, database, folder.path(), jobs).await {
            Ok((counts, note)) => {
                moved_databases.push(counts);
                notes.extend(note);
            }
            Err(unmoved) => {
                let names: Vec<&str> = moved_databases
                    .iter()
                    .filter_map(|row| row["database"].as_str())
                    .collect();
                let failure = failed(Error::SubprocessFailed {
                    program: "transfer".to_owned(),
                    status: unmoved.status(database, &names),
                });
                return Err(failure);
            }
        }
    }
    notes.push(format!(
        "the table {APPROVALS_TABLE} was left out, because only pg_approval writes approvals"
    ));
    notes.push("rows that changed on the old server during the copy are not on the new one; compare again before you switch when applications kept writing".to_owned());
    notes.extend(left_out.iter().map(LeftOut::advice));
    let check = check_of_the_transfer(&moved_databases, &left_out);
    finished_reply(
        FinishedOperation {
            operation: args.operation,
            changed: format!(
                "copied the roles and {} database(s) into the PostgreSQL {new_major} server on port {}",
                databases.len(),
                new.port()
            ),
            check,
            undo: no_undo(
                "the old server was not changed, so keep using it; drop the databases on the new one to start over",
            ),
            next: vec![next_call(
                call,
                tool_specs::PG_UPGRADE.name,
                verify_arguments(Some(new_major)),
                "check the new server once OwnPG is connected to it",
            )],
            notes,
            details: json!({"databases": moved_databases}),
        },
        facts,
    )
}

const CHECKS_AFTER_SQL: &str = "SELECT (SELECT coalesce(pg_catalog.jsonb_agg(pg_catalog.jsonb_build_object('name', e.extname, 'from', e.extversion, 'to', a.default_version) ORDER BY e.extname), '[]') \
      FROM pg_catalog.pg_extension e JOIN pg_catalog.pg_available_extensions a ON a.name = e.extname WHERE a.default_version <> e.extversion) AS extensions, \
     (SELECT coalesce(pg_catalog.jsonb_agg(DISTINCT s.schemaname::text), '[]') FROM pg_catalog.pg_stat_user_tables s JOIN pg_catalog.pg_class c ON c.oid = s.relid \
      WHERE s.last_analyze IS NULL AND s.last_autoanalyze IS NULL AND c.reltuples <> 0) AS without_statistics, \
     (SELECT coalesce(pg_catalog.jsonb_agg(pg_catalog.jsonb_build_object('schema', n.nspname, 'name', c.relname)), '[]') FROM pg_catalog.pg_index i JOIN pg_catalog.pg_class c ON c.oid = i.indexrelid \
      JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace WHERE NOT i.indisvalid AND c.relkind = 'i' AND NOT EXISTS (SELECT 1 FROM pg_catalog.pg_stat_progress_create_index p WHERE p.index_relid = i.indexrelid)) AS invalid_indexes, \
     (SELECT coalesce(pg_catalog.jsonb_agg(s.subname::text ORDER BY s.subname), '[]') FROM pg_catalog.pg_subscription s \
      JOIN pg_catalog.pg_database d ON d.oid = s.subdbid WHERE d.datname = pg_catalog.current_database() AND NOT s.subenabled) AS disabled_subscriptions, \
     (SELECT count(*) FROM pg_catalog.pg_collation c WHERE c.collversion <> pg_catalog.pg_collation_actual_version(c.oid)) AS changed_collations, \
     (SELECT (pg_catalog.to_jsonb(d)->>'datcollversion') FROM pg_catalog.pg_database d WHERE d.datname = pg_catalog.current_database()) AS collation_version";

async fn programs_check(call: &Call) -> Option<Value> {
    let server_major = call.engine().features().major();
    let programs = super::host::program_report(call.settings(), server_major).await;
    let older: Vec<String> = programs
        .iter()
        .filter(|program| program.note.is_some())
        .filter_map(|program| program.path.clone())
        .collect();
    (!older.is_empty()).then(|| {
        checked(
            "programs of OwnPG",
            false,
            format!(
                "OwnPG still runs programs older than the server, so dumps and backups fail: {}; the operator names the folder of the programs of PostgreSQL {server_major} in pg_bindir (OWNPG_PG_BINDIR or --pg-bindir) and reconnects",
                older.join(", ")
            ),
            None,
        )
    })
}

async fn checks_after(call: &Call, database: &str) -> Result<Vec<Value>> {
    let database_call = call_in_database(call, database).await?;
    let row = read_objects(&database_call, CHECKS_AFTER_SQL, &[])
        .await?
        .into_iter()
        .next()
        .unwrap_or_default();
    let mut checks = Vec::new();
    let nested = |name: &str| nested_rows(&row, name);
    for extension in nested("extensions") {
        checks.push(checked(
            "extension version",
            false,
            format!(
                "{database}: {} is at {} and {} is there",
                field(&extension, "name"),
                field(&extension, "from"),
                field(&extension, "to")
            ),
            next_call(
                &database_call,
                tool_specs::PG_EXTENSION.name,
                json!({"operation": "update", "name": field(&extension, "name"), "database": database}),
                "move the extension to its new version",
            ),
        ));
    }
    for schema in text_list(&row, "without_statistics") {
        checks.push(checked(
            "planner statistics",
            false,
            format!("{database}: tables of the schema {schema} were never analyzed on this server"),
            next_call(
                &database_call,
                tool_specs::PG_ANALYZE.name,
                json!({"database": database, "schema": schema}),
                "collect the statistics",
            ),
        ));
    }
    for name in text_list(&row, "disabled_subscriptions") {
        checks.push(checked(
            "subscription",
            false,
            format!(
                "{database}: the subscription {name} is switched off, so no change of its publisher arrives; switch it off on the old server first when that one still runs, then enable it here, and refresh it with copy_data off"
            ),
            next_call(
                &database_call,
                tool_specs::PG_SUBSCRIPTION.name,
                json!({"operation": "enable", "name": name, "database": database}),
                "follow the publisher again",
            ),
        ));
    }
    for index in nested("invalid_indexes") {
        checks.push(checked(
            "invalid index",
            false,
            format!(
                "{database}: {}.{} cannot be used",
                field(&index, "schema"),
                field(&index, "name")
            ),
            next_call(
                &database_call,
                tool_specs::PG_REINDEX.name,
                json!({"target": "index", "name": field(&index, "name"), "database": database, "schema": field(&index, "schema")}),
                "build it again",
            ),
        ));
    }
    let host_version = if database_call.engine().features().major() >= 15 {
        change::fetch_text(
            &database_call,
            "SELECT pg_catalog.pg_database_collation_actual_version(d.oid) FROM pg_catalog.pg_database d WHERE d.datname = pg_catalog.current_database()",
            "",
        )
        .await?
    } else {
        None
    };
    let stored = field(&row, "collation_version");
    let is_changed = host_version
        .as_deref()
        .is_some_and(|host_version| !stored.is_empty() && host_version != stored)
        || row
            .get("changed_collations")
            .and_then(Value::as_i64)
            .unwrap_or_default()
            > 0;
    if is_changed {
        checks.push(checked(
            "collation version",
            false,
            format!(
                "{database}: the sort order of the operating system changed, so indexes on text can be wrong; rebuild them, then record the new version with pg_database, operation alter and only the name `{database}`"
            ),
            next_call(
                &database_call,
                tool_specs::PG_REINDEX.name,
                json!({"target": "schema", "database": database}),
                "rebuild the indexes of the schema; repeat it for each schema with text indexes",
            ),
        ));
    }
    if checks.is_empty() {
        checks.push(checked(
            "database",
            true,
            format!("{database}: nothing is left to do"),
            None,
        ));
    }
    Ok(checks)
}

fn version_check(major: i32, version: &str, expected_major: Option<i64>) -> Value {
    let (has_passed, detail) = match expected_major {
        Some(expected) if expected != i64::from(major) => (
            false,
            format!(
                "you are connected to PostgreSQL {version}, and {expected} was expected, so this is not the new server: keep the old data folder, connect OwnPG to the new server by its host and port, and send this call again"
            ),
        ),
        Some(_) => (
            true,
            format!("you are connected to PostgreSQL {version}, as expected"),
        ),
        None => (
            true,
            format!(
                "you are connected to PostgreSQL {version}; nothing says that this is the new server, so send `expected_version` to have it compared"
            ),
        ),
    };
    checked("version", has_passed, detail, None)
}

async fn verify(call: &Call, args: &UpgradeArgs) -> Outcome {
    let expected_major = parse_integer("expected_version", &args.expected_version)?;
    let server = old_server(call, args).await?;
    let version = version_check(server.major, &server.version, expected_major);
    let is_the_new_server = version.get("has_passed") == Some(&serde_json::Value::Bool(true));
    let mut checks = vec![version];
    if !is_the_new_server {
        let text = checks_text(&checks);
        let notes =
            vec!["the other checks did not run, because this is not the new server".to_owned()];
        return listed("checks after the upgrade", "verify", checks, notes, text);
    }
    checks.extend(server.left_out.iter().map(|database| {
        checked(
            "database that was not looked at",
            true,
            format!("`{}`: {}", database.name, database.mark()),
            None,
        )
    }));
    for database in &server.databases {
        match checks_after(call, database).await {
            Ok(found) => checks.extend(found),
            Err(error) => checks.push(checked(
                "database",
                false,
                format!("{database} could not be read: {error}"),
                None,
            )),
        }
    }
    checks.extend(programs_check(call).await);
    let open = checks
        .iter()
        .filter(|check| check["has_passed"] != true)
        .count();
    let mut text = checks_text(&checks);
    for next in checks.iter().filter_map(|check| check.get("next")) {
        text.push_str(&format!(
            "next: {} {}\n",
            next["tool"].as_str().unwrap_or_default(),
            next["arguments"]
        ));
    }
    let notes = vec![if open == 0 {
        "no check found anything left to do on this server".to_owned()
    } else {
        format!("{open} point(s) are open; each one names its call or who solves it")
    }];
    listed("checks after the upgrade", "verify", checks, notes, text)
}

pub fn upgrade(call: Call, args: UpgradeArgs) -> BoxFuture<'static, Outcome> {
    Box::pin(async move {
        let mode = call.settings().mode.value;
        if matches!(
            args.operation,
            UpgradeOperation::Run | UpgradeOperation::Transfer
        ) && !mode.allows_writes()
        {
            return Err(Error::StatementRefused {
                file: None,
                rule: format!(
                    "pg_upgrade {} moves the server, which needs a write mode",
                    args.operation.as_str()
                ),
                mode: mode.to_string(),
            }
            .into());
        }
        match args.operation {
            UpgradeOperation::Plan => plan(&call, &args).await,
            UpgradeOperation::Prepare => prepare(&call, &args).await,
            UpgradeOperation::Run => run(&call, &args).await,
            UpgradeOperation::Transfer => transfer(&call, &args).await,
            UpgradeOperation::Verify => verify(&call, &args).await,
        }
    })
}

pub fn routes() -> Result<Vec<Route>> {
    Ok(vec![route::<UpgradeArgs, ListOrChange, _>(
        &tool_specs::PG_UPGRADE,
        DESCRIPTION,
        upgrade,
    )?])
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(fields: Value) -> UpgradeArgs {
        serde_json::from_value(fields).unwrap()
    }

    fn sample_old_server(checksums: &str, template: Value) -> OldServer {
        OldServer {
            major: 16,
            row: json!({
                "encoding": "UTF8", "checksums": checksums, "wal_segment_size": 16_777_216,
                "template": template
            })
            .as_object()
            .cloned()
            .unwrap(),
            ..OldServer::default()
        }
    }

    #[test]
    fn a_version_line_and_a_data_folder_name_their_version_and_programs() {
        assert_eq!(
            major_of("pg_upgrade (PostgreSQL) 18.1 (Ubuntu 18.1-1)"),
            Some(18)
        );
        assert_eq!(major_of("initdb (PostgreSQL) 17beta2"), Some(17));
        assert_eq!(major_of("nothing"), None);
        let folder = tempfile::tempdir().unwrap();
        let bin = folder.path().join("bin");
        std::fs::create_dir(&bin).unwrap();
        std::fs::write(
            folder.path().join("postmaster.opts"),
            format!("{}/postgres \"-D\" \"/data\"\n", bin.display()),
        )
        .unwrap();
        assert_eq!(bindir_of(folder.path()), Some(bin));
        assert_eq!(bindir_of(Path::new("/nowhere")), None);
    }

    #[test]
    fn the_new_folder_takes_the_encoding_locale_and_checksums_of_the_old_one() {
        let libc = json!({"datcollate": "C.UTF-8", "datctype": "C.UTF-8", "datlocprovider": "c"});
        let made = initdb_arguments(
            &sample_old_server("off", libc.clone()),
            18,
            Path::new("/n"),
            "boss",
        );
        for wanted in [
            "--pgdata=/n",
            "--username=boss",
            "--encoding=UTF8",
            "--lc-collate=C.UTF-8",
            "--wal-segsize=16",
            "--no-data-checksums",
        ] {
            assert!(made.contains(&wanted.to_owned()), "{wanted}: {made:?}");
        }
        let with = initdb_arguments(
            &sample_old_server("on", libc.clone()),
            18,
            Path::new("/n"),
            "boss",
        );
        assert!(with.contains(&"--data-checksums".to_owned()));
        let older = initdb_arguments(&sample_old_server("off", libc), 17, Path::new("/n"), "boss");
        assert!(!older.iter().any(|argument| argument.contains("checksums")));
        let icu = json!({"datcollate": "C", "datctype": "C", "datlocprovider": "i", "daticulocale": "de-DE"});
        let icu = initdb_arguments(&sample_old_server("on", icu), 18, Path::new("/n"), "boss");
        assert!(icu.contains(&"--icu-locale=de-DE".to_owned()), "{icu:?}");
    }

    #[cfg(unix)]
    #[test]
    fn the_user_of_this_process_may_sign_in_by_a_map_and_nobody_else_as_the_owner() {
        let folder = tempfile::tempdir().unwrap();
        let hba = folder.path().join("pg_hba.conf");
        std::fs::write(
            &hba,
            "# local x peer\nlocal all all peer\nhost all all 127.0.0.1/32 scram-sha-256\n",
        )
        .unwrap();
        assert!(
            allow_os_user(folder.path(), "postgres", Some("postgres"))
                .unwrap()
                .is_empty()
        );
        let notes = allow_os_user(folder.path(), "postgres", Some("ann")).unwrap();
        assert_eq!(notes.len(), 1);
        let written = std::fs::read_to_string(&hba).unwrap();
        assert!(
            written.contains("local all all peer map=ownpg\n"),
            "{written}"
        );
        assert!(written.contains("127.0.0.1/32 scram-sha-256\n"));
        let ident_map = std::fs::read_to_string(folder.path().join("pg_ident.conf")).unwrap();
        assert_eq!(ident_map, "ownpg \"ann\" \"postgres\"\nownpg /^(.*)$ \\1\n");
    }

    #[test]
    fn a_running_server_is_named_with_the_command_that_stops_it() {
        let folder = tempfile::tempdir().unwrap();
        let place = folder.path().display().to_string();
        assert!(stopped_folder("old_datadir", &place, "/bin").is_ok());
        std::fs::write(folder.path().join("postmaster.pid"), "1").unwrap();
        let error = stopped_folder("old_datadir", &place, "/opt/16/bin")
            .unwrap_err()
            .to_string();
        assert!(error.contains("/opt/16/bin/pg_ctl -D"), "{error}");
        assert!(error.contains("-w stop"), "{error}");
    }

    #[cfg(unix)]
    #[test]
    fn a_server_that_crashed_is_started_once_before_the_upgrade() {
        let folder = tempfile::tempdir().unwrap();
        let mut ended = std::process::Command::new("true").spawn().unwrap();
        let pid = ended.id();
        ended.wait().unwrap();
        std::fs::write(folder.path().join("postmaster.pid"), format!("{pid}\n")).unwrap();
        let place = folder.path().display().to_string();
        let error = stopped_folder("old_datadir", &place, "/opt/16/bin")
            .unwrap_err()
            .to_string();
        assert!(error.contains("did not stop cleanly"), "{error}");
        assert!(
            error.contains("-w start") && error.contains("-w stop"),
            "{error}"
        );
        assert_eq!(
            servers_still_running([(folder.path(), "/opt/16/bin")]),
            None
        );
    }

    #[test]
    fn every_failed_run_has_a_way_back_that_is_safe() {
        let (old, new) = (Path::new("/data/16"), Path::new("/data/19"));
        for method in [
            TransferMethod::Copy,
            TransferMethod::Link,
            TransferMethod::Clone,
            TransferMethod::CopyFileRange,
            TransferMethod::Swap,
        ] {
            for control in [
                ControlFile::Present,
                ControlFile::Renamed,
                ControlFile::Missing,
            ] {
                for state in [NewFolder::Unused, NewFolder::Used, NewFolder::Gone] {
                    let steps =
                        steps_after_a_failed_run(method, control, state, "/opt/16/bin", (old, new));
                    let told = numbered_steps(&steps);
                    let place = format!("{method:?} {control:?} {state:?}: {told}");
                    assert!(steps.len() >= 2, "{place}");
                    assert!(told.contains("run again"), "{place}");
                    assert_eq!(
                        told.contains("mv /data/16/global/pg_control.old"),
                        control == ControlFile::Renamed && method != TransferMethod::Swap,
                        "{place}"
                    );
                    let is_lost = control == ControlFile::Missing
                        || (control == ControlFile::Renamed && method == TransferMethod::Swap);
                    assert_eq!(told.contains("the old server is whole"), {
                        control == ControlFile::Present
                            || (control == ControlFile::Renamed && method == TransferMethod::Link)
                    });
                    assert!(!is_lost || told.contains("from a backup"), "{place}");
                    assert_eq!(
                        told.contains("delete the new folder /data/19"),
                        state == NewFolder::Used,
                        "{place}"
                    );
                    assert_eq!(
                        told.contains("send prepare"),
                        state != NewFolder::Unused,
                        "{place}"
                    );
                }
            }
        }
    }

    #[test]
    fn the_state_of_both_folders_is_read_from_the_disk() {
        let folder = tempfile::tempdir().unwrap();
        let global = folder.path().join("global");
        std::fs::create_dir(&global).unwrap();
        assert_eq!(ControlFile::of(folder.path()), ControlFile::Missing);
        std::fs::write(global.join("pg_control.old"), "x").unwrap();
        assert_eq!(ControlFile::of(folder.path()), ControlFile::Renamed);
        std::fs::write(global.join("pg_control"), "x").unwrap();
        assert_eq!(ControlFile::of(folder.path()), ControlFile::Present);
        let checks = "Performing Consistency Checks\n";
        assert_eq!(NewFolder::after(folder.path(), checks), NewFolder::Gone);
        std::fs::write(folder.path().join("PG_VERSION"), "19").unwrap();
        assert_eq!(NewFolder::after(folder.path(), checks), NewFolder::Unused);
        let begun = format!("{checks}\nPerforming Upgrade\n");
        assert_eq!(NewFolder::after(folder.path(), &begun), NewFolder::Used);
    }

    #[test]
    fn a_run_at_its_time_limit_is_told_as_one() {
        let captured = Captured {
            exit_code: None,
            stdout: String::new(),
            stderr: String::new(),
            timed_out: true,
        };
        let lines: Vec<String> = (0..9).map(|number| format!("line {number}")).collect();
        let status = status_of_a_failed_run(&captured, &lines, Path::new("/w"));
        assert!(status.contains(PROGRAM_TIMED_OUT), "{status}");
        assert!(
            status.contains("line 3 / ") && !status.contains("line 2"),
            "{status}"
        );
    }

    #[test]
    fn only_a_finished_copy_counts_as_moved() {
        for is_there in [true, false] {
            for is_one_transaction in [true, false] {
                for is_noted in [true, false] {
                    for is_same in [true, false] {
                        let found = standing(is_there, is_one_transaction, is_noted, is_same);
                        let is_finished = is_noted || is_one_transaction;
                        let expected = match (is_there, is_finished, is_same) {
                            (false, ..) => Standing::ToMove,
                            (true, false, _) => Standing::Unfinished,
                            (true, true, true) => Standing::Moved,
                            (true, true, false) => Standing::Changed,
                        };
                        assert_eq!(
                            found, expected,
                            "{is_there} {is_one_transaction} {is_noted} {is_same}"
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn a_finished_copy_is_known_by_its_server_and_the_number_of_its_database() {
        let folder = tempfile::tempdir().unwrap();
        let there = |server: &str, oid: &str| DatabasesThere {
            server: server.to_owned(),
            oids: BTreeMap::from([("app".to_owned(), oid.to_owned())]),
        };
        let first = there("71", "16400").finished_move("app").unwrap();
        assert_eq!(there("71", "16400").finished_move("shop"), None);
        assert!(finished_moves(folder.path()).is_empty());
        note_finished_move(folder.path(), first.clone()).unwrap();
        note_finished_move(folder.path(), first.clone()).unwrap();
        assert_eq!(finished_moves(folder.path()), std::slice::from_ref(&first));
        for other in [there("71", "16999"), there("72", "16400")] {
            let other = other.finished_move("app").unwrap();
            assert!(!finished_moves(folder.path()).contains(&other), "{other:?}");
        }
        let mut full = vec![first.clone()];
        full.extend((1..KEPT_MOVES).map(|number| {
            there("71", &number.to_string())
                .finished_move("app")
                .unwrap()
        }));
        let path = folder.path().join(FINISHED_MOVES_FILE);
        std::fs::write(&path, serde_json::to_vec(&full).unwrap()).unwrap();
        note_finished_move(
            folder.path(),
            there("72", "1").finished_move("app").unwrap(),
        )
        .unwrap();
        assert_eq!(finished_moves(folder.path()).len(), KEPT_MOVES);
        assert!(!finished_moves(folder.path()).contains(&first));
        std::fs::write(&path, "{").unwrap();
        assert!(finished_moves(folder.path()).is_empty());
    }

    #[test]
    fn a_copy_that_cannot_be_trusted_is_dropped_before_the_next_try() {
        let names = |names: &[&str]| -> Vec<String> {
            names.iter().map(|name| (*name).to_owned()).collect()
        };
        assert_eq!(refused_copies(&[], &[], "5433"), None);
        let cut_off = refused_copies(&names(&["app"]), &[], "5433").unwrap();
        for part in ["cut off", "`dropdb`", "port 5433", "same call again"] {
            assert!(cut_off.contains(part), "{part}: {cut_off}");
        }
        let kept = refused_copies(&[], &names(&["postgres"]), "5433").unwrap();
        assert!(
            kept.contains("postgres stays") && !kept.contains("dropdb"),
            "{kept}"
        );
        let another = Error::SubprocessFailed {
            program: "pg_restore".to_owned(),
            status: "code 1: ERROR:  database \"app\" already exists".to_owned(),
        };
        assert!(was_made_by_another(&another, "app"));
        assert!(!was_made_by_another(&another, "shop"));
        let after_the_copy = UnmovedDatabase {
            error: another,
            is_over: true,
            left: "its copy on the new server stays".to_owned(),
        }
        .status("app", &["shop"]);
        assert!(after_the_copy.contains("came over whole"));
        assert!(after_the_copy.contains("over already: shop"));
        assert!(!after_the_copy.contains("nothing of it"));
    }

    #[test]
    fn a_database_that_does_not_move_is_named_with_its_call() {
        let marked = |is_template, is_closed, is_invalid| LeftOut {
            name: "crm".to_owned(),
            is_template,
            is_closed,
            is_invalid,
        };
        for (database, part, arguments) in [
            (
                marked(true, false, false),
                "template",
                json!({"operation": "alter", "name": "crm", "is_template": "off"}),
            ),
            (
                marked(false, true, false),
                "no connections",
                json!({"operation": "alter", "name": "crm", "allow_connections": "on"}),
            ),
            (
                marked(true, true, false),
                "no connections",
                json!({"operation": "alter", "name": "crm", "allow_connections": "on", "is_template": "off"}),
            ),
            (
                marked(false, false, true),
                "cut off",
                json!({"operation": "drop", "name": "crm"}),
            ),
        ] {
            assert!(database.advice().contains(part), "{}", database.advice());
            assert_eq!(database.remedy_arguments(), arguments);
            let moved = json!({"database": "app", "is_same": true, "are_rows_counted": true});
            let check = check_of_the_transfer(&[moved], &[database]);
            assert!(!check.has_passed && check.detail.contains("`crm`"));
        }
        let uncounted = json!({"database": "app", "is_same": true, "are_rows_counted": false});
        let check = check_of_the_transfer(&[uncounted], &[]);
        assert!(check.has_passed && check.detail.contains("rows of app were not counted"));
    }

    #[test]
    fn each_database_is_wanted_once_and_a_left_out_one_is_refused_with_its_reason() {
        let server = OldServer {
            databases: vec!["app".to_owned(), "shop".to_owned()],
            left_out: vec![LeftOut {
                name: "crm".to_owned(),
                is_template: true,
                is_closed: false,
                is_invalid: false,
            }],
            ..OldServer::default()
        };
        let wanted = |given: &[&str]| {
            let given: Vec<String> = given.iter().map(|name| (*name).to_owned()).collect();
            wanted_databases(&server, &given).map_err(|error| error.to_string())
        };
        assert_eq!(wanted(&[]).unwrap(), ["app", "shop"]);
        assert_eq!(wanted(&["app", "app"]).unwrap(), ["app"]);
        assert!(wanted(&["crm"]).unwrap_err().contains("template"));
        assert!(wanted(&["none"]).unwrap_err().contains("app, shop"));
    }

    #[test]
    fn the_check_after_the_move_fails_on_the_old_server() {
        let on_the_old = version_check(18, "18.1", Some(19));
        assert_eq!(on_the_old["has_passed"], false);
        assert!(
            on_the_old["detail"]
                .as_str()
                .unwrap()
                .contains("keep the old")
        );
        assert_eq!(version_check(19, "19.0", Some(19))["has_passed"], true);
        let unasked = version_check(19, "19.0", None);
        assert!(
            unasked["detail"]
                .as_str()
                .unwrap()
                .contains("expected_version")
        );
        assert_eq!(
            verify_arguments(Some(19)),
            json!({"operation": "verify", "expected_version": "19"})
        );
        assert_eq!(verify_arguments(None), json!({"operation": "verify"}));
        assert_eq!(check_of_the_superuser("boss", "boss"), None);
        assert_eq!(check_of_the_superuser("", "ann"), None);
        let other = check_of_the_superuser("boss", "ann").unwrap();
        assert!(other["detail"].as_str().unwrap().contains("only as `boss`"));
    }

    #[test]
    fn an_upgrade_that_was_stopped_names_the_server_it_left_running() {
        let (old, new) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let look =
            || servers_still_running([(old.path(), "/opt/16/bin"), (new.path(), "/opt/19/bin")]);
        assert_eq!(look(), None);
        std::fs::write(new.path().join("postmaster.pid"), "1").unwrap();
        let note = look().unwrap();
        assert!(note.contains("/opt/19/bin/pg_ctl -D"), "{note}");
        assert!(!note.contains("/opt/16"), "{note}");
    }

    #[test]
    fn a_password_goes_only_to_a_server_that_proves_who_it_is() {
        assert_eq!(password_rule(true, 15), None);
        assert_eq!(
            password_rule(false, 19),
            Some(("PGREQUIREAUTH", "!password,!md5".to_owned()))
        );
        assert_eq!(
            password_rule(false, 15),
            Some(("PGPASSFILE", String::new()))
        );
        let failed = |status: &str| Error::SubprocessFailed {
            program: "psql".to_owned(),
            status: status.to_owned(),
        };
        let args = args(json!({"operation": "transfer", "new_host": "db", "new_port": "5433"}));
        let asked = "authentication method requirement \"!password,!md5\" failed: server requested a cleartext password";
        let told = sign_in_failure(failed(asked), &args, 19).to_string();
        assert!(told.contains("nothing was sent") && told.contains("scram-sha-256"));
        let older = "code 2: fe_sendauth: no password supplied";
        let told = sign_in_failure(failed(older), &args, 15).to_string();
        assert!(told.contains("16 or newer"), "{told}");
        let told = sign_in_failure(failed(older), &args, 19).to_string();
        assert!(!told.contains("16 or newer"), "{told}");
    }

    #[test]
    fn the_new_server_is_reached_by_its_own_address_and_never_by_a_guess() {
        assert!(new_server_variables(&args(json!({"operation": "transfer"}))).is_err());
        let near = new_server_variables(&args(json!({
            "operation": "transfer", "new_port": "5433", "new_host": "/run/new", "user": "boss"
        })))
        .unwrap();
        for wanted in [
            ("PGPORT", "5433"),
            ("PGHOST", "/run/new"),
            ("PGSSLMODE", "prefer"),
            ("PGUSER", "boss"),
        ] {
            assert!(near.contains(&(wanted.0, wanted.1.to_owned())), "{near:?}");
        }
        let far = new_server_variables(&args(json!({
            "operation": "transfer", "new_port": "5433", "new_host": "db.example.com"
        })))
        .unwrap();
        assert!(!far.iter().any(|(name, _)| *name == "PGSSLMODE"), "{far:?}");
        let folder = tempfile::tempdir().unwrap();
        let place = folder.path().display().to_string();
        let by_folder = args(json!({"operation": "transfer", "new_datadir": place}));
        assert!(new_server_variables(&by_folder).is_err());
        std::fs::write(
            folder.path().join("postmaster.pid"),
            "71\n/data\n1797955722\n5444\n/run/new\nlocalhost\n",
        )
        .unwrap();
        let found = new_server_variables(&by_folder).unwrap();
        for wanted in [("PGPORT", "5444"), ("PGHOST", "/run/new")] {
            assert!(
                found.contains(&(wanted.0, wanted.1.to_owned())),
                "{found:?}"
            );
        }
        let refused = |status: &str| Error::SubprocessFailed {
            program: "psql".to_owned(),
            status: status.to_owned(),
        };
        let by_port = args(json!({"operation": "transfer", "new_port": "5433"}));
        assert!(
            sign_in_failure(refused("fe_sendauth: no password supplied"), &by_port, 19)
                .to_string()
                .contains("send new_datadir")
        );
        let of_another_role =
            args(json!({"operation": "transfer", "new_port": "5433", "user": "boss"}));
        assert!(
            sign_in_failure(
                refused("fe_sendauth: no password supplied"),
                &of_another_role,
                19
            )
            .to_string()
            .contains("not tried for `boss`")
        );
        assert!(
            !sign_in_failure(refused("connection refused"), &by_port, 19)
                .to_string()
                .contains("new_datadir")
        );
        let accounts = "root:x:0:0:root:/root:/bin/sh\nann:x:1000:1000::/home/ann:/bin/sh\n";
        assert_eq!(account_name(accounts, 1000).as_deref(), Some("ann"));
        assert_eq!(account_name(accounts, 7), None);
        for wrong in ["a b\n", "host=x", "a,b"] {
            let wrong =
                args(json!({"operation": "transfer", "new_port": "5433", "new_host": wrong}));
            assert!(new_server_variables(&wrong).is_err());
        }
    }

    #[test]
    fn each_database_is_made_on_the_new_server_and_approvals_stay_behind() {
        let folder = Path::new("/x");
        let dump = dump_arguments("app", folder, 4);
        assert!(dump.contains(&"--exclude-table=*.ownpg_approvals".to_owned()));
        assert!(dump.contains(&"--jobs=4".to_owned()));
        assert!(restore_arguments(false, folder, 1).contains(&"--create".to_owned()));
        assert!(!restore_arguments(true, folder, 1).contains(&"--create".to_owned()));
        for has_rows in [true, false] {
            let parsed = crate::classify::classify(&count_sql(has_rows)).unwrap();
            assert_eq!(parsed.class, crate::classify::StatementClass::Read);
        }
        for sql in [
            SERVER_SQL,
            DATABASE_SQL,
            CHECKS_AFTER_SQL,
            ESTIMATE_SQL,
            IDENTITY_SQL,
            DATABASES_THERE_SQL,
        ] {
            crate::classify::classify(sql).unwrap();
        }
        let errors = unexpected_role_errors(
            "psql:r.sql:1: ERROR:  role \"postgres\" already exists\npsql:r.sql:9: ERROR:  directory \"/ts\" does not exist\n",
        );
        assert_eq!(errors, ["directory \"/ts\" does not exist"]);
    }

    #[test]
    fn the_undo_note_says_when_the_old_folder_is_lost() {
        assert!(
            upgrade_undo(TransferMethod::Copy, "/old")
                .note
                .contains("was not changed")
        );
        assert!(
            upgrade_undo(TransferMethod::Link, "/old")
                .note
                .contains(".old")
        );
        assert!(
            upgrade_undo(TransferMethod::Swap, "/old")
                .note
                .contains("only a backup")
        );
        assert_eq!(TransferMethod::Swap.flag_name(), Some("--swap"));
    }

    #[test]
    fn settings_of_the_old_server_are_named_without_their_values() {
        let folder = tempfile::tempdir().unwrap();
        std::fs::write(
            folder.path().join("postgresql.conf"),
            "#a = 1\nwork_mem = 4MB\nhba_file = 'x'\nprimary_conninfo = 'password=hunter2'\n",
        )
        .unwrap();
        assert_eq!(
            own_settings(folder.path()).0,
            ["primary_conninfo", "work_mem"]
        );
        let (_, note) = own_settings(folder.path());
        assert!(note.unwrap().contains("postgresql.auto.conf"));
    }
}
