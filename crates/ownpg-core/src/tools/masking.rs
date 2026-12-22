use std::path::Path;

use futures_util::future::BoxFuture;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use super::health::NoArgs;
use super::mask_guard::{self, Catalog, Found, Names};
use super::{AuditFacts, Call, Outcome, Route, ToolFailure, ToolOutput, route, write_private_json};
use crate::audit::{Decision, Transport};
use crate::config::Mode;
use crate::error::{Error, Result};
use crate::render::quote_literal;
use crate::shape::{Caps, Cell, ResultSet};
use crate::tool_specs;

const RULES_DESCRIPTION: &str = "Read the column masking rules the operator stored in masking.json in the data directory. Each rule names a column and a strategy: redact turns the value into three asterisks, email keeps the first character and hides the rest, and last4 keeps the final four characters of a value of five or more. The rules mask every column of that name in results. A masked column may only be a plain output column under its own name; anywhere else a statement that uses it is refused with statement.refused.";

const RULES_SET_DESCRIPTION: &str = "Replace the column masking rules in masking.json in the data directory with columns; an empty list clears them. Each rule names a column and a strategy, redact, email, or last4, and masks every column of that name in pg_run_query results, pg_sample, and RETURNING results from the write tools. A masked column may only be a plain output column under its own name; a condition, an expression, a join, a sort, a copy, or a definition that uses one is refused, and dumps refuse while rules exist. It needs dry_run: true first and then confirm: true, because it changes what every caller can read. The operator loads this tool with allow_masking_changes. The file is written with mode 0600.";

const RULES_FILE: &str = "masking.json";
const REDACTED: &str = "***";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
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
    write_private_json(path, &file, "masking rules")
}

const WITHHELD: &str = "the server's message is withheld, because the statement touches a table with a masked column and the message can hold its value";

#[derive(Debug, Default)]
pub(crate) struct Guard {
    rules: Vec<MaskRule>,
    can_reach_masked: bool,
}

