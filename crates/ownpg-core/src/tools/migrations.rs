use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use futures_util::future::BoxFuture;
use schemars::JsonSchema;
use serde::Serialize;

use super::{Call, Outcome, Route, ToolOutput, route};
use crate::audit::sha256_hex;
use crate::error::{Error, Result};
use crate::render::quote_identifier;
use crate::shape::UNTRUSTED_NOTICE;
use crate::tool_specs;

const STATUS_DESCRIPTION: &str = "Compare a directory of versioned SQL migration files with the applied history recorded in the schema's ownpg_migrations table. Each row names one version and its state: applied when the recorded checksum matches the file, changed when the file was edited after it ran, pending when the file exists and was never recorded, missing when the history names a version whose file is gone. The registry is created by the apply step; until then every file is pending. It reads files and history only and changes nothing. Use it before a deploy, after a failed migration, or when the live schema may have drifted from the files.";

const MAX_FILES: usize = 500;
const MAX_FILE_BYTES: u64 = 10 * 1024 * 1024;
const REGISTRY_TABLE: &str = "ownpg_migrations";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, JsonSchema)]
pub struct MigrationRow {
    pub version: String,
    pub state: String,
    pub file: Option<String>,
    pub checksum: Option<String>,
    pub recorded_checksum: Option<String>,
    pub applied_at: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, JsonSchema)]
pub struct MigrationStatus {
    pub directory: String,
    pub registry: bool,
    pub files: Vec<MigrationRow>,
    pub applied: u64,
    pub pending: u64,
    pub changed: u64,
    pub missing: u64,
    pub skipped: u64,
    pub note: String,
}

impl MigrationStatus {
    fn render(&self) -> String {
        let mut text = format!(
            "{UNTRUSTED_NOTICE}\n{}\nregistry: {}\napplied: {}  pending: {}  changed: {}  missing: {}\n",
            self.directory, self.registry, self.applied, self.pending, self.changed, self.missing
        );
        for row in &self.files {
            text.push_str(&format!("{}  {}\n", row.state, row.version));
        }
        if !self.note.is_empty() {
            text.push_str(&self.note);
            text.push('\n');
        }
        text
    }
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct MigrationStatusArgs {
    #[schemars(
        description = "Absolute path to the directory that holds the .sql migration files, named so their file names sort in apply order."
    )]
    pub directory: String,
}

