use std::path::{Path, PathBuf};
use std::time::Duration;

use futures_util::future::BoxFuture;
use rmcp::model::JsonObject;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::change::{
    self, Change, Check, Probe, Report, RunOptions, Statement, next_call, no_undo,
};
use super::ddl::{Toggle, parse_integer};
use super::host::{capture_offline, output_dir, output_dir_for};
use super::listing::{ListOrChange, list_answer, read_objects};
use super::write::DryRun;
use super::{AuditFacts, Call, Outcome, Route, ToolOutput, route};
use crate::audit::Decision;
use crate::config::programs::find_program;
use crate::error::{Error, Result};
use crate::render::quote_literal;
use crate::shape::UNTRUSTED_NOTICE;
use crate::tied_programs;
use crate::tool_specs;
use tokio_util::sync::CancellationToken;

const DESCRIPTION: &str = "Bring a database server back to a point in time, for example to the minute before a wrong DELETE. status shows whether the server archives its WAL, where, and which base backups there are. create_restore_point writes a named restore point now, so a risky change has a name to go back to. prepare copies a base backup (from pg_basebackup) into a new data folder and sets it up to replay the WAL archive (also one of .gz, .lz4, or .zst files) up to one target: target_time, target_name, target_lsn, target_xid, or, with none, the end of the archive. It gives the command that starts the new server on a port of its own. It never touches a running server or its folder and starts nothing. After the start, read the lost rows there and copy them back, or keep the new server.";

const PROGRAM_TIMEOUT: Duration = Duration::from_secs(60);
const TARGET_SETTINGS: [&str; 5] = [
    "recovery_target",
    "recovery_target_lsn",
    "recovery_target_name",
    "recovery_target_time",
    "recovery_target_xid",
];
const REPLACED_SETTINGS: [&str; 15] = [
    "recovery_target",
    "recovery_target_lsn",
    "recovery_target_name",
    "recovery_target_time",
    "recovery_target_xid",
    "recovery_target_inclusive",
    "recovery_target_timeline",
    "recovery_target_action",
    "restore_command",
    "recovery_end_command",
    "archive_cleanup_command",
    "archive_mode",
    "listen_addresses",
    "port",
    "primary_conninfo",
];
const PATH_SETTINGS: [&str; 5] = [
    "data_directory",
    "hba_file",
    "ident_file",
    "external_pid_file",
    "primary_slot_name",
];

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum RecoveryOperation {
    Status,
    CreateRestorePoint,
    Prepare,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Deserialize, Serialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum TargetAction {
    #[default]
    Pause,
    Promote,
    Shutdown,
}

impl TargetAction {
    const fn as_str(self) -> &'static str {
        match self {
            Self::Pause => "pause",
            Self::Promote => "promote",
            Self::Shutdown => "shutdown",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct RecoveryArgs {
    pub operation: RecoveryOperation,
    #[serde(default)]
    #[schemars(description = "prepare: a base backup in output_dir, or the absolute path of one.")]
    pub backup: String,
    #[serde(default)]
    #[schemars(description = "prepare: the absolute path of a new or empty folder on this host.")]
    pub data_directory: String,
    #[serde(default)]
    #[schemars(description = "Such as 2026-12-22 14:05:00+06; without an offset it is UTC.")]
    pub target_time: String,
    #[serde(default)]
    #[schemars(
        description = "create_restore_point: the name to write. prepare: the restore point to stop at."
    )]
    pub target_name: String,
    #[serde(default)]
    pub target_lsn: String,
    #[serde(default)]
    pub target_xid: String,
    #[serde(default)]
    #[schemars(
        description = "Stop as soon as the backup is consistent, without any later change."
    )]
    pub stop_when_consistent: bool,
    #[serde(default)]
    #[schemars(description = "off stops just before the target (default on).")]
    pub target_inclusive: Toggle,
    #[serde(default)]
    #[schemars(
        description = "pause (default) lets you look first; promote opens the server for writes."
    )]
    pub target_action: TargetAction,
    #[serde(default)]
    #[schemars(description = "latest (default), current, or a number.")]
    pub target_timeline: String,
    #[serde(default)]
    #[schemars(
        description = "The folder with the archived WAL files. Empty finds it from archive_command."
    )]
    pub archive_directory: String,
    #[serde(default)]
    #[schemars(
        description = "A restore_command of your own, with %f and %p, in place of the folder."
    )]
    pub restore_command: String,
    #[serde(default)]
    #[schemars(description = "The port of the new server; empty picks a free one.")]
    pub port: String,
    #[serde(default)]
    pub dry_run: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct BaseBackup {
    path: PathBuf,
    is_tar: bool,
    major: String,
    started_at: Option<time::OffsetDateTime>,
    first_wal: Option<String>,
    ends_at: Option<u64>,
    written_at: Option<time::OffsetDateTime>,
    tablespaces: Vec<(String, PathBuf)>,
}

struct Label {
    major: String,
    started_at: Option<time::OffsetDateTime>,
    first_wal: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Target {
    setting: &'static str,
    value: String,
    shown: String,
}

fn invalid(argument: &str, detail: impl Into<String>) -> Error {
    Error::ArgumentInvalid {
        argument: argument.to_owned(),
        detail: detail.into(),
    }
}

fn unreadable(path: &Path) -> impl Fn(std::io::Error) -> Error + '_ {
    move |source| Error::ConfigUnreadable {
        path: path.to_path_buf(),
        source,
    }
}

fn unwritable(path: &Path) -> impl Fn(std::io::Error) -> Error + '_ {
    move |source| Error::ConfigUnwritable {
        path: path.to_path_buf(),
        source,
    }
}

pub(super) fn parsed_time(text: &str) -> Option<time::OffsetDateTime> {
    use time::format_description::well_known::Rfc3339;
    let text = text.trim();
    let (day, rest) = text.split_once([' ', 'T'])?;
    let split = rest
        .char_indices()
        .find(|(_, character)| matches!(character, '+' | '-' | 'Z' | 'z' | ' '))
        .map_or(rest.len(), |(offset_start, _)| offset_start);
    let clock = rest.get(..split)?;
    let clock = match clock.matches(':').count() {
        1 => format!("{clock}:00"),
        2 => clock.to_owned(),
        _ => return None,
    };
    let zone = rest.get(split..)?.trim();
    let zone = match zone {
        "" | "Z" | "z" | "UTC" | "GMT" => "Z".to_owned(),
        zone if zone.len() == 3 => format!("{zone}:00"),
        zone if zone.len() == 5 && !zone.contains(':') => {
            format!("{}:{}", zone.get(..3)?, zone.get(3..)?)
        }
        zone => zone.to_owned(),
    };
    time::OffsetDateTime::parse(&format!("{day}T{clock}{zone}"), &Rfc3339).ok()
}

fn label_value<'a>(label: &'a str, name: &str) -> Option<&'a str> {
    label
        .lines()
        .find_map(|line| line.strip_prefix(name))
        .map(str::trim)
}

