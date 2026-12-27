mod advice;
mod history;
mod new_files;

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::Duration;

use futures_util::future::BoxFuture;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use self::advice::{
    CutOff, MARK_APPLIED, MARK_UNDONE, RUN_AGAIN, Rollback, after_a_rollback, cut_off_choice,
    unfinished_text,
};
use self::history::{
    Direction, History, NewRecord, REGISTRY_TABLE, RecordState, RegistryRow, close_record,
    closing_sql, ensure_registry, history_of, lock_history, newest_finished_sql, newest_first,
    newest_version, read_registry, registry_exists, registry_table, removed_sql, standing_of,
    start_taken_back_sql, undo_started_sql,
};
use super::approvals::{
    APPROVALS_TABLE, NeededApproval, PlannedApproval, approvals_table, cannot_ask, lost_approval,
    planned_approval, verify_approval,
};
use super::change::{
    self, AddedReport, Change, ChangeOutput, Check, TypedCall, Undo, WithChange, as_values,
    next_call, push_next_calls, undo_with,
};
use super::masking;
use super::sql_file::{self, SqlFile};
use super::{AuditFacts, Call, Outcome, Remark, Reply, Route, ToolFailure, ToolOutput, route};
use crate::audit::Decision;
use crate::classify::{self, Classification, SchemaScope, StatementClass};
use crate::config::Mode;
use crate::error::{Error, Result, StatementFile};
use crate::hash::sha256_hex;
use crate::notices::{NoticeCall, SAVED_TABLES};
use crate::render::{quote_literal, verify};
use crate::shape::UNTRUSTED_NOTICE;
use crate::tool_specs;

const STATUS_DESCRIPTION: &str = "Compare a directory of versioned SQL migration files with the applied history recorded in the schema's ownpg_migrations table. Each row names one version and its state: applied when the recorded checksum matches the file, changed when the file was edited after it ran, pending when the file exists and was never recorded, missing when the history names a version whose file is gone, unfinished when a run outside a transaction started and was never recorded as finished. The registry is created by the apply step; until then every file is pending. It reads files and history only and changes nothing. Use it before a deploy, after a failed migration, or when the live schema may have drifted from the files.";

type ToolResult<T> = std::result::Result<T, ToolFailure>;

const SHOWN_VERSIONS: usize = 500;
const MAX_FILE_BYTES: u64 = 10 * 1024 * 1024;
const PLAN_SUMMARY_CHARS: usize = 200;

const TIMESTAMP_DIGITS: usize = 14;
const FIRST_NUMBER_DIGITS: usize = 4;
const UNDO_SUFFIX: &str = ".down";
const DO_SUFFIX: &str = ".up";

const PLAN_DESCRIPTION: &str = "List the migration files that are not recorded in the schema's ownpg_migrations table, in version order. For each pending file it reads the SQL, names every statement kind, shows the first non-empty line cut to 200 characters, and says whether an undo file (VERSION.down.sql) exists and whether the file runs in one transaction. The registry is created by the apply step; until then every file is pending and the text says so. It reads files and history only and changes nothing.";

const APPLY_DESCRIPTION: &str = "Apply one migration file and record it in the schema's ownpg_migrations table. dry_run returns the plan for that version without changing anything. An apply asks for confirm only when the file drops or destroys something, or holds a DO block or a CALL, whose effect nobody can see before. The file may hold every statement the access mode and the token allow: DDL, INSERT, UPDATE, DELETE, DROP, GRANT, DO, SET, and the rest. A file that pg_dump wrote works as it is, with its COPY rows; SET and set_config count until the file ends, and one BEGIN and COMMIT around the whole file is fine. Every statement is classified first, and the whole file runs inside one transaction with its registry row, rolled back on any error. A statement that cannot run in a transaction, such as CREATE INDEX CONCURRENTLY or VACUUM, goes into a file of its own; that file runs outside a transaction and is recorded as such. When it stops halfway, the answer names the invalid index it left and the calls that clear it; the version then counts as unfinished, and `unfinished` runs it again or completes its record. A version that is applied already with the same checksum runs nothing and says so. When approval_id is set, the recorded approval must be approved for this version and for the checksum the file has now, and the operator can make it a condition with require_migration_approval. The answer carries a check and the call that undoes it.";

const CREATE_DESCRIPTION: &str = "Start a new migration: write VERSION_NAME.sql into the directory, and VERSION_NAME.down.sql beside it when undo_sql is given or with_undo is true. The version continues the numbering of the files that are there: the next number, or a UTC timestamp when they use timestamps. The directory is made when it is missing, and no existing file is overwritten. The SQL is checked against the access mode and the token, and a problem is named in the answer. Nothing runs in the database; pg_migration_apply applies the file.";

const UNDO_DESCRIPTION: &str = "Undo applied migrations with their undo files (VERSION.down.sql): the last one, which `version` can name so that no other is undone, or with to_version every one that was applied after that version, newest first. Each file runs in one transaction together with the removal of its row from ownpg_migrations, so a failed step changes nothing and the steps before it stay done. An undo file is held to the same rules as a migration file. dry_run lists what would run. A run asks for confirm when an undo file drops or destroys something, which most of them do. When the operator requires an approval, undo one version per call with an approval whose subject is `undo VERSION` and whose checksum is the one of the undo file.";

const DRIFT_DESCRIPTION: &str = "Compare the live schema fingerprint with the fingerprint recorded by the most recent pg_migration_apply. The fingerprint is built from the names, types, and definitions of the tables, views, columns, indexes, and constraints, so an object that was made again in the same form is no drift. A schema with no applied migration reports drifted false and says so. It reads the catalog and files only.";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, JsonSchema)]
pub struct MigrationRow {
    pub version: String,
    pub state: String,
    pub file: Option<String>,
    pub checksum: Option<String>,
    pub recorded_checksum: Option<String>,
    pub applied_at: Option<String>,
    pub has_undo: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub is_in_transaction: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub started_at: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, JsonSchema)]
pub struct MigrationStatus {
    pub directory: String,
    pub has_registry: bool,
    pub files: Vec<MigrationRow>,
    pub applied: u64,
    pub pending: u64,
    pub changed: u64,
    pub missing: u64,
    pub unfinished: u64,
    pub skipped: u64,
    pub note: String,
    #[serde(rename = "nextCalls", skip_serializing_if = "Vec::is_empty")]
    pub next_calls: Vec<TypedCall>,
}

impl MigrationStatus {
    fn render(&self) -> String {
        let mut text = format!(
            "{UNTRUSTED_NOTICE}\n{}\nregistry: {}\napplied: {}  pending: {}  changed: {}  missing: {}  unfinished: {}\n",
            self.directory,
            self.has_registry,
            self.applied,
            self.pending,
            self.changed,
            self.missing,
            self.unfinished
        );
        for row in &self.files {
            text.push_str(&format!("{}  {}\n", row.state, row.version));
        }
        if !self.note.is_empty() {
            text.push_str(&self.note);
            text.push('\n');
        }
        push_next_calls(&mut text, &self.next_calls);
        text
    }
}

const MAX_NAMES_IN_NOTE: usize = 5;

const UNFINISHED: &str = "unfinished";

fn status_call(call: &Call, directory: &str, reason: impl Into<String>) -> Option<TypedCall> {
    next_call(
        call,
        tool_specs::PG_MIGRATION_STATUS.name,
        serde_json::json!({"directory": directory}),
        reason,
    )
}

fn unfinished_calls(
    call: &Call,
    directory: &str,
    version: &str,
    state: RecordState,
) -> [Option<TypedCall>; 2] {
    let (tool, mark, marks) = match state {
        RecordState::Undoing => (
            tool_specs::PG_MIGRATION_UNDO.name,
            MARK_UNDONE,
            "runs nothing and takes the version out of the history, when all of it is undone",
        ),
        RecordState::Applied | RecordState::Applying => (
            tool_specs::PG_MIGRATION_APPLY.name,
            MARK_APPLIED,
            "runs nothing and completes the record, when all of the file is there",
        ),
    };
    [
        (
            RUN_AGAIN,
            "runs the file from its start, when no call works on it any more",
        ),
        (mark, marks),
    ]
    .map(|(choice, reason)| {
        next_call(
            call,
            tool,
            serde_json::json!({"directory": directory, "version": version, "unfinished": choice}),
            reason,
        )
    })
}

fn unfinished_failure(
    call: &Call,
    directory: &str,
    version: &str,
    recorded: &RegistryRow,
) -> ToolFailure {
    let state = recorded.state();
    ToolFailure::from(Error::ArgumentInvalid {
        argument: UNFINISHED.to_owned(),
        detail: format!(
            "nothing ran, because {}",
            unfinished_text(version, state, recorded.started_at.as_deref())
        ),
    })
    .with_next_calls(as_values(unfinished_calls(call, directory, version, state)))
}

fn nothing_unfinished(version: &str, mark: &str) -> ToolFailure {
    Error::ArgumentInvalid {
        argument: UNFINISHED.to_owned(),
        detail: format!(
            "`{version}` has no unfinished run, so `{mark}` has nothing to complete; leave `unfinished` out"
        ),
    }
    .into()
}

fn status_next_calls(
    call: &Call,
    rows: &[MigrationRow],
    history: &History,
    directory: &str,
    notes: &mut Vec<String>,
) -> Vec<TypedCall> {
    let in_state = |state: &str| {
        rows.iter()
            .filter(|row| row.state == state)
            .map(|row| row.version.as_str())
            .take(MAX_NAMES_IN_NOTE)
            .collect::<Vec<_>>()
    };
    let mut calls = Vec::new();
    for row in rows
        .iter()
        .filter(|row| row.state == UNFINISHED)
        .take(MAX_NAMES_IN_NOTE)
    {
        let state = history
            .get(&row.version)
            .map_or(RecordState::Applying, RegistryRow::state);
        notes.push(unfinished_text(
            &row.version,
            state,
            row.started_at.as_deref(),
        ));
        if state == RecordState::Undoing || row.file.is_some() {
            calls.extend(unfinished_calls(call, directory, &row.version, state));
            continue;
        }
        notes.push(format!(
            "`{}.sql` is gone, so bring it back from version control before you run or record it",
            row.version
        ));
        calls.push(next_call(
            call,
            tool_specs::PG_MIGRATION_UNDO.name,
            serde_json::json!({"directory": directory, "version": row.version, "unfinished": MARK_UNDONE}),
            "runs nothing and takes the version out of the history, when nothing of it is there",
        ));
    }
    let changed = in_state("changed");
    if !changed.is_empty() {
        notes.push(format!(
            "changed after they ran: {}. Put the old text back, and give the new statements a version of their own; an applied version never runs again",
            changed.join(", ")
        ));
        calls.push(next_call(
            call,
            tool_specs::PG_MIGRATION_CREATE.name,
            serde_json::json!({"directory": directory, "name": format!("change after {}", changed.join(" ")), "with_undo": true, "dry_run": true}),
            "starts the version that holds the new statements",
        ));
    }
    let missing = in_state("missing");
    if !missing.is_empty() {
        notes.push(format!(
            "applied, and their file is gone: {}. Bring the file back from version control, so that a new database gets the same schema",
            missing.join(", ")
        ));
        let newest = rows
            .iter()
            .filter(|row| row.applied_at.is_some())
            .max_by(|left, right| left.applied_at.cmp(&right.applied_at));
        if let Some(row) = newest.filter(|row| row.state == "missing" && row.has_undo) {
            calls.push(next_call(
                call,
                tool_specs::PG_MIGRATION_UNDO.name,
                serde_json::json!({"directory": directory, "version": row.version, "dry_run": true}),
                "shows the undo file that undoes the last version, whose own file is gone",
            ));
        }
    }
    if rows.iter().any(|row| row.state == "pending") {
        calls.push(next_call(
            call,
            tool_specs::PG_MIGRATION_PLAN.name,
            serde_json::json!({"directory": directory}),
            "see what each pending version does",
        ));
    }
    calls.into_iter().flatten().collect()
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
    if let Some(mode) = super::folder_permissions::mode_writable_by_others(&path)? {
        return Err(Error::ArgumentInvalid {
            argument: "directory".to_owned(),
            detail: format!(
                "other users can write into the migration directory (mode {mode:o}); use one that only you and your own group can change"
            ),
        });
    }
    Ok(path)
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct MigrationFile {
    version: String,
    checksum: String,
    text: String,
    undo: Option<UndoFile>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct UndoFile {
    name: String,
    checksum: String,
    text: String,
}

fn undo_stem(stem: &str) -> Option<&str> {
    stem.strip_suffix(UNDO_SUFFIX)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LeftOut {
    TooLarge(u64),
    NotText,
}

impl LeftOut {
    fn reason(self) -> String {
        match self {
            Self::TooLarge(bytes) => format!(
                "holds {} bytes, and a migration file may hold {MAX_FILE_BYTES}; split it into smaller versions, or, when it is a dump, load it with pg_restore from the backup folder",
                bytes
            ),
            Self::NotText => {
                "is no UTF-8 text or could not be read; save it as UTF-8, or check who may read it"
                    .to_owned()
            }
        }
    }
}

#[derive(Debug, Default)]
struct Folder {
    files: Vec<MigrationFile>,
    lone_undo: BTreeMap<String, UndoFile>,
    left_out: BTreeMap<String, LeftOut>,
    unnamed: u64,
}

impl Folder {
    fn undo_of(&self, version: &str) -> Option<&UndoFile> {
        self.files
            .iter()
            .find(|file| file.version == version)
            .and_then(|file| file.undo.as_ref())
            .or_else(|| {
                let bare = version.strip_suffix(DO_SUFFIX).unwrap_or(version);
                self.lone_undo
                    .get(version)
                    .or_else(|| self.lone_undo.get(bare))
            })
    }

    fn missing_undo_reason(&self, version: &str) -> String {
        let bare = version.strip_suffix(DO_SUFFIX).unwrap_or(version);
        let name = format!("{bare}{UNDO_SUFFIX}");
        self.left_out.get(&name).map_or_else(
            || {
                format!(
                    "`{name}.sql` is missing; write the statements that undo the version into it"
                )
            },
            |left_out_file| format!("`{name}.sql` is there, but it {}", left_out_file.reason()),
        )
    }

    fn versions(&self) -> Vec<&str> {
        self.files
            .iter()
            .map(|file| file.version.as_str())
            .chain(self.left_out.keys().map(String::as_str))
            .chain(self.lone_undo.keys().map(String::as_str))
            .collect()
    }

    fn skipped(&self) -> u64 {
        self.unnamed.saturating_add(
            self.left_out
                .values()
                .filter(|left_out_file| matches!(left_out_file, LeftOut::TooLarge(_)))
                .count() as u64,
        )
    }
}

fn take_undo(files: &mut Vec<MigrationFile>) -> BTreeMap<String, UndoFile> {
    let mut undo_files: BTreeMap<String, UndoFile> = BTreeMap::new();
    files.retain(|file| {
        let Some(version) = undo_stem(&file.version) else {
            return true;
        };
        undo_files.insert(
            version.to_owned(),
            UndoFile {
                name: format!("{}.sql", file.version),
                checksum: file.checksum.clone(),
                text: file.text.clone(),
            },
        );
        false
    });
    for file in files {
        let bare = file.version.strip_suffix(DO_SUFFIX);
        file.undo = undo_files
            .remove(&file.version)
            .or_else(|| bare.and_then(|bare| undo_files.remove(bare)));
    }
    undo_files
}

fn sql_files(directory: &Path) -> Result<Folder> {
    let directory_entries =
        std::fs::read_dir(directory).map_err(|source| Error::ConfigUnreadable {
            path: directory.to_path_buf(),
            source,
        })?;
    let mut folder = Folder::default();
    for directory_entry in directory_entries.filter_map(std::result::Result::ok) {
        let path = directory_entry.path();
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
        let Some(version) = path
            .file_stem()
            .and_then(|stem| stem.to_str())
            .map(str::to_owned)
        else {
            folder.unnamed += 1;
            continue;
        };
        if metadata.len() > MAX_FILE_BYTES {
            folder
                .left_out
                .insert(version, LeftOut::TooLarge(metadata.len()));
            continue;
        }
        match std::fs::read(&path)
            .ok()
            .and_then(|bytes| String::from_utf8(bytes).ok())
        {
            Some(text) => folder.files.push(MigrationFile {
                version,
                checksum: sha256_hex(text.as_bytes()),
                text,
                undo: None,
            }),
            None => {
                folder.left_out.insert(version, LeftOut::NotText);
            }
        }
    }
    folder.lone_undo = take_undo(&mut folder.files);
    folder
        .files
        .sort_by(|left, right| left.version.cmp(&right.version));
    Ok(folder)
}

async fn read_folder(directory: &Path) -> Result<Folder> {
    let directory = directory.to_path_buf();
    super::off_the_runtime(move || sql_files(&directory)).await?
}

fn state_of(row: &MigrationRow, recorded: &RegistryRow) -> &'static str {
    if !recorded.state().is_finished() {
        UNFINISHED
    } else if row.file.is_none() {
        "missing"
    } else if row.checksum.as_deref() == Some(recorded.checksum.as_str()) {
        "applied"
    } else {
        "changed"
    }
}

fn merge(folder: &Folder, history: &History) -> Vec<MigrationRow> {
    let unread = |version: &str| MigrationRow {
        version: version.to_owned(),
        state: "pending".to_owned(),
        file: None,
        checksum: None,
        recorded_checksum: None,
        applied_at: None,
        has_undo: folder.undo_of(version).is_some(),
        is_in_transaction: None,
        started_at: None,
    };
    let mut rows: BTreeMap<String, MigrationRow> = folder
        .files
        .iter()
        .map(|file| {
            let row = MigrationRow {
                file: Some(format!("{}.sql", file.version)),
                checksum: Some(file.checksum.clone()),
                ..unread(&file.version)
            };
            (file.version.clone(), row)
        })
        .collect();
    for (version, recorded) in history {
        let row = rows
            .entry(version.clone())
            .or_insert_with(|| unread(version));
        row.state = state_of(row, recorded).to_owned();
        row.recorded_checksum = Some(recorded.checksum.clone());
        row.applied_at.clone_from(&recorded.applied_at);
        row.is_in_transaction = Some(recorded.is_in_transaction);
        row.started_at.clone_from(&recorded.started_at);
    }
    rows.into_values().collect()
}

fn cut_to_the_newest(rows: &mut Vec<MigrationRow>, cap: usize) -> usize {
    let extra = rows.len().saturating_sub(cap);
    let mut left_out = 0;
    rows.retain(|row| {
        let is_dropped = left_out < extra && row.state == "applied";
        left_out += usize::from(is_dropped);
        !is_dropped
    });
    rows.drain(..extra.saturating_sub(left_out));
    extra
}

fn counted(rows: &[MigrationRow]) -> (u64, u64, u64, u64) {
    let count_rows_in_state =
        |state: &str| rows.iter().filter(|row| row.state == state).count() as u64;
    (
        count_rows_in_state("applied"),
        count_rows_in_state("pending"),
        count_rows_in_state("changed"),
        count_rows_in_state("missing"),
    )
}

const fn older_form_way_on(does_write: bool, is_stuck: bool) -> &'static str {
    match (does_write, is_stuck) {
        (true, true) => "this server could not move it at its start, and pg_doctor says why",
        (true, false) => {
            "nothing has to be done: the next pg_migration_apply or pg_migration_undo gives it the new form first"
        }
        (false, _) => {
            "this server only reads, and the next pg_migration_apply or pg_migration_undo of a server in a mode that writes gives it the new form"
        }
    }
}

async fn older_form_note(call: &Call, schema: &str) -> Option<String> {
    let older = match crate::server::saved_tables::older_tables(call.engine()).await {
        Ok(tables) => tables,
        Err(error) => {
            return Some(format!(
                "whether {REGISTRY_TABLE} has the form of an earlier release could not be read: {error}"
            ));
        }
    };
    let is_older = older
        .iter()
        .any(|(found, table)| found == schema && table == REGISTRY_TABLE);
    let is_stuck = call
        .context
        .databases
        .is_served(&call.settings().database.value)
        && call.context.notices.is_failing(&SAVED_TABLES);
    is_older.then(|| {
        format!(
            "{schema}.{REGISTRY_TABLE} has the form of an earlier release, so every version counts as run in one transaction and as finished; {}",
            older_form_way_on(call.settings().mode.value.allows_writes(), is_stuck)
        )
    })
}

pub fn migration_status(call: Call, args: MigrationStatusArgs) -> BoxFuture<'static, Outcome> {
    Box::pin(async move {
        let directory = migration_directory(&args.directory)?;
        let folder = read_folder(&directory).await?;
        let schema = call.settings().schema.value.clone();
        let registry_exists = registry_exists(&call, &schema).await?;
        let history = if registry_exists {
            read_registry(&call, &schema).await?
        } else {
            History::new()
        };
        let mut rows = merge(&folder, &history);
        let (applied_count, pending_count, changed_count, missing_count) = counted(&rows);
        let unfinished_count = rows.iter().filter(|row| row.state == UNFINISHED).count() as u64;
        let mut notes = Vec::new();
        let next_calls = status_next_calls(
            &call,
            &rows,
            &history,
            &directory.display().to_string(),
            &mut notes,
        );
        let hidden = cut_to_the_newest(&mut rows, SHOWN_VERSIONS);
        if hidden > 0 {
            notes.push(format!(
                "{hidden} older version(s) are counted and not listed, applied ones first"
            ));
        }
        if registry_exists {
            notes.extend(older_form_note(&call, &schema).await);
        }
        if !registry_exists {
            notes.push(format!(
                "no {REGISTRY_TABLE} table exists in the {schema} schema yet, so every file is pending until the apply step creates it"
            ));
        }
        for (version, left_out_file) in folder.left_out.iter().take(MAX_NAMES_IN_NOTE) {
            notes.push(format!(
                "`{version}.sql` was left out: it {}",
                left_out_file.reason()
            ));
        }
        if folder.left_out.len() > MAX_NAMES_IN_NOTE {
            notes.push(format!(
                "{} .sql files were left out in all",
                folder.left_out.len()
            ));
        }
        if folder.unnamed > 0 {
            notes.push(format!(
                "{} .sql file(s) have a name that is no text",
                folder.unnamed
            ));
        }
        let status = MigrationStatus {
            directory: directory.display().to_string(),
            has_registry: registry_exists,
            files: rows,
            applied: applied_count,
            pending: pending_count,
            changed: changed_count,
            missing: missing_count,
            unfinished: unfinished_count,
            skipped: folder.skipped(),
            note: notes.join("; "),
            next_calls,
        };
        let text = status.render();
        Ok(ToolOutput::structured(&status, text)?.into())
    })
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, JsonSchema)]
pub struct PlanEntry {
    pub version: String,
    pub checksum: String,
    pub statement_kinds: Vec<String>,
    pub summary: String,
    pub has_undo: bool,
    pub is_in_transaction: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub problem: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, JsonSchema)]
