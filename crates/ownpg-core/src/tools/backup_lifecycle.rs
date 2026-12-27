use std::collections::BTreeSet;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use futures_util::future::BoxFuture;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use super::backup::{BackupListing, RehearsalResult, Wanted};
use super::backup_contents::{self, BACKUP_PREFIX, Beyond, Contents, Kept, Scope, beyond_the_kept};
use super::change::{self, AddedReport, TypedCall, WithChange};
use super::host::{Captured, connect_to, tail_error};
use super::lifecycle_checks::OfferedCall;
use super::new_database::drop_after_failure;
use super::run_once::unix_seconds;
use super::{
    AuditFacts, Call, DIRECTORY_WALK_DEPTH, Outcome, Remark, Route, ToolFailure, ToolOutput, route,
    tail_lines, write_private_json,
};
use crate::config::Settings;
use crate::config::programs::find_program;
use crate::error::{Error, Result, cause_chain};
use crate::notices::{
    BACKUP, BACKUP_EMPTY, BACKUP_FOLDER, BACKUP_POLICY, MovedAside, NoticeBoard, WhoCanFix,
    move_aside,
};
use crate::render::{append_indented_lines, quote_identifier, quote_literal};
use crate::shape::UNTRUSTED_NOTICE;
use crate::tool_specs;

const POLICY_SET_DESCRIPTION: &str = "Write the backup policy into the OwnPG data directory as backup-policy.json with mode 0600. One policy counts for every server and database that uses this data directory. It says how often a backup is due in schedule_hours (1 or more), how many recent backups to keep of each database and content, the pg_dump format to take (custom, directory, tar, or plain), and, only when wanted, one schema in place of the whole database, which has to be in the served database. The answer says so when no backup can be taken here, as over an SSH tunnel or without pg_dump. pg_backup_status reads it to decide whether a backup is due and pg_backup_run uses its format. It writes only that one file and changes no database. To have no policy, the operator deletes the file.";

const STATUS_DESCRIPTION: &str = "Report whether a backup is due: the output_dir path, the stored policy, which counts for every server and database of this data directory, the number of backups, the bytes in that folder, the age of the newest one that holds what the policy wants, the last pg_restore_rehearsal, and the PostgreSQL archiver state from pg_stat_archiver with the last archived time, failure count, last failure time, and whether the archive fails now. is_due is true when a policy exists and no backup is present or the newest one is at least schedule_hours old. notes say what stops a backup here and which backups the kept count never deletes. It reads the directory and the archiver only and changes nothing.";

const RUN_DESCRIPTION: &str = "Run pg_dump on the host for the connected database, whole with every schema and extension, into output_dir as ownpg-backup-<unix nanoseconds>.dump, using the stored policy format (custom when no policy exists). Name `schema` to save only that schema; on a server that the operator limited to one schema it saves that schema. dry_run looks for pg_dump, its version, and the connection, and returns the file that would be written without taking the dump. The kept count of the policy counts per database and content: an older backup goes only when that many newer ones hold the same or more, with at least as many tables. A backup that holds no table while the database has some is a problem and deletes nothing. A run asks for confirm only when it deletes older backups, and it names them. No tool deletes any other backup; the operator does that in the folder. It reports the file, what it holds, byte size, sha256, exit code, and the last stderr lines, and a non-zero exit is an error. While masking rules exist, the file still holds the real values, and the answer says so. The password never reaches the command line.";

const REHEARSAL_DESCRIPTION: &str = "Prove a backup can be restored without touching the live database: create an empty scratch database named ownpg_rehearsal_<unix nanoseconds>_<process id> with the encoding and locale of the source, pg_restore the named archive from output_dir into it with --exit-on-error and without owners and rights, compare the tables in it by name with the tables that the backup holds, then drop the scratch database in every path. dry_run reads the archive, looks for the programs, the connection, and the right to create a database, and returns the scratch database name without creating it. is_restored is true only when the restore succeeded and every table of the backup is there; the check also says when the source database has another number of tables today. pg_backup_list shows the result beside the file.";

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

const ARCHIVE_SQL: &str = "SELECT a.last_archived_time::text, a.failed_count::bigint, a.last_failed_time::text, s.is_on, \
     s.is_on AND COALESCE(a.last_failed_time > COALESCE(a.last_archived_time, '-infinity'::timestamptz), false) \
     FROM pg_catalog.pg_stat_archiver a, (SELECT pg_catalog.current_setting('archive_mode') = 'always' \
       OR (pg_catalog.current_setting('archive_mode') = 'on' AND NOT pg_catalog.pg_is_in_recovery()) AS is_on) s";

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
            "{UNTRUSTED_NOTICE}\nbackup policy written to {}\nschedule: {}\ncounts for: every server and database that uses this data directory\n",
            self.file,
            self.policy.shown()
        )
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, JsonSchema)]
pub struct ArchiveState {
    pub last_archived_at: Option<String>,
    pub failed_count: i64,
    pub last_failed_at: Option<String>,
    pub is_on: bool,
    pub is_failing: bool,
}

