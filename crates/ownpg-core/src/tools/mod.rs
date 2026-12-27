mod added_reports;
pub mod alerts;
pub mod approvals;
pub mod backup;
mod backup_contents;
pub mod backup_lifecycle;
pub(crate) mod backup_place;
mod brief;
pub mod capacity;
pub mod cascade;
pub mod catalog;
pub mod change;
pub mod cluster;
pub mod compliance;
pub mod configure;
pub mod confirm;
pub mod copy_objects;
pub mod database;
pub mod ddl;
mod folder_permissions;
pub mod foreign;
pub mod guide;
pub mod health;
pub(crate) mod held_locks;
pub mod host;
pub(crate) mod leftover_files;
mod lifecycle_checks;
pub mod listing;
pub mod maintenance;
mod mask_guard;
pub mod masking;
pub mod migrations;
pub mod missing_privileges;
pub mod monitoring;
mod new_database;
pub mod objects;
pub mod point_in_time;
pub mod pooler;
pub mod read;
pub mod recovery;
pub mod replication_slot;
pub mod roles;
pub mod run_once;
pub mod schema;
mod sql_file;
pub mod statistics;
pub mod subscription;
pub mod tablespace;
pub mod topology;
pub mod transaction;
pub mod triage;
pub mod upgrade;
pub mod write;

use std::sync::Arc;

use futures_util::future::BoxFuture;
use rmcp::handler::server::tool::{schema_for_input, schema_for_output};
use rmcp::model::{
    CallToolResult, ContentBlock, InputRequiredResult, InputResponses, JsonObject, Tool,
};
use schemars::JsonSchema;
use serde::Serialize;
use serde::de::DeserializeOwned;

use crate::audit::{Decision, Sink, Transport};
use crate::config::{MAX_ROW_CAP, ResultText, Settings};
use crate::databases::Databases;
use crate::engine::Engine;
use crate::error::Error;
use crate::notices::{NoticeBoard, NoticeCall, Problem};
use crate::shape::{Caps, ResultSet};
use crate::tool_specs::{Obstacle, Standing, TargetLevel, ToolSpec};
use crate::watched_file::WatchedFile;

pub const LIST_CAP: usize = 200;

#[derive(Debug, Clone)]
pub struct Context {
    pub engine: Arc<Engine>,
    pub databases: Arc<Databases>,
    pub transport: Transport,
    pub audit: Arc<Sink>,
    pub gate: Arc<confirm::Gate>,
    pub policy: Arc<crate::server::policy::Policy>,
    pub notices: Arc<NoticeBoard>,
    pub masking: Arc<WatchedFile<masking::StoredRules>>,
    pub alert_rules: Arc<WatchedFile<alerts::StoredRules>>,
}

#[derive(Debug, Clone)]
pub struct Progress {
    pub peer: rmcp::service::Peer<rmcp::RoleServer>,
    pub token: rmcp::model::ProgressToken,
}

impl Progress {
    pub async fn report(&self, progress: f64, total_units: Option<f64>, message: String) {
        let mut progress_param =
            rmcp::model::ProgressNotificationParam::new(self.token.clone(), progress);
        progress_param.total = total_units;
        progress_param.message = Some(message);
        if let Err(error) = self.peer.notify_progress(progress_param).await {
            tracing::debug!(%error, "a progress notification was not delivered");
        }
    }
}

#[derive(Clone)]
pub struct Call {
    pub context: Context,
    pub arguments: JsonObject,
    pub principal: String,
    pub scopes: Option<Vec<String>>,
    pub request_state: Option<String>,
    pub input_responses: Option<InputResponses>,
    pub can_elicit: bool,
    pub progress: Option<Progress>,
    pub cancel: tokio_util::sync::CancellationToken,
}

impl std::fmt::Debug for Call {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let names: Vec<&String> = self.arguments.keys().collect();
        f.debug_struct("Call")
            .field("principal", &self.principal)
            .field("scopes", &self.scopes)
            .field("arguments", &names)
            .finish_non_exhaustive()
    }
}

impl Call {
    #[must_use]
    pub fn engine(&self) -> &Arc<Engine> {
        &self.context.engine
    }

    #[must_use]
    pub fn principal(&self) -> crate::identity::Principal {
        crate::identity::Principal {
            name: self.principal.clone(),
            kind: crate::identity::PrincipalKind::Local,
            scopes: self.scopes.clone(),
            session: None,
        }
    }

    #[must_use]
    pub fn settings(&self) -> &Arc<Settings> {
        self.context.settings()
    }

    #[must_use]
    pub fn caps(&self, row_cap: u32) -> Caps {
        self.context.caps(row_cap)
    }

    #[must_use]
    pub fn allows(&self, scope: &str) -> bool {
        crate::identity::scope_allowed(self.scopes.as_deref(), scope)
    }

    #[must_use]
    pub fn may_call(&self, spec: &ToolSpec) -> bool {
        self.context
            .standing(spec, &self.principal, self.scopes.as_deref())
            == Standing::Open
    }
}

impl Context {
    #[must_use]
    pub fn standing(&self, spec: &ToolSpec, caller: &str, scopes: Option<&[String]>) -> Standing {
        Standing::of(
            spec.absence(self.settings()),
            self.policy.permits(caller, spec.name),
            spec.needed_scope()
                .filter(|scope| !crate::identity::scope_allowed(scopes, scope)),
        )
    }

