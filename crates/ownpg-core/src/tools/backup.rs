use std::collections::BTreeMap;
use std::path::Path;
use std::time::Duration;

use futures_util::future::BoxFuture;
use schemars::JsonSchema;
use serde::Serialize;

use super::{Call, DIRECTORY_WALK_DEPTH, Outcome, Route, ToolOutput, route, tail_lines};
use crate::error::{Error, Result};
use crate::render::append_indented_lines;
use crate::shape::UNTRUSTED_NOTICE;
use crate::tool_specs;

const LIST_DESCRIPTION: &str = "List the backups in the configured output_dir with their kind, size, and age, newest first, and say when the newest one is older than a week. It reads the directory only and changes nothing. Use it before a release, after a failed backup job, or when you need to know whether a restorable copy exists and how old it is.";

const CHECK_DESCRIPTION: &str = "Check that a backup file or directory inside output_dir is a readable archive and report what it holds: the object count by type for a pg_restore archive, the file count and size for a directory-format archive or a physical base backup. It reads the archive with pg_restore --list and changes nothing. A plain SQL dump cannot be listed and is reported as unreadable by this check; restore it with psql instead. This proves the archive is readable, not that a restore succeeds.";

const LIST_CAP: usize = 200;
const CHECK_TIMEOUT: Duration = Duration::from_secs(120);
const OLD_AFTER_SECONDS: u64 = 7 * 24 * 60 * 60;
const STDERR_TAIL: usize = 12;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, JsonSchema)]
pub struct BackupEntry {
    pub name: String,
    pub kind: String,
    pub size_bytes: u64,
    pub modified_seconds_ago: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, JsonSchema)]
pub struct BackupListing {
    pub directory: String,
    pub backup_entries: Vec<BackupEntry>,
    pub total_bytes: u64,
    pub newest_seconds_ago: Option<u64>,
    pub truncated: bool,
    pub note: String,
}

