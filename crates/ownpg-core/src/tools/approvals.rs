use futures_util::future::BoxFuture;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use super::ddl::run_ddl;
use super::{Call, Outcome, Route, ToolOutput, route};
use crate::error::{Error, Result};
use crate::render::{quote_identifier, quote_literal, verify};
use crate::shape::{Cell, ResultSet, UNTRUSTED_NOTICE};
use crate::tool_specs;

const DESCRIPTION: &str = "Request, decide, or list an approval in the schema's ownpg_approvals table. operation=request inserts a pending approval for subject and returns its id and timestamps; operation=decide sets an existing pending approval that id names to approved or denied, and refuses when no pending row matches; operation=list returns up to 200 approvals, newest first. The table is created when it is absent, with text columns only.";

const APPROVALS_TABLE: &str = "ownpg_approvals";
const LIST_LIMIT: u32 = 200;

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
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, JsonSchema)]
pub struct ApprovalResult {
    pub id: String,
    pub subject: String,
    pub state: String,
    pub requested_at: Option<String>,
    pub decided_at: Option<String>,
    pub approvals: Vec<ApprovalRow>,
}

impl ApprovalResult {
    fn render(&self) -> String {
        let mut text = format!("{UNTRUSTED_NOTICE}\n");
        if self.id.is_empty() {
            text.push_str(&format!("{} approvals\n", self.approvals.len()));
        } else {
            text.push_str(&format!(
                "{}\t{}\t{}\t{}\t{}\n",
                self.id,
                self.subject,
                self.state,
                self.requested_at.as_deref().unwrap_or(""),
                self.decided_at.as_deref().unwrap_or("")
            ));
        }
        for row in &self.approvals {
            text.push_str(&format!(
                "{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\n",
                row.id,
                row.subject,
                row.state,
                row.note,
                row.requested_by,
                row.decided_by,
                row.requested_at.as_deref().unwrap_or(""),
                row.decided_at.as_deref().unwrap_or("")
            ));
        }
        text
    }
}

fn create_table_sql(schema: &str) -> String {
    format!(
        "CREATE TABLE IF NOT EXISTS {}.{} (id text PRIMARY KEY, subject text NOT NULL, state text NOT NULL DEFAULT 'pending', note text NOT NULL DEFAULT '', requested_by text NOT NULL DEFAULT '', decided_by text NOT NULL DEFAULT '', requested_at timestamptz NOT NULL DEFAULT now(), decided_at timestamptz)",
        quote_identifier(schema),
        quote_identifier(APPROVALS_TABLE)
    )
}

fn upgrade_table_sql(schema: &str) -> String {
    format!(
        "ALTER TABLE IF EXISTS {}.{} ADD COLUMN IF NOT EXISTS requested_by text NOT NULL DEFAULT '', ADD COLUMN IF NOT EXISTS decided_by text NOT NULL DEFAULT ''",
        quote_identifier(schema),
        quote_identifier(APPROVALS_TABLE)
    )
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
    })
}