impl ArchiveState {
    pub(super) fn failure_note(&self) -> Option<String> {
        self.is_failing.then(|| {
            format!(
                "the WAL archive fails now: last copy that worked: {}, last failure: {}. WAL piles up in pg_wal until that disk is full, and no moment after the last copy can be restored. The server log names the cause; the operator corrects `archive_command` or frees space where the archive is",
                shown(&self.last_archived_at),
                shown(&self.last_failed_at)
            )
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, JsonSchema)]
pub struct BackupStatus {
    pub directory: String,
    pub policy: Option<BackupPolicy>,
    pub backup_count: u64,
    pub total_bytes: u64,
    pub newest_seconds_ago: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_rehearsal: Option<RehearsalResult>,
    pub is_due: bool,
    pub archive: ArchiveState,
}

fn shown(text: &Option<String>) -> &str {
    text.as_deref().unwrap_or("never")
}

impl BackupStatus {
    fn render(&self) -> String {
        let mut text = format!(
            "{UNTRUSTED_NOTICE}\n{}\nbackups: {}\nbytes in the folder: {}\n",
            self.directory, self.backup_count, self.total_bytes
        );
        match self.newest_seconds_ago {
            Some(age) => text.push_str(&format!("newest: {age} s ago\n")),
            None => text.push_str("newest: none\n"),
        }
        if let Some(rehearsal) = &self.last_rehearsal {
            text.push_str(&format!(
                "last rehearsal: {}, {}\n",
                rehearsal.file,
                rehearsal.shown()
            ));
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
                if self.sha256.is_empty() {
                    "not computed"
                } else {
                    &self.sha256
                },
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
        description = "Hours between backups, 1 or more; the interval pg_backup_status reports against."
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
        description = "Read the archive, look for the programs and the rights, and return the scratch database name without creating anything."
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

fn policy_in(bytes: &[u8]) -> std::result::Result<BackupPolicy, String> {
    let policy: BackupPolicy = serde_json::from_slice(bytes).map_err(|error| error.to_string())?;
    if policy.schedule_hours == 0 {
        return Err("schedule_hours is 0, which is no interval".to_owned());
    }
    if backup_format(&policy.format).is_err() {
        return Err("the format is none of custom, directory, tar, and plain".to_owned());
    }
    Ok(policy)
}

pub(super) fn read_policy(data_dir: &Path, notices: &NoticeBoard) -> Result<Option<BackupPolicy>> {
    let path = policy_path(data_dir);
    let bytes = match std::fs::read(&path) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(source) => return Err(Error::ConfigUnreadable { path, source }),
    };
    match policy_in(&bytes) {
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
                        .offering(
                            OfferedCall::StoreAnyPolicy
                                .notice("writes the policy anew; put your own numbers in"),
                        ),
                );
            }
            Ok(None)
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DumpProgram {
    Fits,
    Older,
    Missing,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Stop {
    NotLoaded,
    Tunnel,
    NoProgram,
    OlderProgram,
}

impl Stop {
    const fn what(self) -> &'static str {
        match self {
            Self::NotLoaded => {
                "pg_backup_run is not loaded with this access mode and these tool groups"
            }
            Self::Tunnel => "pg_dump cannot use the SSH tunnel of OwnPG",
            Self::NoProgram => "pg_dump is not on this machine",
            Self::OlderProgram => "pg_dump is older than the server",
        }
    }

    const fn step(self) -> &'static str {
        match self {
            Self::NotLoaded => {
                "start OwnPG with an access mode that reads and with the tool group `host`"
            }
            Self::Tunnel => "give OwnPG an address of the server that it reaches directly",
            Self::NoProgram => {
                "install the PostgreSQL client programs, or name their folder in `pg_bindir`"
            }
            Self::OlderProgram => {
                "install the client programs of the server's version, and name their folder in `pg_bindir`"
            }
        }
    }
}

fn stops_of(is_loaded: bool, has_tunnel: bool, program: DumpProgram) -> Vec<Stop> {
    let of_the_program = match program {
        DumpProgram::Fits => None,
        DumpProgram::Older => Some(Stop::OlderProgram),
        DumpProgram::Missing => Some(Stop::NoProgram),
    };
    [
        (!is_loaded).then_some(Stop::NotLoaded),
        has_tunnel.then_some(Stop::Tunnel),
        of_the_program,
    ]
    .into_iter()
    .flatten()
    .collect()
}

fn stops_with(settings: &Settings, program: DumpProgram) -> Vec<Stop> {
    stops_of(
        tool_specs::PG_BACKUP_RUN.loads_for(settings),
        settings.ssh.is_some(),
        program,
    )
}

fn told_stops(stops: &[Stop]) -> Option<(String, String)> {
    if stops.is_empty() {
        return None;
    }
    let joined = |part: fn(Stop) -> &'static str, between: &str| {
        stops
            .iter()
            .map(|stop| part(*stop))
            .collect::<Vec<_>>()
            .join(between)
    };
    Some((
        format!(
            "OwnPG cannot take a backup here: {}",
            joined(Stop::what, ", and ")
        ),
        format!(
            "{}; or delete {POLICY_FILE} in the data directory when another program takes the backups",
            joined(Stop::step, "; ")
        ),
    ))
}

async fn dump_program(call: &Call) -> DumpProgram {
    let Ok(path) = super::host::program_in(call.settings(), None, "pg_dump") else {
        return DumpProgram::Missing;
    };
    let shown = super::host::capture_offline(
        &path,
        &["--version".to_owned()],
        None,
        Some(&call.cancel),
        super::host::VERSION_TIMEOUT,
    )
    .await;
    let major = shown
        .ok()
        .and_then(|captured| super::upgrade::major_of(&captured.stdout));
    if major.is_some_and(|major| major < call.engine().features().major()) {
        DumpProgram::Older
    } else {
        DumpProgram::Fits
    }
}

pub(super) async fn what_stops_a_backup(call: &Call) -> Option<String> {
    let stops = stops_with(call.settings(), dump_program(call).await);
    told_stops(&stops).map(|(what, step)| format!("{what}. The operator has to act: {step}"))
}

fn holds_a_damaged_policy(data_dir: &Path) -> bool {
    let path = policy_path(data_dir);
    let start = path
        .file_stem()
        .map(|stem| format!("{}.damaged-", stem.to_string_lossy()))
        .unwrap_or_default();
    path.exists()
        || std::fs::read_dir(data_dir).is_ok_and(|entries| {
            entries
                .filter_map(std::result::Result::ok)
                .any(|entry| entry.file_name().to_string_lossy().starts_with(&start))
        })
}

fn has_just_missed_the_tables(settings: &Settings, identity: Option<&str>) -> bool {
    let Some(directory) = super::backup_place::own_folder(settings, identity) else {
        return false;
    };
    let newest = own_backups(&directory)
        .ok()
        .and_then(|names| names.into_iter().next_back());
    newest.is_some_and(|name| {
        let age = backup_epoch(&name).map(|taken| epoch_nanos().saturating_sub(taken));
        age.is_some_and(|age| age < Duration::from_secs(86_400).as_nanos())
            && backup_contents::read(&directory.join(&name))
                .is_some_and(|contents| contents.has_missed_tables)
    })
}

fn stop_reminding(settings: &Settings, identity: Option<&str>, notices: &NoticeBoard) {
    if notices.is_failing(&BACKUP_POLICY) {
        if holds_a_damaged_policy(&settings.paths.data_dir) {
            return;
        }
        notices.recovered(
            &BACKUP_POLICY,
            "the damaged backup policy was removed, and no policy is stored any more",
        );
    }
    notices.recovered(
        &BACKUP,
        "no backup policy is stored any more, so nothing is due",
    );
    notices.recovered(&BACKUP_FOLDER, "no backup policy is stored any more");
    if notices.is_failing(&BACKUP_EMPTY) && !has_just_missed_the_tables(settings, identity) {
        notices.recovered(
            &BACKUP_EMPTY,
            "no backup policy is stored any more, so nobody waits for a fuller backup",
        );
    }
}

pub(crate) fn remind_of_a_backup(
    settings: &Settings,
    identity: Option<&str>,
    notices: &NoticeBoard,
) {
    let policy = match read_policy(&settings.paths.data_dir, notices) {
        Ok(Some(policy)) => policy,
        Ok(None) => {
            stop_reminding(settings, identity, notices);
            return;
        }
        Err(error) => {
            notices.failing(
                BACKUP_FOLDER
                    .report("the stored backup policy cannot be read")
                    .because(&cause_chain(&error).join(": "))
                    .with_remedy(&format!(
                        "make {POLICY_FILE} in the data directory readable for the user that runs OwnPG, or delete it when no policy is wanted"
                    )),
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
            notices.failing(
                BACKUP_FOLDER
                    .report("the backup folder cannot be read")
                    .because(&cause_chain(&error).join(": ")),
            );
            return;
        }
    };
    notices.recovered(
        &BACKUP_FOLDER,
        "the backup policy and its folder can be read again",
    );
    if !super::backup::is_due(newest, policy.due_after_seconds()) {
        notices.recovered(
            &BACKUP,
            &format!("the database {database} has a fresh backup"),
        );
        return;
    }
    let cause = match newest {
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
    let report = BACKUP.report(&format!("a backup of the database {database} is due"));
    let program = match find_program(settings, "pg_dump") {
        Some(_) => DumpProgram::Fits,
        None => DumpProgram::Missing,
    };
    notices.failing(match told_stops(&stops_with(settings, program)) {
        None => report
            .because(&cause)
            .offering(OfferedCall::TakeBackup.notice("takes the backup under the stored policy")),
        Some((what, step)) => report
            .because(&format!("{cause}; {what}"))
            .with_remedy(&step)
            .fixed_by(WhoCanFix::Operator),
    });
}

fn backup_file_name(epoch: u128) -> String {
    format!("{BACKUP_PREFIX}{epoch}{BACKUP_SUFFIX}")
}

pub(super) fn backup_epoch(name: &str) -> Option<u128> {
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

fn restore_arguments(
    scratch: &str,
    schema: Option<&str>,
    has_own_public_schema: bool,
    path: &Path,
) -> Vec<String> {
    let mut arguments = vec![
        connect_to(scratch),
        "--exit-on-error".to_owned(),
        "--no-password".to_owned(),
        "--no-owner".to_owned(),
        "--no-privileges".to_owned(),
        "--no-subscriptions".to_owned(),
    ];
    if !has_own_public_schema {
        arguments.push("--no-comments".to_owned());
    }
    if let Some(schema) = schema {
        arguments.push("--no-publications".to_owned());
        arguments.push(format!("--schema={schema}"));
    }
    arguments.push(path.display().to_string());
    arguments
}

fn lists_an_extension(listing: &str) -> bool {
    listing
        .lines()
        .filter(|line| !line.starts_with(';'))
        .filter_map(|line| line.split_once(';'))
        .any(|(_, entry)| entry.split_whitespace().nth(2) == Some("EXTENSION"))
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

fn tables_in_the_list<'a>(listing: &'a str, schema: Option<&str>) -> Vec<&'a str> {
    let start = schema.map(|schema| format!("{schema} "));
    listing
        .lines()
        .filter(|line| !line.starts_with(';'))
        .filter_map(|line| {
            let (_, entry) = line.split_once(';')?;
            let table = entry
                .trim_start()
                .splitn(3, ' ')
                .nth(2)?
                .strip_prefix("TABLE ")?;
            let is_a_table = !table.starts_with("DATA ") && !table.starts_with("ATTACH ");
            is_a_table.then_some(table)
        })
        .filter(|table| start.as_ref().is_none_or(|start| table.starts_with(start)))
        .collect()
}

fn tables_not_there<'a>(listed: &[&'a str], restored: &BTreeSet<&str>) -> Vec<&'a str> {
    listed
        .iter()
        .filter(|table| {
            !table
                .match_indices(' ')
                .any(|(end, _)| table.get(..end).is_some_and(|name| restored.contains(name)))
        })
        .copied()
        .collect()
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

const OWN_TABLES_SQL: &str = "FROM pg_catalog.pg_class c \
     JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace \
     WHERE c.relkind IN ('r', 'p') AND n.nspname <> 'information_schema' AND n.nspname !~ '^pg_' \
       AND NOT EXISTS (SELECT 1 FROM pg_catalog.pg_depend d \
                       WHERE d.classid = 'pg_catalog.pg_class'::pg_catalog.regclass AND d.objid = c.oid AND d.deptype = 'e')";
const LISTED_NAME_SQL: &str = "pg_catalog.translate(n.nspname || ' ' || c.relname, pg_catalog.chr(10) || pg_catalog.chr(13), '  ')";

fn own_tables_sql(selected: &str, schema: Option<&str>) -> String {
    match schema {
        Some(schema) => format!(
            "SELECT {selected} {OWN_TABLES_SQL} AND n.nspname = {}",
            quote_literal(schema)
        ),
        None => format!("SELECT {selected} {OWN_TABLES_SQL}"),
    }
}

fn table_count_sql(schema: Option<&str>) -> String {
    own_tables_sql("count(*)", schema)
}

async fn has_schema(call: &Call, schema: &str) -> Result<bool> {
    let named = schema.to_owned();
    let found = call
        .engine()
        .catalog_rows(
            "SELECT 1 FROM pg_catalog.pg_namespace WHERE nspname = $1",
            &[&named],
        )
        .await?;
    Ok(!found.is_empty())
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

pub(super) async fn archive_state(call: &Call) -> Result<ArchiveState> {
    let rows = call.engine().catalog_rows(ARCHIVE_SQL, &[]).await?;
    let Some(row) = rows.first() else {
        return Ok(ArchiveState::default());
    };
    Ok(ArchiveState {
        last_archived_at: super::catalog::read_column::<Option<String>>(row, 0)?,
        failed_count: super::catalog::read_column::<i64>(row, 1)?,
        last_failed_at: super::catalog::read_column::<Option<String>>(row, 2)?,
        is_on: super::catalog::read_column::<bool>(row, 3)?,
        is_failing: super::catalog::read_column::<bool>(row, 4)?,
    })
}

fn output_of(program: &str, captured: Captured) -> Result<String> {
    if captured.exit_code == Some(0) {
        Ok(captured.stdout)
    } else {
        Err(tail_error(program, &captured))
    }
}

async fn asked_with_psql(call: &Call, database: &str, sql: String) -> Result<String> {
    let captured = super::host::capture_program(
        call,
        "psql",
        &psql_arguments(database, sql),
        SMALL_STEP_TIMEOUT,
    )
    .await?;
    output_of("psql", captured)
}

fn table_count(shown: &str) -> Result<i64> {
    shown
        .trim()
        .parse::<i64>()
        .map_err(|error| Error::ProtocolFailed {
            detail: format!("the table count could not be read: {error}"),
        })
}

async fn drop_scratch(call: &Call, scratch: &str) -> bool {
    let dropped =
        crate::engine::outside_the_call(super::new_database::drop_made(call, scratch)).await;
    if let Err(error) = &dropped {
        tracing::warn!(%error, database = scratch, "the copy of a rehearsal is still there");
    }
    dropped.is_ok()
}

async fn refuse_a_schema_that_is_not_here(call: &Call, schema: &str) -> Result<()> {
    let served = call.context.databases.served().settings();
    let database = &call.settings().database.value;
    if *database != served.database.value {
        return Ok(());
    }
    match has_schema(call, schema).await {
        Ok(false) => Err(Error::ArgumentInvalid {
            argument: "schema".to_owned(),
            detail: format!(
                "the database `{database}` has no schema `{schema}`, so no backup under this policy could be taken; name one that is there, or leave it out to save the whole database"
            ),
        }),
        Ok(true) => Ok(()),
        Err(error) => {
            tracing::debug!(%error, "the schema of a backup policy could not be looked up");
            Ok(())
        }
    }
}

pub fn policy(call: Call, args: PolicySetArgs) -> BoxFuture<'static, Outcome> {
    Box::pin(async move {
        if args.schedule_hours == 0 {
            return Err(Error::ArgumentInvalid {
                argument: "schedule_hours".to_owned(),
                detail: format!(
                    "0 is no interval, and a backup would be due for ever; send 1 or more. To have no policy, delete {POLICY_FILE} in the data directory of OwnPG"
                ),
            }
            .into());
        }
        let backup_policy = BackupPolicy {
            schedule_hours: args.schedule_hours,
            keep: args.keep,
            format: backup_format(&args.format)?,
            schema: Some(args.schema.trim().to_owned()).filter(|schema| !schema.is_empty()),
        };
        if let Some(schema) = &backup_policy.schema {
            refuse_a_schema_that_is_not_here(&call, schema).await?;
        }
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
        let undo_call = old_policy.and_then(|policy| {
            OfferedCall::StorePolicy(&policy).offered(&call, "stores the old policy again")
        });
        let mut added_report = AddedReport::new(
            "stored the backup policy for every server and database that uses this data directory; OwnPG reminds from now on and takes no backup by itself",
            change::known_check(is_stored, "the policy file holds what was sent"),
            change::undo_with(
                undo_call,
                format!(
                    "store the old policy again, or delete {} to have none",
                    path.display()
                ),
            ),
        );
        match what_stops_a_backup(&call).await {
            Some(stops) => added_report = added_report.note(stops),
            None => {
                added_report = added_report.next(
                    OfferedCall::TakeBackup.offered(&call, "take a backup under this policy"),
                );
            }
        }
        change::add_report(&call, outcome, "", added_report).await
    })
}

fn notes_of_the_status(
    settings: &Settings,
    listing: &BackupListing,
    archive: &ArchiveState,
) -> Vec<String> {
    let mut notes = Vec::new();
    notes.extend(archive.failure_note());
    if listing.uncounted_backups > 0 {
        notes.push(format!(
            "pg_backup_run did not take {} of the backups, so the kept count never deletes them; the operator deletes them in {} once nobody needs them",
            listing.uncounted_backups, listing.directory
        ));
    }
    if listing.backup_count > 0 && listing.last_rehearsal.is_none() {
        let how = if tool_specs::PG_RESTORE_REHEARSAL.loads_for(settings) {
            "; pg_restore_rehearsal does that for a dump"
        } else {
            ""
        };
        notes.push(format!(
            "no backup in this folder was ever proven by a restore{how}"
        ));
    }
    notes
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
        let is_due = policy.as_ref().is_some_and(|policy| {
            super::backup::is_due(listing.newest_seconds_ago, policy.due_after_seconds())
        });
        let archive = archive_state(&call).await?;
        let mut notes = notes_of_the_status(call.settings(), &listing, &archive);
        if policy.is_some() {
            notes.extend(what_stops_a_backup(&call).await);
        }
        let payload = BackupStatus {
            directory: listing.directory,
            policy,
            backup_count: listing.backup_count,
            total_bytes: listing.total_bytes,
            newest_seconds_ago: listing.newest_seconds_ago,
            last_rehearsal: listing.last_rehearsal,
            is_due,
            archive,
        };
        let text = payload.render();
        let mut output = ToolOutput::structured(&payload, text)?;
        output.remarks.extend(notes.into_iter().map(Remark::new));
        Ok(output.into())
    })
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct RunArgs {
    #[serde(default)]
    #[schemars(
        description = "Look for pg_dump, its version, and the connection, and return the file that would be written without taking the dump."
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

struct PlannedRun {
    directory: PathBuf,
    name: String,
    planned: PathBuf,
    format: String,
    keep: u32,
    contents: Contents,
    earlier: Vec<Kept>,
    doomed: Vec<String>,
    deletes: String,
    left_out: Option<String>,
    notes: Vec<String>,
}

async fn scope_of_a_run(call: &Call, policy: Option<&BackupPolicy>) -> Result<Scope> {
    let of_the_policy = policy.and_then(|policy| policy.schema.as_deref());
    let scope = Scope::of_call(call, of_the_policy);
    let Some(schema) = scope.schema.as_deref() else {
        return Ok(scope);
    };
    if has_schema(call, schema).await? {
        return Ok(scope);
    }
    let missing = format!("the database `{}` has no schema `{schema}`", scope.database);
    Err(Error::ArgumentInvalid {
        argument: "schema".to_owned(),
        detail: if of_the_policy == Some(schema) {
            format!(
                "{missing}, and the stored backup policy, which counts for every server and database of this data directory, saves only that one. Name a `schema` that is there, or take the schema out of the policy with pg_backup_policy_set or in {POLICY_FILE}"
            )
        } else {
            missing
        },
    })
}

async fn plan_a_run(call: &Call) -> Result<PlannedRun> {
    let mut notes = super::masking::file_notes(call);
    let directory = super::host::output_dir(call).await?;
    let policy = read_policy(&call.settings().paths.data_dir, &call.context.notices)?;
    let scope = scope_of_a_run(call, policy.as_ref()).await?;
    let left_out = super::host::note_of_the_scope(call, &scope).await;
    notes.extend(left_out.clone());
    let format = policy
        .as_ref()
        .map_or(DEFAULT_FORMAT, |policy| policy.format.as_str());
    let format = backup_format(format)?;
    let name = super::host::output_name("file", &backup_file_name(epoch_nanos()))?;
    let planned = super::host::planned_output(&directory, &name)?;
    let keep = policy.as_ref().map_or(0, |policy| policy.keep);
    let contents = Contents {
        table_count: tables_there(call, scope.schema.as_deref()).await,
        scope,
        has_missed_tables: false,
        is_part: false,
    };
    let (earlier, unknown) = if keep > 0 {
        earlier_backups(call, &directory).await?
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
            "nobody can tell which server these older backups are of, or what they hold, so the kept count leaves them where they are: {}; the operator deletes them in {} once nobody needs them",
            unknown.join(", "),
            directory.display()
        ));
    }
    let doomed = beyond_the_kept(&with_the_new(&earlier, &name, &contents), keep).replaced;
    let deletes = format!(
        "the policy keeps {keep} backup(s) of each content, so this run deletes {}",
        doomed.join(", ")
    );
    Ok(PlannedRun {
        directory,
        name,
        planned,
        format,
        keep,
        contents,
        earlier,
        doomed,
        deletes,
        left_out,
        notes,
    })
}

