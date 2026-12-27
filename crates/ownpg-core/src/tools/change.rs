use futures_util::future::BoxFuture;
use rmcp::model::JsonObject;
use schemars::JsonSchema;
use serde::Serialize;
use serde_json::{Value, json};

use super::write::{DryRun, dry_run_reply};
use super::{AuditFacts, Call, Outcome, Reply, ToolFailure, ToolOutput};
use crate::audit::Decision;
use crate::classify::Classification;
use crate::error::{Error, Result};
use crate::render::{quote_identifier, verify};
use crate::shape::{Caps, UNTRUSTED_NOTICE};
use crate::tool_specs::{self, TargetLevel};

const PRIVILEGE_MISSING_STATE: &str = "42501";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, JsonSchema)]
pub struct TypedCall {
    pub tool: String,
    pub arguments: JsonObject,
    pub reason: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, JsonSchema)]
pub struct Check {
    pub has_passed: bool,
    pub detail: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, JsonSchema)]
pub struct Undo {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub call: Option<TypedCall>,
    pub note: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, JsonSchema)]
pub struct Change {
    pub operation: String,
    pub changed: String,
    pub statements: Vec<String>,
    pub check: Check,
    pub undo: Undo,
    #[serde(rename = "nextCalls", skip_serializing_if = "Vec::is_empty")]
    pub next_calls: Vec<TypedCall>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub notes: Vec<String>,
    #[serde(skip_serializing_if = "JsonObject::is_empty")]
    pub details: JsonObject,
    pub notice: &'static str,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, JsonSchema)]
#[serde(untagged)]
pub enum ChangeOutput {
    Change(Box<Change>),
    DryRun(DryRun),
}

impl Change {
    #[must_use]
    pub fn render(&self) -> String {
        let mut text = format!(
            "{}\ncheck: {} ({})\n",
            self.changed,
            if self.check.has_passed {
                "passed"
            } else {
                "failed"
            },
            self.check.detail
        );
        match &self.undo.call {
            Some(call) => text.push_str(&format!(
                "undo: {} {}\n",
                call.tool,
                Value::Object(call.arguments.clone())
            )),
            None => text.push_str(&format!("undo: {}\n", self.undo.note)),
        }
        for note in &self.notes {
            text.push_str(&format!("note: {note}\n"));
        }
        push_next_calls(&mut text, &self.next_calls);
        text
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RequiredPrivilege {
    pub needed: String,
    pub statement: String,
}

#[derive(Debug, Clone)]
pub struct Probe {
    pub sql: String,
    pub expected: Option<String>,
    pub detail: String,
}

#[derive(Debug, Clone)]
pub struct Report {
    pub operation: &'static str,
    pub changed: String,
    pub check: Probe,
    pub undo: Undo,
    pub next_calls: Vec<Option<TypedCall>>,
    pub notes: Vec<String>,
    pub details: JsonObject,
}

#[derive(Debug, Clone)]
pub struct Statement {
    pub sql: String,
    pub kinds: &'static [&'static str],
    pub destructive_reason: Option<String>,
    pub is_within_transaction: bool,
}

impl Statement {
    #[must_use]
    pub fn new(sql: impl Into<String>, kinds: &'static [&'static str]) -> Self {
        Self {
            sql: sql.into(),
            kinds,
            destructive_reason: None,
            is_within_transaction: false,
        }
    }

    #[must_use]
    pub const fn within_a_transaction(mut self) -> Self {
        self.is_within_transaction = true;
        self
    }

    #[must_use]
    pub fn with_destructive_reason(mut self, reason: impl Into<String>) -> Self {
        self.destructive_reason = Some(reason.into());
        self
    }

    fn classified(&self) -> Result<Classification> {
        let mut classification = verify(&self.sql, self.kinds)?;
        if classification.destructive_reason.is_none() {
            classification
                .destructive_reason
                .clone_from(&self.destructive_reason);
        }
        classification.returns_rows = false;
        classification.runs_outside_transaction &= !self.is_within_transaction;
        Ok(classification)
    }

