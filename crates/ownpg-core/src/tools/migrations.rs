use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use futures_util::future::BoxFuture;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use super::approvals::APPROVALS_TABLE;
use super::ddl::run_ddl;
use super::masking;
use super::{AuditFacts, Call, Outcome, Route, ToolFailure, ToolOutput, route};
use crate::audit::Decision;
use crate::classify::{self, Classification, SchemaScope};
use crate::config::Mode;
use crate::error::{Error, Result, StatementFile};
use crate::hash::sha256_hex;
use crate::render::{quote_identifier, quote_literal, verify};
use crate::shape::UNTRUSTED_NOTICE;
use crate::tool_specs;

const STATUS_DESCRIPTION: &str = "Compare a directory of versioned SQL migration files with the applied history recorded in the schema's ownpg_migrations table. Each row names one version and its state: applied when the recorded checksum matches the file, changed when the file was edited after it ran, pending when the file exists and was never recorded, missing when the history names a version whose file is gone. The registry is created by the apply step; until then every file is pending. It reads files and history only and changes nothing. Use it before a deploy, after a failed migration, or when the live schema may have drifted from the files.";

type ToolResult<T> = std::result::Result<T, ToolFailure>;

const MAX_FILES: usize = 500;
const MAX_FILE_BYTES: u64 = 10 * 1024 * 1024;
const REGISTRY_TABLE: &str = "ownpg_migrations";
const PLAN_SUMMARY_CHARS: usize = 200;

const ALLOWED_KINDS: &[&str] = &[
    "CreateStmt",
    "AlterTableStmt",
    "IndexStmt",
    "ViewStmt",
    "CreateSeqStmt",
    "CreateFunctionStmt",
    "CreateTrigStmt",
    "CreateEnumStmt",
    "CreateExtensionStmt",
    "CreatePolicyStmt",
    "GrantStmt",
    "CommentStmt",
];

const PLAN_DESCRIPTION: &str = "List the migration files that are not recorded in the schema's ownpg_migrations table, in version order. For each pending file it reads the SQL, names every statement kind, and shows the first non-empty line cut to 200 characters. The registry is created by the apply step; until then every file is pending and the text says so. It reads files and history only and changes nothing.";

const APPLY_DESCRIPTION: &str = "Apply one migration file and record it in the schema's ownpg_migrations table. dry_run returns the plan for that version without changing anything; a real apply needs confirm. The file may hold more than one allowed DDL statement: every statement is classified first, and a statement that is not allowed or cannot run inside a transaction refuses the whole file before anything runs. The registry table is created when it is absent, and the whole file runs inside one transaction with its registry row, rolled back on any error. When approval_id is set, the recorded approval must be approved for this version and for the checksum the file has now, and the operator can make it a condition with require_migration_approval.";