pub struct MigrationPlan {
    pub directory: String,
    pub has_registry: bool,
    pub pending_entries: Vec<PlanEntry>,
    pub applied: u64,
    pub changed: u64,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub unfinished: Vec<String>,
}

impl MigrationPlan {
    fn render(&self) -> String {
        let mut text = format!(
            "{UNTRUSTED_NOTICE}\n{}\nregistry: {}\npending: {}  applied: {}  changed: {}\n",
            self.directory,
            self.has_registry,
            self.pending_entries.len(),
            self.applied,
            self.changed
        );
        if !self.has_registry {
            text.push_str(&format!(
                "no {REGISTRY_TABLE} table exists in this schema yet, so every file is pending\n"
            ));
        }
        for pending_entry in &self.pending_entries {
            text.push_str(&format!(
                "pending  {}  {}  {}\n",
                pending_entry.version,
                pending_entry.statement_kinds.join(", "),
                pending_entry.summary
            ));
            if let Some(problem) = &pending_entry.problem {
                text.push_str(&format!("  problem: {problem}\n"));
            }
        }
        if !self.unfinished.is_empty() {
            text.push_str(&format!(
                "unfinished: {}; pg_migration_status names the ways on\n",
                self.unfinished.join(", ")
            ));
        }
        text
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct PlanArgs {
    #[schemars(
        description = "Absolute path to the directory that holds the .sql migration files, named so their file names sort in apply order."
    )]
    pub directory: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, JsonSchema)]
pub struct ApplyResult {
    pub version: String,
    pub checksum: String,
    pub fingerprint: String,
    pub statement_kinds: Vec<String>,
    pub is_applied: bool,
    pub dry_run: bool,
    pub approval: Option<String>,
    pub is_in_transaction: bool,
    pub has_undo: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub changed: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub check: Option<Check>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub undo: Option<Undo>,
    #[serde(rename = "nextCalls", skip_serializing_if = "Vec::is_empty")]
    pub next_calls: Vec<TypedCall>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub notes: Vec<String>,
}

impl ApplyResult {
    fn render(&self) -> String {
        let prefix = if self.dry_run { "dry run: " } else { "" };
        let mut text = format!(
            "{UNTRUSTED_NOTICE}\n{prefix}{} ({})\nchecksum: {}\nfingerprint: {}\napplied: {}\napproval: {}\nin one transaction: {}\nundo file: {}\n",
            self.version,
            self.statement_kinds.join(", "),
            self.checksum,
            self.fingerprint,
            self.is_applied,
            self.approval.as_deref().unwrap_or("none"),
            self.is_in_transaction,
            self.has_undo
        );
        if let Some(check) = &self.check {
            text.push_str(&format!(
                "check: {} ({})\n",
                if check.has_passed { "passed" } else { "failed" },
                check.detail
            ));
        }
        for note in &self.notes {
            text.push_str(&format!("note: {note}\n"));
        }
        push_next_calls(&mut text, &self.next_calls);
        text
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ApplyArgs {
    #[schemars(
        description = "Absolute path to the directory that holds the .sql migration files."
    )]
    pub directory: String,
    #[schemars(description = "The migration version to apply, the file name without .sql.")]
    pub version: String,
    #[serde(default)]
    #[schemars(
        description = "An approval id from pg_approval, approved for this version and the checksum of its file. Empty is refused when the operator requires an approval."
    )]
    pub approval_id: String,
    #[serde(default)]
    #[schemars(description = "Show the plan for this version without changing the database.")]
    pub dry_run: bool,
    #[serde(default)]
    #[schemars(
        description = "Needed only when the file drops or destroys something, or holds a DO block or a CALL."
    )]
    pub confirm: bool,
    #[serde(default)]
    #[schemars(
        description = "Only for a version that pg_migration_status shows as unfinished: `run_again` runs its file from the start, and `mark_applied` runs nothing and completes its record, when all of the file is there."
    )]
    pub unfinished: String,
    #[serde(default = "default_timeout")]
    #[schemars(description = "Seconds before a statement is cancelled (default 3600).")]
    pub timeout_seconds: u64,
}

const fn default_timeout() -> u64 {
    3_600
}

const fn timeout_of(seconds: u64) -> Option<Duration> {
    Some(Duration::from_secs(if seconds == 0 { 1 } else { seconds }))
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, JsonSchema)]
pub struct DriftReport {
    pub live_fingerprint: String,
    pub recorded_fingerprint: Option<String>,
    pub recorded_version: Option<String>,
    pub has_drifted: bool,
    pub checked_file_count: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
    #[serde(rename = "nextCalls", skip_serializing_if = "Vec::is_empty")]
    pub next_calls: Vec<TypedCall>,
}

impl DriftReport {
    fn render(&self) -> String {
        let mut text = format!(
            "{UNTRUSTED_NOTICE}\nlive fingerprint: {}\nrecorded version: {}\nrecorded fingerprint: {}\ndrifted: {}\nchecked files: {}\n",
            self.live_fingerprint,
            self.recorded_version.as_deref().unwrap_or("none"),
            self.recorded_fingerprint.as_deref().unwrap_or("none"),
            self.has_drifted,
            self.checked_file_count
        );
        if self.recorded_fingerprint.is_none() {
            text.push_str(
                "no migration has been applied in this schema yet, so the schema cannot have drifted\n",
            );
        }
        if let Some(note) = &self.note {
            text.push_str(&format!("note: {note}\n"));
        }
        push_next_calls(&mut text, &self.next_calls);
        text
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct DriftArgs {
    #[schemars(
        description = "Absolute path to the directory that holds the .sql migration files."
    )]
    pub directory: String,
}

fn shown_file(statements: &[Classification], text: &str) -> String {
    if statements
        .iter()
        .any(|statement| crate::secrets::may_hold_a_connection(&statement.kind))
    {
        crate::secrets::text_without_secrets(text)
    } else {
        text.to_owned()
    }
}

fn plan_summary(sql: &str) -> String {
    let line = sql
        .lines()
        .find(|line| !line.trim().is_empty())
        .map_or("", str::trim);
    crate::shape::cut_graphemes(line, PLAN_SUMMARY_CHARS)
}

const FINGERPRINT_FORM: &str = "2";

#[must_use]
pub fn fingerprint_sql(schema: &str) -> String {
    let literal = quote_literal(schema);
    let own = format!("('{REGISTRY_TABLE}', '{APPROVALS_TABLE}')");
    format!(
        "SELECT read.fingerprint, pg_catalog.set_config('search_path', place.earlier, true) FROM (\
         SELECT pg_catalog.current_setting('search_path') AS earlier, pg_catalog.set_config('search_path', 'pg_catalog', true) AS path OFFSET 0\
         ) AS place CROSS JOIN LATERAL (\
         SELECT '{FINGERPRINT_FORM}.' || (pg_catalog.current_setting('server_version_num')::int / 10000)::text || ':' \
         || pg_catalog.md5(coalesce(pg_catalog.string_agg(signature, '|' ORDER BY signature COLLATE \"C\"), '')) AS fingerprint FROM (\
         SELECT pg_catalog.jsonb_build_array('relation', c.relname, c.relkind, c.relpersistence, \
         CASE WHEN c.relkind IN ('v', 'm') THEN pg_catalog.pg_get_viewdef(c.oid) END, \
         CASE WHEN c.relkind = 'p' THEN pg_catalog.pg_get_partkeydef(c.oid) END, \
         pg_catalog.pg_get_expr(c.relpartbound, c.oid))::text AS signature \
         FROM pg_catalog.pg_class c JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace \
         WHERE n.nspname = {literal} AND c.relkind NOT IN ('i', 'I') AND c.relname NOT IN {own} \
         UNION ALL SELECT pg_catalog.jsonb_build_array('column', c.relname, a.attname, pg_catalog.format_type(a.atttypid, a.atttypmod), \
         a.attnotnull, a.attidentity, a.attgenerated, pg_catalog.pg_get_expr(d.adbin, d.adrelid), \
         (SELECT co.collname FROM pg_catalog.pg_collation co WHERE co.oid = a.attcollation))::text \
         FROM pg_catalog.pg_attribute a JOIN pg_catalog.pg_class c ON c.oid = a.attrelid \
         JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace \
         LEFT JOIN pg_catalog.pg_attrdef d ON d.adrelid = a.attrelid AND d.adnum = a.attnum \
         WHERE n.nspname = {literal} AND a.attnum > 0 AND NOT a.attisdropped \
         AND c.relkind NOT IN ('i', 'I', 'S') AND c.relname NOT IN {own} \
         UNION ALL SELECT pg_catalog.jsonb_build_array('index', pg_catalog.pg_get_indexdef(i.indexrelid), i.indisprimary, i.indisvalid)::text \
         FROM pg_catalog.pg_index i JOIN pg_catalog.pg_class t ON t.oid = i.indrelid \
         JOIN pg_catalog.pg_namespace n ON n.oid = t.relnamespace \
         WHERE n.nspname = {literal} AND t.relname NOT IN {own} \
         UNION ALL SELECT pg_catalog.jsonb_build_array('constraint', t.relname, co.conname, pg_catalog.pg_get_constraintdef(co.oid))::text \
         FROM pg_catalog.pg_constraint co JOIN pg_catalog.pg_namespace n ON n.oid = co.connamespace \
         LEFT JOIN pg_catalog.pg_class t ON t.oid = co.conrelid \
         WHERE n.nspname = {literal} AND co.contype <> 'n' AND (t.relname IS NULL OR t.relname NOT IN {own})\
         ) AS signatures WHERE place.path IS NOT NULL OFFSET 0) AS read"
    )
}

