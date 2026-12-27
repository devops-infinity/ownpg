use std::collections::BTreeSet;
use std::path::Path;
use std::sync::Arc;

use futures_util::future::BoxFuture;
use pg_query::protobuf::Token;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use super::change::{self, AddedReport, WithChange, next_call};
use super::health::NoArgs;
use super::mask_guard::{self, Catalog, Copied, Found, Names, Origin, Output, origins_by_position};
use super::{AuditFacts, Call, Outcome, Route, ToolFailure, ToolOutput, route, write_private_json};
use crate::audit::{Decision, Transport};
use crate::error::{Error, Result};
use crate::notices::{MASKING_RULES, NoticeBoard, NoticeCall, private_file};
use crate::render::{QualifiedName, quote_identifier, quote_literal};
use crate::shape::{Caps, Cell, Column, ResultSet};
use crate::tool_specs;
use crate::watched_file::WatchedFile;

const RULES_DESCRIPTION: &str = "Read the column masking rules stored in masking.json in the data directory. Each rule names a column and a strategy: redact turns the value into three asterisks, email keeps the first character and hides the rest, and last4 keeps the final four characters of a value of five or more. A rule covers every column of its name, whatever table or schema is written before it. Any statement may use a masked column; an output that is one, or is computed from one, comes back masked whatever its name, and notes in the answer say why.";

const RULES_SET_DESCRIPTION: &str = "Replace the column masking rules in masking.json in the data directory with columns; an empty list clears them, so send the rules that should stay as well. The dry run names each rule that the list leaves out, and offers the call that writes it with `replaces`, the rules that are stored now. A list that leaves out a stored rule needs `replaces`, and is refused when other rules are stored by then. Each rule names a column and a strategy, redact, email, or last4, and covers every column of that name, in every table, also when a table is written before it. Filters, joins, sorting, and writes keep working on a masked column; the value is masked in rows, RETURNING, pg_copy out, and pg_sample, also under another name. A dump holds the real values, and its answer says so. It needs dry_run: true first and then confirm: true, because it changes what every caller can read. Each change is written to the audit log. The file is written with mode 0600.";

const RULES_FILE: &str = "masking.json";
const RULES_LOCK: &str = "masking.lock";
const REDACTED: &str = "***";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct MaskRule {
    pub column: String,
    pub strategy: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct MaskingSetArgs {
    #[schemars(
        description = "The full set of rules: each column name and its strategy, redact, email, or last4. An empty list clears masking."
    )]
    pub columns: Vec<MaskRule>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(
        with = "Vec<MaskRule>",
        description = "The rules that are stored now, as pg_masking_rules or the dry run shows them. Needed when the list leaves one out; the write is refused when others are stored."
    )]
    pub replaces: Option<Vec<MaskRule>>,
    #[serde(default)]
    #[schemars(description = "Show the rules that would be written without changing the file.")]
    pub dry_run: bool,
    #[serde(default)]
    #[schemars(description = "Write the rules.")]
    pub confirm: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, JsonSchema)]
pub struct MaskingReport {
    pub file: String,
    pub columns: Vec<MaskRule>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub removed: Vec<MaskRule>,
    pub is_applied: bool,
    pub dry_run: bool,
}

