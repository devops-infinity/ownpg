use std::collections::BTreeMap;
use std::path::Path;
use std::time::Duration;

use futures_util::future::BoxFuture;
use schemars::JsonSchema;
use serde::Serialize;

use super::backup_contents::{self, Scope};
use super::{Call, DIRECTORY_WALK_DEPTH, Outcome, Route, ToolOutput, route, tail_lines};
use crate::error::{Error, Result};
use crate::render::append_indented_lines;
use crate::shape::UNTRUSTED_NOTICE;
use crate::tool_specs;

const LIST_DESCRIPTION: &str = "List the backups in the configured output_dir with their kind, size, age, and what OwnPG put into them, newest first, and, with a stored backup policy, say when the newest one is older than the policy allows. It reads the directory only and changes nothing. Use it to see which files pg_restore and pg_recovery can start from.";

const CHECK_DESCRIPTION: &str = "Check that a backup file or directory inside output_dir is a readable archive and report what it holds: the object count by type for a pg_restore archive, the file count and size for a directory-format archive or a physical base backup. It reads the archive with pg_restore --list and changes nothing. A plain SQL dump cannot be listed and is reported as unreadable by this check; pg_restore with new_database brings it back. This proves the archive is readable, not that a restore succeeds.";

const LIST_CAP: usize = 200;
const CHECK_TIMEOUT: Duration = Duration::from_secs(120);
const STDERR_TAIL: usize = 12;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, JsonSchema)]
pub struct BackupEntry {
    pub name: String,
    pub kind: String,
    pub is_backup: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub holds: Option<String>,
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
                "{}  {}  {} bytes  {} s ago{}\n",
                backup_entry.kind,
                backup_entry.name,
                backup_entry.size_bytes,
                backup_entry.modified_seconds_ago,
                backup_entry
                    .holds
                    .as_ref()
                    .map(|holds| format!("  {holds}"))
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

fn age_seconds(modified_at: Option<std::time::SystemTime>) -> u64 {
    modified_at
        .and_then(|stamp| stamp.elapsed().ok())
        .map_or(0, |age| age.as_secs())
}

const SQL_DUMP_START: &[u8] = b"-- PostgreSQL database dump\n";
const PEEK_BYTES: u64 = 512;

fn holds_a_cluster(path: &Path) -> bool {
    is_physical_backup(path)
        || ["base.tar", "base.tar.gz", "base.tar.lz4", "base.tar.zst"]
            .iter()
            .any(|name| path.join(name).is_file())
}

fn holds_a_backup(path: &Path, is_directory: bool) -> bool {
    use std::io::Read as _;
    if is_directory {
        return path.join("toc.dat").is_file() || holds_a_cluster(path);
    }
    let mut first_bytes = Vec::new();
    let read = std::fs::File::open(path)
        .and_then(|file| file.take(PEEK_BYTES).read_to_end(&mut first_bytes));
    read.is_ok()
        && (first_bytes.starts_with(b"PGDMP")
            || first_bytes.starts_with(b"toc.dat")
            || first_bytes.starts_with(&[0x1f, 0x8b])
            || first_bytes
                .windows(SQL_DUMP_START.len())
                .any(|window| window == SQL_DUMP_START))
}

#[derive(Debug, Clone)]
pub(crate) struct Wanted {
    pub(crate) scope: Scope,
    pub(crate) takes_foreign_files: bool,
    pub(crate) due_after_seconds: u64,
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
    let mut backup_entries = Vec::new();
    let mut total_bytes = 0_u64;
    let mut unread = 0;
    let mut newest_seconds_ago: Option<u64> = None;
    for directory_entry in directory_entries {
        let Ok(directory_entry) = directory_entry else {
            unread += 1;
            continue;
        };
        let name = directory_entry.file_name().to_string_lossy().into_owned();
        if name.starts_with('.') || name.ends_with(super::host::PARTIAL_SUFFIX) {
            continue;
        }
        let Ok(metadata) = std::fs::symlink_metadata(directory_entry.path()) else {
            unread += 1;
            continue;
        };
        if metadata.file_type().is_symlink() {
            continue;
        }
        let (kind, size) = if metadata.is_dir() {
            (
                "directory",
                recursive_size(&directory_entry.path(), 0, &mut unread),
            )
        } else {
            ("file", metadata.len())
        };
        total_bytes = total_bytes.saturating_add(size);
        let is_backup = holds_a_backup(&directory_entry.path(), metadata.is_dir());
        let contents = backup_contents::read(&directory_entry.path());
        let modified_seconds_ago = age_seconds(metadata.modified().ok());
        let is_wanted = wanted.is_none_or(|wanted| match &contents {
            Some(contents) => contents.answers(&wanted.scope),
            None if holds_a_cluster(&directory_entry.path()) => wanted.scope.may_be_of(
                super::backup_place::identity_of_a_base_backup(&directory_entry.path()).as_deref(),
            ),
            None => wanted.takes_foreign_files && !name.starts_with(backup_contents::BACKUP_PREFIX),
        });
        if is_backup && is_wanted {
            newest_seconds_ago = Some(
                newest_seconds_ago
                    .map_or(modified_seconds_ago, |age| age.min(modified_seconds_ago)),
            );
        }
        backup_entries.push(BackupEntry {
            name,
            kind: kind.to_owned(),
            is_backup,
            holds: contents.map(|contents| {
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
            }),
            size_bytes: size,
            modified_seconds_ago,
        });
    }
    backup_entries.sort_by(|left, right| {
        left.modified_seconds_ago
            .cmp(&right.modified_seconds_ago)
            .then_with(|| left.name.cmp(&right.name))
    });
    let skipped = backup_entries.len().saturating_sub(cap);
    backup_entries.truncate(cap);
    let note = if newest_seconds_ago.is_none() {
        if backup_entries.is_empty() {
            "no backup file or directory is in output_dir".to_owned()
        } else if let Some(wanted) = wanted
            && backup_entries
                .iter()
                .any(|backup_entry| backup_entry.is_backup)
        {
            format!("no backup in output_dir holds {}", wanted.scope.shown())
        } else {
            "output_dir holds files, and none of them is a dump or a base backup".to_owned()
        }
    } else if let (Some(age), Some(limit)) = (
        newest_seconds_ago,
        wanted.map(|wanted| wanted.due_after_seconds),
    ) && age > limit
    {
        "the newest backup is older than the stored backup policy allows".to_owned()
    } else if skipped > 0 {
        format!("{skipped} more item(s) are in output_dir and not shown")
    } else {
        String::new()
    };
    let note = if unread > 0 {
        let missing = format!(
            "{unread} item(s) could not be read, so they are missing in the list or in the sizes"
        );
        if note.is_empty() {
            missing
        } else {
            format!("{note}; {missing}")
        }
    } else {
        note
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
        "pg_restore could not read this as an archive; a plain SQL dump comes back with pg_restore and new_database, and a truncated or corrupt archive must be replaced"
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