fn form_of(fingerprint: &str) -> &str {
    fingerprint.split_once(':').map_or("", |(form, _)| form)
}

async fn schema_fingerprint(call: &Call, schema: &str) -> Result<String> {
    let sql = fingerprint_sql(schema);
    let rows = call.engine().catalog_rows(&sql, &[]).await?;
    match rows.first() {
        Some(row) => super::catalog::read_column::<String>(row, 0),
        None => Ok(String::new()),
    }
}

fn require_approval(
    tool: &str,
    is_required: bool,
    approval_id: &str,
    version: &str,
    checksum: &str,
) -> Result<()> {
    if !is_required || !approval_id.is_empty() {
        return Ok(());
    }
    Err(Error::ApprovalRequired {
        tool: tool.to_owned(),
        subject: version.to_owned(),
        checksum: checksum.to_owned(),
    })
}

fn ask_for_the_approval(call: &Call, tool: &str, needed: &NeededApproval<'_>) -> ToolResult<()> {
    let asked = require_approval(
        tool,
        call.settings().require_migration_approval.value,
        needed.id,
        needed.subject,
        needed.checksum,
    );
    asked.map_err(|error| {
        let failure = ToolFailure::from(error);
        match cannot_ask(call) {
            Some(note) => failure.with_note(note),
            None => failure,
        }
    })
}

fn claim_sql(schema: &str, approval_id: &str, version: &str, checksum: &str) -> String {
    format!(
        "UPDATE {} SET state = 'consumed' WHERE id = {} AND state = 'approved' AND subject = {} AND checksum = {}",
        approvals_table(schema),
        quote_literal(approval_id),
        quote_literal(version),
        quote_literal(checksum)
    )
}

fn read_migration(file: &str, text: &str) -> Result<(SqlFile, Vec<Classification>)> {
    let read = sql_file::read(file, text)?;
    let mut checked = Vec::new();
    for (index, statement) in read.statements.iter().enumerate() {
        let context = StatementFile {
            file: file.to_owned(),
            statement: index.saturating_add(1),
        };
        let classification = match classify::classify(statement) {
            Ok(classification) => classification,
            Err(error) => {
                let reason = match error {
                    Error::StatementUnparsable { reason, .. } => reason,
                    other => other.to_string(),
                };
                return Err(Error::StatementUnparsable {
                    reason,
                    file: Some(context),
                });
            }
        };
        if let Some(rule) = classification.refusals.first() {
            return Err(Error::StatementRefused {
                rule: rule.clone(),
                mode: "any".to_owned(),
                file: Some(context),
            });
        }
        let is_copy_out =
            classification.kind == "CopyStmt" && classification.class == StatementClass::Read;
        if is_copy_out {
            return Err(Error::StatementRefused {
                rule: "a COPY TO sends rows to the client, and a migration file has nobody to read them; use pg_copy".to_owned(),
                mode: "any".to_owned(),
                file: Some(context),
            });
        }
        checked.push(classification);
    }
    if read.is_wrapped
        && let Some(outside) = checked
            .iter()
            .position(|statement| statement.runs_outside_transaction)
    {
        return Err(Error::StatementRefused {
            rule: "this statement cannot run inside a transaction, and the file wraps it in BEGIN and COMMIT; take both out, and give the statement a file of its own".to_owned(),
            mode: "any".to_owned(),
            file: Some(StatementFile {
                file: file.to_owned(),
                statement: outside.saturating_add(2),
            }),
        });
    }
    Ok((read, checked))
}

async fn read_off_the_runtime(file: &str, text: &str) -> Result<(SqlFile, Vec<Classification>)> {
    let (file, text) = (file.to_owned(), text.to_owned());
    super::off_the_runtime(move || read_migration(&file, &text)).await?
}

fn check_migration_statements(file: &str, text: &str) -> Result<Vec<Classification>> {
    read_migration(file, text).map(|(_, statements)| statements)
}

fn in_file(error: Error, file: &str, index: usize) -> Error {
    match error {
        Error::StatementRefused { rule, mode, .. } => Error::StatementRefused {
            rule,
            mode,
            file: Some(StatementFile {
                file: file.to_owned(),
                statement: index.saturating_add(1),
            }),
        },
        other => other,
    }
}

fn statement_kinds(statements: &[Classification]) -> Vec<String> {
    statements
        .iter()
        .map(|classification| classification.kind.clone())
        .collect()
}

fn destructive_reasons(statements: &[Classification]) -> Option<String> {
    let mut reasons: Vec<&str> = Vec::new();
    for reason in statements
        .iter()
        .filter_map(|statement| statement.destructive_reason.as_deref())
    {
        if !reasons.contains(&reason) {
            reasons.push(reason);
        }
    }
    (!reasons.is_empty()).then(|| reasons.join("; "))
}

fn runs_in_transaction(file: &str, statements: &[Classification]) -> Result<bool> {
    let outside = statements
        .iter()
        .position(|classification| classification.runs_outside_transaction);
    let Some(first_outside) = outside else {
        return Ok(true);
    };
    let inside = statements
        .iter()
        .position(|classification| !classification.runs_outside_transaction);
    if inside.is_none() {
        return Ok(false);
    }
    let kind = statements
        .get(first_outside)
        .map_or("", |classification| classification.kind.as_str());
    Err(Error::StatementRefused {
        rule: format!(
            "this {kind} statement cannot run inside a transaction, and the other statements of the file need one; put it into a file of its own, with the next version"
        ),
        mode: "any".to_owned(),
        file: Some(StatementFile {
            file: file.to_owned(),
            statement: first_outside.saturating_add(1),
        }),
    })
}

async fn authorize_statements(
    call: &Call,
    file: &str,
    statements: &[Classification],
) -> Result<()> {
    let settings = call.settings();
    let scope = SchemaScope {
        reach: settings.reach(),
        require_qualified_names: call.engine().details().pooled,
    };
    check_authorized(
        file,
        statements,
        call.scopes.as_deref(),
        settings.mode.value,
        &scope,
    )
}

fn check_authorized(
    file: &str,
    statements: &[Classification],
    scopes: Option<&[String]>,
    mode: Mode,
    scope: &SchemaScope<'_>,
) -> Result<()> {
    for (index, classification) in statements.iter().enumerate() {
        super::read::require_scope(scopes, super::read::scope_for_class(classification.class))?;
        classify::authorize(classification, mode, scope)
            .and_then(|()| super::approvals::refuse_direct_change(classification, mode))
            .map_err(|error| in_file(error, file, index))?;
    }
    Ok(())
}

fn plan_entry(row: &MigrationRow, text: &str) -> PlanEntry {
    let file = format!("{}.sql", row.version);
    let entry_with = |kinds: Vec<String>, summary: String, runs: Result<bool>| PlanEntry {
        version: row.version.clone(),
        checksum: row.checksum.clone().unwrap_or_default(),
        statement_kinds: kinds,
        summary,
        has_undo: row.has_undo,
        is_in_transaction: *runs.as_ref().unwrap_or(&true),
        problem: runs.err().map(|error| error.to_string()),
    };
    match check_migration_statements(&file, text) {
        Ok(statements) => entry_with(
            statement_kinds(&statements),
            plan_summary(&shown_file(&statements, text)),
            runs_in_transaction(&file, &statements),
        ),
        Err(error) => entry_with(
            Vec::new(),
            plan_summary(&crate::secrets::text_without_secrets(text)),
            Err(error),
        ),
    }
}

pub fn migration_plan(call: Call, args: PlanArgs) -> BoxFuture<'static, Outcome> {
    Box::pin(async move {
        let directory = migration_directory(&args.directory)?;
        let folder = read_folder(&directory).await?;
        let schema = call.settings().schema.value.clone();
        let registry = registry_exists(&call, &schema).await?;
        let history = if registry {
            read_registry(&call, &schema).await?
        } else {
            History::new()
        };
        let rows = merge(&folder, &history);
        let (applied_count, _, changed_count, _) = counted(&rows);
        let unfinished: Vec<String> = rows
            .iter()
            .filter(|row| row.state == UNFINISHED)
            .map(|row| row.version.clone())
            .collect();
        let mut texts: BTreeMap<String, String> = folder
            .files
            .into_iter()
            .map(|file| (file.version, file.text))
            .collect();
        let pending: Vec<(MigrationRow, String)> = rows
            .into_iter()
            .filter(|row| row.state == "pending")
            .filter_map(|row| {
                let text = texts.remove(&row.version)?;
                Some((row, text))
            })
            .collect();
        let mut pending_entries: Vec<PlanEntry> = super::off_the_runtime(move || {
            pending
                .iter()
                .map(|(row, text)| plan_entry(row, text))
                .collect()
        })
        .await?;
        pending_entries.extend(
            folder
                .left_out
                .iter()
                .filter(|(version, _)| {
                    undo_stem(version).is_none() && !history.contains_key(*version)
                })
                .map(|(version, left_out_file)| PlanEntry {
                    version: version.clone(),
                    checksum: String::new(),
                    statement_kinds: Vec::new(),
                    summary: String::new(),
                    has_undo: false,
                    is_in_transaction: true,
                    problem: Some(format!("`{version}.sql` {}", left_out_file.reason())),
                }),
        );
        pending_entries.sort_by(|left, right| left.version.cmp(&right.version));
        let plan = MigrationPlan {
            directory: directory.display().to_string(),
            has_registry: registry,
            pending_entries,
            applied: applied_count,
            changed: changed_count,
            unfinished,
        };
        let text = plan.render();
        Ok(ToolOutput::structured(&plan, text)?.into())
    })
}

fn apply_facts(applied: &ApplyResult) -> AuditFacts {
    AuditFacts {
        operation: Some("apply".to_owned()),
        statement_class: Some("ddl".to_owned()),
        statement_hash: Some(applied.checksum.clone()),
        statement: Some(crate::shape::cut_graphemes(
            &format!("migration {}", applied.version),
            crate::audit::SHORT_STATEMENT_CAP,
        )),
        decision: Some(if applied.dry_run {
            Decision::DryRun
        } else {
            Decision::ConfirmedArgument
        }),
        ..AuditFacts::default()
    }
}

fn touched_relations(statements: &[Classification]) -> Vec<String> {
    let mut relations: Vec<String> = statements
        .iter()
        .flat_map(|statement| super::read::facts_for(statement).relations)
        .collect();
    relations.sort_unstable();
    relations.dedup();
    relations
}

async fn refuse_cascades_beyond_the_limit(
    call: &Call,
    statements: &[Classification],
) -> ToolResult<()> {
    if !call.settings().reach().is_limit {
        return Ok(());
    }
    for statement in statements {
        super::write::cascade_listing(call, statement).await?;
    }
    Ok(())
}

struct MigrationStep<'a> {
    direction: Direction<'a>,
    version: &'a str,
    subject: &'a str,
    file: &'a str,
    checksum: &'a str,
    content: &'a SqlFile,
    is_in_transaction: bool,
    timeout: Option<Duration>,
    approval_id: &'a str,
    seen: Option<&'a str>,
    directory: &'a str,
}

impl<'a> MigrationStep<'a> {
    const fn is_undo(&self) -> bool {
        matches!(self.direction, Direction::Undo { .. })
    }

    const fn mark(&self) -> &'static str {
        if self.is_undo() {
            MARK_UNDONE
        } else {
            MARK_APPLIED
        }
    }

    const fn needed_approval(&self) -> NeededApproval<'a> {
        NeededApproval {
            id: self.approval_id,
            subject: self.subject,
            file: self.file,
            checksum: self.checksum,
        }
    }

    const fn record(&self) -> NewRecord<'a> {
        NewRecord {
            version: self.version,
            checksum: self.checksum,
            approval_id: self.approval_id,
        }
    }

    fn goes_on_from_an_unfinished_run(&self) -> bool {
        self.seen
            .is_some_and(|standing| !RecordState::of_standing(standing).is_finished())
    }

    fn same_call(&self, call: &Call, unfinished: &str, reason: &str) -> Option<TypedCall> {
        let tool = if self.is_undo() {
            tool_specs::PG_MIGRATION_UNDO.name
        } else {
            tool_specs::PG_MIGRATION_APPLY.name
        };
        let mut arguments =
            serde_json::json!({"directory": self.directory, "version": self.version});
        if !unfinished.is_empty()
            && let Some(fields) = arguments.as_object_mut()
        {
            fields.insert(UNFINISHED.to_owned(), serde_json::json!(unfinished));
        }
        next_call(call, tool, arguments, reason)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum StepEnd {
    Done(String),
    Overtaken,
}

fn is_claimed(rows_affected: Option<u64>) -> bool {
    rows_affected == Some(1)
}

async fn claim_approval(
    call: &Call,
    schema: &str,
    needed: &NeededApproval<'_>,
    handle: &str,
) -> ToolResult<()> {
    let sql = claim_sql(schema, needed.id, needed.subject, needed.checksum);
    verify(&sql, &["UpdateStmt"])?;
    let claimed = call
        .engine()
        .run_write(&sql, call.caps(0), &call.principal, Some(handle), false)
        .await?;
    if is_claimed(claimed.rows_affected) {
        Ok(())
    } else {
        Err(lost_approval(call, needed))
    }
}

async fn return_approval(call: &Call, schema: &str, approval_id: &str) -> Option<String> {
    let sql = format!(
        "UPDATE {} SET state = 'approved' WHERE id = {} AND state = 'consumed'",
        approvals_table(schema),
        quote_literal(approval_id)
    );
    let returned = call
        .engine()
        .run_write(&sql, call.caps(0), &call.principal, None, false)
        .await;
    returned.err().map(|error| {
        format!(
            "The approval `{approval_id}` counts as used although nothing ran, because it could not be given back ({error}); ask for a new one with pg_approval."
        )
    })
}

fn after_earlier_statements(error: Error, file: &str, done_count: usize) -> Error {
    match error {
        Error::SqlFailed { sqlstate, message } => Error::SqlFailed {
            sqlstate,
            message: if done_count == 0 {
                format!("`{file}` ran outside a transaction and did not finish: {message}")
            } else {
                format!(
                    "statement {} of `{file}` failed, the {done_count} before it took effect, and the file did not finish: {message}",
                    done_count.saturating_add(1)
                )
            },
        },
        other => other,
    }
}

const UNFINISHED_INDEXES_SQL: &str = "SELECT c.relname::text FROM pg_catalog.pg_index i JOIN pg_catalog.pg_class c ON c.oid = i.indexrelid \
     JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace WHERE n.nspname = $1 AND c.relkind = 'i' AND NOT i.indisvalid \
     AND NOT EXISTS (SELECT 1 FROM pg_catalog.pg_stat_progress_create_index p WHERE p.index_relid = i.indexrelid AND p.pid <> pg_catalog.pg_backend_pid()) ORDER BY 1";

async fn unfinished_indexes(call: &Call, schema: &str) -> Result<Vec<String>> {
    call.engine()
        .catalog_rows(UNFINISHED_INDEXES_SQL, &[&schema])
        .await?
        .iter()
        .map(|row| super::catalog::read_column(row, 0))
        .collect()
}

async fn indexes_left_by(
    call: &Call,
    schema: &str,
    content: &SqlFile,
    earlier_unfinished: &[String],
) -> Result<Vec<String>> {
    let found = crate::engine::outside_the_call(unfinished_indexes(call, schema)).await?;
    Ok(found
        .into_iter()
        .filter(|name| {
            !earlier_unfinished.contains(name)
                || content
                    .statements
                    .iter()
                    .any(|statement| statement.contains(name.as_str()))
        })
        .collect())
}

struct Stop<'a> {
    done_count: usize,
    invalid_indexes: &'a [String],
    is_unfinished: bool,
}

