use std::path::Path;

use futures_util::future::BoxFuture;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use super::{Call, Outcome, Route, ToolFailure, ToolOutput, route};
use crate::error::{Error, Result};
use crate::shape::{Cell, ResultSet};
use crate::tool_specs;

const RULES_DESCRIPTION: &str = "Read or set the column masking rules stored in masking.json in the data directory. operation is get to return the stored rules, or set to replace them with columns. Each rule names a column and a strategy: redact turns the value into three asterisks, email keeps the first character and hides the rest, and last4 keeps the final four characters of a value of five or more. The rules apply to every column of that name in pg_run_query results, and a null value is left alone. The file is written with mode 0600 and a missing file means no masking.";

const RULES_FILE: &str = "masking.json";
const REDACTED: &str = "***";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct MaskRule {
    pub column: String,
    pub strategy: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct MaskingArgs {
    #[schemars(description = "get to read the stored rules, or set to replace them.")]
    pub operation: String,
    #[serde(default)]
    #[schemars(
        description = "Rules for set: each column name and its strategy, redact, email, or last4."
    )]
    pub columns: Vec<MaskRule>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, JsonSchema)]
pub struct MaskingReport {
    pub file: String,
    pub columns: Vec<MaskRule>,
    pub is_applied: bool,
}

impl MaskingReport {
    fn render(&self) -> String {
        let mut text = format!(
            "masking rules at {}\napplied: {}\n{} column rule(s)\n",
            self.file,
            self.is_applied,
            self.columns.len()
        );
        for rule in &self.columns {
            text.push_str(&format!("{}  {}\n", rule.column, rule.strategy));
        }
        text
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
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
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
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
        if Strategy::parse(&rule.strategy).is_none() {
            return Err(Error::ConfigInvalid {
                setting: "masking".to_owned(),
                value: path.display().to_string(),
                detail: invalid_strategy(rule).to_string(),
            });
        }
    }
    Ok(file.columns)
}

fn write_rules(path: &Path, columns: &[MaskRule]) -> Result<()> {
    let file = MaskingFile {
        columns: columns.to_vec(),
    };
    let bytes = serde_json::to_vec_pretty(&file).map_err(|error| Error::ProtocolFailed {
        detail: format!("the masking rules could not be serialized: {error}"),
    })?;
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut written = options
        .open(path)
        .map_err(|source| Error::ConfigUnwritable {
            path: path.to_path_buf(),
            source,
        })?;
    std::io::Write::write_all(&mut written, &bytes).map_err(|source| Error::ConfigUnwritable {
        path: path.to_path_buf(),
        source,
    })?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600)).map_err(
            |source| Error::ConfigUnwritable {
                path: path.to_path_buf(),
                source,
            },
        )?;
    }
    Ok(())
}

#[cfg(test)]
pub(crate) fn mask_result(rows: &mut ResultSet, rules: &[MaskRule]) {
    let pairs: Vec<(String, String)> = rules
        .iter()
        .map(|rule| (rule.column.clone(), rule.strategy.clone()))
        .collect();
    apply_named(rows, &pairs);
}

pub(crate) fn mask_result_for_sql(
    rows: &mut ResultSet,
    rules: &[MaskRule],
    sql: &str,
) -> Result<()> {
    let pairs = masked_names(sql, rules)?;
    apply_named(rows, &pairs);
    Ok(())
}

fn apply_named(rows: &mut ResultSet, pairs: &[(String, String)]) {
    for (name, strategy_text) in pairs {
        let Some(strategy) = Strategy::parse(strategy_text) else {
            continue;
        };
        for (index, column) in rows.columns.iter().enumerate() {
            if &column.name != name {
                continue;
            }
            for row in &mut rows.rows {
                if let Some(Some(cell)) = row.get_mut(index) {
                    *cell = Cell::Text(strategy.apply(&cell.text()));
                }
            }
        }
    }
}

fn masked_names(sql: &str, rules: &[MaskRule]) -> Result<Vec<(String, String)>> {
    let mut pairs: Vec<(String, String)> = rules
        .iter()
        .map(|rule| (rule.column.clone(), rule.strategy.clone()))
        .collect();
    if rules.is_empty() {
        return Ok(pairs);
    }
    let Ok(parsed) = pg_query::parse(sql, 0) else {
        return Ok(pairs);
    };
    let Ok(tree) = serde_json::to_value(&parsed.protobuf) else {
        return Ok(pairs);
    };
    let masked_columns: Vec<&str> = rules.iter().map(|rule| rule.column.as_str()).collect();
    let mut seen: Vec<(String, usize)> = Vec::new();
    let mut projected: Vec<(String, usize)> = Vec::new();
    collect_masked_names(&tree, &masked_columns, &mut seen);
    if let Some(targets) = tree
        .pointer("/stmts/0/stmt/node/SelectStmt/target_list")
        .and_then(serde_json::Value::as_array)
    {
        for target in targets {
            let Some(res) = target.get("node").and_then(|node| node.get("ResTarget")) else {
                continue;
            };
            let Some(target_value) = res.get("val") else {
                continue;
            };
            let Some(column) = direct_column(target_value) else {
                continue;
            };
            if !masked_columns.contains(&column) {
                continue;
            }
            bump(&mut projected, column);
            let Some(rule) = rules.iter().find(|rule| rule.column == column) else {
                continue;
            };
            let output_name = res
                .get("name")
                .and_then(serde_json::Value::as_str)
                .filter(|name| !name.is_empty())
                .unwrap_or(column);
            if !pairs.iter().any(|(name, _)| name == output_name) {
                pairs.push((output_name.to_owned(), rule.strategy.clone()));
            }
        }
    }
    for (column, count) in seen {
        if count != count_of(&projected, &column) {
            return Err(Error::ArgumentInvalid {
                argument: "sql".to_owned(),
                detail: format!(
                    "the masked column `{column}` is used outside a plain projected column; select it directly or with an alias, and filter or sort on a column that is not masked"
                ),
            });
        }
    }
    Ok(pairs)
}