impl BackupListing {
    fn render(&self) -> String {
        let mut text = format!(
            "{UNTRUSTED_NOTICE}\n{}\n{} backup item(s), {} bytes\n",
            self.directory,
            self.backup_entries.len(),
            self.total_bytes
        );
        for backup_entry in &self.backup_entries {
            text.push_str(&format!(
                "{}  {}  {} bytes  {} s ago\n",
                backup_entry.kind,
                backup_entry.name,
                backup_entry.size_bytes,
                backup_entry.modified_seconds_ago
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

fn recursive_size(path: &Path, depth: u32) -> u64 {
    if depth > DIRECTORY_WALK_DEPTH {
        return 0;
    }
    let Ok(directory_entries) = std::fs::read_dir(path) else {
        return 0;
    };
    let mut total_bytes = 0_u64;
    for directory_entry in directory_entries.filter_map(std::result::Result::ok) {
        let Ok(metadata) = std::fs::symlink_metadata(directory_entry.path()) else {
            continue;
        };
        if metadata.file_type().is_symlink() {
            continue;
        }
        if metadata.is_dir() {
            total_bytes =
                total_bytes.saturating_add(recursive_size(&directory_entry.path(), depth + 1));
        } else {
            total_bytes = total_bytes.saturating_add(metadata.len());
        }
    }
    total_bytes
}

fn age_seconds(modified_at: Option<std::time::SystemTime>) -> u64 {
    modified_at
        .and_then(|stamp| stamp.elapsed().ok())
        .map_or(0, |age| age.as_secs())
}

pub(crate) fn list_backups(directory: &Path, cap: usize) -> Result<BackupListing> {
    let directory_entries =
        std::fs::read_dir(directory).map_err(|source| Error::ConfigUnreadable {
            path: directory.to_path_buf(),
            source,
        })?;
    let mut backup_entries = Vec::new();
    let mut total_bytes = 0_u64;
    for directory_entry in directory_entries.filter_map(std::result::Result::ok) {
        let name = directory_entry.file_name().to_string_lossy().into_owned();
        if name.starts_with('.') || name.ends_with(super::host::PARTIAL_SUFFIX) {
            continue;
        }
        let Ok(metadata) = std::fs::symlink_metadata(directory_entry.path()) else {
            continue;
        };
        if metadata.file_type().is_symlink() {
            continue;
        }
        let (kind, size) = if metadata.is_dir() {
            ("directory", recursive_size(&directory_entry.path(), 0))
        } else {
            ("file", metadata.len())
        };
        total_bytes = total_bytes.saturating_add(size);
        backup_entries.push(BackupEntry {
            name,
            kind: kind.to_owned(),
            size_bytes: size,
            modified_seconds_ago: age_seconds(metadata.modified().ok()),
        });
    }
    backup_entries.sort_by(|left, right| {
        left.modified_seconds_ago
            .cmp(&right.modified_seconds_ago)
            .then_with(|| left.name.cmp(&right.name))
    });
    let skipped = backup_entries.len().saturating_sub(cap);
    backup_entries.truncate(cap);
    let newest_seconds_ago = backup_entries
        .first()
        .map(|backup_entry| backup_entry.modified_seconds_ago);
    let note = if backup_entries.is_empty() {
        "no backup file or directory is in output_dir; run pg_dump, pg_basebackup, or your backup job first"
            .to_owned()
    } else if newest_seconds_ago.is_some_and(|age| age > OLD_AFTER_SECONDS) {
        "the newest backup is older than 7 days; take a new one before you rely on this directory"
            .to_owned()
    } else if skipped > 0 {
        format!("{skipped} more item(s) are in output_dir and not shown")
    } else {
        String::new()
    };
    Ok(BackupListing {
        directory: directory.display().to_string(),
        backup_entries,
        total_bytes,
        newest_seconds_ago,
        truncated: skipped > 0,
        note,
    })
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

fn directory_stats(path: &Path, depth: u32) -> std::io::Result<(u64, u64)> {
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
        detail: if readable {
            "a physical base backup; this check counts its files and does not replay it".to_owned()
        } else {
            "the base backup directory could not be read".to_owned()
        },
        stderr_tail: Vec::new(),
    }
}

pub fn backup_list(call: Call, _args: super::health::NoArgs) -> BoxFuture<'static, Outcome> {
    Box::pin(async move {
        let directory = super::host::output_dir(&call)?;
        let listing = list_backups(&directory, LIST_CAP)?;
        let text = listing.render();
        Ok(ToolOutput::structured(&listing, text)?.into())
    })
}

pub fn backup_check(call: Call, args: CheckArgs) -> BoxFuture<'static, Outcome> {
    Box::pin(async move {
        let directory = super::host::output_dir(&call)?;
        let name = super::host::output_name("file", &args.file)?;
        let path = super::host::existing_input(&directory, &name)?;
        let metadata =
            std::fs::symlink_metadata(&path).map_err(|source| Error::ConfigUnreadable {
                path: path.clone(),
                source,
            })?;
        let payload = if metadata.is_dir() {
            if is_physical_backup(&path) {
                physical_backup(&path)
            } else {
                let (file_count, size_bytes) = directory_stats(&path, 0).unwrap_or((0, 0));
                check_archive(&call, &path, size_bytes, file_count).await?
            }
        } else {
            check_archive(&call, &path, metadata.len(), 1).await?
        };
        let text = payload.render();
        Ok(ToolOutput::structured(&payload, text)?.into())
    })
}

async fn check_archive(
    call: &Call,
    path: &Path,
    size_bytes: u64,
    file_count: u64,
) -> Result<BackupCheck> {
    let captured = super::host::capture_program(
        call,
        "pg_restore",
        &["--list".to_owned(), path.display().to_string()],
        CHECK_TIMEOUT,
    )
    .await?;
    let is_readable = captured.exit_code == Some(0) && !captured.timed_out;
    let object_counts = toc_counts(&captured.stdout);
    let object_count = object_counts.iter().fold(0_u64, |sum, counted_object| {
        sum.saturating_add(counted_object.object_count)
    });
    let detail = if captured.timed_out {
        "pg_restore --list did not answer in time; the archive may be on a slow or stalled filesystem"
            .to_owned()
    } else if is_readable {
        format!("pg_restore read the archive and listed {object_count} object(s)")
    } else {
        "pg_restore could not read this as an archive; a plain SQL dump is restored with psql, and a truncated or corrupt archive must be replaced"
            .to_owned()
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
    fn a_long_listing_still_finds_the_newest_backup() {
        let directory = tempfile::tempdir().unwrap();
        for index in 0..6 {
            let path = directory.path().join(format!("{index}.dump"));
            std::fs::write(&path, b"x").unwrap();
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
        let listing = list_backups(directory.path(), 1).unwrap();
        assert_eq!(listing.backup_entries.len(), 1);
        assert_eq!(listing.backup_entries[0].name, "3.dump");
        assert!(listing.newest_seconds_ago.unwrap() < 60);
        assert_eq!(listing.total_bytes, 6);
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
        let listing = list_backups(directory.path(), LIST_CAP).unwrap();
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
    fn an_empty_directory_carries_the_instruction_to_take_a_backup() {
        let directory = tempfile::tempdir().unwrap();
        let listing = list_backups(directory.path(), LIST_CAP).unwrap();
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