    #[must_use]
    pub fn obstacle(
        &self,
        spec: &ToolSpec,
        caller: &str,
        scopes: Option<&[String]>,
    ) -> Option<Obstacle> {
        spec.obstacle(
            self.standing(spec, caller, scopes),
            self.settings().mode.value,
        )
    }

    #[must_use]
    pub fn settings(&self) -> &Arc<Settings> {
        self.engine.settings()
    }

    #[must_use]
    pub fn caps(&self, row_cap: u32) -> Caps {
        let limits = &self.settings().limits;
        let requested = if row_cap == 0 {
            limits.row_cap.value
        } else {
            row_cap.min(MAX_ROW_CAP)
        };
        Caps {
            row_cap: requested as usize,
            byte_cap: limits.byte_cap.value as usize,
            cell_cap: crate::shape::CELL_CAP_BYTES,
        }
    }
}

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct AuditFacts {
    pub operation: Option<String>,
    pub statement_class: Option<String>,
    pub statement_hash: Option<String>,
    pub statement: Option<String>,
    pub handle_id: Option<String>,
    pub cursor_id: Option<String>,
    pub row_count: Option<u64>,
    pub rows_affected: Option<u64>,
    pub truncated: bool,
    pub decision: Option<Decision>,
    pub relations: Vec<String>,
}

impl AuditFacts {
    #[must_use]
    pub fn with_result(mut self, result_set: &ResultSet) -> Self {
        self.row_count = Some(result_set.row_count as u64);
        self.rows_affected = result_set.rows_affected;
        self.truncated = result_set.truncated;
        if result_set.cursor.is_some() {
            self.cursor_id.clone_from(&result_set.cursor);
        }
        self
    }
}

#[derive(Debug)]
pub struct ToolOutput {
    pub text: String,
    pub structured: serde_json::Value,
    pub facts: AuditFacts,
    pub remarks: Vec<Remark>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Remark {
    pub note: String,
    pub next_call: Option<NoticeCall>,
    pub problem: Option<Box<Problem>>,
}

impl Remark {
    #[must_use]
    pub fn new(note: impl Into<String>) -> Self {
        Self {
            note: note.into(),
            next_call: None,
            problem: None,
        }
    }

    #[must_use]
    pub fn with_next_call(mut self, call: NoticeCall) -> Self {
        self.next_call = Some(call);
        self
    }

    #[must_use]
    pub fn beside_its_error(problem: Problem) -> Self {
        Self {
            note: String::new(),
            ..Self::from(problem)
        }
    }

    #[must_use]
    pub fn offering_only(mut self, may_call: &dyn Fn(&ToolSpec) -> bool) -> Self {
        self.next_call = self
            .next_call
            .filter(|call| crate::tool_specs::spec(&call.tool).is_some_and(may_call));
        if let Some(problem) = &mut self.problem {
            problem.next_call.clone_from(&self.next_call);
        }
        self
    }
}

impl From<Problem> for Remark {
    fn from(problem: Problem) -> Self {
        Self {
            note: problem.line(),
            next_call: problem.next_call.clone(),
            problem: Some(Box::new(problem)),
        }
    }
}

const NOTES: &str = "notes";
const NEXT_CALLS: &str = "nextCalls";
const PROBLEMS: &str = "problems";

fn append_to(fields: &mut JsonObject, name: &str, item: serde_json::Value) {
    let list = fields
        .entry(name.to_owned())
        .or_insert_with(|| serde_json::Value::Array(Vec::new()));
    if let Some(items) = list.as_array_mut() {
        items.push(item);
    }
}

pub(crate) fn add_remarks_to_fields(fields: &mut JsonObject, remarks: &[Remark]) {
    for remark in remarks {
        if !remark.note.is_empty() {
            append_to(
                fields,
                NOTES,
                serde_json::Value::String(crate::shape::sanitize(&remark.note)),
            );
        }
        if let Some(call) = &remark.next_call {
            append_to(fields, NEXT_CALLS, serde_json::json!(call));
        }
        if let Some(problem) = &remark.problem {
            append_to(fields, PROBLEMS, serde_json::json!(problem));
        }
    }
}

pub(crate) fn add_remarks(call_result: &mut CallToolResult, remarks: &[Remark]) {
    if remarks.is_empty() {
        return;
    }
    if let Some(serde_json::Value::Object(fields)) = &mut call_result.structured_content {
        add_remarks_to_fields(fields, remarks);
    }
    let shown = call_result
        .content
        .iter()
        .find_map(|block| block.as_text().map(|text| text.text.clone()));
    if let Some(mut text) = shown {
        for remark in remarks {
            if !text.is_empty() && !text.ends_with('\n') {
                text.push('\n');
            }
            if !remark.note.is_empty() {
                text.push_str(&format!(
                    "note: {}\n",
                    crate::shape::escape_cell(&crate::shape::sanitize(&remark.note))
                ));
            }
            if let Some(call) = &remark.next_call {
                text.push_str(&format!(
                    "next: {} {} ({})\n",
                    call.tool,
                    serde_json::Value::Object(call.arguments.clone()),
                    call.reason
                ));
            }
        }
        call_result.content = vec![ContentBlock::text(text)];
    }
}

fn sanitize_strings(node: &mut serde_json::Value) {
    match node {
        serde_json::Value::String(text) => {
            if text.chars().any(crate::shape::is_invisible) {
                *text = crate::shape::sanitize(text);
            }
        }
        serde_json::Value::Array(elements) => elements.iter_mut().for_each(sanitize_strings),
        serde_json::Value::Object(fields) => fields.values_mut().for_each(sanitize_strings),
        _ => {}
    }
}

impl ToolOutput {
    #[track_caller]
    pub fn structured<T: Serialize>(payload: &T, text: String) -> Result<Self, ToolFailure> {
        let mut structured = match serde_json::to_value(payload) {
            Ok(structured) => structured,
            Err(error) => {
                crate::notices::note_internal_error_here();
                return Err(ToolFailure::from(Error::ProtocolFailed {
                    detail: format!("the result could not be serialized: {error}"),
                }));
            }
        };
        sanitize_strings(&mut structured);
        Ok(Self {
            text: crate::shape::sanitize(&text),
            structured,
            facts: AuditFacts::default(),
            remarks: Vec::new(),
        })
    }