fn partial_run_failure(
    call: &Call,
    step: &MigrationStep<'_>,
    error: Error,
    stop: &Stop<'_>,
) -> ToolFailure {
    let Stop {
        done_count,
        invalid_indexes,
        is_unfinished,
    } = *stop;
    let mut failure = ToolFailure::from(after_earlier_statements(error, step.file, done_count));
    let is_unknown = failure.error().leaves_outcome_unknown();
    if is_unknown {
        failure = failure.with_note(format!(
            "It was statement {} of `{}`; look whether it took effect before the file runs again.",
            done_count.saturating_add(1),
            step.file
        ));
    }
    if done_count > 0 {
        failure = failure.with_changes_left().with_note(format!(
            "Statement(s) 1 to {done_count} of `{}` took effect. Take them out of the file, or write IF NOT EXISTS, before it runs again.",
            step.file
        ));
    }
    if is_unfinished {
        failure = failure.with_note(format!(
            "`{}` counts as unfinished now, and pg_migration_status shows it. Send the call again with `unfinished: {RUN_AGAIN}` when the file can run from its start, or with `unfinished: {}` when all of its work is done.",
            step.version,
            step.mark()
        ));
    }
    if !invalid_indexes.is_empty() {
        failure = failure.with_changes_left().with_note(format!(
            "PostgreSQL left the unfinished, invalid index(es) {} behind. Drop them, then run the file again.",
            invalid_indexes.join(", ")
        ));
    }
    if invalid_indexes.is_empty() && !is_unfinished {
        return failure;
    }
    let drops = invalid_indexes.iter().map(|name| {
        next_call(
            call,
            tool_specs::PG_INDEX.name,
            serde_json::json!({"operation": "drop", "name": name, "concurrently": true}),
            "removes the unfinished index",
        )
    });
    let after = if is_unknown {
        status_call(
            call,
            step.directory,
            "shows how the version stands, with both ways on",
        )
    } else if is_unfinished {
        step.same_call(call, RUN_AGAIN, "runs the file again from its start")
    } else {
        step.same_call(call, "", "runs the file again")
    };
    failure.with_next_calls(as_values(drops.chain([after])))
}

fn open_record_failure(call: &Call, step: &MigrationStep<'_>, error: Error) -> ToolFailure {
    ToolFailure::from(error)
        .with_changes_left()
        .with_note(format!(
            "Every statement of `{}` took effect, and only the record of `{}` in {REGISTRY_TABLE} is not closed. Do not run the file again; send the call with `unfinished: {}`, which runs no statement of the file.",
            step.file,
            step.version,
            step.mark()
        ))
        .with_next_calls(as_values([step.same_call(
            call,
            step.mark(),
            "closes the record, and runs no statement of the file",
        )]))
}

fn changed_meanwhile(call: &Call, directory: &str, version: &str, what_ran: &str) -> ToolFailure {
    ToolFailure::from(Error::ArgumentInvalid {
        argument: "version".to_owned(),
        detail: format!(
            "another call changed the history of `{version}` while this one worked, and {what_ran}"
        ),
    })
    .with_next_calls(as_values([status_call(
        call,
        directory,
        "shows how the version stands now",
    )]))
}

async fn close_outside(
    call: &Call,
    schema: &str,
    direction: Direction<'_>,
    version: &str,
    standing: &str,
) -> Result<Option<String>> {
    let fingerprint = schema_fingerprint(call, schema).await?;
    let sql = closing_sql(
        &registry_table(schema),
        direction,
        version,
        standing,
        &fingerprint,
    );
    let is_closed = close_record(call, &sql, None).await?;
    Ok(is_closed.then_some(fingerprint))
}

async fn take_back_the_start(
    call: &Call,
    schema: &str,
    step: &MigrationStep<'_>,
    standing: &str,
) -> (bool, Vec<String>) {
    let mut notes = Vec::new();
    if !step.approval_id.is_empty() {
        notes.extend(return_approval(call, schema, step.approval_id).await);
    }
    if step.goes_on_from_an_unfinished_run() {
        return (true, notes);
    }
    let sql = start_taken_back_sql(
        &registry_table(schema),
        step.version,
        standing,
        step.is_undo(),
    );
    let taken_back = call
        .engine()
        .run_write(&sql, call.caps(0), &call.principal, None, false)
        .await;
    match taken_back {
        Ok(_) => (false, notes),
        Err(error) => {
            notes.push(format!(
                "No statement of `{}` took effect, and the mark of its start could not be taken back ({error}).",
                step.file
            ));
            (true, notes)
        }
    }
}

async fn stopped_outside(
    call: &Call,
    schema: &str,
    step: &MigrationStep<'_>,
    standing: &str,
    earlier_unfinished: &[String],
    done_count: usize,
    error: Error,
) -> ToolFailure {
    let has_run_nothing = done_count == 0 && !error.leaves_outcome_unknown();
    let (is_unfinished, mut notes) = if has_run_nothing {
        crate::engine::outside_the_call(take_back_the_start(call, schema, step, standing)).await
    } else {
        (true, Vec::new())
    };
    let found = indexes_left_by(call, schema, step.content, earlier_unfinished).await;
    let invalid_indexes = found.unwrap_or_else(|error| {
        notes.push(format!(
            "Whether PostgreSQL left an invalid index behind could not be read ({error}); pg_indexes_health shows it."
        ));
        Vec::new()
    });
    let stop = Stop {
        done_count,
        invalid_indexes: &invalid_indexes,
        is_unfinished,
    };
    let failure = partial_run_failure(call, step, error, &stop);
    notes.into_iter().fold(failure, ToolFailure::with_note)
}

async fn run_outside(
    call: &Call,
    schema: &str,
    step: &MigrationStep<'_>,
    guard: &masking::Guard,
    standing: &str,
    earlier_unfinished: &[String],
) -> ToolResult<StepEnd> {
    let engine = call.engine();
    let caps = call.caps(0);
    for (done_count, statement) in step.content.statements.iter().enumerate() {
        let ran = engine
            .run_write_with(statement, caps, &call.principal, None, true, step.timeout)
            .await;
        if let Err(error) = ran {
            let failure = stopped_outside(
                call,
                schema,
                step,
                standing,
                earlier_unfinished,
                done_count,
                guard.shown(error),
            );
            return Err(failure.await);
        }
    }
    let closed = crate::engine::outside_the_call(close_outside(
        call,
        schema,
        step.direction,
        step.version,
        standing,
    ))
    .await;
    match closed {
        Ok(Some(fingerprint)) => Ok(StepEnd::Done(fingerprint)),
        Ok(None) => Err(changed_meanwhile(
            call,
            step.directory,
            step.version,
            &format!("every statement of `{}` took effect", step.file),
        )
        .with_changes_left()),
        Err(error) => Err(open_record_failure(call, step, error)),
    }
}

async fn take_the_version(
    call: &Call,
    schema: &str,
    step: &MigrationStep<'_>,
    handle: &str,
) -> ToolResult<bool> {
    lock_history(call, schema, handle).await?;
    let must_be_newest = step.is_undo() && !step.goes_on_from_an_unfinished_run();
    if must_be_newest
        && newest_version(call, schema, handle).await?.as_deref() != Some(step.version)
    {
        return Ok(false);
    }
    let standing = standing_of(call, schema, step.version, handle).await?;
    if standing.as_deref() != step.seen {
        return Ok(false);
    }
    if !step.approval_id.is_empty() {
        claim_approval(call, schema, &step.needed_approval(), handle).await?;
    }
    if !step.is_undo() && step.seen.is_some() {
        let sql = removed_sql(&registry_table(schema), step.version);
        call.engine()
            .run_write(&sql, call.caps(0), &call.principal, Some(handle), false)
            .await?;
    }
    Ok(true)
}

async fn start_outside(
    call: &Call,
    schema: &str,
    step: &MigrationStep<'_>,
    handle: &str,
) -> ToolResult<Option<String>> {
    if !take_the_version(call, schema, step, handle).await? {
        return Ok(None);
    }
    let qualified = registry_table(schema);
    let sql = if step.is_undo() {
        undo_started_sql(&qualified, step.version)
    } else {
        step.record().started_sql(&qualified)
    };
    let engine = call.engine();
    engine
        .run_write(&sql, call.caps(0), &call.principal, Some(handle), false)
        .await?;
    let standing = standing_of(call, schema, step.version, handle).await?;
    engine
        .commit(handle, &call.principal)
        .await
        .map_err(|error| {
            let is_unknown = error.leaves_outcome_unknown();
            let failure = ToolFailure::from(error);
            if !is_unknown {
                return failure;
            }
            failure
                .with_note(format!(
                    "It was the mark that `{}` starts, and no statement of `{}` ran.",
                    step.version, step.file
                ))
                .with_next_calls(as_values([status_call(
                    call,
                    step.directory,
                    "shows whether the version counts as started, with both ways on",
                )]))
        })?;
    Ok(standing)
}

async fn run_inside(
    call: &Call,
    schema: &str,
    step: &MigrationStep<'_>,
    guard: &masking::Guard,
    handle: &str,
) -> ToolResult<StepEnd> {
    if !take_the_version(call, schema, step, handle).await? {
        return Ok(StepEnd::Overtaken);
    }
    let engine = call.engine();
    let principal = call.principal.as_str();
    let caps = call.caps(0);
    let inside = Some(handle);
    for piece in &step.content.pieces {
        match &piece.rows {
            Some(rows) => engine
                .copy_in(&piece.sql, rows.as_bytes(), principal, inside, step.timeout)
                .await
                .map(|_| ()),
            None => engine
                .run_write_with(&piece.sql, caps, principal, inside, false, step.timeout)
                .await
                .map(|_| ()),
        }
        .map_err(|error| guard.shown(error))?;
    }
    let measured = engine
        .run_write(
            &fingerprint_sql(schema),
            call.caps(1),
            principal,
            inside,
            false,
        )
        .await?;
    let fingerprint = change::first_cell_text(&measured).ok_or_else(|| Error::ProtocolFailed {
        detail: "the schema fingerprint could not be read".to_owned(),
    })?;
    let qualified = registry_table(schema);
    if step.is_undo() {
        let sql = closing_sql(
            &qualified,
            step.direction,
            step.version,
            step.seen.unwrap_or_default(),
            &fingerprint,
        );
        if !close_record(call, &sql, inside).await? {
            return Ok(StepEnd::Overtaken);
        }
    } else {
        let sql = step.record().finished_sql(&qualified, &fingerprint);
        engine
            .run_write(&sql, caps, principal, inside, false)
            .await?;
    }
    engine.commit(handle, principal).await?;
    Ok(StepEnd::Done(fingerprint))
}

fn run_step<'a>(
    call: &'a Call,
    schema: &'a str,
    step: &'a MigrationStep<'a>,
    guard: &'a masking::Guard,
) -> BoxFuture<'a, ToolResult<StepEnd>> {
    Box::pin(async move {
        if step.is_in_transaction {
            let handle = call.engine().begin_change(&call.principal).await?;
            let ended = run_inside(call, schema, step, guard, &handle.id).await;
            if !matches!(ended, Ok(StepEnd::Done(_))) {
                change::roll_back_change(call, &handle.id).await;
            }
            return ended;
        }
        let earlier_unfinished = unfinished_indexes(call, schema).await?;
        let handle = call.engine().begin_change(&call.principal).await?;
        match start_outside(call, schema, step, &handle.id).await {
            Ok(Some(standing)) => {
                run_outside(call, schema, step, guard, &standing, &earlier_unfinished).await
            }
            stopped => {
                change::roll_back_change(call, &handle.id).await;
                stopped.map(|_| StepEnd::Overtaken)
            }
        }
    })
}

async fn explained(
    call: &Call,
    schema: &str,
    step: &MigrationStep<'_>,
    failure: ToolFailure,
) -> ToolFailure {
    let sqlstate = failure
        .sqlstate()
        .filter(|_| step.is_in_transaction && failure.changed_nothing());
    let Some(sqlstate) = sqlstate else {
        return failure;
    };
    let history = crate::engine::outside_the_call(history_of(call, schema)).await;
    let is_done_by_another = history.is_ok_and(|history| {
        let state = history.get(step.version).map(RegistryRow::state);
        if step.is_undo() {
            state.is_none()
        } else {
            state.is_some_and(RecordState::is_finished)
        }
    });
    failure.with_note(after_a_rollback(&Rollback {
        version: step.version,
        is_undo: step.is_undo(),
        sqlstate: &sqlstate,
        is_done_by_another,
        has_approval: !step.approval_id.is_empty(),
    }))
}

fn already_applied_answer(
    call: &Call,
    mut answer: ApplyResult,
    recorded: &RegistryRow,
    directory: &str,
) -> Outcome {
    let version = answer.version.clone();
    if recorded.checksum != answer.checksum {
        return Err(Error::ArgumentInvalid {
            argument: "version".to_owned(),
            detail: format!(
                "`{version}` is applied already, and its file was changed after that, so nothing ran; put the new change into a file of its own with pg_migration_create"
            ),
        }
        .into());
    }
    answer.is_applied = true;
    answer.is_in_transaction = recorded.is_in_transaction;
    answer.notes = vec![format!(
        "`{version}` with this checksum is applied already{}, so nothing ran",
        recorded
            .applied_at
            .as_ref()
            .map(|time| format!(" since {time}"))
            .unwrap_or_default()
    )];
    answer.next_calls = next_call(
        call,
        tool_specs::PG_MIGRATION_PLAN.name,
        serde_json::json!({"directory": directory}),
        "see which versions are still pending",
    )
    .into_iter()
    .collect();
    let rendered = answer.render();
    let facts = AuditFacts {
        decision: Some(if answer.dry_run {
            Decision::DryRun
        } else {
            Decision::Allowed
        }),
        ..apply_facts(&answer)
    };
    Ok(ToolOutput::structured(&answer, rendered)?
        .with_facts(facts)
        .into())
}

async fn note_unfinished_indexes(
    call: &Call,
    schema: &str,
    content: &SqlFile,
    answer: &mut ApplyResult,
) {
    let unfinished = match indexes_left_by(call, schema, content, &[]).await {
        Ok(names) => names,
        Err(error) => {
            answer.notes.push(format!(
                "whether an index of the file is invalid could not be read ({error}); pg_indexes_health shows it"
            ));
            return;
        }
    };
    let file_indexes: Vec<&String> = unfinished
        .iter()
        .filter(|name| {
            content
                .statements
                .iter()
                .any(|statement| statement.contains(name.as_str()))
        })
        .collect();
    if file_indexes.is_empty() {
        return;
    }
    answer.check = Some(Check {
        has_passed: false,
        detail: format!(
            "{REGISTRY_TABLE} holds the version, but the file names index(es) that are invalid, so no query uses them: {}",
            file_indexes
                .iter()
                .map(|name| name.as_str())
                .collect::<Vec<_>>()
                .join(", ")
        ),
    });
    answer
        .next_calls
        .extend(file_indexes.iter().filter_map(|name| {
            next_call(
                call,
                tool_specs::PG_INDEX.name,
                serde_json::json!({"operation": "reindex", "name": name, "concurrently": true}),
                "builds the invalid index again",
            )
        }));
}

fn no_such_version(call: &Call, folder: &Folder, version: &str) -> ToolFailure {
    let failure = |detail: String| {
        ToolFailure::from(Error::ArgumentInvalid {
            argument: "version".to_owned(),
            detail,
        })
    };
    let Some(left_out_file) = folder.left_out.get(version) else {
        return failure(format!(
            "no .sql file named `{version}.sql` exists in the directory"
        ));
    };
    let failure = failure(format!("`{version}.sql` {}", left_out_file.reason()));
    if !matches!(left_out_file, LeftOut::TooLarge(_)) {
        return failure;
    }
    failure.with_next_calls(as_values([next_call(
        call,
        tool_specs::PG_RESTORE.name,
        serde_json::json!({"file": format!("{version}.sql"), "dry_run": true}),
        "loads a dump of any size, once the file lies in the backup folder",
    )]))
}

fn older_pending(folder: &Folder, history: &History, version: &str) -> Option<String> {
    let older: Vec<&str> = folder
        .files
        .iter()
        .map(|file| file.version.as_str())
        .filter(|found| *found < version && !history.contains_key(*found))
        .collect();
    if older.is_empty() {
        return None;
    }
    let more = older.len().saturating_sub(MAX_NAMES_IN_NOTE);
    let named = older
        .iter()
        .take(MAX_NAMES_IN_NOTE)
        .copied()
        .collect::<Vec<_>>()
        .join(", ");
    Some(format!(
        "older versions are still pending: {named}{}; any order is allowed, so apply them first when this one builds on them",
        if more > 0 {
            format!(" and {more} more")
        } else {
            String::new()
        }
    ))
}

