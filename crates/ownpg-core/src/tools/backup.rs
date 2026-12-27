use std::collections::BTreeMap;
use std::path::Path;
use std::time::{Duration, SystemTime};

use futures_util::future::BoxFuture;
use schemars::JsonSchema;
use serde::Serialize;

use super::backup_contents::{self, Scope};
use super::{Call, DIRECTORY_WALK_DEPTH, Outcome, Route, ToolOutput, route, tail_lines};
use crate::error::{Error, Result};
use crate::render::append_indented_lines;
use crate::shape::UNTRUSTED_NOTICE;
use crate::tool_specs;

const LIST_DESCRIPTION: &str = "List the backups in the configured output_dir with their kind, size, age, and what OwnPG put into them, newest first, and, with a stored backup policy, say when the newest one is older than the policy allows. taken_seconds_ago counts from the time in the name of a backup that OwnPG took, from the start that a base backup notes, and else from the time of the file; modified_seconds_ago is always the time of the file. rehearsal is the last result of pg_restore_rehearsal for that file. It reads the directory only and changes nothing. Use it to see which files pg_restore and pg_recovery can start from.";

const CHECK_DESCRIPTION: &str = "Check that a backup file or directory inside output_dir can be read and report what it is: the object count by type for a pg_restore archive, which it reads with pg_restore --list, and the file count and size for a physical base backup, as files or in the tar format. A plain SQL dump and a dump of the roles are no archives: readable then says whether the file has its end mark, and detail names what brings it back. A compressed file has to be unpacked first. It changes nothing. This proves that the file can be read, not that a restore succeeds; pg_restore_rehearsal proves that.";

const LIST_CAP: usize = 200;
const CHECK_TIMEOUT: Duration = Duration::from_secs(120);
const STDERR_TAIL: usize = 12;
const SHORT_LIST_BYTES: usize = 4 * 1_024 * 1_024;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, JsonSchema)]
pub struct BackupEntry {
    pub name: String,
    pub kind: String,
    pub is_backup: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub holds: Option<String>,
    pub size_bytes: u64,
    pub taken_seconds_ago: u64,
    pub modified_seconds_ago: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rehearsal: Option<RehearsalResult>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, JsonSchema)]
pub struct RehearsalResult {
    pub file: String,
    pub is_restored: bool,
    pub seconds_ago: u64,
}

impl RehearsalResult {
    pub(super) fn shown(&self) -> String {
        format!(
            "{} {} s ago",
            if self.is_restored {
                "restored in a rehearsal"
            } else {
                "not restored by a rehearsal"
            },
            self.seconds_ago
        )
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, JsonSchema)]
pub struct BackupListing {
    pub directory: String,
    pub backup_entries: Vec<BackupEntry>,
    pub backup_count: u64,
    #[serde(skip)]
    pub uncounted_backups: u64,
    #[serde(skip)]
    pub last_rehearsal: Option<RehearsalResult>,
    pub total_bytes: u64,
    pub newest_seconds_ago: Option<u64>,
    pub truncated: bool,
    pub note: String,
}

impl BackupListing {
    fn render(&self) -> String {
        let mut text = format!(
            "{UNTRUSTED_NOTICE}\n{}\n{} backup(s), {} bytes in the folder\n",
            self.directory, self.backup_count, self.total_bytes
        );
        for backup_entry in &self.backup_entries {
            text.push_str(&format!(
                "{}  {}  {} bytes  {} s ago{}{}\n",
                backup_entry.kind,
                backup_entry.name,
                backup_entry.size_bytes,
                backup_entry.taken_seconds_ago,
                backup_entry
                    .holds
                    .as_ref()
                    .map(|holds| format!("  {holds}"))
                    .unwrap_or_default(),
                backup_entry
                    .rehearsal
                    .as_ref()
                    .map(|rehearsal| format!("  {}", rehearsal.shown()))
                    .unwrap_or_default()
            ));
        }
        if !self.note.is_empty() {
            text.push_str(&self.note);
            text.push('\n');
        }
        text
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, JsonSchema)]
pub struct ObjectCount {
    pub object_type: String,
    pub object_count: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, JsonSchema)]
pub struct BackupCheck {
    pub file: String,
    pub kind: String,
    pub readable: bool,
    pub timed_out: bool,
    pub object_count: u64,
    pub object_counts: Vec<ObjectCount>,
    pub file_count: u64,
    pub size_bytes: u64,
    pub detail: String,
    pub stderr_tail: Vec<String>,
}

impl BackupCheck {
    fn render(&self) -> String {
        let mut text = format!(
            "{UNTRUSTED_NOTICE}\n{}\nkind: {}\nreadable: {}\ntimed out: {}\nobjects: {}\nfiles: {}\nsize: {} bytes\n{}\n",
            self.file,
            self.kind,
            self.readable,
            self.timed_out,
            self.object_count,
            self.file_count,
            self.size_bytes,
            self.detail
        );
        for counted_object in &self.object_counts {
            text.push_str(&format!(
                "{}  {}\n",
                counted_object.object_type, counted_object.object_count
            ));
        }
        append_indented_lines(&mut text, &self.stderr_tail);
        text
    }
}