    #[must_use]
    pub fn with_facts(mut self, facts: AuditFacts) -> Self {
        self.facts = facts;
        self
    }

    #[must_use]
    pub fn into_call_result(self, shape: ResultText) -> CallToolResult {
        let text = match shape {
            ResultText::Full => self.text,
            ResultText::Summary => summary_text(&self.structured, self.text),
        };
        let mut call_result = CallToolResult::structured(self.structured);
        call_result.content = vec![ContentBlock::text(text)];
        add_remarks(&mut call_result, &self.remarks);
        call_result
    }
}

const SUMMARY_KEEPS_TEXT_UP_TO: usize = 400;

fn summary_text(structured: &serde_json::Value, text: String) -> String {
    if text.len() <= SUMMARY_KEEPS_TEXT_UP_TO {
        return text;
    }
    let mut parts = Vec::new();
    if let Some(rows) = structured
        .get("row_count")
        .and_then(serde_json::Value::as_u64)
    {
        parts.push(if rows == 1 {
            "1 row".to_owned()
        } else {
            format!("{rows} rows")
        });
    }
    let truncated = structured
        .get("truncated")
        .and_then(serde_json::Value::as_bool)
        == Some(true);
    if truncated {
        parts.push("more remain".to_owned());
    }
    if let Some(cursor) = structured.get("cursor").and_then(serde_json::Value::as_str) {
        parts.push(format!("next page cursor {cursor}"));
    }
    if parts.is_empty() {
        return "The full result is in structuredContent.".to_owned();
    }
    if truncated {
        format!(
            "{}. The full result is not in this text; structuredContent holds this page only.",
            parts.join(", ")
        )
    } else {
        format!(
            "{}. The full result is in structuredContent.",
            parts.join(", ")
        )
    }
}

pub(crate) const DIRECTORY_WALK_DEPTH: u32 = 16;

pub(crate) fn tail_lines(text: &str, keep: usize) -> Vec<String> {
    let mut lines: Vec<String> = text
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .map(str::to_owned)
        .collect();
    if lines.len() > keep {
        lines.drain(..lines.len().saturating_sub(keep));
    }
    lines
}

pub(crate) fn write_private_json<T: Serialize>(
    path: &std::path::Path,
    value: &T,
    label: &str,
) -> Result<(), Error> {
    let bytes = serde_json::to_vec_pretty(value).map_err(|error| Error::ProtocolFailed {
        detail: format!("the {label} could not be serialized: {error}"),
    })?;
    crate::config::profile::write_private(path, &bytes)
}

#[derive(Debug)]
pub struct ToolFailure(Box<FailureParts>);

#[derive(Debug)]
pub struct FailureParts {
    pub error: Error,
    pub facts: AuditFacts,
    pub next_calls: Vec<serde_json::Value>,
    pub guide: Option<String>,
    pub notes: Vec<String>,
    pub has_changes_left: bool,
    pub remarks: Vec<Remark>,
}

impl ToolFailure {
    #[must_use]
    pub fn with_guide(mut self, route: &Route, where_it_is: &str) -> Self {
        let Error::ArgumentInvalid { argument, .. } = self.error() else {
            return self;
        };
        if argument == run_once::ARGUMENT {
            return self;
        }
        let text = route
            .tool
            .input_schema
            .get("properties")
            .and_then(|properties| properties.get(argument))
            .and_then(|property| property.get("description"))
            .and_then(serde_json::Value::as_str);
        self.0.guide = Some(format!(
            "{}{where_it_is}",
            text.map(|text| format!("`{argument}` is: {text} "))
                .unwrap_or_default()
        ));
        self
    }

    #[must_use]
    pub fn remedy(&self) -> String {
        let remedy = self
            .0
            .guide
            .clone()
            .unwrap_or_else(|| self.0.error.remedy());
        let remedy_parts: Vec<&str> = std::iter::once(remedy.as_str())
            .chain(self.0.notes.iter().map(String::as_str))
            .filter(|text| !text.is_empty())
            .collect();
        crate::shape::sanitize(&remedy_parts.join(" "))
    }

    #[must_use]
    pub fn with_note(mut self, note: impl Into<String>) -> Self {
        self.0.notes.push(note.into());
        self
    }

    #[must_use]
    pub fn with_changes_left(mut self) -> Self {
        self.0.has_changes_left = true;
        self
    }