async fn planned_apply(
    call: &Call,
    schema: &str,
    needed: &NeededApproval<'_>,
    destroyed: Option<String>,
    mut answer: ApplyResult,
) -> Outcome {
    answer.fingerprint = schema_fingerprint(call, schema).await?;
    answer.approval = None;
    answer
        .notes
        .extend(destroyed.map(|reason| format!("this file needs `confirm: true`: {reason}")));
    let is_required = call.settings().require_migration_approval.value;
    if let Some(planned) = planned_approval(call, schema, needed, is_required).await? {
        answer.approval = planned.is_usable.then(|| needed.id.to_owned());
        answer.notes.push(planned.note);
        answer.next_calls.extend(planned.call);
    }
    let rendered = answer.render();
    Ok(ToolOutput::structured(&answer, rendered)?
        .with_facts(apply_facts(&answer))
        .into())
}

async fn finished_apply(
    call: &Call,
    schema: &str,
    mut answer: ApplyResult,
    changed: String,
    directory: &str,
    outside_content: Option<&SqlFile>,
    facts: AuditFacts,
) -> Outcome {
    let version = answer.version.clone();
    answer.is_applied = true;
    answer.changed = Some(changed);
    let probe = change::Probe {
        sql: format!(
            "SELECT checksum::text FROM {} WHERE version = {} AND state = 'applied'",
            registry_table(schema),
            quote_literal(&version)
        ),
        expected: Some(answer.checksum.clone()),
        detail: format!("{REGISTRY_TABLE} holds the version with the checksum of the file"),
    };
    answer.check = Some(change::run_probe(call, &probe, "").await);
    if let Some(content) = outside_content {
        note_unfinished_indexes(call, schema, content, &mut answer).await;
    }
    answer.undo = Some(if answer.has_undo {
        undo_with(
            next_call(
                call,
                tool_specs::PG_MIGRATION_UNDO.name,
                serde_json::json!({"directory": directory, "version": version}),
                "runs the undo file of this migration, as long as it is the last one",
            ),
            "run the undo file",
        )
    } else {
        undo_with(
            None,
            format!(
                "this migration has no undo file; write `{version}{UNDO_SUFFIX}.sql` beside it, and pg_migration_undo runs it"
            ),
        )
    });
    answer.next_calls.extend(status_call(
        call,
        directory,
        "see which versions are applied and which are pending",
    ));
    let rendered = answer.render();
    Ok(ToolOutput::structured(&answer, rendered)?
        .with_facts(facts)
        .into())
}

async fn mark_applied(
    call: &Call,
    schema: &str,
    recorded: &RegistryRow,
    mut answer: ApplyResult,
    content: &SqlFile,
    directory: &str,
) -> Outcome {
    let version = answer.version.clone();
    if recorded.checksum != answer.checksum {
        return Err(Error::ArgumentInvalid {
            argument: UNFINISHED.to_owned(),
            detail: format!(
                "the file of `{version}` was changed after its run began, so what is there cannot be recorded as this file; put the old text back, or send `unfinished: {RUN_AGAIN}`"
            ),
        }
        .into());
    }
    if answer.dry_run {
        answer.fingerprint = schema_fingerprint(call, schema).await?;
        answer.approval = None;
        answer.notes.push(format!(
            "`unfinished: {MARK_APPLIED}` runs no statement of the file and completes the record of `{version}`"
        ));
        let rendered = answer.render();
        return Ok(ToolOutput::structured(&answer, rendered)?
            .with_facts(apply_facts(&answer))
            .into());
    }
    let closed =
        close_outside(call, schema, Direction::Apply, &version, &recorded.standing).await?;
    let Some(fingerprint) = closed else {
        return Err(changed_meanwhile(
            call,
            directory,
            &version,
            "nothing was recorded",
        ));
    };
    answer.fingerprint = fingerprint;
    answer.is_in_transaction = recorded.is_in_transaction;
    let facts = AuditFacts {
        operation: Some(MARK_APPLIED.to_owned()),
        ..apply_facts(&answer)
    };
    let changed =
        format!("completed the record of the migration {version}; no statement of its file ran");
    finished_apply(
        call,
        schema,
        answer,
        changed,
        directory,
        Some(content),
        facts,
    )
    .await
}

async fn after_another_call(
    call: &Call,
    schema: &str,
    answer: ApplyResult,
    directory: &str,
) -> Outcome {
    let history = history_of(call, schema).await?;
    match history.get(&answer.version) {
        Some(recorded) if recorded.state().is_finished() => {
            already_applied_answer(call, answer, recorded, directory)
        }
        Some(recorded) => Err(unfinished_failure(
            call,
            directory,
            &answer.version,
            recorded,
        )),
        None => Err(changed_meanwhile(
            call,
            directory,
            &answer.version,
            "nothing ran",
        )),
    }
}

async fn apply_step(
    call: &Call,
    schema: &str,
    step: &MigrationStep<'_>,
    statements: &[Classification],
    guard: &masking::Guard,
    mut answer: ApplyResult,
) -> Outcome {
    refuse_cascades_beyond_the_limit(call, statements).await?;
    ensure_registry(call, tool_specs::PG_MIGRATION_APPLY.name, schema).await?;
    if !step.approval_id.is_empty() {
        verify_approval(call, schema, &step.needed_approval()).await?;
    }
    let facts = AuditFacts {
        relations: touched_relations(statements),
        ..apply_facts(&answer)
    };
    let fingerprint = match run_step(call, schema, step, guard).await {
        Ok(StepEnd::Done(fingerprint)) => fingerprint,
        Ok(StepEnd::Overtaken) => {
            return after_another_call(call, schema, answer, step.directory).await;
        }
        Err(failure) => {
            let failure = explained(call, schema, step, failure).await;
            return Err(failure.with_facts(facts));
        }
    };
    answer.fingerprint = fingerprint;
    let changed = format!(
        "applied the migration {} with {} statement(s)",
        step.version,
        statements.len()
    );
    finished_apply(
        call,
        schema,
        answer,
        changed,
        step.directory,
        (!step.is_in_transaction).then_some(step.content),
        facts,
    )
    .await
}

fn required_version<'a>(
    call: &Call,
    folder: &'a Folder,
    version: &str,
) -> ToolResult<&'a MigrationFile> {
    if version.is_empty() {
        return Err(Error::ArgumentInvalid {
            argument: "version".to_owned(),
            detail: "a migration version is required".to_owned(),
        }
        .into());
    }
    folder
        .files
        .iter()
        .find(|file| file.version == version)
        .ok_or_else(|| no_such_version(call, folder, version))
}

pub fn migration_apply(call: Call, args: ApplyArgs) -> BoxFuture<'static, Outcome> {
    Box::pin(async move {
        let directory = migration_directory(&args.directory)?;
        let choice = cut_off_choice(&args.unfinished, MARK_APPLIED)?;
        let folder = read_folder(&directory).await?;
        let version = args.version.trim();
        let file = required_version(&call, &folder, version)?;
        let file_name = format!("{version}.sql");
        let (content, statements) = read_off_the_runtime(&file_name, &file.text).await?;
        authorize_statements(&call, &file_name, &statements).await?;
        let is_in_transaction = runs_in_transaction(&file_name, &statements)?;
        let schema = call.settings().schema.value.clone();
        let approval_id = args.approval_id.trim();
        let guard = masking::guard_file(&call, &content.statements).await?;
        let mut answer = ApplyResult {
            version: version.to_owned(),
            checksum: file.checksum.clone(),
            fingerprint: String::new(),
            statement_kinds: statement_kinds(&statements),
            is_applied: false,
            dry_run: args.dry_run,
            approval: Some(approval_id.to_owned()).filter(|id| !id.is_empty()),
            is_in_transaction,
            has_undo: file.undo.is_some(),
            changed: None,
            check: None,
            undo: None,
            next_calls: Vec::new(),
            notes: guard.copy_notes(),
        };
        let shown_directory = directory.display().to_string();
        let history = history_of(&call, &schema).await?;
        let recorded = history.get(version);
        match recorded {
            Some(recorded) if recorded.state().is_finished() => {
                answer.fingerprint = schema_fingerprint(&call, &schema).await?;
                return already_applied_answer(&call, answer, recorded, &shown_directory);
            }
            Some(recorded) if choice == CutOff::MarkOnly => {
                return mark_applied(&call, &schema, recorded, answer, &content, &shown_directory)
                    .await;
            }
            Some(recorded) if choice == CutOff::Unsaid && !args.dry_run => {
                return Err(unfinished_failure(
                    &call,
                    &shown_directory,
                    version,
                    recorded,
                ));
            }
            Some(recorded) if choice == CutOff::Unsaid => {
                let state = recorded.state();
                answer.notes.push(unfinished_text(
                    version,
                    state,
                    recorded.started_at.as_deref(),
                ));
                answer.next_calls.extend(
                    unfinished_calls(&call, &shown_directory, version, state)
                        .into_iter()
                        .flatten(),
                );
            }
            None if choice == CutOff::MarkOnly => {
                return Err(nothing_unfinished(version, MARK_APPLIED));
            }
            Some(_) | None => {}
        }
        answer
            .notes
            .extend(older_pending(&folder, &history, version));
        let step = MigrationStep {
            direction: Direction::Apply,
            version,
            subject: version,
            file: &file_name,
            checksum: &file.checksum,
            content: &content,
            is_in_transaction,
            timeout: timeout_of(args.timeout_seconds),
            approval_id,
            seen: recorded.map(|row| row.standing.as_str()),
            directory: &shown_directory,
        };
        let destroyed = destructive_reasons(&statements);
        if args.dry_run {
            return planned_apply(&call, &schema, &step.needed_approval(), destroyed, answer).await;
        }
        ask_for_the_approval(
            &call,
            tool_specs::PG_MIGRATION_APPLY.name,
            &step.needed_approval(),
        )?;
        if let Some(reason) = destroyed.filter(|_| !args.confirm) {
            return Err(Error::ConfirmationRequired {
                operation: tool_specs::PG_MIGRATION_APPLY.name.to_owned(),
                reason: format!("in `{file_name}`: {reason}"),
                accepts_dry_run: true,
            }
            .into());
        }
        apply_step(&call, &schema, &step, &statements, &guard, answer).await
    })
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct UndoArgs {
    #[schemars(
        description = "Absolute path to the directory that holds the .sql migration files."
    )]
    pub directory: String,
    #[serde(default)]
    #[schemars(
        description = "The version to go back to; it stays applied. Empty undoes the last migration only."
    )]
    pub to_version: String,
    #[serde(default)]
    #[schemars(
        description = "The version to undo; nothing runs when it is not the last applied one. Empty takes the last."
    )]
    pub version: String,
    #[serde(default)]
    #[schemars(
        description = "An approval id from pg_approval with the subject `undo VERSION` and the checksum of the undo file. It covers one version."
    )]
    pub approval_id: String,
    #[serde(default)]
    #[schemars(description = "List what would run without changing the database.")]
    pub dry_run: bool,
    #[serde(default)]
    #[schemars(
        description = "Needed when an undo file drops or destroys something, or holds a DO block or a CALL."
    )]
    pub confirm: bool,
    #[serde(default)]
    #[schemars(
        description = "Only for a version that pg_migration_status shows as unfinished: `run_again` runs its undo file from the start, and `mark_undone` runs nothing and takes it out of the history, when all of it is undone."
    )]
    pub unfinished: String,
    #[serde(default = "default_timeout")]
    #[schemars(description = "Seconds before a statement is cancelled (default 3600).")]
    pub timeout_seconds: u64,
}

fn check_pinned(applied_versions: &[String], version: &str) -> Result<()> {
    if version.is_empty()
        || applied_versions
            .first()
            .is_some_and(|newest| newest == version)
    {
        return Ok(());
    }
    let detail = match applied_versions.iter().position(|found| found == version) {
        Some(place) => format!(
            "`{version}` is not the last applied version, so nothing ran; applied after it, newest first: {}. Undo those first",
            applied_versions
                .iter()
                .take(place)
                .map(String::as_str)
                .collect::<Vec<_>>()
                .join(", ")
        ),
        None => format!(
            "`{version}` is not applied in this schema, so nothing ran; when this call is a repeat, the first one undid it"
        ),
    };
    Err(Error::ArgumentInvalid {
        argument: "version".to_owned(),
        detail,
    })
}

fn undo_targets(
    history: &History,
    applied_versions: &[String],
    version: &str,
    to_version: &str,
) -> Result<Vec<String>> {
    let is_unfinished = history
        .get(version)
        .is_some_and(|row| !row.state().is_finished());
    if is_unfinished && to_version.is_empty() {
        return Ok(vec![version.to_owned()]);
    }
    check_pinned(applied_versions, version)?;
    versions_to_undo(applied_versions, to_version)
}

fn previous_of<'a>(
    applied_versions: &'a [String],
    version: &str,
    already_undone: usize,
) -> Option<&'a str> {
    let place = applied_versions.iter().position(|found| found == version)?;
    if place != already_undone {
        return None;
    }
    applied_versions
        .get(place.saturating_add(1))
        .map(String::as_str)
}

fn versions_to_undo(applied_versions: &[String], to_version: &str) -> Result<Vec<String>> {
    if applied_versions.is_empty() {
        return Err(Error::ArgumentInvalid {
            argument: "directory".to_owned(),
            detail: "no migration is applied in this schema, so there is nothing to undo"
                .to_owned(),
        });
    }
    if to_version.is_empty() {
        return Ok(applied_versions.iter().take(1).cloned().collect());
    }
    let index = applied_versions
        .iter()
        .position(|version| version == to_version)
        .ok_or_else(|| Error::ArgumentInvalid {
            argument: "to_version".to_owned(),
            detail: format!(
                "`{to_version}` is not applied in this schema; applied, newest first: {}",
                applied_versions.join(", ")
            ),
        })?;
    if index == 0 {
        return Err(Error::ArgumentInvalid {
            argument: "to_version".to_owned(),
            detail: format!(
                "`{to_version}` is the last applied version, so nothing comes after it"
            ),
        });
    }
    Ok(applied_versions.iter().take(index).cloned().collect())
}

struct UndoStep {
    version: String,
    file: UndoFile,
    content: SqlFile,
    statements: Vec<Classification>,
    is_in_transaction: bool,
}

async fn undo_steps(
    call: &Call,
    folder: &Folder,
    versions: &[String],
) -> ToolResult<Vec<UndoStep>> {
    let mut steps = Vec::new();
    let mut missing_files = Vec::new();
    for version in versions {
        match folder.undo_of(version).cloned() {
            Some(file) => {
                let (content, statements) = read_off_the_runtime(&file.name, &file.text).await?;
                authorize_statements(call, &file.name, &statements).await?;
                refuse_cascades_beyond_the_limit(call, &statements).await?;
                steps.push(UndoStep {
                    version: version.clone(),
                    is_in_transaction: runs_in_transaction(&file.name, &statements)?,
                    file,
                    content,
                    statements,
                });
            }
            None => missing_files.push(folder.missing_undo_reason(version)),
        }
    }
    if missing_files.is_empty() {
        return Ok(steps);
    }
    Err(Error::ArgumentInvalid {
        argument: "directory".to_owned(),
        detail: format!(
            "nothing ran, because an undo file cannot be used: {}. Then send the call again",
            missing_files.join("; ")
        ),
    }
    .into())
}

struct UndoPlace<'a> {
    previous: Option<&'a str>,
    seen: Option<&'a str>,
    directory: &'a str,
}

async fn undo_one(
    call: &Call,
    schema: &str,
    undo_step: &UndoStep,
    place: &UndoPlace<'_>,
    args: &UndoArgs,
) -> ToolResult<()> {
    let subject = undo_subject(&undo_step.version);
    let step = MigrationStep {
        direction: Direction::Undo {
            previous: place.previous,
        },
        version: &undo_step.version,
        subject: &subject,
        file: &undo_step.file.name,
        checksum: &undo_step.file.checksum,
        content: &undo_step.content,
        is_in_transaction: undo_step.is_in_transaction,
        timeout: timeout_of(args.timeout_seconds),
        approval_id: args.approval_id.trim(),
        seen: place.seen,
        directory: place.directory,
    };
    if !step.approval_id.is_empty() {
        verify_approval(call, schema, &step.needed_approval()).await?;
    }
    let guard = masking::guard_file(call, &undo_step.content.statements).await?;
    match run_step(call, schema, &step, &guard).await {
        Ok(StepEnd::Done(_)) => Ok(()),
        Ok(StepEnd::Overtaken) => Err(changed_meanwhile(
            call,
            place.directory,
            &undo_step.version,
            &format!("nothing of `{}` took effect", undo_step.file.name),
        )),
        Err(failure) => Err(explained(call, schema, &step, failure).await),
    }
}