fn migration_directory(text: &str) -> Result<PathBuf> {
    let path = PathBuf::from(text.trim());
    if !path.is_absolute() || !path.is_dir() {
        return Err(Error::ArgumentInvalid {
            argument: "directory".to_owned(),
            detail: "an absolute path to an existing directory of .sql files is required"
                .to_owned(),
        });
    }
    Ok(path)
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct MigrationFile {
    version: String,
    checksum: String,
}

fn sql_files(directory: &Path) -> Result<(Vec<MigrationFile>, u64, u64)> {
    let entries = std::fs::read_dir(directory).map_err(|source| Error::ConfigUnreadable {
        path: directory.to_path_buf(),
        source,
    })?;
    let mut found: Vec<MigrationFile> = Vec::new();
    let mut skipped = 0_u64;
    let mut unreadable = 0_u64;
    for entry in entries.filter_map(std::result::Result::ok) {
        let path = entry.path();
        let Ok(metadata) = std::fs::symlink_metadata(&path) else {
            continue;
        };
        if metadata.file_type().is_symlink() || !metadata.is_file() {
            continue;
        }
        let is_sql = path
            .extension()
            .and_then(|extension| extension.to_str())
            .is_some_and(|extension| extension.eq_ignore_ascii_case("sql"));
        if !is_sql {
            continue;
        }
        if metadata.len() > MAX_FILE_BYTES {
            skipped += 1;
            continue;
        }
        let Some(version) = path
            .file_stem()
            .and_then(|stem| stem.to_str())
            .map(str::to_owned)
        else {
            skipped += 1;
            continue;
        };
        match std::fs::read(&path) {
            Ok(bytes) => found.push(MigrationFile {
                version,
                checksum: sha256_hex(&bytes),
            }),
            Err(_) => unreadable += 1,
        }
    }
    found.sort_by(|left, right| left.version.cmp(&right.version));
    if found.len() > MAX_FILES {
        let extra = found.len().saturating_sub(MAX_FILES) as u64;
        found.truncate(MAX_FILES);
        skipped = skipped.saturating_add(extra);
    }
    Ok((found, skipped, unreadable))
}

fn merge(
    files: Vec<MigrationFile>,
    registry: BTreeMap<String, (String, Option<String>)>,
) -> Vec<MigrationRow> {
    let mut rows: BTreeMap<String, MigrationRow> = BTreeMap::new();
    for entry in files {
        let file = format!("{}.sql", entry.version);
        rows.insert(
            entry.version.clone(),
            MigrationRow {
                version: entry.version,
                state: "pending".to_owned(),
                file: Some(file),
                checksum: Some(entry.checksum),
                recorded_checksum: None,
                applied_at: None,
            },
        );
    }
    for (version, (recorded_checksum, applied_at)) in registry {
        if rows.contains_key(&version) {
            if let Some(row) = rows.get_mut(&version) {
                let same = row.checksum.as_deref() == Some(recorded_checksum.as_str());
                row.state = if same { "applied" } else { "changed" }.to_owned();
                row.recorded_checksum = Some(recorded_checksum);
                row.applied_at = applied_at;
            }
        } else {
            rows.insert(
                version.clone(),
                MigrationRow {
                    version,
                    state: "missing".to_owned(),
                    file: None,
                    checksum: None,
                    recorded_checksum: Some(recorded_checksum),
                    applied_at,
                },
            );
        }
    }
    rows.into_values().collect()
}

fn counted(rows: &[MigrationRow]) -> (u64, u64, u64, u64) {
    let count = |state: &str| rows.iter().filter(|row| row.state == state).count() as u64;
    (
        count("applied"),
        count("pending"),
        count("changed"),
        count("missing"),
    )
}

pub fn migration_status(call: Call, args: MigrationStatusArgs) -> BoxFuture<'static, Outcome> {
    Box::pin(async move {
        let directory = migration_directory(&args.directory)?;
        let (files, skipped, unreadable) = sql_files(&directory)?;
        let schema = call.settings().schema.value.clone();
        let qualified = format!(
            "{}.{}",
            quote_identifier(&schema),
            quote_identifier(REGISTRY_TABLE)
        );
        let probe = format!(
            "{}.{}",
            quote_identifier(&schema),
            quote_identifier(REGISTRY_TABLE)
        );
        let probe_rows = call
            .engine()
            .catalog_rows("SELECT to_regclass($1)::text", &[&probe])
            .await?;
        let registry_exists = match probe_rows.first() {
            Some(row) => super::catalog::read_column::<Option<String>>(row, 0)?.is_some(),
            None => false,
        };
        let mut registry: BTreeMap<String, (String, Option<String>)> = BTreeMap::new();
        if registry_exists {
            let sql = format!(
                "SELECT version::text, checksum::text, applied_at::text FROM {qualified} ORDER BY version"
            );
            for row in call.engine().catalog_rows(&sql, &[]).await? {
                let version = super::catalog::read_column::<String>(&row, 0)?;
                let checksum = super::catalog::read_column::<String>(&row, 1)?;
                let applied_at = super::catalog::read_column::<Option<String>>(&row, 2)?;
                registry.insert(version, (checksum, applied_at));
            }
        }
        let rows = merge(files, registry);
        let (applied, pending, changed, missing) = counted(&rows);
        let mut notes = Vec::new();
        if !registry_exists {
            notes.push(format!(
                "no {REGISTRY_TABLE} table exists in the {schema} schema yet, so every file is pending until the apply step creates it"
            ));
        }
        if skipped > 0 {
            notes.push(format!(
                "{skipped} .sql file(s) were left out (too large, too many, or unreadable metadata)"
            ));
        }
        if unreadable > 0 {
            notes.push(format!("{unreadable} .sql file(s) could not be read"));
        }
        let status = MigrationStatus {
            directory: directory.display().to_string(),
            registry: registry_exists,
            files: rows,
            applied,
            pending,
            changed,
            missing,
            skipped,
            note: notes.join("; "),
        };
        let text = status.render();
        Ok(ToolOutput::structured(&status, text)?.into())
    })
}

