use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use futures_util::future::BoxFuture;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use serde_json::json;

use super::backup::Wanted;
use super::backup_contents::{self, BACKUP_PREFIX, Beyond, Contents, Kept, Scope, beyond_the_kept};
use super::change::{self, AddedReport, WithChange, next_call};
use super::host::connect_to;
use super::new_database::drop_after_failure;
use super::run_once::unix_seconds;
use super::{
    AuditFacts, Call, DIRECTORY_WALK_DEPTH, Outcome, Route, ToolOutput, route, tail_lines,
    write_private_json,
};
use crate::config::Settings;
use crate::error::{Error, Result, cause_chain};
use crate::notices::{
    BACKUP, BACKUP_EMPTY, BACKUP_FOLDER, BACKUP_POLICY, MovedAside, NoticeBoard, NoticeCall,
    move_aside,
};
use crate::render::{append_indented_lines, quote_identifier, quote_literal};
use crate::shape::UNTRUSTED_NOTICE;
use crate::tool_specs;

const POLICY_SET_DESCRIPTION: &str = "Write the backup policy into the OwnPG data directory as backup-policy.json with mode 0600: how often a backup is due in schedule_hours, how many recent backups to keep of each database and content, the pg_dump format to take (custom, directory, tar, or plain), and, only when wanted, one schema in place of the whole database. pg_backup_status reads it to decide whether a backup is due and pg_backup_run uses its format. It writes only that one file and changes no database.";

const STATUS_DESCRIPTION: &str = "Report whether a backup is due: the output_dir path, the stored policy, the number of backup items and their total bytes, the age of the newest one that holds what the policy wants, and the PostgreSQL archiver state from pg_stat_archiver with the last archived time, failure count, and last failure time. due is true when a policy exists and no backup is present or the newest one is at least schedule_hours old. It reads the directory and the archiver only and changes nothing.";

const RUN_DESCRIPTION: &str = "Run pg_dump on the host for the connected database, whole with every schema and extension, into output_dir as ownpg-backup-<unix nanoseconds>.dump, using the stored policy format (custom when no policy exists). Name `schema` to save only that schema; on a server that the operator limited to one schema it saves that schema. dry_run checks the setup and returns the file that would be written without running pg_dump. The kept count of the policy counts per database and content: an older backup goes only when that many newer ones hold the same or more, with at least as many tables. A backup that holds no table while the database has some is a problem and deletes nothing. A run asks for confirm only when it deletes older backups, and it names them. It reports the file, what it holds, byte size, sha256, exit code, and the last stderr lines, and a non-zero exit is an error. While masking rules exist, the file still holds the real values, and the answer says so. The password never reaches the command line.";

const REHEARSAL_DESCRIPTION: &str = "Prove a backup can be restored without touching the live database: create a scratch database named ownpg_rehearsal_<unix seconds>, pg_restore the named archive from output_dir into it with --exit-on-error, compare the tables in it with the tables that the backup holds, then drop the scratch database in every path. dry_run checks the setup and returns the scratch database name without creating it. restored is true only when the restore succeeded and every table of the backup is there; the check also says when the source database has another number of tables today.";

const BACKUP_SUFFIX: &str = ".dump";
pub(crate) const POLICY_FILE: &str = "backup-policy.json";
const DEFAULT_FORMAT: &str = "custom";
const STDERR_TAIL: usize = 10;
const SMALL_STEP_TIMEOUT: Duration = Duration::from_secs(600);

const fn default_program_timeout() -> u64 {
    3_600
}

fn timeout_of(seconds: u64) -> Duration {
    Duration::from_secs(seconds.clamp(1, 86_400))
}

const ARCHIVE_SQL: &str = "SELECT last_archived_time::text, failed_count::bigint, last_failed_time::text FROM pg_catalog.pg_stat_archiver";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct BackupPolicy {
    pub schedule_hours: u32,
    pub keep: u32,
    pub format: String,
    #[serde(default)]
    pub schema: Option<String>,
}

impl BackupPolicy {
    pub(super) fn wanted(&self, settings: &Settings, identity: Option<String>) -> Wanted {
        Wanted {
            scope: Scope::of(settings, identity, self.schema.as_deref()),
            takes_foreign_files: !settings.has_own_output_dir(),
            due_after_seconds: self.due_after_seconds(),
        }
    }

    fn shown(&self) -> String {
        format!(
            "every {} h, {}, keep {} backup(s), format {}",
            self.schedule_hours,
            self.schema.as_ref().map_or_else(
                || "the whole database".to_owned(),
                |schema| format!("the schema `{schema}`")
            ),
            self.keep,
            self.format
        )
    }

    pub(super) fn due_after_seconds(&self) -> u64 {
        u64::from(self.schedule_hours).saturating_mul(3_600)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, JsonSchema)]
pub struct PolicySet {
    pub file: String,
    pub policy: BackupPolicy,
}

impl PolicySet {
    fn render(&self) -> String {
        format!(
            "{UNTRUSTED_NOTICE}\nbackup policy written to {}\nschedule: {}\n",
            self.file,
            self.policy.shown()
        )
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, JsonSchema)]
pub struct ArchiveState {
    pub last_archived_at: Option<String>,
    pub failed_count: i64,
    pub last_failed_at: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, JsonSchema)]
pub struct BackupStatus {
    pub directory: String,
    pub policy: Option<BackupPolicy>,
    pub backup_count: u64,
    pub total_bytes: u64,
    pub newest_seconds_ago: Option<u64>,
    pub is_due: bool,
    pub archive: ArchiveState,
}

fn shown(text: &Option<String>) -> &str {
    text.as_deref().unwrap_or("never")
}

impl BackupStatus {
    fn render(&self) -> String {
        let mut text = format!(
            "{UNTRUSTED_NOTICE}\n{}\nbackups: {}\ntotal bytes: {}\n",
            self.directory, self.backup_count, self.total_bytes
        );
        match self.newest_seconds_ago {
            Some(age) => text.push_str(&format!("newest: {age} s ago\n")),
            None => text.push_str("newest: none\n"),
        }
        text.push_str(&format!("due: {}\n", self.is_due));
        match &self.policy {
            Some(policy) => text.push_str(&format!("policy: {}\n", policy.shown())),
            None => text.push_str("policy: none\n"),
        }
        text.push_str(&format!(
            "archiver: last archived {}, {} failure(s), last failure {}\n",
            shown(&self.archive.last_archived_at),
            self.archive.failed_count,
            shown(&self.archive.last_failed_at)
        ));
        text
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, JsonSchema)]
pub struct BackupRun {
    pub file: String,
    pub holds: String,
    pub table_count: Option<u64>,
    pub bytes: u64,
    pub sha256: String,
    pub exit_code: Option<i32>,
    pub pruned: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub warning: Option<String>,
    pub stderr_tail: Vec<String>,
    pub format: String,
    pub dry_run: bool,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub notes: Vec<String>,
}