fn undo_subject(version: &str) -> String {
    format!("undo {version}")
}

fn undo_facts(versions: &[String], checksum: Option<&String>, decision: Decision) -> AuditFacts {
    AuditFacts {
        operation: Some("undo".to_owned()),
        statement_class: Some("ddl".to_owned()),
        statement_hash: checksum.cloned(),
        statement: Some(crate::shape::cut_graphemes(
            &format!("undo migration {}", versions.join(", ")),
            crate::audit::SHORT_STATEMENT_CAP,
        )),
        decision: Some(decision),
        ..AuditFacts::default()
    }
}

fn undone_answer(
    call: &Call,
    versions: &[String],
    directory: &str,
    changed: String,
    statements: Vec<String>,
    check: Check,
) -> Change {
    let oldest = versions.last().cloned().unwrap_or_default();
    Change {
        operation: "undo".to_owned(),
        changed,
        statements,
        check,
        undo: undo_with(
            next_call(
                call,
                tool_specs::PG_MIGRATION_APPLY.name,
                serde_json::json!({"directory": directory, "version": oldest}),
                "applies the oldest undone version again",
            ),
            "apply the versions again, oldest first; rows that an undo file deleted stay gone",
        ),
        next_calls: status_call(call, directory, "see which versions are applied now")
            .into_iter()
            .collect(),
        notes: Vec::new(),
        details: rmcp::model::JsonObject::new(),
        notice: UNTRUSTED_NOTICE,
    }
}

async fn undone_check(call: &Call, schema: &str, versions: &[String]) -> Check {
    let names: Vec<String> = versions
        .iter()
        .map(|version| quote_literal(version))
        .collect();
    let probe = change::Probe {
        sql: format!(
            "SELECT count(*)::text FROM {} WHERE version = ANY (ARRAY[{}]::text[])",
            registry_table(schema),
            names.join(", ")
        ),
        expected: Some("0".to_owned()),
        detail: format!("{REGISTRY_TABLE} no longer holds the undone versions"),
    };
    change::run_probe(call, &probe, "").await
}

fn undone_outcome(done: &Change, facts: AuditFacts) -> Outcome {
    Ok(ToolOutput::structured(done, done.render())?
        .with_facts(facts)
        .into())
}

async fn mark_undone(
    call: &Call,
    schema: &str,
    directory: &str,
    version: &str,
    standing: &str,
    previous: Option<&str>,
) -> Outcome {
    let closed = close_outside(
        call,
        schema,
        Direction::Undo { previous },
        version,
        standing,
    )
    .await?;
    if closed.is_none() {
        return Err(changed_meanwhile(
            call,
            directory,
            version,
            "nothing was taken out",
        ));
    }
    let versions = [version.to_owned()];
    let check = undone_check(call, schema, &versions).await;
    let done = undone_answer(
        call,
        &versions,
        directory,
        format!("took {version} out of the history; no statement of its undo file ran"),
        Vec::new(),
        check,
    );
    let facts = AuditFacts {
        operation: Some(MARK_UNDONE.to_owned()),
        ..undo_facts(&versions, None, Decision::Allowed)
    };
    undone_outcome(&done, facts)
}

fn planned_mark(schema: &str, version: &str) -> Outcome {
    let sql = removed_sql(&registry_table(schema), version);
    let shown = verify(&sql, &["DeleteStmt"])?;
    Ok(match super::write::dry_run_reply(&sql, &shown)? {
        Reply::Output(output) => output
            .with_facts(undo_facts(&[version.to_owned()], None, Decision::DryRun))
            .into(),
        other => other,
    })
}

fn remark_with(note: String, call: Option<TypedCall>) -> Remark {
    let remark = Remark::new(note);
    match call {
        Some(call) => remark.with_next_call(NoticeCall::new(
            &call.tool,
            &serde_json::Value::Object(call.arguments),
            call.reason,
        )),
        None => remark,
    }
}

async fn planned_undo_remarks(
    call: &Call,
    schema: &str,
    undo_steps: &[UndoStep],
    history: &History,
    args: &UndoArgs,
    directory: &str,
) -> Result<Vec<Remark>> {
    let mut remarks = Vec::new();
    for undo_step in undo_steps {
        remarks.push(Remark::new(format!(
            "`{}` has the checksum `{}`",
            undo_step.file.name, undo_step.file.checksum
        )));
        let unfinished = history
            .get(&undo_step.version)
            .filter(|row| !row.state().is_finished() && args.unfinished.trim().is_empty());
        if let Some(recorded) = unfinished {
            let state = recorded.state();
            remarks.push(Remark::new(unfinished_text(
                &undo_step.version,
                state,
                recorded.started_at.as_deref(),
            )));
            remarks.extend(
                unfinished_calls(call, directory, &undo_step.version, state)
                    .into_iter()
                    .flatten()
                    .map(|typed| remark_with(String::new(), Some(typed))),
            );
        }
    }
    let is_required = call.settings().require_migration_approval.value;
    if let Some(first) = undo_steps.first() {
        let subject = undo_subject(&first.version);
        let needed = NeededApproval {
            id: args.approval_id.trim(),
            subject: &subject,
            file: &first.file.name,
            checksum: &first.file.checksum,
        };
        let planned = planned_approval(call, schema, &needed, is_required).await?;
        remarks.extend(planned.map(|PlannedApproval { note, call, .. }| remark_with(note, call)));
    }
    if is_required && undo_steps.len() > 1 {
        remarks.push(Remark::new(
            "the operator set require_migration_approval, and one approval covers one version, so the real calls undo one version each",
        ));
    }
    Ok(remarks)
}

fn planned_undo(
    undo_steps: &[UndoStep],
    destroyed_reasons: &[String],
    facts: AuditFacts,
    remarks: Vec<Remark>,
) -> Outcome {
    let shown_files: Vec<String> = undo_steps
        .iter()
        .map(|undo_step| shown_file(&undo_step.statements, &undo_step.file.text))
        .collect();
    let first = undo_steps
        .first()
        .and_then(|undo_step| undo_step.statements.first())
        .ok_or_else(|| Error::ProtocolFailed {
            detail: "no undo file was found".to_owned(),
        })?;
    let shown = Classification {
        destructive_reason: Some(destroyed_reasons.join("; ")).filter(|reason| !reason.is_empty()),
        ..first.clone()
    };
    match super::write::dry_run_reply(&shown_files.join("\n"), &shown)? {
        Reply::Output(output) => {
            let mut output = output.with_facts(facts);
            output.remarks.extend(remarks);
            Ok(output.into())
        }
        other => Ok(other),
    }
}

fn stopped_undo(
    call: &Call,
    failure: ToolFailure,
    done_versions: &[String],
    directory: &str,
) -> ToolFailure {
    if done_versions.is_empty() {
        return failure;
    }
    let done = done_versions.join(", ");
    tracing::warn!(undone = %done, "an undo stopped after its first steps");
    let mut calls = failure.next_calls().to_vec();
    calls.extend(as_values([status_call(
        call,
        directory,
        format!("{done} are undone, and the next one failed; see where the history stands"),
    )]));
    failure
        .with_changes_left()
        .with_note(format!("Undone before that, and they stay undone: {done}."))
        .with_next_calls(calls)
}

fn check_undo_choice(
    call: &Call,
    history: &History,
    versions: &[String],
    choice: CutOff,
    directory: &str,
    is_dry_run: bool,
) -> ToolResult<()> {
    let unfinished = versions.iter().find_map(|version| {
        history
            .get(version)
            .filter(|row| !row.state().is_finished())
            .map(|row| (version, row))
    });
    let newest = versions.first().map(String::as_str).unwrap_or_default();
    match (unfinished, choice) {
        (Some((version, recorded)), CutOff::Unsaid) if !is_dry_run => {
            Err(unfinished_failure(call, directory, version, recorded))
        }
        (None, CutOff::MarkOnly) => Err(nothing_unfinished(newest, MARK_UNDONE)),
        (Some((version, _)), CutOff::MarkOnly) if versions.len() > 1 => {
            Err(Error::ArgumentInvalid {
                argument: UNFINISHED.to_owned(),
                detail: format!(
                    "`{MARK_UNDONE}` closes one version, so name `{version}` as `version` and leave `to_version` empty"
                ),
            }
            .into())
        }
        _ => Ok(()),
    }
}

fn check_undo_approval(call: &Call, undo_steps: &[UndoStep], args: &UndoArgs) -> ToolResult<()> {
    let Some(first) = undo_steps.first() else {
        return Ok(());
    };
    if call.settings().require_migration_approval.value && undo_steps.len() > 1 {
        return Err(Error::ArgumentInvalid {
            argument: "to_version".to_owned(),
            detail: format!(
                "the operator set require_migration_approval, and one approval covers one version, so nothing ran; undo `{}` first, with it as `version` and `to_version` empty",
                first.version
            ),
        }
        .into());
    }
    let subject = undo_subject(&first.version);
    ask_for_the_approval(
        call,
        tool_specs::PG_MIGRATION_UNDO.name,
        &NeededApproval {
            id: args.approval_id.trim(),
            subject: &subject,
            file: &first.file.name,
            checksum: &first.file.checksum,
        },
    )
}

fn check_undo_confirmation(args: &UndoArgs, version: &str, reasons: &[String]) -> ToolResult<()> {
    if args.confirm || reasons.is_empty() {
        return Ok(());
    }
    let failure = ToolFailure::from(Error::ConfirmationRequired {
        operation: tool_specs::PG_MIGRATION_UNDO.name.to_owned(),
        reason: reasons.join("; "),
        accepts_dry_run: true,
    });
    Err(if args.version.trim().is_empty() {
        failure.with_note(format!(
            "Send `version: {version}` with it, so that no other version is undone when the history changes before that."
        ))
    } else {
        failure
    })
}

pub fn migration_undo(call: Call, args: UndoArgs) -> BoxFuture<'static, Outcome> {
    Box::pin(async move {
        let directory = migration_directory(&args.directory)?;
        let choice = cut_off_choice(&args.unfinished, MARK_UNDONE)?;
        let shown_directory = directory.display().to_string();
        let folder = read_folder(&directory).await?;
        let schema = call.settings().schema.value.clone();
        let history = history_of(&call, &schema).await?;
        let applied = newest_first(&history);
        let versions = undo_targets(
            &history,
            &applied,
            args.version.trim(),
            args.to_version.trim(),
        )
        .map_err(|error| {
            ToolFailure::from(error).with_next_calls(as_values([status_call(
                &call,
                &shown_directory,
                "see which versions are applied",
            )]))
        })?;
        check_undo_choice(
            &call,
            &history,
            &versions,
            choice,
            &shown_directory,
            args.dry_run,
        )?;
        let seen = |version: &str| history.get(version).map(|row| row.standing.as_str());
        if choice == CutOff::MarkOnly {
            let version = versions.first().map(String::as_str).unwrap_or_default();
            if args.dry_run {
                return planned_mark(&schema, version);
            }
            return mark_undone(
                &call,
                &schema,
                &shown_directory,
                version,
                seen(version).unwrap_or_default(),
                previous_of(&applied, version, 0),
            )
            .await;
        }
        let undo_steps = undo_steps(&call, &folder, &versions).await?;
        let checksum = undo_steps.first().map(|undo_step| &undo_step.file.checksum);
        let destroyed_reasons: Vec<String> = undo_steps
            .iter()
            .filter_map(|undo_step| {
                destructive_reasons(&undo_step.statements)
                    .map(|reason| format!("in `{}`: {reason}", undo_step.file.name))
            })
            .collect();
        if args.dry_run {
            let remarks = planned_undo_remarks(
                &call,
                &schema,
                &undo_steps,
                &history,
                &args,
                &shown_directory,
            )
            .await?;
            let facts = undo_facts(&versions, checksum, Decision::DryRun);
            return planned_undo(&undo_steps, &destroyed_reasons, facts, remarks);
        }
        check_undo_approval(&call, &undo_steps, &args)?;
        let newest = versions.first().map(String::as_str).unwrap_or_default();
        check_undo_confirmation(&args, newest, &destroyed_reasons)?;
        ensure_registry(&call, tool_specs::PG_MIGRATION_UNDO.name, &schema).await?;
        for (index, undo_step) in undo_steps.iter().enumerate() {
            let place = UndoPlace {
                previous: previous_of(&applied, &undo_step.version, index),
                seen: seen(&undo_step.version),
                directory: &shown_directory,
            };
            let ended = undo_one(&call, &schema, undo_step, &place, &args).await;
            if let Err(failure) = ended {
                let attempted = index.saturating_add(1);
                let facts = AuditFacts {
                    relations: undo_steps
                        .iter()
                        .take(attempted)
                        .flat_map(|undo_step| touched_relations(&undo_step.statements))
                        .collect(),
                    ..undo_facts(
                        versions.get(..attempted).unwrap_or(&versions),
                        Some(&undo_step.file.checksum),
                        Decision::ConfirmedArgument,
                    )
                };
                let done_versions = versions.get(..index).unwrap_or_default();
                return Err(
                    stopped_undo(&call, failure, done_versions, &shown_directory).with_facts(facts),
                );
            }
        }
        let check = undone_check(&call, &schema, &versions).await;
        let done = undone_answer(
            &call,
            &versions,
            &shown_directory,
            format!("undid {}", versions.join(", ")),
            undo_steps
                .iter()
                .map(|undo_step| undo_step.file.name.clone())
                .collect(),
            check,
        );
        let facts = AuditFacts {
            relations: undo_steps
                .iter()
                .flat_map(|undo_step| touched_relations(&undo_step.statements))
                .collect(),
            ..undo_facts(&versions, checksum, Decision::ConfirmedArgument)
        };
        undone_outcome(&done, facts)
    })
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct CreateArgs {
    #[schemars(
        description = "Absolute path to the directory of the migration files; it is made when it is missing."
    )]
    pub directory: String,
    #[schemars(description = "What the migration does, in a few words, such as add orders table.")]
    pub name: String,
    #[serde(default)]
    #[schemars(description = "The SQL of the migration. Empty writes a file to fill in.")]
    pub sql: String,
    #[serde(default)]
    #[schemars(description = "The SQL that undoes it, for the undo file.")]
    pub undo_sql: String,
    #[serde(default)]
    #[schemars(description = "Write an undo file to fill in when undo_sql is empty.")]
    pub with_undo: bool,
    #[serde(default)]
    #[schemars(description = "Show the file names and problems without writing.")]
    pub dry_run: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, JsonSchema)]
pub struct CreatedMigration {
    pub version: String,
    pub file: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub undo_file: Option<String>,
    pub checksum: String,
    pub statement_kinds: Vec<String>,
    pub is_written: bool,
    pub dry_run: bool,
    #[serde(rename = "nextCalls", skip_serializing_if = "Vec::is_empty")]
    pub next_calls: Vec<TypedCall>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub notes: Vec<String>,
}

fn file_name_words(name: &str) -> Result<String> {
    let words: Vec<String> = name
        .split(|character: char| !character.is_ascii_alphanumeric())
        .filter(|word| !word.is_empty())
        .map(str::to_ascii_lowercase)
        .collect();
    if words.is_empty() {
        return Err(Error::ArgumentInvalid {
            argument: "name".to_owned(),
            detail: "say in a few plain words what the migration does".to_owned(),
        });
    }
    Ok(words.join("_").chars().take(80).collect())
}

fn leading_digits(version: &str) -> &str {
    let end = version
        .find(|character: char| !character.is_ascii_digit())
        .unwrap_or(version.len());
    version.get(..end).unwrap_or_default()
}

fn next_number(versions: &[&str], timestamp: &str) -> String {
    let last = versions
        .iter()
        .map(|version| leading_digits(version))
        .filter(|digits| !digits.is_empty())
        .max_by_key(|digits| digits.parse::<u64>().unwrap_or(0));
    match last {
        None => format!("{:0width$}", 1, width = FIRST_NUMBER_DIGITS),
        Some(digits) if digits.len() == TIMESTAMP_DIGITS && digits < timestamp => {
            timestamp.to_owned()
        }
        Some(digits) => {
            let next = digits.parse::<u64>().unwrap_or(0).saturating_add(1);
            format!("{next:0width$}", width = digits.len())
        }
    }
}