fn bump(counts: &mut Vec<(String, usize)>, name: &str) {
    if let Some((_, count)) = counts.iter_mut().find(|(seen, _)| seen == name) {
        *count += 1;
        return;
    }
    counts.push((name.to_owned(), 1));
}

fn count_of(counts: &[(String, usize)], name: &str) -> usize {
    counts
        .iter()
        .find(|(seen, _)| seen == name)
        .map_or(0, |(_, count)| *count)
}

fn collect_masked_names(
    node: &serde_json::Value,
    masked: &[&str],
    counts: &mut Vec<(String, usize)>,
) {
    match node {
        serde_json::Value::String(text) => {
            if masked.contains(&text.as_str()) {
                bump(counts, text);
            }
        }
        serde_json::Value::Array(items) => {
            for item in items {
                collect_masked_names(item, masked, counts);
            }
        }
        serde_json::Value::Object(object) => {
            let is_res_target = object.contains_key("val") && object.contains_key("name");
            for (key, value) in object {
                if is_res_target && key == "name" {
                    continue;
                }
                collect_masked_names(value, masked, counts);
            }
        }
        _ => {}
    }
}

fn direct_column(node: &serde_json::Value) -> Option<&str> {
    node.get("node")?
        .get("ColumnRef")?
        .get("fields")?
        .as_array()?
        .last()?
        .get("node")?
        .get("String")?
        .get("sval")?
        .as_str()
}

pub fn rules(call: Call, args: MaskingArgs) -> BoxFuture<'static, Outcome> {
    Box::pin(async move {
        let data_dir = call.settings().paths.data_dir.clone();
        let path = data_dir.join(RULES_FILE);
        let is_applied = match args.operation.trim() {
            "get" => false,
            "set" => {
                for rule in &args.columns {
                    if Strategy::parse(&rule.strategy).is_none() {
                        return Err(invalid_strategy(rule).into());
                    }
                }
                crate::config::profile::create_private_directory(&data_dir).map_err(|source| {
                    Error::ConfigUnwritable {
                        path: data_dir.clone(),
                        source,
                    }
                })?;
                write_rules(&path, &args.columns)?;
                true
            }
            other => {
                return Err(Error::ArgumentInvalid {
                    argument: "operation".to_owned(),
                    detail: format!("`{other}` is not get or set"),
                }
                .into());
            }
        };
        let columns = if is_applied {
            args.columns
        } else {
            read_rules(&data_dir)?
        };
        let payload = MaskingReport {
            file: path.display().to_string(),
            columns,
            is_applied,
        };
        let text = payload.render();
        Ok(ToolOutput::structured(&payload, text)?.into())
    })
}

const SAMPLE_DESCRIPTION: &str = "Return a bounded sample of rows from one table in the scoped schema, with the masking rules from masking.json applied before the answer is rendered. limit is capped at 1000; row_cap bounds the page. Use it to show an agent what a table holds without exposing a masked column.";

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
        let mut rows = call
            .engine()
            .run_read(&sql, call.caps(page))
            .await
            .map_err(|error| ToolFailure::from(error).with_facts(facts.clone()))?;
        let rules = read_rules(&call.settings().paths.data_dir)?;
        mask_result_for_sql(&mut rows, &rules, &sql)?;
        let facts = facts.with_result(&rows);
        let text = rows.render_text();
        Ok(ToolOutput::structured(&rows, text)?
            .with_facts(facts)
            .into())
    })
}

pub fn routes() -> Result<Vec<Route>> {
    Ok(vec![
        route::<MaskingArgs, MaskingReport, _>(
            &tool_specs::PG_MASKING_RULES,
            RULES_DESCRIPTION,
            rules,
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
        let table = crate::render::QualifiedName::parse("table", "users", "public")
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
            estimate: None,
            rows_affected: None,
            cells_cut: 0,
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
    fn a_bare_column_or_its_alias_carries_the_mask_rule() {
        let rules = [rule("email")];
        let plain = masked_names("SELECT email FROM users", &rules).unwrap();
        assert!(plain.contains(&("email".to_owned(), "email".to_owned())));
        let aliased = masked_names("SELECT email AS contact FROM users", &rules).unwrap();
        assert!(aliased.contains(&("contact".to_owned(), "email".to_owned())));
        let star = masked_names("SELECT * FROM users", &rules).unwrap();
        assert!(star.contains(&("email".to_owned(), "email".to_owned())));
    }

    #[test]
    fn a_masked_column_behind_a_subquery_alias_is_refused() {
        let rules = [rule("email")];
        let hidden = "SELECT * FROM (SELECT email AS contact FROM users) s";
        assert!(masked_names(hidden, &rules).is_err());
        let whole_row = "SELECT (users).email AS contact FROM users";
        assert!(masked_names(whole_row, &rules).is_err());
    }

    #[test]
    fn a_masked_column_outside_the_projection_is_refused() {
        let rules = [rule("email")];
        let predicate = "SELECT count(*) FROM users WHERE email::int = 1";
        assert!(masked_names(predicate, &rules).is_err());
        let ordered = "SELECT email FROM users ORDER BY email";
        assert!(masked_names(ordered, &rules).is_err());
        let unmasked = "SELECT count(*) FROM users WHERE id = 1";
        assert!(masked_names(unmasked, &rules).is_ok());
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
}