async fn refuse_an_unfit_dump_program(call: &Call) -> Result<()> {
    let captured = super::host::capture_program(
        call,
        "pg_dump",
        &["--version".to_owned()],
        super::host::VERSION_TIMEOUT,
    )
    .await?;
    let server = call.engine().features().major();
    match super::upgrade::major_of(&captured.stdout) {
        Some(major) if major < server => Err(Error::SubprocessFailed {
            program: "pg_dump".to_owned(),
            status: format!(
                "a version that does not fit: server version: {server}; pg_dump version: {major}"
            ),
        }),
        _ => Ok(()),
    }
}

fn planned_answer(plan: PlannedRun) -> Outcome {
    let mut notes = plan.notes;
    if !plan.doomed.is_empty() {
        notes.push(format!("{}, and needs `confirm: true`", plan.deletes));
    }
    let payload = BackupRun {
        file: plan.planned.display().to_string(),
        holds: plan.contents.shown(),
        table_count: plan.contents.table_count,
        bytes: 0,
        sha256: String::new(),
        exit_code: None,
        pruned: 0,
        warning: None,
        stderr_tail: Vec::new(),
        format: plan.format,
        dry_run: true,
        notes,
    };
    let text = payload.render();
    Ok(ToolOutput::structured(&payload, text)?.into())
}