fn first_wal_of(label: &str) -> Option<String> {
    let line = label_value(label, "START WAL LOCATION:")?;
    let name = line.split("(file ").nth(1)?.split(')').next()?;
    Some(name.to_owned())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum ServerFile {
    None,
    Running,
    LeftBehind,
}

pub(super) fn server_file(folder: &Path) -> ServerFile {
    let path = folder.join("postmaster.pid");
    if !path.exists() {
        return ServerFile::None;
    }
    let pid = std::fs::read_to_string(&path)
        .ok()
        .and_then(|text| text.lines().next()?.trim().parse::<i32>().ok())
        .map(i32::unsigned_abs);
    match pid {
        Some(pid) if !tied_programs::may_be_running(pid) => ServerFile::LeftBehind,
        _ => ServerFile::Running,
    }
}

pub(super) fn has_running_server(folder: &Path) -> bool {
    server_file(folder) == ServerFile::Running
}

fn wal_position(text: &str) -> Option<u64> {
    let (high, low) = text.trim().split_once('/')?;
    let high = u32::from_str_radix(high, 16).ok()?;
    let low = u32::from_str_radix(low, 16).ok()?;
    Some((u64::from(high) << 32) | u64::from(low))
}

fn end_of_the_backup(folder: &Path) -> (Option<u64>, Option<time::OffsetDateTime>) {
    const END: &str = "\"End-LSN\":";
    const MANIFEST_END_BYTES: u64 = 65_536;
    let path = folder.join("backup_manifest");
    let written_at = std::fs::metadata(&path)
        .and_then(|metadata| metadata.modified())
        .ok()
        .map(time::OffsetDateTime::from);
    let mut last_part = Vec::new();
    let read = std::fs::File::open(&path).and_then(|mut file| {
        use std::io::{Read as _, Seek as _};
        let length = file.metadata()?.len();
        file.seek(std::io::SeekFrom::Start(
            length.saturating_sub(MANIFEST_END_BYTES),
        ))?;
        file.read_to_end(&mut last_part)
    });
    if let Err(error) = read {
        tracing::debug!(%error, path = %path.display(), "the manifest of a backup could not be read");
    }
    let ends_at = String::from_utf8_lossy(&last_part)
        .split(END)
        .skip(1)
        .filter_map(|rest| wal_position(rest.split('"').nth(1)?))
        .max();
    (ends_at, written_at)
}

fn label_in(folder: &Path) -> Result<Label> {
    let major = std::fs::read_to_string(folder.join("PG_VERSION")).map_err(|_| {
        invalid(
            "backup",
            format!(
                "{} is no base backup: it has neither PG_VERSION nor base.tar",
                folder.display()
            ),
        )
    })?;
    let label = std::fs::read_to_string(folder.join("backup_label")).map_err(|_| {
        invalid(
            "backup",
            format!(
                "{} has no backup_label, so it is no base backup that PostgreSQL can recover from",
                folder.display()
            ),
        )
    })?;
    Ok(Label {
        major: major.trim().to_owned(),
        started_at: label_value(&label, "START TIME:")
            .filter(|text| text.ends_with("UTC") || text.ends_with("GMT"))
            .and_then(parsed_time),
        first_wal: first_wal_of(&label),
    })
}

fn read_backup(path: &Path) -> Result<BaseBackup> {
    if server_file(path) != ServerFile::None {
        return Err(invalid(
            "backup",
            format!(
                "{} holds postmaster.pid, so it is the folder of a server and not a backup; pg_basebackup takes one",
                path.display()
            ),
        ));
    }
    let is_tar = !path.join("PG_VERSION").is_file()
        && ["base.tar", "base.tar.gz", "base.tar.lz4", "base.tar.zst"]
            .iter()
            .any(|name| path.join(name).is_file());
    let (ends_at, written_at) = end_of_the_backup(path);
    if is_tar {
        return Ok(BaseBackup {
            path: path.to_path_buf(),
            is_tar,
            major: String::new(),
            started_at: None,
            first_wal: None,
            ends_at,
            written_at,
            tablespaces: Vec::new(),
        });
    }
    let Label {
        major,
        started_at,
        first_wal,
    } = label_in(path)?;
    let mut tablespaces = Vec::new();
    let links = path.join("pg_tblspc");
    if let Ok(entries) = std::fs::read_dir(&links) {
        for directory_entry in entries.filter_map(std::result::Result::ok) {
            if let Ok(tablespace_path) = std::fs::read_link(directory_entry.path()) {
                tablespaces.push((
                    directory_entry.file_name().to_string_lossy().into_owned(),
                    tablespace_path,
                ));
            }
        }
    }
    Ok(BaseBackup {
        path: path.to_path_buf(),
        is_tar,
        major,
        started_at,
        first_wal,
        ends_at,
        written_at,
        tablespaces,
    })
}

fn chosen_target(args: &RecoveryArgs, backup: &BaseBackup) -> Result<Option<Target>> {
    let mut targets = Vec::new();
    let given = [
        (
            "target_time",
            "recovery_target_time",
            args.target_time.trim(),
        ),
        (
            "target_name",
            "recovery_target_name",
            args.target_name.trim(),
        ),
        ("target_lsn", "recovery_target_lsn", args.target_lsn.trim()),
        ("target_xid", "recovery_target_xid", args.target_xid.trim()),
    ];
    for (argument, setting, target_value) in given {
        if target_value.is_empty() {
            continue;
        }
        if target_value.contains(['\n', '\r', '\0']) {
            return Err(invalid(argument, "it holds a line break"));
        }
        let mut target_value = target_value.to_owned();
        match argument {
            "target_time" => {
                let time = parsed_time(&target_value).ok_or_else(|| {
                    invalid(
                        argument,
                        format!("`{target_value}` is not a time such as 2026-12-22 14:05:00+06"),
                    )
                })?;
                if backup.started_at.is_some_and(|started| time < started) {
                    return Err(invalid(
                        argument,
                        format!(
                            "{target_value} is before this backup began ({}), and recovery only goes forward from a backup; take an older one",
                            backup
                                .started_at
                                .map(|time| time.to_string())
                                .unwrap_or_default()
                        ),
                    ));
                }
                if time > time::OffsetDateTime::now_utc() {
                    return Err(invalid(
                        argument,
                        format!("{target_value} lies in the future"),
                    ));
                }
                let utc = time.to_offset(time::UtcOffset::UTC);
                target_value = format!(
                    "{} {:02}:{:02}:{:02}.{:06}+00",
                    utc.date(),
                    utc.hour(),
                    utc.minute(),
                    utc.second(),
                    utc.microsecond()
                );
            }
            "target_lsn" => {
                let position = wal_position(&target_value).ok_or_else(|| {
                    invalid(
                        argument,
                        format!("`{target_value}` is not a WAL position such as 0/16B3748"),
                    )
                })?;
                if backup.ends_at.is_some_and(|end| position < end) {
                    return Err(invalid(
                        argument,
                        format!(
                            "{target_value} lies before the end of this backup, and PostgreSQL can stop only after it; take an older backup"
                        ),
                    ));
                }
            }
            "target_xid" => {
                if target_value.parse::<u64>().is_err() {
                    return Err(invalid(
                        argument,
                        format!("`{target_value}` is not a transaction number"),
                    ));
                }
            }
            _ => {
                if target_value.len() >= 64 {
                    return Err(invalid(
                        argument,
                        "a restore point has at most 63 characters",
                    ));
                }
            }
        }
        let shown = format!("{} {target_value}", argument.trim_start_matches("target_"));
        targets.push(Target {
            setting,
            value: target_value,
            shown,
        });
    }
    if args.stop_when_consistent {
        targets.push(Target {
            setting: "recovery_target",
            value: "immediate".to_owned(),
            shown: "the end of the backup itself".to_owned(),
        });
    }
    if targets.len() > 1 {
        return Err(invalid(
            "target_time",
            "PostgreSQL stops at one target; send one of target_time, target_name, target_lsn, target_xid, or stop_when_consistent",
        ));
    }
    Ok(targets.pop())
}

fn archive_folder_in(command: &str) -> Option<PathBuf> {
    command
        .split_whitespace()
        .rev()
        .map(|word| word.trim_matches(['"', '\'', ';']))
        .find_map(|word| word.strip_suffix("/%f"))
        .map(|folder| PathBuf::from(folder.trim_matches(['"', '\''])))
        .filter(|folder| folder.is_absolute() && folder.is_dir())
}

pub(super) fn shell_quoted(text: &str) -> String {
    format!("'{}'", text.replace('\'', "'\\''"))
}

pub(super) fn shell_word(text: &str) -> String {
    let is_plain = !text.is_empty()
        && text
            .chars()
            .all(|character| character.is_ascii_alphanumeric() || "_./:=@+,-".contains(character));
    if is_plain {
        text.to_owned()
    } else {
        shell_quoted(text)
    }
}

const COMPRESSED_WAL_FORMATS: [(&str, &str, &str); 3] = [
    ("gz", "gunzip", "gunzip -c"),
    ("lz4", "lz4", "lz4 -d -c"),
    ("zst", "zstd", "zstd -q -d -c"),
];

fn copy_command(folder: &Path, ending: Option<&str>) -> String {
    let folder = shell_quoted(&folder.display().to_string().replace('%', "%%"));
    let plain = format!("cp {folder}/%f \"%p\"");
    let unpack = COMPRESSED_WAL_FORMATS
        .iter()
        .find(|(known, ..)| Some(*known) == ending)
        .map(|(ending, _, unpack)| format!("{unpack} {folder}/%f.{ending} > \"%p\""));
    match unpack {
        Some(unpack) => format!("if test -f {folder}/%f; then {plain}; else {unpack}; fi"),
        None => plain,
    }
}

fn is_wal_name(name: &str) -> bool {
    name.len() == 24 && name.bytes().all(|byte| byte.is_ascii_hexdigit())
}

fn wal_compression_ending(folder: &Path, first: Option<&str>) -> Option<&'static str> {
    let of_the_first = first.and_then(|first| {
        COMPRESSED_WAL_FORMATS
            .iter()
            .map(|(ending, ..)| *ending)
            .find(|ending| folder.join(format!("{first}.{ending}")).exists())
    });
    of_the_first.or_else(|| {
        std::fs::read_dir(folder)
            .into_iter()
            .flatten()
            .filter_map(std::result::Result::ok)
            .find_map(|directory_entry| {
                let name = directory_entry.file_name().to_string_lossy().into_owned();
                let (wal, ending) = name.split_once('.')?;
                let (known, ..) = COMPRESSED_WAL_FORMATS
                    .iter()
                    .find(|(known, ..)| *known == ending)?;
                is_wal_name(wal).then_some(*known)
            })
    })
}