    fn shown(&self) -> String {
        self.classified().map_or_else(
            |_| crate::secrets::text_without_secrets(&self.sql),
            |classification| crate::secrets::sql_without_secrets(&classification.kind, &self.sql),
        )
    }
}

#[derive(Debug, Clone, Copy)]
pub struct RunOptions<'a> {
    pub tool: &'static str,
    pub dry_run: bool,
    pub confirm: bool,
    pub transaction: &'a str,
    pub timeout: Option<std::time::Duration>,
}

pub(super) fn is_about_other_session(message: &str) -> bool {
    message.contains("terminate")
}

pub(super) fn is_missing_privilege(error: &Error) -> bool {
    matches!(
        error,
        Error::SqlFailed { sqlstate: Some(state), message }
            if state == PRIVILEGE_MISSING_STATE && !is_about_other_session(message)
    )
}

pub async fn with_required_privilege(
    call: &Call,
    failure: ToolFailure,
    required_privilege: &RequiredPrivilege,
) -> ToolFailure {
    if !is_missing_privilege(failure.error()) {
        return failure;
    }
    failure.replaced_by(Error::PrivilegeMissing {
        role: call.engine().details().role,
        privilege: required_privilege.needed.clone(),
        statement: required_privilege.statement.clone(),
    })
}

pub async fn connected_role(call: &Call) -> String {
    call.engine().details().role
}

#[must_use]
pub fn membership_privilege(owner: &str, role: &str) -> RequiredPrivilege {
    RequiredPrivilege {
        needed: format!("membership in the role `{owner}`, so it can hand objects to it"),
        statement: format!(
            "GRANT {} TO {}",
            quote_identifier(owner),
            quote_identifier(role)
        ),
    }
}

pub fn next_call(
    call: &Call,
    tool: &str,
    arguments: Value,
    reason: impl Into<String>,
) -> Option<TypedCall> {
    let spec = tool_specs::spec(tool)?;
    if !call.may_call(spec) {
        return None;
    }
    let mut arguments = arguments.as_object().cloned().unwrap_or_default();
    let served_settings = call.context.databases.served().settings();
    let call_settings = call.settings();
    if spec.target_level != TargetLevel::Server
        && call_settings.database.value != served_settings.database.value
        && !arguments.contains_key(super::DATABASE_ARGUMENT)
    {
        arguments.insert(
            super::DATABASE_ARGUMENT.to_owned(),
            json!(call_settings.database.value),
        );
    }
    if spec.target_level == TargetLevel::Schema
        && call_settings.schema.value != served_settings.schema.value
        && !arguments.contains_key(super::SCHEMA_ARGUMENT)
    {
        arguments.insert(
            super::SCHEMA_ARGUMENT.to_owned(),
            json!(call_settings.schema.value),
        );
    }
    Some(TypedCall {
        tool: tool.to_owned(),
        arguments,
        reason: reason.into(),
    })
}

pub(super) fn as_values(calls: impl IntoIterator<Item = Option<TypedCall>>) -> Vec<Value> {
    calls
        .into_iter()
        .flatten()
        .filter_map(|typed| serde_json::to_value(typed).ok())
        .collect()
}

pub(super) fn push_next_calls(text: &mut String, calls: &[TypedCall]) {
    for call in calls {
        text.push_str(&format!(
            "next: {} {} ({})\n",
            call.tool,
            Value::Object(call.arguments.clone()),
            call.reason
        ));
    }
}

#[must_use]
pub fn undo_with(call: Option<TypedCall>, note: impl Into<String>) -> Undo {
    Undo {
        call,
        note: note.into(),
    }
}