impl BackupRun {
    fn render(&self) -> String {
        let mut text = if self.dry_run {
            format!(
                "{UNTRUSTED_NOTICE}\ndry run: pg_dump was not run\n{}\nholds: {}\nformat: {}\n",
                self.file, self.holds, self.format
            )
        } else {
            format!(
                "{UNTRUSTED_NOTICE}\n{}\nholds: {}\nformat: {}\nbytes: {}\nsha256: {}\nexit: {}\n",
                self.file,
                self.holds,
                self.format,
                self.bytes,
                self.sha256,
                self.exit_code
                    .map_or_else(|| "signal".to_owned(), |code| code.to_string())
            )
        };
        if !self.dry_run {
            text.push_str(&format!("pruned: {}\n", self.pruned));
            if let Some(warning) = &self.warning {
                text.push_str(&format!("warning: {warning}\n"));
            }
            append_indented_lines(&mut text, &self.stderr_tail);
        }
        for note in &self.notes {
            text.push_str(&format!("note: {note}\n"));
        }
        text
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, JsonSchema)]
pub struct Rehearsal {
    pub file: String,
    pub scratch_database: String,
    pub tables_source: i64,
    pub tables_restored: i64,
    pub is_restored: bool,
    pub is_dropped: bool,
    pub stderr_tail: Vec<String>,
    pub dry_run: bool,
}

impl Rehearsal {
    fn render(&self) -> String {
        let prefix = if self.dry_run {
            "dry run: the rehearsal was not run\n"
        } else {
            ""
        };
        let mut text = format!(
            "{UNTRUSTED_NOTICE}\n{prefix}{}\nscratch database: {}\ntables in source: {}\ntables restored: {}\nrestored: {}\ndropped: {}\n",
            self.file,
            self.scratch_database,
            self.tables_source,
            self.tables_restored,
            self.is_restored,
            self.is_dropped
        );
        append_indented_lines(&mut text, &self.stderr_tail);
        text
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct PolicySetArgs {
    #[schemars(
        description = "Hours between backups; the interval pg_backup_status reports against."
    )]
    pub schedule_hours: u32,
    #[schemars(
        description = "How many recent backups to keep of each database and content; 0 keeps all."
    )]
    pub keep: u32,
    #[schemars(description = "pg_dump format: custom, directory, tar, or plain.")]
    pub format: String,
    #[serde(default)]
    #[schemars(description = "Save only this schema; empty saves the whole database.")]
    pub schema: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct RehearsalArgs {
    #[schemars(
        description = "Archive file name inside output_dir to restore into the scratch database."
    )]
    pub file: String,
    #[serde(default)]
    #[schemars(
        description = "Show the scratch database name and the archive checks without creating anything."
    )]
    pub dry_run: bool,
    #[serde(default = "default_program_timeout")]
    #[schemars(description = "Seconds before pg_restore is killed (default 3600).")]
    pub timeout_seconds: u64,
}

fn backup_format(text: &str) -> Result<String> {
    let format = text.trim();
    if matches!(format, "plain" | "custom" | "directory" | "tar") {
        return Ok(format.to_owned());
    }
    Err(Error::ArgumentInvalid {
        argument: "format".to_owned(),
        detail: "use plain, custom, directory, or tar".to_owned(),
    })
}

fn policy_path(data_dir: &Path) -> PathBuf {
    data_dir.join(POLICY_FILE)
}

pub(crate) fn has_policy(data_dir: &Path, notices: &NoticeBoard) -> bool {
    !matches!(read_policy(data_dir, notices), Ok(None))
}

pub(super) fn read_policy(data_dir: &Path, notices: &NoticeBoard) -> Result<Option<BackupPolicy>> {
    let path = policy_path(data_dir);
    let bytes = match std::fs::read(&path) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(source) => return Err(Error::ConfigUnreadable { path, source }),
    };
    match serde_json::from_slice::<BackupPolicy>(&bytes) {
        Ok(policy) => {
            notices.recovered(&BACKUP_POLICY, "a backup policy that can be read is stored");
            Ok(Some(policy))
        }
        Err(error) => {
            let moved = move_aside(&path, unix_seconds());
            if moved != MovedAside::Gone {
                notices.happened(
                    BACKUP_POLICY
                        .report(&format!(
                            "the backup policy was damaged ({error}) and {}; no policy counts until a new one is stored",
                            moved.describe(&path)
                        ))
                        .offering(NoticeCall::new(
                            tool_specs::PG_BACKUP_POLICY_SET.name,
                            &json!({"schedule_hours": 24, "keep": 7, "format": "custom"}),
                            "writes the policy anew; put your own numbers in",
                        )),
                );
            }
            Ok(None)
        }
    }
}

pub(crate) fn remind_of_a_backup(
    settings: &Settings,
    identity: Option<&str>,
    notices: &NoticeBoard,
) {
    let unreadable = |what: &str, cause: &str| {
        notices.failing(BACKUP_FOLDER.report(what).because(cause));
    };
    let policy = match read_policy(&settings.paths.data_dir, notices) {
        Ok(Some(policy)) => policy,
        Ok(None) => {
            notices.recovered(
                &BACKUP,
                "no backup policy is stored any more, so nothing is due",
            );
            notices.recovered(&BACKUP_FOLDER, "no backup policy is stored any more");
            return;
        }
        Err(error) => {
            unreadable(
                "the stored backup policy cannot be read",
                &cause_chain(&error).join(": "),
            );
            return;
        }
    };
    let Some(directory) = super::backup_place::own_folder(settings, identity) else {
        return;
    };
    let database = &settings.database.value;
    let wanted = policy.wanted(settings, identity.map(str::to_owned));
    let newest = match super::backup::list_backups(&directory, super::LIST_CAP, Some(&wanted)) {
        Ok(listing) => listing.newest_seconds_ago,
        Err(_) if !directory.exists() => None,
        Err(error) => {
            unreadable(
                "the backup folder cannot be read",
                &cause_chain(&error).join(": "),
            );
            return;
        }
    };
    notices.recovered(
        &BACKUP_FOLDER,
        "the backup policy and its folder can be read again",
    );
    let cause = match newest {
        Some(age) if age < policy.due_after_seconds() => {
            notices.recovered(
                &BACKUP,
                &format!("the database {database} has a fresh backup"),
            );
            return;
        }
        Some(age) => format!(
            "the newest backup is {} hours old, and the policy wants one every {}",
            age.div_euclid(3_600),
            policy.schedule_hours
        ),
        None => format!(
            "there is no backup of {} yet, and the policy wants one every {} hours",
            wanted.scope.shown(),
            policy.schedule_hours
        ),
    };
    notices.failing(
        BACKUP
            .report(&format!("a backup of the database {database} is due"))
            .because(&cause)
            .offering(NoticeCall::new(
                tool_specs::PG_BACKUP_RUN.name,
                &json!({}),
                "takes the backup under the stored policy",
            )),
    );
}

fn backup_file_name(epoch: u128) -> String {
    format!("{BACKUP_PREFIX}{epoch}{BACKUP_SUFFIX}")
}