fn is_on_the_path(program: &str) -> bool {
    std::env::var_os("PATH").is_some_and(|path| {
        std::env::split_paths(&path).any(|folder| folder.join(program).is_file())
    })
}

fn checked_timeline(text: &str) -> Result<String> {
    let text = text.trim().to_ascii_lowercase();
    if text.is_empty() {
        return Ok("latest".to_owned());
    }
    let is_known = matches!(text.as_str(), "latest" | "current")
        || text.parse::<u32>().is_ok_and(|timeline_id| timeline_id > 0);
    if is_known {
        return Ok(text);
    }
    Err(invalid(
        "target_timeline",
        format!("`{text}` is no timeline; send latest, current, or its number, such as 2"),
    ))
}

fn quoted_config_value(text: &str) -> String {
    format!("'{}'", text.replace('\\', "\\\\").replace('\'', "''"))
}

pub(super) fn setting_name(line: &str) -> Option<String> {
    let line = line.trim_start();
    if line.starts_with('#') {
        return None;
    }
    let name: String = line
        .chars()
        .take_while(|character| character.is_ascii_alphanumeric() || matches!(character, '_' | '.'))
        .collect();
    (!name.is_empty()).then(|| name.to_ascii_lowercase())
}

fn without_settings(text: &str, names: &[&str]) -> String {
    text.lines()
        .map(|line| match setting_name(line) {
            Some(name) if names.contains(&name.as_str()) => format!("#{line}\n"),
            _ => format!("{line}\n"),
        })
        .collect()
}

fn recovery_settings(
    args: &RecoveryArgs,
    target: Option<&Target>,
    timeline: String,
    command: &str,
    port: u16,
) -> Vec<(String, String)> {
    let mut settings = vec![
        ("restore_command".to_owned(), command.to_owned()),
        ("recovery_end_command".to_owned(), String::new()),
        ("archive_cleanup_command".to_owned(), String::new()),
        ("archive_mode".to_owned(), "off".to_owned()),
        ("primary_conninfo".to_owned(), String::new()),
        ("listen_addresses".to_owned(), "localhost".to_owned()),
        ("port".to_owned(), port.to_string()),
        ("recovery_target_timeline".to_owned(), timeline),
        (
            "recovery_target_action".to_owned(),
            args.target_action.as_str().to_owned(),
        ),
        (
            "recovery_target_inclusive".to_owned(),
            if args.target_inclusive.as_bool().unwrap_or(true) {
                "on"
            } else {
                "off"
            }
            .to_owned(),
        ),
    ];
    let is_target = |name: &str| target.is_some_and(|target| target.setting == name);
    settings.extend(
        TARGET_SETTINGS
            .into_iter()
            .filter(|name| !is_target(name))
            .map(|name| (name.to_owned(), String::new())),
    );
    settings.extend(target.map(|target| (target.setting.to_owned(), target.value.clone())));
    settings
}

pub(super) fn free_port(text: &str) -> Result<u16> {
    if let Some(port) = parse_integer("port", text)? {
        return u16::try_from(port)
            .ok()
            .filter(|port| *port > 0)
            .ok_or_else(|| invalid("port", "a port between 1 and 65535 is required"));
    }
    (5_433..5_533)
        .find(|port| std::net::TcpListener::bind(("127.0.0.1", *port)).is_ok())
        .ok_or_else(|| invalid("port", "no port between 5433 and 5532 is free; name one"))
}

#[cfg(unix)]
fn set_mode(path: &Path, mode: u32) -> std::io::Result<()> {
    use std::os::unix::fs::PermissionsExt as _;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode))
}

#[cfg(not(unix))]
fn set_mode(_path: &Path, _mode: u32) -> std::io::Result<()> {
    Ok(())
}

#[cfg(unix)]
fn link(place: &Path, name: &Path) -> std::io::Result<()> {
    std::os::unix::fs::symlink(place, name)
}

#[cfg(not(unix))]
fn link(_place: &Path, _name: &Path) -> std::io::Result<()> {
    Err(std::io::Error::other(
        "a backup with tablespaces can be prepared on a Unix host only",
    ))
}

fn copy_folder(
    from: &Path,
    destination: &Path,
    cancel: &CancellationToken,
) -> std::io::Result<u64> {
    let mut bytes = 0u64;
    let mut pending_folders = vec![(from.to_path_buf(), destination.to_path_buf())];
    while let Some((source, target)) = pending_folders.pop() {
        std::fs::create_dir_all(&target)?;
        set_mode(&target, 0o700)?;
        for directory_entry in std::fs::read_dir(&source)? {
            let directory_entry = directory_entry?;
            if cancel.is_cancelled() {
                return Err(std::io::ErrorKind::Interrupted.into());
            }
            let kind = directory_entry.file_type()?;
            let target_path = target.join(directory_entry.file_name());
            if kind.is_symlink() {
                continue;
            }
            if kind.is_dir() {
                pending_folders.push((directory_entry.path(), target_path));
            } else if kind.is_file() {
                bytes = bytes.saturating_add(std::fs::copy(directory_entry.path(), &target_path)?);
                set_mode(&target_path, 0o600)?;
            }
        }
    }
    Ok(bytes)
}

fn tablespace_folder(data_folder: &Path) -> PathBuf {
    let mut name = data_folder.file_name().unwrap_or_default().to_os_string();
    name.push("-tablespaces");
    data_folder.with_file_name(name)
}

fn note_of_a_target_inside(
    args: &RecoveryArgs,
    written_at: Option<time::OffsetDateTime>,
) -> Option<String> {
    let target = parsed_time(&args.target_time)?;
    let written_at = written_at.filter(|written_at| target < *written_at)?;
    Some(format!(
        "the files of this backup were written until {written_at}, and the target is earlier: when it falls inside the run of the backup, the new server stops with `requested recovery stop point is before consistent recovery point`, and an older backup is needed; a backup that was copied later carries the time of the copy, and then this means nothing"
    ))
}

fn note_of_the_version(backup_major: &str, server_major: &str) -> Option<String> {
    (!backup_major.is_empty() && backup_major != server_major).then(|| {
        format!(
            "this backup is of PostgreSQL {backup_major}, so start it with the programs of that version"
        )
    })
}

fn check_the_unpacked(
    args: &RecoveryArgs,
    data_folder: &Path,
    archive: Option<&Path>,
    server_major: &str,
) -> Result<Vec<String>> {
    let label = label_in(data_folder)?;
    let unpacked = BaseBackup {
        path: data_folder.to_path_buf(),
        is_tar: false,
        major: label.major,
        started_at: label.started_at,
        first_wal: label.first_wal,
        ends_at: None,
        written_at: None,
        tablespaces: Vec::new(),
    };
    chosen_target(args, &unpacked)?;
    if args.restore_command.trim().is_empty() {
        check_the_first_wal(&unpacked, archive)?;
    }
    Ok(note_of_the_version(&unpacked.major, server_major)
        .into_iter()
        .collect())
}

fn check_the_first_wal(backup: &BaseBackup, archive: Option<&Path>) -> Result<()> {
    let Some(first) = &backup.first_wal else {
        return Ok(());
    };
    let is_archived = |folder: &Path| {
        folder.join(first).exists()
            || COMPRESSED_WAL_FORMATS
                .iter()
                .any(|(ending, ..)| folder.join(format!("{first}.{ending}")).exists())
    };
    if backup.path.join("pg_wal").join(first).exists() || archive.is_some_and(is_archived) {
        return Ok(());
    }
    Err(invalid(
        "archive_directory",
        match archive {
            Some(folder) => format!(
                "{} does not hold {first}, the first WAL file this backup needs",
                folder.display()
            ),
            None => format!(
                "this backup was taken without WAL and cannot start without {first}, the first WAL file it needs; name the folder of the archive that holds it, or send restore_command"
            ),
        },
    ))
}