pub fn fetch_text<'a>(
    call: &'a Call,
    sql: &'a str,
    transaction: &'a str,
) -> BoxFuture<'a, Result<Option<String>>> {
    Box::pin(async move {
        let handle_id = Some(transaction.trim()).filter(|handle_id| !handle_id.is_empty());
        let caps = Caps {
            row_cap: 1,
            byte_cap: usize::MAX,
            cell_cap: usize::MAX,
        };
        let rows = match handle_id {
            Some(handle_id) => {
                call.engine()
                    .run_write(sql, caps, &call.principal, Some(handle_id), false)
                    .await?
            }
            None => call.engine().run_read(sql, caps).await?,
        };
        Ok(super::approvals::first_text(&rows))
    })
}

pub async fn run_probe(call: &Call, probe: &Probe, transaction: &str) -> Check {
    match fetch_text(call, &probe.sql, transaction).await {
        Ok(found) if found == probe.expected => Check {
            has_passed: true,
            detail: probe.detail.clone(),
        },
        Ok(found) => Check {
            has_passed: false,
            detail: format!(
                "{}: the catalog answered `{}` where `{}` was expected",
                probe.detail,
                found.as_deref().unwrap_or("nothing"),
                probe.expected.as_deref().unwrap_or("nothing")
            ),
        },
        Err(error) => Check {
            has_passed: false,
            detail: format!("{}: the check could not run: {error}", probe.detail),
        },
    }
}

pub async fn report_change(
    call: &Call,
    outcome: Outcome,
    transaction: &str,
    statements: Vec<String>,
    report: Report,
) -> Outcome {
    let tool_output = match outcome? {
        Reply::Output(tool_output) if tool_output.facts.decision != Some(Decision::DryRun) => {
            tool_output
        }
        other => return Ok(other),
    };
    let check = run_probe(call, &report.check, transaction).await;
    let mut notes = report.notes;
    if !transaction.trim().is_empty() {
        notes.push(INSIDE_A_TRANSACTION.to_owned());
    }
    let change = Change {
        operation: report.operation.to_owned(),
        changed: report.changed,
        statements,
        check,
        undo: report.undo,
        next_calls: report.next_calls.into_iter().flatten().collect(),
        notes,
        details: report.details,
        notice: UNTRUSTED_NOTICE,
    };
    let mut facts = tool_output.facts;
    facts.operation = Some(report.operation.to_owned());
    let text = change.render();
    Ok(ToolOutput::structured(&change, text)?
        .with_facts(facts)
        .into())
}

#[derive(Debug, Clone)]
pub enum Proof {
    Probe(Probe),
    Known(Check),
}

#[derive(Debug, Clone)]
pub struct AddedReport {
    pub changed: String,
    pub statements: Vec<String>,
    pub check: Proof,
    pub undo: Undo,
    pub next_calls: Vec<Option<TypedCall>>,
    pub notes: Vec<String>,
    pub details: JsonObject,
}

impl AddedReport {
    #[must_use]
    pub fn new(changed: impl Into<String>, check: Proof, undo: Undo) -> Self {
        Self {
            changed: changed.into(),
            statements: Vec::new(),
            check,
            undo,
            next_calls: Vec::new(),
            notes: Vec::new(),
            details: JsonObject::new(),
        }
    }

    #[must_use]
    pub fn next(mut self, call: Option<TypedCall>) -> Self {
        self.next_calls.push(call);
        self
    }

    #[must_use]
    pub fn note(mut self, note: impl Into<String>) -> Self {
        self.notes.push(note.into());
        self
    }

    #[must_use]
    pub fn detail(mut self, name: &str, detail_value: Value) -> Self {
        self.details.insert(name.to_owned(), detail_value);
        self
    }

    #[must_use]
    pub fn ran(mut self, sql: &str) -> Self {
        self.statements
            .push(crate::secrets::text_without_secrets(sql));
        self
    }
}

#[must_use]
pub fn first_cell_text(rows: &crate::shape::ResultSet) -> Option<String> {
    super::approvals::first_text(rows)
}

#[must_use]
pub fn known_check(has_passed: bool, detail: impl Into<String>) -> Proof {
    Proof::Known(Check {
        has_passed,
        detail: detail.into(),
    })
}

