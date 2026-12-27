use std::collections::BTreeSet;
use std::io::BufRead as _;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use super::{Call, SCHEMA_ARGUMENT, write_private_json};
use crate::config::Settings;
use crate::error::Result;

const NAME_END: &str = ".contents.json";

pub(crate) const BACKUP_PREFIX: &str = "ownpg-backup-";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Scope {
    pub(crate) server: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) system_identifier: Option<String>,
    pub(crate) database: String,
    pub(crate) schema: Option<String>,
}

impl Scope {
    pub(crate) fn of(
        settings: &Settings,
        system_identifier: Option<String>,
        schema: Option<&str>,
    ) -> Self {
        let reach = settings.reach();
        Self {
            server: settings.server_label(),
            system_identifier,
            database: settings.database.value.clone(),
            schema: if reach.is_limit {
                Some(reach.schema.to_owned())
            } else {
                schema.map(str::to_owned)
            },
        }
    }

    pub(crate) fn of_call(call: &Call, otherwise: Option<&str>) -> Self {
        Self::of(
            call.settings(),
            call.engine().known_identity(),
            named_schema(call).or(otherwise),
        )
    }

    pub(crate) async fn forget_a_server_that_changed(&mut self, call: &Call) {
        if self.system_identifier != call.engine().server_identity().await {
            self.system_identifier = None;
        }
    }

    pub(crate) fn may_be_of(&self, identity: Option<&str>) -> bool {
        match (self.system_identifier.as_deref(), identity) {
            (Some(own), Some(found)) => own == found,
            _ => true,
        }
    }

    fn covers(&self, other: &Self) -> bool {
        self.server == other.server
            && self.system_identifier == other.system_identifier
            && self.database == other.database
            && (self.schema.is_none() || self.schema == other.schema)
    }

    pub(crate) fn shown(&self) -> String {
        match &self.schema {
            Some(schema) => format!("the schema `{schema}` of `{}`", self.database),
            None => format!("the whole database `{}`", self.database),
        }
    }
}