async fn unpack(backup: &BaseBackup, data_folder: &Path, cancel: &CancellationToken) -> Result<()> {
    let tar = std::env::var_os("PATH")
        .and_then(|path| {
            std::env::split_paths(&path)
                .map(|folder| folder.join("tar"))
                .find(|program| program.is_file())
        })
        .ok_or_else(|| Error::HostBinaryMissing {
            name: "tar".to_owned(),
        })?;
    let mut parts = Vec::new();
    for directory_entry in std::fs::read_dir(&backup.path).map_err(unreadable(&backup.path))? {
        let directory_entry = directory_entry.map_err(unreadable(&backup.path))?;
        let name = directory_entry.file_name().to_string_lossy().into_owned();
        if !name.contains(".tar") {
            continue;
        }
        if name.starts_with("base.tar") {
            parts.push((directory_entry.path(), data_folder.to_path_buf()));
        } else if name.starts_with("pg_wal.tar") {
            parts.push((directory_entry.path(), data_folder.join("pg_wal")));
        } else if let Some(oid) = name
            .split('.')
            .next()
            .filter(|oid| oid.parse::<u32>().is_ok())
        {
            parts.push((
                directory_entry.path(),
                tablespace_folder(data_folder).join(oid),
            ));
        }
    }
    parts.sort_by_key(|(_, target_path)| target_path.components().count());
    for (file, target_path) in parts {
        std::fs::create_dir_all(&target_path).map_err(unwritable(&target_path))?;
        set_mode(&target_path, 0o700).map_err(unwritable(&target_path))?;
        let arguments = [
            "-xf".to_owned(),
            file.display().to_string(),
            "-C".to_owned(),
            target_path.display().to_string(),
        ];
        let captured = capture_offline(
            &tar,
            &arguments,
            None,
            Some(cancel),
            Duration::from_secs(86_400),
        )
        .await?;
        if captured.exit_code != Some(0) {
            return Err(super::host::tail_error("tar", &captured));
        }
    }
    let map_file = data_folder.join("tablespace_map");
    if let Ok(text) = std::fs::read_to_string(&map_file) {
        let moved: String = text
            .lines()
            .filter_map(|line| line.split_once(' '))
            .map(|(oid, _)| {
                format!(
                    "{oid} {}\n",
                    tablespace_folder(data_folder).join(oid).display()
                )
            })
            .collect();
        std::fs::write(&map_file, moved).map_err(unwritable(&map_file))?;
    }
    Ok(())
}

fn copy_backup(backup: &BaseBackup, data_folder: &Path, cancel: &CancellationToken) -> Result<()> {
    copy_folder(&backup.path, data_folder, cancel).map_err(unwritable(data_folder))?;
    let links = data_folder.join("pg_tblspc");
    for (oid, place) in &backup.tablespaces {
        let new_place = tablespace_folder(data_folder).join(oid);
        copy_folder(place, &new_place, cancel).map_err(unwritable(&new_place))?;
        link(&new_place, &links.join(oid)).map_err(unwritable(&links))?;
    }
    Ok(())
}

const DEFAULT_HBA: &str = "local all all peer\nhost all all 127.0.0.1/32 scram-sha-256\nhost all all ::1/128 scram-sha-256\n";

fn write_private(path: &Path, text: &str) -> Result<()> {
    std::fs::write(path, text).map_err(unwritable(path))?;
    set_mode(path, 0o600).map_err(unwritable(path))
}

fn configure_data_folder(data_folder: &Path, settings: &[(String, String)]) -> Result<Vec<String>> {
    let mut notes = Vec::new();
    let _ = std::fs::remove_file(data_folder.join("postmaster.pid"));
    let _ = std::fs::remove_file(data_folder.join("postmaster.opts"));
    let _ = std::fs::remove_file(data_folder.join("standby.signal"));
    let main = data_folder.join("postgresql.conf");
    match std::fs::read_to_string(&main) {
        Ok(text) => write_private(&main, &without_settings(&text, &PATH_SETTINGS))?,
        Err(_) => {
            write_private(&main, "")?;
            notes.push("the backup holds no postgresql.conf, because the server keeps it elsewhere; the new server runs with the defaults, so copy over the settings that matter, such as max_connections and shared_preload_libraries".to_owned());
        }
    }
    let hba = data_folder.join("pg_hba.conf");
    if !hba.is_file() {
        write_private(&hba, DEFAULT_HBA)?;
        notes.push(
            "wrote a pg_hba.conf that lets only this host sign in, because the backup holds none"
                .to_owned(),
        );
    }
    let ident_path = data_folder.join("pg_ident.conf");
    if !ident_path.is_file() {
        write_private(&ident_path, "")?;
    }
    let stored = data_folder.join("postgresql.auto.conf");
    let stored_text = std::fs::read_to_string(&stored).unwrap_or_default();
    let kept: String = stored_text
        .lines()
        .filter(|line| {
            setting_name(line).is_none_or(|name| {
                !REPLACED_SETTINGS.contains(&name.as_str())
                    && !PATH_SETTINGS.contains(&name.as_str())
            })
        })
        .map(|line| format!("{line}\n"))
        .collect();
    let added: String = settings
        .iter()
        .map(|(name, value)| format!("{name} = {}\n", quoted_config_value(value)))
        .collect();
    write_private(&stored, &format!("{kept}{added}"))?;
    write_private(&data_folder.join("recovery.signal"), "")?;
    Ok(notes)
}

async fn check_data_folder(
    call: &Call,
    data_folder: &Path,
    settings: &[(String, String)],
) -> Check {
    let files = [
        "PG_VERSION",
        "recovery.signal",
        "postgresql.auto.conf",
        "global/pg_control",
    ];
    if let Some(missing) = files.iter().find(|name| !data_folder.join(name).is_file()) {
        return Check {
            has_passed: false,
            detail: format!("the new folder has no {missing}"),
        };
    }
    let Some(program) = find_program(call.settings(), "postgres") else {
        return Check {
            has_passed: true,
            detail: "the folder holds the backup, recovery.signal, and the settings; `postgres` is not on this host, so its own reading of them was not checked".to_owned(),
        };
    };
    let expected_settings = settings
        .iter()
        .filter(|(name, setting_value)| {
            !setting_value.is_empty()
                && (name.starts_with("recovery_target") || name == "restore_command")
                || name == "port"
        })
        .collect::<Vec<_>>();
    for (name, setting_value) in &expected_settings {
        let arguments = [
            "-D".to_owned(),
            data_folder.display().to_string(),
            "-C".to_owned(),
            name.clone(),
        ];
        let read = match capture_offline(&program, &arguments, None, None, PROGRAM_TIMEOUT).await {
            Ok(read) => read,
            Err(error) => {
                return Check {
                    has_passed: false,
                    detail: format!("PostgreSQL could not read the new settings: {error}"),
                };
            }
        };
        let shown = read.stdout.trim();
        if read.exit_code != Some(0) || (shown != setting_value && *name != "recovery_target_time")
        {
            return Check {
                has_passed: false,
                detail: format!(
                    "PostgreSQL reads {name} as `{shown}` where `{setting_value}` was written: {}",
                    super::host::error_line(read.stderr.lines())
                ),
            };
        }
    }
    Check {
        has_passed: true,
        detail: format!(
            "PostgreSQL reads {} settings of the new folder as they were written",
            expected_settings.len()
        ),
    }
}

async fn setting(call: &Call, name: &str) -> String {
    change::fetch_text(
        call,
        &format!(
            "SELECT pg_catalog.current_setting({}, true)",
            quote_literal(name)
        ),
        "",
    )
    .await
    .ok()
    .flatten()
    .unwrap_or_default()
}

pub(super) fn checked_data_directory(text: &str) -> Result<PathBuf> {
    let path = PathBuf::from(text.trim());
    if !path.is_absolute() {
        return Err(invalid(
            "data_directory",
            "prepare needs the absolute path of a new or empty folder",
        ));
    }
    if has_running_server(&path) {
        return Err(invalid(
            "data_directory",
            format!("{} is the folder of a running server", path.display()),
        ));
    }
    let spaces = tablespace_folder(&path);
    if spaces.exists() {
        return Err(invalid(
            "data_directory",
            format!(
                "{} is there, the place for the tablespaces of this folder, left by an earlier prepare; delete it, or name another folder",
                spaces.display()
            ),
        ));
    }
    let is_free = match std::fs::read_dir(&path) {
        Ok(mut entries) => entries.next().is_none(),
        Err(error) => error.kind() == std::io::ErrorKind::NotFound,
    };
    if !is_free {
        return Err(invalid(
            "data_directory",
            format!(
                "{} is not empty; OwnPG writes over nothing, so name a new folder",
                path.display()
            ),
        ));
    }
    if !path.parent().is_some_and(Path::is_dir) {
        return Err(invalid(
            "data_directory",
            format!("the folder above {} does not exist", path.display()),
        ));
    }
    Ok(path)
}