    #[must_use]
    pub fn changed_nothing(&self) -> bool {
        !self.0.has_changes_left && !self.0.error.leaves_outcome_unknown()
    }

    #[must_use]
    pub fn replaced_by(self, error: Error) -> Self {
        Self(Box::new(FailureParts { error, ..*self.0 }))
    }

    #[must_use]
    pub fn error(&self) -> &Error {
        &self.0.error
    }

    #[must_use]
    pub fn facts(&self) -> &AuditFacts {
        &self.0.facts
    }

    #[must_use]
    pub fn with_facts(mut self, facts: AuditFacts) -> Self {
        self.0.facts = facts;
        self
    }

    #[must_use]
    pub fn with_next_calls(mut self, calls: Vec<serde_json::Value>) -> Self {
        self.0.next_calls = calls;
        self
    }

    #[must_use]
    pub fn with_remarks(mut self, remarks: impl IntoIterator<Item = Remark>) -> Self {
        self.0.remarks.extend(remarks);
        self
    }

    #[must_use]
    pub fn remarks(&self) -> &[Remark] {
        &self.0.remarks
    }

    #[must_use]
    pub fn next_calls(&self) -> &[serde_json::Value] {
        &self.0.next_calls
    }

    #[must_use]
    pub fn decision(&self) -> Decision {
        match self.0.error {
            Error::StatementRefused { .. }
            | Error::StatementMultiple { .. }
            | Error::StatementUnparsable { .. }
            | Error::RoleRefused { .. }
            | Error::ConfirmationRequired { .. }
            | Error::ScopeInsufficient { .. }
            | Error::PolicyRefused { .. }
            | Error::BudgetSpent { .. }
            | Error::ApprovalRequired { .. }
            | Error::ConfirmationDeclined { .. }
            | Error::RunOnceFull { .. }
            | Error::AuditDegraded { .. } => Decision::Refused,
            _ => Decision::Allowed,
        }
    }

    #[must_use]
    pub fn rule(&self) -> Option<String> {
        match &self.0.error {
            Error::StatementRefused { rule, .. } => Some(rule.clone()),
            Error::StatementMultiple { count } => Some(format!("{count} statements in one call")),
            Error::StatementUnparsable { .. } => {
                Some("the parser could not read the statement".to_owned())
            }
            Error::RoleRefused { attribute, .. } => Some(format!("role has {attribute}")),
            Error::ConfirmationRequired { reason, .. } => Some(reason.clone()),
            Error::ArgumentInvalid { argument, .. } => Some(format!("argument `{argument}`")),
            Error::ScopeInsufficient { scope } => Some(format!("token lacks scope {scope}")),
            Error::PolicyRefused { reason }
            | Error::BudgetSpent { reason, .. }
            | Error::ConfirmationDeclined { reason, .. } => Some(reason.clone()),
            Error::ApprovalRequired { subject, .. } => {
                Some(format!("require_migration_approval covers `{subject}`"))
            }
            Error::AuditDegraded { policy, .. } => Some(format!(
                "the audit log cannot be written (audit_on_failure = {policy})"
            )),
            _ => None,
        }
    }

    #[must_use]
    pub fn sqlstate(&self) -> Option<String> {
        match &self.0.error {
            Error::SqlFailed { sqlstate, .. } => sqlstate.clone(),
            Error::PrivilegeMissing { .. } => Some("42501".to_owned()),
            _ => None,
        }
    }

    #[must_use]
    pub fn audit_outcome(&self) -> String {
        self.sqlstate()
            .unwrap_or_else(|| self.0.error.id().as_str().to_owned())
    }

    #[must_use]
    pub fn into_call_result(self) -> CallToolResult {
        let code = self.0.error.id().as_str();
        let message = shown_message(&self.0.error);
        let remedy = self.remedy();
        let mut structured = serde_json::Map::new();
        structured.insert(
            "code".to_owned(),
            serde_json::Value::String(code.to_owned()),
        );
        structured.insert(
            "message".to_owned(),
            serde_json::Value::String(message.clone()),
        );
        if let Some(rule) = self.rule() {
            structured.insert(
                "rule".to_owned(),
                serde_json::Value::String(crate::shape::sanitize(&rule)),
            );
        }
        if let Some(sqlstate) = self.sqlstate() {
            structured.insert("sqlstate".to_owned(), serde_json::Value::String(sqlstate));
        }
        structured.insert(
            "remedy".to_owned(),
            serde_json::Value::String(remedy.clone()),
        );
        if !self.0.next_calls.is_empty() {
            structured.insert(
                "nextCalls".to_owned(),
                serde_json::Value::Array(self.0.next_calls.clone()),
            );
        }
        let text = format!(
            "error: {}\ntry: {}\ncode: {code}",
            crate::shape::escape_cell(&message),
            crate::shape::escape_cell(&remedy)
        );
        let mut call_result =
            CallToolResult::structured_error(serde_json::Value::Object(structured));
        call_result.content = vec![ContentBlock::text(text)];
        add_remarks(&mut call_result, &self.0.remarks);
        call_result
    }
}

impl From<Error> for ToolFailure {
    fn from(error: Error) -> Self {
        Self(Box::new(FailureParts {
            error,
            facts: AuditFacts::default(),
            next_calls: Vec::new(),
            guide: None,
            notes: Vec::new(),
            has_changes_left: false,
            remarks: Vec::new(),
        }))
    }
}

pub(crate) fn shown_message(error: &Error) -> String {
    crate::shape::sanitize(&match error {
        Error::ConfigUnwritable { source, .. } => format!("{error}: {source}"),
        Error::ConnectFailed { .. } => crate::secrets::text_without_secrets(&format!(
            "{error}: {}",
            crate::error::cause_chain(error).join(": ")
        )),
        error => error.to_string(),
    })
}

pub(crate) async fn off_the_runtime<T: Send + 'static>(
    work: impl FnOnce() -> T + Send + 'static,
) -> Result<T, Error> {
    tokio::task::spawn_blocking(work)
        .await
        .map_err(|error| Error::ProtocolFailed {
            detail: format!("the work on the files did not finish: {error}"),
        })
}