fn first_text(rows: &ResultSet) -> Option<String> {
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

async fn fetch(call: &Call, qualified: &str, id: &str) -> Result<Option<ApprovalRow>> {
    let sql = format!(
        "SELECT id::text, subject::text, state::text, note::text, requested_by::text, decided_by::text, requested_at::text, decided_at::text FROM {qualified} WHERE id = {}",
        quote_literal(id)
    );
    let rows = call.engine().catalog_rows(&sql, &[]).await?;
    match rows.first() {
        Some(row) => Ok(Some(read_row(row)?)),
        None => Ok(None),
    }
}

async fn request(call: &Call, qualified: &str, args: &ApprovalArgs) -> Outcome {
    let subject = args.subject.trim();
    if subject.is_empty() {
        return Err(Error::ArgumentInvalid {
            argument: "subject".to_owned(),
            detail: "a subject is required to request an approval".to_owned(),
        }
        .into());
    }
    let sql = format!(
        "INSERT INTO {qualified} (id, subject, note, requested_by) VALUES (md5(random()::text || clock_timestamp()::text), {}, {}, {}) RETURNING id::text",
        quote_literal(subject),
        quote_literal(&args.note),
        quote_literal(&call.principal)
    );
    let _ = verify(&sql, &["InsertStmt"])?;
    let outcome = call
        .engine()
        .run_write(&sql, call.caps(0), call.principal.as_str(), None, false)
        .await?;
    let Some(id) = first_text(&outcome) else {
        return Err(Error::ProtocolFailed {
            detail: "the approval insert returned no id".to_owned(),
        }
        .into());
    };
    let Some(row) = fetch(call, qualified, &id).await? else {
        return Err(Error::ProtocolFailed {
            detail: format!("the approval `{id}` was inserted but could not be read back"),
        }
        .into());
    };
    let answer = ApprovalResult {
        id: row.id,
        subject: row.subject,
        state: row.state,
        requested_at: row.requested_at,
        decided_at: row.decided_at,
        approvals: Vec::new(),
    };
    let text = answer.render();
    Ok(ToolOutput::structured(&answer, text)?.into())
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
    if pending.state != "pending" {
        return Err(Error::ArgumentInvalid {
            argument: "id".to_owned(),
            detail: format!(
                "approval `{id}` is already {}, so there is nothing to decide",
                pending.state
            ),
        }
        .into());
    }
    if !pending.requested_by.is_empty() && pending.requested_by == call.principal {
        return Err(Error::StatementRefused { file: None,
            rule: "an approval must be decided by a different principal than the one that requested it, because one principal deciding its own request is no second check; request it with a token that differs from the one that decides".to_owned(),
            mode: call.settings().mode.value.to_string(),
        }
        .into());
    }
    let mut sql = format!(
        "UPDATE {qualified} SET state = {}, decided_at = now(), decided_by = {}",
        quote_literal(decision),
        quote_literal(&call.principal)
    );
    if !args.note.trim().is_empty() {
        sql.push_str(&format!(", note = {}", quote_literal(args.note.trim())));
    }
    sql.push_str(&format!(
        " WHERE id = {} AND state = 'pending'",
        quote_literal(id)
    ));
    let _ = verify(&sql, &["UpdateStmt"])?;
    let outcome = call
        .engine()
        .run_write(&sql, call.caps(0), call.principal.as_str(), None, false)
        .await?;
    if matches!(outcome.rows_affected, Some(0)) {
        return Err(Error::ArgumentInvalid {
            argument: "id".to_owned(),
            detail: format!("no pending approval `{id}` exists to decide"),
        }
        .into());
    }
    let Some(row) = fetch(call, qualified, id).await? else {
        return Err(Error::ArgumentInvalid {
            argument: "id".to_owned(),
            detail: format!("approval `{id}` does not exist"),
        }
        .into());
    };
    let answer = ApprovalResult {
        id: row.id,
        subject: row.subject,
        state: row.state,
        requested_at: row.requested_at,
        decided_at: row.decided_at,
        approvals: Vec::new(),
    };
    let text = answer.render();
    Ok(ToolOutput::structured(&answer, text)?.into())
}

async fn list_approvals(call: &Call, qualified: &str) -> Outcome {
    let sql = format!(
        "SELECT id::text, subject::text, state::text, note::text, requested_by::text, decided_by::text, requested_at::text, decided_at::text FROM {qualified} ORDER BY requested_at DESC LIMIT {LIST_LIMIT}"
    );
    let mut approvals = Vec::new();
    for row in call.engine().catalog_rows(&sql, &[]).await? {
        approvals.push(read_row(&row)?);
    }
    let answer = ApprovalResult {
        id: String::new(),
        subject: String::new(),
        state: String::new(),
        requested_at: None,
        decided_at: None,
        approvals,
    };
    let text = answer.render();
    Ok(ToolOutput::structured(&answer, text)?.into())
}

pub fn approval(call: Call, args: ApprovalArgs) -> BoxFuture<'static, Outcome> {
    Box::pin(async move {
        let schema = call.settings().schema.value.clone();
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
        run_ddl(
            &call,
            "pg_approval",
            upgrade_table_sql(&schema),
            &["AlterTableStmt"],
            false,
            true,
            "",
        )
        .await?;
        let qualified = format!(
            "{}.{}",
            quote_identifier(&schema),
            quote_identifier(APPROVALS_TABLE)
        );
        match args.operation.trim() {
            "request" => request(&call, &qualified, &args).await,
            "decide" => decide(&call, &qualified, &args).await,
            "list" => list_approvals(&call, &qualified).await,
            other => Err(Error::ArgumentInvalid {
                argument: "operation".to_owned(),
                detail: format!("`{other}` is not request, decide, or list"),
            }
            .into()),
        }
    })
}

pub fn routes() -> Result<Vec<Route>> {
    Ok(vec![route::<ApprovalArgs, ApprovalResult, _>(
        &tool_specs::PG_APPROVAL,
        DESCRIPTION,
        approval,
    )?])
}

#[cfg(test)]
mod tests {
    use super::*;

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
            notice: UNTRUSTED_NOTICE,
        };
        assert_eq!(first_text(&empty), None);
    }

    #[test]
    fn the_list_text_counts_the_rows_and_request_and_decide_show_one() {
        let row = ApprovalRow {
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
            id: row.id.clone(),
            subject: row.subject.clone(),
            state: row.state.clone(),
            requested_at: row.requested_at.clone(),
            decided_at: row.decided_at.clone(),
            approvals: Vec::new(),
        };
        let text = single.render();
        assert!(text.contains("a1\t0001_init\tapproved"), "{text}");
        assert!(text.contains("2026-12-13 10:05:00+00"), "{text}");
        let listing = ApprovalResult {
            id: String::new(),
            subject: String::new(),
            state: String::new(),
            requested_at: None,
            decided_at: None,
            approvals: vec![row],
        };
        let text = listing.render();
        assert!(text.contains("1 approvals"), "{text}");
        assert!(text.contains("ship it"), "{text}");
    }
}