impl MaskingReport {
    #[must_use]
    pub fn render(&self) -> String {
        let mut text = if self.dry_run {
            format!(
                "dry run: masking rules at {}\napplied: {}\n{} column rule(s)\n",
                self.file,
                self.is_applied,
                self.columns.len()
            )
        } else {
            format!(
                "masking rules at {}\napplied: {}\n{} column rule(s)\n",
                self.file,
                self.is_applied,
                self.columns.len()
            )
        };
        for rule in &self.columns {
            text.push_str(&format!("{}  {}\n", rule.column, rule.strategy));
        }
        for rule in &self.removed {
            text.push_str(&format!("left out: {}  {}\n", rule.column, rule.strategy));
        }
        text
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct MaskingFile {
    #[serde(default)]
    columns: Vec<MaskRule>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Strategy {
    Redact,
    Email,
    Last4,
}

impl Strategy {
    fn parse(text: &str) -> Option<Self> {
        match text.trim() {
            "redact" => Some(Self::Redact),
            "email" => Some(Self::Email),
            "last4" => Some(Self::Last4),
            _ => None,
        }
    }

    fn sql(self, column: &str) -> String {
        let text = format!("source.{column}::text");
        match self {
            Self::Redact => format!("CASE WHEN {text} IS NOT NULL THEN '{REDACTED}' END"),
            Self::Email => format!(
                "CASE WHEN {text} = '' THEN '{REDACTED}' ELSE pg_catalog.left({text}, 1) || '{REDACTED}' END"
            ),
            Self::Last4 => format!(
                "CASE WHEN pg_catalog.length({text}) < 5 THEN '{REDACTED}' ELSE '{REDACTED}' || pg_catalog.right({text}, 4) END"
            ),
        }
    }

    fn apply(self, text: &str) -> String {
        match self {
            Self::Redact => REDACTED.to_owned(),
            Self::Email => first_character(text),
            Self::Last4 => last_four(text),
        }
    }
}

fn first_character(text: &str) -> String {
    text.chars()
        .next()
        .map_or_else(|| REDACTED.to_owned(), |first| format!("{first}{REDACTED}"))
}

fn last_four(text: &str) -> String {
    let characters: Vec<char> = text.chars().collect();
    if characters.len() < 5 {
        return REDACTED.to_owned();
    }
    let tail: String = characters.iter().rev().take(4).rev().collect();
    format!("{REDACTED}{tail}")
}

fn invalid_strategy(rule: &MaskRule) -> Error {
    Error::ArgumentInvalid {
        argument: "strategy".to_owned(),
        detail: format!(
            "`{}` for column `{}` is not redact, email, or last4",
            rule.strategy, rule.column
        ),
    }
}

pub(crate) fn read_rules(data_dir: &Path) -> Result<Vec<MaskRule>> {
    let path = data_dir.join(RULES_FILE);
    let bytes = match std::fs::read(&path) {
        Ok(bytes) => bytes,
        Err(_) if crate::watched_file::is_absent(&path) => return Ok(Vec::new()),
        Err(source) => {
            return Err(Error::ConfigUnreadable {
                path: path.to_path_buf(),
                source,
            });
        }
    };
    let file =
        serde_json::from_slice::<MaskingFile>(&bytes).map_err(|error| Error::ConfigInvalid {
            setting: "masking".to_owned(),
            value: path.display().to_string(),
            detail: error.to_string(),
        })?;
    for rule in &file.columns {
        if let Some(error) = unusable(rule) {
            return Err(Error::ConfigInvalid {
                setting: "masking".to_owned(),
                value: path.display().to_string(),
                detail: error.to_string(),
            });
        }
    }
    Ok(file.columns)
}

fn last_part(name: &str) -> (&str, bool) {
    let mut is_quoted = false;
    let mut start = 0;
    for (place, character) in name.char_indices() {
        match character {
            '"' => is_quoted = !is_quoted,
            '.' if !is_quoted => start = place.saturating_add(1),
            _ => {}
        }
    }
    (name.get(start..).unwrap_or(name).trim(), start > 0)
}

fn unquoted(part: &str) -> Option<String> {
    let inner = part.strip_prefix('"')?.strip_suffix('"')?;
    Some(inner.replace("\"\"", "\""))
}

fn names_of(column: &str) -> Vec<String> {
    let (part, _) = last_part(column);
    let mut names = vec![column.to_owned()];
    match unquoted(part) {
        Some(name) => names.push(name),
        None => names.extend([part.to_owned(), part.to_lowercase()]),
    }
    let mut known = BTreeSet::new();
    names.retain(|name| known.insert(name.clone()));
    names
}

fn no_column(rule: &MaskRule) -> Option<Error> {
    let (part, _) = last_part(&rule.column);
    let is_nothing =
        part.is_empty() || part == "*" || unquoted(part).is_some_and(|name| name.is_empty());
    is_nothing.then(|| Error::ArgumentInvalid {
        argument: "column".to_owned(),
        detail: format!(
            "`{}` names no column, so the rule would mask nothing; write one rule for each column",
            rule.column
        ),
    })
}

fn unusable(rule: &MaskRule) -> Option<Error> {
    if Strategy::parse(&rule.strategy).is_none() {
        return Some(invalid_strategy(rule));
    }
    no_column(rule)
}

fn with_every_name(rules: &[MaskRule]) -> Vec<MaskRule> {
    let mut all = rules.to_vec();
    for rule in rules {
        for column in names_of(&rule.column) {
            let named = MaskRule {
                column,
                strategy: rule.strategy.clone(),
            };
            if !all.contains(&named) {
                all.push(named);
            }
        }
    }
    all
}

fn left_out(stored: &[MaskRule], wanted: &[MaskRule]) -> Vec<MaskRule> {
    let covered: BTreeSet<String> = wanted
        .iter()
        .flat_map(|rule| names_of(&rule.column))
        .collect();
    stored
        .iter()
        .filter(|rule| {
            let (part, is_qualified) = last_part(&rule.column);
            let is_only_written_so = is_qualified || unquoted(part).is_some();
            names_of(&rule.column)
                .iter()
                .filter(|name| !(is_only_written_so && **name == rule.column))
                .any(|name| !covered.contains(name))
        })
        .cloned()
        .collect()
}

fn weakened(stored: &[MaskRule], wanted: &[MaskRule]) -> Vec<MaskRule> {
    let wanted = with_every_name(wanted);
    let is_weaker = |rule: &&MaskRule| {
        let names = names_of(&rule.column);
        let mut new_rules = wanted
            .iter()
            .filter(|new| names.contains(&new.column))
            .peekable();
        new_rules.peek().is_some()
            && !new_rules.any(|new| {
                new.strategy == rule.strategy
                    || Strategy::parse(&new.strategy) == Some(Strategy::Redact)
            })
    };
    stored.iter().filter(is_weaker).cloned().collect()
}

fn listed(rules: &[MaskRule]) -> String {
    if rules.is_empty() {
        return "no rule".to_owned();
    }
    let rules: Vec<String> = rules
        .iter()
        .map(|rule| format!("`{}` {}", rule.column, rule.strategy))
        .collect();
    rules.join(", ")
}

fn holds_the_same(left: &[MaskRule], right: &[MaskRule]) -> bool {
    left.iter().all(|rule| right.contains(rule)) && right.iter().all(|rule| left.contains(rule))
}

const KNOWN_COLUMNS_SQL: &str = "SELECT DISTINCT a.attname::text FROM pg_catalog.pg_attribute a \
     JOIN pg_catalog.pg_class c ON c.oid = a.attrelid WHERE c.relkind IN ('r', 'p', 'v', 'm', 'f') \
     AND a.attnum > 0 AND NOT a.attisdropped AND a.attname::text = ANY($1)";

async fn notes_on_the_names(call: &Call, rules: &[MaskRule]) -> Vec<String> {
    let mut notes: Vec<String> = rules
        .iter()
        .filter(|rule| last_part(&rule.column).1)
        .map(|rule| {
            let (part, _) = last_part(&rule.column);
            format!(
                "a rule counts for every column of its name, in every table, so `{}` masks each column `{}`",
                rule.column,
                unquoted(part).unwrap_or_else(|| part.to_owned())
            )
        })
        .collect();
    let names: Vec<String> = rules
        .iter()
        .flat_map(|rule| names_of(&rule.column))
        .collect();
    let known: Vec<String> = match call
        .engine()
        .catalog_rows(KNOWN_COLUMNS_SQL, &[&names])
        .await
    {
        Ok(rows) => rows
            .iter()
            .filter_map(|row| super::catalog::read_column(row, 0).ok())
            .collect(),
        Err(error) => {
            notes.push(format!(
                "whether the columns exist could not be looked up: {error}"
            ));
            return notes;
        }
    };
    let absent: Vec<String> = rules
        .iter()
        .filter(|rule| {
            !names_of(&rule.column)
                .iter()
                .any(|name| known.contains(name))
        })
        .map(|rule| format!("`{}`", rule.column))
        .collect();
    if !absent.is_empty() {
        notes.push(format!(
            "no table of `{}` has a column for {}, so that rule masks nothing in this database; look for a typing mistake",
            call.settings().database.value,
            absent.join(", ")
        ));
    }
    notes
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StoredRules {
    Known(Vec<MaskRule>),
    Unreadable(String),
}

impl Default for StoredRules {
    fn default() -> Self {
        Self::Known(Vec::new())
    }
}

pub(crate) fn watch_rules(
    data_dir: &Path,
    notices: Arc<NoticeBoard>,
) -> Result<WatchedFile<StoredRules>> {
    let folder = data_dir.to_path_buf();
    WatchedFile::open(
        data_dir.join(RULES_FILE),
        &MASKING_RULES,
        "the masking rules",
        notices,
        move |path| {
            if crate::watched_file::is_absent(path) {
                Ok(None)
            } else {
                read_rules(&folder).map(|rules| Some(StoredRules::Known(rules)))
            }
        },
        Some(|error| {
            StoredRules::Unreadable(match error {
                Error::ConfigInvalid { detail, .. } => detail.clone(),
                other => other.to_string(),
            })
        }),
    )
}

pub(crate) fn rules_of(call: &Call) -> Result<Vec<MaskRule>> {
    match call.context.masking.current().as_ref() {
        StoredRules::Known(rules) => Ok(rules.clone()),
        StoredRules::Unreadable(detail) => Err(Error::ConfigInvalid {
            setting: "masking".to_owned(),
            value: shown_file(call),
            detail: detail.clone(),
        }),
    }
}

fn write_rules(path: &Path, columns: &[MaskRule]) -> Result<()> {
    let file = MaskingFile {
        columns: columns.to_vec(),
    };
    write_private_json(path, &file, "masking rules")
}

const WITHHELD: &str = "the server's message is withheld, because the statement touches a table with a masked column and the message can hold its value";
const WITHHELD_STATEMENT: &str = "a credential-bearing statement is withheld here";
const CREDENTIAL_WORDS: [&str; 4] = ["password", "passwd", "secret", "credential"];
const UNMATCHED: &str = "the columns of the answer could not be matched with the statement";
const NOTE_CAP: usize = 20;

#[derive(Debug, Default)]
pub(crate) struct Guard {
    rules: Vec<MaskRule>,
    can_reach_masked: bool,
    outputs: Vec<Output>,
    copies: Vec<Copied>,
    can_set_rules: bool,
    plan_constants: Option<BTreeSet<String>>,
    login: Login,
}

#[derive(Debug, Default)]
struct Login {
    can_be_read: bool,
    words: Vec<String>,
}

impl Guard {
    pub(crate) const fn has_rules(&self) -> bool {
        !self.rules.is_empty()
    }

    fn strategy(&self, column: &str) -> Strategy {
        let mut strategies = self
            .rules
            .iter()
            .filter(|rule| rule.column == column)
            .map(|rule| Strategy::parse(&rule.strategy));
        let first = strategies.next().flatten();
        if strategies.all(|other| other == first) {
            first.unwrap_or(Strategy::Redact)
        } else {
            Strategy::Redact
        }
    }

    fn origins(&self, columns: &[Column]) -> Vec<Origin> {
        let names: Vec<&str> = columns.iter().map(|column| column.name.as_str()).collect();
        let origins = origins_by_position(&self.outputs, &names).unwrap_or_else(|| {
            let origin = if self.can_reach_masked {
                Origin::Unknown(UNMATCHED.to_owned())
            } else {
                Origin::Clean
            };
            vec![origin; names.len()]
        });
        origins
            .into_iter()
            .zip(names)
            .map(|(origin, name)| {
                if self.rules.iter().any(|rule| rule.column == name) {
                    origin.either(Origin::Column(name.to_owned()))
                } else {
                    origin
                }
            })
            .collect()
    }

    pub(crate) fn hide_logins(&self, text: &str) -> String {
        if !self.login.can_be_read {
            return text.to_owned();
        }
        crate::secrets::hide(
            &crate::secrets::text_without_secrets(text),
            &self.login.words,
        )
    }

    fn json_without_logins(&self, document: &mut serde_json::Value) {
        match document {
            serde_json::Value::String(text) => *text = self.hide_logins(text),
            serde_json::Value::Array(items) => {
                items
                    .iter_mut()
                    .for_each(|child| self.json_without_logins(child));
            }
            serde_json::Value::Object(fields) => {
                for (name, field_value) in fields {
                    if crate::secrets::is_secret_name(name) && field_value.is_string() {
                        *field_value = serde_json::Value::String(REDACTED.to_owned());
                    } else {
                        self.json_without_logins(field_value);
                    }
                }
            }
            _ => {}
        }
    }

    pub(crate) fn mask(&self, rows: &mut ResultSet) {
        if self.login.can_be_read {
            for cell in rows.rows.iter_mut().flatten().flatten() {
                match cell {
                    Cell::Text(text) => *text = self.hide_logins(text),
                    Cell::Json(document) => self.json_without_logins(document),
                    Cell::Number(_) | Cell::Bool(_) => {}
                }
            }
        }
        if self.rules.is_empty() {
            return;
        }
        if let Some(constants) = &self.plan_constants {
            for cell in rows.rows.iter_mut().flatten().flatten() {
                *cell = Cell::Text(plan_without_values(&cell.text(), constants));
            }
            return;
        }
        let origins = self.origins(&rows.columns);
        for row in &mut rows.rows {
            for (cell, origin) in row.iter_mut().zip(&origins) {
                if let Some(cell) = cell
                    && let Some(masked) = self.masked_cell(cell, origin)
                {
                    *cell = masked;
                }
            }
        }
        rows.notes.extend(self.notes_for(&rows.columns, &origins));
        rows.notes.extend(self.copy_notes());
    }

    fn masked_cell(&self, cell: &Cell, origin: &Origin) -> Option<Cell> {
        Some(match origin {
            Origin::Clean => return None,
            Origin::Column(column) => Cell::Text(self.strategy(column).apply(&cell.text())),
            Origin::Computed(_) | Origin::Unknown(_) => Cell::Text(REDACTED.to_owned()),
            Origin::Statement => Cell::Text(statement_without_values(&cell.text())),
            Origin::Row(_) => match cell {
                Cell::Json(document) => Cell::Json(self.masked_json(document, origin)),
                other => crate::shape::json_cell(&other.text())
                    .filter(|document| document.is_object() || document.is_array())
                    .map_or_else(
                        || Cell::Text(REDACTED.to_owned()),
                        |document| Cell::Text(self.masked_json(&document, origin).to_string()),
                    ),
            },
        })
    }

    fn masked_json(&self, document: &serde_json::Value, origin: &Origin) -> serde_json::Value {
        use serde_json::Value;
        match (document, origin) {
            (Value::Null, _) => Value::Null,
            (_, Origin::Clean) => document.clone(),
            (Value::Array(elements), Origin::Row(_)) => elements
                .iter()
                .map(|child| self.masked_json(child, origin))
                .collect(),
            (Value::Object(object), Origin::Row(fields)) => Value::Object(
                object
                    .iter()
                    .map(|(key, value)| {
                        let shown = fields
                            .get(key)
                            .map_or_else(|| value.clone(), |field| self.masked_json(value, field));
                        (key.clone(), shown)
                    })
                    .collect(),
            ),
            (value, Origin::Column(column)) => {
                let text = value
                    .as_str()
                    .map_or_else(|| value.to_string(), str::to_owned);
                Value::String(self.strategy(column).apply(&text))
            }
            (Value::String(text), Origin::Statement) => {
                Value::String(statement_without_values(text))
            }
            _ => Value::String(REDACTED.to_owned()),
        }
    }

    fn notes_for(&self, columns: &[Column], origins: &[Origin]) -> Vec<String> {
        columns
            .iter()
            .zip(origins)
            .filter_map(|(column, origin)| {
                let name = crate::shape::escape_cell(&column.name);
                let source = origin.description()?;
                match origin {
                    Origin::Clean => None,
                    Origin::Column(masked) if masked == &column.name => None,
                    Origin::Unknown(reason) => Some(format!(
                        "`{name}` is masked, because it is not known where its values come from: {reason}"
                    )),
                    Origin::Row(_) => Some(format!(
                        "the masked fields of `{name}` are hidden, because it holds a row with {source}"
                    )),
                    Origin::Statement => Some(format!(
                        "`{name}` is {source}, so each value inside it reads ?"
                    )),
                    Origin::Column(_) | Origin::Computed(_) => {
                        Some(format!("`{name}` is masked, because it comes from {source}"))
                    }
                }
            })
            .take(NOTE_CAP)
            .collect()
    }

    pub(crate) fn copy_notes(&self) -> Vec<String> {
        let how = if self.can_set_rules {
            "to mask it, add a rule for it with pg_masking_rules_set and keep the rules that exist in the list"
        } else {
            "to mask it, the operator adds a rule for it to masking.json"
        };
        self.copies
            .iter()
            .take(NOTE_CAP)
            .map(|copied| {
                format!(
                    "the column `{}` of `{}` now holds values from {}, and no rule covers it, so later reads show them; {how}",
                    copied.column, copied.table, copied.source
                )
            })
            .collect()
    }

    pub(crate) fn copy_out(
        &self,
        query: &str,
        columns: &[Column],
    ) -> Option<(String, Vec<String>)> {
        let origins = self.origins(columns);
        if origins.iter().all(Origin::is_clean) {
            return None;
        }
        let column_aliases: Vec<String> = (1..=columns.len())
            .map(|column_number| format!("c{column_number}"))
            .collect();
        let masked_columns: Vec<String> = column_aliases
            .iter()
            .zip(columns)
            .zip(&origins)
            .map(|((column_alias, column), origin)| {
                let masked_value = match origin {
                    Origin::Clean => format!("source.{column_alias}"),
                    Origin::Column(masked) => self.strategy(masked).sql(column_alias),
                    _ => Strategy::Redact.sql(column_alias),
                };
                format!("{masked_value} AS {}", quote_identifier(&column.name))
            })
            .collect();
        let sql = format!(
            "SELECT {} FROM ({query}\n) AS source({})",
            masked_columns.join(", "),
            column_aliases.join(", ")
        );
        Some((sql, self.notes_for(columns, &origins)))
    }

    pub(crate) fn shown(&self, error: Error) -> Error {
        let error = match error {
            Error::SqlFailed { sqlstate, message } if !self.login.words.is_empty() => {
                Error::SqlFailed {
                    sqlstate,
                    message: crate::secrets::text_without_secrets(&crate::secrets::hide(
                        &message,
                        &self.login.words,
                    )),
                }
            }
            other => other,
        };
        match error {
            Error::SqlFailed { sqlstate, .. } if self.can_reach_masked => Error::SqlFailed {
                sqlstate,
                message: WITHHELD.to_owned(),
            },
            other => other,
        }
    }
}

const fn is_constant(kind: Token) -> bool {
    matches!(
        kind,
        Token::Sconst
            | Token::Usconst
            | Token::Bconst
            | Token::Xconst
            | Token::Iconst
            | Token::Fconst
    )
}

fn rewritten(text: &str, shown: impl Fn(Token, &str) -> Option<String>) -> Option<String> {
    let scanned = pg_query::scan(text).ok()?;
    let mut out = String::with_capacity(text.len());
    let mut position = 0;
    for token in &scanned.tokens {
        let start = usize::try_from(token.start).ok()?;
        let end = usize::try_from(token.end).ok()?;
        out.push_str(text.get(position..start)?);
        let word = text.get(start..end)?;
        out.push_str(&shown(token.token(), word).unwrap_or_else(|| word.to_owned()));
        position = end;
    }
    out.push_str(text.get(position..)?);
    Some(out)
}

fn statement_without_values(text: &str) -> String {
    let lowered = text.to_lowercase();
    if CREDENTIAL_WORDS.iter().any(|word| lowered.contains(word)) {
        return WITHHELD_STATEMENT.to_owned();
    }
    rewritten(text, |kind, _| match kind {
        Token::SqlComment | Token::CComment => Some(String::new()),
        kind if is_constant(kind) => Some("?".to_owned()),
        _ => None,
    })
    .unwrap_or_else(|| REDACTED.to_owned())
}

fn constant_value(word: &str) -> String {
    let quoted = word
        .find('\'')
        .and_then(|start| word.get(start..))
        .and_then(|rest| rest.strip_prefix('\''))
        .and_then(|rest| rest.strip_suffix('\''));
    quoted.map_or_else(|| word.to_owned(), |inner| inner.replace("''", "'"))
}

fn constants_in(sql: &str) -> BTreeSet<String> {
    let Ok(scanned) = pg_query::scan(sql) else {
        return BTreeSet::new();
    };
    scanned
        .tokens
        .iter()
        .filter(|token| is_constant(token.token()))
        .filter_map(|token| {
            let range = usize::try_from(token.start).ok()?..usize::try_from(token.end).ok()?;
            sql.get(range).map(constant_value)
        })
        .collect()
}

fn is_given_constant(constant: &str, given_constants: &BTreeSet<String>) -> bool {
    let is_known = |part: &str| {
        let part = part.trim().trim_matches('"');
        given_constants.contains(part) || given_constants.contains(part.trim_start_matches('-'))
    };
    given_constants.contains(constant)
        || is_known(constant)
        || constant
            .strip_prefix('{')
            .and_then(|constant_list| constant_list.strip_suffix('}'))
            .is_some_and(|constant_list| constant_list.split(',').all(is_known))
}

fn expression_without_values(expression: &str, given_constants: &BTreeSet<String>) -> String {
    if let Ok(quoted) = serde_json::from_str::<String>(expression) {
        let shown = expression_without_values(&quoted, given_constants);
        return serde_json::Value::String(shown).to_string();
    }
    rewritten(expression, |kind, word| {
        (is_constant(kind) && !is_given_constant(&constant_value(word), given_constants))
            .then(|| format!("'{REDACTED}'"))
    })
    .unwrap_or_else(|| REDACTED.to_owned())
}

fn holds_expression(key: &str) -> bool {
    !key.starts_with("Rows Removed")
        && [
            "Cond",
            "Filter",
            "Output",
            "Key",
            "Keys",
            "Call",
            "By",
            "Condition",
            "Group",
            "Parameters",
            "Seed",
            "Order",
        ]
        .iter()
        .any(|ending| key.ends_with(ending))
}

fn plan_line_without_values(line: &str, given_constants: &BTreeSet<String>) -> String {
    let trimmed = line.trim_start_matches([' ', '-']);
    let indent = line
        .get(..line.len().saturating_sub(trimmed.len()))
        .unwrap_or_default();
    if let Some((tag, rest)) = trimmed
        .strip_prefix('<')
        .and_then(|rest| rest.split_once('>'))
    {
        return if holds_expression(&tag.replace('-', " ")) && !rest.is_empty() {
            format!("{indent}<{tag}>{REDACTED}</{tag}>")
        } else {
            line.to_owned()
        };
    }
    match trimmed.split_once(": ") {
        Some((key, expression)) if holds_expression(key.trim_matches('"')) => format!(
            "{indent}{key}: {}",
            expression_without_values(expression, given_constants)
        ),
        _ if trimmed.contains('\'') => {
            format!(
                "{indent}{}",
                expression_without_values(trimmed, given_constants)
            )
        }
        _ => line.to_owned(),
    }
}

fn plan_json_without_values(
    node: &serde_json::Value,
    is_expression: bool,
    given_constants: &BTreeSet<String>,
) -> serde_json::Value {
    use serde_json::Value;
    match node {
        Value::Object(object) => Value::Object(
            object
                .iter()
                .map(|(key, child)| {
                    let shown =
                        plan_json_without_values(child, holds_expression(key), given_constants);
                    (key.clone(), shown)
                })
                .collect(),
        ),
        Value::Array(items) => items
            .iter()
            .map(|child| plan_json_without_values(child, is_expression, given_constants))
            .collect(),
        Value::String(text) if is_expression => {
            Value::String(expression_without_values(text, given_constants))
        }
        other => other.clone(),
    }
}

fn plan_without_values(plan: &str, given_constants: &BTreeSet<String>) -> String {
    if let Ok(document) = serde_json::from_str::<serde_json::Value>(plan)
        && document.is_array()
    {
        return plan_json_without_values(&document, false, given_constants).to_string();
    }
    plan.lines()
        .map(|line| plan_line_without_values(line, given_constants))
        .collect::<Vec<String>>()
        .join("\n")
}

const CATALOG_COLUMNS: &str = "SELECT pg_catalog.jsonb_build_object('relations', (\
     SELECT coalesce(pg_catalog.jsonb_agg(pg_catalog.jsonb_build_object(\
       'schema', CASE WHEN n.oid = pg_catalog.pg_my_temp_schema() THEN 'pg_temp' ELSE n.nspname::text END, \
       'name', c.relname::text, \
       'columns', (SELECT coalesce(pg_catalog.jsonb_agg(a.attname::text ORDER BY a.attnum), '[]'::jsonb) \
         FROM pg_catalog.pg_attribute a WHERE a.attrelid = c.oid AND a.attnum > 0 AND NOT a.attisdropped), \
       'definition', CASE WHEN c.relkind IN ('v', 'm') AND n.nspname NOT IN ('pg_catalog', 'information_schema') \
         THEN pg_catalog.pg_get_viewdef(c.oid) END, \
       'remote', CASE WHEN c.relkind = 'f' THEN (SELECT pg_catalog.jsonb_agg((\
           SELECT o.option_value FROM pg_catalog.pg_options_to_table(a.attfdwoptions) AS o(option_name, option_value) \
           WHERE o.option_name = 'column_name') ORDER BY a.attnum) \
         FROM pg_catalog.pg_attribute a WHERE a.attrelid = c.oid AND a.attnum > 0 AND NOT a.attisdropped) END)), '[]'::jsonb) \
     FROM pg_catalog.pg_class c JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace \
     WHERE c.relname::text = ANY(";
const CATALOG_ROUTINES: &str = ")), 'routines', (\
     SELECT coalesce(pg_catalog.jsonb_agg(pg_catalog.jsonb_build_object(\
       'schema', n.nspname::text, 'name', p.proname::text, 'language', l.lanname::text, \
       'arguments', pg_catalog.to_jsonb(p.proargnames), \
       'outputs', CASE WHEN p.proargmodes && ARRAY['o', 'b', 't']::\"char\"[] THEN \
         (SELECT pg_catalog.jsonb_agg(coalesce(p.proargnames[mode.place], 'column' || mode.place) ORDER BY mode.place) \
          FROM pg_catalog.unnest(p.proargmodes) WITH ORDINALITY AS mode(kind, place) \
          WHERE mode.kind = ANY (ARRAY['o', 'b', 't']::\"char\"[])) \
         ELSE (SELECT pg_catalog.jsonb_agg(a.attname::text ORDER BY a.attnum) \
          FROM pg_catalog.pg_type t JOIN pg_catalog.pg_attribute a ON a.attrelid = t.typrelid \
          WHERE t.oid = p.prorettype AND a.attnum > 0 AND NOT a.attisdropped) END, \
       'search_path', (SELECT pg_catalog.substr(setting, 13) FROM pg_catalog.unnest(p.proconfig) AS setting \
         WHERE setting LIKE 'search_path=%' LIMIT 1), \
       'source', coalesce(pg_catalog.pg_get_function_sqlbody(p.oid), p.prosrc))), '[]'::jsonb) \
     FROM pg_catalog.pg_proc p JOIN pg_catalog.pg_namespace n ON n.oid = p.pronamespace \
     JOIN pg_catalog.pg_language l ON l.oid = p.prolang \
     WHERE n.nspname NOT IN ('pg_catalog', 'information_schema') AND p.proname::text = ANY(";

fn name_array<'a>(names: impl Iterator<Item = &'a String>) -> String {
    let names: Vec<String> = names.map(|name| quote_literal(name)).collect();
    format!("ARRAY[{}]::text[]", names.join(", "))
}

fn catalog_sql(names: &Names, known: &Names) -> Option<String> {
    let relations = names.relations.difference(&known.relations);
    let routines = names.routines.difference(&known.routines);
    if relations.clone().next().is_none() && routines.clone().next().is_none() {
        return None;
    }
    Some(format!(
        "{CATALOG_COLUMNS}{}{CATALOG_ROUTINES}{})))::text",
        name_array(relations),
        name_array(routines)
    ))
}

async fn catalog_text(call: &Call, sql: &str, handle: Option<&str>) -> Result<String> {
    let missing = || Error::ProtocolFailed {
        detail: "the catalog answered with no row, so the masking rules could not be checked"
            .to_owned(),
    };
    let Some(handle) = handle else {
        let rows = call.engine().catalog_rows(sql, &[]).await?;
        return super::catalog::read_column::<String>(rows.first().ok_or_else(missing)?, 0);
    };
    let caps = Caps {
        row_cap: 1,
        byte_cap: usize::MAX,
        cell_cap: usize::MAX,
    };
    let rows = call
        .engine()
        .run_write(sql, caps, &call.principal, Some(handle), false)
        .await?;
    super::approvals::first_text(&rows).ok_or_else(missing)
}

async fn load_catalog(
    call: &Call,
    handle: Option<&str>,
    masked_columns: Vec<String>,
    mut names: Names,
) -> Result<Catalog> {
    let mut catalog = Catalog::new(&call.settings().schema.value, masked_columns);
    let mut known = Names::default();
    while let Some(sql) = catalog_sql(&names, &known) {
        let answer = catalog_text(call, &sql, handle).await?;
        let found: Found =
            serde_json::from_str(&answer).map_err(|error| Error::ProtocolFailed {
                detail: format!("the catalog could not be read for the masking rules: {error}"),
            })?;
        known = names.clone();
        catalog.add(found, &mut names);
    }
    catalog.settle();
    Ok(catalog)
}

pub(crate) async fn guard(call: &Call, sql: &str, handle: Option<&str>) -> Result<Guard> {
    guard_statements(call, &[sql], handle).await
}

pub(super) async fn guard_file(call: &Call, statements: &[String]) -> Result<Guard> {
    let statements: Vec<&str> = statements.iter().map(String::as_str).collect();
    guard_statements(call, &statements, None).await
}

const STORED_LOGINS: &str = "SELECT o.option_value::text FROM pg_catalog.pg_user_mappings u, \
     LATERAL pg_catalog.pg_options_to_table(u.umoptions) AS o(option_name, option_value) \
     WHERE o.option_name ~* 'passw|secret|token|credential|api_key|passphrase' AND o.option_name !~* '_required$' AND o.option_value <> ''";

struct ParsedStatements {
    can_be_read: bool,
    words: Vec<String>,
    reads_options: bool,
    names: Names,
    trees: Vec<serde_json::Value>,
}

impl ParsedStatements {
    fn of(statements: &[String], has_rules: bool) -> Self {
        let can_be_read = statements
            .iter()
            .any(|sql| crate::secrets::names_a_connection_catalog(sql));
        let words = statements
            .iter()
            .filter(|sql| {
                crate::classify::classify(sql)
                    .is_ok_and(|parsed| crate::secrets::may_hold_a_connection(&parsed.kind))
            })
            .flat_map(|sql| crate::secrets::secrets_in(sql))
            .collect();
        let reads_options = can_be_read
            && statements.iter().any(|sql| {
                let sql = sql.to_ascii_lowercase();
                sql.contains("user_mapping")
                    || sql.contains("umoptions")
                    || sql.contains("to_table")
            });
        let trees: Vec<serde_json::Value> = if has_rules {
            statements
                .iter()
                .filter_map(|sql| mask_guard::parse(sql))
                .collect()
        } else {
            Vec::new()
        };
        let mut names = Names::default();
        trees.iter().for_each(|tree| names.add_tree(tree));
        Self {
            can_be_read,
            words,
            reads_options,
            names,
            trees,
        }
    }
}

async fn stored_logins(call: &Call) -> Vec<String> {
    let Ok(rows) = call.engine().catalog_rows(STORED_LOGINS, &[]).await else {
        return Vec::new();
    };
    rows.iter()
        .filter_map(|row| super::catalog::read_column::<String>(row, 0).ok())
        .collect()
}

fn read_into(
    guard: &mut Guard,
    catalog: &mut Catalog,
    trees: &[serde_json::Value],
    statements: &[String],
) {
    if trees.len() != statements.len() {
        guard.can_reach_masked = true;
    }
    guard.can_reach_masked |= trees
        .iter()
        .any(|tree| tree.pointer("/stmts/0/stmt/node/DoStmt").is_some());
    for tree in trees {
        let reading = catalog.read(tree);
        guard.can_reach_masked |= reading.can_reach_masked;
        guard.copies.extend(reading.copies);
        guard.outputs = reading.outputs;
        if trees.len() > 1 {
            catalog.learn(tree);
        }
    }
    let is_plan = trees
        .last()
        .is_some_and(|tree| tree.pointer("/stmts/0/stmt/node/ExplainStmt").is_some());
    if is_plan && guard.can_reach_masked {
        guard.plan_constants = Some(
            statements
                .iter()
                .flat_map(|sql| constants_in(sql))
                .collect(),
        );
    }
}

fn guard_statements<'a>(
    call: &'a Call,
    statements: &'a [&'a str],
    handle: Option<&'a str>,
) -> BoxFuture<'a, Result<Guard>> {
    Box::pin(async move {
        let rules = with_every_name(&rules_of(call)?);
        let has_rules = !rules.is_empty();
        let statements: Arc<[String]> = statements.iter().map(|sql| (*sql).to_owned()).collect();
        let to_parse = Arc::clone(&statements);
        let mut parsed =
            super::off_the_runtime(move || ParsedStatements::of(&to_parse, has_rules)).await?;
        if parsed.reads_options {
            parsed.words.extend(stored_logins(call).await);
        }
        let masked_columns: Vec<String> = rules.iter().map(|rule| rule.column.clone()).collect();
        let mut guard = Guard {
            rules,
            login: Login {
                can_be_read: parsed.can_be_read,
                words: parsed.words,
            },
            can_set_rules: call.may_call(&tool_specs::PG_MASKING_RULES_SET),
            ..Guard::default()
        };
        if !has_rules {
            return Ok(guard);
        }
        let trees = parsed.trees;
        let mut catalog = load_catalog(call, handle, masked_columns, parsed.names).await?;
        super::off_the_runtime(move || {
            read_into(&mut guard, &mut catalog, &trees, &statements);
            guard
        })
        .await
    })
}

