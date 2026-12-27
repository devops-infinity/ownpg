use futures_util::future::BoxFuture;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use super::change::{self, AddedReport, TypedCall, WithChange, next_call};
use super::ddl::run_ddl;
use super::{AuditFacts, Call, Outcome, Route, ToolFailure, ToolOutput, route};
use crate::classify::{Classification, StatementClass};
use crate::config::Mode;
use crate::engine::Engine;
use crate::error::{Error, Result};
use crate::render::{quote_identifier, quote_literal, verify};
use crate::shape::{Cell, ResultSet, UNTRUSTED_NOTICE};
use crate::tool_specs;

const DESCRIPTION: &str = "Request, decide, or list an approval in the schema's ownpg_approvals table. operation=request inserts a pending approval for subject and returns its id and timestamps; for a migration, pass the checksum of the file from pg_migration_plan, because pg_migration_apply accepts an approval only for the content it names; operation=decide sets the pending approval that id names to approved or denied, and can still deny an approved one until an apply has used it; approving takes another principal than the one who asked; operation=list returns up to 200 approvals, newest first, and offers the decision on each request that waits for this caller. The first request creates the table, with text columns only.";

pub(super) const APPROVALS_TABLE: &str = "ownpg_approvals";
const ROW_COLUMNS: &str = "id::text, subject::text, state::text, note::text, requested_by::text, decided_by::text, requested_at::text, decided_at::text, checksum::text, CASE WHEN state = 'pending' THEN pg_catalog.date_trunc('second', pg_catalog.now() - requested_at)::text END";
const SHA256_HEX_CHARS: usize = 64;
const LIST_LIMIT: usize = 200;
const OFFERED_REQUESTS: usize = 5;
const UNDO_SUBJECT: &str = "undo ";

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ApprovalArgs {
    #[schemars(description = "request, decide, or list.")]
    pub operation: String,
    #[serde(default)]
    #[schemars(
        description = "The subject an approval is about, usually a migration version or a tool call."
    )]
    pub subject: String,
    #[serde(default)]
    #[schemars(
        description = "For a migration, the SHA-256 of its file, the checksum that pg_migration_plan returns. The approval then counts only for that content."
    )]
    pub checksum: String,
    #[serde(default)]
    #[schemars(description = "A free-text note stored with the approval.")]
    pub note: String,
    #[serde(default)]
    #[schemars(description = "The approval id for decide.")]
    pub id: String,
    #[serde(default)]
    #[schemars(description = "approved or denied, for decide.")]
    pub decision: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, JsonSchema)]
pub struct ApprovalRow {
    pub id: String,
    pub subject: String,
    pub state: String,
    pub note: String,
    pub requested_by: String,
    pub decided_by: String,
    pub requested_at: Option<String>,
    pub decided_at: Option<String>,
    pub checksum: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub waiting_for: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, JsonSchema)]
pub struct ApprovalResult {
    pub id: String,
    pub subject: String,
    pub state: String,
    pub checksum: String,
    pub requested_at: Option<String>,
    pub decided_at: Option<String>,
    pub approvals: Vec<ApprovalRow>,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub truncated: bool,
    #[serde(rename = "nextCalls", skip_serializing_if = "Vec::is_empty")]
    pub next_calls: Vec<TypedCall>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub notes: Vec<String>,
}

impl ApprovalResult {
    fn render(&self) -> String {
        let mut text = format!("{UNTRUSTED_NOTICE}\n");
        if self.id.is_empty() {
            text.push_str(&format!("{} approvals\n", self.approvals.len()));
        } else {
            text.push_str(&format!(
                "{}\t{}\t{}\t{}\t{}\t{}\n",
                self.id,
                self.subject,
                self.state,
                self.requested_at.as_deref().unwrap_or(""),
                self.decided_at.as_deref().unwrap_or(""),
                self.checksum
            ));
        }
        for row in &self.approvals {
            text.push_str(&format!(
                "{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\n",
                row.id,
                row.subject,
                row.state,
                row.note,
                row.requested_by,
                row.decided_by,
                row.requested_at.as_deref().unwrap_or(""),
                row.decided_at.as_deref().unwrap_or(""),
                row.checksum
            ));
        }
        if self.truncated {
            text.push_str(&format!(
                "only the newest {LIST_LIMIT} approvals are shown; older ones are in {APPROVALS_TABLE}\n"
            ));
        }
        for note in &self.notes {
            text.push_str(&format!("note: {note}\n"));
        }
        change::push_next_calls(&mut text, &self.next_calls);
        text
    }
}

fn audit_facts(operation: &str, approval: &ApprovalResult) -> AuditFacts {
    AuditFacts {
        operation: Some(operation.to_owned()),
        statement: Some(crate::shape::cut_graphemes(
            &format!(
                "approval {} is {} for {} {}",
                approval.id, approval.state, approval.subject, approval.checksum
            ),
            crate::audit::SHORT_STATEMENT_CAP,
        )),
        ..AuditFacts::default()
    }
}

fn create_table_sql(schema: &str) -> String {
    format!(
        "CREATE TABLE IF NOT EXISTS {}.{} (id text PRIMARY KEY, subject text NOT NULL, state text NOT NULL DEFAULT 'pending', note text NOT NULL DEFAULT '', requested_by text NOT NULL DEFAULT '', decided_by text NOT NULL DEFAULT '', requested_at timestamptz NOT NULL DEFAULT now(), decided_at timestamptz, checksum text NOT NULL DEFAULT '')",
        quote_identifier(schema),
        quote_identifier(APPROVALS_TABLE)
    )
}

fn upgrade_table_sql(schema: &str) -> String {
    format!(
        "ALTER TABLE IF EXISTS {}.{} ADD COLUMN IF NOT EXISTS requested_by text NOT NULL DEFAULT '', ADD COLUMN IF NOT EXISTS decided_by text NOT NULL DEFAULT '', ADD COLUMN IF NOT EXISTS checksum text NOT NULL DEFAULT ''",
        quote_identifier(schema),
        quote_identifier(APPROVALS_TABLE)
    )
}