fn utc_timestamp() -> String {
    let now = time::OffsetDateTime::now_utc();
    format!(
        "{:04}{:02}{:02}{:02}{:02}{:02}",
        now.year(),
        u8::from(now.month()),
        now.day(),
        now.hour(),
        now.minute(),
        now.second()
    )
}

fn make_directory(path: &Path) -> std::io::Result<()> {
    let mut builder = std::fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt as _;
        builder.mode(0o755);
    }
    builder.create(path)
}

fn taken_name(error: Error, file: &str) -> Error {
    match error {
        Error::ConfigUnwritable { source, .. }
            if source.kind() == std::io::ErrorKind::AlreadyExists =>
        {
            Error::ArgumentInvalid {
                argument: "name".to_owned(),
                detail: format!(
                    "another call wrote the files of `{file}` a moment ago, so nothing was written; send the call again, and it takes the next number"
                ),
            }
        }
        other => other,
    }
}

async fn checked_text(call: &Call, file: &str, text: &str) -> Result<Vec<String>> {
    let (_, statements) = read_off_the_runtime(file, text).await?;
    authorize_statements(call, file, &statements).await?;
    runs_in_transaction(file, &statements)?;
    Ok(statement_kinds(&statements))
}

fn with_line_end(text: &str) -> String {
    format!("{}\n", text.trim_end())
}

pub fn migration_create(call: Call, args: CreateArgs) -> BoxFuture<'static, Outcome> {
    Box::pin(async move {
        let given = PathBuf::from(args.directory.trim());
        if given.is_absolute() && !given.exists() && !args.dry_run {
            make_directory(&given).map_err(|source| Error::ConfigUnwritable {
                path: given.clone(),
                source,
            })?;
        }
        let is_new_directory = given.is_absolute() && !given.exists();
        let (directory, folder) = if is_new_directory {
            (given, Folder::default())
        } else {
            let directory = migration_directory(&args.directory)?;
            let folder = read_folder(&directory).await?;
            (directory, folder)
        };
        let versions = folder.versions();
        let version = format!(
            "{}_{}",
            next_number(&versions, &utc_timestamp()),
            file_name_words(&args.name)?
        );
        let file = format!("{version}.sql");
        let undo_file = (args.with_undo || !args.undo_sql.trim().is_empty())
            .then(|| format!("{version}{UNDO_SUFFIX}.sql"));
        let mut notes = Vec::new();
        let mut kinds = Vec::new();
        let text = if args.sql.trim().is_empty() {
            notes.push(format!(
                "`{file}` holds no statement yet; write the change into it"
            ));
            format!("-- {}\n", args.name.trim().replace(['\n', '\r'], " "))
        } else {
            match checked_text(&call, &file, &args.sql).await {
                Ok(found) => kinds = found,
                Err(error) => notes.push(format!("pg_migration_apply would refuse it: {error}")),
            }
            with_line_end(&args.sql)
        };
        let undo_text = undo_file.as_ref().map(|name| (name, args.undo_sql.trim()));
        let undo_text = match undo_text {
            Some((name, "")) => {
                notes.push(format!(
                    "`{name}` holds no statement yet; write what undoes the change into it"
                ));
                Some(format!(
                    "-- undo: {}\n",
                    args.name.trim().replace(['\n', '\r'], " ")
                ))
            }
            Some((name, sql)) => {
                if let Err(error) = checked_text(&call, name, sql).await {
                    notes.push(format!("pg_migration_undo would refuse it: {error}"));
                }
                Some(with_line_end(sql))
            }
            None => None,
        };
        if !args.dry_run {
            let files: Vec<(String, String)> = undo_file
                .iter()
                .cloned()
                .zip(undo_text)
                .chain([(file.clone(), text.clone())])
                .collect();
            let place = directory.clone();
            super::off_the_runtime(move || new_files::write_together(&place, &files))
                .await?
                .map_err(|error| taken_name(error, &file))?;
        }
        let shown_directory = directory.display().to_string();
        let created = CreatedMigration {
            checksum: sha256_hex(text.as_bytes()),
            next_calls: next_call(
                &call,
                tool_specs::PG_MIGRATION_APPLY.name,
                serde_json::json!({"directory": shown_directory, "version": version, "dry_run": true}),
                "see its statements, its undo file, and its approval; nothing runs, so a name that does not exist shows only when it is applied",
            )
            .into_iter()
            .collect(),
            version,
            file: directory.join(&file).display().to_string(),
            undo_file: undo_file.map(|name| directory.join(name).display().to_string()),
            statement_kinds: kinds,
            is_written: !args.dry_run,
            dry_run: args.dry_run,
            notes,
        };
        let mut rendered = format!(
            "{}{}\n",
            if args.dry_run { "dry run: " } else { "wrote " },
            created.file
        );
        if let Some(undo) = &created.undo_file {
            rendered.push_str(&format!("undo file: {undo}\n"));
        }
        for note in &created.notes {
            rendered.push_str(&format!("note: {note}\n"));
        }
        let facts = AuditFacts {
            operation: Some("create".to_owned()),
            statement_hash: Some(created.checksum.clone()),
            statement: Some(crate::shape::cut_graphemes(
                &format!("migration file {file}"),
                crate::audit::SHORT_STATEMENT_CAP,
            )),
            decision: args.dry_run.then_some(Decision::DryRun),
            ..AuditFacts::default()
        };
        let outcome = Ok(ToolOutput::structured(&created, rendered)?
            .with_facts(facts)
            .into());
        let is_there = Path::new(&created.file).is_file();
        let added_report = AddedReport::new(
            format!("started the migration {}", created.version),
            change::known_check(is_there, "the file is on the disk"),
            change::no_undo(
                "it changed nothing in the database; delete the file as long as it is not applied",
            ),
        );
        change::add_report(&call, outcome, "", added_report).await
    })
}

fn drift_note(note: Option<String>, unfinished: &[String]) -> Option<String> {
    if unfinished.is_empty() {
        return note;
    }
    Some(format!(
        "{} never finished, so the schema can hold a part of it, which counts as drift; settle that first",
        unfinished.join(", ")
    ))
}

pub fn migration_drift(call: Call, args: DriftArgs) -> BoxFuture<'static, Outcome> {
    Box::pin(async move {
        let directory = migration_directory(&args.directory)?;
        let checked_files = read_folder(&directory).await?.files.len() as u64;
        let schema = call.settings().schema.value.clone();
        let live_fingerprint = schema_fingerprint(&call, &schema).await?;
        let mut recorded_version = None;
        let mut recorded_fingerprint = None;
        let mut unfinished = Vec::new();
        if registry_exists(&call, &schema).await? {
            unfinished = read_registry(&call, &schema)
                .await?
                .into_iter()
                .filter(|(_, row)| !row.state().is_finished())
                .map(|(version, _)| version)
                .collect();
            let rows = call
                .engine()
                .catalog_rows(&newest_finished_sql(&schema), &[])
                .await?;
            if let Some(row) = rows.first() {
                recorded_version = Some(super::catalog::read_column::<String>(row, 0)?);
                recorded_fingerprint = Some(super::catalog::read_column::<String>(row, 1)?);
            }
        }
        let is_comparable = recorded_fingerprint
            .as_deref()
            .is_none_or(|recorded| form_of(recorded) == form_of(&live_fingerprint));
        let drifted = is_comparable
            && recorded_fingerprint
                .as_deref()
                .is_some_and(|recorded| recorded != live_fingerprint.as_str());
        let note = (!is_comparable).then(|| {
            "the recorded fingerprint was made in another form, by an earlier OwnPG or on another major version of PostgreSQL, so the two cannot be compared; the next migration records one that can".to_owned()
        }).or_else(|| drifted.then(|| {
            "the schema was changed beside the migrations; write that change as a version of its own with IF NOT EXISTS, or take it back, and the next applied version records the schema as it is then".to_owned()
        }));
        let note = drift_note(note, &unfinished);
        let shown_directory = directory.display().to_string();
        let next_calls = if !unfinished.is_empty() {
            status_call(
                &call,
                &shown_directory,
                "names the ways on for an unfinished version",
            )
            .into_iter()
            .collect()
        } else if drifted {
            [
                next_call(
                    &call,
                    tool_specs::PG_LIST_OBJECTS.name,
                    serde_json::json!({}),
                    "see what the schema holds now",
                ),
                next_call(
                    &call,
                    tool_specs::PG_MIGRATION_CREATE.name,
                    serde_json::json!({"directory": shown_directory, "name": "bring the files in line", "with_undo": true, "dry_run": true}),
                    "starts the version that holds the change made beside the migrations",
                ),
            ]
            .into_iter()
            .flatten()
            .collect()
        } else {
            Vec::new()
        };
        let report = DriftReport {
            live_fingerprint,
            recorded_fingerprint,
            recorded_version,
            has_drifted: drifted,
            checked_file_count: checked_files,
            note,
            next_calls,
        };
        let text = report.render();
        Ok(ToolOutput::structured(&report, text)?.into())
    })
}