const DRIFT_DESCRIPTION: &str = "Compare the live schema fingerprint with the fingerprint recorded by the most recent pg_migration_apply. The fingerprint hashes the schema's tables, columns, indexes, and constraints in order. A schema with no applied migration reports drifted false and says so. It reads the catalog and files only.";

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
    pub has_registry: bool,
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
            self.directory,
            self.has_registry,
            self.applied,
            self.pending,
            self.changed,
            self.missing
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
    if let Some(mode) = super::host::others_write_mode(&path)? {
        return Err(Error::ArgumentInvalid {
            argument: "directory".to_owned(),
            detail: format!(
                "other users can write into the migration directory (mode {mode:o}); use one only you can change"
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
}

fn sql_files(directory: &Path) -> Result<(Vec<MigrationFile>, u64, u64)> {
    let directory_entries =
        std::fs::read_dir(directory).map_err(|source| Error::ConfigUnreadable {
            path: directory.to_path_buf(),
            source,
        })?;
    let mut matching_files: Vec<MigrationFile> = Vec::new();
    let mut skipped = 0_u64;
    let mut unreadable = 0_u64;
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
        match std::fs::read(&path)
            .ok()
            .and_then(|bytes| String::from_utf8(bytes).ok())
        {
            Some(text) => matching_files.push(MigrationFile {
                version,
                checksum: sha256_hex(text.as_bytes()),
                text,
            }),
            None => unreadable += 1,
        }
    }
    matching_files.sort_by(|left, right| left.version.cmp(&right.version));
    if matching_files.len() > MAX_FILES {
        let extra = matching_files.len().saturating_sub(MAX_FILES) as u64;
        matching_files.truncate(MAX_FILES);
        skipped = skipped.saturating_add(extra);
    }
    Ok((matching_files, skipped, unreadable))
}

fn merge(
    files: Vec<MigrationFile>,
    registry: BTreeMap<String, (String, Option<String>)>,
) -> Vec<MigrationRow> {
    let mut rows: BTreeMap<String, MigrationRow> = BTreeMap::new();
    for migration_file in files {
        let file = format!("{}.sql", migration_file.version);
        rows.insert(
            migration_file.version.clone(),
            MigrationRow {
                version: migration_file.version,
                state: "pending".to_owned(),
                file: Some(file),
                checksum: Some(migration_file.checksum),
                recorded_checksum: None,
                applied_at: None,
            },
        );
    }
    for (version, (recorded_checksum, applied_at)) in registry {
        if rows.contains_key(&version) {
            if let Some(row) = rows.get_mut(&version) {
                let is_same = row.checksum.as_deref() == Some(recorded_checksum.as_str());
                row.state = if is_same { "applied" } else { "changed" }.to_owned();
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
    let count_rows_in_state =
        |state: &str| rows.iter().filter(|row| row.state == state).count() as u64;
    (
        count_rows_in_state("applied"),
        count_rows_in_state("pending"),
        count_rows_in_state("changed"),
        count_rows_in_state("missing"),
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
        let (applied_count, pending_count, changed_count, missing_count) = counted(&rows);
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
            has_registry: registry_exists,
            files: rows,
            applied: applied_count,
            pending: pending_count,
            changed: changed_count,
            missing: missing_count,
            skipped,
            note: notes.join("; "),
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
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, JsonSchema)]
pub struct MigrationPlan {
    pub directory: String,
    pub has_registry: bool,
    pub pending_entries: Vec<PlanEntry>,
    pub applied: u64,
    pub changed: u64,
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
}

impl ApplyResult {
    fn render(&self) -> String {
        let prefix = if self.dry_run { "dry run: " } else { "" };
        format!(
            "{UNTRUSTED_NOTICE}\n{prefix}{} ({})\nchecksum: {}\nfingerprint: {}\napplied: {}\napproval: {}\n",
            self.version,
            self.statement_kinds.join(", "),
            self.checksum,
            self.fingerprint,
            self.is_applied,
            self.approval.as_deref().unwrap_or("none")
        )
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
    #[schemars(description = "Run the migration for real.")]
    pub confirm: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, JsonSchema)]
pub struct DriftReport {
    pub live_fingerprint: String,
    pub recorded_fingerprint: Option<String>,
    pub recorded_version: Option<String>,
    pub has_drifted: bool,
    pub checked_file_count: u64,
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

fn plan_summary(sql: &str) -> String {
    let line = sql
        .lines()
        .find(|line| !line.trim().is_empty())
        .map_or("", str::trim);
    crate::shape::cut_graphemes(line, PLAN_SUMMARY_CHARS)
}

#[must_use]
pub fn fingerprint_sql(schema: &str) -> String {
    let literal = quote_literal(schema);
    format!(
        "SELECT coalesce(md5(string_agg(signature, '|' ORDER BY signature)), '') AS fingerprint FROM (\
         SELECT format('class:%s:%s:%s', c.oid, c.relname, c.relkind) AS signature \
         FROM pg_catalog.pg_class c JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace \
         WHERE n.nspname = {literal} AND c.relname NOT IN ('ownpg_migrations', 'ownpg_approvals') \
         UNION ALL SELECT format('attribute:%s:%s:%s:%s', a.attrelid, a.attname, a.atttypid, a.attnotnull) \
         FROM pg_catalog.pg_attribute a JOIN pg_catalog.pg_class c ON c.oid = a.attrelid \
         JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace \
         WHERE n.nspname = {literal} AND a.attnum > 0 AND NOT a.attisdropped \
           AND c.relname NOT IN ('ownpg_migrations', 'ownpg_approvals') \
         UNION ALL SELECT format('index:%s:%s:%s', i.indexrelid, i.indisunique, i.indisprimary) \
         FROM pg_catalog.pg_index i JOIN pg_catalog.pg_class c ON c.oid = i.indexrelid \
         JOIN pg_catalog.pg_class t ON t.oid = i.indrelid \
         JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace \
         WHERE n.nspname = {literal} AND t.relname NOT IN ('ownpg_migrations', 'ownpg_approvals') \
         UNION ALL SELECT format('constraint:%s:%s:%s', co.oid, co.conname, co.contype) \
         FROM pg_catalog.pg_constraint co JOIN pg_catalog.pg_namespace n ON n.oid = co.connamespace \
         LEFT JOIN pg_catalog.pg_class t ON t.oid = co.conrelid \
         WHERE n.nspname = {literal} AND (t.relname IS NULL OR t.relname NOT IN ('ownpg_migrations', 'ownpg_approvals'))\
         ) AS signatures"
    )
}

async fn schema_fingerprint(call: &Call, schema: &str) -> Result<String> {
    let sql = fingerprint_sql(schema);
    let rows = call.engine().catalog_rows(&sql, &[]).await?;
    match rows.first() {
        Some(row) => super::catalog::read_column::<String>(row, 0),
        None => Ok(String::new()),
    }
}

async fn registry_exists(call: &Call, schema: &str) -> Result<bool> {
    let probe = format!(
        "{}.{}",
        quote_identifier(schema),
        quote_identifier(REGISTRY_TABLE)
    );
    let rows = call
        .engine()
        .catalog_rows("SELECT to_regclass($1)::text", &[&probe])
        .await?;
    Ok(match rows.first() {
        Some(row) => super::catalog::read_column::<Option<String>>(row, 0)?.is_some(),
        None => false,
    })
}

fn require_approval(
    is_required: bool,
    approval_id: &str,
    version: &str,
    checksum: &str,
) -> Result<()> {
    if !is_required || !approval_id.is_empty() {
        return Ok(());
    }
    Err(Error::PolicyRefused {
        reason: format!(
            "the operator set require_migration_approval, so pg_migration_apply needs approval_id; request one with pg_approval, subject `{version}` and checksum `{checksum}`, and let another principal decide it"
        ),
    })
}

struct RecordedApproval {
    state: String,
    subject: String,
    checksum: String,
}

fn check_approval(
    approval_id: &str,
    recorded: &RecordedApproval,
    version: &str,
    checksum: &str,
) -> Result<()> {
    let refused = |detail: String| {
        Err(Error::ArgumentInvalid {
            argument: "approval_id".to_owned(),
            detail,
        })
    };
    if recorded.state != "approved" || recorded.subject != version {
        return refused(format!(
            "approval `{approval_id}` is {} for `{}`, and this apply needs an approved approval for `{version}`",
            recorded.state, recorded.subject
        ));
    }
    if recorded.checksum.is_empty() {
        return refused(format!(
            "approval `{approval_id}` names no checksum, so it does not say which content was approved; request a new one for `{version}` with checksum `{checksum}`"
        ));
    }
    if recorded.checksum != checksum {
        return refused(format!(
            "approval `{approval_id}` is for the content with checksum `{}`, and the file `{version}.sql` now has checksum `{checksum}`; request a new approval for the file as it is",
            recorded.checksum
        ));
    }
    Ok(())
}

fn approvals_table(schema: &str) -> String {
    format!(
        "{}.{}",
        quote_identifier(schema),
        quote_identifier(APPROVALS_TABLE)
    )
}

async fn verify_approval(
    call: &Call,
    schema: &str,
    approval_id: &str,
    version: &str,
    checksum: &str,
) -> ToolResult<()> {
    let qualified = approvals_table(schema);
    let probe_rows = call
        .engine()
        .catalog_rows("SELECT to_regclass($1)::text", &[&qualified])
        .await?;
    let exists = match probe_rows.first() {
        Some(row) => super::catalog::read_column::<Option<String>>(row, 0)?.is_some(),
        None => false,
    };
    if !exists {
        return Err(Error::ArgumentInvalid {
            argument: "approval_id".to_owned(),
            detail: format!(
                "no {APPROVALS_TABLE} table exists in the {schema} schema; request an approval with pg_approval first"
            ),
        }
        .into());
    }
    super::approvals::upgrade_table(call).await?;
    let sql = format!(
        "SELECT state::text, subject::text, checksum::text FROM {qualified} WHERE id = {}",
        quote_literal(approval_id)
    );
    let rows = call.engine().catalog_rows(&sql, &[]).await?;
    let Some(row) = rows.first() else {
        return Err(Error::ArgumentInvalid {
            argument: "approval_id".to_owned(),
            detail: format!("no approval `{approval_id}` exists"),
        }
        .into());
    };
    let recorded = RecordedApproval {
        state: super::catalog::read_column::<String>(row, 0)?,
        subject: super::catalog::read_column::<String>(row, 1)?,
        checksum: super::catalog::read_column::<String>(row, 2)?,
    };
    check_approval(approval_id, &recorded, version, checksum)?;
    Ok(())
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

fn check_claimed(rows_affected: Option<u64>, approval_id: &str, version: &str) -> Result<()> {
    if rows_affected == Some(1) {
        return Ok(());
    }
    Err(Error::ArgumentInvalid {
        argument: "approval_id".to_owned(),
        detail: format!(
            "approval `{approval_id}` was used by an earlier apply, and one approval authorizes one apply; request a new approval for `{version}`"
        ),
    })
}

fn check_migration_statements(file: &str, text: &str) -> Result<Vec<Classification>> {
    let context = |statement: usize| StatementFile {
        file: file.to_owned(),
        statement,
    };
    let statements =
        pg_query::split_with_parser(text).map_err(|error| Error::StatementUnparsable {
            reason: error.to_string(),
            file: Some(context(1)),
        })?;
    if statements.is_empty() {
        return Err(Error::StatementUnparsable {
            reason: "the file holds no statement".to_owned(),
            file: Some(context(1)),
        });
    }
    let mut checked = Vec::new();
    for (index, statement) in statements.iter().copied().enumerate() {
        let number = index.saturating_add(1);
        let classification = classify::classify(statement).map_err(|error| {
            let reason = match error {
                Error::StatementUnparsable { reason, .. } => reason,
                other => other.to_string(),
            };
            Error::StatementUnparsable {
                reason,
                file: Some(context(number)),
            }
        })?;
        if let Some(rule) = classification.refusals.first() {
            return Err(Error::StatementRefused {
                rule: rule.clone(),
                mode: "any".to_owned(),
                file: Some(context(number)),
            });
        }
        if !ALLOWED_KINDS.contains(&classification.kind.as_str()) {
            return Err(Error::StatementRefused {
                rule: format!(
                    "a {} statement is not one of the kinds a migration file may hold",
                    classification.kind
                ),
                mode: "any".to_owned(),
                file: Some(context(number)),
            });
        }
        checked.push(classification);
    }
    Ok(checked)
}

pub(super) fn in_file(error: Error, file: &str, index: usize) -> Error {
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

fn refuse_statements_outside_transaction(file: &str, statements: &[Classification]) -> Result<()> {
    for (index, classification) in statements.iter().enumerate() {
        if classification.runs_outside_transaction {
            return Err(Error::StatementRefused {
                rule: format!(
                    "a {} statement cannot run inside a transaction, and pg_migration_apply runs the whole file and its registry row in one transaction; move it out of the migration file",
                    classification.kind
                ),
                mode: "any".to_owned(),
                file: Some(StatementFile {
                    file: file.to_owned(),
                    statement: index.saturating_add(1),
                }),
            });
        }
    }
    Ok(())
}

async fn authorize_statements(
    call: &Call,
    file: &str,
    statements: &[Classification],
) -> Result<()> {
    let settings = call.settings();
    let scope = SchemaScope {
        schema: &settings.schema.value,
        require_qualified_names: call.engine().details().await.pooled,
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
            .and_then(|()| {
                super::approvals::refuse_direct_change(classification, scope.schema, mode)
            })
            .map_err(|error| in_file(error, file, index))?;
    }
    Ok(())
}

fn plan_entry(row: &MigrationRow, text: &str) -> Result<PlanEntry> {
    let statements = check_migration_statements(&format!("{}.sql", row.version), text)?;
    Ok(PlanEntry {
        version: row.version.clone(),
        checksum: row.checksum.clone().unwrap_or_default(),
        statement_kinds: statement_kinds(&statements),
        summary: plan_summary(text),
    })
}

pub fn migration_plan(call: Call, args: PlanArgs) -> BoxFuture<'static, Outcome> {
    Box::pin(async move {
        let directory = migration_directory(&args.directory)?;
        let (files, _, _) = sql_files(&directory)?;
        let texts: BTreeMap<String, String> = files
            .iter()
            .map(|file| (file.version.clone(), file.text.clone()))
            .collect();
        let schema = call.settings().schema.value.clone();
        let registry = registry_exists(&call, &schema).await?;
        let mut registry_records: BTreeMap<String, (String, Option<String>)> = BTreeMap::new();
        if registry {
            let qualified = format!(
                "{}.{}",
                quote_identifier(&schema),
                quote_identifier(REGISTRY_TABLE)
            );
            let sql = format!(
                "SELECT version::text, checksum::text, applied_at::text FROM {qualified} ORDER BY version"
            );
            for row in call.engine().catalog_rows(&sql, &[]).await? {
                let version = super::catalog::read_column::<String>(&row, 0)?;
                let checksum = super::catalog::read_column::<String>(&row, 1)?;
                let applied_at = super::catalog::read_column::<Option<String>>(&row, 2)?;
                registry_records.insert(version, (checksum, applied_at));
            }
        }
        let rows = merge(files, registry_records);
        let (applied_count, _, changed_count, _) = counted(&rows);
        let pending_entries = rows
            .iter()
            .filter(|row| row.state == "pending")
            .filter_map(|row| Some((row, texts.get(&row.version)?)))
            .map(|(row, text)| plan_entry(row, text))
            .collect::<Result<Vec<PlanEntry>>>()?;
        let plan = MigrationPlan {
            directory: directory.display().to_string(),
            has_registry: registry,
            pending_entries,
            applied: applied_count,
            changed: changed_count,
        };
        let text = plan.render();
        Ok(ToolOutput::structured(&plan, text)?.into())
    })
}

fn registry_insert(
    qualified: &str,
    version: &str,
    checksum: &str,
    fingerprint: &str,
    approval_id: &str,
) -> String {
    format!(
        "INSERT INTO {qualified} (version, checksum, fingerprint, approval_id) VALUES ({}, {}, {}, {})",
        quote_literal(version),
        quote_literal(checksum),
        quote_literal(fingerprint),
        quote_literal(approval_id)
    )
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

pub fn migration_apply(call: Call, args: ApplyArgs) -> BoxFuture<'static, Outcome> {
    Box::pin(async move {
        let directory = migration_directory(&args.directory)?;
        let (files, _, _) = sql_files(&directory)?;
        let version = args.version.trim();
        if version.is_empty() {
            return Err(Error::ArgumentInvalid {
                argument: "version".to_owned(),
                detail: "a migration version is required".to_owned(),
            }
            .into());
        }
        let recorded = files
            .iter()
            .find(|file| file.version == version)
            .ok_or_else(|| Error::ArgumentInvalid {
                argument: "version".to_owned(),
                detail: format!("no .sql file named `{version}.sql` exists in the directory"),
            })?;
        let checksum = recorded.checksum.clone();
        let text = recorded.text.clone();
        let file_name = format!("{version}.sql");
        let statements = check_migration_statements(&file_name, &text)?;
        authorize_statements(&call, &file_name, &statements).await?;
        let settings = Arc::clone(call.settings());
        let guard = masking::guard_file(&call, &file_name, &text).await?;
        refuse_statements_outside_transaction(&file_name, &statements)?;
        let kinds = statement_kinds(&statements);
        let schema = call.settings().schema.value.clone();
        if args.dry_run {
            let plan = ApplyResult {
                version: version.to_owned(),
                checksum,
                fingerprint: schema_fingerprint(&call, &schema).await?,
                statement_kinds: kinds,
                is_applied: false,
                dry_run: true,
                approval: None,
            };
            let rendered = plan.render();
            return Ok(ToolOutput::structured(&plan, rendered)?
                .with_facts(apply_facts(&plan))
                .into());
        }
        let approval_id = args.approval_id.trim();
        require_approval(
            settings.require_migration_approval.value,
            approval_id,
            version,
            &checksum,
        )?;
        if !args.confirm {
            return Err(Error::ConfirmationRequired {
                operation: "pg_migration_apply".to_owned(),
                reason: format!(
                    "applying migration `{version}` changes the schema and records it in {REGISTRY_TABLE}"
                ),
                accepts_dry_run: true,
            }
            .into());
        }
        let qualified = format!(
            "{}.{}",
            quote_identifier(&schema),
            quote_identifier(REGISTRY_TABLE)
        );
        let create = format!(
            "CREATE TABLE IF NOT EXISTS {qualified} (version text PRIMARY KEY, checksum text NOT NULL, applied_at timestamptz NOT NULL DEFAULT now(), fingerprint text NOT NULL, approval_id text NOT NULL DEFAULT '')"
        );
        run_ddl(
            &call,
            "pg_migration_apply",
            create,
            &["CreateStmt"],
            false,
            true,
            "",
        )
        .await?;
        if !approval_id.is_empty() {
            verify_approval(&call, &schema, approval_id, version, &checksum).await?;
        }
        let handle = call
            .engine()
            .begin_transaction(call.principal.as_str())
            .await?;
        let recorded = async {
            let engine = call.engine();
            let principal = call.principal.as_str();
            let inside = Some(handle.id.as_str());
            if !approval_id.is_empty() {
                let claim = claim_sql(&schema, approval_id, version, &checksum);
                verify(&claim, &["UpdateStmt"])?;
                let claimed = engine
                    .run_write(&claim, call.caps(0), principal, inside, false)
                    .await?;
                check_claimed(claimed.rows_affected, approval_id, version)?;
            }
            engine
                .run_write(&text, call.caps(0), principal, inside, false)
                .await
                .map_err(|error| guard.shown(error))?;
            let measured = engine
                .run_write(
                    &fingerprint_sql(&schema),
                    call.caps(1),
                    principal,
                    inside,
                    false,
                )
                .await?;
            let fingerprint =
                super::approvals::first_text(&measured).ok_or_else(|| Error::ProtocolFailed {
                    detail: "the schema fingerprint could not be read".to_owned(),
                })?;
            let insert = registry_insert(&qualified, version, &checksum, &fingerprint, approval_id);
            verify(&insert, &["InsertStmt"])?;
            engine
                .run_write(&insert, call.caps(0), principal, inside, false)
                .await?;
            engine.commit(&handle.id, principal).await?;
            Ok::<String, Error>(fingerprint)
        }
        .await;
        let fingerprint = match recorded {
            Ok(fingerprint) => fingerprint,
            Err(error) => {
                let _ = call
                    .engine()
                    .rollback(&handle.id, call.principal.as_str())
                    .await;
                return Err(error.into());
            }
        };
        let answer = ApplyResult {
            version: version.to_owned(),
            checksum,
            fingerprint,
            statement_kinds: kinds,
            is_applied: true,
            dry_run: false,
            approval: if approval_id.is_empty() {
                None
            } else {
                Some(approval_id.to_owned())
            },
        };
        let rendered = answer.render();
        Ok(ToolOutput::structured(&answer, rendered)?
            .with_facts(apply_facts(&answer))
            .into())
    })
}

pub fn migration_drift(call: Call, args: DriftArgs) -> BoxFuture<'static, Outcome> {
    Box::pin(async move {
        let directory = migration_directory(&args.directory)?;
        let (files, _, _) = sql_files(&directory)?;
        let checked_files = files.len() as u64;
        let schema = call.settings().schema.value.clone();
        let live_fingerprint = schema_fingerprint(&call, &schema).await?;
        let mut recorded_version = None;
        let mut recorded_fingerprint = None;
        if registry_exists(&call, &schema).await? {
            let qualified = format!(
                "{}.{}",
                quote_identifier(&schema),
                quote_identifier(REGISTRY_TABLE)
            );
            let sql = format!(
                "SELECT version::text, fingerprint::text FROM {qualified} ORDER BY applied_at DESC LIMIT 1"
            );
            let rows = call.engine().catalog_rows(&sql, &[]).await?;
            if let Some(row) = rows.first() {
                recorded_version = Some(super::catalog::read_column::<String>(row, 0)?);
                recorded_fingerprint = Some(super::catalog::read_column::<String>(row, 1)?);
            }
        }
        let drifted = recorded_fingerprint
            .as_deref()
            .is_some_and(|recorded| recorded != live_fingerprint.as_str());
        let report = DriftReport {
            live_fingerprint,
            recorded_fingerprint,
            recorded_version,
            has_drifted: drifted,
            checked_file_count: checked_files,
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
                schema: "app",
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
        for sql in [
            "GRANT SELECT ON ALL TABLES IN SCHEMA other TO reader",
            "ALTER TABLE app.ownpg_approvals ADD COLUMN a int",
        ] {
            let refused = check(sql, None).unwrap_err();
            assert_eq!(refused.id().as_str(), "statement.refused", "{sql}");
            assert!(refused.to_string().contains("0001.sql"), "{refused}");
        }
    }

    #[test]
    fn an_approval_counts_only_for_the_content_it_names() {
        let recorded = |state: &str, subject: &str, checksum: &str| RecordedApproval {
            state: state.to_owned(),
            subject: subject.to_owned(),
            checksum: checksum.to_owned(),
        };
        let check = |approval: &RecordedApproval| check_approval("a1", approval, "0001", "new");
        check(&recorded("approved", "0001", "new")).unwrap();
        for (approval, words) in [
            (
                recorded("approved", "0001", "old"),
                "now has checksum `new`",
            ),
            (recorded("approved", "0001", ""), "names no checksum"),
            (recorded("approved", "0002", "new"), "for `0002`"),
            (recorded("pending", "0001", "new"), "is pending"),
            (recorded("consumed", "0001", "new"), "is consumed"),
        ] {
            let refused = check(&approval).unwrap_err();
            assert_eq!(refused.id().as_str(), "argument.invalid");
            assert!(refused.to_string().contains(words), "{refused}");
        }
    }

    #[test]
    fn the_operator_can_make_an_approval_a_condition_for_an_apply() {
        require_approval(false, "", "0001", "sum").unwrap();
        require_approval(true, "a1", "0001", "sum").unwrap();
        let refused = require_approval(true, "", "0001", "sum").unwrap_err();
        assert_eq!(refused.id().as_str(), "policy.refused");
        let text = refused.to_string();
        assert!(text.contains("subject `0001` and checksum `sum`"), "{text}");
    }

    #[test]
    fn an_approval_is_claimed_once_for_its_version_and_content() {
        let sql = claim_sql("app", "a1", "0001", "sum");
        verify(&sql, &["UpdateStmt"]).unwrap();
        for part in ["state = 'approved'", "subject = '0001'", "checksum = 'sum'"] {
            assert!(sql.contains(part), "{sql}");
        }
        check_claimed(Some(1), "a1", "0001").unwrap();
        for affected in [Some(0), None] {
            let refused = check_claimed(affected, "a1", "0001").unwrap_err();
            assert!(
                refused.to_string().contains("an earlier apply"),
                "{refused}"
            );
        }
    }

    #[test]
    fn a_plan_describes_the_text_its_checksum_was_taken_from() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("0001_add.sql");
        std::fs::write(&path, "CREATE TABLE app.added (id int)").unwrap();
        let (files, _, _) = sql_files(directory.path()).unwrap();
        std::fs::write(&path, "CREATE VIEW app.v AS SELECT 1 AS a").unwrap();
        let text = files[0].text.clone();
        let rows = merge(files, BTreeMap::new());
        let entry = plan_entry(&rows[0], &text).unwrap();
        assert_eq!(entry.statement_kinds, ["CreateStmt"]);
        assert_eq!(entry.checksum, sha256_hex(text.as_bytes()));
        assert_eq!(entry.summary, "CREATE TABLE app.added (id int)");
    }

    #[test]
    fn the_registry_row_carries_its_fingerprint_from_the_start() {
        let sql = registry_insert("\"app\".\"ownpg_migrations\"", "0001", "sum", "print", "");
        assert!(
            sql.ends_with("VALUES ('0001', 'sum', 'print', '')"),
            "{sql}"
        );
        verify(&sql, &["InsertStmt"]).unwrap();
        verify(&fingerprint_sql("app"), &["SelectStmt"]).unwrap();
    }

    #[test]
    fn the_merge_names_every_state() {
        let files = vec![
            MigrationFile {
                version: "0001_init".to_owned(),
                checksum: "aaaa".to_owned(),
                text: String::new(),
            },
            MigrationFile {
                version: "0002_add".to_owned(),
                checksum: "bbbb".to_owned(),
                text: String::new(),
            },
            MigrationFile {
                version: "0003_edit".to_owned(),
                checksum: "cccc".to_owned(),
                text: String::new(),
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
            files.first().map(|file| file.version.as_str()),
            Some("0001_first")
        );
        assert!(files.iter().all(|file| file.checksum.len() == 64));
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
        assert!(refuse_statements_outside_transaction("0001_two.sql", &statements).is_ok());
    }

    #[test]
    fn a_bad_statement_refuses_the_file_with_its_name_and_a_statement_code() {
        let bad_sql =
            check_migration_statements("0001_bad.sql", "CREATE TABLE app.t (id int,").unwrap_err();
        assert_eq!(bad_sql.id().as_str(), "statement.unparsable");
        assert!(bad_sql.to_string().contains("0001_bad.sql"), "{bad_sql}");
        let disallowed =
            check_migration_statements("0002_drop.sql", "DROP TABLE app.t").unwrap_err();
        assert_eq!(disallowed.id().as_str(), "statement.refused");
        assert!(disallowed.to_string().contains("0002_drop.sql"));
        assert!(disallowed.to_string().contains("DropStmt"));
    }

    #[test]
    fn a_statement_that_cannot_run_in_a_transaction_refuses_the_whole_file() {
        let text = "CREATE TABLE app.t (id integer); CREATE INDEX CONCURRENTLY i ON app.t (id)";
        let statements = check_migration_statements("0003_concurrent.sql", text).unwrap();
        let refused =
            refuse_statements_outside_transaction("0003_concurrent.sql", &statements).unwrap_err();
        assert_eq!(refused.id().as_str(), "statement.refused");
        let message = refused.to_string();
        assert!(message.contains("statement 2"), "{message}");
        assert!(message.contains("IndexStmt"), "{message}");
        assert!(
            message.contains("cannot run inside a transaction"),
            "{message}"
        );
    }

    #[test]
    fn the_allowed_kinds_cover_the_migration_statement_kinds() {
        for kind in [
            "CreateStmt",
            "AlterTableStmt",
            "IndexStmt",
            "ViewStmt",
            "CreateSeqStmt",
            "CreateFunctionStmt",
            "CreateTrigStmt",
            "CreateEnumStmt",
            "CreateExtensionStmt",
            "CreatePolicyStmt",
            "GrantStmt",
            "CommentStmt",
        ] {
            assert!(ALLOWED_KINDS.contains(&kind), "{kind} is missing");
        }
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
        assert!(fingerprint.is_empty() || fingerprint.len() == 32);
    }
}