fn recursive_size(path: &Path, depth: u32, unread: &mut usize) -> u64 {
    if depth > DIRECTORY_WALK_DEPTH {
        *unread += 1;
        return 0;
    }
    let Ok(directory_entries) = std::fs::read_dir(path) else {
        *unread += 1;
        return 0;
    };
    let mut total_bytes = 0_u64;
    for directory_entry in directory_entries.filter_map(std::result::Result::ok) {
        let Ok(metadata) = std::fs::symlink_metadata(directory_entry.path()) else {
            *unread += 1;
            continue;
        };
        if metadata.file_type().is_symlink() {
            continue;
        }
        if metadata.is_dir() {
            total_bytes = total_bytes.saturating_add(recursive_size(
                &directory_entry.path(),
                depth + 1,
                unread,
            ));
        } else {
            total_bytes = total_bytes.saturating_add(metadata.len());
        }
    }
    total_bytes
}

fn age_seconds(modified_at: Option<SystemTime>) -> u64 {
    modified_at
        .and_then(|stamp| stamp.elapsed().ok())
        .map_or(0, |age| age.as_secs())
}

const PEEK_BYTES: u64 = 512;
const END_PEEK_BYTES: u64 = 4_096;
const ONE_DAY: Duration = Duration::from_secs(86_400);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FileForm {
    Archive,
    PlainDump,
    ClusterDump,
    Packed(&'static str),
}

const FILE_STARTS: [(&[u8], FileForm); 5] = [
    (b"PGDMP", FileForm::Archive),
    (b"toc.dat", FileForm::Archive),
    (&[0x1f, 0x8b], FileForm::Packed("gzip")),
    (&[0x04, 0x22, 0x4d, 0x18], FileForm::Packed("lz4")),
    (&[0x28, 0xb5, 0x2f, 0xfd], FileForm::Packed("zstd")),
];
const SQL_STARTS: [(&[u8], FileForm); 2] = [
    (b"-- PostgreSQL database dump\n", FileForm::PlainDump),
    (
        b"-- PostgreSQL database cluster dump\n",
        FileForm::ClusterDump,
    ),
];
const PLAIN_DUMP_END: &[u8] = b"-- PostgreSQL database dump complete";
const CLUSTER_DUMP_END: &[u8] = b"-- PostgreSQL database cluster dump complete";

fn holds_bytes(text: &[u8], part: &[u8]) -> bool {
    text.windows(part.len()).any(|window| window == part)
}

fn form_of(first_bytes: &[u8]) -> Option<FileForm> {
    let by_start = FILE_STARTS
        .iter()
        .find(|(start, _)| first_bytes.starts_with(start));
    by_start
        .or_else(|| {
            SQL_STARTS
                .iter()
                .find(|(start, _)| holds_bytes(first_bytes, start))
        })
        .map(|(_, form)| *form)
}

fn form_of_the_file(path: &Path) -> Option<FileForm> {
    use std::io::Read as _;
    let mut first_bytes = Vec::new();
    std::fs::File::open(path)
        .and_then(|file| file.take(PEEK_BYTES).read_to_end(&mut first_bytes))
        .ok()?;
    form_of(&first_bytes)
}

fn has_end_mark(path: &Path, size_bytes: u64, mark: &[u8]) -> bool {
    use std::io::{Read as _, Seek as _, SeekFrom};
    let mut last_bytes = Vec::new();
    let read = std::fs::File::open(path).and_then(|mut file| {
        file.seek(SeekFrom::Start(size_bytes.saturating_sub(END_PEEK_BYTES)))?;
        file.read_to_end(&mut last_bytes)
    });
    read.is_ok() && holds_bytes(&last_bytes, mark)
}

fn is_tar_of_a_cluster(path: &Path) -> bool {
    ["base.tar", "base.tar.gz", "base.tar.lz4", "base.tar.zst"]
        .iter()
        .any(|name| path.join(name).is_file())
}

pub(super) fn holds_a_cluster(path: &Path) -> bool {
    is_physical_backup(path) || is_tar_of_a_cluster(path)
}

fn holds_a_backup(path: &Path, is_directory: bool) -> bool {
    if is_directory {
        return path.join("toc.dat").is_file() || holds_a_cluster(path);
    }
    matches!(
        form_of_the_file(path),
        Some(FileForm::Archive | FileForm::PlainDump | FileForm::Packed(_))
    )
}

fn start_of_a_base_backup(label: &str) -> Option<(SystemTime, bool)> {
    let start = label
        .lines()
        .find_map(|line| line.strip_prefix("START TIME: "))?
        .trim();
    if let Some(at) = super::point_in_time::parsed_time(start) {
        return Some((at.into(), true));
    }
    let (moment, _) = start.rsplit_once(' ')?;
    super::point_in_time::parsed_time(moment).map(|at| (at.into(), false))
}

fn taken_at(path: &Path, name: &str, changed_at: Option<SystemTime>) -> Option<SystemTime> {
    let now = SystemTime::now();
    let named = super::backup_lifecycle::backup_epoch(name)
        .and_then(|nanoseconds| u64::try_from(nanoseconds).ok())
        .and_then(|nanoseconds| {
            SystemTime::UNIX_EPOCH.checked_add(Duration::from_nanos(nanoseconds))
        })
        .filter(|at| *at <= now);
    if named.is_some() {
        return named;
    }
    let label = std::fs::read_to_string(path.join("backup_label")).ok();
    match label.as_deref().and_then(start_of_a_base_backup) {
        Some((at, true)) if at <= now => Some(at),
        Some((at, false))
            if changed_at.is_none_or(|changed_at| {
                changed_at
                    .duration_since(at)
                    .is_ok_and(|later| later > ONE_DAY)
            }) =>
        {
            Some(at)
        }
        _ => changed_at,
    }
}

pub(crate) fn is_due(newest_seconds_ago: Option<u64>, due_after_seconds: u64) -> bool {
    newest_seconds_ago.is_none_or(|age| age >= due_after_seconds)
}

#[derive(Debug, Clone)]
pub(crate) struct Wanted {
    pub(crate) scope: Scope,
    pub(crate) takes_foreign_files: bool,
    pub(crate) due_after_seconds: u64,
}

struct Found {
    backup_entry: BackupEntry,
    is_wanted: bool,
}

fn look_at(
    path: &Path,
    name: String,
    metadata: &std::fs::Metadata,
    wanted: Option<&Wanted>,
    unread: &mut usize,
) -> Found {
    let is_directory = metadata.is_dir();
    let is_backup = holds_a_backup(path, is_directory);
    let contents = backup_contents::read(path);
    let is_wanted = wanted.is_none_or(|wanted| match &contents {
        Some(contents) => contents.answers(&wanted.scope),
        None if holds_a_cluster(path) => wanted
            .scope
            .may_be_of(super::backup_place::identity_of_a_base_backup(path).as_deref()),
        None => wanted.takes_foreign_files && !name.starts_with(backup_contents::BACKUP_PREFIX),
    });
    let holds = contents.map(|contents| {
        let is_of_another = wanted.is_some_and(|wanted| {
            !wanted
                .scope
                .may_be_of(contents.scope.system_identifier.as_deref())
        });
        let server = if is_of_another {
            ", another server"
        } else {
            ""
        };
        format!("{}{server}", contents.shown())
    });
    let changed_at = metadata.modified().ok();
    let now = super::run_once::unix_seconds();
    Found {
        is_wanted: is_backup && is_wanted,
        backup_entry: BackupEntry {
            kind: if is_directory { "directory" } else { "file" }.to_owned(),
            is_backup,
            holds,
            size_bytes: if is_directory {
                recursive_size(path, 0, unread)
            } else {
                metadata.len()
            },
            modified_seconds_ago: age_seconds(changed_at),
            taken_seconds_ago: age_seconds(taken_at(path, &name, changed_at)),
            rehearsal: backup_contents::rehearsal_of(path).map(|rehearsed| RehearsalResult {
                file: name.clone(),
                is_restored: rehearsed.is_restored,
                seconds_ago: now.saturating_sub(rehearsed.at_seconds),
            }),
            name,
        },
    }
}

fn note_of_the_list(
    listing: &BackupListing,
    skipped: usize,
    unread: usize,
    wanted: Option<&Wanted>,
) -> String {
    let is_too_old =
        wanted.is_some_and(|wanted| is_due(listing.newest_seconds_ago, wanted.due_after_seconds));
    let mut notes = Vec::new();
    if listing.newest_seconds_ago.is_none() {
        notes.push(match wanted {
            _ if listing.backup_entries.is_empty() => {
                "no backup file or directory is in output_dir".to_owned()
            }
            Some(wanted) if listing.backup_count > 0 => {
                format!("no backup in output_dir holds {}", wanted.scope.shown())
            }
            _ => "output_dir holds files, and none of them is a dump or a base backup".to_owned(),
        });
    } else if is_too_old {
        notes.push("the newest backup is older than the stored backup policy allows".to_owned());
    }
    if skipped > 0 {
        notes.push(format!(
            "{skipped} more item(s) are in output_dir and not shown"
        ));
    }
    if unread > 0 {
        notes.push(format!(
            "{unread} item(s) could not be read, so they are missing in the list or in the sizes"
        ));
    }
    notes.join("; ")
}

pub(crate) fn list_backups(
    directory: &Path,
    cap: usize,
    wanted: Option<&Wanted>,
) -> Result<BackupListing> {
    let directory_entries =
        std::fs::read_dir(directory).map_err(|source| Error::ConfigUnreadable {
            path: directory.to_path_buf(),
            source,
        })?;
    let mut listing = BackupListing {
        directory: directory.display().to_string(),
        backup_entries: Vec::new(),
        backup_count: 0,
        uncounted_backups: 0,
        last_rehearsal: None,
        total_bytes: 0,
        newest_seconds_ago: None,
        truncated: false,
        note: String::new(),
    };
    let mut unread = 0;
    for directory_entry in directory_entries {
        let Ok(directory_entry) = directory_entry else {
            unread += 1;
            continue;
        };
        let name = directory_entry.file_name().to_string_lossy().into_owned();
        if name.starts_with('.') || name.ends_with(super::host::PARTIAL_SUFFIX) {
            continue;
        }
        let path = directory_entry.path();
        let Ok(metadata) = std::fs::symlink_metadata(&path) else {
            unread += 1;
            continue;
        };
        if metadata.file_type().is_symlink() {
            continue;
        }
        let Found {
            backup_entry,
            is_wanted,
        } = look_at(&path, name, &metadata, wanted, &mut unread);
        listing.total_bytes = listing.total_bytes.saturating_add(backup_entry.size_bytes);
        if backup_entry.is_backup {
            listing.backup_count = listing.backup_count.saturating_add(1);
            if super::backup_lifecycle::backup_epoch(&backup_entry.name).is_none() {
                listing.uncounted_backups = listing.uncounted_backups.saturating_add(1);
            }
        }
        if is_wanted {
            let age = backup_entry.taken_seconds_ago;
            listing.newest_seconds_ago = Some(
                listing
                    .newest_seconds_ago
                    .map_or(age, |newest| newest.min(age)),
            );
        }
        listing.last_rehearsal = listing
            .last_rehearsal
            .into_iter()
            .chain(backup_entry.rehearsal.clone())
            .min_by_key(|rehearsal| rehearsal.seconds_ago);
        listing.backup_entries.push(backup_entry);
    }
    listing.backup_entries.sort_by(|left, right| {
        left.taken_seconds_ago
            .cmp(&right.taken_seconds_ago)
            .then_with(|| left.name.cmp(&right.name))
    });
    let skipped = listing.backup_entries.len().saturating_sub(cap);
    listing.backup_entries.truncate(cap);
    listing.truncated = skipped > 0;
    listing.note = note_of_the_list(&listing, skipped, unread, wanted);
    Ok(listing)
}

fn toc_counts(text: &str) -> Vec<ObjectCount> {
    let mut counts: BTreeMap<String, u64> = BTreeMap::new();
    for line in text.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with(';') {
            continue;
        }
        let Some((_, rest)) = trimmed.split_once(';') else {
            continue;
        };
        let Some(kind) = rest.split_whitespace().nth(2) else {
            continue;
        };
        let counter = counts.entry(kind.to_owned()).or_insert(0);
        *counter = counter.saturating_add(1);
    }
    let mut object_counts: Vec<ObjectCount> = counts
        .into_iter()
        .map(|(object_type, count)| ObjectCount {
            object_type,
            object_count: count,
        })
        .collect();
    object_counts.sort_by(|left, right| {
        right
            .object_count
            .cmp(&left.object_count)
            .then_with(|| left.object_type.cmp(&right.object_type))
    });
    object_counts
}