#[derive(Debug)]
pub enum Reply {
    Output(ToolOutput),
    InputRequired(InputRequiredResult),
}

impl From<ToolOutput> for Reply {
    fn from(tool_output: ToolOutput) -> Self {
        Self::Output(tool_output)
    }
}

pub type Outcome = Result<Reply, ToolFailure>;

pub type Handler = Arc<dyn Fn(Call) -> BoxFuture<'static, Outcome> + Send + Sync>;

#[derive(Clone)]
pub struct Route {
    pub spec: &'static ToolSpec,
    pub tool: Tool,
    pub brief: Tool,
    pub handler: Handler,
}

impl std::fmt::Debug for Route {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Route")
            .field("name", &self.spec.name)
            .finish_non_exhaustive()
    }
}

fn quoted_field_after(detail: &str, prefix: &str) -> Option<String> {
    let rest = detail.strip_prefix(prefix)?;
    let end = rest.find('`')?;
    rest.get(..end).map(str::to_owned)
}

fn describe_schema_error(detail: &str) -> (String, String) {
    if let Some(field) = quoted_field_after(detail, "missing field `") {
        return (field, "this field is required".to_owned());
    }
    if let Some(field) = quoted_field_after(detail, "unknown field `") {
        let extra = detail
            .split_once(", ")
            .map(|(_, rest)| rest.to_owned())
            .unwrap_or_else(|| "this field is not in the tool schema".to_owned());
        return (field, extra);
    }
    if let Some(field) = quoted_field_after(detail, "duplicate field `") {
        return (field, "this field appears more than once".to_owned());
    }
    ("arguments".to_owned(), detail.to_owned())
}

fn describe_wrong_arguments<P: DeserializeOwned>(
    arguments: &JsonObject,
    shared: &[(&str, &str)],
    detail: &str,
) -> (String, String) {
    let (argument, described) = describe_schema_error(detail);
    if detail.starts_with("unknown field `") && arguments.contains_key(&argument) {
        let own = described
            .strip_prefix("expected one of ")
            .or_else(|| described.strip_prefix("expected "))
            .unwrap_or_default()
            .replace(" or ", ", ");
        let names: Vec<String> = Some(own)
            .filter(|own| !own.is_empty() && own.starts_with('`'))
            .into_iter()
            .chain(shared.iter().rev().map(|(name, _)| format!("`{name}`")))
            .collect();
        if names.is_empty() {
            return (argument, "this tool takes no argument".to_owned());
        }
        return (
            argument,
            format!("this tool does not take it; it takes {}", names.join(", ")),
        );
    }
    if argument != "arguments" || arguments.contains_key(&argument) {
        return (argument, described);
    }
    let culprit = arguments.keys().find(|name| {
        let mut others = arguments.clone();
        others.remove(*name);
        serde_json::from_value::<P>(serde_json::Value::Object(others))
            .map_or_else(|error| error.to_string() != detail, |_| true)
    });
    (culprit.cloned().unwrap_or(argument), described)
}

pub const DATABASE_ARGUMENT: &str = "database";
pub const SCHEMA_ARGUMENT: &str = "schema";

const RUN_ONCE_ARGUMENT: (&str, &str) = (
    "run_once_key",
    "A key of 8 to 128 characters that makes this call safe to retry: a repeated key with the same arguments returns the first answer.",
);
const DATABASE_TEXT: (&str, &str) = (
    DATABASE_ARGUMENT,
    "Another database of this server; empty is the default one.",
);
const SCHEMA_TEXT: (&str, &str) = (
    SCHEMA_ARGUMENT,
    "The schema to work in; empty is the default one.",
);

fn with_remark_fields(output_schema: &JsonObject) -> Arc<JsonObject> {
    let mut schema = output_schema.clone();
    let properties = schema
        .entry("properties".to_owned())
        .or_insert_with(|| serde_json::json!({}));
    if let Some(properties) = properties.as_object_mut() {
        properties.entry(NOTES.to_owned()).or_insert_with(|| {
            serde_json::json!({
                "type": "array", "items": { "type": "string" },
                "description": "What to know about this answer, or about work of this caller that failed or was cut off."
            })
        });
        properties.entry(NEXT_CALLS.to_owned()).or_insert_with(
            || serde_json::json!({ "type": "array", "items": { "type": "object" } }),
        );
        properties.entry(PROBLEMS.to_owned()).or_insert_with(|| {
            serde_json::json!({
                "type": "array", "items": { "type": "object" },
                "description": "What fails, was damaged, or was lost in OwnPG itself, told once: code, level, message, effect, who_can_fix, remedy."
            })
        });
    }
    Arc::new(schema)
}