const NEWER_COLUMN_COUNT: i64 = 3;

async fn newer_column_count(call: &Call, qualified: &str) -> Result<Option<i64>> {
    let rows = call
        .engine()
        .catalog_rows(
            "SELECT count(a.attname)::int8, to_regclass($1) IS NOT NULL FROM pg_catalog.pg_attribute a \
             WHERE a.attrelid = to_regclass($1) AND NOT a.attisdropped AND a.attname IN ('requested_by', 'decided_by', 'checksum')",
            &[&qualified],
        )
        .await?;
    let Some(row) = rows.first() else {
        return Ok(None);
    };
    let is_there = super::catalog::read_column::<bool>(row, 1)?;
    let column_count = super::catalog::read_column::<i64>(row, 0)?;
    Ok(is_there.then_some(column_count))
}

async fn upgrade_table(call: &Call, qualified: &str) -> std::result::Result<bool, ToolFailure> {
    match newer_column_count(call, qualified).await? {
        None => return Ok(false),
        Some(NEWER_COLUMN_COUNT) => return Ok(true),
        Some(_) => {}
    }
    run_ddl(
        call,
        tool_specs::PG_APPROVAL.name,
        upgrade_table_sql(&call.settings().schema.value),
        &["AlterTableStmt"],
        false,
        true,
        "",
    )
    .await?;
    crate::server::saved_tables::note_a_conversion(call).await;
    Ok(true)
}

fn checked_checksum(text: &str) -> Result<String> {
    let checksum = text.trim().to_ascii_lowercase();
    let is_sha256 = checksum.len() == SHA256_HEX_CHARS
        && checksum.chars().all(|digit| digit.is_ascii_hexdigit());
    if checksum.is_empty() || is_sha256 {
        return Ok(checksum);
    }
    Err(Error::ArgumentInvalid {
        argument: "checksum".to_owned(),
        detail: "a SHA-256 of 64 hex digits is required, as pg_migration_plan returns it"
            .to_owned(),
    })
}

fn read_row(row: &tokio_postgres::Row) -> Result<ApprovalRow> {
    Ok(ApprovalRow {
        id: super::catalog::read_column::<String>(row, 0)?,
        subject: super::catalog::read_column::<String>(row, 1)?,
        state: super::catalog::read_column::<String>(row, 2)?,
        note: super::catalog::read_column::<String>(row, 3)?,
        requested_by: super::catalog::read_column::<String>(row, 4)?,
        decided_by: super::catalog::read_column::<String>(row, 5)?,
        requested_at: super::catalog::read_column::<Option<String>>(row, 6)?,
        decided_at: super::catalog::read_column::<Option<String>>(row, 7)?,
        checksum: super::catalog::read_column::<String>(row, 8)?,
        waiting_for: super::catalog::read_column::<Option<String>>(row, 9)?,
    })
}

pub(super) fn first_text(rows: &ResultSet) -> Option<String> {
    match rows
        .rows
        .first()
        .and_then(|row| row.first())
        .and_then(|cell| cell.as_ref())
    {
        Some(Cell::Text(text)) => Some(text.clone()),
        _ => None,
    }
}

fn written_row(rows: &ResultSet) -> Option<ApprovalRow> {
    let cells = rows.rows.first()?;
    let optional = |index: usize| cells.get(index)?.as_ref().map(Cell::text);
    let text = |index: usize| optional(index).unwrap_or_default();
    Some(ApprovalRow {
        id: optional(0)?,
        subject: text(1),
        state: text(2),
        note: text(3),
        requested_by: text(4),
        decided_by: text(5),
        requested_at: optional(6),
        decided_at: optional(7),
        checksum: text(8),
        waiting_for: optional(9),
    })
}

fn row_answer(operation: &str, row: ApprovalRow) -> Outcome {
    let answer = ApprovalResult {
        id: row.id,
        subject: row.subject,
        state: row.state,
        checksum: row.checksum,
        requested_at: row.requested_at,
        decided_at: row.decided_at,
        approvals: Vec::new(),
        truncated: false,
        next_calls: Vec::new(),
        notes: Vec::new(),
    };
    let text = answer.render();
    Ok(ToolOutput::structured(&answer, text)?
        .with_facts(audit_facts(operation, &answer))
        .into())
}

fn approval_report(
    call: &Call,
    qualified: &str,
    row: &ApprovalRow,
    verb: &str,
    next: Option<TypedCall>,
) -> AddedReport {
    let is_open = matches!(row.state.as_str(), "pending" | "approved");
    let undo_call = next_call(
        call,
        tool_specs::PG_APPROVAL.name,
        serde_json::json!({"operation": "decide", "id": row.id, "decision": "denied"}),
        "takes it back, as long as no apply has used it",
    )
    .filter(|_| is_open);
    AddedReport::new(
        format!("{verb} `{}`", row.subject),
        change::probe(
            format!(
                "SELECT state::text FROM {qualified} WHERE id = {}",
                quote_literal(&row.id)
            ),
            Some(&row.state),
            "the approvals table holds the new state",
        ),
        change::undo_with(
            undo_call,
            if is_open {
                "deny it; a denied approval counts for nothing"
            } else {
                "a denied approval stays denied; ask for a new one with operation request"
            },
        ),
    )
    .next(next)
}

fn request_sql(qualified: &str, args: &ApprovalArgs, checksum: &str, principal: &str) -> String {
    format!(
        "INSERT INTO {qualified} (id, subject, checksum, note, requested_by) VALUES (md5(random()::text || clock_timestamp()::text), {}, {}, {}, {}) RETURNING {ROW_COLUMNS}",
        quote_literal(args.subject.trim()),
        quote_literal(checksum),
        quote_literal(&args.note),
        quote_literal(principal)
    )
}