fn named_schema(call: &Call) -> Option<&str> {
    call.arguments
        .get(SCHEMA_ARGUMENT)
        .and_then(serde_json::Value::as_str)
        .map(str::trim)
        .filter(|name| !name.is_empty())
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Contents {
    #[serde(flatten)]
    pub(crate) scope: Scope,
    #[serde(rename = "base_table_count")]
    pub(crate) table_count: Option<u64>,
    #[serde(default)]
    pub(crate) has_missed_tables: bool,
    pub(crate) is_part: bool,
}

impl Contents {
    pub(crate) fn answers(&self, wanted: &Scope) -> bool {
        !self.is_part && !self.has_missed_tables && self.scope.covers(wanted)
    }

    fn replaces(&self, older: &Self) -> bool {
        !self.is_part && self.scope.system_identifier.is_some() && self.scope.covers(&older.scope)
    }

    fn is_as_full_as(&self, older: &Self) -> bool {
        match (self.table_count, older.table_count) {
            (Some(own), Some(before)) => own >= before,
            (Some(own), None) => own > 0,
            (None, Some(before)) => before == 0,
            (None, None) => true,
        }
    }

    pub(crate) fn shown(&self) -> String {
        let part = if self.is_part { "a part of " } else { "" };
        let tables = match self.table_count {
            Some(count) => format!(", {count} table(s)"),
            None => String::new(),
        };
        let server = match self.scope.system_identifier {
            Some(_) => "",
            None => ", server unknown",
        };
        format!("{part}{}{tables}{server}", self.scope.shown())
    }
}

fn description_path(backup: &Path) -> Option<PathBuf> {
    let name = backup.file_name()?.to_string_lossy();
    Some(backup.with_file_name(format!(".{name}{NAME_END}")))
}

pub(crate) fn read(backup: &Path) -> Option<Contents> {
    let bytes = std::fs::read(description_path(backup)?).ok()?;
    serde_json::from_slice(&bytes).ok()
}

pub(crate) fn write(backup: &Path, contents: &Contents) -> Result<()> {
    match description_path(backup) {
        Some(path) => write_private_json(&path, contents, "description of a backup"),
        None => Ok(()),
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Rehearsed {
    pub(crate) is_restored: bool,
    pub(crate) at_seconds: u64,
    file_changed_at_seconds: u64,
}

const REHEARSAL_KEY: &str = "rehearsal";

fn changed_at_seconds(backup: &Path) -> Option<u64> {
    std::fs::symlink_metadata(backup)
        .ok()?
        .modified()
        .ok()?
        .duration_since(std::time::UNIX_EPOCH)
        .ok()
        .map(|since| since.as_secs())
}

fn described_fields(backup: &Path) -> Option<serde_json::Map<String, serde_json::Value>> {
    let bytes = std::fs::read(description_path(backup)?).ok()?;
    serde_json::from_slice(&bytes).ok()
}

fn put_rehearsal(backup: &Path, rehearsed: &Rehearsed) -> Result<()> {
    let Some(path) = description_path(backup) else {
        return Ok(());
    };
    let mut fields = described_fields(backup).unwrap_or_default();
    fields.insert(REHEARSAL_KEY.to_owned(), serde_json::json!(rehearsed));
    write_private_json(&path, &fields, "description of a backup")
}

pub(crate) fn note_rehearsal(backup: &Path, is_restored: bool, at_seconds: u64) -> Result<()> {
    let Some(file_changed_at_seconds) = changed_at_seconds(backup) else {
        return Ok(());
    };
    put_rehearsal(
        backup,
        &Rehearsed {
            is_restored,
            at_seconds,
            file_changed_at_seconds,
        },
    )
}

pub(crate) fn rehearsal_of(backup: &Path) -> Option<Rehearsed> {
    let noted = described_fields(backup)?.remove(REHEARSAL_KEY)?;
    let rehearsed: Rehearsed = serde_json::from_value(noted).ok()?;
    (changed_at_seconds(backup) == Some(rehearsed.file_changed_at_seconds)).then_some(rehearsed)
}

pub(crate) fn describe_again(backup: &Path, contents: &Contents) -> Result<()> {
    let rehearsed = rehearsal_of(backup);
    write(backup, contents)?;
    match rehearsed {
        Some(rehearsed) => put_rehearsal(backup, &rehearsed),
        None => Ok(()),
    }
}

pub(crate) fn remove(backup: &Path) {
    if let Some(path) = description_path(backup) {
        let _ = std::fs::remove_file(path);
    }
}

pub(crate) fn forget_the_gone(directory: &Path) {
    let Ok(directory_entries) = std::fs::read_dir(directory) else {
        return;
    };
    for directory_entry in directory_entries.filter_map(std::result::Result::ok) {
        let name = directory_entry.file_name().to_string_lossy().into_owned();
        let described = name
            .strip_prefix('.')
            .and_then(|name| name.strip_suffix(NAME_END));
        if let Some(described) = described
            && std::fs::symlink_metadata(directory.join(described))
                .is_err_and(|error| error.kind() == std::io::ErrorKind::NotFound)
        {
            let _ = std::fs::remove_file(directory_entry.path());
        }
    }
}

pub(crate) fn tables_of_a_plain_dump(path: &Path) -> Option<u64> {
    let file = std::fs::File::open(path).ok()?;
    let mut lines = std::io::BufReader::new(file);
    let mut line = Vec::new();
    let mut count = 0_u64;
    loop {
        line.clear();
        if lines.read_until(b'\n', &mut line).ok()? == 0 {
            return Some(count);
        }
        if line.starts_with(b"CREATE TABLE ") || line.starts_with(b"CREATE UNLOGGED TABLE ") {
            count = count.saturating_add(1);
        }
    }
}

pub(crate) fn of_an_earlier_archive(listing: &str, server: &str) -> Option<Contents> {
    let database = listing
        .lines()
        .filter_map(|line| line.strip_prefix(';'))
        .find_map(|line| line.trim_start().strip_prefix("dbname: "))?
        .trim_end()
        .to_owned();
    let tables = super::host::listed_tables(listing);
    let schemas: BTreeSet<&str> = tables.iter().map(|(schema, _)| schema.as_str()).collect();
    let mut names = schemas.into_iter();
    let schema = match (names.next(), names.next()) {
        (Some(only), None) => Some(only.to_owned()),
        (None, _) => Some(String::new()),
        (Some(_), Some(_)) => None,
    };
    Some(Contents {
        scope: Scope {
            server: server.to_owned(),
            system_identifier: None,
            database,
            schema,
        },
        table_count: Some(tables.len() as u64),
        has_missed_tables: tables.is_empty(),
        is_part: false,
    })
}

pub(crate) fn counted_again(listing: &str, mut contents: Contents) -> Contents {
    contents.table_count = Some(super::host::listed_tables(listing).len() as u64);
    if contents.scope.schema.is_none()
        && let Some(relisted) = of_an_earlier_archive(listing, &contents.scope.server)
    {
        contents.scope.schema = relisted.scope.schema.filter(|schema| {
            !schema.is_empty() && !super::backup_lifecycle::holds_more_than(listing, schema)
        });
    }
    contents
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Kept {
    pub(crate) name: String,
    pub(crate) contents: Contents,
}

#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct Beyond {
    pub(crate) replaced: Vec<String>,
    pub(crate) fuller: Vec<String>,
}

pub(crate) fn beyond_the_kept(oldest_first: &[Kept], keep: u32) -> Beyond {
    let keep = keep as usize;
    let mut beyond = Beyond::default();
    if keep == 0 {
        return beyond;
    }
    for (position, older) in oldest_first.iter().enumerate() {
        let newer = || {
            oldest_first
                .iter()
                .skip(position.saturating_add(1))
                .filter(|newer| newer.contents.replaces(&older.contents))
        };
        if newer().count() < keep {
            continue;
        }
        let full = newer()
            .filter(|newer| newer.contents.is_as_full_as(&older.contents))
            .count();
        if full >= keep {
            beyond.replaced.push(older.name.clone());
        } else {
            beyond.fuller.push(older.name.clone());
        }
    }
    beyond
}

#[cfg(test)]
mod tests {
    use super::*;

    fn kept(name: &str, database: &str, schema: Option<&str>, table_count: Option<u64>) -> Kept {
        Kept {
            name: name.to_owned(),
            contents: Contents {
                scope: Scope {
                    server: "local_5432".to_owned(),
                    system_identifier: Some("7581234567890123456".to_owned()),
                    database: database.to_owned(),
                    schema: schema.map(str::to_owned),
                },
                table_count,
                has_missed_tables: false,
                is_part: false,
            },
        }
    }

    #[test]
    fn a_backup_is_replaced_only_by_those_that_hold_as_much_of_the_same() {
        let backups = [
            kept("shop of app", "shop", Some("app"), Some(4)),
            kept("other", "crm", None, Some(4)),
            kept("shop of public", "shop", Some("public"), Some(0)),
            kept("whole 1", "shop", None, Some(6)),
            kept("empty", "shop", Some("public"), Some(0)),
            kept("whole 2", "shop", None, Some(6)),
        ];
        assert_eq!(
            beyond_the_kept(&backups, 1),
            Beyond {
                replaced: vec![
                    "shop of app".to_owned(),
                    "shop of public".to_owned(),
                    "whole 1".to_owned(),
                    "empty".to_owned(),
                ],
                fuller: Vec::new(),
            }
        );
        assert_eq!(
            beyond_the_kept(&backups, 2).replaced,
            ["shop of app", "shop of public"]
        );
        assert_eq!(beyond_the_kept(&backups, 3).replaced, ["shop of public"]);
        assert_eq!(beyond_the_kept(&backups, 4), Beyond::default());
    }

    #[test]
    fn a_smaller_or_an_empty_backup_never_replaces_a_fuller_one() {
        for newest in [Some(0), Some(5), None] {
            let backups = [
                kept("full", "shop", None, Some(6)),
                kept("newest", "shop", None, newest),
            ];
            assert_eq!(
                beyond_the_kept(&backups, 1),
                Beyond {
                    replaced: Vec::new(),
                    fuller: vec!["full".to_owned()],
                }
            );
        }
        let mut backups = [
            kept("full", "shop", None, Some(6)),
            kept("part", "shop", None, Some(6)),
        ];
        backups[1].contents.is_part = true;
        assert_eq!(beyond_the_kept(&backups, 1), Beyond::default());
    }

    #[test]
    fn a_backup_of_another_or_an_unknown_server_is_never_replaced() {
        for other in [None, Some("7589999999999999999".to_owned())] {
            let mut backups = [
                kept("other", "shop", None, Some(1)),
                kept("own 1", "shop", None, Some(6)),
                kept("own 2", "shop", None, Some(6)),
            ];
            backups[0]
                .contents
                .scope
                .system_identifier
                .clone_from(&other);
            assert_eq!(beyond_the_kept(&backups, 1).replaced, ["own 1"]);
            for backup in &mut backups {
                backup.contents.scope.system_identifier.clone_from(&None);
            }
            assert_eq!(
                beyond_the_kept(&backups, 1),
                Beyond::default(),
                "a server that does not say who it is replaces nothing"
            );
        }
    }

    #[test]
    fn an_archive_of_an_earlier_version_is_read_from_its_list() {
        let head = ";\n; Archive created at 2026-12-01\n;     dbname: shop\n";
        let read = |rest: &str| of_an_earlier_archive(&format!("{head}{rest}"), "s").unwrap();
        let one = read(
            "1; 1259 1 TABLE app orders boss\n2; 0 1 TABLE DATA app orders boss\n3; 1259 2 TABLE app people boss\n",
        );
        assert_eq!(one.scope.schema.as_deref(), Some("app"));
        assert_eq!(
            (one.scope.database.as_str(), one.table_count),
            ("shop", Some(2))
        );
        let empty = read("7; 2615 1 SCHEMA - public boss\n");
        assert_eq!(empty.table_count, Some(0));
        assert!(!empty.answers(&one.scope));
        let whole = read("1; 1259 1 TABLE app orders boss\n2; 1259 1 TABLE crm people boss\n");
        assert_eq!(whole.scope.schema, None);
        assert!(whole.answers(&one.scope) && !one.answers(&whole.scope));
        assert_eq!(of_an_earlier_archive("1; 1259 1 TABLE a b c\n", "s"), None);
    }

    #[test]
    fn a_partition_is_one_table_and_makes_no_second_schema() {
        let archive = of_an_earlier_archive(
            "; Archive created\n;     dbname: shop\n1; 1259 1 TABLE app logs boss\n2; 1259 2 TABLE app logs_2026 boss\n3; 0 0 TABLE ATTACH app logs_2026 boss\n",
            "s",
        )
        .unwrap();
        assert_eq!(archive.scope.schema.as_deref(), Some("app"));
        assert_eq!(archive.table_count, Some(2));
    }

    #[test]
    fn a_description_of_7_0_0_is_counted_again() {
        let old = r#"{"server": "s", "database": "shop", "schema": null, "table_count": 8, "has_missed_tables": false, "is_part": false}"#;
        let contents: Contents = serde_json::from_str(old).unwrap();
        assert_eq!(contents.table_count, None);
    }

    #[test]
    fn a_rehearsal_is_kept_beside_its_backup_until_the_file_changes() {
        let folder = tempfile::tempdir().unwrap();
        let backup = folder.path().join("a.dump");
        std::fs::write(&backup, "PGDMP").unwrap();
        note_rehearsal(&backup, true, 1_790_000_000).unwrap();
        assert_eq!(read(&backup), None, "a proof alone describes nothing");
        let proof = rehearsal_of(&backup).unwrap();
        assert!(proof.is_restored);
        assert_eq!(proof.at_seconds, 1_790_000_000);
        let described = kept("a.dump", "shop", None, Some(2)).contents;
        describe_again(&backup, &described).unwrap();
        assert_eq!(read(&backup), Some(described.clone()));
        assert_eq!(rehearsal_of(&backup), Some(proof));
        std::fs::File::options()
            .append(true)
            .open(&backup)
            .unwrap()
            .set_modified(std::time::SystemTime::now() - std::time::Duration::from_secs(3_600))
            .unwrap();
        assert_eq!(rehearsal_of(&backup), None, "another file of the same name");
        write(&backup, &described).unwrap();
        assert_eq!(rehearsal_of(&backup), None);
    }

    #[test]
    fn a_description_lies_beside_its_backup_and_goes_with_it() {
        let folder = tempfile::tempdir().unwrap();
        let backup = folder.path().join("a.sql");
        std::fs::write(
            &backup,
            "CREATE TABLE app.a (\n);\nCREATE UNLOGGED TABLE app.b (\n);\nCREATE INDEX x;\n",
        )
        .unwrap();
        assert_eq!(tables_of_a_plain_dump(&backup), Some(2));
        assert_eq!(read(&backup), None);
        let described = kept("a.sql", "shop", None, Some(2)).contents;
        write(&backup, &described).unwrap();
        assert_eq!(read(&backup), Some(described));
        forget_the_gone(folder.path());
        assert!(read(&backup).is_some());
        std::fs::remove_file(&backup).unwrap();
        forget_the_gone(folder.path());
        assert_eq!(std::fs::read_dir(folder.path()).unwrap().count(), 0);
    }
}