const COPIED_COLUMNS: &str = "SELECT c.relkind::text, coalesce((SELECT pg_catalog.jsonb_agg(a.attname::text ORDER BY a.attnum) \
     FROM pg_catalog.pg_attribute a WHERE a.attrelid = c.oid AND a.attnum > 0 AND NOT a.attisdropped \
     AND a.attgenerated = ''), '[]'::jsonb)::text \
     FROM pg_catalog.pg_class c JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace \
     WHERE n.nspname = $1 AND c.relname = $2";

pub(super) async fn table_query(
    call: &Call,
    table: &QualifiedName,
    columns: &[String],
) -> Result<Option<String>> {
    let rows = call
        .engine()
        .catalog_rows(COPIED_COLUMNS, &[&table.schema, &table.name])
        .await?;
    let Some(row) = rows.first() else {
        return Ok(None);
    };
    let kind: String = super::catalog::read_column(row, 0)?;
    let stored: String = super::catalog::read_column(row, 1)?;
    let column_names: Vec<String> = if columns.is_empty() {
        serde_json::from_str(&stored).map_err(|error| Error::ProtocolFailed {
            detail: format!("the columns of the table could not be read: {error}"),
        })?
    } else {
        columns.to_vec()
    };
    if column_names.is_empty() {
        return Ok(None);
    }
    let column_names: Vec<String> = column_names
        .iter()
        .map(|name| quote_identifier(name))
        .collect();
    let only = if kind == "r" { "ONLY " } else { "" };
    Ok(Some(format!(
        "SELECT {} FROM {only}{}",
        column_names.join(", "),
        table.sql()
    )))
}