async fn backup_path(call: &Call, text: &str) -> Result<PathBuf> {
    let text = text.trim();
    if text.is_empty() {
        return Err(invalid(
            "backup",
            "prepare needs a base backup; status lists the ones that are there",
        ));
    }
    let path = PathBuf::from(text);
    if path.is_absolute() {
        return Ok(path);
    }
    let name = super::host::output_name("backup", text)?;
    let own = output_dir(call).await?;
    let folder = base_backup_folders(call)
        .await
        .into_iter()
        .find(|folder| folder.join(&name).exists())
        .unwrap_or(own);
    super::backup_place::find_input(call.settings(), &folder, "backup", &name)
}

async fn base_backup_folders(call: &Call) -> Vec<PathBuf> {
    let served = call.context.databases.served();
    let identity = served.known_identity();
    let mut folders: Vec<PathBuf> = [
        output_dir(call).await,
        output_dir_for(std::sync::Arc::clone(served.settings()), identity).await,
    ]
    .into_iter()
    .filter_map(std::result::Result::ok)
    .collect();
    folders.dedup();
    folders
}

async fn note_of_a_short_archive(
    call: &Call,
    args: &RecoveryArgs,
    target: Option<&Target>,
    wal_switch: WalSwitch,
) -> Option<String> {
    if !args.restore_command.trim().is_empty()
        || !args.archive_directory.trim().is_empty()
        || args.stop_when_consistent
    {
        return None;
    }
    let target = target?;
    let is_past_the_target = if target.setting == "recovery_target_time" {
        format!(
            "last_archived_time > {}::pg_catalog.timestamptz",
            quote_literal(&target.value)
        )
    } else {
        "false".to_owned()
    };
    let sql = format!(
        "SELECT CASE WHEN {is_past_the_target} THEN 'past' ELSE coalesce('at ' || last_archived_time::text, 'never') END \
         FROM pg_catalog.pg_stat_archiver"
    );
    let archived = change::fetch_text(call, &sql, "").await.ok().flatten()?;
    (archived != "past").then(|| {
        format!(
            "the running server archived its last WAL file {archived}, so the archive may end before {}; {} before the start, because without that WAL the new server stops with `recovery ended before configured recovery target was reached`",
            target.shown,
            wal_switch.sentence()
        )
    })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum WalSwitch {
    Here,
    ByAnother,
    OnThePrimary,
}

impl WalSwitch {
    const fn of(is_standby: bool, may_write: bool) -> Self {
        match (is_standby, may_write) {
            (true, _) => Self::OnThePrimary,
            (false, true) => Self::Here,
            (false, false) => Self::ByAnother,
        }
    }

    async fn in_the_call(call: &Call) -> Self {
        let sql = "SELECT pg_catalog.pg_is_in_recovery()::text";
        let is_standby = match change::fetch_text(call, sql, "").await {
            Ok(answer) => answer.as_deref() == Some("true"),
            Err(error) => {
                tracing::debug!(%error, "whether the server is a standby could not be read");
                false
            }
        };
        Self::of(is_standby, call.may_call(&tool_specs::PG_RUN_WRITE))
    }

    const fn sentence(self) -> &'static str {
        match self {
            Self::Here => {
                "SELECT pg_switch_wal() with pg_run_write archives the WAL file that is written now, so run it"
            }
            Self::ByAnother => {
                "SELECT pg_switch_wal() archives the WAL file that is written now, and this server of OwnPG may not run it, so a superuser runs it with psql"
            }
            Self::OnThePrimary => {
                "SELECT pg_switch_wal() archives the WAL file that is written now, and this server is a standby, where it is refused, so run it on the primary"
            }
        }
    }
}

async fn archive_of_the_call(call: &Call, args: &RecoveryArgs) -> Result<Option<PathBuf>> {
    let folder = args.archive_directory.trim();
    if folder.is_empty() {
        return Ok(archive_folder_in(&setting(call, "archive_command").await));
    }
    let path = PathBuf::from(folder);
    if !path.is_absolute() || !path.is_dir() {
        return Err(invalid(
            "archive_directory",
            "the absolute path of an existing folder on this host is required",
        ));
    }
    Ok(Some(path))
}

fn restore_command_for(
    args: &RecoveryArgs,
    backup: &BaseBackup,
    archive: Option<&Path>,
    notes: &mut Vec<String>,
) -> Result<String> {
    let given = args.restore_command.trim();
    if !given.is_empty() {
        if !given.contains("%f") || !given.contains("%p") || given.contains(['\n', '\r']) {
            return Err(invalid(
                "restore_command",
                "it needs %f, the file to fetch, and %p, the place to put it, on one line",
            ));
        }
        return Ok(given.to_owned());
    }
    let Some(folder) = archive else {
        if args.stop_when_consistent {
            check_the_first_wal(backup, None)?;
            return Ok("false".to_owned());
        }
        return Err(invalid(
            "archive_directory",
            "the WAL archive was not found from archive_command; name its folder, or send restore_command, or stop_when_consistent: true to stop at the end of the backup",
        ));
    };
    check_the_first_wal(backup, Some(folder))?;
    notes.push(format!("the WAL comes from {}", folder.display()));
    let ending = wal_compression_ending(folder, backup.first_wal.as_deref());
    if let Some((_, program, _)) = COMPRESSED_WAL_FORMATS
        .iter()
        .find(|(known, ..)| Some(*known) == ending)
    {
        notes.push(format!(
            "the archive holds compressed WAL files, so the restore command unpacks them with `{program}`{}",
            if is_on_the_path(program) {
                ""
            } else {
                "; that program is not on this host yet, so install it before the start"
            }
        ));
    }
    Ok(copy_command(folder, ending))
}

fn start_commands(bindir: &str, data_folder: &Path, port: u16) -> Value {
    let data_folder = shell_word(&data_folder.display().to_string());
    let program = shell_word(&format!("{bindir}pg_ctl"));
    json!({
        "start": format!("{program} -D {data_folder} -l {data_folder}/recovery.log -w start"),
        "stop": format!("{program} -D {data_folder} -m fast stop"),
        "log": format!("tail -n 40 {data_folder}/recovery.log"),
        "look": format!("ownpg serve --host 127.0.0.1 --port {port} --database DATABASE"),
        "finish": "SELECT pg_wal_replay_resume()",
    })
}