pub(super) struct NeededApproval<'a> {
    pub(super) id: &'a str,
    pub(super) subject: &'a str,
    pub(super) file: &'a str,
    pub(super) checksum: &'a str,
}

struct RecordedApproval {
    state: String,
    subject: String,
    checksum: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum WayOn {
    Look,
    Ask,
}

#[derive(Debug)]
struct ApprovalRefusal {
    detail: String,
    way_on: WayOn,
}

fn refusal_of(
    needed: &NeededApproval<'_>,
    recorded: Option<&RecordedApproval>,
) -> Option<ApprovalRefusal> {
    let NeededApproval {
        id,
        subject,
        file,
        checksum,
    } = needed;
    let (detail, way_on) = match recorded {
        None => (
            format!("no approval `{id}` exists in this schema; ask for one for `{subject}`"),
            WayOn::Ask,
        ),
        Some(found) if found.subject != *subject => (
            format!(
                "approval `{id}` is for `{}`, and this call needs one for `{subject}`",
                found.subject
            ),
            WayOn::Ask,
        ),
        Some(found) if found.state == "denied" => (
            format!(
                "approval `{id}` for `{subject}` is denied, and that stands; ask again when the reason is gone"
            ),
            WayOn::Ask,
        ),
        Some(found) if found.state == "consumed" => (
            format!(
                "approval `{id}` for `{subject}` is consumed: an earlier run used it, and one approval authorizes one run; ask for a new one"
            ),
            WayOn::Ask,
        ),
        Some(found) if found.checksum.is_empty() => (
            format!(
                "approval `{id}` names no checksum, so it does not say which content was approved; request a new one for `{subject}` with checksum `{checksum}`"
            ),
            WayOn::Ask,
        ),
        Some(found) if found.checksum != *checksum => (
            format!(
                "approval `{id}` is for the content with checksum `{}`, and the file `{file}` now has checksum `{checksum}`; request a new approval for the file as it is",
                found.checksum
            ),
            WayOn::Ask,
        ),
        Some(found) if found.state == "approved" => return None,
        Some(found) => (
            format!(
                "approval `{id}` for `{subject}` is {}: another principal than the one who asked decides it with pg_approval, operation decide, and this call runs after that",
                found.state
            ),
            WayOn::Look,
        ),
    };
    Some(ApprovalRefusal { detail, way_on })
}

pub(super) fn approvals_table(schema: &str) -> String {
    format!(
        "{}.{}",
        quote_identifier(schema),
        quote_identifier(APPROVALS_TABLE)
    )
}

async fn is_there(engine: &Engine, qualified: &str) -> Result<bool> {
    let rows = engine
        .catalog_rows("SELECT to_regclass($1) IS NOT NULL", &[&qualified])
        .await?;
    rows.first()
        .map_or(Ok(false), |row| super::catalog::read_column::<bool>(row, 0))
}

async fn recorded_approval(
    call: &Call,
    schema: &str,
    id: &str,
) -> Result<Option<RecordedApproval>> {
    let qualified = approvals_table(schema);
    if !is_there(call.engine(), &qualified).await? {
        return Ok(None);
    }
    let sql = format!(
        "SELECT a.state::text, a.subject::text, coalesce(pg_catalog.to_jsonb(a)->>'checksum', '') FROM {qualified} a WHERE a.id = {}",
        quote_literal(id)
    );
    let rows = call.engine().catalog_rows(&sql, &[]).await?;
    let Some(row) = rows.first() else {
        return Ok(None);
    };
    Ok(Some(RecordedApproval {
        state: super::catalog::read_column::<String>(row, 0)?,
        subject: super::catalog::read_column::<String>(row, 1)?,
        checksum: super::catalog::read_column::<String>(row, 2)?,
    }))
}

fn look_call(call: &Call, reason: &str) -> Option<TypedCall> {
    next_call(
        call,
        tool_specs::PG_APPROVAL.name,
        serde_json::json!({"operation": "list"}),
        reason,
    )
}

fn ask_call(call: &Call, subject: &str, checksum: &str) -> Option<TypedCall> {
    next_call(
        call,
        tool_specs::PG_APPROVAL.name,
        serde_json::json!({"operation": "request", "subject": subject, "checksum": checksum}),
        "asks for the approval; another principal has to decide it",
    )
}

impl WayOn {
    fn call(self, call: &Call, needed: &NeededApproval<'_>) -> Option<TypedCall> {
        match self {
            Self::Look => look_call(call, "shows whether the request is decided"),
            Self::Ask => ask_call(call, needed.subject, needed.checksum),
        }
    }
}

pub(super) fn cannot_ask(call: &Call) -> Option<String> {
    let spec = &tool_specs::PG_APPROVAL;
    if call.may_call(spec) {
        return None;
    }
    Some(if call.allows(spec.scope) {
        "This caller may not use pg_approval here, so another caller has to ask for the approval."
            .to_owned()
    } else {
        format!(
            "pg_approval needs the `{}` scope, and this token lacks it, so a caller with that scope has to ask for the approval.",
            spec.scope
        )
    })
}

fn refused_approval(
    call: &Call,
    needed: &NeededApproval<'_>,
    refusal: ApprovalRefusal,
) -> ToolFailure {
    let failure = ToolFailure::from(Error::ArgumentInvalid {
        argument: "approval_id".to_owned(),
        detail: refusal.detail,
    })
    .with_next_calls(change::as_values([refusal.way_on.call(call, needed)]));
    match cannot_ask(call) {
        Some(note) => failure.with_note(note),
        None => failure,
    }
}

pub(super) async fn verify_approval(
    call: &Call,
    schema: &str,
    needed: &NeededApproval<'_>,
) -> std::result::Result<(), ToolFailure> {
    let recorded = recorded_approval(call, schema, needed.id).await?;
    match refusal_of(needed, recorded.as_ref()) {
        Some(refusal) => Err(refused_approval(call, needed, refusal)),
        None => Ok(()),
    }
}

pub(super) fn lost_approval(call: &Call, needed: &NeededApproval<'_>) -> ToolFailure {
    refused_approval(
        call,
        needed,
        ApprovalRefusal {
            detail: format!(
                "approval `{}` does not count any more: another run used it, or it was denied, while this call waited; nothing ran, so ask for a new one for `{}`",
                needed.id, needed.subject
            ),
            way_on: WayOn::Ask,
        },
    )
}

pub(super) struct PlannedApproval {
    pub(super) note: String,
    pub(super) call: Option<TypedCall>,
    pub(super) is_usable: bool,
}

pub(super) async fn planned_approval(
    call: &Call,
    schema: &str,
    needed: &NeededApproval<'_>,
    is_required: bool,
) -> Result<Option<PlannedApproval>> {
    if needed.id.is_empty() {
        return Ok(is_required.then(|| PlannedApproval {
            note: format!(
                "the real call needs an approval for `{}` with the checksum `{}`, and this one names none; another principal than the one who asks has to approve it{}",
                needed.subject,
                needed.checksum,
                cannot_ask(call)
                    .map(|reason| format!(". {reason}"))
                    .unwrap_or_default()
            ),
            call: ask_call(call, needed.subject, needed.checksum),
            is_usable: false,
        }));
    }
    let recorded = recorded_approval(call, schema, needed.id).await?;
    Ok(Some(match refusal_of(needed, recorded.as_ref()) {
        Some(refusal) => PlannedApproval {
            note: format!(
                "the real call would refuse the approval: {}",
                refusal.detail
            ),
            call: refusal.way_on.call(call, needed),
            is_usable: false,
        },
        None => PlannedApproval {
            note: format!(
                "approval `{}` counts for this file, and the real call uses it up",
                needed.id
            ),
            call: None,
            is_usable: true,
        },
    }))
}

pub async fn requests_waiting(engine: &Engine) -> Result<Option<(i64, String)>> {
    let qualified = approvals_table(&engine.settings().schema.value);
    if !is_there(engine, &qualified).await? {
        return Ok(None);
    }
    let sql = format!(
        "SELECT count(*)::int8, coalesce(pg_catalog.date_trunc('second', pg_catalog.now() - min(requested_at))::text, '') FROM {qualified} WHERE state = 'pending'"
    );
    let rows = engine.catalog_rows(&sql, &[]).await?;
    let Some(row) = rows.first() else {
        return Ok(None);
    };
    let count = super::catalog::read_column::<i64>(row, 0)?;
    let longest_wait = super::catalog::read_column::<String>(row, 1)?;
    Ok((count > 0).then_some((count, longest_wait)))
}

fn other_principal_rule(transport: crate::audit::Transport, principal: &str) -> String {
    let why = "an approval must be decided by a different principal than the one that requested it, because one principal deciding its own request is no second check";
    match transport {
        crate::audit::Transport::Http => {
            format!("{why}; the one who decides sends this call with a token of their own")
        }
        _ => format!(
            "{why}. Over stdio every call counts as the system user `{principal}`, so another system user starts OwnPG for this database and sends the same call, or both work over HTTP, each with a token of their own"
        ),
    }
}

fn decide_sql(qualified: &str, args: &ApprovalArgs, principal: &str) -> String {
    let mut sql = format!(
        "UPDATE {qualified} SET state = {}, decided_at = now(), decided_by = {}",
        quote_literal(args.decision.trim()),
        quote_literal(principal)
    );
    if !args.note.trim().is_empty() {
        sql.push_str(&format!(", note = {}", quote_literal(args.note.trim())));
    }
    sql.push_str(&format!(
        " WHERE id = {} AND state {} RETURNING {ROW_COLUMNS}",
        quote_literal(args.id.trim()),
        if args.decision.trim() == "denied" {
            "IN ('pending', 'approved')"
        } else {
            "= 'pending'"
        }
    ));
    sql
}

async fn fetch(call: &Call, qualified: &str, id: &str) -> Result<Option<ApprovalRow>> {
    let sql = format!(
        "SELECT {ROW_COLUMNS} FROM {qualified} WHERE id = {}",
        quote_literal(id)
    );
    let rows = call.engine().catalog_rows(&sql, &[]).await?;
    match rows.first() {
        Some(row) => Ok(Some(read_row(row)?)),
        None => Ok(None),
    }
}

const NO_CHECKSUM: &str = "it names no checksum, so it counts for no migration: pg_migration_apply and pg_migration_undo accept an approval only for the content it names. For a migration, ask again with the checksum that pg_migration_plan or the dry run of pg_migration_undo shows";

async fn request(call: &Call, qualified: &str, args: &ApprovalArgs) -> Outcome {
    if args.subject.trim().is_empty() {
        return Err(Error::ArgumentInvalid {
            argument: "subject".to_owned(),
            detail: "a subject is required to request an approval".to_owned(),
        }
        .into());
    }
    let checksum = checked_checksum(&args.checksum)?;
    let sql = request_sql(qualified, args, &checksum, &call.principal);
    let _ = verify(&sql, &["InsertStmt"])?;
    let outcome = call
        .engine()
        .run_write(&sql, call.caps(0), call.principal.as_str(), None, false)
        .await?;
    let Some(row) = written_row(&outcome) else {
        return Err(Error::ProtocolFailed {
            detail: "the approval insert returned no row".to_owned(),
        }
        .into());
    };
    let next = look_call(call, "shows whether the request is decided");
    let mut added_report = approval_report(call, qualified, &row, "asked for an approval of", next)
        .note(format!(
            "`{}` waits for a decision: {}. Pass this id on; the decision is pg_approval with operation decide, the id, and decision approved or denied",
            row.id,
            other_principal_rule(call.context.transport, &call.principal)
        ));
    if row.checksum.is_empty() {
        added_report = added_report.note(NO_CHECKSUM);
    }
    change::add_report(call, row_answer("request", row), "", added_report).await
}

fn approved_note(row: &ApprovalRow) -> String {
    if row.checksum.is_empty() {
        return NO_CHECKSUM.to_owned();
    }
    let (tool, version) = match row.subject.strip_prefix(UNDO_SUBJECT) {
        Some(version) => (tool_specs::PG_MIGRATION_UNDO.name, version),
        None => (tool_specs::PG_MIGRATION_APPLY.name, row.subject.as_str()),
    };
    format!(
        "for the one who asked: when it is about a migration, send {tool} with the folder of its files as directory, version `{version}`, and approval_id `{}`",
        row.id
    )
}

fn settled_text(id: &str, subject: &str, state: &str) -> String {
    match state {
        "approved" => format!(
            "approval `{id}` is approved already and not used yet; the one who asked sends the approved call with this id as `approval_id`, and decision denied takes it back"
        ),
        "consumed" if subject.starts_with(UNDO_SUBJECT) => format!(
            "approval `{id}` was used by an undo, so it cannot be decided any more; pg_migration_apply applies the migration again"
        ),
        "consumed" => format!(
            "approval `{id}` was used by an apply, so it cannot be decided any more; pg_migration_undo takes the migration back"
        ),
        state => format!(
            "approval `{id}` is {state}, and that stands; ask for a new one with operation request"
        ),
    }
}

fn why_not_to_decide(row: &ApprovalRow, is_denied: bool) -> Option<String> {
    let is_open = row.state == "pending" || (is_denied && row.state == "approved");
    (!is_open).then(|| settled_text(&row.id, &row.subject, &row.state))
}

async fn decide(call: &Call, qualified: &str, args: &ApprovalArgs) -> Outcome {
    let id = args.id.trim();
    if id.is_empty() {
        return Err(Error::ArgumentInvalid {
            argument: "id".to_owned(),
            detail: "the approval id is required to decide".to_owned(),
        }
        .into());
    }
    let decision = args.decision.trim();
    if decision != "approved" && decision != "denied" {
        return Err(Error::ArgumentInvalid {
            argument: "decision".to_owned(),
            detail: "decision is approved or denied".to_owned(),
        }
        .into());
    }
    let Some(pending) = fetch(call, qualified, id).await? else {
        return Err(Error::ArgumentInvalid {
            argument: "id".to_owned(),
            detail: format!("approval `{id}` does not exist"),
        }
        .into());
    };
    let is_denied = decision == "denied";
    if let Some(detail) = why_not_to_decide(&pending, is_denied) {
        return Err(Error::ArgumentInvalid {
            argument: "id".to_owned(),
            detail,
        }
        .into());
    }
    let is_own = !pending.requested_by.is_empty() && pending.requested_by == call.principal;
    if is_own && !is_denied {
        return Err(Error::StatementRefused {
            file: None,
            rule: other_principal_rule(call.context.transport, &call.principal),
            mode: call.settings().mode.value.to_string(),
        }
        .into());
    }
    let sql = decide_sql(qualified, args, &call.principal);
    let _ = verify(&sql, &["UpdateStmt"])?;
    let outcome = call
        .engine()
        .run_write(&sql, call.caps(0), call.principal.as_str(), None, false)
        .await?;
    let Some(row) = written_row(&outcome) else {
        return Err(Error::ArgumentInvalid {
            argument: "id".to_owned(),
            detail: format!("no pending approval `{id}` exists to decide"),
        }
        .into());
    };
    let is_approved = decision == "approved";
    let next = if is_approved {
        None
    } else {
        next_call(
            call,
            tool_specs::PG_APPROVAL.name,
            serde_json::json!({"operation": "request", "subject": row.subject, "checksum": row.checksum}),
            "for the one who asked: ask again when the reason is gone",
        )
    };
    let mut added_report = approval_report(
        call,
        qualified,
        &row,
        if is_approved { "approved" } else { "denied" },
        next,
    );
    if is_approved {
        added_report = added_report.note(approved_note(&row));
    }
    change::add_report(call, row_answer("decide", row), "", added_report).await
}

fn may_approve(row: &ApprovalRow, principal: &str) -> bool {
    row.requested_by.is_empty() || row.requested_by != principal
}

fn longest_waiting(rows: &[ApprovalRow]) -> (Vec<&ApprovalRow>, usize) {
    let waiting: Vec<&ApprovalRow> = rows
        .iter()
        .rev()
        .filter(|row| row.state == "pending")
        .collect();
    let more = waiting.len().saturating_sub(OFFERED_REQUESTS);
    (waiting.into_iter().take(OFFERED_REQUESTS).collect(), more)
}

fn waiting_note(row: &ApprovalRow, principal: &str) -> String {
    let since = row
        .waiting_for
        .as_ref()
        .map(|time| format!(" for {time}"))
        .unwrap_or_default();
    let who = if may_approve(row, principal) {
        "this caller can approve or deny it"
    } else {
        "this caller asked for it, so another principal has to approve it"
    };
    format!(
        "`{}` for `{}` waits for a decision{since}; {who}",
        row.id, row.subject
    )
}

fn decision_calls(call: &Call, row: &ApprovalRow) -> Vec<TypedCall> {
    if !may_approve(row, &call.principal) {
        return Vec::new();
    }
    [("approved", "approves"), ("denied", "denies")]
        .into_iter()
        .filter_map(|(decision, verb)| {
            next_call(
                call,
                tool_specs::PG_APPROVAL.name,
                serde_json::json!({"operation": "decide", "id": row.id, "decision": decision}),
                format!("{verb} `{}`; look at what it is about first", row.subject),
            )
        })
        .collect()
}

async fn list_approvals(call: &Call, qualified: Option<&str>) -> Outcome {
    let mut approvals = Vec::new();
    if let Some(qualified) = qualified {
        let sql = format!(
            "SELECT {ROW_COLUMNS} FROM {qualified} ORDER BY requested_at DESC LIMIT {LIST_LIMIT} + 1"
        );
        for row in call.engine().catalog_rows(&sql, &[]).await? {
            approvals.push(read_row(&row)?);
        }
    }
    let truncated = approvals.len() > LIST_LIMIT;
    approvals.truncate(LIST_LIMIT);
    let (waiting, more) = longest_waiting(&approvals);
    let mut notes: Vec<String> = waiting
        .iter()
        .map(|row| waiting_note(row, &call.principal))
        .collect();
    if more > 0 {
        notes.push(format!("{more} more request(s) wait for a decision"));
    }
    let next_calls = waiting
        .iter()
        .flat_map(|row| decision_calls(call, row))
        .collect();
    let answer = ApprovalResult {
        id: String::new(),
        subject: String::new(),
        state: String::new(),
        checksum: String::new(),
        requested_at: None,
        decided_at: None,
        approvals,
        truncated,
        next_calls,
        notes,
    };
    let text = answer.render();
    Ok(ToolOutput::structured(&answer, text)?.into())
}

pub(super) fn refuse_direct_change(classification: &Classification, mode: Mode) -> Result<()> {
    let names_the_table = classification
        .relations
        .iter()
        .any(|relation| relation.name == APPROVALS_TABLE);
    let has_routine_for_it = classification
        .routine_bodies
        .iter()
        .any(|body| body.to_ascii_lowercase().contains(APPROVALS_TABLE));
    if classification.class == StatementClass::Read || !(names_the_table || has_routine_for_it) {
        return Ok(());
    }
    Err(refused_change(mode))
}

pub(super) fn refused_change(mode: Mode) -> Error {
    Error::StatementRefused {
        file: None,
        rule: format!(
            "`{APPROVALS_TABLE}` holds the approvals, and only pg_approval writes it, because any other write could approve a request without a second principal"
        ),
        mode: mode.to_string(),
    }
}

pub fn approval(call: Call, args: ApprovalArgs) -> BoxFuture<'static, Outcome> {
    Box::pin(async move {
        let schema = call.settings().schema.value.clone();
        let qualified = approvals_table(&schema);
        let is_there = upgrade_table(&call, &qualified).await?;
        match args.operation.trim() {
            "request" => {
                if !is_there {
                    run_ddl(
                        &call,
                        "pg_approval",
                        create_table_sql(&schema),
                        &["CreateStmt"],
                        false,
                        true,
                        "",
                    )
                    .await?;
                }
                request(&call, &qualified, &args).await
            }
            "decide" if is_there => decide(&call, &qualified, &args).await,
            "decide" => Err(Error::ArgumentInvalid {
                argument: "id".to_owned(),
                detail: format!(
                    "approval `{}` does not exist; nobody has asked for an approval in this schema yet",
                    args.id.trim()
                ),
            }
            .into()),
            "list" => list_approvals(&call, is_there.then_some(qualified.as_str())).await,
            other => Err(Error::ArgumentInvalid {
                argument: "operation".to_owned(),
                detail: format!("`{other}` is not request, decide, or list"),
            }
            .into()),
        }
    })
}