fn is_physical_backup(path: &Path) -> bool {
    path.join("PG_VERSION").is_file() && path.join("base").is_dir()
}

pub(super) fn directory_stats(path: &Path, depth: u32) -> std::io::Result<(u64, u64)> {
    if depth > DIRECTORY_WALK_DEPTH {
        return Ok((0, 0));
    }
    let mut files = 0_u64;
    let mut bytes = 0_u64;
    for entry in std::fs::read_dir(path)? {
        let Ok(entry) = entry else {
            continue;
        };
        let Ok(metadata) = std::fs::symlink_metadata(entry.path()) else {
            continue;
        };
        if metadata.file_type().is_symlink() {
            continue;
        }
        if metadata.is_dir() {
            if let Ok((child_files, child_bytes)) = directory_stats(&entry.path(), depth + 1) {
                files = files.saturating_add(child_files);
                bytes = bytes.saturating_add(child_bytes);
            }
        } else {
            files = files.saturating_add(1);
            bytes = bytes.saturating_add(metadata.len());
        }
    }
    Ok((files, bytes))
}

fn physical_backup(path: &Path) -> BackupCheck {
    let stats = directory_stats(path, 0);
    let readable = stats.is_ok();
    let (file_count, size_bytes) = stats.unwrap_or((0, 0));
    BackupCheck {
        file: path.display().to_string(),
        kind: "physical".to_owned(),
        readable,
        timed_out: false,
        object_count: 0,
        object_counts: Vec::new(),
        file_count,
        size_bytes,
        detail: if !readable {
            "the base backup directory could not be read".to_owned()
        } else if is_physical_backup(path) {
            "a physical base backup; this check counts its files and does not replay it, and pg_recovery starts from it".to_owned()
        } else {
            "a physical base backup in the tar format; this check counts its files and does not unpack or replay it, and pg_recovery starts from it".to_owned()
        },
        stderr_tail: Vec::new(),
    }
}