async fn prepare(call: &Call, args: &RecoveryArgs) -> Outcome {
    let backup_path = backup_path(call, &args.backup).await?;
    let backup = read_backup(&backup_path)?;
    let target = chosen_target(args, &backup)?;
    let timeline = checked_timeline(&args.target_timeline)?;
    let data_folder = checked_data_directory(&args.data_directory)?;
    if data_folder.starts_with(&backup.path) || backup.path.starts_with(&data_folder) {
        return Err(invalid(
            "data_directory",
            "the new folder and the backup cannot lie inside each other",
        )
        .into());
    }
    let major = call.engine().features().major().to_string();
    let mut notes: Vec<String> = note_of_the_version(&backup.major, &major)
        .into_iter()
        .chain(note_of_a_target_inside(args, backup.written_at))
        .collect();
    let archive = archive_of_the_call(call, args).await?;
    let command = restore_command_for(args, &backup, archive.as_deref(), &mut notes)?;
    let wal_switch = WalSwitch::in_the_call(call).await;
    let short_archive = note_of_a_short_archive(call, args, target.as_ref(), wal_switch).await;
    let port = free_port(&args.port)?;
    let settings = recovery_settings(args, target.as_ref(), timeline, &command, port);
    let bindir = find_program(call.settings(), "pg_ctl")
        .and_then(|path| path.parent().map(|folder| format!("{}/", folder.display())))
        .unwrap_or_default();
    let goal = target.as_ref().map_or_else(
        || "the end of the archive".to_owned(),
        |target| target.shown.clone(),
    );
    let facts = |decision| AuditFacts {
        operation: Some("prepare".to_owned()),
        statement_class: Some("host".to_owned()),
        statement: Some(format!(
            "prepare {} in {} up to {goal}",
            backup.path.display(),
            data_folder.display()
        )),
        decision: Some(decision),
        ..AuditFacts::default()
    };
    if args.dry_run {
        let lines: Vec<String> = settings
            .iter()
            .filter(|(_, value)| !value.is_empty())
            .map(|(name, value)| format!("{name} = {}", quoted_config_value(value)))
            .collect();
        let plan = format!(
            "copy {} to {}\ncreate recovery.signal\n{}",
            backup.path.display(),
            data_folder.display(),
            lines.join("\n")
        );
        let dry_run = DryRun {
            dry_run: true,
            sql: plan.clone(),
            kind: tool_specs::PG_RECOVERY.name.to_owned(),
            class: "host".to_owned(),
            destructive_reason: None,
            cascade_targets: Vec::new(),
            fingerprint: String::new(),
            notice: UNTRUSTED_NOTICE,
        };
        let text = format!("dry run: nothing was written\n{plan}\n");
        return Ok(ToolOutput::structured(&dry_run, text)?
            .with_facts(facts(Decision::DryRun))
            .into());
    }
    let written = write_data_folder(&backup, &data_folder, &settings, &call.cancel)
        .await
        .and_then(|mut folder_notes| {
            if backup.is_tar {
                let archive = archive.as_deref();
                folder_notes.extend(check_the_unpacked(args, &data_folder, archive, &major)?);
            }
            Ok(folder_notes)
        });
    let folder_notes = match written {
        Ok(folder_notes) => folder_notes,
        Err(error) => {
            let _ = super::off_the_runtime(move || {
                let _ = std::fs::remove_dir_all(tablespace_folder(&data_folder));
                std::fs::remove_dir_all(&data_folder)
            })
            .await;
            return Err(error.into());
        }
    };
    notes.extend(folder_notes);
    notes.push(
        "nothing was started, and the running server and its folder were not touched".to_owned(),
    );
    notes.push(match args.target_action {
        TargetAction::Pause => "the new server stops at the target and answers reads; when the state is right, pg_wal_replay_resume() opens it for writes, and when it is not, prepare another folder with another target",
        TargetAction::Promote => "the new server opens for writes at the target and starts a timeline of its own",
        TargetAction::Shutdown => "the new server stops itself at the target; remove recovery.signal before the next start",
    }.to_owned());
    let mut details = JsonObject::new();
    details.insert(
        "data_directory".to_owned(),
        json!(data_folder.display().to_string()),
    );
    details.insert("port".to_owned(), json!(port));
    details.insert("target".to_owned(), json!(goal));
    details.insert(
        "commands".to_owned(),
        start_commands(&bindir, &data_folder, port),
    );
    let change = Change {
        operation: "prepare".to_owned(),
        changed: format!(
            "prepared {} to recover to {goal}; run the command in details.commands.start as the user who owns the folder",
            data_folder.display()
        ),
        statements: Vec::new(),
        check: check_data_folder(call, &data_folder, &settings).await,
        undo: no_undo(format!(
            "it changed no database; delete {}{} when it is no longer needed",
            data_folder.display(),
            Some(tablespace_folder(&data_folder))
                .filter(|spaces| spaces.exists())
                .map(|spaces| format!(" and {}, where its tablespaces lie,", spaces.display()))
                .unwrap_or_default()
        )),
        next_calls: next_call(
            call,
            tool_specs::PG_RUN_WRITE.name,
            json!({"sql": "SELECT pg_switch_wal()"}),
            "puts the WAL up to now into the archive, before the new server starts",
        )
        .filter(|_| short_archive.is_some() && wal_switch == WalSwitch::Here)
        .into_iter()
        .chain(next_call(
            call,
            tool_specs::PG_RECOVERY.name,
            json!({"operation": "status"}),
            "see the archive and the backups again",
        ))
        .collect(),
        notes: notes.into_iter().chain(short_archive).collect(),
        details,
        notice: UNTRUSTED_NOTICE,
    };
    let text = change.render();
    Ok(ToolOutput::structured(&change, text)?
        .with_facts(facts(Decision::Allowed))
        .into())
}

async fn write_data_folder(
    backup: &BaseBackup,
    data: &Path,
    settings: &[(String, String)],
    cancel: &CancellationToken,
) -> Result<Vec<String>> {
    std::fs::create_dir_all(data).map_err(unwritable(data))?;
    set_mode(data, 0o700).map_err(unwritable(data))?;
    if backup.is_tar {
        unpack(backup, data, cancel).await?;
    } else {
        let (from, destination, stop) = (backup.clone(), data.to_path_buf(), cancel.clone());
        let copied =
            super::off_the_runtime(move || copy_backup(&from, &destination, &stop)).await?;
        if cancel.is_cancelled() {
            return Err(Error::CallCancelled);
        }
        copied?;
    }
    configure_data_folder(data, settings)
}

async fn physical_backups(call: &Call) -> Vec<Value> {
    let mut backups: Vec<Value> = base_backup_folders(call)
        .await
        .iter()
        .filter_map(|folder| std::fs::read_dir(folder).ok())
        .flatten()
        .filter_map(std::result::Result::ok)
        .filter(|directory_entry| directory_entry.path().is_dir())
        .filter_map(|directory_entry| {
            let backup = read_backup(&directory_entry.path()).ok()?;
            Some(json!({
                "name": directory_entry.file_name().to_string_lossy(),
                "started_at": backup.started_at.map(|time| time.to_string()),
                "first_wal": backup.first_wal,
                "format": if backup.is_tar { "tar" } else { "plain" },
            }))
        })
        .collect();
    backups.sort_by_key(|backup| std::cmp::Reverse(backup["started_at"].to_string()));
    backups
}

fn archive_reach(has_backup: bool, has_archived: bool, wal_switch: WalSwitch) -> String {
    match (has_backup, has_archived) {
        (true, true) => format!(
            "a point in time can be reached from the end of a base backup up to the newest archived WAL file; {}",
            wal_switch.sentence()
        ),
        (true, false) => format!(
            "no WAL file was archived yet, so only the end of a base backup can be reached; {}, and failed_count counts what went wrong",
            wal_switch.sentence()
        ),
        (false, _) => {
            "no base backup is in the backup folder, so no point in time can be reached yet; pg_basebackup takes one, and every moment after its end can be reached".to_owned()
        }
    }
}

fn note_of_a_failing_archive(row: &JsonObject) -> Option<String> {
    let is_failing = row.get("is_archiving_failing") == Some(&Value::Bool(true));
    let text = |name: &str| row.get(name).and_then(Value::as_str);
    is_failing.then(|| {
        format!(
            "archiving fails: the last try failed at {}, and {}, so no later moment can be reached; the WAL files stay in pg_wal until the disk of the server is full; correct archive_command or free its target, the server log names the reason",
            text("last_failed_time").unwrap_or("an unknown time"),
            text("last_archived_time").map_or_else(
                || "no file was archived before".to_owned(),
                |time| format!("the last file was archived at {time}")
            )
        )
    })
}

async fn status(call: &Call) -> Outcome {
    let mut rows = read_objects(
        call,
        "SELECT pg_catalog.current_setting('wal_level') AS wal_level, pg_catalog.current_setting('archive_mode') AS archive_mode, \
         a.archived_count, a.last_archived_wal, a.last_archived_time::text, a.failed_count, a.last_failed_time::text, \
         (a.last_failed_time IS NOT NULL AND (a.last_archived_time IS NULL OR a.last_failed_time > a.last_archived_time)) AS is_archiving_failing \
         FROM pg_catalog.pg_stat_archiver a",
        &[],
    )
    .await?;
    let command = setting(call, "archive_command").await;
    let folder = archive_folder_in(&command);
    let wal_switch = WalSwitch::in_the_call(call).await;
    let mut notes = Vec::new();
    if let Some(row) = rows.first_mut() {
        let is_archiving = row.get("archive_mode").is_some_and(|mode| mode != "off");
        row.insert(
            "archive_command".to_owned(),
            json!(crate::secrets::text_without_secrets(&command)),
        );
        row.insert(
            "archive_directory".to_owned(),
            json!(folder.as_ref().map(|folder| folder.display().to_string())),
        );
        let backups = physical_backups(call).await;
        let has_archived = row
            .get("last_archived_wal")
            .is_some_and(|wal| !wal.is_null());
        if is_archiving {
            notes.extend(note_of_a_failing_archive(row));
            notes.push(archive_reach(!backups.is_empty(), has_archived, wal_switch));
        } else {
            notes.push("the server does not archive its WAL, so only the end of a base backup can be reached; pg_configure sets archive_mode to on (needs a restart) and archive_command, for example test ! -f /absolute/archive/%f && cp %p /absolute/archive/%f".to_owned());
        }
        row.insert("base_backups".to_owned(), json!(backups));
    }
    list_answer("recovery status", rows, notes)
}