#[must_use]
pub fn probe(sql: impl Into<String>, expected: Option<&str>, detail: impl Into<String>) -> Proof {
    Proof::Probe(Probe {
        sql: sql.into(),
        expected: expected.map(str::to_owned),
        detail: detail.into(),
    })
}

#[must_use]
pub fn no_undo(note: impl Into<String>) -> Undo {
    undo_with(None, note)
}

#[must_use]
pub fn did_run(reply: &Reply) -> bool {
    matches!(reply, Reply::Output(output) if output.facts.decision != Some(Decision::DryRun))
}

#[must_use]
pub fn is_done(outcome: &Outcome) -> bool {
    outcome.as_ref().is_ok_and(did_run)
}

const INSIDE_A_TRANSACTION: &str =
    "this stands inside the open transaction; pg_transaction commit makes it permanent";

pub fn add_report<'a>(
    call: &'a Call,
    outcome: Outcome,
    transaction: &'a str,
    added_report: AddedReport,
) -> BoxFuture<'a, Outcome> {
    Box::pin(async move {
        if !is_done(&outcome) {
            return outcome;
        }
        let Ok(Reply::Output(mut output)) = outcome else {
            return outcome;
        };
        let check = match &added_report.check {
            Proof::Probe(probe) => run_probe(call, probe, transaction).await,
            Proof::Known(check) => check.clone(),
        };
        let mut notes = added_report.notes;
        if !transaction.trim().is_empty() {
            notes.push(INSIDE_A_TRANSACTION.to_owned());
        }
        let change = Change {
            operation: String::new(),
            changed: added_report.changed,
            statements: added_report.statements,
            check,
            undo: added_report.undo,
            next_calls: added_report.next_calls.into_iter().flatten().collect(),
            notes,
            details: added_report.details,
            notice: UNTRUSTED_NOTICE,
        };
        let shown = ToolOutput::structured(&change, change.render())?;
        if let (Some(answer_fields), Value::Object(added)) =
            (output.structured.as_object_mut(), shown.structured)
        {
            for (name, field_value) in added {
                match (answer_fields.get_mut(&name), field_value) {
                    (Some(Value::Array(notes)), Value::Array(more)) if name == "notes" => {
                        notes.extend(more);
                    }
                    (Some(_), _) => {}
                    (None, _) if name == "operation" => {}
                    (None, field_value) => {
                        answer_fields.insert(name, field_value);
                    }
                }
            }
        }
        if !output.text.is_empty() && !output.text.ends_with('\n') {
            output.text.push('\n');
        }
        output.text.push_str(&shown.text);
        Ok(output.into())
    })
}

#[derive(Debug)]
pub struct WithChange<T>(std::marker::PhantomData<T>);

impl<T: JsonSchema> JsonSchema for WithChange<T> {
    fn schema_name() -> std::borrow::Cow<'static, str> {
        format!("{}WithChange", T::schema_name()).into()
    }

    fn json_schema(generator: &mut schemars::SchemaGenerator) -> schemars::Schema {
        let mut schema = T::json_schema(generator);
        let schema_object = schema.ensure_object();
        let properties = schema_object
            .entry("properties".to_owned())
            .or_insert_with(|| json!({}));
        if let Some(properties) = properties.as_object_mut() {
            for (name, kind) in [
                ("changed", "string"),
                ("check", "object"),
                ("undo", "object"),
                ("nextCalls", "array"),
                ("statements", "array"),
                ("details", "object"),
            ] {
                properties
                    .entry(name.to_owned())
                    .or_insert_with(|| json!({ "type": kind }));
            }
        }
        schema
    }
}

fn require_scopes(call: &Call, statements: &[Statement]) -> std::result::Result<(), ToolFailure> {
    for statement in statements {
        let classification = statement.classified()?;
        super::read::require_scope(
            call.scopes.as_deref(),
            super::read::scope_for_class(classification.class),
        )?;
    }
    Ok(())
}