pub fn routes() -> Result<Vec<Route>> {
    Ok(vec![route::<MigrationStatusArgs, MigrationStatus, _>(
        &tool_specs::PG_MIGRATION_STATUS,
        STATUS_DESCRIPTION,
        migration_status,
    )?])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_merge_names_every_state() {
        let files = vec![
            MigrationFile {
                version: "0001_init".to_owned(),
                checksum: "aaaa".to_owned(),
            },
            MigrationFile {
                version: "0002_add".to_owned(),
                checksum: "bbbb".to_owned(),
            },
            MigrationFile {
                version: "0003_edit".to_owned(),
                checksum: "cccc".to_owned(),
            },
        ];
        let registry = BTreeMap::from([
            (
                "0001_init".to_owned(),
                ("aaaa".to_owned(), Some("2026-12-01".to_owned())),
            ),
            (
                "0003_edit".to_owned(),
                ("dddd".to_owned(), Some("2026-12-02".to_owned())),
            ),
            (
                "0000_gone".to_owned(),
                ("eeee".to_owned(), Some("2026-11-30".to_owned())),
            ),
        ]);
        let rows = merge(files, registry);
        let state = |version: &str| {
            rows.iter()
                .find(|row| row.version == version)
                .map(|row| row.state.as_str())
        };
        assert_eq!(state("0000_gone"), Some("missing"));
        assert_eq!(state("0001_init"), Some("applied"));
        assert_eq!(state("0002_add"), Some("pending"));
        assert_eq!(state("0003_edit"), Some("changed"));
        assert_eq!(counted(&rows), (1, 1, 1, 1));
    }

    #[test]
    fn the_directory_lists_only_top_level_sql_files_in_name_order() {
        let directory = tempfile::tempdir().unwrap();
        std::fs::write(directory.path().join("0002_second.sql"), b"SELECT 2;").unwrap();
        std::fs::write(directory.path().join("0001_first.SQL"), b"SELECT 1;").unwrap();
        std::fs::write(directory.path().join("notes.txt"), b"n").unwrap();
        std::fs::create_dir(directory.path().join("nested")).unwrap();
        std::fs::write(directory.path().join("nested/0003_third.sql"), b"SELECT 3;").unwrap();
        let (files, skipped, unreadable) = sql_files(directory.path()).unwrap();
        assert_eq!(skipped, 0);
        assert_eq!(unreadable, 0);
        assert_eq!(files.len(), 2);
        assert_eq!(
            files.first().map(|item| item.version.as_str()),
            Some("0001_first")
        );
        assert!(files.iter().all(|item| item.checksum.len() == 64));
    }

    #[test]
    fn a_relative_or_missing_directory_is_refused() {
        assert!(migration_directory("relative/path").is_err());
        assert!(migration_directory("/definitely/not/here/ownpg").is_err());
    }

    #[test]
    fn the_status_renders_the_counts_and_each_version() {
        let status = MigrationStatus {
            directory: "/migrations".to_owned(),
            registry: true,
            files: vec![MigrationRow {
                version: "0001_init".to_owned(),
                state: "applied".to_owned(),
                file: Some("0001_init.sql".to_owned()),
                checksum: Some("aaaa".to_owned()),
                recorded_checksum: Some("aaaa".to_owned()),
                applied_at: Some("2026-12-01".to_owned()),
            }],
            applied: 1,
            pending: 0,
            changed: 0,
            missing: 0,
            skipped: 0,
            note: String::new(),
        };
        let text = status.render();
        assert!(text.contains("applied: 1"));
        assert!(text.contains("applied  0001_init"));
    }
}
