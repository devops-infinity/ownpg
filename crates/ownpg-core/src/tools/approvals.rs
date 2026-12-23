use futures_util::future::BoxFuture;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use super::change::{self, AddedReport, TypedCall, WithChange, next_call};
use super::ddl::run_ddl;
use super::{AuditFacts, Call, Outcome, Route, ToolFailure, ToolOutput, route};
use crate::classify::{Classification, StatementClass};
use crate::config::Mode;
use crate::error::{Error, Result};
use crate::render::{quote_identifier, quote_literal, verify};
use crate::shape::{Cell, ResultSet, UNTRUSTED_NOTICE};
use crate::tool_specs;

const DESCRIPTION: &str = "Request, decide, or list an approval in the schema's ownpg_approvals table. operation=request inserts a pending approval for subject and returns its id and timestamps; for a migration, pass the checksum of the file from pg_migration_plan, because pg_migration_apply accepts an approval only for the content it names; operation=decide sets the pending approval that id names to approved or denied, and can still deny an approved one until an apply has used it; approving takes another principal than the one who asked; operation=list returns up to 200 approvals, newest first. The first request creates the table, with text columns only.";

pub(super) const APPROVALS_TABLE: &str = "ownpg_approvals";
const ROW_COLUMNS: &str = "id::text, subject::text, state::text, note::text, requested_by::text, decided_by::text, requested_at::text, decided_at::text, checksum::text";
const SHA256_HEX_CHARS: usize = 64;
const LIST_LIMIT: usize = 200;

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

pub(super) async fn upgrade_table(
    call: &Call,
    qualified: &str,
) -> std::result::Result<bool, ToolFailure> {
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
    .await
    .map(|_| true)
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
    let next = next_call(
        call,
        tool_specs::PG_APPROVAL.name,
        serde_json::json!({"operation": "decide", "id": row.id, "decision": "approved"}),
        "for another principal: decide this request",
    );
    let added_report = approval_report(call, qualified, &row, "asked for an approval of", next);
    change::add_report(call, row_answer("request", row), "", added_report).await
}

fn approved_call(call: &Call, row: &ApprovalRow) -> Option<TypedCall> {
    const DIRECTORY: &str = "/absolute/path/of/the/migrations";
    if row.checksum.is_empty() {
        return None;
    }
    if row.subject.starts_with("undo ") {
        return next_call(
            call,
            tool_specs::PG_MIGRATION_UNDO.name,
            serde_json::json!({"directory": DIRECTORY, "approval_id": row.id}),
            "for the one who asked: undo what was approved",
        );
    }
    next_call(
        call,
        tool_specs::PG_MIGRATION_APPLY.name,
        serde_json::json!({"directory": DIRECTORY, "version": row.subject, "approval_id": row.id}),
        "for the one who asked: apply what was approved",
    )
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
    if pending.state != "pending" && !(is_denied && pending.state == "approved") {
        return Err(Error::ArgumentInvalid {
            argument: "id".to_owned(),
            detail: match pending.state.as_str() {
                "approved" => format!("approval `{id}` is approved already and not used yet"),
                "consumed" => format!(
                    "approval `{id}` was used by an apply, so it cannot be decided any more; pg_migration_undo takes the migration back"
                ),
                state => format!(
                    "approval `{id}` is {state}, and that stands; ask for a new one with operation request"
                ),
            },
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
        approved_call(call, &row)
    } else {
        next_call(
            call,
            tool_specs::PG_APPROVAL.name,
            serde_json::json!({"operation": "request", "subject": row.subject, "checksum": row.checksum}),
            "for the one who asked: ask again when the reason is gone",
        )
    };
    let added_report = approval_report(
        call,
        qualified,
        &row,
        if is_approved { "approved" } else { "denied" },
        next,
    );
    change::add_report(call, row_answer("decide", row), "", added_report).await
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
    let answer = ApprovalResult {
        id: String::new(),
        subject: String::new(),
        state: String::new(),
        checksum: String::new(),
        requested_at: None,
        decided_at: None,
        approvals,
        truncated,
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
        let qualified = format!(
            "{}.{}",
            quote_identifier(&schema),
            quote_identifier(APPROVALS_TABLE)
        );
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
        };
        let text = listing.render();
        assert!(text.contains("1 approvals"), "{text}");
        assert!(text.contains("ship it"), "{text}");
    }
}