pub async fn run(
    call: &Call,
    run: RunOptions<'_>,
    statements: Vec<Statement>,
    required_privilege: &RequiredPrivilege,
    report: Report,
) -> Outcome {
    let (reply, shown) = apply(call, run, statements, required_privilege).await?;
    report_change(call, Ok(reply), run.transaction, shown, report).await
}

pub(super) async fn roll_back_change(call: &Call, handle: &str) {
    let engine = call.engine();
    let rolled_back =
        crate::engine::outside_the_call(engine.rollback(handle, &call.principal)).await;
    if let Err(error) = rolled_back {
        tracing::debug!(%error, "the unfinished change was rolled back by the server");
    }
}

pub async fn apply(
    call: &Call,
    run: RunOptions<'_>,
    statements: Vec<Statement>,
    required_privilege: &RequiredPrivilege,
) -> std::result::Result<(Reply, Vec<String>), ToolFailure> {
    require_scopes(call, &statements)?;
    let shown_statements: Vec<String> = statements.iter().map(Statement::shown).collect();
    if run.dry_run && statements.len() > 1 {
        let joined = shown_statements.join(";\n");
        let classification = statements
            .iter()
            .map(Statement::classified)
            .reduce(|first, next| match (first, next) {
                (Ok(first), Ok(next)) if first.destructive_reason.is_none() => Ok(Classification {
                    destructive_reason: next.destructive_reason,
                    ..first
                }),
                (first, Ok(_)) => first,
                (_, failed) => failed,
            })
            .ok_or_else(|| Error::ProtocolFailed {
                detail: "the call held no statement".to_owned(),
            })??;
        return dry_run_reply(&joined, &classification).map(|reply| (reply, shown_statements));
    }
    let own_handle = if statements.len() > 1 && run.transaction.trim().is_empty() {
        Some(
            call.engine()
                .begin_change(&call.principal)
                .await
                .map_err(ToolFailure::from)?
                .id,
        )
    } else {
        None
    };
    let handle = own_handle.as_deref().unwrap_or(run.transaction);
    let mut facts: Option<AuditFacts> = None;
    let mut last = Err(ToolFailure::from(Error::ProtocolFailed {
        detail: "the call held no statement".to_owned(),
    }));
    for statement in &statements {
        last = match statement.classified() {
            Ok(classification) => {
                super::write::execute_within(
                    call,
                    run.tool,
                    &statement.sql,
                    &classification,
                    run.dry_run,
                    run.confirm,
                    handle,
                    run.timeout,
                )
                .await
            }
            Err(error) => Err(error.into()),
        };
        match &last {
            Ok(Reply::Output(output)) => facts = Some(joined(facts, &output.facts)),
            Err(failure) => facts = Some(joined(facts, failure.facts())),
            Ok(Reply::InputRequired(_)) => {}
        }
        if !matches!(last, Ok(Reply::Output(_))) {
            break;
        }
    }
    if let Some(own) = &own_handle {
        let engine = call.engine();
        if matches!(last, Ok(Reply::Output(_)))
            && let Err(error) = engine.commit(own, &call.principal).await
        {
            last = Err(error.into());
        }
        if !matches!(last, Ok(Reply::Output(_))) {
            roll_back_change(call, own).await;
        }
    }
    let facts = facts.unwrap_or_default();
    match last {
        Ok(Reply::Output(output)) => Ok((output.with_facts(facts).into(), shown_statements)),
        Ok(reply) => Ok((reply, shown_statements)),
        Err(failure) => {
            Err(with_required_privilege(call, failure.with_facts(facts), required_privilege).await)
        }
    }
}