pub fn routes() -> Result<Vec<Route>> {
    Ok(vec![
        route::<MigrationStatusArgs, MigrationStatus, _>(
            &tool_specs::PG_MIGRATION_STATUS,
            STATUS_DESCRIPTION,
            migration_status,
        )?,
        route::<PlanArgs, MigrationPlan, _>(
            &tool_specs::PG_MIGRATION_PLAN,
            PLAN_DESCRIPTION,
            migration_plan,
        )?,
        route::<ApplyArgs, ApplyResult, _>(
            &tool_specs::PG_MIGRATION_APPLY,
            APPLY_DESCRIPTION,
            migration_apply,
        )?,
        route::<CreateArgs, WithChange<CreatedMigration>, _>(
            &tool_specs::PG_MIGRATION_CREATE,
            CREATE_DESCRIPTION,
            migration_create,
        )?,
        route::<UndoArgs, ChangeOutput, _>(
            &tool_specs::PG_MIGRATION_UNDO,
            UNDO_DESCRIPTION,
            migration_undo,
        )?,
        route::<DriftArgs, DriftReport, _>(
            &tool_specs::PG_MIGRATION_DRIFT,
            DRIFT_DESCRIPTION,
            migration_drift,
        )?,
    ])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_file_is_held_to_the_callers_scopes_the_served_schema_and_the_approvals_rule() {
        let check = |sql: &str, scopes: Option<&[String]>| {
            let statements = check_migration_statements("0001.sql", sql).unwrap();
            let scope = SchemaScope {
                reach: crate::config::Reach::limited_to("app"),
                require_qualified_names: false,
            };
            check_authorized("0001.sql", &statements, scopes, Mode::ReadWrite, &scope)
        };
        let ddl_only = [tool_specs::SCOPE_DDL.to_owned()];
        let grant = "CREATE TABLE app.t (id int); GRANT SELECT ON app.t TO reader";
        let refused = check(grant, Some(&ddl_only)).unwrap_err();
        assert_eq!(refused.id().as_str(), "scope.insufficient");
        assert!(refused.to_string().contains("ownpg:roles"), "{refused}");
        check(grant, None).unwrap();
        check("CREATE TABLE app.t (id int)", Some(&ddl_only)).unwrap();
        check(
            "GRANT SELECT ON ALL TABLES IN SCHEMA other TO reader; COMMENT ON TABLE other.t IS 'x'",
            None,
        )
        .unwrap();
        for sql in [
            "CREATE TABLE other.t (id int)",
            "ALTER TABLE app.ownpg_approvals ADD COLUMN a int",
            "GRANT UPDATE ON app.ownpg_approvals TO reader",
        ] {
            let refused = check(sql, None).unwrap_err();
            assert_eq!(refused.id().as_str(), "statement.refused", "{sql}");
            assert!(refused.to_string().contains("0001.sql"), "{refused}");
        }
    }

    #[test]
    fn the_operator_can_make_an_approval_a_condition_for_an_apply() {
        require_approval("pg_migration_apply", false, "", "0001", "sum").unwrap();
        require_approval("pg_migration_apply", true, "a1", "0001", "sum").unwrap();
        let refused = require_approval("pg_migration_apply", true, "", "0001", "sum").unwrap_err();
        assert_eq!(refused.id().as_str(), "approval.required");
        let text = refused.remedy();
        assert!(text.contains("subject `0001`"), "{text}");
        assert!(matches!(refused, Error::ApprovalRequired { checksum, .. } if checksum == "sum"));
    }

    #[test]
    fn an_approval_is_claimed_once_for_its_version_and_content() {
        let sql = claim_sql("app", "a1", "0001", "sum");
        verify(&sql, &["UpdateStmt"]).unwrap();
        for part in ["state = 'approved'", "subject = '0001'", "checksum = 'sum'"] {
            assert!(sql.contains(part), "{sql}");
        }
        assert!(is_claimed(Some(1)));
        for affected in [Some(0), None] {
            assert!(!is_claimed(affected), "{affected:?}");
        }
    }

    #[test]
    fn a_plan_describes_the_text_its_checksum_was_taken_from() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("0001_add.sql");
        std::fs::write(&path, "CREATE TABLE app.added (id int)").unwrap();
        let folder = sql_files(directory.path()).unwrap();
        std::fs::write(&path, "CREATE VIEW app.v AS SELECT 1 AS a").unwrap();
        let text = folder.files[0].text.clone();
        let rows = merge(&folder, &History::new());
        let plan = plan_entry(&rows[0], &text);
        assert_eq!(plan.statement_kinds, ["CreateStmt"]);
        assert_eq!(plan.checksum, sha256_hex(text.as_bytes()));
        assert_eq!(plan.summary, "CREATE TABLE app.added (id int)");
    }

    #[test]
    fn the_registry_row_carries_its_fingerprint_from_the_start() {
        let record = NewRecord {
            version: "0001",
            checksum: "sum",
            approval_id: "",
        };
        let sql = record.finished_sql("\"app\".\"ownpg_migrations\"", "print");
        assert!(
            sql.ends_with("VALUES ('0001', 'sum', 'print', '', true)"),
            "{sql}"
        );
        verify(&sql, &["InsertStmt"]).unwrap();
        verify(&fingerprint_sql("app"), &["SelectStmt"]).unwrap();
    }

    fn registry_row(checksum: &str, applied_at: &str) -> RegistryRow {
        RegistryRow {
            checksum: checksum.to_owned(),
            applied_at: Some(applied_at.to_owned()),
            is_in_transaction: true,
            started_at: None,
            standing: "applied ".to_owned(),
            place: 1,
        }
    }

    #[test]
    fn the_merge_names_every_state() {
        let files = vec![
            MigrationFile {
                version: "0001_init".to_owned(),
                checksum: "aaaa".to_owned(),
                text: String::new(),
                undo: None,
            },
            MigrationFile {
                version: "0002_add".to_owned(),
                checksum: "bbbb".to_owned(),
                text: String::new(),
                undo: None,
            },
            MigrationFile {
                version: "0003_edit".to_owned(),
                checksum: "cccc".to_owned(),
                text: String::new(),
                undo: None,
            },
        ];
        let undo = UndoFile {
            name: "0000_gone.down.sql".to_owned(),
            checksum: "ffff".to_owned(),
            text: String::new(),
        };
        let folder = Folder {
            files,
            lone_undo: BTreeMap::from([("0000_gone".to_owned(), undo)]),
            ..Folder::default()
        };
        let started = |standing: &str, checksum: &str| RegistryRow {
            started_at: Some("2026-12-03".to_owned()),
            standing: standing.to_owned(),
            ..registry_row(checksum, "2026-12-03")
        };
        let history = History::from([
            ("0001_init".to_owned(), registry_row("aaaa", "2026-12-01")),
            ("0003_edit".to_owned(), registry_row("dddd", "2026-12-02")),
            ("0000_gone".to_owned(), registry_row("eeee", "2026-11-30")),
        ]);
        let rows = merge(&folder, &history);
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
        assert!(rows[0].has_undo, "the undo file counts without its version");
        for (standing, checksum) in [("applying 1", "bbbb"), ("undoing 1", "old")] {
            let mut history = history.clone();
            history.insert("0002_add".to_owned(), started(standing, checksum));
            history.insert("0009_lost".to_owned(), started(standing, checksum));
            let rows = merge(&folder, &history);
            for version in ["0002_add", "0009_lost"] {
                let row = rows.iter().find(|row| row.version == version).unwrap();
                assert_eq!(row.state, UNFINISHED, "{standing}: {version}");
                assert!(row.started_at.is_some());
            }
        }
    }

    #[test]
    fn the_directory_lists_only_top_level_sql_files_in_name_order() {
        let directory = tempfile::tempdir().unwrap();
        std::fs::write(directory.path().join("0002_second.sql"), b"SELECT 2;").unwrap();
        std::fs::write(directory.path().join("0001_first.SQL"), b"SELECT 1;").unwrap();
        std::fs::write(directory.path().join("notes.txt"), b"n").unwrap();
        std::fs::create_dir(directory.path().join("nested")).unwrap();
        std::fs::write(directory.path().join("nested/0003_third.sql"), b"SELECT 3;").unwrap();
        let folder = sql_files(directory.path()).unwrap();
        assert!(folder.left_out.is_empty() && folder.unnamed == 0);
        let files = folder.files;
        assert_eq!(files.len(), 2);
        assert_eq!(
            files.first().map(|file| file.version.as_str()),
            Some("0001_first")
        );
        assert!(files.iter().all(|file| file.checksum.len() == 64));
    }

    #[test]
    fn every_file_is_read_and_a_long_status_keeps_what_is_new_or_needs_work() {
        let directory = tempfile::tempdir().unwrap();
        for number in 0..=SHOWN_VERSIONS {
            std::fs::write(
                directory.path().join(format!("{number:04}_x.sql")),
                "SELECT 1;",
            )
            .unwrap();
        }
        let folder = sql_files(directory.path()).unwrap();
        assert_eq!(
            (folder.files.len(), folder.skipped()),
            (SHOWN_VERSIONS + 1, 0)
        );
        assert_eq!(folder.files.last().unwrap().version, "0500_x");
        let mut rows = merge(&folder, &History::new());
        for row in rows.iter_mut().skip(1).take(400) {
            row.state = "applied".to_owned();
        }
        assert_eq!(cut_to_the_newest(&mut rows, 50), 451);
        assert_eq!(rows.len(), 50);
        assert_eq!(rows.last().unwrap().version, "0500_x");
        assert!(rows.iter().all(|row| row.state == "pending"));
        assert_eq!(cut_to_the_newest(&mut rows, 50), 0);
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
            has_registry: true,
            files: vec![MigrationRow {
                version: "0001_init".to_owned(),
                state: "applied".to_owned(),
                file: Some("0001_init.sql".to_owned()),
                checksum: Some("aaaa".to_owned()),
                recorded_checksum: Some("aaaa".to_owned()),
                applied_at: Some("2026-12-01".to_owned()),
                has_undo: false,
                is_in_transaction: Some(true),
                started_at: None,
            }],
            applied: 1,
            pending: 0,
            changed: 0,
            missing: 0,
            unfinished: 0,
            skipped: 0,
            note: String::new(),
            next_calls: Vec::new(),
        };
        let text = status.render();
        assert!(text.contains("applied: 1"));
        assert!(text.contains("applied  0001_init"));
    }

    #[test]
    fn the_fingerprint_sql_parses_and_names_the_schema() {
        let sql = fingerprint_sql("app");
        assert!(sql.contains("'app'"), "{sql}");
        assert!(sql.contains("pg_catalog.pg_class"), "{sql}");
        let classification = verify(&sql, &["SelectStmt"]).unwrap();
        assert_eq!(classification.kind, "SelectStmt");
    }

    #[test]
    fn the_plan_summary_keeps_the_first_non_empty_line_cut_to_200() {
        assert_eq!(
            plan_summary("\n  -- create the users table\nCREATE TABLE users (id int);\n"),
            "-- create the users table"
        );
        assert_eq!(plan_summary(""), "");
        let long = "x".repeat(300);
        let cut = plan_summary(&format!("\n\n{long}"));
        assert_eq!(cut.chars().count(), 200);
        assert_eq!(cut.len(), 200);
    }

    #[test]
    fn a_multi_statement_file_lists_every_statement_kind() {
        let text = "CREATE TABLE app.first (id integer);\nCREATE TABLE app.second (id integer);";
        let statements = check_migration_statements("0001_two.sql", text).unwrap();
        assert_eq!(
            statement_kinds(&statements),
            ["CreateStmt".to_owned(), "CreateStmt".to_owned()]
        );
        assert!(runs_in_transaction("0001_two.sql", &statements).unwrap());
    }

    #[test]
    fn a_bad_statement_refuses_the_file_with_its_name_and_a_statement_code() {
        let bad_sql =
            check_migration_statements("0001_bad.sql", "CREATE TABLE app.t (id int,").unwrap_err();
        assert_eq!(bad_sql.id().as_str(), "statement.unparsable");
        assert!(bad_sql.to_string().contains("0001_bad.sql"), "{bad_sql}");
        let copied =
            check_migration_statements("0002_copy.sql", "COPY app.t FROM STDIN").unwrap_err();
        assert_eq!(copied.id().as_str(), "statement.refused");
        assert!(copied.to_string().contains("0002_copy.sql"), "{copied}");
    }

    #[test]
    fn a_file_may_hold_every_kind_of_statement_a_write_mode_runs() {
        let text = "INSERT INTO app.t VALUES (1); UPDATE app.t SET id = 2; DELETE FROM app.t WHERE id = 2; \
                    DROP TABLE app.old; DO $$ BEGIN NULL; END $$; SET LOCAL lock_timeout = '1s'; \
                    CREATE SCHEMA extra; ALTER TABLE app.t RENAME TO u; TRUNCATE app.u; SELECT 1; \
                    REFRESH MATERIALIZED VIEW app.m; CREATE ROLE reader";
        let statements = check_migration_statements("0001_all.sql", text).unwrap();
        assert_eq!(statements.len(), 12);
        assert!(runs_in_transaction("0001_all.sql", &statements).unwrap());
        let session = check_migration_statements("0001.sql", "SET work_mem = '1MB'").unwrap();
        assert_eq!(statement_kinds(&session), ["VariableSetStmt"]);
        let wrapped = "BEGIN; CREATE INDEX CONCURRENTLY i ON app.t (a); COMMIT";
        let refused = check_migration_statements("0001.sql", wrapped).unwrap_err();
        assert!(refused.to_string().contains("BEGIN"), "{refused}");
        for refused in ["BEGIN", "RESET ALL", "PREPARE p AS SELECT 1", "DISCARD ALL"] {
            assert!(
                check_migration_statements("0002.sql", refused).is_err(),
                "{refused}"
            );
        }
    }

    #[test]
    fn a_new_file_continues_the_numbering_it_finds() {
        let stamp = "20261222120000";
        assert_eq!(next_number(&[], stamp), "0001");
        assert_eq!(next_number(&["0001_a", "0009_b"], stamp), "0010");
        assert_eq!(next_number(&["1_a", "9_b", "10_c"], stamp), "11");
        assert_eq!(next_number(&["20250101000000_a"], stamp), stamp);
        assert_eq!(next_number(&["20270101000000_a"], stamp), "20270101000001");
        assert_eq!(next_number(&["init"], stamp), "0001");
        assert_eq!(
            file_name_words(" Add orders-table! ").unwrap(),
            "add_orders_table"
        );
        assert!(file_name_words("../").is_err());
        assert_eq!(utc_timestamp().len(), TIMESTAMP_DIGITS);
    }

    #[test]
    fn an_undo_file_belongs_to_its_version_and_is_no_version_of_its_own() {
        let directory = tempfile::tempdir().unwrap();
        for (name, text) in [
            ("0001_a.sql", "SELECT 1"),
            ("0001_a.down.sql", "SELECT 2"),
            ("0002_b.up.sql", "SELECT 3"),
            ("0002_b.down.sql", "SELECT 4"),
            ("0003_c.sql", "SELECT 5"),
        ] {
            std::fs::write(directory.path().join(name), text).unwrap();
        }
        let files = sql_files(directory.path()).unwrap().files;
        let undo_of = |place: usize| files[place].undo.as_ref().map(|undo| undo.text.as_str());
        let versions: Vec<&str> = files.iter().map(|file| file.version.as_str()).collect();
        assert_eq!(versions, ["0001_a", "0002_b.up", "0003_c"]);
        assert_eq!(undo_of(0), Some("SELECT 2"));
        assert_eq!(undo_of(1), Some("SELECT 4"));
        assert_eq!(undo_of(2), None);
    }

    #[test]
    fn an_undo_file_counts_also_when_the_file_of_its_version_is_gone() {
        let directory = tempfile::tempdir().unwrap();
        let write = |name: &str, bytes: &[u8]| {
            std::fs::write(directory.path().join(name), bytes).unwrap();
        };
        write("0001_a.down.sql", b"SELECT 1");
        write("0002_b.down.sql", b"SELECT 2");
        write("0003_c.sql", b"SELECT 3");
        write("0003_c.down.sql", b"\xff\xfe");
        let oversized_file = vec![b' '; usize::try_from(MAX_FILE_BYTES).unwrap() + 1];
        write("0004_d.sql", &oversized_file);
        let folder = sql_files(directory.path()).unwrap();
        for version in ["0001_a", "0002_b", "0002_b.up"] {
            assert!(folder.undo_of(version).is_some(), "{version}");
        }
        assert!(folder.missing_undo_reason("0003_c").contains("is there"));
        assert!(
            folder
                .missing_undo_reason("0005_e.up")
                .contains("`0005_e.down.sql` is missing")
        );
        assert!(
            folder.left_out["0004_d"]
                .reason()
                .contains(&(MAX_FILE_BYTES + 1).to_string())
        );
        assert_eq!(next_number(&folder.versions(), "20261222120000"), "0005");
    }

    #[test]
    fn a_bad_pending_file_is_named_in_the_plan_and_hides_no_other() {
        let row = |version: &str| MigrationRow {
            version: version.to_owned(),
            state: "pending".to_owned(),
            file: None,
            checksum: None,
            recorded_checksum: None,
            applied_at: None,
            has_undo: false,
            is_in_transaction: None,
            started_at: None,
        };
        let bad = plan_entry(&row("0001"), "CREATE TABLE app.t (id int,");
        assert!(bad.problem.unwrap().contains("0001.sql"));
        let mixed = plan_entry(&row("0002"), "CREATE TABLE app.t (id int); VACUUM app.t");
        assert!(mixed.problem.unwrap().contains("cannot run inside"));
        assert_eq!(mixed.statement_kinds.len(), 2);
        let login = plan_entry(&row("0003"), "CREATE ROLE a LOGIN PASSWORD 'hunter2'");
        assert!(login.problem.is_none());
        assert!(!login.summary.contains("hunter2"), "{}", login.summary);
    }

    #[test]
    fn an_undo_takes_the_last_version_or_everything_after_the_named_one() {
        let applied_versions: Vec<String> = ["0003", "0002", "0001"].map(str::to_owned).to_vec();
        assert_eq!(versions_to_undo(&applied_versions, "").unwrap(), ["0003"]);
        assert_eq!(
            versions_to_undo(&applied_versions, "0001").unwrap(),
            ["0003", "0002"]
        );
        assert!(versions_to_undo(&applied_versions, "0003").is_err());
        assert!(versions_to_undo(&applied_versions, "0009").is_err());
        assert!(versions_to_undo(&[], "").is_err());
    }

    #[test]
    fn a_named_version_is_undone_only_while_it_is_the_last_one() {
        let applied: Vec<String> = ["0003", "0002", "0001"].map(str::to_owned).to_vec();
        let mut history = History::from([
            ("0001".to_owned(), registry_row("a", "1")),
            ("0002".to_owned(), registry_row("b", "2")),
            ("0003".to_owned(), registry_row("c", "3")),
        ]);
        let target =
            |history: &History, version: &str| undo_targets(history, &applied, version, "");
        assert_eq!(target(&history, "").unwrap(), ["0003"]);
        assert_eq!(target(&history, "0003").unwrap(), ["0003"]);
        let older = target(&history, "0001").unwrap_err().to_string();
        assert!(older.contains("newest first: 0003, 0002"), "{older}");
        let gone = target(&history, "0004").unwrap_err().to_string();
        assert!(gone.contains("nothing ran"), "{gone}");
        assert_eq!(
            undo_targets(&history, &applied, "0003", "0001").unwrap(),
            ["0003", "0002"]
        );
        assert!(undo_targets(&history, &applied, "0002", "0001").is_err());
        if let Some(row) = history.get_mut("0002") {
            row.standing = "undoing 1".to_owned();
        }
        assert_eq!(target(&history, "0002").unwrap(), ["0002"]);
        assert_eq!(previous_of(&applied, "0003", 0), Some("0002"));
        assert_eq!(previous_of(&applied, "0002", 1), Some("0001"));
        assert_eq!(previous_of(&applied, "0002", 0), None);
        assert_eq!(previous_of(&applied, "0001", 2), None);
    }

    #[test]
    fn older_pending_versions_are_named_and_applied_ones_are_not() {
        let file = |version: String| MigrationFile {
            version,
            checksum: String::new(),
            text: String::new(),
            undo: None,
        };
        let folder = Folder {
            files: (1..=8).map(|number| file(format!("000{number}"))).collect(),
            ..Folder::default()
        };
        let history = History::from([("0001".to_owned(), registry_row("a", "1"))]);
        let note = older_pending(&folder, &history, "0003").unwrap();
        assert!(note.contains("pending: 0002;"), "{note}");
        let many = older_pending(&folder, &history, "0008").unwrap();
        assert!(many.contains("0006 and 1 more"), "{many}");
        assert_eq!(older_pending(&folder, &history, "0002"), None);
    }

    #[test]
    fn an_older_table_points_to_the_doctor_only_when_that_knows_the_reason() {
        for does_write in [true, false] {
            for is_stuck in [true, false] {
                let text = older_form_way_on(does_write, is_stuck);
                assert_eq!(text.contains("pg_doctor"), does_write && is_stuck, "{text}");
            }
        }
    }

    #[test]
    fn a_name_that_another_call_took_asks_for_the_same_call_again() {
        let taken = taken_name(
            Error::ConfigUnwritable {
                path: PathBuf::from("/m/0001_a.sql"),
                source: std::io::ErrorKind::AlreadyExists.into(),
            },
            "0001_a.sql",
        );
        assert_eq!(taken.id().as_str(), "argument.invalid");
        assert!(taken.to_string().contains("next number"), "{taken}");
    }

    #[test]
    fn drift_says_when_an_unfinished_version_is_in_the_way() {
        assert_eq!(drift_note(None, &[]), None);
        let note = drift_note(Some("x".to_owned()), &["0002".to_owned()]).unwrap();
        assert!(note.contains("0002 never finished"), "{note}");
    }

    #[test]
    fn a_statement_that_cannot_run_in_a_transaction_refuses_the_whole_file() {
        let text = "CREATE TABLE app.t (id integer); CREATE INDEX CONCURRENTLY i ON app.t (id)";
        let statements = check_migration_statements("0003_concurrent.sql", text).unwrap();
        let refused = runs_in_transaction("0003_concurrent.sql", &statements).unwrap_err();
        assert_eq!(refused.id().as_str(), "statement.refused");
        let message = refused.to_string();
        assert!(message.contains("statement 2"), "{message}");
        assert!(message.contains("IndexStmt"), "{message}");
        assert!(
            message.contains("cannot run inside a transaction"),
            "{message}"
        );
        let alone = check_migration_statements(
            "0004.sql",
            "CREATE INDEX CONCURRENTLY i ON app.t (id); DROP INDEX CONCURRENTLY app.old",
        )
        .unwrap();
        assert!(!runs_in_transaction("0004.sql", &alone).unwrap());
    }

    #[tokio::test]
    async fn the_fingerprint_sql_runs_against_a_live_database() {
        let Some(dsn) = std::env::var("OWNPG_TEST_DSN")
            .ok()
            .filter(|text| !text.trim().is_empty())
        else {
            eprintln!("OWNPG_TEST_DSN is not set; the live database test is skipped");
            return;
        };
        let (client, connection) = tokio_postgres::connect(&dsn, tokio_postgres::NoTls)
            .await
            .unwrap();
        tokio::spawn(connection);
        let fingerprint: String = client
            .query_one(&fingerprint_sql("public"), &[])
            .await
            .unwrap()
            .get(0);
        assert!(fingerprint.starts_with("2."), "{fingerprint}");
    }
}