fn backup_epoch(name: &str) -> Option<u128> {
    let digits = name
        .strip_prefix(BACKUP_PREFIX)?
        .strip_suffix(BACKUP_SUFFIX)?;
    digits
        .bytes()
        .all(|byte| byte.is_ascii_digit())
        .then(|| digits.parse().ok())
        .flatten()
}

fn scratch_database_name(epoch: u128, pid: u32) -> String {
    format!("ownpg_rehearsal_{epoch}_{pid}")
}

fn dump_arguments(scope: &Scope, format: &str, path: &Path) -> Vec<String> {
    let mut arguments = vec![
        connect_to(&scope.database),
        format!("--format={format}"),
        "--no-password".to_owned(),
        format!("--file={}", path.display()),
    ];
    if let Some(schema) = &scope.schema {
        arguments.push(format!("--schema={}", quote_identifier(schema)));
    }
    arguments
}

fn restore_arguments(scratch: &str, schema: Option<&str>, path: &Path) -> Vec<String> {
    let mut arguments = vec![
        connect_to(scratch),
        "--exit-on-error".to_owned(),
        "--no-password".to_owned(),
        "--no-subscriptions".to_owned(),
    ];
    if let Some(schema) = schema {
        arguments.push("--no-publications".to_owned());
        arguments.push(format!("--schema={schema}"));
    }
    arguments.push(path.display().to_string());
    arguments
}

pub(super) fn holds_more_than(listing: &str, schema: &str) -> bool {
    listing
        .lines()
        .filter(|line| !line.starts_with(';'))
        .filter_map(|line| line.split_once(';'))
        .any(|(_, line)| {
            let mut words = line.split_whitespace().skip(2);
            match (words.next(), words.next(), words.next()) {
                (Some("EXTENSION"), ..) => true,
                (Some("SCHEMA"), _, Some(name)) => name != schema,
                _ => false,
            }
        })
}

fn tables_of(listing: &str, schema: Option<&str>) -> Option<i64> {
    if schema.is_some_and(|schema| schema.contains(char::is_whitespace)) {
        return None;
    }
    let count = super::host::listed_tables(listing)
        .iter()
        .filter(|(there, _)| schema.is_none_or(|schema| schema == there))
        .count();
    i64::try_from(count).ok()
}

fn psql_arguments(database: &str, sql: String) -> Vec<String> {
    vec![
        connect_to(database),
        "--no-psqlrc".to_owned(),
        "--no-password".to_owned(),
        "-tA".to_owned(),
        "-c".to_owned(),
        sql,
    ]
}

fn create_schema_arguments(database: &str, schema: &str) -> Vec<String> {
    psql_arguments(
        database,
        format!("CREATE SCHEMA IF NOT EXISTS {}", quote_identifier(schema)),
    )
}

const TABLE_COUNT_SQL: &str = "SELECT count(*) FROM pg_catalog.pg_class c \
     JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace \
     WHERE c.relkind IN ('r', 'p') AND n.nspname <> 'information_schema' AND n.nspname !~ '^pg_' \
       AND NOT EXISTS (SELECT 1 FROM pg_catalog.pg_depend d \
                       WHERE d.classid = 'pg_catalog.pg_class'::pg_catalog.regclass AND d.objid = c.oid AND d.deptype = 'e')";

fn table_count_sql(schema: Option<&str>) -> String {
    match schema {
        Some(schema) => format!(
            "{TABLE_COUNT_SQL} AND n.nspname = {}",
            quote_literal(schema)
        ),
        None => TABLE_COUNT_SQL.to_owned(),
    }
}

pub(super) async fn tables_there(call: &Call, schema: Option<&str>) -> Option<u64> {
    let rows = call
        .engine()
        .catalog_rows(&table_count_sql(schema), &[])
        .await;
    let count = rows
        .ok()?
        .first()
        .and_then(|row| super::catalog::read_column::<i64>(row, 0).ok())?;
    u64::try_from(count).ok()
}

fn failure_status(code: Option<i32>, stderr: &str) -> String {
    let code = code.map_or_else(
        || "signal or timeout".to_owned(),
        |code_text| code_text.to_string(),
    );
    format!(
        "exit {code}: {}",
        tail_lines(stderr, STDERR_TAIL).join("; ")
    )
}

async fn archive_state(call: &Call) -> Result<ArchiveState> {
    let rows = call.engine().catalog_rows(ARCHIVE_SQL, &[]).await?;
    let Some(row) = rows.first() else {
        return Ok(ArchiveState {
            last_archived_at: None,
            failed_count: 0,
            last_failed_at: None,
        });
    };
    Ok(ArchiveState {
        last_archived_at: super::catalog::read_column::<Option<String>>(row, 0)?,
        failed_count: super::catalog::read_column::<i64>(row, 1)?,
        last_failed_at: super::catalog::read_column::<Option<String>>(row, 2)?,
    })
}

fn table_count_arguments(database: &str, schema: Option<&str>) -> Vec<String> {
    psql_arguments(database, table_count_sql(schema))
}

fn table_count(captured: &super::host::Captured) -> Result<i64> {
    captured
        .stdout
        .trim()
        .parse::<i64>()
        .map_err(|error| Error::ProtocolFailed {
            detail: format!("the table count could not be read: {error}"),
        })
}

fn scratch_arguments(scratch: &str) -> Vec<String> {
    vec!["--no-password".to_owned(), scratch.to_owned()]
}

async fn drop_scratch(call: &Call, scratch: &str) -> bool {
    let dropped =
        crate::engine::outside_the_call(super::new_database::drop_made(call, scratch)).await;
    if let Err(error) = &dropped {
        tracing::warn!(%error, database = scratch, "the copy of a rehearsal is still there");
    }
    dropped.is_ok()
}

pub fn policy(call: Call, args: PolicySetArgs) -> BoxFuture<'static, Outcome> {
    Box::pin(async move {
        let format = backup_format(&args.format)?;
        let backup_policy = BackupPolicy {
            schedule_hours: args.schedule_hours,
            keep: args.keep,
            format,
            schema: Some(args.schema.trim().to_owned()).filter(|schema| !schema.is_empty()),
        };
        let data_dir = call.settings().paths.data_dir.clone();
        crate::config::profile::create_private_directory(&data_dir).map_err(|source| {
            Error::ConfigUnwritable {
                path: data_dir.clone(),
                source,
            }
        })?;
        let path = policy_path(&data_dir);
        let notices = Arc::clone(&call.context.notices);
        let old_policy = read_policy(&data_dir, &notices).ok().flatten();
        write_private_json(&path, &backup_policy, "backup policy")?;
        let payload = PolicySet {
            file: path.display().to_string(),
            policy: backup_policy,
        };
        let text = payload.render();
        let is_stored = read_policy(&data_dir, &notices)
            .is_ok_and(|stored| stored.as_ref() == Some(&payload.policy));
        let outcome = Ok(ToolOutput::structured(&payload, text)?
            .with_facts(AuditFacts {
                operation: Some("policy_set".to_owned()),
                statement: Some(path.display().to_string()),
                ..AuditFacts::default()
            })
            .into());
        let undo_call = old_policy.map(|policy| {
            next_call(
                &call,
                tool_specs::PG_BACKUP_POLICY_SET.name,
                json!({"schedule_hours": policy.schedule_hours, "keep": policy.keep, "format": policy.format, "schema": policy.schema.unwrap_or_default()}),
                "stores the old policy again",
            )
        });
        let added_report = AddedReport::new(
            "stored the backup policy; OwnPG reminds from now on and takes no backup by itself",
            change::known_check(is_stored, "the policy file holds what was sent"),
            change::undo_with(
                undo_call.flatten(),
                format!(
                    "store the old policy again, or delete {} to have none",
                    path.display()
                ),
            ),
        )
        .next(next_call(
            &call,
            tool_specs::PG_BACKUP_RUN.name,
            json!({}),
            "take a backup under this policy",
        ));
        change::add_report(&call, outcome, "", added_report).await
    })
}