fn joined(before: Option<AuditFacts>, next: &AuditFacts) -> AuditFacts {
    let Some(mut facts) = before else {
        return next.clone();
    };
    let both = |first: Option<String>, second: &Option<String>, between: &str| match (first, second)
    {
        (Some(first), Some(second)) => Some(format!("{first}{between}{second}")),
        (first, second) => first.or_else(|| second.clone()),
    };
    facts.statement = both(facts.statement.take(), &next.statement, "; ")
        .map(|text| crate::shape::cut_graphemes(&text, crate::audit::SHORT_STATEMENT_CAP));
    facts.statement_hash = both(facts.statement_hash.take(), &next.statement_hash, "+");
    for relation in &next.relations {
        if !facts.relations.contains(relation) {
            facts.relations.push(relation.clone());
        }
    }
    facts.operation.clone_from(&next.operation);
    facts.decision = next.decision.or(facts.decision);
    facts.rows_affected = match (facts.rows_affected, next.rows_affected) {
        (Some(first), Some(second)) => Some(first.saturating_add(second)),
        (first, second) => first.or(second),
    };
    facts
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_change_shows_its_check_its_undo_and_the_next_calls() {
        let typed = |tool: &str| TypedCall {
            tool: tool.to_owned(),
            arguments: json!({"operation": "drop"}).as_object().cloned().unwrap(),
            reason: "why".to_owned(),
        };
        let change = Change {
            operation: "create".to_owned(),
            changed: "created x".to_owned(),
            statements: vec!["CREATE SCHEMA x".to_owned()],
            check: Check {
                has_passed: true,
                detail: "the catalog lists it".to_owned(),
            },
            undo: undo_with(Some(typed("pg_schema")), "drops it"),
            next_calls: vec![typed("pg_table")],
            notes: vec!["one note".to_owned()],
            details: JsonObject::new(),
            notice: UNTRUSTED_NOTICE,
        };
        let text = change.render();
        for part in [
            "check: passed",
            "undo: pg_schema {\"operation\":\"drop\"}",
            "next: pg_table",
            "note: one note",
        ] {
            assert!(text.contains(part), "{text}");
        }
        let shown = serde_json::to_value(&change).unwrap();
        assert_eq!(shown["nextCalls"][0]["tool"], "pg_table");
        assert_eq!(shown["undo"]["call"]["tool"], "pg_schema");
        assert!(shown.get("details").is_none());
        let none = Change {
            undo: undo_with(None, "nothing brings it back"),
            ..change
        };
        assert!(none.render().contains("undo: nothing brings it back"));
    }

    #[test]
    fn the_audit_line_names_every_statement_of_a_change() {
        let facts = |statement: &str, relation: &str, rows: u64| AuditFacts {
            statement: Some(statement.to_owned()),
            statement_hash: Some(statement.len().to_string()),
            relations: vec![relation.to_owned()],
            rows_affected: Some(rows),
            ..AuditFacts::default()
        };
        let first = joined(None, &facts("ALTER TABLE a ADD b int", "app.a", 1));
        let all = joined(Some(first), &facts("COMMENT ON TABLE c IS $1", "app.c", 2));
        let text = all.statement.unwrap();
        assert!(
            text.contains("ALTER TABLE") && text.contains("COMMENT"),
            "{text}"
        );
        assert_eq!(all.relations, ["app.a", "app.c"]);
        assert_eq!(all.rows_affected, Some(3));
        assert_eq!(all.statement_hash.as_deref(), Some("23+24"));
    }

    #[test]
    fn only_a_permission_error_becomes_a_missing_privilege() {
        let refused = |state: &str| Error::SqlFailed {
            sqlstate: Some(state.to_owned()),
            message: String::new(),
        };
        assert!(is_missing_privilege(&refused("42501")));
        assert!(!is_missing_privilege(&refused("42P01")));
        assert!(!is_missing_privilege(&Error::SqlFailed {
            sqlstate: Some("42501".to_owned()),
            message: "permission denied to terminate process".to_owned(),
        }));
        let required_privilege = membership_privilege("boss", "app");
        assert_eq!(required_privilege.statement, "GRANT \"boss\" TO \"app\"");
    }
}
