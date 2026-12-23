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
use super::listing::{ListOrChange, Listing, field, read_objects, text_list};
use super::new_database::call_in_database;
use super::point_in_time::{
    checked_data_directory, free_port, has_running_server, setting_name, shell_quoted, shell_word,
};
use super::write::DryRun;
use super::{AuditFacts, Call, Outcome, Reply, Route, ToolFailure, ToolOutput, route};
use crate::audit::Decision;
use crate::classify::Classification;
use crate::config::{Settings, SslMode};
use crate::error::{Error, Result};
use crate::render::{quote_identifier, quote_literal, validate_identifier};
use crate::shape::UNTRUSTED_NOTICE;
use crate::tool_specs;

const DESCRIPTION: &str = "Move the whole server to a new major version. plan looks at the server and gives two worked ways, step by step, with the typed call or the command of each step and the checks before: pg_upgrade (fast, both servers stopped) and dump and restore into the new server (the old one keeps running and stays untouched). prepare makes the new, empty data folder with initdb, in the encoding, locale, and checksum state of the old one. run runs pg_upgrade once both servers are stopped; a cancel counts only until pg_upgrade starts, because a half-moved folder is worse than a late answer. transfer copies the roles and every database into the new server that you started, and compares both sides; it gives the stored password only to a server that proves who it is, by SCRAM or a verified certificate. verify checks the server you are connected to: extensions, statistics, indexes, and collations. It never starts or stops a server; the plan names those steps with their commands. link and swap give up the old folder, so run asks for confirm there.";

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
        description = "The first superuser of the cluster for prepare and run, or the login on the new server for transfer; empty finds it."
    )]
    pub user: String,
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
    row: JsonObject,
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
     (SELECT coalesce(pg_catalog.jsonb_agg(d.datname::text ORDER BY d.datname), '[]') FROM pg_catalog.pg_database d WHERE d.datallowconn AND NOT d.datistemplate) AS databases, \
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
        row,
    })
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
) -> (Vec<Value>, bool) {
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
    (checks, has_programs)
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

fn worked_ways(
    call: &Call,
    paths: &UpgradePaths,
    is_own_folder: bool,
    has_programs: bool,
) -> Vec<Value> {
    let upgrade = |arguments: Value, reason: &str| {
        next_call(call, tool_specs::PG_UPGRADE.name, arguments, reason)
    };
    let mut first_steps = Vec::new();
    if !has_programs {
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
        "old_datadir": paths.old_datadir, "new_datadir": paths.new_datadir, "method": paths.method
    });
    let command_line = format!(
        "{} -b {} -B {} -d {} -D {}{}",
        paths.program("pg_upgrade"),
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
    let mut run = folders.clone();
    if let Some(fields) = run.as_object_mut() {
        fields.insert("operation".to_owned(), json!("run"));
    }
    let verify = || {
        tool_step(
            "check the new server",
            upgrade(
                json!({"operation": "verify"}),
                "extensions, statistics, indexes, and collations of the new server",
            ),
            "ownpg serve on the new server, then pg_upgrade verify",
        )
    };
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
    let (mut checks, has_programs) = checks_before(call, &source_server, bindir.as_deref()).await;
    let found_bindir = match &bindir {
        Some(folder) => folder.display().to_string(),
        None if has_programs => program_in(call.settings(), None, "pg_upgrade")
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
    };
    let is_own_folder =
        !source_server.datadir.is_empty() && is_own_folder(call, Path::new(&source_server.datadir));
    let ways = worked_ways(call, &paths, is_own_folder, has_programs);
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
                        "new_datadir": data_folder.display().to_string(), "new_port": free_port("")?.to_string(), "method": args.method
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
    if has_running_server(&path) {
        return Err(invalid(
            argument,
            format!(
                "a server runs in {}, and pg_upgrade needs both stopped; stop its service, or run: {}",
                path.display(),
                stop_command(bindir, &path)
            ),
        ));
    }
    Ok(path)
}

fn stop_command(bindir: &str, folder: &Path) -> String {
    format!(
        "{} -D {} -m fast -w stop",
        shell_word(&format!("{bindir}/pg_ctl")),
        shell_word(&folder.display().to_string())
    )
}

fn servers_still_running(paths: [(&Path, &str); 2]) -> Option<String> {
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
        "upgrade-to-{new_major}-{}",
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
    arguments.extend(
        sockets
            .iter()
            .map(|folder| format!("--socketdir={}", folder.path().display())),
    );
    if call.cancel.is_cancelled() {
        return Err(Error::CallCancelled.into());
    }
    let captured = capture_with_login(call, &program, &arguments, &work, args.timeout()).await?;
    drop(sockets);
    let lines = super::tail_lines(&captured.stdout, 40);
    if captured.exit_code != Some(0) {
        let logs = new_folder.join("pg_upgrade_output.d");
        let status = format!(
            "code {}; {}; the logs are in {}; when no file was moved yet, the old server starts again as before",
            captured
                .exit_code
                .map_or_else(|| "unknown".to_owned(), |code| code.to_string()),
            lines
                .iter()
                .rev()
                .take(6)
                .rev()
                .cloned()
                .collect::<Vec<_>>()
                .join(" / "),
            if logs.is_dir() {
                logs.display()
            } else {
                work.display()
            }
        );
        let status = if captured.timed_out {
            format!(
                "stopped after its limit of {} seconds, in the middle of its work; {status}",
                args.timeout().as_secs()
            )
        } else {
            status
        };
        let failure = ToolFailure::from(Error::SubprocessFailed {
            program: "pg_upgrade".to_owned(),
            status,
        })
        .with_facts(facts);
        return Err(
            match servers_still_running([(&old_folder, &old_bindir), (&new_folder, &new_bindir)]) {
                Some(note) => failure.with_note(note),
                None => failure,
            },
        );
    }
    let mut scripts: Vec<String> = std::fs::read_dir(&work)
        .into_iter()
        .flatten()
        .filter_map(std::result::Result::ok)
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
                json!({"operation": "verify"}),
                "check the new server once you started it",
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

fn count_sql(has_rows: bool) -> String {
    let rows = if has_rows {
        "(pg_catalog.regexp_match(pg_catalog.query_to_xml(pg_catalog.format('SELECT count(*) AS c FROM ONLY %I.%I', n.nspname, c.relname), false, true, '')::text, '<c>([0-9]+)</c>'))[1]::bigint"
    } else {
        "0::bigint"
    };
    format!(
        "SELECT count(*)::text || ' table(s)' || CASE WHEN {has_rows} THEN ' and ' || coalesce(sum(held.rows), 0)::text || ' row(s)' ELSE '' END FROM (SELECT {rows} AS rows FROM pg_catalog.pg_class c JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace WHERE c.relkind = 'r' AND n.nspname NOT LIKE 'pg\\_%' AND n.nspname <> 'information_schema' AND c.relname <> {} AND NOT EXISTS (SELECT 1 FROM pg_catalog.pg_depend d WHERE d.classid = 'pg_catalog.pg_class'::pg_catalog.regclass AND d.objid = c.oid AND d.deptype = 'e')) held",
        quote_literal(APPROVALS_TABLE)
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
    let sql = count_sql(estimate <= COUNTED_ROWS_CAP);
    let old_counts = change::fetch_text(&source_call, &sql, "")
        .await?
        .unwrap_or_default();
    let new_counts = new.sql(database, &sql).await?;
    Ok(json!({
        "database": database, "old_counts": old_counts, "new_counts": new_counts,
        "is_same": old_counts == new_counts
    }))
}

struct UnmovedDatabase {
    error: Error,
    left: String,
}

impl From<Error> for UnmovedDatabase {
    fn from(error: Error) -> Self {
        Self {
            error,
            left: "nothing of it was left on the new server".to_owned(),
        }
    }
}

async fn move_database(
    new: &NewServer<'_>,
    database: &str,
    folder: &Path,
    jobs: i64,
) -> std::result::Result<Value, UnmovedDatabase> {
    let dump_folder = folder.join("database");
    let is_maintenance = database == "postgres";
    new.succeeds(
        "pg_dump",
        &dump_arguments(database, &dump_folder, jobs),
        false,
    )
    .await?;
    let restored = new
        .succeeds(
            "pg_restore",
            &restore_arguments(is_maintenance, &dump_folder, jobs),
            true,
        )
        .await;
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
        let sql = format!("DROP DATABASE IF EXISTS {}", quote_identifier(database));
        let dropped = crate::engine::outside_the_call(new.sql("postgres", &sql)).await;
        return Err(match dropped {
            Ok(_) => error.into(),
            Err(drop_error) => UnmovedDatabase {
                error,
                left: format!(
                    "a half filled database `{database}` is still on the new server, because it could not be dropped ({drop_error}), so drop it there first"
                ),
            },
        });
    }
    new.sql(database, "ANALYZE").await?;
    Ok(compare_row_counts(new, database).await?)
}

async fn databases_to_move(
    call: &Call,
    args: &UpgradeArgs,
    new: &NewServer<'_>,
) -> Result<(Vec<String>, Vec<Value>)> {
    let source_server = old_server(call, args).await?;
    let wanted = if args.databases.is_empty() {
        source_server.databases.clone()
    } else {
        if let Some(unknown) = args
            .databases
            .iter()
            .find(|name| !source_server.databases.contains(name))
        {
            return Err(invalid(
                "databases",
                format!(
                    "there is no database `{unknown}`; the server has {}",
                    source_server.databases.join(", ")
                ),
            ));
        }
        args.databases.clone()
    };
    let new_databases: Vec<String> = serde_json::from_str(
        &new.sql(
            "postgres",
            "SELECT coalesce(pg_catalog.jsonb_agg(d.datname::text), '[]')::text FROM pg_catalog.pg_database d WHERE d.datname <> 'postgres'",
        )
        .await?,
    )
    .unwrap_or_default();
    let mut started_databases: Vec<String> = Vec::new();
    for name in &wanted {
        let is_filled = if name == "postgres" {
            new.sql("postgres", HOLDS_SOMETHING_SQL).await? == "true"
        } else {
            new_databases.contains(name)
        };
        if is_filled {
            started_databases.push(name.clone());
        }
    }
    let mut already_moved = Vec::new();
    let mut different_databases = Vec::new();
    for name in started_databases {
        let counts = compare_row_counts(new, &name).await?;
        if counts.get("is_same") == Some(&Value::Bool(true)) {
            already_moved.push(counts);
        } else {
            different_databases.push(name);
        }
    }
    if !different_databases.is_empty() {
        return Err(invalid(
            "databases",
            format!(
                "the new server has {} already, and it does not hold the same as here, as after a transfer that was cut off; drop it there, with `dropdb` or DROP DATABASE on port {}, and send the same call again, or name the other databases",
                different_databases.join(", "),
                new.port()
            ),
        ));
    }
    let left = wanted
        .into_iter()
        .filter(|name| {
            !already_moved
                .iter()
                .any(|row| row.get("database").and_then(Value::as_str) == Some(name.as_str()))
        })
        .collect();
    Ok((left, already_moved))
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
    let (databases, already_moved) = databases_to_move(call, args, &new).await?;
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
            Ok(counts) => moved_databases.push(counts),
            Err(UnmovedDatabase { error, left }) => {
                let names: Vec<&str> = moved_databases
                    .iter()
                    .filter_map(|row| row["database"].as_str())
                    .collect();
                let failure = failed(Error::SubprocessFailed {
                    program: "transfer".to_owned(),
                    status: format!(
                        "the database `{database}` did not come over: {error}; {}; {left}, and the old server is unchanged, so fix the reason and send the same call again; what is over already is left alone",
                        if names.is_empty() {
                            "no database is over yet".to_owned()
                        } else {
                            format!("over already: {}", names.join(", "))
                        }
                    ),
                });
                return Err(failure);
            }
        }
    }
    notes.push(format!(
        "the table {APPROVALS_TABLE} was left out, because only pg_approval writes approvals"
    ));
    notes.push("rows that changed on the old server during the copy are not on the new one; compare again before you switch when applications kept writing".to_owned());
    let different_databases: Vec<&str> = moved_databases
        .iter()
        .filter(|row| row["is_same"] != true)
        .filter_map(|row| row["database"].as_str())
        .collect();
    let check = Check {
        has_passed: different_databases.is_empty(),
        detail: if different_databases.is_empty() {
            format!(
                "{} database(s) hold the same on both servers",
                moved_databases.len()
            )
        } else {
            format!("the counts differ in {}", different_databases.join(", "))
        },
    };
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
                json!({"operation": "verify"}),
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
      JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace WHERE NOT i.indisvalid AND c.relkind = 'i') AS invalid_indexes, \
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
    let nested = |name: &str| -> Vec<JsonObject> {
        as_rows(
            row.get(name)
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default(),
        )
    };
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

async fn verify(call: &Call, args: &UpgradeArgs) -> Outcome {
    let server = old_server(call, args).await?;
    let mut checks = vec![checked(
        "version",
        true,
        format!("you are connected to PostgreSQL {}", server.version),
        None,
    )];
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