pub fn status(call: Call, _args: super::health::NoArgs) -> BoxFuture<'static, Outcome> {
    Box::pin(async move {
        let directory = super::host::output_dir(&call).await?;
        let policy = read_policy(&call.settings().paths.data_dir, &call.context.notices)?;
        let wanted = policy
            .as_ref()
            .map(|policy| policy.wanted(call.settings(), call.engine().known_identity()));
        let listing = super::off_the_runtime(move || {
            super::backup::list_backups(&directory, super::LIST_CAP, wanted.as_ref())
        })
        .await??;
        let due = policy
            .as_ref()
            .is_some_and(|policy| match listing.newest_seconds_ago {
                None => true,
                Some(age) => age >= policy.due_after_seconds(),
            });
        let archive = archive_state(&call).await?;
        let payload = BackupStatus {
            directory: listing.directory,
            policy,
            backup_count: listing.backup_entries.len() as u64,
            total_bytes: listing.total_bytes,
            newest_seconds_ago: listing.newest_seconds_ago,
            is_due: due,
            archive,
        };
        let text = payload.render();
        Ok(ToolOutput::structured(&payload, text)?.into())
    })
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct RunArgs {
    #[serde(default)]
    #[schemars(
        description = "Check the setup and return the file that would be written without running pg_dump."
    )]
    pub dry_run: bool,
    #[serde(default)]
    #[schemars(
        description = "Needed only when the run deletes older backups beyond the kept count of the policy."
    )]
    pub confirm: bool,
    #[serde(default = "default_program_timeout")]
    #[schemars(description = "Seconds before pg_dump is killed (default 3600).")]
    pub timeout_seconds: u64,
}

pub fn run(call: Call, args: RunArgs) -> BoxFuture<'static, Outcome> {
    Box::pin(async move {
        let mut notes = super::masking::file_notes(&call);
        let directory = super::host::output_dir(&call).await?;
        let policy = read_policy(&call.settings().paths.data_dir, &call.context.notices)?;
        let scope = Scope::of_call(
            &call,
            policy.as_ref().and_then(|policy| policy.schema.as_deref()),
        );
        let left_out = super::host::note_of_the_scope(&call, &scope).await;
        notes.extend(left_out.clone());
        let format = match &policy {
            Some(policy) => policy.format.clone(),
            None => DEFAULT_FORMAT.to_owned(),
        };
        let format = backup_format(&format)?;
        let name = super::host::output_name("file", &backup_file_name(epoch_nanos()))?;
        let planned = super::host::planned_output(&directory, &name)?;
        let keep = policy.as_ref().map_or(0, |policy| policy.keep);
        let mut contents = Contents {
            table_count: tables_there(&call, scope.schema.as_deref()).await,
            scope,
            has_missed_tables: false,
            is_part: false,
        };
        let (earlier, unknown) = if keep > 0 {
            earlier_backups(&call, &directory).await?
        } else {
            (Vec::new(), Vec::new())
        };
        if keep > 0 && contents.scope.system_identifier.is_none() {
            notes.push(format!(
                "the server does not tell this role which server it is, so the kept count deletes nothing; `GRANT EXECUTE ON FUNCTION pg_catalog.pg_control_system() TO {}` changes that",
                quote_identifier(&call.settings().connection.user.value)
            ));
        } else if !unknown.is_empty() {
            notes.push(format!(
                "nobody can tell which server these older backups are of, or what they hold, so the kept count leaves them where they are: {}; delete them in the backup folder once nobody needs them",
                unknown.join(", ")
            ));
        }
        let Beyond {
            replaced: doomed, ..
        } = beyond_the_kept(&with_the_new(&earlier, &name, &contents), keep);
        let deletes = format!(
            "the policy keeps {keep} backup(s) of each content, so this run deletes {}",
            doomed.join(", ")
        );
        if args.dry_run {
            if !doomed.is_empty() {
                notes.push(format!("{deletes}, and needs `confirm: true`"));
            }
            let payload = BackupRun {
                file: planned.display().to_string(),
                holds: contents.shown(),
                table_count: contents.table_count,
                bytes: 0,
                sha256: String::new(),
                exit_code: None,
                pruned: 0,
                warning: None,
                stderr_tail: Vec::new(),
                format,
                dry_run: true,
                notes,
            };
            let text = payload.render();
            return Ok(ToolOutput::structured(&payload, text)?.into());
        }
        if !args.confirm && !doomed.is_empty() {
            return Err(Error::ConfirmationRequired {
                operation: "pg_backup_run".to_owned(),
                reason: left_out
                    .map_or_else(|| deletes.clone(), |note| format!("{deletes}; {note}")),
                accepts_dry_run: true,
            }
            .into());
        }
        let is_directory = format == "directory";
        let super::host::Prepared {
            path,
            staging,
            in_use,
        } = if is_directory {
            super::host::prepared_directory(&directory, &name)?
        } else {
            super::host::prepared_file(&directory, &name)?
        };
        let arguments = dump_arguments(&contents.scope, &format, &staging);
        let captured = super::host::capture_program(
            &call,
            "pg_dump",
            &arguments,
            timeout_of(args.timeout_seconds),
        )
        .await;
        let captured = match captured {
            Ok(captured) if captured.exit_code == Some(0) => captured,
            Ok(captured) => {
                discard(staging, is_directory).await;
                return Err(Error::SubprocessFailed {
                    program: "pg_dump".to_owned(),
                    status: failure_status(captured.exit_code, &captured.stderr),
                }
                .into());
            }
            Err(error) => {
                discard(staging, is_directory).await;
                return Err(error.into());
            }
        };
        drop(in_use);
        if let Err(error) = std::fs::rename(&staging, &path) {
            discard(staging, is_directory).await;
            return Err(Error::ConfigUnwritable {
                path: path.clone(),
                source: error,
            }
            .into());
        }
        let written = path.clone();
        let (bytes, sha256) = super::off_the_runtime(move || digest(&written)).await??;
        contents.table_count = super::host::table_count_of(&call, &path, format == "plain").await;
        contents.scope.forget_a_server_that_changed(&call).await;
        contents.has_missed_tables = tell_an_empty_backup(&call, &name, &contents).await;
        let is_empty = contents.has_missed_tables;
        if let Err(error) = backup_contents::write(&path, &contents) {
            tracing::warn!(%error, "what a backup holds could not be noted");
        }
        let Beyond { replaced, fuller } =
            beyond_the_kept(&with_the_new(&earlier, &name, &contents), keep);
        let (pruned, warning) = if args.confirm && !is_empty {
            let agreed: Vec<String> = replaced
                .into_iter()
                .filter(|name| doomed.contains(name))
                .collect();
            super::off_the_runtime(move || prune(&directory, &agreed)).await?
        } else {
            (0, None)
        };
        if !fuller.is_empty() {
            notes.push(format!(
                "these older backups hold more tables than the newer ones, so they stay beyond the kept count: {}; delete them in the backup folder once nobody needs them",
                fuller.join(", ")
            ));
        }
        let payload = BackupRun {
            file: path.display().to_string(),
            holds: contents.shown(),
            table_count: contents.table_count,
            bytes,
            sha256,
            exit_code: captured.exit_code,
            pruned,
            warning,
            stderr_tail: tail_lines(&captured.stderr, STDERR_TAIL),
            format,
            dry_run: false,
            notes,
        };
        let text = payload.render();
        let outcome = Ok(ToolOutput::structured(&payload, text)?
            .with_facts(AuditFacts {
                operation: Some("backup".to_owned()),
                statement: Some(payload.file.clone()),
                statement_hash: Some(payload.sha256.clone()),
                ..AuditFacts::default()
            })
            .into());
        let mut added_report = AddedReport::new(
            format!("wrote the backup {name} of {}", contents.scope.shown()),
            change::known_check(
                payload.bytes > 0 && !is_empty,
                match payload.table_count {
                    Some(count) => format!(
                        "the file is there and holds {} bytes with {count} table(s)",
                        payload.bytes
                    ),
                    None => format!("the file is there and holds {} bytes", payload.bytes),
                },
            ),
            change::no_undo(
                "it changed nothing in the database; the backups the policy removed are gone",
            ),
        );
        if payload.format == "plain" {
            added_report = added_report.next(next_call(
                &call,
                tool_specs::PG_RESTORE.name,
                json!({"file": name, "new_database": "NEW_DATABASE"}),
                "prove that it can be restored, into a new database of its own; drop that one afterwards",
            ));
        } else {
            added_report = added_report
                .next(next_call(
                    &call,
                    tool_specs::PG_BACKUP_CHECK.name,
                    json!({"file": name}),
                    "prove that the archive can be read",
                ))
                .next(next_call(
                    &call,
                    tool_specs::PG_RESTORE_REHEARSAL.name,
                    json!({"file": name}),
                    "prove that it can be restored",
                ));
        }
        change::add_report(&call, outcome, "", added_report).await
    })
}