pub fn backup_list(call: Call, _args: super::health::NoArgs) -> BoxFuture<'static, Outcome> {
    Box::pin(async move {
        let directory = super::host::output_dir(&call).await?;
        let others = super::backup_place::note_of_others(call.settings(), &directory);
        let wanted = super::backup_lifecycle::read_policy(
            &call.settings().paths.data_dir,
            &call.context.notices,
        )?
        .map(|policy| policy.wanted(call.settings(), call.engine().known_identity()));
        let listing =
            super::off_the_runtime(move || list_backups(&directory, LIST_CAP, wanted.as_ref()))
                .await??;
        let text = listing.render();
        let mut output = ToolOutput::structured(&listing, text)?;
        output.remarks.extend(others.map(super::Remark::new));
        Ok(output.into())
    })
}

pub fn backup_check(call: Call, args: CheckArgs) -> BoxFuture<'static, Outcome> {
    Box::pin(async move {
        let name = super::host::output_name("file", &args.file)?;
        let path = super::backup_place::input_of_the_call(&call, "file", &name).await?;
        let metadata =
            std::fs::symlink_metadata(&path).map_err(|source| Error::ConfigUnreadable {
                path: path.clone(),
                source,
            })?;
        let payload = if metadata.is_dir() {
            if holds_a_cluster(&path) {
                physical_backup(&path)
            } else {
                let (file_count, size_bytes) = directory_stats(&path, 0).unwrap_or((0, 0));
                check_archive(&call, &path, size_bytes, file_count).await?
            }
        } else {
            match check_without_a_program(&path, metadata.len()) {
                Some(checked) => checked,
                None => check_archive(&call, &path, metadata.len(), 1).await?,
            }
        };
        let text = payload.render();
        Ok(ToolOutput::structured(&payload, text)?.into())
    })
}