async fn dump_into_place(
    call: &Call,
    plan: &PlannedRun,
    timeout: Duration,
) -> Result<(PathBuf, Captured)> {
    let is_directory = plan.format == "directory";
    let super::host::Prepared {
        path,
        staging,
        in_use,
    } = if is_directory {
        super::host::prepared_directory(&plan.directory, &plan.name)?
    } else {
        super::host::prepared_file(&plan.directory, &plan.name)?
    };
    let arguments = dump_arguments(&plan.contents.scope, &plan.format, &staging);
    let captured = super::host::capture_program(call, "pg_dump", &arguments, timeout).await;
    let captured = match captured {
        Ok(captured) if captured.exit_code == Some(0) => captured,
        Ok(captured) => {
            discard(staging, is_directory).await;
            return Err(tail_error("pg_dump", &captured));
        }
        Err(error) => {
            discard(staging, is_directory).await;
            return Err(error);
        }
    };
    drop(in_use);
    if let Err(source) = std::fs::rename(&staging, &path) {
        discard(staging, is_directory).await;
        return Err(Error::ConfigUnwritable { path, source });
    }
    Ok((path, captured))
}

fn size_on_disk(path: &Path) -> u64 {
    match std::fs::symlink_metadata(path) {
        Ok(metadata) if metadata.is_dir() => {
            super::backup::directory_stats(path, 0).map_or(0, |(_, bytes)| bytes)
        }
        Ok(metadata) => metadata.len(),
        Err(_) => 0,
    }
}

async fn measured(path: &Path, notes: &mut Vec<String>) -> (u64, String) {
    let written = path.to_path_buf();
    let measured = super::off_the_runtime(move || match digest(&written) {
        Ok((bytes, sha256)) => (bytes, sha256, None),
        Err(error) => (size_on_disk(&written), String::new(), Some(error)),
    })
    .await;
    let (bytes, sha256, trouble) =
        measured.unwrap_or_else(|error| (size_on_disk(path), String::new(), Some(error)));
    if let Some(error) = trouble {
        notes.push(format!(
            "the backup is written, and its checksum could not be computed ({error}), so the answer has none"
        ));
    }
    (bytes, sha256)
}

fn note_of_the_deleted(deleted: &[String]) -> Option<String> {
    (!deleted.is_empty()).then(|| {
        format!(
            "deleted beyond the kept count of the policy: {}",
            deleted.join(", ")
        )
    })
}

fn next_after_a_run(call: &Call, name: &str, format: &str) -> Vec<Option<TypedCall>> {
    if format == "plain" {
        return vec![OfferedCall::RestoreIntoNew { file: name }.offered(
            call,
            "prove that it can be restored, into a new database of its own; drop that one afterwards",
        )];
    }
    vec![
        OfferedCall::CheckBackup { file: name }.offered(call, "prove that the archive can be read"),
        OfferedCall::RehearseBackup {
            file: name,
            timeout_seconds: None,
        }
        .offered(call, "prove that it can be restored"),
    ]
}

