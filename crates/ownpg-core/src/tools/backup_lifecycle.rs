use std::io::Read;
use std::path::{Path, PathBuf};
use std::time::Duration;

use futures_util::future::BoxFuture;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use super::{
    AuditFacts, Call, DIRECTORY_WALK_DEPTH, Outcome, Route, ToolOutput, route, tail_lines,
    write_private_json,
};
use crate::error::{Error, Result};
use crate::render::{append_indented_lines, quote_identifier, quote_literal};
use crate::shape::UNTRUSTED_NOTICE;
use crate::tool_specs;

const POLICY_SET_DESCRIPTION: &str = "Write the backup policy into the OwnPG data directory as backup-policy.json with mode 0600: how often a backup is due in schedule_hours, how many recent backups to keep, and the pg_dump format to take (plain, custom, directory, or tar). pg_backup_status reads it to decide whether a backup is due and pg_backup_run uses its format. It writes only that one file and changes no database.";

const STATUS_DESCRIPTION: &str = "Report whether a backup is due: the output_dir path, the stored policy, the number of backup items and their total bytes, the age of the newest one, and the PostgreSQL archiver state from pg_stat_archiver with the last archived time, failure count, and last failure time. due is true when a policy exists and no backup is present or the newest one is at least schedule_hours old. It reads the directory and the archiver only and changes nothing.";

const RUN_DESCRIPTION: &str = "Run pg_dump on the host for the connected database, pinned to the scoped schema, into output_dir as ownpg-backup-<unix seconds>.dump using the stored policy format (custom when no policy exists). dry_run checks the setup and returns the file that would be written without running pg_dump; a real run needs confirm. It reports the file, byte size, sha256, exit code, and the last stderr lines, and a non-zero exit is an error. It refuses while masking rules exist. The password never reaches the command line.";

const REHEARSAL_DESCRIPTION: &str = "Prove a backup can be restored without touching the live database: create a scratch database named ownpg_rehearsal_<unix seconds>, pg_restore the named archive from output_dir into it with --exit-on-error, compare the table count in the scoped schema against the source database, then drop the scratch database in every path. dry_run checks the setup and returns the scratch database name without creating it; a real run needs confirm. restored is true only when the restore succeeded and both table counts match.";

const BACKUP_PREFIX: &str = "ownpg-backup-";
const BACKUP_SUFFIX: &str = ".dump";
const POLICY_FILE: &str = "backup-policy.json";
const DEFAULT_FORMAT: &str = "custom";
const STDERR_TAIL: usize = 10;
const DUMP_TIMEOUT: Duration = Duration::from_secs(3_600);
const PROGRAM_TIMEOUT: Duration = Duration::from_secs(3_600);

const ARCHIVE_SQL: &str = "SELECT last_archived_time::text, failed_count::bigint, last_failed_time::text FROM pg_catalog.pg_stat_archiver";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct BackupPolicy {
    pub schedule_hours: u32,
    pub keep: u32,
    pub format: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, JsonSchema)]
pub struct PolicySet {
    pub file: String,
    pub policy: BackupPolicy,
}