fn shared_arguments(spec: &ToolSpec) -> Vec<(&'static str, &'static str)> {
    let mut arguments = Vec::new();
    if !spec.is_read_only {
        arguments.push(RUN_ONCE_ARGUMENT);
    }
    if spec.target_level != TargetLevel::Server {
        arguments.push(DATABASE_TEXT);
    }
    if spec.target_level == TargetLevel::Schema {
        arguments.push(SCHEMA_TEXT);
    }
    arguments
}

pub fn route<P, O, F>(
    spec: &'static ToolSpec,
    description: &'static str,
    handler: F,
) -> Result<Route, Error>
where
    P: DeserializeOwned + JsonSchema + Send + 'static,
    O: JsonSchema + 'static,
    F: Fn(Call, P) -> BoxFuture<'static, Outcome> + Send + Sync + 'static,
{
    let mut input_schema = schema_for_input::<P>().map_err(|reason| Error::ProtocolFailed {
        detail: format!("the input schema of {} is invalid: {reason}", spec.name),
    })?;
    let shared = shared_arguments(spec);
    if !shared.is_empty() {
        let mut schema = (*input_schema).clone();
        let properties = schema
            .entry("properties".to_owned())
            .or_insert_with(|| serde_json::Value::Object(serde_json::Map::new()));
        if !properties.is_object() {
            *properties = serde_json::Value::Object(serde_json::Map::new());
        }
        if let Some(properties) = properties.as_object_mut() {
            for (name, description) in &shared {
                properties.insert(
                    (*name).to_owned(),
                    serde_json::json!({ "type": "string", "description": description }),
                );
            }
        }
        input_schema = Arc::new(schema);
    }
    let tool = Tool::new(spec.name, description, input_schema)
        .with_title(spec.title)
        .with_raw_output_schema(with_remark_fields(&schema_for_output::<O>()))
        .with_annotations(spec.annotations());
    let brief = brief::brief(spec, &tool);
    let does_ask = tool
        .input_schema
        .get("properties")
        .is_some_and(|properties| properties.get(confirm::REQUEST_KEY).is_some());
    let handler = Arc::new(handler);
    let parsing_handler: Handler = Arc::new(move |call: Call| {
        let handler = Arc::clone(&handler);
        Box::pin(async move {
            let mut arguments = call.arguments.clone();
            let shared = shared_arguments(spec);
            for (name, _) in &shared {
                arguments.remove(*name);
            }
            if !does_ask {
                arguments.remove(confirm::REQUEST_KEY);
            }
            let parsed: P = serde_json::from_value(serde_json::Value::Object(arguments.clone()))
                .map_err(|error| {
                    let (argument, detail) =
                        describe_wrong_arguments::<P>(&arguments, &shared, &error.to_string());
                    ToolFailure::from(Error::ArgumentInvalid { argument, detail })
                })?;
            handler(call, parsed).await
        })
    });
    Ok(Route {
        spec,
        tool,
        brief,
        handler: parsing_handler,
    })
}

pub fn all_routes() -> Result<Vec<Route>, Error> {
    let mut routes = objects::routes()?;
    routes.extend(guide::routes()?);
    routes.extend(read::routes()?);
    routes.extend(health::routes()?);
    routes.extend(write::routes()?);
    routes.extend(transaction::routes()?);
    routes.extend(ddl::routes()?);
    routes.extend(roles::routes()?);
    routes.extend(maintenance::routes()?);
    routes.extend(host::routes()?);
    routes.extend(monitoring::routes()?);
    routes.extend(pooler::routes()?);
    routes.extend(triage::routes()?);
    routes.extend(topology::routes()?);
    routes.extend(backup::routes()?);
    routes.extend(backup_lifecycle::routes()?);
    routes.extend(migrations::routes()?);
    routes.extend(approvals::routes()?);
    routes.extend(alerts::routes()?);
    routes.extend(masking::routes()?);
    routes.extend(capacity::routes()?);
    routes.extend(compliance::routes()?);
    routes.extend(cluster::routes()?);
    routes.extend(database::routes()?);
    routes.extend(schema::routes()?);
    routes.extend(configure::routes()?);
    routes.extend(subscription::routes()?);
    routes.extend(replication_slot::routes()?);
    routes.extend(foreign::routes()?);
    routes.extend(tablespace::routes()?);
    routes.extend(statistics::routes()?);
    routes.extend(copy_objects::routes()?);
    routes.extend(point_in_time::routes()?);
    routes.extend(upgrade::routes()?);
    Ok(routes)
}