pub(super) async fn answer_columns(call: &Call, query: &str) -> Result<Vec<Column>> {
    let sql = format!("SELECT * FROM ({query}\n) AS source LIMIT 0");
    let answer = call.engine().run_read(&sql, call.caps(1)).await?;
    Ok(answer.columns)
}

pub(crate) fn may_hide_something(call: &Call) -> bool {
    rules_of(call).map_or(true, |rules| !rules.is_empty())
}

pub(crate) fn file_notes(call: &Call) -> Vec<String> {
    let rules = match rules_of(call) {
        Ok(rules) => rules,
        Err(error) => {
            let how = if call.may_call(&tool_specs::PG_MASKING_RULES_SET) {
                "pg_masking_rules_set writes the rules anew"
            } else {
                "the operator corrects the rules"
            };
            return vec![format!(
                "the masking rules cannot be read ({error}), so this says only that the file holds every value as it is; only the user that OwnPG runs as can read it, and {how}"
            )];
        }
    };
    if rules.is_empty() {
        return Vec::new();
    }
    let columns: Vec<&str> = rules.iter().map(|rule| rule.column.as_str()).collect();
    vec![format!(
        "the file holds the real values of the masked column(s) {}, because a dump cannot mask them; only the user that OwnPG runs as can read it",
        columns.join(", ")
    )]
}

