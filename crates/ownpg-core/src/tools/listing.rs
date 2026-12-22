use rmcp::model::JsonObject;
use schemars::JsonSchema;
use serde::Serialize;
use serde_json::Value;

use super::catalog::read_column;
use super::change::Change;
use super::write::DryRun;
use super::{AuditFacts, Call, Outcome, ToolOutput, text_rows};
use crate::engine::CatalogParam;
use crate::error::{Error, Result};
use crate::shape::UNTRUSTED_NOTICE;

#[derive(Debug, Clone, PartialEq, Serialize, JsonSchema)]
pub struct Listing {
    pub kind: &'static str,
    pub rows: Vec<JsonObject>,
    pub row_count: usize,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub notes: Vec<String>,
    pub notice: &'static str,
}

#[derive(Debug, Clone, PartialEq, Serialize, JsonSchema)]
#[serde(untagged)]
pub enum ListOrChange {
    List(Listing),
    Change(Box<Change>),
    DryRun(DryRun),
}

fn hide_connection_logins(name: &str, node: &mut Value) {
    match node {
        Value::String(text) if crate::secrets::is_secret_name(name) => {
            crate::secrets::HIDDEN.clone_into(text);
        }
        Value::String(text) => *text = crate::secrets::text_without_secrets(text),
        Value::Array(items) => items
            .iter_mut()
            .for_each(|child| hide_connection_logins("", child)),
        Value::Object(fields) => fields
            .iter_mut()
            .for_each(|(name, node)| hide_connection_logins(name, node)),
        _ => {}
    }
}

const DROPPED_MEANWHILE_TRIES: u32 = 5;

fn was_dropped_meanwhile(error: &Error) -> bool {
    matches!(error, Error::SqlFailed { message, .. }
        if message.ends_with("does not exist")
            && (message.starts_with("database with OID") || message.starts_with("tablespace with OID")))
}

pub(super) async fn read_objects(
    call: &Call,
    sql: &str,
    params: &[&dyn CatalogParam],
) -> Result<Vec<JsonObject>> {
    let sql = format!("SELECT pg_catalog.to_jsonb(listed)::text FROM ({sql}) AS listed");
    let mut tries = 0;
    let rows = loop {
        match call.engine().catalog_rows(&sql, params).await {
            Err(error) if tries < DROPPED_MEANWHILE_TRIES && was_dropped_meanwhile(&error) => {
                tries += 1;
            }
            rows => break rows?,
        }
    };
    rows.iter()
        .map(|row| {
            let text: String = read_column(row, 0)?;
            let mut document: Value =
                serde_json::from_str(&text).map_err(|error| Error::ProtocolFailed {
                    detail: format!("a catalog row could not be read: {error}"),
                })?;
            hide_connection_logins("", &mut document);
            Ok(document.as_object().cloned().unwrap_or_default())
        })
        .collect()
}

pub(super) fn field<'a>(row: &'a JsonObject, name: &str) -> &'a str {
    row.get(name).and_then(Value::as_str).unwrap_or_default()
}

pub(super) fn is_on(row: &JsonObject, name: &str) -> bool {
    row.get(name).and_then(Value::as_bool).unwrap_or(false)
}

pub(super) fn text_list(row: &JsonObject, name: &str) -> Vec<String> {
    row.get(name)
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .map(str::to_owned)
        .collect()
}

fn cell(document: &Value) -> Option<String> {
    match document {
        Value::Null => None,
        Value::String(text) => Some(text.clone()),
        other => Some(other.to_string()),
    }
}

pub(super) fn list_answer(
    kind: &'static str,
    rows: Vec<JsonObject>,
    notes: Vec<String>,
) -> Outcome {
    let names: Vec<String> = rows
        .first()
        .map(|row| row.keys().cloned().collect())
        .unwrap_or_default();
    let columns: Vec<(&str, &str)> = names.iter().map(|name| (name.as_str(), "text")).collect();
    let cells = rows
        .iter()
        .map(|row| {
            names
                .iter()
                .map(|name| row.get(name).and_then(cell))
                .collect()
        })
        .collect();
    let mut text = if rows.is_empty() {
        format!("no {kind}\n")
    } else {
        text_rows(&columns, cells, None, None)
    };
    for note in &notes {
        text.push_str(&format!("note: {note}\n"));
    }
    let listing = Listing {
        kind,
        row_count: rows.len(),
        rows,
        notes,
        notice: UNTRUSTED_NOTICE,
    };
    Ok(ToolOutput::structured(&listing, text)?
        .with_facts(AuditFacts {
            operation: Some("list".to_owned()),
            row_count: Some(listing.row_count as u64),
            ..AuditFacts::default()
        })
        .into())
}

pub(super) fn needs_version(
    call: &Call,
    argument: &str,
    what: &str,
    first_major: i32,
) -> Result<()> {
    let major = call.engine().features().major();
    if major >= first_major {
        return Ok(());
    }
    Err(Error::ArgumentInvalid {
        argument: argument.to_owned(),
        detail: format!(
            "{what} needs PostgreSQL {first_major} or later, and this server runs {major}"
        ),
    })
}

pub(super) fn missing_object(argument: &str, kind: &str, name: &str) -> Error {
    Error::ArgumentInvalid {
        argument: argument.to_owned(),
        detail: format!("there is no {kind} `{name}`; the list operation shows what is there"),
    }
}