async fn discard(path: PathBuf, is_directory: bool) {
    let _ = super::off_the_runtime(move || {
        if is_directory {
            std::fs::remove_dir_all(path)
        } else {
            std::fs::remove_file(path)
        }
    })
    .await;
}

fn epoch_nanos() -> u128 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| elapsed.as_nanos())
        .unwrap_or(0)
}

fn digest(path: &Path) -> Result<(u64, String)> {
    let metadata = std::fs::symlink_metadata(path).map_err(|source| Error::ConfigUnreadable {
        path: path.to_path_buf(),
        source,
    })?;
    if metadata.is_dir() {
        return directory_digest(path, 0);
    }
    let mut file = std::fs::File::open(path).map_err(|source| Error::ConfigUnreadable {
        path: path.to_path_buf(),
        source,
    })?;
    hash_reader(&mut file)
}

fn hash_reader(reader: &mut impl Read) -> Result<(u64, String)> {
    use sha2::{Digest as _, Sha256};
    let mut hasher = Sha256::new();
    let mut buffer = vec![0_u8; 64 * 1024];
    let mut total_bytes = 0_u64;
    loop {
        let read = reader
            .read(&mut buffer)
            .map_err(|source| Error::ConfigUnreadable {
                path: PathBuf::new(),
                source,
            })?;
        if read == 0 {
            break;
        }
        hasher.update(buffer.get(..read).unwrap_or(&buffer));
        total_bytes = total_bytes.saturating_add(read as u64);
    }
    Ok((total_bytes, format_hex(&hasher.finalize())))
}

fn format_hex(bytes: &[u8]) -> String {
    let mut text = String::with_capacity(bytes.len().saturating_mul(2));
    for byte in bytes {
        text.push_str(&format!("{byte:02x}"));
    }
    text
}

fn directory_digest(path: &Path, depth: u32) -> Result<(u64, String)> {
    use sha2::{Digest as _, Sha256};
    let mut files = Vec::new();
    collect_files(path, depth, &mut files);
    files.sort();
    let mut hasher = Sha256::new();
    let mut total_bytes = 0_u64;
    for file_path in files {
        let mut file =
            std::fs::File::open(&file_path).map_err(|source| Error::ConfigUnreadable {
                path: file_path.clone(),
                source,
            })?;
        let (bytes, hash) = hash_reader(&mut file)?;
        total_bytes = total_bytes.saturating_add(bytes);
        let relative = file_path
            .strip_prefix(path)
            .unwrap_or(&file_path)
            .display()
            .to_string();
        hasher.update(relative.as_bytes());
        hasher.update(b"\0");
        hasher.update(hash.as_bytes());
        hasher.update(b"\0");
    }
    Ok((total_bytes, format_hex(&hasher.finalize())))
}

fn collect_files(directory: &Path, depth: u32, files: &mut Vec<PathBuf>) {
    if depth > DIRECTORY_WALK_DEPTH {
        return;
    }
    let Ok(directory_entries) = std::fs::read_dir(directory) else {
        return;
    };
    for directory_entry in directory_entries.filter_map(std::result::Result::ok) {
        let Ok(metadata) = std::fs::symlink_metadata(directory_entry.path()) else {
            continue;
        };
        if metadata.file_type().is_symlink() {
            continue;
        }
        if metadata.is_dir() {
            collect_files(&directory_entry.path(), depth + 1, files);
        } else {
            files.push(directory_entry.path());
        }
    }
}

fn with_the_new(earlier: &[Kept], name: &str, contents: &Contents) -> Vec<Kept> {
    let mut backups = earlier.to_vec();
    backups.push(Kept {
        name: name.to_owned(),
        contents: contents.clone(),
    });
    backups
}

fn own_backups(directory: &Path) -> Result<Vec<String>> {
    let directory_entries =
        std::fs::read_dir(directory).map_err(|source| Error::ConfigUnreadable {
            path: directory.to_path_buf(),
            source,
        })?;
    let mut backups: Vec<(u128, String)> = directory_entries
        .filter_map(std::result::Result::ok)
        .filter(|directory_entry| {
            directory_entry
                .file_type()
                .is_ok_and(|file_type| !file_type.is_symlink())
        })
        .map(|directory_entry| directory_entry.file_name().to_string_lossy().into_owned())
        .filter_map(|name| backup_epoch(&name).map(|epoch| (epoch, name)))
        .collect();
    backups.sort();
    Ok(backups.into_iter().map(|(_, name)| name).collect())
}