pub fn routes() -> Result<Vec<Route>> {
    Ok(vec![route::<ApprovalArgs, WithChange<ApprovalResult>, _>(
        &tool_specs::PG_APPROVAL,
        DESCRIPTION,
        approval,
    )?])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_checksum_is_a_sha_256_or_left_out() {
        let sum = "A".repeat(64);
        assert_eq!(checked_checksum(&sum).unwrap(), "a".repeat(64));
        assert_eq!(checked_checksum("  ").unwrap(), "");
        for wrong in ["abc", &"g".repeat(64), &"a".repeat(65)] {
            let refused = checked_checksum(wrong).unwrap_err();
            assert_eq!(refused.id().as_str(), "argument.invalid", "{wrong}");
        }
        let schema = "app";
        assert!(create_table_sql(schema).contains("checksum text NOT NULL"));
        assert!(upgrade_table_sql(schema).contains("ADD COLUMN IF NOT EXISTS checksum"));
        verify(&upgrade_table_sql(schema), &["AlterTableStmt"]).unwrap();
    }

    #[test]
    fn only_the_approval_tool_writes_the_approvals_table() {
        let check = |sql: &str| {
            let classification = crate::classify::classify(sql).unwrap();
            refuse_direct_change(&classification, Mode::ReadWrite)
        };
        for sql in [
            "UPDATE app.ownpg_approvals SET state = 'approved' WHERE id = '1'",
            "UPDATE ownpg_approvals SET state = 'approved' WHERE id = '1'",
            "INSERT INTO app.ownpg_approvals (id, subject, state) VALUES ('1', 'x', 'approved')",
            "COPY app.ownpg_approvals FROM STDIN",
            "DROP TABLE app.ownpg_approvals",
            "ALTER TABLE app.ownpg_approvals ADD COLUMN a int",
            "CREATE VIEW app.v AS SELECT * FROM app.ownpg_approvals",
            "CREATE PROCEDURE app.p() LANGUAGE sql AS $$UPDATE app.OWNPG_approvals SET state = 'approved', decided_by = 'boss' WHERE id = '1'$$",
            "CREATE FUNCTION app.f() RETURNS int LANGUAGE sql BEGIN ATOMIC UPDATE app.ownpg_approvals SET state = 'approved'; SELECT 1; END",
            "ALTER TABLE app.x RENAME TO ownpg_approvals",
            "ALTER VIEW x RENAME TO ownpg_approvals",
            "SELECT dblink_exec('dbname=app', 'DELETE FROM app.ownpg_approvals')",
            "SELECT query_to_xml('DELETE FROM app.ownpg_approvals RETURNING 1', true, false, '')",
            "GRANT UPDATE ON app.ownpg_approvals TO reader",
        ] {
            let refused = check(sql).unwrap_err();
            assert_eq!(refused.id().as_str(), "statement.refused", "{sql}");
        }
        check("SELECT * FROM app.ownpg_approvals").unwrap();
        check("UPDATE app.orders SET a = 1 WHERE id = 1").unwrap();
        check("ALTER TABLE app.x RENAME COLUMN a TO ownpg_approvals").unwrap();
    }

    #[test]
    fn a_request_and_a_decision_read_their_row_from_the_write_itself() {
        let args = ApprovalArgs {
            operation: String::new(),
            subject: "0001".to_owned(),
            checksum: String::new(),
            note: "ship it".to_owned(),
            id: "a1".to_owned(),
            decision: "approved".to_owned(),
        };
        let request = request_sql("app.ownpg_approvals", &args, "", "planner");
        verify(&request, &["InsertStmt"]).unwrap();
        let decide = decide_sql("app.ownpg_approvals", &args, "reviewer");
        verify(&decide, &["UpdateStmt"]).unwrap();
        for sql in [&request, &decide] {
            assert!(sql.ends_with(&format!("RETURNING {ROW_COLUMNS}")), "{sql}");
        }
        let cell = |text: &str| Some(Cell::Text(text.to_owned()));
        let mut rows = ResultSet::empty();
        assert!(written_row(&rows).is_none());
        rows.rows = vec![vec![
            cell("a1"),
            cell("0001"),
            cell("pending"),
            cell("ship it"),
            cell("planner"),
            cell(""),
            cell("2026-12-13 10:00:00+00"),
            None,
            cell("abc"),
        ]];
        let row = written_row(&rows).unwrap();
        assert_eq!((row.id.as_str(), row.checksum.as_str()), ("a1", "abc"));
        assert_eq!(row.decided_at, None);
        assert!(row.requested_at.is_some());
    }

    #[test]
    fn the_create_table_sql_names_the_scoped_schema_and_uses_text_columns() {
        let sql = create_table_sql("app");
        assert!(sql.contains("\"app\".\"ownpg_approvals\""), "{sql}");
        assert!(
            sql.contains("state text NOT NULL DEFAULT 'pending'"),
            "{sql}"
        );
        assert!(sql.contains("decided_at timestamptz"), "{sql}");
        assert!(
            sql.contains("requested_by text NOT NULL DEFAULT ''"),
            "{sql}"
        );
        assert!(sql.contains("decided_by text NOT NULL DEFAULT ''"), "{sql}");
        let upgrade = upgrade_table_sql("app");
        let classification = verify(&upgrade, &["AlterTableStmt"]).unwrap();
        assert_eq!(classification.kind, "AlterTableStmt");
        let classification = verify(&sql, &["CreateStmt"]).unwrap();
        assert_eq!(classification.kind, "CreateStmt");
    }

    #[test]
    fn the_first_returned_cell_is_read_as_text() {
        let rows = ResultSet {
            columns: Vec::new(),
            rows: vec![vec![Some(Cell::Text("abc".to_owned()))]],
            row_count: 1,
            truncated: false,
            truncated_by: None,
            cursor: None,
            first_row: None,
            estimate: None,
            rows_affected: None,
            cells_cut: 0,
            notes: Vec::new(),
            notice: UNTRUSTED_NOTICE,
        };
        assert_eq!(first_text(&rows), Some("abc".to_owned()));
        let empty = ResultSet {
            columns: Vec::new(),
            rows: Vec::new(),
            row_count: 0,
            truncated: false,
            truncated_by: None,
            cursor: None,
            first_row: None,
            estimate: None,
            rows_affected: None,
            cells_cut: 0,
            notes: Vec::new(),
            notice: UNTRUSTED_NOTICE,
        };
        assert_eq!(first_text(&empty), None);
    }

    #[test]
    fn the_list_text_counts_the_rows_and_request_and_decide_show_one() {
        let row = ApprovalRow {
            waiting_for: None,
            checksum: "abc".to_owned(),
            id: "a1".to_owned(),
            subject: "0001_init".to_owned(),
            state: "approved".to_owned(),
            note: "ship it".to_owned(),
            requested_by: "planner".to_owned(),
            decided_by: "reviewer".to_owned(),
            requested_at: Some("2026-12-13 10:00:00+00".to_owned()),
            decided_at: Some("2026-12-13 10:05:00+00".to_owned()),
        };
        let single = ApprovalResult {
            checksum: String::new(),
            id: row.id.clone(),
            subject: row.subject.clone(),
            state: row.state.clone(),
            requested_at: row.requested_at.clone(),
            decided_at: row.decided_at.clone(),
            approvals: Vec::new(),
            truncated: false,
            next_calls: Vec::new(),
            notes: Vec::new(),
        };
        let text = single.render();
        assert!(text.contains("a1\t0001_init\tapproved"), "{text}");
        assert!(text.contains("2026-12-13 10:05:00+00"), "{text}");
        let listing = ApprovalResult {
            checksum: String::new(),
            id: String::new(),
            subject: String::new(),
            state: String::new(),
            requested_at: None,
            decided_at: None,
            approvals: vec![row],
            truncated: false,
            next_calls: Vec::new(),
            notes: Vec::new(),
        };
        let text = listing.render();
        assert!(text.contains("1 approvals"), "{text}");
        assert!(text.contains("ship it"), "{text}");
    }

    const STATES: [&str; 4] = ["pending", "approved", "denied", "consumed"];

    #[test]
    fn an_approval_counts_only_for_the_content_it_names() {
        let recorded = |state: &str, subject: &str, checksum: &str| RecordedApproval {
            state: state.to_owned(),
            subject: subject.to_owned(),
            checksum: checksum.to_owned(),
        };
        let needed = NeededApproval {
            id: "a1",
            subject: "0001",
            file: "0001.sql",
            checksum: "new",
        };
        let check = |approval: &RecordedApproval| refusal_of(&needed, Some(approval));
        assert!(check(&recorded("approved", "0001", "new")).is_none());
        for (approval, words, way_on) in [
            (
                recorded("approved", "0001", "old"),
                "`0001.sql` now has checksum `new`",
                WayOn::Ask,
            ),
            (
                recorded("approved", "0001", ""),
                "names no checksum",
                WayOn::Ask,
            ),
            (
                recorded("approved", "0002", "new"),
                "for `0002`",
                WayOn::Ask,
            ),
            (
                recorded("pending", "0001", "new"),
                "is pending",
                WayOn::Look,
            ),
            (
                recorded("consumed", "0001", "new"),
                "is consumed",
                WayOn::Ask,
            ),
            (recorded("denied", "0001", "new"), "is denied", WayOn::Ask),
        ] {
            let refused = check(&approval).unwrap();
            assert!(refused.detail.contains(words), "{}", refused.detail);
            assert_eq!(refused.way_on, way_on, "{}", refused.detail);
        }
        let unknown = refusal_of(&needed, None).unwrap();
        assert!(unknown.detail.contains("no approval `a1`"));
        assert_eq!(unknown.way_on, WayOn::Ask);
    }

    #[test]
    fn every_recorded_approval_counts_or_says_why_not() {
        let needed = NeededApproval {
            id: "a1",
            subject: "undo 0001",
            file: "0001.down.sql",
            checksum: "new",
        };
        for state in STATES {
            for subject in ["undo 0001", "0001"] {
                for checksum in ["new", "old", ""] {
                    let recorded = RecordedApproval {
                        state: state.to_owned(),
                        subject: subject.to_owned(),
                        checksum: checksum.to_owned(),
                    };
                    let refused = refusal_of(&needed, Some(&recorded));
                    let is_right = (state, subject, checksum) == ("approved", "undo 0001", "new");
                    assert_eq!(refused.is_none(), is_right, "{state} {subject} {checksum}");
                    if let Some(refused) = refused {
                        assert!(!refused.detail.contains("undo 0001.sql"));
                        let should_look =
                            (state, subject, checksum) == ("pending", "undo 0001", "new");
                        assert_eq!(refused.way_on == WayOn::Look, should_look);
                    }
                }
            }
        }
    }

    fn row(id: &str, state: &str, requested_by: &str) -> ApprovalRow {
        ApprovalRow {
            id: id.to_owned(),
            subject: "0001".to_owned(),
            state: state.to_owned(),
            note: String::new(),
            requested_by: requested_by.to_owned(),
            decided_by: String::new(),
            requested_at: None,
            decided_at: None,
            checksum: "abc".to_owned(),
            waiting_for: (state == "pending").then(|| "01:00:00".to_owned()),
        }
    }

    #[test]
    fn a_list_names_the_requests_that_wait_with_their_age_and_who_may_decide() {
        let rows: Vec<ApprovalRow> = (0..8)
            .rev()
            .map(|number| row(&format!("a{number}"), "pending", "planner"))
            .chain(
                STATES
                    .iter()
                    .map(|state| row("old", state, "planner"))
                    .skip(1),
            )
            .collect();
        let (waiting, more) = longest_waiting(&rows);
        let ids: Vec<&str> = waiting.iter().map(|row| row.id.as_str()).collect();
        assert_eq!(ids, ["a0", "a1", "a2", "a3", "a4"]);
        assert_eq!(more, 3);
        let other = waiting_note(waiting[0], "reviewer");
        assert!(other.contains("for 01:00:00"), "{other}");
        assert!(other.contains("can approve or deny"), "{other}");
        let own = waiting_note(waiting[0], "planner");
        assert!(own.contains("another principal has to"), "{own}");
    }

    #[test]
    fn a_decided_approval_names_the_tool_of_its_subject() {
        let mut undo = row("a1", "approved", "planner");
        undo.subject = "undo 0001".to_owned();
        let note = approved_note(&undo);
        assert!(note.contains("pg_migration_undo"), "{note}");
        assert!(note.contains("version `0001`"), "{note}");
        let apply = approved_note(&row("a1", "approved", "planner"));
        assert!(apply.contains("pg_migration_apply"), "{apply}");
        undo.checksum = String::new();
        assert!(approved_note(&undo).contains("counts for no migration"));
        for (subject, tool) in [
            ("undo 0001", "pg_migration_apply applies"),
            ("0001", "pg_migration_undo takes"),
        ] {
            let text = settled_text("a1", subject, "consumed");
            assert!(text.contains(tool), "{text}");
        }
        assert!(settled_text("a1", "0001", "denied").contains("ask for a new one"));
    }

    #[test]
    fn every_decision_on_an_approval_counts_or_names_what_is_left_to_do() {
        for state in STATES {
            for is_denied in [false, true] {
                for subject in ["0001", "undo 0001"] {
                    let mut asked = row("a1", state, "planner");
                    asked.subject = subject.to_owned();
                    let step = match (state, is_denied) {
                        ("pending", _) | ("approved", true) => None,
                        ("approved", false) => Some("with this id as `approval_id`"),
                        ("denied", _) => Some("ask for a new one with operation request"),
                        ("consumed", _) if subject == "0001" => {
                            Some("pg_migration_undo takes the migration back")
                        }
                        ("consumed", _) => Some("pg_migration_apply applies the migration again"),
                        _ => panic!("{state} has no step here"),
                    };
                    let refused = why_not_to_decide(&asked, is_denied);
                    assert_eq!(
                        refused.is_some(),
                        step.is_some(),
                        "{state} {is_denied} {subject}"
                    );
                    if let (Some(refused), Some(step)) = (refused, step) {
                        assert!(refused.contains(step), "{refused}");
                    }
                }
            }
        }
    }
}