impl Guard {
    pub(crate) fn mask(&self, rows: &mut ResultSet) {
        for rule in &self.rules {
            let Some(strategy) = Strategy::parse(&rule.strategy) else {
                continue;
            };
            for (index, column) in rows.columns.iter().enumerate() {
                if column.name != rule.column {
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

    pub(crate) fn shown(&self, error: Error) -> Error {
        match error {
            Error::SqlFailed { sqlstate, .. } if self.can_reach_masked => Error::SqlFailed {
                sqlstate,
                message: WITHHELD.to_owned(),
            },
            other => other,
        }
    }
}

const CATALOG_COLUMNS: &str = "SELECT pg_catalog.jsonb_build_object('relations', (\
     SELECT coalesce(pg_catalog.jsonb_agg(pg_catalog.jsonb_build_object(\
       'schema', CASE WHEN n.oid = pg_catalog.pg_my_temp_schema() THEN 'pg_temp' ELSE n.nspname::text END, \
       'name', c.relname::text, \
       'columns', (SELECT coalesce(pg_catalog.jsonb_agg(a.attname::text ORDER BY a.attnum), '[]'::jsonb) \
         FROM pg_catalog.pg_attribute a WHERE a.attrelid = c.oid AND a.attnum > 0 AND NOT a.attisdropped), \
       'definition', CASE WHEN c.relkind IN ('v', 'm') AND n.nspname NOT IN ('pg_catalog', 'information_schema') \
         THEN pg_catalog.pg_get_viewdef(c.oid) END)), '[]'::jsonb) \
     FROM pg_catalog.pg_class c JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace \
     WHERE c.relname::text = ANY(";
const CATALOG_ROUTINES: &str = ")), 'routines', (\
     SELECT coalesce(pg_catalog.jsonb_agg(pg_catalog.jsonb_build_object(\
       'schema', n.nspname::text, 'name', p.proname::text, 'language', l.lanname::text, \
       'arguments', pg_catalog.to_jsonb(p.proargnames), \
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
    trees: &[serde_json::Value],
) -> Result<Catalog> {
    let mut catalog = Catalog::new(&call.settings().schema.value, masked_columns);
    let mut names = Names::default();
    trees.iter().for_each(|tree| names.add_tree(tree));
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

fn refusal(masked_columns: &[String], reason: &str, mode: Mode) -> Error {
    Error::StatementRefused {
        file: None,
        rule: format!(
            "masking rules cover {}, and {reason}",
            masked_columns
                .iter()
                .map(|name| format!("`{name}`"))
                .collect::<Vec<String>>()
                .join(", ")
        ),
        mode: mode.to_string(),
    }
}

const UNREADABLE: &str =
    "the statement could not be read to check where a masked column stands in it";

pub(crate) async fn guard(call: &Call, sql: &str, handle: Option<&str>) -> Result<Guard> {
    guard_statements(call, &[sql], handle)
        .await
        .map_err(|(_, error)| error)
}

pub(super) async fn guard_file(call: &Call, file: &str, text: &str) -> Result<Guard> {
    let statements = pg_query::split_with_parser(text).unwrap_or_else(|_| vec![text]);
    guard_statements(call, &statements, None)
        .await
        .map_err(|(index, error)| super::migrations::in_file(error, file, index))
}

async fn guard_statements(
    call: &Call,
    statements: &[&str],
    handle: Option<&str>,
) -> std::result::Result<Guard, (usize, Error)> {
    let rules = read_rules(&call.settings().paths.data_dir).map_err(|error| (0, error))?;
    if rules.is_empty() {
        return Ok(Guard::default());
    }
    let masked_columns: Vec<String> = rules.iter().map(|rule| rule.column.clone()).collect();
    let mode = call.settings().mode.value;
    let trees = parsed(statements, &masked_columns, mode)?;
    let mut catalog = load_catalog(call, handle, masked_columns.clone(), &trees)
        .await
        .map_err(|error| (0, error))?;
    let can_reach_masked = check_all(&trees, &mut catalog, &masked_columns, mode)?;
    Ok(Guard {
        rules,
        can_reach_masked,
    })
}

fn parsed(
    statements: &[&str],
    masked_columns: &[String],
    mode: Mode,
) -> std::result::Result<Vec<serde_json::Value>, (usize, Error)> {
    statements
        .iter()
        .enumerate()
        .map(|(index, sql)| {
            mask_guard::parse(sql).ok_or_else(|| (index, refusal(masked_columns, UNREADABLE, mode)))
        })
        .collect()
}

fn check_all(
    trees: &[serde_json::Value],
    catalog: &mut Catalog,
    masked_columns: &[String],
    mode: Mode,
) -> std::result::Result<bool, (usize, Error)> {
    let mut can_reach_masked = false;
    for (index, tree) in trees.iter().enumerate() {
        can_reach_masked |= catalog
            .check(tree)
            .map_err(|reason| (index, refusal(masked_columns, &reason, mode)))?;
        if trees.len() > 1 {
            catalog.learn(tree);
        }
    }
    Ok(can_reach_masked)
}

pub(crate) fn refuse_when_rules_exist(call: &Call, tool: &str) -> Result<()> {
    let rules = read_rules(&call.settings().paths.data_dir)?;
    if rules.is_empty() {
        return Ok(());
    }
    let columns: Vec<&str> = rules.iter().map(|rule| rule.column.as_str()).collect();
    Err(Error::StatementRefused {
        file: None,
        rule: format!(
            "masking rules cover column(s) {} and {tool} writes rows to a file that cannot be masked; ask the operator to run it, or to clear the rules first",
            columns.join(", ")
        ),
        mode: call.settings().mode.value.to_string(),
    })
}

fn set_rules(data_dir: &Path, args: &MaskingSetArgs) -> Result<MaskingReport> {
    let path = data_dir.join(RULES_FILE);
    if let Some(rule) = args
        .columns
        .iter()
        .find(|rule| Strategy::parse(&rule.strategy).is_none())
    {
        return Err(invalid_strategy(rule));
    }
    let report = MaskingReport {
        file: path.display().to_string(),
        columns: args.columns.clone(),
        is_applied: !args.dry_run,
        dry_run: args.dry_run,
    };
    if args.dry_run {
        return Ok(report);
    }
    if !args.confirm {
        return Err(Error::ConfirmationRequired {
            operation: tool_specs::PG_MASKING_RULES_SET.name.to_owned(),
            reason: "replacing the column masking rules changes what every read returns".to_owned(),
            accepts_dry_run: true,
        });
    }
    crate::config::profile::create_private_directory(data_dir).map_err(|source| {
        Error::ConfigUnwritable {
            path: data_dir.to_path_buf(),
            source,
        }
    })?;
    write_rules(&path, &args.columns)?;
    Ok(report)
}

fn rules_answer(report: &MaskingReport, operation: &str, decision: Decision) -> Outcome {
    let masked_columns: Vec<&str> = report
        .columns
        .iter()
        .map(|rule| rule.column.as_str())
        .collect();
    let facts = AuditFacts {
        operation: Some(operation.to_owned()),
        statement: Some(crate::shape::cut_graphemes(
            &format!("masked columns: {}", masked_columns.join(", ")),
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
        let data_dir = &call.settings().paths.data_dir;
        let report = MaskingReport {
            file: shown_file(&call),
            columns: read_rules(data_dir)?,
            is_applied: false,
            dry_run: false,
        };
        rules_answer(&report, "get", Decision::Allowed)
    })
}

pub fn rules_set(call: Call, args: MaskingSetArgs) -> BoxFuture<'static, Outcome> {
    Box::pin(async move {
        let mut report = set_rules(&call.settings().paths.data_dir, &args)?;
        report.file = shown_file(&call);
        let decision = if report.dry_run {
            Decision::DryRun
        } else {
            Decision::ConfirmedArgument
        };
        rules_answer(&report, "set", decision)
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
        route::<MaskingSetArgs, MaskingReport, _>(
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

    fn mask_result(rows: &mut ResultSet, rules: &[MaskRule]) {
        let guard = Guard {
            rules: rules.to_vec(),
            can_reach_masked: true,
        };
        guard.mask(rows);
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
        };
        let shown = guard(true).shown(failed()).to_string();
        assert!(!shown.contains("alice"), "{shown}");
        assert!(shown.contains("22P02"), "{shown}");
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
    fn setting_rules_needs_a_dry_run_and_a_confirmation() {
        let directory = tempfile::tempdir().unwrap();
        let refused = set_rules(
            directory.path(),
            &MaskingSetArgs {
                columns: vec![rule("email")],
                dry_run: false,
                confirm: false,
            },
        )
        .unwrap_err();
        assert_eq!(refused.id(), crate::error::ErrorId::ConfirmationRequired);
        assert!(refused.to_string().contains("pg_masking_rules"));
        assert!(!directory.path().join(RULES_FILE).exists());
        let dry = set_rules(
            directory.path(),
            &MaskingSetArgs {
                columns: vec![rule("email")],
                dry_run: true,
                confirm: false,
            },
        )
        .unwrap();
        assert!(dry.dry_run);
        assert!(!dry.is_applied);
        assert_eq!(dry.columns, vec![rule("email")]);
        assert!(!directory.path().join(RULES_FILE).exists());
        let applied = set_rules(
            directory.path(),
            &MaskingSetArgs {
                columns: vec![rule("email")],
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
        let refused = set_rules(
            directory.path(),
            &MaskingSetArgs {
                columns: Vec::new(),
                dry_run: false,
                confirm: false,
            },
        )
        .unwrap_err();
        assert_eq!(refused.id(), crate::error::ErrorId::ConfirmationRequired);
        assert_eq!(read_rules(directory.path()).unwrap(), vec![rule("email")]);
        let applied = set_rules(
            directory.path(),
            &MaskingSetArgs {
                columns: Vec::new(),
                dry_run: false,
                confirm: true,
            },
        )
        .unwrap();
        assert!(applied.is_applied);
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
}