fn other_rules_are_stored(stored: Option<&[MaskRule]>) -> Error {
    let detail = match stored {
        Some(stored) => format!(
            "somebody changed the rules since you read them, so nothing was written; now {} is stored. Send the list again with what should stay, and these rules as `replaces`",
            listed(stored)
        ),
        None => "the stored rules cannot be read, so nothing can be compared with them; leave `replaces` out to write the rules anew".to_owned(),
    };
    Error::ArgumentInvalid {
        argument: "replaces".to_owned(),
        detail,
    }
}

fn removal_needs_the_stored_rules(
    stored: &[MaskRule],
    removed: &[MaskRule],
    weakened: &[MaskRule],
) -> Error {
    let changes: Vec<String> = [
        ("leaves out", removed),
        ("replaces with another mask", weakened),
    ]
    .into_iter()
    .filter(|(_, rules)| !rules.is_empty())
    .map(|(verb, rules)| format!("{verb} {}", listed(rules)))
    .collect();
    Error::ArgumentInvalid {
        argument: "replaces".to_owned(),
        detail: format!(
            "the list {}, so every caller could read more than now; nothing was written. To keep a rule, send it in `columns` as it is stored. To change it, send `replaces` with the rules that are stored now, which are {}",
            changes.join(" and "),
            listed(stored)
        ),
    }
}

fn hold_the_rules(data_dir: &Path) -> Result<std::fs::File> {
    let path = data_dir.join(RULES_LOCK);
    let unwritable = |source: std::io::Error| Error::ConfigUnwritable {
        path: path.clone(),
        source,
    };
    crate::config::profile::create_private_directory(data_dir).map_err(unwritable)?;
    let file = private_file(&path).map_err(unwritable)?;
    file.lock().map_err(unwritable)?;
    Ok(file)
}

#[derive(Debug)]
struct RulesChange {
    report: MaskingReport,
    before: Option<Vec<MaskRule>>,
}

fn set_rules(
    data_dir: &Path,
    args: &MaskingSetArgs,
    in_force: impl Fn() -> Option<Vec<MaskRule>>,
) -> Result<RulesChange> {
    let path = data_dir.join(RULES_FILE);
    if let Some(error) = args.columns.iter().find_map(unusable) {
        return Err(error);
    }
    let writes = args.confirm && !args.dry_run;
    let _held = if writes {
        Some(hold_the_rules(data_dir)?)
    } else {
        None
    };
    let before = in_force();
    if let Some(expected) = &args.replaces
        && !before
            .as_ref()
            .is_some_and(|stored| holds_the_same(stored, expected))
    {
        return Err(other_rules_are_stored(before.as_deref()));
    }
    let removed = left_out(before.as_deref().unwrap_or_default(), &args.columns);
    if !args.dry_run && !args.confirm {
        let mut reason =
            "replacing the column masking rules changes what every read returns".to_owned();
        if !removed.is_empty() {
            reason.push_str(&format!(
                "; the list leaves out {}, so every caller could read what that masks",
                listed(&removed)
            ));
        }
        return Err(Error::ConfirmationRequired {
            operation: tool_specs::PG_MASKING_RULES_SET.name.to_owned(),
            reason,
            accepts_dry_run: true,
        });
    }
    if writes {
        if let Some(stored) = &before
            && args.replaces.is_none()
        {
            let weakened = weakened(stored, &args.columns);
            if !(removed.is_empty() && weakened.is_empty()) {
                return Err(removal_needs_the_stored_rules(stored, &removed, &weakened));
            }
        }
        write_rules(&path, &args.columns)?;
    }
    Ok(RulesChange {
        report: MaskingReport {
            file: path.display().to_string(),
            columns: args.columns.clone(),
            removed,
            is_applied: writes,
            dry_run: args.dry_run,
        },
        before,
    })
}

fn remarks_on(change: &RulesChange) -> Vec<super::Remark> {
    let report = &change.report;
    let mut remarks = Vec::new();
    if !report.removed.is_empty() {
        let removed = listed(&report.removed);
        remarks.push(super::Remark::new(if report.dry_run {
            format!(
                "the list leaves out {removed}, so the write removes that and every caller can read what it masks; add it to the list when it should stay"
            )
        } else {
            format!(
                "the list left out {removed}, so that is removed and every caller can read what it masked"
            )
        }));
    }
    let loosened = weakened(
        change.before.as_deref().unwrap_or_default(),
        &report.columns,
    );
    if report.dry_run && !loosened.is_empty() {
        remarks.push(super::Remark::new(format!(
            "the list replaces {} with another mask, so every caller can read another part of the value",
            listed(&loosened)
        )));
    }
    match &change.before {
        Some(before) if report.dry_run => {
            remarks.push(
                super::Remark::new(
                    "the call in `nextCalls` writes these rules, and is refused when somebody changed the stored ones in between",
                )
                .with_next_call(NoticeCall::new(
                    tool_specs::PG_MASKING_RULES_SET.name,
                    &serde_json::json!({
                        "columns": report.columns,
                        "replaces": before,
                        "confirm": true
                    }),
                    "writes the rules of this dry run",
                )),
            );
        }
        Some(_) => {}
        None => remarks.push(super::Remark::new(
            "the rules stored before cannot be read, so what this list leaves out is not known",
        )),
    }
    remarks
}

fn rules_answer(report: &MaskingReport, operation: &str, decision: Decision) -> Outcome {
    let masked_columns: Vec<String> = report
        .columns
        .iter()
        .map(|rule| format!("{} {}", rule.column, rule.strategy))
        .collect();
    let left_out = if report.removed.is_empty() {
        String::new()
    } else {
        format!("left out: {}; ", listed(&report.removed))
    };
    let facts = AuditFacts {
        operation: Some(operation.to_owned()),
        statement: Some(crate::shape::cut_graphemes(
            &format!("{left_out}masked columns: {}", masked_columns.join(", ")),
            crate::audit::SHORT_STATEMENT_CAP,
        )),
        decision: Some(decision),
        ..AuditFacts::default()
    };
    Ok(ToolOutput::structured(report, report.render())?
        .with_facts(facts)
        .into())
}

fn shown_file(call: &Call) -> String {
    if call.context.transport == Transport::Http {
        return RULES_FILE.to_owned();
    }
    let path = call.settings().paths.data_dir.join(RULES_FILE);
    path.display().to_string()
}

pub fn rules(call: Call, _args: NoArgs) -> BoxFuture<'static, Outcome> {
    Box::pin(async move {
        let report = MaskingReport {
            file: shown_file(&call),
            columns: rules_of(&call)?,
            removed: Vec::new(),
            is_applied: false,
            dry_run: false,
        };
        let mut outcome = rules_answer(&report, "get", Decision::Allowed);
        if let Ok(super::Reply::Output(output)) = &mut outcome {
            let notes = notes_on_the_names(&call, &report.columns).await;
            output
                .remarks
                .extend(notes.into_iter().map(super::Remark::new));
        }
        outcome
    })
}

fn refused_write(call: &Call, args: &MaskingSetArgs, error: Error) -> super::ToolFailure {
    let is_about_the_stored_rules =
        matches!(&error, Error::ArgumentInvalid { argument, .. } if argument == "replaces");
    let dry_run = is_about_the_stored_rules
        .then(|| {
            next_call(
                call,
                tool_specs::PG_MASKING_RULES_SET.name,
                serde_json::json!({"columns": args.columns, "dry_run": true}),
                "names each rule that the list leaves out, and offers the call that writes it",
            )
        })
        .flatten()
        .and_then(|typed| serde_json::to_value(typed).ok());
    super::ToolFailure::from(error).with_next_calls(dry_run.into_iter().collect())
}