async fn earlier_backups(call: &Call, directory: &Path) -> Result<(Vec<Kept>, Vec<String>)> {
    let folder = directory.to_path_buf();
    let names = super::off_the_runtime(move || {
        backup_contents::forget_the_gone(&folder);
        own_backups(&folder)
    })
    .await??;
    let mut earlier = Vec::new();
    let mut unknown = Vec::new();
    for name in names {
        let path = directory.join(&name);
        let contents = match backup_contents::read(&path) {
            Some(contents) if contents.table_count.is_some() => Some(contents),
            Some(contents) => Some(counted_again(call, &path, contents).await),
            None => describe_an_earlier_one(call, &path).await,
        };
        match contents {
            Some(contents) if contents.scope.system_identifier.is_some() => {
                earlier.push(Kept { name, contents });
            }
            _ => unknown.push(name),
        }
    }
    Ok((earlier, unknown))
}

async fn counted_again(call: &Call, path: &Path, contents: Contents) -> Contents {
    let counted = match super::host::archive_listing(call, path).await {
        Ok(listing) => backup_contents::counted_again(&listing, contents),
        Err(_) => Contents {
            table_count: super::host::table_count_of(call, path, true).await,
            ..contents
        },
    };
    if let Err(error) = backup_contents::write(path, &counted) {
        tracing::warn!(%error, "what an earlier backup holds could not be noted");
    }
    counted
}

async fn describe_an_earlier_one(call: &Call, path: &Path) -> Option<Contents> {
    let listing = super::host::archive_listing(call, path).await.ok()?;
    let contents =
        backup_contents::of_an_earlier_archive(&listing, &call.settings().server_label())?;
    if let Err(error) = backup_contents::write(path, &contents) {
        tracing::warn!(%error, "what an earlier backup holds could not be noted");
    }
    Some(contents)
}

async fn tell_an_empty_backup(call: &Call, name: &str, contents: &Contents) -> bool {
    let notices = &call.context.notices;
    if contents.table_count != Some(0) {
        if contents.table_count.is_some() {
            notices.recovered(&BACKUP_EMPTY, "a backup with tables is there");
        }
        return false;
    }
    let Some(there @ 1..) = tables_there(call, None).await else {
        return false;
    };
    notices.failing(
        BACKUP_EMPTY
            .report(&format!(
                "the backup {name} of {} holds no table, and the database has {there}; no older backup was deleted",
                contents.scope.shown()
            ))
            .offering(NoticeCall::new(
                tool_specs::PG_BACKUP_RUN.name,
                &json!({}),
                "saves the whole database, unless the policy names one schema",
            )),
    );
    true
}

fn prune(directory: &Path, doomed: &[String]) -> (u64, Option<String>) {
    let mut pruned = 0_u64;
    let mut warning = None;
    for name in doomed {
        let path = directory.join(name);
        let Ok(metadata) = std::fs::symlink_metadata(&path) else {
            continue;
        };
        let outcome = if metadata.is_dir() {
            std::fs::remove_dir_all(&path)
        } else {
            std::fs::remove_file(&path)
        };
        match outcome {
            Ok(()) => {
                backup_contents::remove(&path);
                pruned = pruned.saturating_add(1);
            }
            Err(error) => warning = Some(format!("could not remove {name}: {error}")),
        }
    }
    (pruned, warning)
}

pub fn rehearsal(call: Call, args: RehearsalArgs) -> BoxFuture<'static, Outcome> {
    Box::pin(async move {
        let name = super::host::output_name("file", &args.file)?;
        let path = super::backup_place::input_of_the_call(&call, "file", &name).await?;
        let database = call.settings().database.value.clone();
        let is_limit = call.settings().reach().is_limit;
        let saved = backup_contents::read(&path).filter(|contents| !contents.is_part && !is_limit);
        let is_noted_as_whole = saved
            .as_ref()
            .is_some_and(|contents| contents.scope.schema.is_none());
        let saved_schema = saved
            .and_then(|contents| contents.scope.schema)
            .filter(|schema| !schema.is_empty());
        let schema = saved_schema
            .clone()
            .unwrap_or_else(|| call.settings().schema.value.clone());
        let scratch = scratch_database_name(epoch_nanos(), std::process::id());
        if args.dry_run {
            let payload = Rehearsal {
                file: path.display().to_string(),
                scratch_database: scratch,
                tables_source: 0,
                tables_restored: 0,
                is_restored: false,
                is_dropped: false,
                stderr_tail: Vec::new(),
                dry_run: true,
            };
            let text = payload.render();
            return Ok(ToolOutput::structured(&payload, text)?.into());
        }
        let listing = super::host::archive_listing(&call, &path).await?;
        let is_whole = !is_limit
            && saved_schema.is_none()
            && (is_noted_as_whole || holds_more_than(&listing, &schema));
        let compared = (!is_whole).then_some(schema.as_str());
        let created = super::host::capture_program(
            &call,
            "createdb",
            &scratch_arguments(&scratch),
            SMALL_STEP_TIMEOUT,
        )
        .await;
        match created {
            Ok(captured) if captured.exit_code == Some(0) => {}
            Ok(captured) => {
                let status = failure_status(captured.exit_code, &captured.stderr);
                let failure = Error::SubprocessFailed {
                    program: "createdb".to_owned(),
                    status,
                };
                return Err(drop_after_failure(&call, &scratch, failure.into()).await);
            }
            Err(error) => {
                return Err(drop_after_failure(&call, &scratch, error.into()).await);
            }
        }
        let prepared = if is_whole {
            create_schema_arguments(&scratch, "public")
        } else {
            create_schema_arguments(&scratch, &schema)
        };
        match super::host::capture_program(&call, "psql", &prepared, SMALL_STEP_TIMEOUT).await {
            Ok(captured) if captured.exit_code == Some(0) => {}
            Ok(captured) => {
                let status = failure_status(captured.exit_code, &captured.stderr);
                let failure = Error::SubprocessFailed {
                    program: "psql".to_owned(),
                    status,
                };
                return Err(drop_after_failure(&call, &scratch, failure.into()).await);
            }
            Err(error) => {
                return Err(drop_after_failure(&call, &scratch, error.into()).await);
            }
        }
        let restore = super::host::capture_program(
            &call,
            "pg_restore",
            &restore_arguments(&scratch, compared, &path),
            timeout_of(args.timeout_seconds),
        )
        .await;
        let restored_count = super::host::capture_program(
            &call,
            "psql",
            &table_count_arguments(&scratch, compared),
            SMALL_STEP_TIMEOUT,
        )
        .await;
        let source_count = super::host::capture_program(
            &call,
            "psql",
            &table_count_arguments(&database, compared),
            SMALL_STEP_TIMEOUT,
        )
        .await;
        let counted = async {
            let restore = restore?;
            let tables_source = table_count(&source_count?)?;
            Ok::<_, Error>((restore, tables_source, table_count(&restored_count?)?))
        };
        let (restore, tables_source, tables_restored) = match counted.await {
            Ok(counted) => counted,
            Err(error) => return Err(drop_after_failure(&call, &scratch, error.into()).await),
        };
        let dropped = drop_scratch(&call, &scratch).await;
        let tables_saved = tables_of(&listing, compared).unwrap_or(tables_source);
        let is_empty_by_mistake = tables_saved == 0 && tables_source > 0;
        let is_withheld = super::masking::may_hide_something(&call);
        let payload = Rehearsal {
            file: path.display().to_string(),
            scratch_database: scratch,
            tables_source,
            tables_restored,
            is_restored: restore.exit_code == Some(0)
                && tables_restored == tables_saved
                && !is_empty_by_mistake,
            is_dropped: dropped,
            stderr_tail: if is_withheld {
                Vec::new()
            } else {
                tail_lines(&restore.stderr, STDERR_TAIL)
            },
            dry_run: false,
        };
        let text = payload.render();
        let outcome = Ok(ToolOutput::structured(&payload, text)?
            .with_facts(AuditFacts {
                operation: Some("restore_rehearsal".to_owned()),
                statement: Some(payload.file.clone()),
                row_count: Some(u64::try_from(payload.tables_restored).unwrap_or_default()),
                ..AuditFacts::default()
            })
            .into());
        let added_report = AddedReport::new(
            "restored the backup into a database of its own and compared it",
            change::known_check(
                payload.is_restored,
                format!(
                    "pg_restore ended {}, and {} of the {tables_saved} table(s) of the backup are in the restored copy{}",
                    if restore.exit_code == Some(0) {
                        "without an error"
                    } else if is_withheld {
                        "with an error, whose text is withheld because masking rules are set and a line can hold row values"
                    } else {
                        "with an error, which stderr_tail shows"
                    },
                    payload.tables_restored,
                    match (tables_saved, payload.tables_source) {
                        (0, 0) => "; there was no table to compare".to_owned(),
                        (saved, now) if saved == now => String::new(),
                        (_, now) => format!(
                            "; {} has {now} table(s) today",
                            compared.map_or_else(
                                || "the database".to_owned(),
                                |schema| format!("the schema `{schema}`")
                            )
                        ),
                    }
                ),
            ),
            change::undo_with(
                next_call(
                    &call,
                    tool_specs::PG_DATABASE.name,
                    json!({"operation": "drop", "name": payload.scratch_database}),
                    "drops the copy that is still there",
                )
                .filter(|_| !payload.is_dropped),
                if payload.is_dropped {
                    "the copy was dropped again; nothing is left to undo"
                } else {
                    "the copy could not be dropped; drop it with this call"
                },
            ),
        );
        change::add_report(&call, outcome, "", added_report).await
    })
}