impl PolicySet {
    fn render(&self) -> String {
        format!(
            "{UNTRUSTED_NOTICE}\nbackup policy written to {}\nschedule: every {} h, keep {} backup(s), format {}\n",
            self.file, self.policy.schedule_hours, self.policy.keep, self.policy.format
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
            Some(policy) => text.push_str(&format!(
                "policy: every {} h, keep {} backup(s), format {}\n",
                policy.schedule_hours, policy.keep, policy.format
            )),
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
    pub bytes: u64,
    pub sha256: String,
    pub exit_code: Option<i32>,
    pub pruned: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub warning: Option<String>,
    pub stderr_tail: Vec<String>,
    pub format: String,
    pub dry_run: bool,
}

impl BackupRun {
    fn render(&self) -> String {
        let mut text = if self.dry_run {
            format!(
                "{UNTRUSTED_NOTICE}\ndry run: pg_dump was not run\n{}\nformat: {}\n",
                self.file, self.format
            )
        } else {
            format!(
                "{UNTRUSTED_NOTICE}\n{}\nformat: {}\nbytes: {}\nsha256: {}\nexit: {}\n",
                self.file,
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
    #[schemars(description = "How many recent backups to keep.")]
    pub keep: u32,
    #[schemars(description = "pg_dump format: plain, custom, directory, or tar.")]
    pub format: String,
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
    #[serde(default)]
    #[schemars(
        description = "Confirm the rehearsal; without it the call is refused and nothing runs."
    )]
    pub confirm: bool,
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

fn read_policy(data_dir: &Path) -> Result<Option<BackupPolicy>> {
    let path = policy_path(data_dir);
    let bytes = match std::fs::read(&path) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(source) => return Err(Error::ConfigUnreadable { path, source }),
    };
    let policy =
        serde_json::from_slice::<BackupPolicy>(&bytes).map_err(|error| Error::ConfigInvalid {
            setting: "backup-policy".to_owned(),
            value: path.display().to_string(),
            detail: error.to_string(),
        })?;
    Ok(Some(policy))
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

fn dump_arguments(database: &str, schema: &str, format: &str, path: &Path) -> Vec<String> {
    vec![
        format!("--dbname={database}"),
        format!("--schema={}", quote_identifier(schema)),
        format!("--format={format}"),
        "--no-password".to_owned(),
        format!("--file={}", path.display()),
    ]
}

fn restore_arguments(scratch: &str, schema: &str, path: &Path) -> Vec<String> {
    vec![
        format!("--dbname={scratch}"),
        "--exit-on-error".to_owned(),
        "--no-password".to_owned(),
        format!("--schema={schema}"),
        path.display().to_string(),
    ]
}

fn psql_arguments(database: &str, sql: String) -> Vec<String> {
    vec![
        "--no-psqlrc".to_owned(),
        "--no-password".to_owned(),
        "-d".to_owned(),
        database.to_owned(),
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

fn table_count_arguments(database: &str, schema: &str) -> Vec<String> {
    psql_arguments(
        database,
        format!(
            "SELECT count(*) FROM pg_catalog.pg_tables WHERE schemaname = {}",
            quote_literal(schema)
        ),
    )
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
    let captured =
        super::host::capture_program(call, "dropdb", &scratch_arguments(scratch), PROGRAM_TIMEOUT)
            .await;
    match captured {
        Ok(captured) => captured.exit_code == Some(0),
        Err(_) => false,
    }
}

pub fn policy(call: Call, args: PolicySetArgs) -> BoxFuture<'static, Outcome> {
    Box::pin(async move {
        let format = backup_format(&args.format)?;
        let backup_policy = BackupPolicy {
            schedule_hours: args.schedule_hours,
            keep: args.keep,
            format,
        };
        let data_dir = call.settings().paths.data_dir.clone();
        crate::config::profile::create_private_directory(&data_dir).map_err(|source| {
            Error::ConfigUnwritable {
                path: data_dir.clone(),
                source,
            }
        })?;
        let path = policy_path(&data_dir);
        write_private_json(&path, &backup_policy, "backup policy")?;
        let payload = PolicySet {
            file: path.display().to_string(),
            policy: backup_policy,
        };
        let text = payload.render();
        Ok(ToolOutput::structured(&payload, text)?
            .with_facts(AuditFacts {
                operation: Some("policy_set".to_owned()),
                statement: Some(path.display().to_string()),
                ..AuditFacts::default()
            })
            .into())
    })
}

pub fn status(call: Call, _args: super::health::NoArgs) -> BoxFuture<'static, Outcome> {
    Box::pin(async move {
        let directory = super::host::output_dir(&call)?;
        let listing = super::backup::list_backups(&directory, super::LIST_CAP)?;
        let policy = read_policy(&call.settings().paths.data_dir)?;
        let due = policy
            .as_ref()
            .is_some_and(|policy| match listing.newest_seconds_ago {
                None => true,
                Some(age) => age >= u64::from(policy.schedule_hours).saturating_mul(3_600),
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
        description = "Must be true: the run may remove backups older than the policy's kept count."
    )]
    pub confirm: bool,
}

pub fn run(call: Call, args: RunArgs) -> BoxFuture<'static, Outcome> {
    Box::pin(async move {
        super::masking::refuse_when_rules_exist(&call, "pg_backup_run")?;
        let directory = super::host::output_dir(&call)?;
        let policy = read_policy(&call.settings().paths.data_dir)?;
        let format = match &policy {
            Some(policy) => policy.format.clone(),
            None => DEFAULT_FORMAT.to_owned(),
        };
        let format = backup_format(&format)?;
        let name = super::host::output_name("file", &backup_file_name(epoch_nanos()))?;
        let planned = super::host::planned_output(&directory, &name)?;
        if args.dry_run {
            let payload = BackupRun {
                file: planned.display().to_string(),
                bytes: 0,
                sha256: String::new(),
                exit_code: None,
                pruned: 0,
                warning: None,
                stderr_tail: Vec::new(),
                format,
                dry_run: true,
            };
            let text = payload.render();
            return Ok(ToolOutput::structured(&payload, text)?.into());
        }
        if !args.confirm {
            return Err(Error::ConfirmationRequired {
                operation: "pg_backup_run".to_owned(),
                reason: "a backup run writes a dump file and removes backups beyond the policy's kept count".to_owned(),
                accepts_dry_run: true,
            }
            .into());
        }
        let is_directory = format == "directory";
        let (path, staging) = if is_directory {
            super::host::prepared_directory(&directory, &name)?
        } else {
            super::host::prepared_file(&directory, &name)?
        };
        let database = call.settings().database.value.clone();
        let schema = call.settings().schema.value.clone();
        let arguments = dump_arguments(&database, &schema, &format, &staging);
        let captured =
            super::host::capture_program(&call, "pg_dump", &arguments, DUMP_TIMEOUT).await;
        let captured = match captured {
            Ok(captured) if captured.exit_code == Some(0) => captured,
            Ok(captured) => {
                discard(&staging, is_directory);
                return Err(Error::SubprocessFailed {
                    program: "pg_dump".to_owned(),
                    status: failure_status(captured.exit_code, &captured.stderr),
                }
                .into());
            }
            Err(error) => {
                discard(&staging, is_directory);
                return Err(error.into());
            }
        };
        if let Err(error) = std::fs::rename(&staging, &path) {
            discard(&staging, is_directory);
            return Err(Error::ConfigUnwritable {
                path: path.clone(),
                source: error,
            }
            .into());
        }
        let (bytes, sha256) = digest(&path)?;
        let (pruned, warning) = match &policy {
            Some(policy) if policy.keep > 0 => prune(&directory, policy.keep),
            _ => (0, None),
        };
        let payload = BackupRun {
            file: path.display().to_string(),
            bytes,
            sha256,
            exit_code: captured.exit_code,
            pruned,
            warning,
            stderr_tail: tail_lines(&captured.stderr, STDERR_TAIL),
            format,
            dry_run: false,
        };
        let text = payload.render();
        Ok(ToolOutput::structured(&payload, text)?
            .with_facts(AuditFacts {
                operation: Some("backup".to_owned()),
                statement: Some(payload.file.clone()),
                statement_hash: Some(payload.sha256.clone()),
                ..AuditFacts::default()
            })
            .into())
    })
}

fn discard(path: &Path, is_directory: bool) {
    let outcome = if is_directory {
        std::fs::remove_dir_all(path)
    } else {
        std::fs::remove_file(path)
    };
    let _ = outcome;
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

fn prune(directory: &Path, keep: u32) -> (u64, Option<String>) {
    let Ok(directory_entries) = std::fs::read_dir(directory) else {
        return (
            0,
            Some("the output directory could not be read for pruning".to_owned()),
        );
    };
    let mut backups: Vec<(u128, String)> = directory_entries
        .filter_map(std::result::Result::ok)
        .map(|directory_entry| directory_entry.file_name().to_string_lossy().into_owned())
        .filter_map(|name| backup_epoch(&name).map(|epoch| (epoch, name)))
        .collect();
    backups.sort();
    let excess = backups.len().saturating_sub(keep as usize);
    let mut pruned = 0_u64;
    let mut warning = None;
    for (_, name) in backups.into_iter().take(excess) {
        let path = directory.join(&name);
        let Ok(metadata) = std::fs::symlink_metadata(&path) else {
            continue;
        };
        if metadata.file_type().is_symlink() {
            continue;
        }
        let outcome = if metadata.is_dir() {
            std::fs::remove_dir_all(&path)
        } else {
            std::fs::remove_file(&path)
        };
        match outcome {
            Ok(()) => pruned = pruned.saturating_add(1),
            Err(error) => warning = Some(format!("could not remove {name}: {error}")),
        }
    }
    (pruned, warning)
}

pub fn rehearsal(call: Call, args: RehearsalArgs) -> BoxFuture<'static, Outcome> {
    Box::pin(async move {
        let directory = super::host::output_dir(&call)?;
        let name = super::host::output_name("file", &args.file)?;
        let path = super::host::existing_input(&directory, &name)?;
        let database = call.settings().database.value.clone();
        let schema = call.settings().schema.value.clone();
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
        if !args.confirm {
            return Err(Error::ConfirmationRequired {
                operation: "pg_restore_rehearsal".to_owned(),
                reason: "a rehearsal creates a scratch database from this archive and drops it afterwards".to_owned(),
                accepts_dry_run: true,
            }
            .into());
        }
        let created = super::host::capture_program(
            &call,
            "createdb",
            &scratch_arguments(&scratch),
            PROGRAM_TIMEOUT,
        )
        .await;
        match created {
            Ok(captured) if captured.exit_code == Some(0) => {}
            Ok(captured) => {
                let status = failure_status(captured.exit_code, &captured.stderr);
                return Err(Error::SubprocessFailed {
                    program: "createdb".to_owned(),
                    status,
                }
                .into());
            }
            Err(error) => {
                return Err(error.into());
            }
        }
        match super::host::capture_program(
            &call,
            "psql",
            &create_schema_arguments(&scratch, &schema),
            PROGRAM_TIMEOUT,
        )
        .await
        {
            Ok(captured) if captured.exit_code == Some(0) => {}
            Ok(captured) => {
                let status = failure_status(captured.exit_code, &captured.stderr);
                drop_scratch(&call, &scratch).await;
                return Err(Error::SubprocessFailed {
                    program: "psql".to_owned(),
                    status,
                }
                .into());
            }
            Err(error) => {
                drop_scratch(&call, &scratch).await;
                return Err(error.into());
            }
        }
        let restore = super::host::capture_program(
            &call,
            "pg_restore",
            &restore_arguments(&scratch, &schema, &path),
            PROGRAM_TIMEOUT,
        )
        .await;
        let restored_count = super::host::capture_program(
            &call,
            "psql",
            &table_count_arguments(&scratch, &schema),
            PROGRAM_TIMEOUT,
        )
        .await;
        let source_count = super::host::capture_program(
            &call,
            "psql",
            &table_count_arguments(&database, &schema),
            PROGRAM_TIMEOUT,
        )
        .await;
        let dropped = drop_scratch(&call, &scratch).await;
        let restore = restore?;
        let tables_source = table_count(&source_count?)?;
        let tables_restored = table_count(&restored_count?)?;
        let payload = Rehearsal {
            file: path.display().to_string(),
            scratch_database: scratch,
            tables_source,
            tables_restored,
            is_restored: restore.exit_code == Some(0)
                && tables_restored == tables_source
                && tables_restored >= 0,
            is_dropped: dropped,
            stderr_tail: if super::masking::read_rules(&call.settings().paths.data_dir)?.is_empty()
            {
                tail_lines(&restore.stderr, STDERR_TAIL)
            } else {
                Vec::new()
            },
            dry_run: false,
        };
        let text = payload.render();
        Ok(ToolOutput::structured(&payload, text)?
            .with_facts(AuditFacts {
                operation: Some("restore_rehearsal".to_owned()),
                statement: Some(payload.file.clone()),
                row_count: Some(u64::try_from(payload.tables_restored).unwrap_or_default()),
                ..AuditFacts::default()
            })
            .into())
    })
}

pub fn routes() -> Result<Vec<Route>> {
    Ok(vec![
        route::<PolicySetArgs, PolicySet, _>(
            &tool_specs::PG_BACKUP_POLICY_SET,
            POLICY_SET_DESCRIPTION,
            policy,
        )?,
        route::<super::health::NoArgs, BackupStatus, _>(
            &tool_specs::PG_BACKUP_STATUS,
            STATUS_DESCRIPTION,
            status,
        )?,
        route::<RunArgs, BackupRun, _>(&tool_specs::PG_BACKUP_RUN, RUN_DESCRIPTION, run)?,
        route::<RehearsalArgs, Rehearsal, _>(
            &tool_specs::PG_RESTORE_REHEARSAL,
            REHEARSAL_DESCRIPTION,
            rehearsal,
        )?,
    ])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_policy_round_trips_through_the_data_dir() {
        let directory = tempfile::tempdir().unwrap();
        assert_eq!(read_policy(directory.path()).unwrap(), None);
        let policy = BackupPolicy {
            schedule_hours: 6,
            keep: 14,
            format: "custom".to_owned(),
        };
        let path = policy_path(directory.path());
        write_private_json(&path, &policy, "backup policy").unwrap();
        assert_eq!(read_policy(directory.path()).unwrap(), Some(policy));
    }

    #[test]
    fn a_malformed_policy_is_a_config_invalid_error() {
        let directory = tempfile::tempdir().unwrap();
        std::fs::write(policy_path(directory.path()), b"{ not json").unwrap();
        let error = read_policy(directory.path()).unwrap_err();
        assert_eq!(error.id(), crate::error::ErrorId::ConfigInvalid);
        assert!(error.to_string().contains("backup-policy"));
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
        assert_eq!(
            dump_arguments("app", "it's", "custom", path),
            vec![
                "--dbname=app".to_owned(),
                "--schema=\"it's\"".to_owned(),
                "--format=custom".to_owned(),
                "--no-password".to_owned(),
                "--file=/backups/ownpg-backup-5.dump".to_owned(),
            ]
        );
        assert_eq!(
            restore_arguments("ownpg_rehearsal_7", "app", path),
            vec![
                "--dbname=ownpg_rehearsal_7".to_owned(),
                "--exit-on-error".to_owned(),
                "--no-password".to_owned(),
                "--schema=app".to_owned(),
                "/backups/ownpg-backup-5.dump".to_owned(),
            ]
        );
        let arguments = create_schema_arguments("ownpg_rehearsal_7", "it's");
        assert!(
            arguments
                .iter()
                .any(|part| part == "CREATE SCHEMA IF NOT EXISTS \"it's\"")
        );
        let arguments = table_count_arguments("ownpg_rehearsal_7", "it's");
        assert_eq!(
            arguments,
            [
                "--no-psqlrc",
                "--no-password",
                "-d",
                "ownpg_rehearsal_7",
                "-tA",
                "-c",
                "SELECT count(*) FROM pg_catalog.pg_tables WHERE schemaname = 'it''s'",
            ]
        );
    }

    #[test]
    fn pruning_counts_only_the_dumps_this_tool_wrote_and_keeps_the_newest() {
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
        assert_eq!(prune(directory.path(), 1), (2, None));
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
            bytes: 0,
            sha256: String::new(),
            exit_code: None,
            pruned: 0,
            warning: None,
            stderr_tail: Vec::new(),
            format: "custom".to_owned(),
            dry_run: true,
        };
        let text = dry.render();
        assert!(text.contains("dry run"));
        assert!(text.contains("format: custom"));
        assert!(text.contains("ownpg-backup-1.dump"));
    }
}