pub fn rules_set(call: Call, args: MaskingSetArgs) -> BoxFuture<'static, Outcome> {
    Box::pin(async move {
        let data_dir = call.settings().paths.data_dir.clone();
        let masking = Arc::clone(&call.context.masking);
        let wanted = args.clone();
        let written = super::off_the_runtime(move || {
            set_rules(&data_dir, &wanted, || match masking.current().as_ref() {
                StoredRules::Known(rules) => Some(rules.clone()),
                StoredRules::Unreadable(_) => None,
            })
        })
        .await?;
        let mut change = written.map_err(|error| refused_write(&call, &args, error))?;
        change.report.file = shown_file(&call);
        let remarks = remarks_on(&change);
        let RulesChange { report, before } = change;
        let decision = if report.dry_run {
            Decision::DryRun
        } else {
            Decision::ConfirmedArgument
        };
        let mut outcome = rules_answer(&report, "set", decision);
        if let Ok(super::Reply::Output(output)) = &mut outcome {
            let notes = notes_on_the_names(&call, &args.columns).await;
            output.remarks.extend(remarks);
            output
                .remarks
                .extend(notes.into_iter().map(super::Remark::new));
        }
        let is_stored = rules_of(&call).is_ok_and(|stored| stored == args.columns);
        let undo_call = before.and_then(|before| {
            next_call(
                &call,
                tool_specs::PG_MASKING_RULES_SET.name,
                serde_json::json!({
                    "columns": before,
                    "replaces": args.columns,
                    "confirm": true
                }),
                "puts the old rules back",
            )
        });
        let added_report = AddedReport::new(
            format!("{} column rule(s) count from now on", args.columns.len()),
            change::known_check(
                is_stored,
                "the rules file holds the rules as they were sent",
            ),
            change::undo_with(undo_call, "put the old rules back"),
        )
        .next(next_call(
            &call,
            tool_specs::PG_MASKING_RULES.name,
            serde_json::json!({}),
            "read the rules",
        ));
        change::add_report(&call, outcome, "", added_report).await
    })
}

const SAMPLE_DESCRIPTION: &str = "Return a bounded sample of rows from one table in the schema of the call, with the masking rules from masking.json applied before the answer is rendered. limit is capped at 1000; row_cap bounds the page. Use it to show an agent what a table holds without exposing a masked column.";

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SampleArgs {
    #[schemars(description = "Table name, optionally schema-qualified.")]
    pub table: String,
    #[serde(default)]
    #[schemars(description = "Rows to return, 1 to 1000; 0 uses 100.")]
    pub limit: u32,
    #[serde(default)]
    #[schemars(description = "Rows per page; 0 uses the configured default.")]
    pub row_cap: u32,
}

fn sample_sql(table: &crate::render::QualifiedName, limit: u32) -> String {
    format!("SELECT * FROM {} LIMIT {limit}", table.sql())
}

pub fn sample(call: Call, args: SampleArgs) -> BoxFuture<'static, Outcome> {
    Box::pin(async move {
        let table = super::ddl::scoped_name(&call, "table", &args.table)?;
        let limit = if args.limit == 0 {
            100
        } else {
            args.limit.min(1_000)
        };
        let sql = sample_sql(&table, limit);
        let classification = crate::render::verify(&sql, &["SelectStmt"])?;
        let mut facts = super::read::facts_for(&classification);
        facts.operation = Some("sample".to_owned());
        let page = if args.row_cap == 0 {
            limit
        } else {
            args.row_cap.min(limit)
        };
        let guard = guard(&call, &sql, None)
            .await
            .map_err(|error| ToolFailure::from(error).with_facts(facts.clone()))?;
        let mut rows = call
            .engine()
            .run_read(&sql, call.caps(page))
            .await
            .map_err(|error| ToolFailure::from(guard.shown(error)).with_facts(facts.clone()))?;
        guard.mask(&mut rows);
        let facts = facts.with_result(&rows);
        let text = rows.render_text();
        Ok(ToolOutput::structured(&rows, text)?
            .with_facts(facts)
            .into())
    })
}