fn check_without_a_program(path: &Path, size_bytes: u64) -> Option<BackupCheck> {
    const CUT_OFF: &str = "has no end mark of the program that wrote it, so it was cut off or edited; take a new one before you rely on it";
    let (kind, readable, detail) = match form_of_the_file(path)? {
        FileForm::Archive => return None,
        FileForm::PlainDump => {
            let is_whole = has_end_mark(path, size_bytes, PLAIN_DUMP_END);
            let detail = if is_whole {
                "a plain SQL dump that was written to its end; it is no archive, so nothing is listed, and pg_restore with new_database brings it back".to_owned()
            } else {
                format!("this plain SQL dump {CUT_OFF}")
            };
            ("plain", is_whole, detail)
        }
        FileForm::ClusterDump => {
            let is_whole = has_end_mark(path, size_bytes, CLUSTER_DUMP_END);
            let detail = if is_whole {
                "a dump of the roles and tablespaces, written to its end; it is SQL and no archive, so pg_restore cannot load it. A superuser of the new server loads it with `psql -f FILE`, where an error that a role already exists is normal".to_owned()
            } else {
                format!("this dump of the roles and tablespaces {CUT_OFF}")
            };
            ("roles", is_whole, detail)
        }
        FileForm::Packed(program) => (
            "compressed",
            false,
            format!(
                "the file is compressed with {program}, and nothing here says that it is damaged; unpack it on the machine of OwnPG with `{program} -dc FILE > NEW_FILE`, then check NEW_FILE"
            ),
        ),
    };
    Some(BackupCheck {
        file: path.display().to_string(),
        kind: kind.to_owned(),
        readable,
        timed_out: false,
        object_count: 0,
        object_counts: Vec::new(),
        file_count: 1,
        size_bytes,
        detail,
        stderr_tail: Vec::new(),
    })
}

const DAMAGE_SIGNS: [&str; 11] = [
    "does not appear to be a valid",
    "did not find magic string",
    "input file is too short",
    "end of file",
    "unrecognized file format",
    "corrupt",
    "could not uncompress",
    "could not decompress",
    "could not find header for file",
    "unexpected data offset flag",
    "invalid compression code",
];

fn reason_it_is_not_listed(stderr: &str) -> String {
    if stderr.contains("unsupported version (") {
        return "a newer pg_dump wrote this archive than the pg_restore that OwnPG found, and nothing says that the file is damaged. Install the client programs of the newer version and name their folder in `pg_bindir`; pg_doctor lists the programs with their versions".to_owned();
    }
    if DAMAGE_SIGNS.iter().any(|sign| stderr.contains(sign)) {
        return "pg_restore says that this is no whole archive, so nothing can be restored from it; stderr_tail holds its message. Take a new backup".to_owned();
    }
    "pg_restore could not list this file, and its message in stderr_tail does not say that the file is damaged. Solve what the message names, then check again".to_owned()
}

async fn check_archive(
    call: &Call,
    path: &Path,
    size_bytes: u64,
    file_count: u64,
) -> Result<BackupCheck> {
    let program = super::host::program_in(call.settings(), None, "pg_restore")?;
    let captured = super::host::capture_offline(
        &program,
        &[
            "--list".to_owned(),
            "--".to_owned(),
            path.display().to_string(),
        ],
        None,
        Some(&call.cancel),
        CHECK_TIMEOUT,
    )
    .await?;
    let is_readable = captured.exit_code == Some(0) && !captured.timed_out;
    let object_counts = if is_readable && captured.stdout.len() >= SHORT_LIST_BYTES {
        toc_counts(&super::host::archive_listing(call, path).await?)
    } else {
        toc_counts(&captured.stdout)
    };
    let object_count = object_counts.iter().fold(0_u64, |sum, counted_object| {
        sum.saturating_add(counted_object.object_count)
    });
    let detail = if captured.timed_out {
        "pg_restore --list did not answer in time; the archive may be on a slow or stalled filesystem"
            .to_owned()
    } else if is_readable {
        format!("pg_restore read the archive and listed {object_count} object(s)")
    } else {
        reason_it_is_not_listed(&captured.stderr)
    };
    Ok(BackupCheck {
        file: path.display().to_string(),
        kind: "archive".to_owned(),
        readable: is_readable,
        timed_out: captured.timed_out,
        object_count,
        object_counts,
        file_count,
        size_bytes,
        detail,
        stderr_tail: tail_lines(&captured.stderr, STDERR_TAIL),
    })
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct CheckArgs {
    #[schemars(
        description = "File or directory name inside output_dir, as pg_dump or pg_basebackup wrote it."
    )]
    pub file: String,
}