pub fn routes() -> Result<Vec<Route>> {
    Ok(vec![
        route::<PolicySetArgs, WithChange<PolicySet>, _>(
            &tool_specs::PG_BACKUP_POLICY_SET,
            POLICY_SET_DESCRIPTION,
            policy,
        )?,
        route::<super::health::NoArgs, BackupStatus, _>(
            &tool_specs::PG_BACKUP_STATUS,
            STATUS_DESCRIPTION,
            status,
        )?,
        route::<RunArgs, WithChange<BackupRun>, _>(
            &tool_specs::PG_BACKUP_RUN,
            RUN_DESCRIPTION,
            run,
        )?,
        route::<RehearsalArgs, WithChange<Rehearsal>, _>(
            &tool_specs::PG_RESTORE_REHEARSAL,
            REHEARSAL_DESCRIPTION,
            rehearsal,
        )?,
    ])
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::notices::ProblemLevel;

    #[test]
    fn a_policy_round_trips_through_the_data_dir() {
        let directory = tempfile::tempdir().unwrap();
        let notices = NoticeBoard::in_memory();
        assert_eq!(read_policy(directory.path(), &notices).unwrap(), None);
        let policy = BackupPolicy {
            schedule_hours: 6,
            keep: 14,
            format: "custom".to_owned(),
            schema: Some("app".to_owned()),
        };
        let path = policy_path(directory.path());
        write_private_json(&path, &policy, "backup policy").unwrap();
        assert_eq!(
            read_policy(directory.path(), &notices).unwrap(),
            Some(policy)
        );
    }

    #[test]
    fn a_damaged_policy_is_set_aside_and_told_and_none_counts() {
        let directory = tempfile::tempdir().unwrap();
        std::fs::write(policy_path(directory.path()), b"{ not json").unwrap();
        let notices = NoticeBoard::in_memory();
        assert_eq!(read_policy(directory.path(), &notices).unwrap(), None);
        assert!(!policy_path(directory.path()).exists());
        let told = notices.take_news_for("ana", &[]);
        assert!(
            told[0].message.contains("backup-policy.damaged-"),
            "{told:?}"
        );
        write_policy(directory.path());
        let of_an_earlier_version = read_policy(directory.path(), &notices).unwrap().unwrap();
        assert_eq!(
            of_an_earlier_version.schema, None,
            "it saves everything now"
        );
        assert_eq!(
            notices.take_news_for("ana", &[])[0].level,
            ProblemLevel::Recovered
        );
        assert_eq!(std::fs::read_dir(directory.path()).unwrap().count(), 2);
    }

    fn write_policy(data_dir: &Path) {
        std::fs::write(
            policy_path(data_dir),
            r#"{"schedule_hours": 24, "keep": 2, "format": "custom"}"#,
        )
        .unwrap();
    }

    #[test]
    fn a_policy_that_cannot_be_read_is_a_problem_and_never_the_end_of_a_due_backup() {
        let folder = tempfile::tempdir().unwrap();
        let env = crate::config::Environment::default().with_var("OWNPG_DATABASE", "app");
        let paths = crate::config::AppPaths::from_base(
            folder.path().join("config"),
            folder.path().join("data"),
        );
        let sources = crate::config::Sources {
            env: &env,
            paths,
            keychain: None,
        };
        let (settings, _) =
            crate::config::resolve(crate::config::FlagLayer::default(), sources).unwrap();
        let data_dir = &settings.paths.data_dir;
        std::fs::create_dir_all(data_dir).unwrap();
        write_policy(data_dir);
        let notices = NoticeBoard::in_memory();
        remind_of_a_backup(&settings, None, &notices);
        assert!(notices.is_failing(&BACKUP));
        std::fs::remove_file(policy_path(data_dir)).unwrap();
        std::fs::create_dir(policy_path(data_dir)).unwrap();
        remind_of_a_backup(&settings, None, &notices);
        assert!(notices.is_failing(&BACKUP), "the backup is still due");
        assert!(notices.is_failing(&BACKUP_FOLDER));
        std::fs::remove_dir(policy_path(data_dir)).unwrap();
        write_policy(data_dir);
        remind_of_a_backup(&settings, None, &notices);
        assert!(!notices.is_failing(&BACKUP_FOLDER));
    }

    #[test]
    fn only_the_four_backup_formats_are_accepted() {
        for format in ["plain", "custom", "directory", "tar"] {
            assert_eq!(backup_format(format).unwrap(), format);
        }
        for bad in ["", "sql", "CUSTOM", "tar.gz", "custom;"] {
            assert!(backup_format(bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn names_and_arguments_are_built_without_a_round_trip() {
        assert_eq!(
            backup_file_name(1_700_000_000),
            "ownpg-backup-1700000000.dump"
        );
        assert_eq!(scratch_database_name(42, 7), "ownpg_rehearsal_42_7");
        let path = Path::new("/backups/ownpg-backup-5.dump");
        let mut scope = Scope {
            server: "local_5432".to_owned(),
            system_identifier: Some("7581234567890123456".to_owned()),
            database: "app".to_owned(),
            schema: None,
        };
        let whole = [
            "--dbname=dbname='app'",
            "--format=custom",
            "--no-password",
            "--file=/backups/ownpg-backup-5.dump",
        ];
        assert_eq!(dump_arguments(&scope, "custom", path), whole);
        scope.schema = Some("it's".to_owned());
        assert_eq!(
            dump_arguments(&scope, "custom", path).last().unwrap(),
            "--schema=\"it's\""
        );
        assert_eq!(
            restore_arguments("ownpg_rehearsal_7", Some("app"), path),
            vec![
                "--dbname=dbname='ownpg_rehearsal_7'".to_owned(),
                "--exit-on-error".to_owned(),
                "--no-password".to_owned(),
                "--no-subscriptions".to_owned(),
                "--no-publications".to_owned(),
                "--schema=app".to_owned(),
                "/backups/ownpg-backup-5.dump".to_owned(),
            ]
        );
        assert!(
            !restore_arguments("ownpg_rehearsal_7", None, path)
                .iter()
                .any(|part| part.starts_with("--schema") || part == "--no-publications")
        );
        for (listing, is_more) in [
            ("3; 3079 1 EXTENSION - citext \n", true),
            ("7; 2615 1 SCHEMA - bill boss\n", true),
            (
                "7; 2615 1 SCHEMA - app boss\n1; 1259 1 TABLE app a boss\n",
                false,
            ),
            (";7; 2615 1 SCHEMA - bill boss\n", false),
        ] {
            assert_eq!(holds_more_than(listing, "app"), is_more, "{listing}");
        }
        let arguments = create_schema_arguments("ownpg_rehearsal_7", "it's");
        assert!(
            arguments
                .iter()
                .any(|part| part == "CREATE SCHEMA IF NOT EXISTS \"it's\"")
        );
        let arguments = table_count_arguments("ownpg_rehearsal_7", Some("it's"));
        assert_eq!(arguments[0], "--dbname=dbname='ownpg_rehearsal_7'");
        assert!(arguments[5].ends_with("AND n.nspname = 'it''s'"));
        assert_eq!(
            table_count_arguments("ownpg_rehearsal_7", None)[5],
            TABLE_COUNT_SQL
        );
    }

    #[test]
    fn only_the_dumps_this_tool_wrote_count_and_a_removed_one_leaves_nothing() {
        let directory = tempfile::tempdir().unwrap();
        for name in [
            "ownpg-backup-900.dump",
            "ownpg-backup-1000.dump",
            "ownpg-backup-2000.dump",
            "ownpg-backup-2000.dump.ownpg-partial",
            "ownpg-backup-before-upgrade.dump",
            "ownpg-backup-.dump",
        ] {
            std::fs::write(directory.path().join(name), b"x").unwrap();
        }
        let own = own_backups(directory.path()).unwrap();
        assert_eq!(
            own,
            [
                "ownpg-backup-900.dump",
                "ownpg-backup-1000.dump",
                "ownpg-backup-2000.dump"
            ]
        );
        let contents = Contents {
            scope: Scope {
                server: "local_5432".to_owned(),
                system_identifier: Some("7581234567890123456".to_owned()),
                database: "app".to_owned(),
                schema: None,
            },
            table_count: Some(1),
            has_missed_tables: false,
            is_part: false,
        };
        backup_contents::write(&directory.path().join(&own[0]), &contents).unwrap();
        assert_eq!(prune(directory.path(), &own[..2]), (2, None));
        let mut left: Vec<String> = std::fs::read_dir(directory.path())
            .unwrap()
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .collect();
        left.sort();
        assert_eq!(
            left,
            [
                "ownpg-backup-.dump",
                "ownpg-backup-2000.dump",
                "ownpg-backup-2000.dump.ownpg-partial",
                "ownpg-backup-before-upgrade.dump",
            ]
        );
    }

    #[test]
    fn the_scratch_name_carries_the_epoch_suffix() {
        let name = scratch_database_name(86_400, 7);
        assert!(name.starts_with("ownpg_rehearsal_"));
        assert_eq!(name.trim_start_matches("ownpg_rehearsal_"), "86400_7");
    }

    #[test]
    fn the_stderr_tail_keeps_the_last_non_empty_lines() {
        let text = "one\n\n two \nthree\nfour\n";
        assert_eq!(
            tail_lines(text, 2),
            vec!["three".to_owned(), "four".to_owned()]
        );
        assert!(tail_lines("", 3).is_empty());
    }

    #[test]
    fn a_rehearsal_render_names_its_counts_and_flags() {
        let rehearsal = Rehearsal {
            file: "/backups/ownpg-backup-1.dump".to_owned(),
            scratch_database: "ownpg_rehearsal_1".to_owned(),
            tables_source: 5,
            tables_restored: 5,
            is_restored: true,
            is_dropped: true,
            stderr_tail: vec!["a notice".to_owned()],
            dry_run: false,
        };
        let text = rehearsal.render();
        assert!(text.contains("ownpg_rehearsal_1"));
        assert!(text.contains("tables in source: 5"));
        assert!(text.contains("tables restored: 5"));
        assert!(text.contains("restored: true"));
        assert!(text.contains("a notice"));
        let dry = Rehearsal {
            tables_source: 0,
            tables_restored: 0,
            is_restored: false,
            is_dropped: false,
            stderr_tail: Vec::new(),
            dry_run: true,
            ..rehearsal
        };
        assert!(dry.render().contains("dry run"));
    }

    #[test]
    fn a_backup_run_render_reports_the_dry_run_and_the_format() {
        let dry = BackupRun {
            file: "/backups/ownpg-backup-1.dump".to_owned(),
            holds: "the whole database `app`, 3 table(s)".to_owned(),
            table_count: Some(3),
            bytes: 0,
            sha256: String::new(),
            exit_code: None,
            pruned: 0,
            warning: None,
            stderr_tail: Vec::new(),
            format: "custom".to_owned(),
            dry_run: true,
            notes: Vec::new(),
        };
        let text = dry.render();
        assert!(text.contains("dry run"));
        assert!(text.contains("holds: the whole database `app`, 3 table(s)\nformat: custom"));
        assert!(text.contains("ownpg-backup-1.dump"));
    }
}