pub fn routes() -> Result<Vec<Route>> {
    Ok(vec![
        route::<NoArgs, MaskingReport, _>(&tool_specs::PG_MASKING_RULES, RULES_DESCRIPTION, rules)?,
        route::<MaskingSetArgs, WithChange<MaskingReport>, _>(
            &tool_specs::PG_MASKING_RULES_SET,
            RULES_SET_DESCRIPTION,
            rules_set,
        )?,
        route::<SampleArgs, ResultSet, _>(&tool_specs::PG_SAMPLE, SAMPLE_DESCRIPTION, sample)?,
    ])
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::shape::{Column, UNTRUSTED_NOTICE};

    #[test]
    fn the_sample_statement_is_one_select_with_the_limit() {
        let table = crate::render::QualifiedName::parse(
            "table",
            "users",
            crate::config::Reach::limited_to("public"),
        )
        .expect("the table name");
        let sql = sample_sql(&table, 25);
        assert_eq!(sql, "SELECT * FROM \"public\".\"users\" LIMIT 25");
        let classification = crate::render::verify(&sql, &["SelectStmt"]).expect("the statement");
        assert!(classification.refusals.is_empty());
    }

    fn result_set(cells: Vec<Option<&str>>) -> ResultSet {
        ResultSet {
            columns: vec![Column {
                name: "email".to_owned(),
                type_name: "text".to_owned(),
            }],
            rows: cells
                .into_iter()
                .map(|cell| vec![cell.map(|text| Cell::Text(text.to_owned()))])
                .collect(),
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
        }
    }

    fn rule(strategy: &str) -> MaskRule {
        MaskRule {
            column: "email".to_owned(),
            strategy: strategy.to_owned(),
        }
    }

    #[test]
    fn each_strategy_replaces_the_cell_text() {
        assert_eq!(Strategy::Redact.apply("alice@example.com"), REDACTED);
        assert_eq!(Strategy::Email.apply("alice@example.com"), "a***");
        assert_eq!(Strategy::Email.apply(""), REDACTED);
        assert_eq!(Strategy::Last4.apply("1234567890"), "***7890");
        assert_eq!(Strategy::Last4.apply("12345"), "***2345");
        assert_eq!(Strategy::Last4.apply("1234"), REDACTED);
        assert_eq!(Strategy::Last4.apply(""), REDACTED);
        assert_eq!(Strategy::parse(" REDACT "), None);
    }

    fn guard_with(rules: &[MaskRule], outputs: Vec<Output>) -> Guard {
        Guard {
            rules: rules.to_vec(),
            can_reach_masked: true,
            outputs,
            ..Guard::default()
        }
    }

    fn mask_result(rows: &mut ResultSet, rules: &[MaskRule]) {
        let clean = Output::One("email".to_owned(), Origin::Clean);
        guard_with(rules, vec![clean]).mask(rows);
    }

    #[test]
    fn each_origin_has_its_own_mask_and_its_own_note() {
        let email = || Origin::Column("email".to_owned());
        let shown = |cell: &str, origin: Origin| {
            let mut rows = result_set(vec![Some(cell), None]);
            rows.columns[0].name = "x".to_owned();
            let outputs = vec![Output::One("x".to_owned(), origin)];
            guard_with(&[rule("email")], outputs).mask(&mut rows);
            assert_eq!(rows.rows[1][0], None);
            let text = rows.rows[0][0].as_ref().unwrap().text();
            (text, rows.notes.join("\n"), rows.render_text())
        };
        let (text, note, rendered) = shown("alice@example.com", email());
        assert_eq!(text, "a***");
        assert!(
            note.contains("comes from the masked column `email`"),
            "{note}"
        );
        assert!(rendered.contains(&format!("note: {note}")), "{rendered}");
        let (text, _, _) = shown("lice@example.com", Origin::Computed("`email`".to_owned()));
        assert_eq!(text, REDACTED);
        let (text, note, _) = shown("alice", Origin::Unknown("nobody knows".to_owned()));
        assert_eq!(text, REDACTED);
        assert!(note.contains("nobody knows"), "{note}");
        let fields = [
            ("id".to_owned(), Origin::Clean),
            ("email".to_owned(), email()),
        ];
        let row = || Origin::Row(fields.clone().into());
        let (text, note, _) = shown(r#"{"id":1,"email":"alice","other":"b"}"#, row());
        let document: serde_json::Value = serde_json::from_str(&text).unwrap();
        assert_eq!(
            document,
            serde_json::json!({"id": 1, "email": "a***", "other": "b"})
        );
        assert!(note.contains("masked fields"), "{note}");
        let (text, _, _) = shown(r#"[{"id":1,"email":null},{"id":2,"email":"zoe"}]"#, row());
        assert!(text.contains("null") && text.contains("z***"), "{text}");
        assert_eq!(shown("(1,alice)", row()).0, REDACTED);
        assert_eq!(shown(r#"{"id":1,"email":"ali"#, row()).0, REDACTED);
        let (text, _, _) = shown(
            "SELECT * FROM t WHERE a = 'alice' AND b = 42 -- alice",
            Origin::Statement,
        );
        assert_eq!(text, "SELECT * FROM t WHERE a = ? AND b = ? ");
        assert_eq!(shown("SELECT 'ali", Origin::Statement).0, REDACTED);
        assert_eq!(
            shown("ALTER ROLE r PASSWORD 'x'", Origin::Statement).0,
            WITHHELD_STATEMENT
        );
    }

    #[test]
    fn an_answer_that_does_not_match_the_statement_is_masked_whole() {
        let mut rows = result_set(vec![Some("alice")]);
        rows.columns[0].name = "x".to_owned();
        guard_with(&[rule("redact")], Vec::new()).mask(&mut rows);
        assert_eq!(rows.rows[0][0], Some(Cell::Text(REDACTED.to_owned())));
        assert!(rows.notes[0].contains(UNMATCHED), "{:?}", rows.notes);
        let mut rows = result_set(vec![Some("alice")]);
        Guard::default().mask(&mut rows);
        assert_eq!(rows.rows[0][0], Some(Cell::Text("alice".to_owned())));
        assert!(rows.notes.is_empty());
    }

    #[test]
    fn a_plan_hides_each_constant_the_caller_did_not_write() {
        let given_constants =
            constants_in("SELECT 1 FROM t WHERE a = 'mine' AND b IN ('x', 'it''s') AND c > 5");
        let plan = "Seq Scan on t  (cost=0.00..1.05 rows=5 width=4)\n  Filter: ((a = 'mine'::text) AND (c > 5) AND (b = 'alice'::text) AND (d < 1234))\n  Rows Removed by Filter: 3\nBuffers: shared hit=7";
        let shown = plan_without_values(plan, &given_constants);
        assert!(shown.contains("rows=5 width=4"), "{shown}");
        assert!(shown.contains("'mine'") && shown.contains("> 5"), "{shown}");
        assert!(shown.contains("Rows Removed by Filter: 3"), "{shown}");
        assert!(shown.contains("hit=7"), "{shown}");
        assert!(
            !shown.contains("alice") && !shown.contains("1234"),
            "{shown}"
        );
        let array_plan = plan_without_values(
            "  Filter: (b = ANY ('{x,it''s}'::text[]))",
            &given_constants,
        );
        assert!(array_plan.contains("{x,it''s}"), "{array_plan}");
        let json = r#"[{"Plan": {"Node Type": "Result", "Plan Rows": 77, "One-Time Filter": "('alice'::text = 'mine'::text)", "Output": ["'alice'::text"]}}]"#;
        let shown = plan_without_values(json, &given_constants);
        assert!(!shown.contains("alice"), "{shown}");
        assert!(shown.contains("77") && shown.contains("mine"), "{shown}");
        let xml = "<One-Time-Filter>(&apos;alice&apos;::text)</One-Time-Filter>";
        assert!(!plan_without_values(xml, &given_constants).contains("alice"));
        let yaml = "    One-Time Filter: \"('alice'::text = 'mine'::text)\"";
        assert!(!plan_without_values(yaml, &given_constants).contains("alice"));
        let quoted_name = r#"    Filter: "(\"Name\" = 'alice'::text)""#;
        let shown = plan_without_values(quoted_name, &given_constants);
        assert!(
            !shown.contains("alice") && shown.contains("Name"),
            "{shown}"
        );
        assert!(
            !plan_without_values(r#"      - "'alice'::text""#, &given_constants).contains("alice")
        );
    }

    #[test]
    fn a_copy_out_is_masked_inside_the_statement() {
        let column = |name: &str| Column {
            name: name.to_owned(),
            type_name: "text".to_owned(),
        };
        let outputs = |origin| {
            vec![
                Output::One("id".to_owned(), Origin::Clean),
                Output::One("Who".to_owned(), origin),
            ]
        };
        let columns = [column("id"), column("Who")];
        let query = "SELECT id, email AS \"Who\" FROM app.users";
        for (strategy, expression) in [
            ("redact", "IS NOT NULL THEN '***' END"),
            ("email", "pg_catalog.left(source.c2::text, 1) || '***'"),
            ("last4", "pg_catalog.right(source.c2::text, 4)"),
        ] {
            let guard = guard_with(
                &[rule(strategy)],
                outputs(Origin::Column("email".to_owned())),
            );
            let (sql, notes) = guard.copy_out(query, &columns).unwrap();
            assert!(sql.contains(expression), "{sql}");
            assert!(sql.starts_with("SELECT source.c1 AS \"id\", "), "{sql}");
            assert!(sql.ends_with(") AS source(c1, c2)"), "{sql}");
            crate::render::verify(&sql, &["SelectStmt"]).unwrap();
            assert_eq!(notes.len(), 1);
        }
        let clean = guard_with(&[rule("redact")], outputs(Origin::Clean));
        assert!(clean.copy_out(query, &columns).is_none());
    }

    #[test]
    fn a_copied_value_is_named_with_the_call_that_covers_it() {
        let guard = Guard {
            copies: vec![Copied {
                source: "the masked column `email`".to_owned(),
                table: "log".to_owned(),
                column: "note".to_owned(),
            }],
            can_set_rules: true,
            ..guard_with(&[rule("redact")], Vec::new())
        };
        let notes = guard.copy_notes();
        assert!(notes[0].contains("`note` of `log`"), "{notes:?}");
        assert!(notes[0].contains("pg_masking_rules_set"), "{notes:?}");
        let locked = Guard {
            can_set_rules: false,
            ..guard
        };
        let notes = locked.copy_notes();
        assert!(!notes[0].contains("pg_masking_rules_set"), "{notes:?}");
        assert!(notes[0].contains("the operator adds a rule"), "{notes:?}");
    }

    #[test]
    fn a_server_message_about_a_masked_table_is_withheld() {
        let failed = || Error::SqlFailed {
            sqlstate: Some("22P02".to_owned()),
            message: "invalid input syntax for type integer: \"alice@example.comx\"".to_owned(),
        };
        let guard = |can_reach_masked| Guard {
            rules: vec![rule("redact")],
            can_reach_masked,
            ..Guard::default()
        };
        let shown = guard(true).shown(failed()).to_string();
        assert!(!shown.contains("alice"), "{shown}");
        assert!(shown.contains("22P02"), "{shown}");
        assert!(WITHHELD.starts_with(crate::error::MESSAGE_WITHHELD));
        assert!(guard(false).shown(failed()).to_string().contains("alice"));
        let lost = guard(true).shown(Error::CommitOutcomeUnknown {
            operation: "COMMIT".to_owned(),
        });
        assert!(lost.leaves_outcome_unknown());
    }

    #[test]
    fn the_catalog_query_reads_and_asks_only_for_new_names() {
        let mut names = Names::default();
        assert!(catalog_sql(&names, &Names::default()).is_none());
        names.relations.insert("o'users".to_owned());
        names.routines.insert("f".to_owned());
        let sql = catalog_sql(&names, &Names::default()).unwrap();
        let classification = crate::render::verify(&sql, &["SelectStmt"]).unwrap();
        assert_eq!(classification.class, crate::classify::StatementClass::Read);
        assert!(sql.contains("'o''users'"), "{sql}");
        assert!(catalog_sql(&names, &names.clone()).is_none());
    }

    #[test]
    fn a_matching_column_is_masked_and_a_null_is_left_alone() {
        let mut rows = result_set(vec![
            Some("alice@example.com"),
            None,
            Some("bob@example.com"),
        ]);
        mask_result(&mut rows, &[rule("email")]);
        assert_eq!(rows.rows[0][0], Some(Cell::Text("a***".to_owned())));
        assert_eq!(rows.rows[1][0], None);
        assert_eq!(rows.rows[2][0], Some(Cell::Text("b***".to_owned())));
    }

    #[test]
    fn a_column_without_a_rule_keeps_its_value() {
        let mut rows = result_set(vec![Some("alice@example.com")]);
        mask_result(
            &mut rows,
            &[MaskRule {
                column: "other".to_owned(),
                strategy: "redact".to_owned(),
            }],
        );
        assert_eq!(
            rows.rows[0][0],
            Some(Cell::Text("alice@example.com".to_owned()))
        );
    }

    #[test]
    fn the_rules_file_round_trips_with_owner_only_mode() {
        let directory = tempfile::tempdir().unwrap();
        assert!(read_rules(directory.path()).unwrap().is_empty());
        let rules = vec![rule("email")];
        write_rules(&directory.path().join(RULES_FILE), &rules).unwrap();
        assert_eq!(read_rules(directory.path()).unwrap(), rules);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(directory.path().join(RULES_FILE))
                .unwrap()
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(mode, 0o600);
        }
    }

    #[test]
    fn a_rule_with_a_table_before_the_column_masks_the_column() {
        let rule = |column: &str| MaskRule {
            column: column.to_owned(),
            strategy: "last4".to_owned(),
        };
        let names: Vec<String> = with_every_name(&[
            rule("app.people.\"Phone\""),
            rule("email"),
            rule("app.people.email"),
            rule("\"Full \"\"name\"\".x\""),
            rule("People.Tax_ID"),
        ])
        .into_iter()
        .map(|rule| rule.column)
        .collect();
        assert_eq!(
            names,
            [
                "app.people.\"Phone\"",
                "email",
                "app.people.email",
                "\"Full \"\"name\"\".x\"",
                "People.Tax_ID",
                "Phone",
                "Full \"name\".x",
                "Tax_ID",
                "tax_id"
            ]
        );
    }

    #[test]
    fn a_rule_that_names_no_column_is_refused_and_not_kept_as_if_it_counted() {
        let folder = tempfile::tempdir().unwrap();
        for column in ["people.*", "*", "", " ", "app.people.", "app.\"\""] {
            let rule = MaskRule {
                column: column.to_owned(),
                strategy: "redact".to_owned(),
            };
            let args = MaskingSetArgs {
                columns: vec![rule.clone()],
                replaces: None,
                dry_run: true,
                confirm: false,
            };
            let refused = set_in(folder.path(), &args).unwrap_err();
            assert!(refused.to_string().contains("names no column"), "{refused}");
            write_rules(&folder.path().join(RULES_FILE), &[rule]).unwrap();
            assert_eq!(
                read_rules(folder.path()).unwrap_err().id(),
                crate::error::ErrorId::ConfigInvalid
            );
        }
    }

    #[test]
    fn two_rules_for_one_name_that_differ_hide_the_whole_value() {
        let rule = |column: &str, strategy: &str| MaskRule {
            column: column.to_owned(),
            strategy: strategy.to_owned(),
        };
        let strategy = |rules: &[MaskRule]| {
            let guard = Guard {
                rules: with_every_name(rules),
                ..Guard::default()
            };
            guard.strategy("email")
        };
        assert_eq!(
            strategy(&[rule("email", "last4"), rule("app.people.email", "redact")]),
            Strategy::Redact
        );
        assert_eq!(
            strategy(&[rule("email", "last4"), rule("app.people.email", "last4")]),
            Strategy::Last4
        );
    }

    fn set_in(data_dir: &Path, args: &MaskingSetArgs) -> Result<MaskingReport> {
        set_rules(data_dir, args, || read_rules(data_dir).ok()).map(|change| change.report)
    }

    fn named(column: &str, strategy: &str) -> MaskRule {
        MaskRule {
            column: column.to_owned(),
            strategy: strategy.to_owned(),
        }
    }

    #[test]
    fn each_rule_that_a_list_leaves_out_is_named_before_and_after_the_write() {
        let directory = tempfile::tempdir().unwrap();
        let stored = vec![named("email", "redact"), named("phone", "last4")];
        write_rules(&directory.path().join(RULES_FILE), &stored).unwrap();
        let args = |dry_run: bool, confirm: bool| MaskingSetArgs {
            columns: vec![named("iban", "redact"), named("app.people.email", "last4")],
            replaces: None,
            dry_run,
            confirm,
        };
        let refused = set_in(directory.path(), &args(false, false)).unwrap_err();
        assert!(refused.to_string().contains("`phone` last4"), "{refused}");
        assert!(!refused.to_string().contains("`email`"), "{refused}");
        let in_force = || read_rules(directory.path()).ok();
        let dry = set_rules(directory.path(), &args(true, false), in_force).unwrap();
        assert_eq!(dry.report.removed, [named("phone", "last4")]);
        assert!(dry.report.render().contains("left out: phone  last4"));
        let remarks = remarks_on(&dry);
        assert!(remarks[0].note.contains("`phone` last4"), "{remarks:?}");
        assert!(remarks[1].note.contains("`email` redact"), "{remarks:?}");
        let offered = remarks[2].next_call.as_ref().unwrap();
        let offered: MaskingSetArgs =
            serde_json::from_value(serde_json::Value::Object(offered.arguments.clone())).unwrap();
        assert!(offered.confirm && !offered.dry_run);
        assert_eq!(offered.replaces, Some(stored));
        let done = set_rules(directory.path(), &offered, in_force).unwrap();
        assert_eq!(done.report.removed, [named("phone", "last4")]);
        let remarks = remarks_on(&done);
        assert_eq!(remarks.len(), 1, "{remarks:?}");
        assert!(remarks[0].note.contains("is removed"), "{remarks:?}");
    }

    #[test]
    fn a_weaker_mask_needs_the_stored_rules_and_a_stronger_one_does_not() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join(RULES_FILE);
        for (stored, wanted, is_refused) in [
            ("redact", "last4", true),
            ("redact", "email", true),
            ("last4", "email", true),
            ("last4", "redact", false),
            ("last4", "last4", false),
        ] {
            write_rules(&path, &[named("app.people.email", stored)]).unwrap();
            let args = MaskingSetArgs {
                columns: vec![named("email", wanted)],
                replaces: None,
                dry_run: false,
                confirm: true,
            };
            let done = set_in(directory.path(), &args);
            assert_eq!(done.is_err(), is_refused, "{stored} {wanted}: {done:?}");
            let kept = if is_refused { stored } else { wanted };
            assert_eq!(read_rules(directory.path()).unwrap()[0].strategy, kept);
        }
    }

    #[test]
    fn a_write_over_rules_that_changed_since_is_refused_and_writes_nothing() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join(RULES_FILE);
        let first = vec![named("email", "redact"), named("phone", "last4")];
        write_rules(&path, &first).unwrap();
        let add = |column: &str| {
            let mut columns = first.clone();
            columns.push(named(column, "redact"));
            let mut replaces = first.clone();
            replaces.reverse();
            MaskingSetArgs {
                columns,
                replaces: Some(replaces),
                dry_run: false,
                confirm: true,
            }
        };
        assert!(set_in(directory.path(), &add("iban")).is_ok());
        let refused = set_in(directory.path(), &add("tax_id")).unwrap_err();
        assert_eq!(refused.id(), crate::error::ErrorId::ArgumentInvalid);
        assert!(refused.to_string().contains("`iban` redact"), "{refused}");
        assert_eq!(read_rules(directory.path()).unwrap(), add("iban").columns);
        std::fs::write(&path, "{").unwrap();
        let refused = set_in(directory.path(), &add("tax_id")).unwrap_err();
        assert!(
            refused.to_string().contains("leave `replaces` out"),
            "{refused}"
        );
        let anew = MaskingSetArgs {
            replaces: None,
            ..add("tax_id")
        };
        assert!(set_in(directory.path(), &anew).is_ok());
        assert_eq!(read_rules(directory.path()).unwrap(), anew.columns);
    }

    #[test]
    fn only_one_of_many_writers_at_once_replaces_the_rules_that_all_of_them_read() {
        let directory = tempfile::tempdir().unwrap();
        let written: usize = std::thread::scope(|scope| {
            let writers: Vec<_> = (0..8)
                .map(|number| {
                    let folder = directory.path();
                    scope.spawn(move || {
                        let args = MaskingSetArgs {
                            columns: vec![named(&format!("c{number}"), "redact")],
                            replaces: Some(Vec::new()),
                            dry_run: false,
                            confirm: true,
                        };
                        usize::from(set_in(folder, &args).is_ok())
                    })
                })
                .collect();
            writers
                .into_iter()
                .map(|writer| writer.join().unwrap())
                .sum()
        });
        assert_eq!(written, 1);
    }

    #[test]
    fn setting_rules_needs_a_dry_run_and_a_confirmation() {
        let directory = tempfile::tempdir().unwrap();
        let refused = set_in(
            directory.path(),
            &MaskingSetArgs {
                columns: vec![rule("email")],
                replaces: None,
                dry_run: false,
                confirm: false,
            },
        )
        .unwrap_err();
        assert_eq!(refused.id(), crate::error::ErrorId::ConfirmationRequired);
        assert!(refused.to_string().contains("pg_masking_rules"));
        assert!(!directory.path().join(RULES_FILE).exists());
        let dry = set_in(
            directory.path(),
            &MaskingSetArgs {
                columns: vec![rule("email")],
                replaces: None,
                dry_run: true,
                confirm: false,
            },
        )
        .unwrap();
        assert!(dry.dry_run);
        assert!(!dry.is_applied);
        assert_eq!(dry.columns, vec![rule("email")]);
        assert!(!directory.path().join(RULES_FILE).exists());
        let applied = set_in(
            directory.path(),
            &MaskingSetArgs {
                columns: vec![rule("email")],
                replaces: None,
                dry_run: false,
                confirm: true,
            },
        )
        .unwrap();
        assert!(!applied.dry_run);
        assert!(applied.is_applied);
        assert_eq!(read_rules(directory.path()).unwrap(), vec![rule("email")]);
    }

    #[test]
    fn clearing_the_rules_still_needs_confirmation() {
        let directory = tempfile::tempdir().unwrap();
        write_rules(&directory.path().join(RULES_FILE), &[rule("email")]).unwrap();
        let refused = set_in(
            directory.path(),
            &MaskingSetArgs {
                columns: Vec::new(),
                replaces: None,
                dry_run: false,
                confirm: false,
            },
        )
        .unwrap_err();
        assert_eq!(refused.id(), crate::error::ErrorId::ConfirmationRequired);
        assert_eq!(read_rules(directory.path()).unwrap(), vec![rule("email")]);
        let clear = |replaces: Option<Vec<MaskRule>>| {
            set_in(
                directory.path(),
                &MaskingSetArgs {
                    columns: Vec::new(),
                    replaces,
                    dry_run: false,
                    confirm: true,
                },
            )
        };
        let refused = clear(None).unwrap_err();
        assert_eq!(refused.id(), crate::error::ErrorId::ArgumentInvalid);
        assert!(refused.to_string().contains("`email`"), "{refused}");
        assert_eq!(read_rules(directory.path()).unwrap(), vec![rule("email")]);
        assert!(clear(Some(vec![rule("email")])).unwrap().is_applied);
        assert!(read_rules(directory.path()).unwrap().is_empty());
    }

    #[test]
    fn a_malformed_file_or_an_unknown_strategy_is_config_invalid() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join(RULES_FILE);
        std::fs::write(&path, b"{ not json").unwrap();
        assert_eq!(
            read_rules(directory.path()).unwrap_err().id(),
            crate::error::ErrorId::ConfigInvalid
        );
        std::fs::write(
            &path,
            br#"{"columns":[{"column":"email","strategy":"hash"}]}"#,
        )
        .unwrap();
        let error = read_rules(directory.path()).unwrap_err();
        assert_eq!(error.id(), crate::error::ErrorId::ConfigInvalid);
        assert!(error.to_string().contains("hash"));
    }

    #[test]
    fn a_misspelled_field_or_a_link_to_nothing_never_counts_as_no_rules() {
        let directory = tempfile::tempdir().unwrap();
        let file = directory.path().join(RULES_FILE);
        let open = || watch_rules(directory.path(), Arc::new(NoticeBoard::in_memory())).unwrap();
        assert_eq!(*open().current(), StoredRules::default());
        for text in [
            r#"{"colums": [{"column": "email", "strategy": "redact"}]}"#,
            r#"{"columns": [{"column": "email", "strategy": "redact", "tabel": "users"}]}"#,
        ] {
            std::fs::write(&file, text).unwrap();
            let rules = open().current();
            assert!(matches!(*rules, StoredRules::Unreadable(_)), "{text}");
        }
        #[cfg(unix)]
        {
            std::fs::remove_file(&file).unwrap();
            std::os::unix::fs::symlink(directory.path().join("gone"), &file).unwrap();
            assert_ne!(*open().current(), StoredRules::default());
        }
    }
}