async fn create_restore_point(call: &Call, args: &RecoveryArgs) -> Outcome {
    let name = args.target_name.trim();
    if name.is_empty() || name.len() >= 64 {
        return Err(invalid(
            "target_name",
            "create_restore_point needs a name of 1 to 63 characters",
        )
        .into());
    }
    let wal_switch = WalSwitch::in_the_call(call).await;
    if wal_switch == WalSwitch::OnThePrimary {
        return Err(invalid(
            "operation",
            "this server is a standby, and PostgreSQL writes a restore point only on the primary; connect OwnPG to the primary and send the call there",
        )
        .into());
    }
    let role = change::connected_role(call).await;
    let required_privilege = super::change::RequiredPrivilege {
        needed: "EXECUTE on the function `pg_create_restore_point`".to_owned(),
        statement: format!(
            "GRANT EXECUTE ON FUNCTION pg_catalog.pg_create_restore_point(text) TO {}",
            crate::render::quote_identifier(&role)
        ),
    };
    let run = RunOptions {
        tool: tool_specs::PG_RECOVERY.name,
        dry_run: args.dry_run,
        confirm: true,
        transaction: "",
        timeout: None,
    };
    let statements = vec![Statement::new(
        format!(
            "SELECT pg_catalog.pg_create_restore_point({}) AS lsn",
            quote_literal(name)
        ),
        &["SelectStmt"],
    )];
    let report = Report {
        operation: "create_restore_point",
        changed: format!("wrote the restore point `{name}` into the WAL"),
        check: Probe {
            sql: "SELECT (pg_catalog.pg_current_wal_insert_lsn() > '0/0'::pg_catalog.pg_lsn)::text"
                .to_owned(),
            expected: Some("true".to_owned()),
            detail: "PostgreSQL gave the restore point a position in the WAL".to_owned(),
        },
        undo: no_undo("a restore point changes no row; nothing has to be undone"),
        next_calls: vec![next_call(
            call,
            tool_specs::PG_RECOVERY.name,
            json!({"operation": "status"}),
            "see whether the WAL is archived, which a later recovery needs",
        )],
        notes: vec![format!(
            "it can be reached with target_name once the WAL file that holds it is archived; {}",
            wal_switch.sentence()
        )],
        details: JsonObject::from_iter([("target_name".to_owned(), json!(name))]),
    };
    change::run(call, run, statements, &required_privilege, report).await
}

pub fn recovery(call: Call, args: RecoveryArgs) -> BoxFuture<'static, Outcome> {
    Box::pin(async move {
        match args.operation {
            RecoveryOperation::Status => status(&call).await,
            RecoveryOperation::CreateRestorePoint => create_restore_point(&call, &args).await,
            RecoveryOperation::Prepare => prepare(&call, &args).await,
        }
    })
}