pub fn routes() -> Result<Vec<Route>> {
    Ok(vec![
        route::<super::health::NoArgs, BackupListing, _>(
            &tool_specs::PG_BACKUP_LIST,
            LIST_DESCRIPTION,
            backup_list,
        )?,
        route::<CheckArgs, BackupCheck, _>(
            &tool_specs::PG_BACKUP_CHECK,
            CHECK_DESCRIPTION,
            backup_check,
        )?,
    ])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_kind_of_backup_file_says_whether_it_is_whole_and_what_to_do_with_it() {
        let folder = tempfile::tempdir().unwrap();
        let check = |bytes: &[u8]| {
            let path = folder.path().join("file");
            std::fs::write(&path, bytes).unwrap();
            check_without_a_program(&path, u64::try_from(bytes.len()).unwrap())
        };
        for (start, form) in FILE_STARTS.iter().chain(&SQL_STARTS) {
            let whole = |end: &[u8]| check(&[*start, b"SELECT 1;\n", end].concat());
            let expected: Vec<(Option<BackupCheck>, bool, &str)> = match form {
                FileForm::Archive => {
                    assert!(whole(b"").is_none(), "pg_restore reads this one");
                    continue;
                }
                FileForm::PlainDump => vec![
                    (whole(PLAIN_DUMP_END), true, "pg_restore with new_database"),
                    (whole(b""), false, "take a new one"),
                ],
                FileForm::ClusterDump => vec![
                    (whole(CLUSTER_DUMP_END), true, "`psql -f FILE`"),
                    (whole(b""), false, "take a new one"),
                ],
                FileForm::Packed(program) => {
                    let unpacked = whole(b"").unwrap();
                    assert!(unpacked.detail.contains(&format!("`{program} -dc FILE")));
                    vec![(
                        Some(unpacked),
                        false,
                        "nothing here says that it is damaged",
                    )]
                }
            };
            for (checked, is_readable, step) in expected {
                let checked = checked.unwrap();
                assert_eq!(checked.readable, is_readable, "{form:?}: {checked:?}");
                assert!(checked.detail.contains(step), "{form:?}: {checked:?}");
            }
        }
        assert!(
            check(b"anything else").is_none(),
            "pg_restore names the reason"
        );
    }

    fn wanted_after(due_after_seconds: u64) -> Wanted {
        Wanted {
            scope: Scope {
                server: "local_5432".to_owned(),
                system_identifier: Some("7581234567890123456".to_owned()),
                database: "app".to_owned(),
                schema: None,
            },
            takes_foreign_files: true,
            due_after_seconds,
        }
    }

    #[test]
    fn only_a_backup_of_what_the_policy_wants_counts_as_the_newest() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("some.dump");
        std::fs::write(&path, b"PGDMP").unwrap();
        let wanted = wanted_after(3_600);
        let newest = || {
            list_backups(directory.path(), LIST_CAP, Some(&wanted))
                .unwrap()
                .newest_seconds_ago
        };
        assert!(newest().is_some(), "a file of another program counts");
        let own_folder = Wanted {
            takes_foreign_files: false,
            ..wanted.clone()
        };
        let listing = list_backups(directory.path(), LIST_CAP, Some(&own_folder)).unwrap();
        assert_eq!(
            listing.newest_seconds_ago, None,
            "in its own folder OwnPG knows what each backup holds"
        );
        let mut contents = backup_contents::Contents {
            scope: wanted.scope.clone(),
            table_count: Some(3),
            has_missed_tables: false,
            is_part: false,
        };
        backup_contents::write(&path, &contents).unwrap();
        assert!(newest().is_some());
        contents.table_count = Some(0);
        backup_contents::write(&path, &contents).unwrap();
        assert!(
            newest().is_some(),
            "a database without a table is saved too"
        );
        contents.has_missed_tables = true;
        backup_contents::write(&path, &contents).unwrap();
        assert_eq!(newest(), None);
        contents.has_missed_tables = false;
        contents.table_count = Some(3);
        for other in [None, Some("7589999999999999999".to_owned())] {
            contents.scope.system_identifier = other;
            backup_contents::write(&path, &contents).unwrap();
            assert_eq!(newest(), None, "a backup of another server");
        }
        contents
            .scope
            .system_identifier
            .clone_from(&wanted.scope.system_identifier);
        contents.scope.schema = Some("app".to_owned());
        backup_contents::write(&path, &contents).unwrap();
        let listing = list_backups(directory.path(), LIST_CAP, Some(&wanted)).unwrap();
        assert_eq!(listing.newest_seconds_ago, None);
        assert!(listing.note.contains("the whole database `app`"));
        assert!(
            listing
                .render()
                .contains("the schema `app` of `app`, 3 table(s)")
        );
    }

    #[test]
    fn a_backup_is_due_without_one_and_from_the_limit_on() {
        for (newest, expected) in [
            (None, true),
            (Some(0), false),
            (Some(3_599), false),
            (Some(3_600), true),
            (Some(90_000), true),
        ] {
            assert_eq!(is_due(newest, 3_600), expected, "{newest:?}");
        }
    }

    #[test]
    fn a_copied_backup_keeps_the_age_that_its_name_or_its_label_gives() {
        let directory = tempfile::tempdir().unwrap();
        let place = |name: &str| directory.path().join(name);
        let own = "ownpg-backup-1700000000000000000.dump";
        std::fs::write(place(own), b"PGDMP").unwrap();
        std::fs::write(place("other.dump"), b"PGDMP").unwrap();
        for (name, zone) in [
            ("base_utc", "UTC"),
            ("base_dhaka", "+06"),
            ("base_cet", "CET"),
        ] {
            std::fs::create_dir_all(place(name).join("base")).unwrap();
            std::fs::write(place(name).join("PG_VERSION"), b"18").unwrap();
            std::fs::write(
                place(name).join("backup_label"),
                format!("CHECKPOINT LOCATION: 0/28\nSTART TIME: 2023-11-14 22:13:20 {zone}\n"),
            )
            .unwrap();
        }
        let listing = list_backups(directory.path(), LIST_CAP, None).unwrap();
        let taken = |name: &str| {
            listing
                .backup_entries
                .iter()
                .find(|backup_entry| backup_entry.name == name)
                .unwrap()
                .taken_seconds_ago
        };
        assert!(taken("other.dump") < 60);
        for (name, at) in [
            (own, 1_700_000_000),
            ("base_utc", 1_700_000_000),
            ("base_dhaka", 1_700_000_000 - 6 * 3_600),
            ("base_cet", 1_700_000_000),
        ] {
            let since = crate::tools::run_once::unix_seconds() - at;
            assert!(taken(name).abs_diff(since) < 60, "{name}: {}", taken(name));
        }
        assert_eq!(listing.backup_entries[0].name, "other.dump");
        assert_eq!((listing.backup_count, listing.uncounted_backups), (5, 4));
    }

    #[test]
    fn a_file_without_an_archive_is_told_as_what_it_is() {
        let directory = tempfile::tempdir().unwrap();
        let checked = |bytes: &[u8]| {
            let path = directory.path().join("file");
            std::fs::write(&path, bytes).unwrap();
            check_without_a_program(&path, bytes.len() as u64)
        };
        assert_eq!(checked(b"PGDMP and more"), None);
        assert_eq!(checked(b"anything else"), None);
        let roles = checked(
            b"--\n-- PostgreSQL database cluster dump\n--\n\nCREATE ROLE a;\n\n--\n-- PostgreSQL database cluster dump complete\n--\n\n",
        )
        .unwrap();
        assert!(
            roles.readable && roles.detail.contains("psql -f FILE"),
            "{roles:?}"
        );
        assert!(!roles.detail.contains("new_database"), "{roles:?}");
        let plain = checked(
            b"--\n-- PostgreSQL database dump\n--\n\n--\n-- PostgreSQL database dump complete\n--\n\n",
        )
        .unwrap();
        assert!(
            plain.readable && plain.detail.contains("new_database"),
            "{plain:?}"
        );
        let cut = checked(b"--\n-- PostgreSQL database dump\n--\n\nCREATE TABLE").unwrap();
        assert!(!cut.readable && cut.detail.contains("cut off"), "{cut:?}");
        for (bytes, program) in [
            (&[0x1f, 0x8b, 8, 0][..], "gzip"),
            (&[0x04, 0x22, 0x4d, 0x18][..], "lz4"),
            (&[0x28, 0xb5, 0x2f, 0xfd][..], "zstd"),
        ] {
            let packed = checked(bytes).unwrap();
            assert!(!packed.readable, "{packed:?}");
            assert!(
                packed.detail.contains(&format!("`{program} -dc")),
                "{packed:?}"
            );
        }
    }

    #[test]
    fn only_a_message_about_damage_calls_an_archive_damaged() {
        let newer =
            reason_it_is_not_listed("pg_restore: error: unsupported version (1.17) in file header");
        assert!(
            newer.contains("pg_bindir") && newer.contains("nothing says"),
            "{newer}"
        );
        for damaged in [
            "pg_restore: error: could not read from input file: end of file",
            "pg_restore: error: input file does not appear to be a valid archive",
        ] {
            assert!(reason_it_is_not_listed(damaged).contains("Take a new backup"));
        }
        for other in [
            "pg_restore: error: could not open input file \"a\": Permission denied",
            "",
        ] {
            assert!(!reason_it_is_not_listed(other).contains("Take a new backup"));
        }
    }

    #[test]
    fn a_tar_base_backup_is_a_physical_backup() {
        let directory = tempfile::tempdir().unwrap();
        std::fs::write(directory.path().join("base.tar.gz"), b"xyz").unwrap();
        std::fs::write(directory.path().join("backup_manifest"), b"{}").unwrap();
        assert!(holds_a_cluster(directory.path()));
        let check = physical_backup(directory.path());
        assert!(
            check.readable && check.detail.contains("tar format"),
            "{check:?}"
        );
        assert_eq!((check.file_count, check.size_bytes), (2, 5));
    }

    #[test]
    fn a_long_listing_still_finds_the_newest_backup() {
        let directory = tempfile::tempdir().unwrap();
        for index in 0..6 {
            let path = directory.path().join(format!("{index}.dump"));
            std::fs::write(&path, b"PGDMP").unwrap();
            let days_old = if index == 3 { 0 } else { 30 + index };
            std::fs::File::options()
                .append(true)
                .open(&path)
                .unwrap()
                .set_modified(
                    std::time::SystemTime::now() - Duration::from_secs(days_old * 24 * 60 * 60),
                )
                .unwrap();
        }
        let listing = list_backups(directory.path(), 1, None).unwrap();
        assert_eq!(listing.backup_entries.len(), 1);
        assert_eq!(listing.backup_entries[0].name, "3.dump");
        assert_eq!(listing.backup_count, 6);
        assert!(listing.newest_seconds_ago.unwrap() < 60);
        assert_eq!(listing.total_bytes, 30);
        assert!(listing.truncated);
    }

    #[test]
    fn a_physical_backup_counts_every_nested_file() {
        let directory = tempfile::tempdir().unwrap();
        std::fs::write(directory.path().join("PG_VERSION"), b"18").unwrap();
        std::fs::create_dir(directory.path().join("base")).unwrap();
        std::fs::create_dir(directory.path().join("base/1")).unwrap();
        std::fs::write(directory.path().join("base/1/1"), b"").unwrap();
        std::fs::write(directory.path().join("base/1/2"), b"xy").unwrap();
        let check = physical_backup(directory.path());
        assert!(check.readable);
        assert_eq!(check.file_count, 3);
        assert_eq!(check.size_bytes, 4);
    }

    #[test]
    fn a_listing_sorts_newest_first_and_reports_the_total() {
        let directory = tempfile::tempdir().unwrap();
        std::fs::write(directory.path().join("older.dump"), b"abc").unwrap();
        std::fs::write(directory.path().join("newer.dump"), b"abcdef").unwrap();
        std::fs::write(directory.path().join(".hidden"), b"x").unwrap();
        std::fs::write(directory.path().join("half.dump.ownpg-partial"), b"x").unwrap();
        std::fs::create_dir(directory.path().join("basebackup")).unwrap();
        std::fs::write(directory.path().join("basebackup/PG_VERSION"), b"18").unwrap();
        let listing =
            list_backups(directory.path(), LIST_CAP, Some(&wanted_after(604_800))).unwrap();
        assert_eq!(listing.backup_entries.len(), 3);
        assert_eq!(listing.total_bytes, 9 + 2);
        assert!(
            listing
                .backup_entries
                .iter()
                .all(|candidate| !candidate.name.starts_with('.'))
        );
        assert!(
            listing
                .backup_entries
                .iter()
                .any(|backup_entry| backup_entry.kind == "directory")
        );
        let text = listing.render();
        assert!(text.contains("older.dump"));
        assert!(text.contains("directory"));
    }

    #[test]
    fn a_reminder_needs_a_stored_policy() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("old.dump");
        std::fs::write(&path, b"PGDMP").unwrap();
        std::fs::File::options()
            .append(true)
            .open(&path)
            .unwrap()
            .set_modified(std::time::SystemTime::now() - Duration::from_secs(60 * 24 * 60 * 60))
            .unwrap();
        let without = list_backups(directory.path(), LIST_CAP, None).unwrap();
        assert_eq!(without.note, "");
        let with = list_backups(directory.path(), LIST_CAP, Some(&wanted_after(3_600))).unwrap();
        assert!(with.note.contains("stored backup policy"), "{}", with.note);
    }

    #[test]
    fn only_a_backup_counts_as_the_newest_backup() {
        let directory = tempfile::tempdir().unwrap();
        let place = |name: &str| directory.path().join(name);
        std::fs::write(place("notes.txt"), b"x").unwrap();
        std::fs::write(
            place("roles.sql"),
            b"--\n-- PostgreSQL database cluster dump\n--\n",
        )
        .unwrap();
        std::fs::create_dir(place("upgrade-to-19-1")).unwrap();
        let listing = list_backups(directory.path(), LIST_CAP, Some(&wanted_after(3_600))).unwrap();
        assert_eq!(listing.newest_seconds_ago, None);
        assert!(listing.note.contains("none of them"), "{}", listing.note);
        std::fs::create_dir(place("folder")).unwrap();
        std::fs::write(place("folder/toc.dat"), b"x").unwrap();
        std::fs::write(place("plain.sql"), b"--\n-- PostgreSQL database dump\n--\n").unwrap();
        let listing = list_backups(directory.path(), LIST_CAP, None).unwrap();
        let mut backups: Vec<&str> = listing
            .backup_entries
            .iter()
            .filter(|backup_entry| backup_entry.is_backup)
            .map(|backup_entry| backup_entry.name.as_str())
            .collect();
        backups.sort_unstable();
        assert_eq!(backups, ["folder", "plain.sql"]);
        assert!(listing.newest_seconds_ago.is_some());
    }

    #[test]
    fn an_empty_directory_is_named_as_empty() {
        let directory = tempfile::tempdir().unwrap();
        let listing =
            list_backups(directory.path(), LIST_CAP, Some(&wanted_after(604_800))).unwrap();
        assert!(listing.backup_entries.is_empty());
        assert!(listing.note.contains("no backup file"));
        assert!(listing.newest_seconds_ago.is_none());
    }

    #[test]
    fn the_toc_parser_counts_objects_by_type_and_skips_comments() {
        let text = "\n; archive created at 2026-12-13\n;     dbname: app\n;\n123; 1259 16385 TABLE public users app\n124; 1259 16386 TABLE public orders app\n125; 1259 16387 INDEX public users_pkey app\n126; 0 0 ACL - ACL public app\n";
        let counts = toc_counts(text);
        assert_eq!(counts.len(), 3);
        assert_eq!(
            counts
                .iter()
                .find(|counted_object| counted_object.object_type == "TABLE")
                .map(|counted_object| counted_object.object_count),
            Some(2)
        );
        assert_eq!(
            counts
                .iter()
                .find(|counted_object| counted_object.object_type == "INDEX")
                .map(|counted_object| counted_object.object_count),
            Some(1)
        );
        assert_eq!(
            counts
                .iter()
                .find(|counted_object| counted_object.object_type == "ACL")
                .map(|counted_object| counted_object.object_count),
            Some(1)
        );
    }

    #[test]
    fn the_stderr_tail_keeps_only_the_last_lines() {
        let text = "one\ntwo\nthree\nfour\n";
        assert_eq!(
            tail_lines(text, 2),
            vec!["three".to_owned(), "four".to_owned()]
        );
        assert!(tail_lines("", 3).is_empty());
    }

    #[test]
    fn a_check_renders_the_file_and_its_objects() {
        let check = BackupCheck {
            file: "/backups/app.dump".to_owned(),
            kind: "archive".to_owned(),
            readable: true,
            timed_out: false,
            object_count: 3,
            object_counts: vec![ObjectCount {
                object_type: "TABLE".to_owned(),
                object_count: 3,
            }],
            file_count: 1,
            size_bytes: 42,
            detail: "pg_restore read the archive".to_owned(),
            stderr_tail: Vec::new(),
        };
        let text = check.render();
        assert!(text.contains("/backups/app.dump"));
        assert!(text.contains("TABLE  3"));
    }

    #[test]
    fn a_physical_backup_needs_pg_version_and_a_base_directory() {
        let directory = tempfile::tempdir().unwrap();
        assert!(!is_physical_backup(directory.path()));
        std::fs::write(directory.path().join("PG_VERSION"), b"18").unwrap();
        assert!(!is_physical_backup(directory.path()));
        std::fs::create_dir(directory.path().join("base")).unwrap();
        assert!(is_physical_backup(directory.path()));
    }
}