pub fn run(call: Call, args: RunArgs) -> BoxFuture<'static, Outcome> {
    Box::pin(async move {
        let plan = plan_a_run(&call).await?;
        if args.dry_run {
            refuse_an_unfit_dump_program(&call).await?;
            return planned_answer(plan);
        }
        if !args.confirm && !plan.doomed.is_empty() {
            let deletes = plan.deletes;
            return Err(Error::ConfirmationRequired {
                operation: "pg_backup_run".to_owned(),
                reason: match plan.left_out {
                    Some(note) => format!("{deletes}; {note}"),
                    None => deletes,
                },
                accepts_dry_run: true,
            }
            .into());
        }
        let (path, captured) =
            dump_into_place(&call, &plan, timeout_of(args.timeout_seconds)).await?;
        let PlannedRun {
            directory,
            name,
            format,
            keep,
            mut contents,
            earlier,
            doomed,
            mut notes,
            ..
        } = plan;
        let (bytes, sha256) = measured(&path, &mut notes).await;
        contents.table_count = super::host::table_count_of(&call, &path, format == "plain").await;
        contents.scope.forget_a_server_that_changed(&call).await;
        contents.has_missed_tables = tell_an_empty_backup(&call, &name, &contents).await;
        let is_empty = contents.has_missed_tables;
        if let Err(error) = backup_contents::write(&path, &contents) {
            tracing::warn!(%error, "what a backup holds could not be noted");
            notes.push(format!(
                "the backup is written, and what it holds could not be noted beside it ({error}), so the policy does not count it and a backup stays due; free space in {} or make it writable, then take the backup again",
                directory.display()
            ));
        }
        let Beyond { replaced, fuller } =
            beyond_the_kept(&with_the_new(&earlier, &name, &contents), keep);
        if !fuller.is_empty() {
            notes.push(format!(
                "these older backups hold more tables than the newer ones, so they stay beyond the kept count: {}; the operator deletes them in {} once nobody needs them",
                fuller.join(", "),
                directory.display()
            ));
        }
        let (deleted, warning) = if args.confirm && !is_empty {
            let agreed: Vec<String> = replaced
                .into_iter()
                .filter(|name| doomed.contains(name))
                .collect();
            super::off_the_runtime(move || prune(&directory, &agreed)).await?
        } else {
            (Vec::new(), None)
        };
        let deleted_note = note_of_the_deleted(&deleted);
        let file = path.display().to_string();
        let audited = match &deleted_note {
            Some(note) => format!("{file}; {note}"),
            None => file.clone(),
        };
        notes.extend(deleted_note);
        let payload = BackupRun {
            file,
            holds: contents.shown(),
            table_count: contents.table_count,
            bytes,
            sha256,
            exit_code: captured.exit_code,
            pruned: deleted.len() as u64,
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
                statement: Some(audited),
                statement_hash: Some(payload.sha256.clone()).filter(|hash| !hash.is_empty()),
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
        for next in next_after_a_run(&call, &name, &payload.format) {
            added_report = added_report.next(next);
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
    if let Err(error) = backup_contents::describe_again(path, &counted) {
        tracing::warn!(%error, "what an earlier backup holds could not be noted");
    }
    counted
}

async fn describe_an_earlier_one(call: &Call, path: &Path) -> Option<Contents> {
    let listing = super::host::archive_listing(call, path).await.ok()?;
    let contents =
        backup_contents::of_an_earlier_archive(&listing, &call.settings().server_label())?;
    if let Err(error) = backup_contents::describe_again(path, &contents) {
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
    let there = match tables_there(call, None).await {
        None => return false,
        Some(0) => {
            notices.recovered(
                &BACKUP_EMPTY,
                "the database holds no table either, so the newest backup misses none",
            );
            return false;
        }
        Some(there) => there,
    };
    notices.failing(
        BACKUP_EMPTY
            .report(&format!(
                "the backup {name} of {} holds no table, and the database has {there}; no older backup was deleted",
                contents.scope.shown()
            ))
            .offering(
                OfferedCall::TakeBackup
                    .notice("saves the whole database, unless the policy names one schema"),
            ),
    );
    true
}

fn prune(directory: &Path, doomed: &[String]) -> (Vec<String>, Option<String>) {
    let mut deleted = Vec::new();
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
                deleted.push(name.clone());
            }
            Err(error) => warning = Some(format!("could not remove {name}: {error}")),
        }
    }
    (deleted, warning)
}

struct PlannedRehearsal {
    name: String,
    path: PathBuf,
    database: String,
    scratch: String,
    compared: Option<String>,
    listing: String,
}

async fn plan_a_rehearsal(call: &Call, file: &str) -> Result<PlannedRehearsal> {
    let name = super::host::output_name("file", file)?;
    let path = super::backup_place::input_of_the_call(call, "file", &name).await?;
    if path.is_dir() && super::backup::holds_a_cluster(&path) {
        return Err(Error::ArgumentInvalid {
            argument: "file".to_owned(),
            detail: "this is a base backup of a whole server and no dump; pg_recovery with operation prepare builds a server from it in a folder of its own, which proves it".to_owned(),
        });
    }
    let is_limit = call.settings().reach().is_limit;
    let saved = backup_contents::read(&path).filter(|contents| !contents.is_part && !is_limit);
    let is_noted_as_whole = saved
        .as_ref()
        .is_some_and(|contents| contents.scope.schema.is_none());
    let saved_schema = saved
        .and_then(|contents| contents.scope.schema)
        .filter(|schema| !schema.is_empty());
    let has_saved_schema = saved_schema.is_some();
    let schema = saved_schema.unwrap_or_else(|| call.settings().schema.value.clone());
    let listing = super::host::archive_listing(call, &path).await?;
    let is_whole =
        !is_limit && !has_saved_schema && (is_noted_as_whole || holds_more_than(&listing, &schema));
    Ok(PlannedRehearsal {
        name,
        path,
        database: call.settings().database.value.clone(),
        scratch: scratch_database_name(epoch_nanos(), std::process::id()),
        compared: (!is_whole).then_some(schema),
        listing,
    })
}

async fn refuse_an_impossible_rehearsal(call: &Call) -> Result<()> {
    super::host::program_in(call.settings(), None, "pg_restore")?;
    super::host::capture_program(
        call,
        "psql",
        &["--version".to_owned()],
        super::host::VERSION_TIMEOUT,
    )
    .await?;
    let role = call.engine().role().await?;
    if role.create_db || role.superuser || role.rds_superuser {
        return Ok(());
    }
    Err(Error::PrivilegeMissing {
        role: role.name.clone(),
        privilege: "the CREATEDB attribute".to_owned(),
        statement: format!("ALTER ROLE {} CREATEDB", quote_identifier(&role.name)),
    })
}

fn planned_rehearsal_answer(plan: PlannedRehearsal) -> Outcome {
    let payload = Rehearsal {
        file: plan.path.display().to_string(),
        scratch_database: plan.scratch,
        tables_source: 0,
        tables_restored: 0,
        is_restored: false,
        is_dropped: false,
        stderr_tail: Vec::new(),
        dry_run: true,
    };
    let text = payload.render();
    Ok(ToolOutput::structured(&payload, text)?.into())
}

async fn make_scratch(
    call: &Call,
    plan: &PlannedRehearsal,
) -> std::result::Result<(), ToolFailure> {
    let like_the_source =
        super::new_database::create_like_sql(call, &plan.database, &plan.scratch).await?;
    if let Err(failure) = super::new_database::create(call, &like_the_source.sql).await {
        return Err(drop_after_failure(call, &plan.scratch, failure).await);
    }
    let Some(schema) = &plan.compared else {
        return Ok(());
    };
    let sql = format!("CREATE SCHEMA IF NOT EXISTS {}", quote_identifier(schema));
    match asked_with_psql(call, &plan.scratch, sql).await {
        Ok(_) => Ok(()),
        Err(error) => Err(drop_after_failure(call, &plan.scratch, error.into()).await),
    }
}

struct RestoredCopy {
    restore: Captured,
    tables: String,
    tables_source: i64,
}

async fn restore_into_scratch(
    call: &Call,
    plan: &PlannedRehearsal,
    timeout: Duration,
) -> Result<RestoredCopy> {
    let compared = plan.compared.as_deref();
    let has_own_public_schema = call.engine().features().major() >= 15;
    let restore = super::host::capture_program(
        call,
        "pg_restore",
        &restore_arguments(&plan.scratch, compared, has_own_public_schema, &plan.path),
        timeout,
    )
    .await?;
    let tables = asked_with_psql(
        call,
        &plan.scratch,
        own_tables_sql(LISTED_NAME_SQL, compared),
    )
    .await?;
    let source = asked_with_psql(call, &plan.database, table_count_sql(compared)).await?;
    Ok(RestoredCopy {
        restore,
        tables,
        tables_source: table_count(&source)?,
    })
}

const NAMED_TABLES: usize = 10;

struct Compared {
    saved: usize,
    restored: usize,
    missing: Vec<String>,
}

fn compare_the_tables(listing: &str, schema: Option<&str>, tables: &str) -> Compared {
    let restored: BTreeSet<&str> = tables.lines().filter(|line| !line.is_empty()).collect();
    let listed = tables_in_the_list(listing, schema);
    let missing = tables_not_there(&listed, &restored);
    Compared {
        saved: listed.len(),
        restored: restored.len(),
        missing: missing
            .iter()
            .map(|table| {
                table
                    .rsplit_once(' ')
                    .map_or(*table, |(name, _)| name)
                    .replacen(' ', ".", 1)
            })
            .collect(),
    }
}

fn comparison_text(compared: &Compared, ended: &str, tables_source: i64, place: &str) -> String {
    let found = compared.saved.saturating_sub(compared.missing.len());
    let mut text = format!(
        "pg_restore {ended}, and {found} of the {} table(s) of the backup are in the restored copy",
        compared.saved
    );
    if !compared.missing.is_empty() {
        let named: Vec<&str> = compared
            .missing
            .iter()
            .take(NAMED_TABLES)
            .map(String::as_str)
            .collect();
        let more = match compared.missing.len().saturating_sub(NAMED_TABLES) {
            0 => String::new(),
            count => format!(" and {count} more"),
        };
        text.push_str(&format!("; missing: {}{more}", named.join(", ")));
    }
    let saved = i64::try_from(compared.saved).unwrap_or(i64::MAX);
    if saved == 0 && tables_source == 0 {
        text.push_str("; there was no table to compare");
    } else if saved != tables_source {
        text.push_str(&format!("; {place} has {tables_source} table(s) today"));
    }
    text
}

fn cause_of_a_failed_rehearsal(restore: &Captured, holds_extensions: bool) -> Option<String> {
    let error = tail_error("pg_restore", restore);
    let status = error.to_string();
    let has_a_fixed_remedy = ["unsupported version (", "server version: ", "No space left"]
        .iter()
        .any(|sign| status.contains(sign));
    if restore.timed_out || has_a_fixed_remedy {
        return Some(error.remedy());
    }
    if status.contains("role \"") && status.contains("does not exist") {
        return Some("The backup names a role that this server does not have, for example in a row policy. Load the roles first; pg_dumpall_globals saves them on the old server.".to_owned());
    }
    if holds_extensions {
        return None;
    }
    super::new_database::missing_extension_note(
        &status,
        "make a database with pg_database, add the extension with pg_extension, and restore into it with pg_restore, because the rehearsal starts from an empty database.",
    )
}

fn how_the_restore_ended(restore: &Captured, is_withheld: bool, timeout: Duration) -> String {
    if restore.timed_out {
        format!(
            "was stopped at the time limit of {} seconds, which says nothing about the backup",
            timeout.as_secs()
        )
    } else if restore.exit_code == Some(0) {
        "ended without an error".to_owned()
    } else if is_withheld {
        "ended with an error, whose text is withheld because masking rules are set and a line can hold row values".to_owned()
    } else {
        "ended with an error, which stderr_tail shows".to_owned()
    }
}

const LONGEST_TIMEOUT_SECONDS: u64 = 86_400;

fn rehearsal_with_more_time(
    call: &Call,
    file: &str,
    restore: &Captured,
    timeout: Duration,
) -> Option<TypedCall> {
    let seconds = timeout
        .as_secs()
        .saturating_mul(4)
        .min(LONGEST_TIMEOUT_SECONDS);
    if !restore.timed_out || seconds <= timeout.as_secs() {
        return None;
    }
    OfferedCall::RehearseBackup {
        file,
        timeout_seconds: Some(seconds),
    }
    .offered(call, "the same rehearsal with more time")
}

pub fn rehearsal(call: Call, args: RehearsalArgs) -> BoxFuture<'static, Outcome> {
    Box::pin(async move {
        let plan = plan_a_rehearsal(&call, &args.file).await?;
        if args.dry_run {
            refuse_an_impossible_rehearsal(&call).await?;
            return planned_rehearsal_answer(plan);
        }
        let timeout = timeout_of(args.timeout_seconds);
        make_scratch(&call, &plan).await?;
        let copy = match restore_into_scratch(&call, &plan, timeout).await {
            Ok(copy) => copy,
            Err(error) => {
                return Err(drop_after_failure(&call, &plan.scratch, error.into()).await);
            }
        };
        let is_dropped = drop_scratch(&call, &plan.scratch).await;
        let RestoredCopy {
            restore,
            tables,
            tables_source,
        } = copy;
        let compared = compare_the_tables(&plan.listing, plan.compared.as_deref(), &tables);
        let is_empty_by_mistake = compared.saved == 0 && tables_source > 0;
        let has_ended_well = restore.exit_code == Some(0);
        let is_restored = has_ended_well && compared.missing.is_empty() && !is_empty_by_mistake;
        let is_withheld = super::masking::may_hide_something(&call);
        let payload = Rehearsal {
            file: plan.path.display().to_string(),
            scratch_database: plan.scratch,
            tables_source,
            tables_restored: i64::try_from(compared.restored).unwrap_or(i64::MAX),
            is_restored,
            is_dropped,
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
        let place = plan.compared.as_deref().map_or_else(
            || "the database".to_owned(),
            |schema| format!("the schema `{schema}`"),
        );
        let ended = how_the_restore_ended(&restore, is_withheld, timeout);
        let mut added_report = AddedReport::new(
            if restore.timed_out {
                "started to restore the backup into a database of its own, and ran out of time"
            } else {
                "restored the backup into a database of its own and compared it"
            },
            change::known_check(
                is_restored,
                comparison_text(&compared, &ended, tables_source, &place),
            ),
            change::undo_with(
                OfferedCall::DropDatabase {
                    name: &payload.scratch_database,
                }
                .offered(&call, "drops the copy that is still there")
                .filter(|_| !is_dropped),
                if is_dropped {
                    "the copy was dropped again; nothing is left to undo"
                } else {
                    "the copy could not be dropped; drop it with this call"
                },
            ),
        )
        .next(rehearsal_with_more_time(
            &call, &plan.name, &restore, timeout,
        ))
        .note("the rehearsal leaves out who owns the objects and who has rights on them; a real restore on a server without these roles needs `no_owner` and `no_privileges`");
        if !has_ended_well {
            let holds_extensions = lists_an_extension(&plan.listing);
            added_report
                .notes
                .extend(cause_of_a_failed_rehearsal(&restore, holds_extensions));
        }
        if !restore.timed_out
            && let Err(error) =
                backup_contents::note_rehearsal(&plan.path, is_restored, unix_seconds())
        {
            tracing::warn!(%error, "the result of a rehearsal could not be noted");
            added_report.notes.push(format!(
                "the result could not be noted beside the backup ({error}), so pg_backup_list does not show it"
            ));
        }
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

    fn settings_in(folder: &Path, pairs: &[(&str, &str)]) -> Settings {
        let mut env = crate::config::Environment::default().with_var("OWNPG_DATABASE", "app");
        for (name, text) in pairs {
            env = env.with_var(name, text);
        }
        let sources = crate::config::Sources {
            env: &env,
            paths: crate::config::AppPaths::from_base(folder.join("config"), folder.join("data")),
            keychain: None,
        };
        let (settings, _) =
            crate::config::resolve(crate::config::FlagLayer::default(), sources).unwrap();
        std::fs::create_dir_all(&settings.paths.data_dir).unwrap();
        settings
    }

    #[test]
    fn a_policy_that_can_never_be_met_counts_as_damaged() {
        for (text, sign) in [
            (
                r#"{"schedule_hours": 0, "keep": 2, "format": "custom"}"#,
                "schedule_hours is 0",
            ),
            (
                r#"{"schedule_hours": 24, "keep": 2, "format": "zip"}"#,
                "the format is none of",
            ),
        ] {
            assert!(policy_in(text.as_bytes()).unwrap_err().contains(sign));
            let directory = tempfile::tempdir().unwrap();
            std::fs::write(policy_path(directory.path()), text).unwrap();
            let notices = NoticeBoard::in_memory();
            assert_eq!(read_policy(directory.path(), &notices).unwrap(), None);
            let told = notices.take_news_for("ana", &[]);
            assert!(told[0].message.contains(sign), "{told:?}");
        }
    }

    #[test]
    fn every_reason_against_a_backup_is_told_with_a_step_that_ends_it() {
        for is_loaded in [true, false] {
            for has_tunnel in [true, false] {
                for program in [DumpProgram::Fits, DumpProgram::Older, DumpProgram::Missing] {
                    let stops = stops_of(is_loaded, has_tunnel, program);
                    let is_possible = is_loaded && !has_tunnel && program == DumpProgram::Fits;
                    assert_eq!(stops.is_empty(), is_possible);
                    let told = told_stops(&stops);
                    assert_eq!(told.is_none(), is_possible);
                    let Some((what, step)) = told else { continue };
                    for stop in stops {
                        assert!(what.contains(stop.what()) && step.contains(stop.step()));
                    }
                    assert!(step.contains(POLICY_FILE), "{step}");
                    assert!(
                        step.chars().count() < 400,
                        "the notice would cut it: {step}"
                    );
                }
            }
        }
    }

    #[test]
    fn a_due_backup_that_cannot_run_here_is_for_the_operator() {
        let folder = tempfile::tempdir().unwrap();
        for pairs in [
            &[("OWNPG_SSH", "boss@bastion")][..],
            &[("OWNPG_MODE", "write-only")][..],
        ] {
            let settings = settings_in(folder.path(), pairs);
            write_policy(&settings.paths.data_dir);
            let notices = NoticeBoard::in_memory();
            remind_of_a_backup(&settings, None, &notices);
            let told = notices.take_news_for("ana", &[]);
            assert_eq!(told[0].who_can_fix, WhoCanFix::Operator, "{told:?}");
            assert!(told[0].next_call.is_none(), "{told:?}");
            assert!(told[0].remedy.contains(POLICY_FILE), "{told:?}");
        }
    }

    #[test]
    fn a_damaged_policy_never_says_that_nothing_is_due() {
        let folder = tempfile::tempdir().unwrap();
        let settings = settings_in(folder.path(), &[]);
        let data_dir = &settings.paths.data_dir;
        write_policy(data_dir);
        let notices = NoticeBoard::in_memory();
        remind_of_a_backup(&settings, None, &notices);
        assert!(notices.is_failing(&BACKUP));
        std::fs::write(policy_path(data_dir), "{ not json").unwrap();
        for _ in 0..2 {
            remind_of_a_backup(&settings, None, &notices);
            assert!(notices.is_failing(&BACKUP_POLICY));
            assert!(
                notices.is_failing(&BACKUP),
                "nobody knows that it is not due"
            );
        }
        for entry in std::fs::read_dir(data_dir).unwrap() {
            let entry = entry.unwrap();
            if entry.file_name().to_string_lossy().contains(".damaged-") {
                std::fs::remove_file(entry.path()).unwrap();
            }
        }
        remind_of_a_backup(&settings, None, &notices);
        assert!(
            !notices.is_failing(&BACKUP_POLICY),
            "the policy was given up"
        );
        assert!(!notices.is_failing(&BACKUP));
    }

    #[test]
    fn an_empty_backup_is_told_until_nobody_waits_for_a_fuller_one() {
        let folder = tempfile::tempdir().unwrap();
        let settings = settings_in(folder.path(), &[]);
        let directory = super::super::backup_place::own_folder(&settings, None).unwrap();
        std::fs::create_dir_all(&directory).unwrap();
        let place = |taken: u128| directory.join(backup_file_name(taken));
        let missing = Contents {
            scope: Scope::of(&settings, None, None),
            table_count: Some(0),
            has_missed_tables: true,
            is_part: false,
        };
        let newest = place(epoch_nanos());
        std::fs::write(&newest, "PGDMP").unwrap();
        backup_contents::write(&newest, &missing).unwrap();
        let notices = NoticeBoard::in_memory();
        notices.failing(BACKUP_EMPTY.report("the backup holds no table"));
        remind_of_a_backup(&settings, None, &notices);
        assert!(notices.is_failing(&BACKUP_EMPTY), "it was only just taken");
        std::fs::remove_file(&newest).unwrap();
        remind_of_a_backup(&settings, None, &notices);
        assert!(!notices.is_failing(&BACKUP_EMPTY));
    }

    #[test]
    fn a_rehearsal_compares_the_tables_by_their_names() {
        let listing = "; Archive created\n1; 1259 1 TABLE app orders boss\n2; 1259 2 TABLE app order lines boss\n3; 0 1 TABLE DATA app orders boss\n4; 0 0 TABLE ATTACH app orders boss\n5; 1259 3 TABLE crm people the boss\n6; 1259 4 VIEW app shown boss\n";
        let whole = compare_the_tables(listing, None, "app orders\napp order lines\ncrm people\n");
        assert_eq!((whole.saved, whole.missing.len()), (3, 0));
        let with_a_foreign_one = compare_the_tables(
            listing,
            Some("app"),
            "app orders\napp order lines\napp of_the_template\n",
        );
        assert_eq!(
            (with_a_foreign_one.saved, with_a_foreign_one.missing.len()),
            (2, 0)
        );
        let lacking = compare_the_tables(listing, None, "app orders\ncrm people\n");
        assert_eq!(lacking.missing, ["app.order lines"]);
        let text = comparison_text(&lacking, "ended without an error", 7, "the database");
        assert!(text.contains("2 of the 3 table(s)"), "{text}");
        assert!(text.contains("missing: app.order lines"), "{text}");
        assert!(text.contains("the database has 7 table(s) today"), "{text}");
    }

    fn ended(exit_code: Option<i32>, stderr: &str) -> Captured {
        Captured {
            exit_code,
            stdout: String::new(),
            stderr: stderr.to_owned(),
            timed_out: exit_code.is_none(),
        }
    }

    #[test]
    fn a_failed_rehearsal_says_what_to_do_about_it() {
        let hour = Duration::from_secs(3_600);
        let killed = ended(None, "");
        assert!(how_the_restore_ended(&killed, false, hour).contains("time limit of 3600"));
        assert!(
            cause_of_a_failed_rehearsal(&killed, false)
                .unwrap()
                .contains("`timeout_seconds`")
        );
        for (stderr, sign) in [
            (
                "pg_restore: error: unsupported version (1.17) in file header",
                "pg_bindir",
            ),
            (
                "pg_restore: error: could not write: No space left on device",
                "Free space",
            ),
            ("ERROR:  role \"app\" does not exist", "pg_dumpall_globals"),
            (
                "ERROR:  type \"public.citext\" does not exist",
                "pg_extension",
            ),
        ] {
            let cause = cause_of_a_failed_rehearsal(&ended(Some(1), stderr), false).unwrap();
            assert!(cause.contains(sign), "{stderr}: {cause}");
        }
        assert_eq!(
            cause_of_a_failed_rehearsal(&ended(Some(1), "ERROR:  something else"), false),
            None
        );
    }

    #[test]
    fn a_refused_psql_is_told_as_what_it_is() {
        let refused = output_of(
            "psql",
            ended(Some(2), "psql: error: FATAL:  too many connections"),
        )
        .unwrap_err();
        assert_eq!(refused.id(), crate::error::ErrorId::SubprocessFailed);
        assert!(refused.to_string().contains("too many connections"));
        assert_eq!(table_count(" 12\n").unwrap(), 12);
    }

    #[test]
    fn a_failing_archive_is_told_and_a_working_one_is_not() {
        let working = ArchiveState {
            last_archived_at: Some("2026-12-01 10:00:00+00".to_owned()),
            failed_count: 3,
            last_failed_at: Some("2026-11-01 10:00:00+00".to_owned()),
            is_on: true,
            is_failing: false,
        };
        assert_eq!(working.failure_note(), None);
        let failing = ArchiveState {
            is_failing: true,
            last_archived_at: None,
            ..working
        };
        let note = failing.failure_note().unwrap();
        assert!(note.contains("worked: never"), "{note}");
        assert!(note.contains("`archive_command`"), "{note}");
    }

    #[test]
    fn a_checksum_that_fails_leaves_the_backup_and_its_size() {
        let folder = tempfile::tempdir().unwrap();
        let place = folder.path().join("a.dump");
        std::fs::write(&place, "12345").unwrap();
        assert_eq!(size_on_disk(&place), 5);
        assert_eq!(size_on_disk(folder.path()), 5);
        assert_eq!(size_on_disk(&folder.path().join("gone")), 0);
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
            restore_arguments("ownpg_rehearsal_7", Some("app"), true, path),
            vec![
                "--dbname=dbname='ownpg_rehearsal_7'".to_owned(),
                "--exit-on-error".to_owned(),
                "--no-password".to_owned(),
                "--no-owner".to_owned(),
                "--no-privileges".to_owned(),
                "--no-subscriptions".to_owned(),
                "--no-publications".to_owned(),
                "--schema=app".to_owned(),
                "/backups/ownpg-backup-5.dump".to_owned(),
            ]
        );
        assert!(
            !restore_arguments("ownpg_rehearsal_7", None, true, path)
                .iter()
                .any(|part| part.starts_with("--schema") || part == "--no-publications")
        );
        assert!(
            restore_arguments("ownpg_rehearsal_7", None, false, path)
                .contains(&"--no-comments".to_owned())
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
        let arguments = psql_arguments("ownpg_rehearsal_7", table_count_sql(Some("it's")));
        assert_eq!(arguments[0], "--dbname=dbname='ownpg_rehearsal_7'");
        assert!(arguments[5].starts_with("SELECT count(*) FROM"));
        assert!(arguments[5].ends_with("AND n.nspname = 'it''s'"));
        assert!(!table_count_sql(None).contains("n.nspname = "));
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
        assert_eq!(
            prune(directory.path(), &own[..2]),
            (own[..2].to_vec(), None)
        );
        assert_eq!(
            note_of_the_deleted(&own[..2]).unwrap(),
            "deleted beyond the kept count of the policy: ownpg-backup-900.dump, ownpg-backup-1000.dump"
        );
        assert_eq!(note_of_the_deleted(&[]), None);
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

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    enum StoredPolicy {
        Absent,
        Good,
        Damaged,
        Unreadable,
    }

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    enum InTheFolder {
        NoFolder,
        Nothing,
        NoDump,
        FreshOne,
        OldOne,
        FreshOfAnother,
        FreshPart,
        FreshWithoutTables,
        NoAccess,
    }

    fn put_the_policy(data_dir: &Path, stored: StoredPolicy) {
        let path = policy_path(data_dir);
        match stored {
            StoredPolicy::Absent => {}
            StoredPolicy::Good => write_policy(data_dir),
            StoredPolicy::Damaged => std::fs::write(path, "{ not json").unwrap(),
            StoredPolicy::Unreadable => std::fs::create_dir(path).unwrap(),
        }
    }

    fn put_a_program(folder: &Path) {
        let program = folder.join(format!("pg_dump{}", std::env::consts::EXE_SUFFIX));
        std::fs::write(&program, "").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o700)).unwrap();
        }
    }

    fn put_the_backup(settings: &Settings, state: InTheFolder) {
        let directory = super::super::backup_place::own_folder(settings, None).unwrap();
        if state == InTheFolder::NoFolder {
            return;
        }
        if state == InTheFolder::NoAccess {
            std::fs::create_dir_all(directory.parent().unwrap()).unwrap();
            std::fs::write(&directory, "a file in the place of the folder").unwrap();
            return;
        }
        std::fs::create_dir_all(&directory).unwrap();
        let mut taken = epoch_nanos();
        let mut contents = Contents {
            scope: Scope::of(settings, None, None),
            table_count: Some(2),
            has_missed_tables: false,
            is_part: false,
        };
        match state {
            InTheFolder::NoFolder | InTheFolder::NoAccess | InTheFolder::Nothing => return,
            InTheFolder::NoDump => {
                std::fs::write(directory.join("notes.txt"), "no dump").unwrap();
                return;
            }
            InTheFolder::FreshOne => {}
            InTheFolder::OldOne => taken -= Duration::from_secs(172_800).as_nanos(),
            InTheFolder::FreshOfAnother => contents.scope.database = "other".to_owned(),
            InTheFolder::FreshPart => contents.is_part = true,
            InTheFolder::FreshWithoutTables => contents.has_missed_tables = true,
        }
        let backup = directory.join(backup_file_name(taken));
        std::fs::write(&backup, "PGDMP").unwrap();
        backup_contents::write(&backup, &contents).unwrap();
    }

    #[test]
    fn every_state_of_the_policy_and_the_folder_names_the_step_that_fits_it() {
        for has_program in [true, false] {
            for stored in [
                StoredPolicy::Absent,
                StoredPolicy::Good,
                StoredPolicy::Damaged,
                StoredPolicy::Unreadable,
            ] {
                for state in [
                    InTheFolder::NoFolder,
                    InTheFolder::Nothing,
                    InTheFolder::NoDump,
                    InTheFolder::FreshOne,
                    InTheFolder::OldOne,
                    InTheFolder::FreshOfAnother,
                    InTheFolder::FreshPart,
                    InTheFolder::FreshWithoutTables,
                    InTheFolder::NoAccess,
                ] {
                    let case = format!("{has_program} {stored:?} {state:?}");
                    let folder = tempfile::tempdir().unwrap();
                    let programs = folder.path().join("bin");
                    std::fs::create_dir(&programs).unwrap();
                    if has_program {
                        put_a_program(&programs);
                    }
                    let programs = programs.display().to_string();
                    let pairs = [("OWNPG_PG_BINDIR", programs.as_str())];
                    let settings = settings_in(folder.path(), &pairs);
                    put_the_policy(&settings.paths.data_dir, stored);
                    put_the_backup(&settings, state);
                    let expected = match (stored, state) {
                        (StoredPolicy::Absent, _) | (StoredPolicy::Good, InTheFolder::FreshOne) => {
                            None
                        }
                        (StoredPolicy::Damaged, _) => Some((
                            "backup_policy.damaged",
                            "store the policy again with pg_backup_policy_set",
                            Some("pg_backup_policy_set"),
                        )),
                        (StoredPolicy::Unreadable, _) => Some((
                            "backup.folder_unreadable",
                            "make backup-policy.json in the data directory readable",
                            None,
                        )),
                        (StoredPolicy::Good, InTheFolder::NoAccess) => Some((
                            "backup.folder_unreadable",
                            "make the output folder readable",
                            None,
                        )),
                        (StoredPolicy::Good, _) if has_program => Some((
                            "backup.due",
                            "run the backup that the stored policy asks for",
                            Some("pg_backup_run"),
                        )),
                        (StoredPolicy::Good, _) => {
                            Some(("backup.due", "install the PostgreSQL client programs", None))
                        }
                    };
                    let problem_count = usize::from(expected.is_some());
                    let notices = NoticeBoard::in_memory();
                    for _ in 0..2 {
                        remind_of_a_backup(&settings, None, &notices);
                        let told = notices.opening_problems("ana");
                        assert_eq!(told.len(), problem_count, "{case}: {told:?}");
                        let Some((code, step, tool)) = expected else {
                            continue;
                        };
                        assert_eq!(told[0].code, code, "{case}");
                        assert!(told[0].remedy.contains(step), "{case}: {told:?}");
                        let offered = told[0].next_call.as_ref().map(|call| call.tool.as_str());
                        assert_eq!(offered, tool, "{case}");
                    }
                }
            }
        }
    }
}