pub fn routes() -> Result<Vec<Route>> {
    Ok(vec![route::<RecoveryArgs, ListOrChange, _>(
        &tool_specs::PG_RECOVERY,
        DESCRIPTION,
        recovery,
    )?])
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(fields: Value) -> RecoveryArgs {
        serde_json::from_value(fields).unwrap()
    }

    fn backup() -> BaseBackup {
        BaseBackup {
            path: PathBuf::from("/b"),
            is_tar: false,
            major: "18".to_owned(),
            started_at: parsed_time("2026-01-02 03:04:05 UTC"),
            first_wal: None,
            ends_at: wal_position("0/2000100"),
            written_at: None,
            tablespaces: Vec::new(),
        }
    }

    #[test]
    fn a_time_is_read_with_and_without_an_offset() {
        let utc = parsed_time("2026-01-02 03:04:05").unwrap();
        for text in [
            "2026-01-02T03:04:05Z",
            "2026-01-02 09:04:05+06",
            "2026-01-02 09:04:05+0600",
            "2026-01-02 09:04:05.000+06:00",
            "2026-01-02 03:04:05 UTC",
        ] {
            assert_eq!(parsed_time(text), Some(utc), "{text}");
        }
        assert!(parsed_time("yesterday").is_none());
        assert!(parsed_time("2026-01-02").is_none());
    }

    #[test]
    fn a_point_in_time_is_promised_only_with_a_backup_and_an_archive() {
        let here = WalSwitch::Here;
        let whole = archive_reach(true, true, here);
        assert!(
            whole.starts_with("a point in time can be reached from the end of a base backup"),
            "{whole}"
        );
        assert!(archive_reach(true, false, here).contains("no WAL file was archived yet"));
        for has_archived in [true, false] {
            assert!(archive_reach(false, has_archived, here).starts_with("no base backup"));
        }
    }

    #[test]
    fn a_wal_switch_is_offered_only_where_it_can_run() {
        for (is_standby, may_write, expected, part) in [
            (false, true, WalSwitch::Here, "pg_run_write"),
            (false, false, WalSwitch::ByAnother, "with psql"),
            (true, true, WalSwitch::OnThePrimary, "on the primary"),
            (true, false, WalSwitch::OnThePrimary, "on the primary"),
        ] {
            let found = WalSwitch::of(is_standby, may_write);
            assert_eq!(found, expected);
            assert!(found.sentence().contains(part), "{}", found.sentence());
            assert_eq!(
                found.sentence().contains("pg_run_write"),
                found == WalSwitch::Here
            );
        }
    }

    #[test]
    fn a_failing_archive_is_said() {
        let row = |fields: Value| fields.as_object().cloned().unwrap();
        let failing = row(json!({
            "is_archiving_failing": true, "last_failed_time": "2026-01-03 01:00", "last_archived_time": "2026-01-02 01:00"
        }));
        let note = note_of_a_failing_archive(&failing).unwrap();
        assert!(
            note.contains("2026-01-03") && note.contains("archived at 2026-01-02"),
            "{note}"
        );
        let never = row(
            json!({"is_archiving_failing": true, "last_failed_time": "2026-01-03", "last_archived_time": null}),
        );
        assert!(
            note_of_a_failing_archive(&never)
                .unwrap()
                .contains("no file was archived before")
        );
        assert_eq!(
            note_of_a_failing_archive(&row(json!({"is_archiving_failing": false}))),
            None
        );
    }

    const LABEL: &str = "START WAL LOCATION: 0/2000028 (file 000000010000000000000002)\nCHECKPOINT LOCATION: 0/2000060\nSTART TIME: 2026-01-02 03:04:05 UTC\n";

    #[test]
    fn an_unpacked_backup_gets_the_checks_of_a_plain_one() {
        let folder = tempfile::tempdir().unwrap();
        let archive = tempfile::tempdir().unwrap();
        let first = "000000010000000000000002";
        std::fs::write(folder.path().join("PG_VERSION"), "18\n").unwrap();
        std::fs::write(folder.path().join("backup_label"), LABEL).unwrap();
        std::fs::create_dir(folder.path().join("pg_wal")).unwrap();
        let check = |fields: Value, archive: Option<&Path>| {
            check_the_unpacked(&args(fields), folder.path(), archive, "19")
                .map_err(|error| error.to_string())
        };
        let end = || json!({"operation": "prepare", "stop_when_consistent": true});
        assert!(check(end(), None).unwrap_err().contains("without WAL"));
        assert!(
            check(end(), Some(archive.path()))
                .unwrap_err()
                .contains(first)
        );
        std::fs::write(archive.path().join(format!("{first}.gz")), "x").unwrap();
        let notes = check(end(), Some(archive.path())).unwrap();
        assert!(notes[0].contains("PostgreSQL 18"), "{notes:?}");
        std::fs::write(folder.path().join("pg_wal").join(first), "x").unwrap();
        check(end(), None).unwrap();
        let early = json!({"operation": "prepare", "target_time": "2026-01-01 00:00:00"});
        assert!(
            check(early, None)
                .unwrap_err()
                .contains("before this backup began")
        );
    }

    #[test]
    fn a_target_inside_the_run_of_a_backup_is_found() {
        let folder = tempfile::tempdir().unwrap();
        assert_eq!(end_of_the_backup(folder.path()), (None, None));
        std::fs::write(
            folder.path().join("backup_manifest"),
            "{ \"PostgreSQL-Backup-Manifest-Version\": 2,\n\"WAL-Ranges\": [\n{ \"Timeline\": 1, \"Start-LSN\": \"0/2000028\", \"End-LSN\": \"0/2000100\" }\n],\n",
        )
        .unwrap();
        let (ends_at, written_at) = end_of_the_backup(folder.path());
        assert_eq!(ends_at, wal_position("0/2000100"));
        let target = |lsn: &str| {
            let given = args(json!({"operation": "prepare", "target_lsn": lsn}));
            chosen_target(&given, &backup()).map_err(|error| error.to_string())
        };
        assert!(
            target("0/2000050")
                .unwrap_err()
                .contains("before the end of this backup")
        );
        target("0/2000100").unwrap();
        target("1/0").unwrap();
        let at = |time: &str| {
            let given = args(json!({"operation": "prepare", "target_time": time}));
            note_of_a_target_inside(&given, written_at)
        };
        assert!(at("2026-01-02 03:04:06").unwrap().contains("older backup"));
        assert_eq!(at("2999-01-01 00:00:00"), None);
        assert_eq!(at(""), None);
    }

    #[test]
    fn one_target_is_taken_and_a_time_before_the_backup_is_refused() {
        let target = chosen_target(
            &args(json!({"operation": "prepare", "target_time": "2026-01-03 09:00:00+06"})),
            &backup(),
        )
        .unwrap()
        .unwrap();
        assert_eq!(target.setting, "recovery_target_time");
        assert_eq!(target.value, "2026-01-03 03:00:00.000000+00");
        for wrong in [
            json!({"operation": "prepare", "target_time": "2026-01-01 00:00:00"}),
            json!({"operation": "prepare", "target_time": "2999-01-01 00:00:00"}),
            json!({"operation": "prepare", "target_lsn": "zz"}),
            json!({"operation": "prepare", "target_xid": "x"}),
            json!({"operation": "prepare", "target_name": "a", "target_xid": "5"}),
        ] {
            assert!(
                chosen_target(&args(wrong.clone()), &backup()).is_err(),
                "{wrong}"
            );
        }
        assert_eq!(
            chosen_target(&args(json!({"operation": "prepare"})), &backup()).unwrap(),
            None
        );
    }

    #[test]
    fn the_new_folder_never_points_at_the_old_one() {
        let text = "data_directory = '/old'\n  hba_file='/etc/x'\n#port = 1\nport = 5432\nwork_mem = 1MB\n";
        let kept = without_settings(text, &PATH_SETTINGS);
        assert!(kept.contains("#data_directory = '/old'"));
        assert!(kept.contains("#  hba_file='/etc/x'"));
        assert!(kept.contains("\nport = 5432\n") && kept.contains("work_mem = 1MB"));
        let folder = tempfile::tempdir().unwrap();
        let data_folder = folder.path().join("new");
        std::fs::create_dir(&data_folder).unwrap();
        std::fs::write(data_folder.join("postgresql.conf"), text).unwrap();
        std::fs::write(
            data_folder.join("postgresql.auto.conf"),
            "recovery_target_xid = '7'\nwork_mem = '2MB'\nprimary_conninfo = 'host=x password=hunter2'\n",
        )
        .unwrap();
        let given = args(json!({"operation": "prepare", "target_name": "it's"}));
        let target = chosen_target(&given, &backup()).unwrap();
        let settings = recovery_settings(
            &given,
            target.as_ref(),
            "latest".to_owned(),
            "cp '/a/%f' \"%p\"",
            5444,
        );
        assert_eq!(
            settings.last(),
            Some(&("recovery_target_name".to_owned(), "it's".to_owned())),
            "PostgreSQL refuses an empty target that follows the chosen one"
        );
        let notes = configure_data_folder(&data_folder, &settings).unwrap();
        assert_eq!(notes.len(), 1, "{notes:?}");
        let stored = std::fs::read_to_string(data_folder.join("postgresql.auto.conf")).unwrap();
        assert!(!stored.contains("hunter2"), "{stored}");
        assert!(stored.contains("work_mem = '2MB'"));
        assert!(stored.contains("recovery_target_name = 'it''s'"));
        assert!(stored.contains("recovery_target_xid = ''"));
        assert!(stored.contains("archive_mode = 'off'"));
        assert!(data_folder.join("recovery.signal").is_file());
        assert!(checked_data_directory(&data_folder.display().to_string()).is_err());
    }

    #[test]
    fn the_archive_folder_is_found_in_the_archive_command() {
        let folder = tempfile::tempdir().unwrap();
        let place = folder.path().display();
        for command in [
            format!("test ! -f {place}/%f && cp %p {place}/%f"),
            format!("cp \"%p\" \"{place}/%f\""),
        ] {
            assert_eq!(
                archive_folder_in(&command).as_deref(),
                Some(folder.path()),
                "{command}"
            );
        }
        assert_eq!(archive_folder_in("pgbackrest archive-push %p"), None);
        assert_eq!(
            copy_command(Path::new("/a b/50%"), None),
            "cp '/a b/50%%'/%f \"%p\""
        );
    }

    #[test]
    fn a_compressed_archive_gets_the_command_that_unpacks_it() {
        let folder = tempfile::tempdir().unwrap();
        let first = "000000010000000000000002";
        for (ending, unpack) in [
            ("gz", "gunzip -c"),
            ("lz4", "lz4 -d -c"),
            ("zst", "zstd -q -d -c"),
        ] {
            let packed = folder.path().join(format!("{first}.{ending}"));
            std::fs::write(&packed, "x").unwrap();
            assert_eq!(
                wal_compression_ending(folder.path(), Some(first)),
                Some(ending)
            );
            assert_eq!(wal_compression_ending(folder.path(), None), Some(ending));
            let command = copy_command(folder.path(), Some(ending));
            assert!(command.contains(unpack), "{command}");
            assert!(
                command.contains(&format!("/%f.{ending} > \"%p\"")),
                "{command}"
            );
            assert!(
                command.contains("/%f \"%p\""),
                "a history file can be plain: {command}"
            );
            std::fs::remove_file(&packed).unwrap();
        }
        std::fs::write(folder.path().join("notes.gz"), "x").unwrap();
        assert_eq!(wal_compression_ending(folder.path(), Some(first)), None);
        #[cfg(unix)]
        {
            let packed = folder.path().join(format!("{first}.gz"));
            let mut gzip = std::process::Command::new("gzip")
                .arg("-c")
                .stdin(std::process::Stdio::piped())
                .stdout(std::fs::File::create(&packed).unwrap())
                .spawn()
                .unwrap();
            std::io::Write::write_all(gzip.stdin.as_mut().unwrap(), b"wal").unwrap();
            assert!(gzip.wait().unwrap().success());
            let target = folder.path().join("target");
            let command = copy_command(folder.path(), Some("gz"))
                .replace("%f", first)
                .replace("%p", &target.display().to_string());
            let ran = std::process::Command::new("sh")
                .arg("-c")
                .arg(command)
                .status();
            assert!(ran.unwrap().success());
            assert_eq!(std::fs::read(&target).unwrap(), b"wal");
        }
    }

    #[test]
    fn a_printed_command_survives_a_folder_with_spaces() {
        let commands = start_commands("/opt/my pg/", Path::new("/data/it's new"), 5444);
        assert_eq!(
            commands["start"],
            "'/opt/my pg/pg_ctl' -D '/data/it'\\''s new' -l '/data/it'\\''s new'/recovery.log -w start"
        );
        let plain = start_commands("/usr/bin/", Path::new("/data/new"), 5444);
        assert_eq!(plain["stop"], "/usr/bin/pg_ctl -D /data/new -m fast stop");
    }

    #[test]
    fn a_timeline_is_checked_before_a_folder_is_made() {
        for (given, kept) in [("", "latest"), (" Current ", "current"), ("3", "3")] {
            assert_eq!(checked_timeline(given).unwrap(), kept);
        }
        for wrong in ["0", "-1", "newest", "2x"] {
            assert!(checked_timeline(wrong).is_err(), "{wrong}");
        }
    }

    #[test]
    fn a_left_tablespace_folder_is_named_and_not_the_empty_data_folder() {
        let folder = tempfile::tempdir().unwrap();
        let data_folder = folder.path().join("new");
        std::fs::create_dir(tablespace_folder(&data_folder)).unwrap();
        let refused = checked_data_directory(&data_folder.display().to_string())
            .unwrap_err()
            .to_string();
        assert!(refused.contains("new-tablespaces"), "{refused}");
        assert!(!refused.contains("is not empty"), "{refused}");
    }
}