#[must_use]
pub fn text_rows(
    columns: &[(&str, &str)],
    rows: Vec<Vec<Option<String>>>,
    cursor: Option<String>,
    estimate: Option<i64>,
) -> String {
    let caps = Caps {
        row_cap: rows.len().max(1),
        byte_cap: usize::MAX,
        cell_cap: crate::shape::CELL_CAP_BYTES,
    };
    let mut collector = crate::shape::Collector::new(
        columns
            .iter()
            .map(|(name, type_name)| crate::shape::Column {
                name: (*name).to_owned(),
                type_name: (*type_name).to_owned(),
            })
            .collect(),
    );
    for row in rows {
        collector.push(caps, row);
    }
    collector.finish(cursor, estimate).render_text()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tool_output(rows: usize, cursor: Option<&str>) -> ToolOutput {
        let text = "id\tname\n".to_owned() + &"1\tsome name\n".repeat(rows);
        ToolOutput {
            text,
            structured: serde_json::json!({
                "rows": [], "row_count": rows, "truncated": cursor.is_some(), "cursor": cursor
            }),
            facts: AuditFacts::default(),
            remarks: Vec::new(),
        }
    }

    fn text_of(call_result: &CallToolResult) -> String {
        call_result
            .content
            .first()
            .and_then(|block| block.as_text())
            .map(|text| text.text.clone())
            .unwrap_or_default()
    }

    #[test]
    fn full_text_repeats_the_rows_and_summary_text_points_at_the_structured_result() {
        let full = tool_output(100, Some("c1")).into_call_result(ResultText::Full);
        assert!(text_of(&full).starts_with("id\tname\n1\tsome name"));
        let summary = tool_output(100, Some("c1")).into_call_result(ResultText::Summary);
        assert_eq!(
            text_of(&summary),
            "100 rows, more remain, next page cursor c1. The full result is not in this text; structuredContent holds this page only."
        );
        assert_eq!(summary.structured_content.unwrap()["row_count"], 100);
        let cut = tool_output(60, None);
        let cut = ToolOutput {
            structured: serde_json::json!({"row_count": 60, "truncated": true}),
            ..cut
        }
        .into_call_result(ResultText::Summary);
        assert_eq!(
            text_of(&cut),
            "60 rows, more remain. The full result is not in this text; structuredContent holds this page only."
        );
        let one = tool_output(60, None);
        let one = ToolOutput {
            structured: serde_json::json!({"row_count": 1, "truncated": false}),
            ..one
        }
        .into_call_result(ResultText::Summary);
        assert_eq!(
            text_of(&one),
            "1 row. The full result is in structuredContent."
        );
    }

    #[test]
    fn summary_text_keeps_a_short_text_as_it_is() {
        let short = tool_output(2, None).into_call_result(ResultText::Summary);
        assert_eq!(text_of(&short), "id\tname\n1\tsome name\n1\tsome name\n");
    }

    #[test]
    fn a_failure_maps_onto_a_structured_error_with_the_stable_code() {
        let failure = ToolFailure::from(Error::StatementRefused {
            file: None,
            rule: "a write statement (InsertStmt) is not allowed".to_owned(),
            mode: "read-only".to_owned(),
        });
        assert_eq!(failure.decision(), Decision::Refused);
        let call_result = failure.into_call_result();
        assert_eq!(call_result.is_error, Some(true));
        let structured = call_result.structured_content.unwrap();
        assert_eq!(structured["code"], "statement.refused");
        assert!(structured["rule"].as_str().unwrap().contains("InsertStmt"));
        assert!(structured["remedy"].as_str().unwrap().contains("mode"));
        assert!(structured.get("sqlstate").is_none());
    }

    #[test]
    fn a_wrong_argument_names_the_guide_that_its_caller_can_reach() {
        let routes = all_routes().unwrap();
        let route = routes
            .iter()
            .find(|route| route.spec.name == "pg_subscription")
            .unwrap();
        let failure = ToolFailure::from(Error::ArgumentInvalid {
            argument: "slot_name".to_owned(),
            detail: "x".to_owned(),
        })
        .with_guide(route, "GET /v1/tools/pg_subscription gives the full guide.");
        let remedy = failure.remedy();
        assert!(remedy.starts_with("`slot_name` is: "), "{remedy}");
        assert!(remedy.ends_with("gives the full guide."), "{remedy}");
        assert!(!remedy.contains("pg_guide"), "{remedy}");
    }

    #[test]
    fn a_sql_failure_carries_its_sqlstate_and_counts_as_allowed() {
        let failure = ToolFailure::from(Error::SqlFailed {
            sqlstate: Some("25006".to_owned()),
            message: "cannot execute nextval() in a read-only transaction".to_owned(),
        });
        assert_eq!(failure.decision(), Decision::Allowed);
        assert_eq!(failure.audit_outcome(), "25006");
        let structured = failure.into_call_result().structured_content.unwrap();
        assert_eq!(structured["sqlstate"], "25006");
        assert_eq!(structured["code"], "sql.failed");
    }

    #[test]
    fn every_route_matches_a_registry_entry_and_the_registry_is_fully_routed() {
        let routes = all_routes().unwrap();
        for route in &routes {
            assert_eq!(route.tool.name, route.spec.name);
            assert!(
                route.tool.description.as_ref().map_or(0, |text| text.len()) < 2_048,
                "{} has a description over 2 KiB",
                route.spec.name
            );
            let schema = serde_json::Value::Object((*route.tool.input_schema).clone());
            assert!(
                !schema.to_string().contains("\"null\""),
                "{} emits a null union: {schema}",
                route.spec.name
            );
            assert!(route.tool.output_schema.is_some(), "{}", route.spec.name);
        }
        for spec in crate::tool_specs::TOOLS {
            assert!(
                routes.iter().any(|route| route.spec.name == spec.name),
                "{} has no route",
                spec.name
            );
        }
        assert_eq!(routes.len(), crate::tool_specs::TOOLS.len());
    }

    #[test]
    fn every_changing_tool_can_say_what_it_changed_and_every_tool_can_add_a_note() {
        let mut silent = Vec::new();
        for route in all_routes().unwrap() {
            let schema = serde_json::json!(route.tool.output_schema);
            assert_eq!(
                schema["properties"]["notes"]["type"], "array",
                "{}",
                route.spec.name
            );
            assert_eq!(
                schema["properties"]["nextCalls"]["type"], "array",
                "{}",
                route.spec.name
            );
            if !route.spec.is_read_only && !schema.to_string().contains("\"changed\":") {
                silent.push(route.spec.name);
            }
        }
        assert!(silent.is_empty(), "{silent:?}");
    }

    #[test]
    fn every_destructive_tool_but_the_transaction_tool_takes_the_confirmation_it_asks_for() {
        for route in all_routes().unwrap() {
            if !route.spec.is_destructive || route.spec.name == "pg_transaction" {
                continue;
            }
            let schema = serde_json::Value::Object((*route.tool.input_schema).clone());
            assert!(
                schema.pointer("/properties/confirm").is_some(),
                "{} can ask for confirm: true and has no such argument",
                route.spec.name
            );
        }
    }

    #[test]
    fn arguments_with_a_password_never_print_it() {
        let password = "hunter2-secret";
        let subscription: subscription::SubscriptionArgs = serde_json::from_value(
            serde_json::json!({"operation": "create", "name": "s", "password": password, "connection": format!("host=a password={password}")}),
        )
        .unwrap();
        let mapping: foreign::MappingArgs = serde_json::from_value(
            serde_json::json!({"operation": "create", "server": "s", "password": password, "options": {"passphrase": password}}),
        )
        .unwrap();
        let role: roles::RoleArgs = serde_json::from_value(
            serde_json::json!({"operation": "create", "name": "r", "password": password}),
        )
        .unwrap();
        for text in [
            format!("{subscription:?}"),
            format!("{mapping:?}"),
            format!("{role:?}"),
        ] {
            assert!(!text.contains(password), "{text}");
            assert!(text.contains("Create"), "{text}");
        }
    }

    #[test]
    fn run_once_key_is_a_property_on_every_tool_that_changes_data() {
        for route in all_routes().unwrap() {
            let schema = serde_json::Value::Object((*route.tool.input_schema).clone());
            let property = schema.pointer("/properties/run_once_key");
            if route.spec.is_read_only {
                assert!(
                    property.is_none(),
                    "{} is read-only and lists run_once_key",
                    route.spec.name
                );
            } else {
                assert!(
                    property.is_some(),
                    "{} changes data and does not list run_once_key under properties",
                    route.spec.name
                );
                assert!(
                    schema.get("run_once_key").is_none(),
                    "{} puts run_once_key at the top level of its schema",
                    route.spec.name
                );
                assert_eq!(schema["additionalProperties"], false, "{}", route.spec.name);
            }
        }
    }

    #[test]
    fn a_schema_error_names_the_field_rather_than_the_argument_wrapper() {
        let missing =
            serde_json::from_value::<crate::tools::masking::SampleArgs>(serde_json::json!({}))
                .unwrap_err()
                .to_string();
        let (argument, detail) = describe_schema_error(&missing);
        assert_eq!(argument, "table");
        assert_eq!(detail, "this field is required");
        let unknown = serde_json::from_value::<crate::tools::masking::SampleArgs>(
            serde_json::json!({"table": "orders", "dry_run": true}),
        )
        .unwrap_err()
        .to_string();
        let (argument, detail) = describe_schema_error(&unknown);
        assert_eq!(argument, "dry_run");
        assert!(detail.contains("expected"), "{detail}");
    }

    #[test]
    fn a_wrong_argument_is_named_with_all_that_the_tool_takes() {
        let described = |spec: &ToolSpec, given: serde_json::Value| {
            let arguments = given.as_object().unwrap().clone();
            let detail = serde_json::from_value::<write::UpdateArgs>(given)
                .unwrap_err()
                .to_string();
            describe_wrong_arguments::<write::UpdateArgs>(
                &arguments,
                &shared_arguments(spec),
                &detail,
            )
        };
        let (argument, detail) = described(
            &crate::tool_specs::PG_UPDATE,
            serde_json::json!({"table": "orders", "set": {"a": 1}, "where": "id = 1"}),
        );
        assert_eq!(argument, "where");
        for name in ["`filter`", "`schema`", "`database`", "`run_once_key`"] {
            assert!(detail.contains(name), "{detail}");
        }
        let (argument, detail) = described(
            &crate::tool_specs::PG_UPDATE,
            serde_json::json!({"table": "orders", "set": {"a": 1}, "filter": {"id": 1}}),
        );
        assert_eq!(argument, "filter");
        assert!(detail.contains("expected a string"), "{detail}");
        let (_, detail) = described(
            &crate::tool_specs::PG_LOCKS,
            serde_json::json!({"table": "orders", "set": {"a": 1}, "schema": "app"}),
        );
        assert!(!detail.contains("`schema`"), "{detail}");
        assert!(detail.contains("`database`"), "{detail}");
    }

    #[test]
    fn the_private_json_file_holds_pretty_json() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("rules.json");
        let value = serde_json::json!({"columns": [{"column": "email", "strategy": "redact"}]});
        write_private_json(&path, &value, "test rules").unwrap();
        let bytes = std::fs::read(&path).unwrap();
        assert_eq!(bytes, serde_json::to_vec_pretty(&value).unwrap());
    }
}
