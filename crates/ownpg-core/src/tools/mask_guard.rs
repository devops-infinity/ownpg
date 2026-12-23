use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet};

use pg_query::protobuf::{AExprKind, KeywordKind, SetOperation, SubLinkType, Token};
use serde::Deserialize;
use serde_json::Value;

use crate::classify::{GivenText, given_texts};

const SYSTEM_COLUMNS: [&str; 6] = ["ctid", "xmin", "xmax", "cmin", "cmax", "tableoid"];
const JSON_ROW_FUNCTIONS: [&str; 10] = [
    "to_json",
    "to_jsonb",
    "row_to_json",
    "json_agg",
    "jsonb_agg",
    "json_agg_strict",
    "jsonb_agg_strict",
    "json_strip_nulls",
    "jsonb_strip_nulls",
    "jsonb_pretty",
];
const TEXT_TYPES: [&str; 4] = ["text", "varchar", "bpchar", "citext"];
const JSON_TYPES: [&str; 2] = ["json", "jsonb"];
const MAX_PASSES: usize = 16;

const STATEMENT_TEXT: &str = "the text of a statement";
const SAMPLE_VALUES: &str = "values that PostgreSQL sampled from a column";
const STORED_PAGE: &str = "a stored page of a table";
const SLOT_CHANGES: &str =
    "the row changes of a replication slot can hold a masked column of any table";

fn children(node: &Value) -> Box<dyn Iterator<Item = &Value> + '_> {
    match node {
        Value::Object(object) => Box::new(object.values()),
        Value::Array(items) => Box::new(items.iter()),
        _ => Box::new(std::iter::empty()),
    }
}

fn text<'a>(node: &'a Value, path: &str) -> Option<&'a str> {
    node.pointer(path)
        .and_then(Value::as_str)
        .filter(|text| !text.is_empty())
}

fn items<'a>(node: &'a Value, path: &str) -> &'a [Value] {
    node.pointer(path)
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or_default()
}

fn object<'a>(node: &'a Value, path: &str) -> Option<&'a Value> {
    node.pointer(path).filter(|child| child.is_object())
}

fn is_set(node: &Value, path: &str) -> bool {
    node.pointer(path).and_then(Value::as_bool) == Some(true)
}

fn is_kind(node: &Value, path: &str, kind: i32) -> bool {
    node.pointer(path).and_then(Value::as_i64) == Some(i64::from(kind))
}

fn strings<'a>(node: &'a Value, path: &str) -> Vec<&'a str> {
    items(node, path)
        .iter()
        .filter_map(|item| text(item, "/node/String/sval"))
        .collect()
}

fn tagged(node: &Value) -> Option<(&str, &Value)> {
    let (kind, body) = object(node, "/node")?.as_object()?.iter().next()?;
    Some((kind.as_str(), body))
}

fn is_star(column: &Value) -> bool {
    items(column, "/fields")
        .last()
        .is_some_and(|field| object(field, "/node/AStar").is_some())
}

pub(super) fn parse(sql: &str) -> Option<Value> {
    let parsed = crate::newer_syntax::parse(sql).ok()?;
    serde_json::to_value(&parsed.result.protobuf).ok()
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub(super) enum Origin {
    #[default]
    Clean,
    Column(String),
    Computed(String),
    Row(BTreeMap<String, Origin>),
    Statement,
    Unknown(String),
}

impl Origin {
    pub(super) const fn is_clean(&self) -> bool {
        matches!(self, Self::Clean)
    }

    fn unknown(reason: &str) -> Self {
        Self::Unknown(reason.to_owned())
    }

    fn row(fields: BTreeMap<String, Self>) -> Self {
        if fields.values().all(Self::is_clean) {
            Self::Clean
        } else {
            Self::Row(fields)
        }
    }

    pub(super) fn description(&self) -> Option<String> {
        match self {
            Self::Clean => None,
            Self::Column(name) => Some(format!("the masked column `{name}`")),
            Self::Computed(source) => Some(source.clone()),
            Self::Row(fields) => fields.values().find_map(Self::description),
            Self::Statement => Some(STATEMENT_TEXT.to_owned()),
            Self::Unknown(reason) => Some(reason.clone()),
        }
    }

    fn derived(self) -> Self {
        let unknown = match &self {
            Self::Row(fields) => fields
                .values()
                .find(|field| matches!(field, Self::Unknown(_)))
                .cloned(),
            Self::Unknown(_) => return self,
            _ => None,
        };
        unknown.unwrap_or_else(|| self.description().map_or(Self::Clean, Self::Computed))
    }

    pub(super) fn either(self, other: Self) -> Self {
        match (self, other) {
            (Self::Clean, origin) | (origin, Self::Clean) => origin,
            (left, right) if left == right => left,
            (Self::Unknown(reason), _) | (_, Self::Unknown(reason)) => Self::Unknown(reason),
            (Self::Row(mut fields), Self::Row(others)) => {
                for (name, origin) in others {
                    let held = fields.remove(&name).unwrap_or_default();
                    fields.insert(name, held.either(origin));
                }
                Self::Row(fields)
            }
            (left, _) => left.derived(),
        }
    }
}

fn mixed(origins: impl IntoIterator<Item = Origin>) -> Origin {
    origins
        .into_iter()
        .fold(Origin::Clean, |all, origin| all.either(origin.derived()))
}

fn known_columns(name: &str) -> Option<Vec<(String, Origin)>> {
    let (columns, origin): (&[&str], Origin) = match name {
        "pg_stat_activity" | "pg_stat_get_activity" | "pg_stat_statements" => {
            (&["query"], Origin::Statement)
        }
        "pg_prepared_statements" | "pg_prepared_statement" | "pg_cursors" | "pg_cursor" => {
            (&["statement"], Origin::Statement)
        }
        "pg_stat_monitor" => (
            &["query", "top_query", "query_plan", "comments", "message"],
            Origin::Computed(STATEMENT_TEXT.to_owned()),
        ),
        "pg_store_plans" => (&["plan"], Origin::Computed(STATEMENT_TEXT.to_owned())),
        name if name.starts_with("pg_qualstats") => (
            &["constvalue", "constvalues", "query", "example"],
            Origin::Computed(STATEMENT_TEXT.to_owned()),
        ),
        "pg_stats" | "pg_stats_ext" | "pg_stats_ext_exprs" => (
            &[
                "most_common_vals",
                "histogram_bounds",
                "most_common_elems",
                "range_bounds_histogram",
            ],
            Origin::Computed(SAMPLE_VALUES.to_owned()),
        ),
        "pg_statistic" => (
            &[
                "stavalues1",
                "stavalues2",
                "stavalues3",
                "stavalues4",
                "stavalues5",
            ],
            Origin::Computed(SAMPLE_VALUES.to_owned()),
        ),
        "pg_statistic_ext_data" => (
            &["stxdmcv", "stxdexpr"],
            Origin::Computed(SAMPLE_VALUES.to_owned()),
        ),
        "heap_page_items" => (&["t_data"], Origin::Computed(STORED_PAGE.to_owned())),
        "heap_page_item_attrs" => (&["t_attrs"], Origin::Computed(STORED_PAGE.to_owned())),
        "bt_page_items" => (&["data"], Origin::Computed(STORED_PAGE.to_owned())),
        "pg_get_wal_block_info" => (
            &["block_data", "block_fpi_data"],
            Origin::Computed(STORED_PAGE.to_owned()),
        ),
        "pg_logical_slot_get_changes"
        | "pg_logical_slot_get_binary_changes"
        | "pg_logical_slot_peek_changes"
        | "pg_logical_slot_peek_binary_changes" => (&["data"], Origin::unknown(SLOT_CHANGES)),
        _ => return None,
    };
    Some(
        columns
            .iter()
            .map(|column| ((*column).to_owned(), origin.clone()))
            .collect(),
    )
}

fn known_value(name: &str) -> Option<Origin> {
    match name {
        "pg_stat_get_backend_activity" => Some(Origin::Statement),
        "get_raw_page" => Some(Origin::Computed(STORED_PAGE.to_owned())),
        name if name.starts_with("dblink") => Some(Origin::Unknown(format!(
            "`{name}` answers with rows of another connection, which this server cannot trace"
        ))),
        _ => None,
    }
}

fn is_special(name: &str) -> bool {
    known_columns(name).is_some()
        || known_value(name).is_some()
        || name == "ts_rewrite"
        || given_texts(name, &[]).is_some()
}

fn given_by(call: &Value) -> Vec<GivenText> {
    strings(call, "/funcname")
        .last()
        .and_then(|name| given_texts(name, items(call, "/args")))
        .unwrap_or_default()
}

#[derive(Debug, Default, Clone)]
pub(super) struct Names {
    pub relations: BTreeSet<String>,
    pub routines: BTreeSet<String>,
}

impl Names {
    pub(super) fn add_tree(&mut self, node: &Value) {
        if let (Some(name), Some(_)) = (text(node, "/relname"), node.get("schemaname")) {
            self.relations.insert(name.to_owned());
        }
        for (key, child) in node.as_object().into_iter().flatten() {
            self.routines.extend(
                called_names(key, child)
                    .into_iter()
                    .chain(dotted_names(key, child))
                    .filter_map(|names| names.last().map(|name| (*name).to_owned())),
            );
            if key == "FuncCall" {
                for given in given_by(child) {
                    if let GivenText::Statement(tree) = given {
                        self.add_tree(&tree);
                    }
                }
            }
        }
        for child in children(node) {
            self.add_tree(child);
        }
    }

    fn add_body(&mut self, body: &Body) {
        match body {
            Body::Sql(tree) => self.add_tree(tree),
            Body::Words(words) => {
                self.relations.extend(words.iter().cloned());
                self.routines.extend(words.iter().cloned());
            }
            Body::Native | Body::Unreadable(_) => {}
        }
    }
}

fn called_names<'a>(key: &str, child: &'a Value) -> Option<Vec<&'a str>> {
    let names = match key {
        "FuncCall" | "funccall" => strings(child, "/funcname"),
        _ => return None,
    };
    (!names.is_empty()).then_some(names)
}

fn dotted_names<'a>(key: &str, child: &'a Value) -> Vec<Vec<&'a str>> {
    match key {
        "ColumnRef" if items(child, "/fields").len() > 1 => strings(child, "/fields")
            .last()
            .map(|name| vec![vec![*name]])
            .unwrap_or_default(),
        "AIndirection" => strings(child, "/indirection")
            .into_iter()
            .map(|name| vec![name])
            .collect(),
        _ => Vec::new(),
    }
}

#[derive(Debug, Clone)]
enum Body {
    Sql(Value),
    Words(Vec<String>),
    Native,
    Unreadable(&'static str),
}

const NOT_READ: &str = "its body could not be read";
const OTHER_LANGUAGE: &str = "its language is not sql or plpgsql, so its body cannot be read";
const OTHER_PATH: &str = "it sets a search_path outside the served schema";

fn routine_body(language: &str, source: &str) -> Body {
    match language.to_ascii_lowercase().as_str() {
        "c" | "internal" => Body::Native,
        "sql" => parse(source)
            .or_else(|| {
                parse(&format!(
                    "CREATE FUNCTION f() RETURNS int LANGUAGE sql {source}"
                ))
                .and_then(|tree| {
                    object(&tree, "/stmts/0/stmt/node/CreateFunctionStmt/sql_body").cloned()
                })
            })
            .map_or(Body::Unreadable(NOT_READ), Body::Sql),
        "plpgsql" => procedural_words(source).map_or_else(Body::Unreadable, Body::Words),
        _ => Body::Unreadable(OTHER_LANGUAGE),
    }
}

fn procedural_words(source: &str) -> Result<Vec<String>, &'static str> {
    let scanned = pg_query::scan(source).map_err(|_| NOT_READ)?;
    let mut words = Vec::new();
    for token in &scanned.tokens {
        let kind = token.token();
        if kind == Token::Uident {
            return Err("it names an object by escape codes");
        }
        if kind != Token::Ident && token.keyword_kind() == KeywordKind::NoKeyword {
            continue;
        }
        let word = token_text(source, token.start, token.end).ok_or(NOT_READ)?;
        let word = match word
            .strip_prefix('"')
            .and_then(|word| word.strip_suffix('"'))
        {
            Some(quoted) => quoted.replace("\"\"", "\""),
            None => word.to_lowercase(),
        };
        if word == "execute" {
            return Err("it runs SQL that it builds as text");
        }
        words.push(word);
    }
    Ok(words)
}

fn token_text(source: &str, start: i32, end: i32) -> Option<&str> {
    source.get(usize::try_from(start).ok()?..usize::try_from(end).ok()?)
}

fn body_statements<'a>(tree: &'a Value, statements: &mut Vec<(&'a str, &'a Value)>) {
    for statement in items(tree, "/stmts") {
        statements.extend(object(statement, "/stmt").and_then(tagged));
    }
    match tagged(tree) {
        Some(("List", list)) => {
            for child in items(list, "/items") {
                body_statements(child, statements);
            }
        }
        Some(statement) => statements.push(statement),
        None => {}
    }
}

#[derive(Debug, Clone, Deserialize)]
pub(super) struct Relation {
    pub schema: String,
    pub name: String,
    pub columns: Vec<String>,
    #[serde(default)]
    definition: Option<String>,
    #[serde(default)]
    remote: Option<Vec<Option<String>>>,
    #[serde(skip)]
    tree: Option<Value>,
    #[serde(skip)]
    origins: Vec<Origin>,
}

#[derive(Debug, Clone, Deserialize)]
pub(super) struct Routine {
    pub schema: String,
    pub name: String,
    #[serde(default)]
    arguments: Option<Vec<String>>,
    #[serde(default)]
    outputs: Option<Vec<String>>,
    #[serde(default)]
    search_path: Option<String>,
    language: String,
    source: String,
    #[serde(skip, default = "unread_body")]
    body: Body,
    #[serde(skip)]
    answer: Columns,
}

const fn unread_body() -> Body {
    Body::Unreadable(NOT_READ)
}

#[derive(Debug, Default, Deserialize)]
pub(super) struct Found {
    pub relations: Vec<Relation>,
    pub routines: Vec<Routine>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(super) struct Columns {
    named: Vec<(String, Origin)>,
    rest: Option<Origin>,
}

impl Columns {
    const fn open(origin: Origin) -> Self {
        Self {
            named: Vec::new(),
            rest: Some(origin),
        }
    }

    fn clean(names: impl IntoIterator<Item = String>) -> Self {
        Self {
            named: names
                .into_iter()
                .map(|name| (name, Origin::Clean))
                .collect(),
            rest: None,
        }
    }

    fn find(&self, name: &str) -> Option<Origin> {
        self.named
            .iter()
            .filter(|(column, _)| column == name)
            .map(|(_, origin)| origin.clone())
            .reduce(Origin::either)
    }

    pub(super) fn lookup(&self, name: &str) -> Origin {
        self.find(name)
            .or_else(|| self.rest.clone())
            .unwrap_or_default()
    }

    fn all(&self) -> Origin {
        mixed(
            self.named
                .iter()
                .map(|(_, origin)| origin.clone())
                .chain(self.rest.clone()),
        )
    }

    fn as_row(&self) -> Origin {
        if self.rest.as_ref().is_some_and(|rest| !rest.is_clean()) {
            return if self.named.is_empty() {
                self.rest.clone().unwrap_or_default()
            } else {
                self.all()
            };
        }
        let mut fields: BTreeMap<String, Origin> = BTreeMap::new();
        for (name, origin) in &self.named {
            let held = fields.remove(name).unwrap_or_default();
            fields.insert(name.clone(), held.either(origin.clone()));
        }
        Origin::row(fields)
    }

    fn as_value(&self) -> Origin {
        match (self.named.as_slice(), &self.rest) {
            ([], Some(rest)) => rest.clone(),
            ([(_, origin)], None) => origin.clone(),
            _ => self.as_row(),
        }
    }

    fn append(&mut self, other: Self) {
        self.named.extend(other.named);
        self.rest = match (self.rest.take(), other.rest) {
            (Some(left), Some(right)) => Some(left.either(right)),
            (left, right) => left.or(right),
        };
    }

    fn renamed(mut self, names: &[&str]) -> Self {
        if names.is_empty() {
            return self;
        }
        if self.rest.is_some() {
            let origin = if self.named.is_empty() {
                self.rest.clone().unwrap_or_default()
            } else {
                self.all()
            };
            self.named = names
                .iter()
                .map(|name| ((*name).to_owned(), origin.clone()))
                .collect();
            return self;
        }
        for ((name, _), wanted) in self.named.iter_mut().zip(names) {
            (*wanted).clone_into(name);
        }
        self
    }

    fn mark(&mut self, name: &str, origin: Origin) {
        if self.find(name).is_none() {
            self.named.push((name.to_owned(), Origin::Clean));
        }
        for (_, held) in self.named.iter_mut().filter(|(column, _)| column == name) {
            *held = std::mem::take(held).either(origin.clone());
        }
    }

    fn mixed_with(mut self, origin: &Origin) -> Self {
        if origin.is_clean() {
            return self;
        }
        for (_, held) in &mut self.named {
            *held = mixed([std::mem::take(held), origin.clone()]);
        }
        self.rest = self.rest.map(|rest| mixed([rest, origin.clone()]));
        self
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum Output {
    One(String, Origin),
    Many(Columns),
}

fn as_outputs(columns: Columns) -> Vec<Output> {
    if columns.rest.is_some() {
        return vec![Output::Many(columns)];
    }
    columns
        .named
        .into_iter()
        .map(|(name, origin)| Output::One(name, origin))
        .collect()
}

fn as_columns(outputs: Vec<Output>) -> Columns {
    let mut columns = Columns::default();
    for output in outputs {
        match output {
            Output::One(name, origin) => columns.named.push((name, origin)),
            Output::Many(many) => columns.append(many),
        }
    }
    columns
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Copied {
    pub source: String,
    pub table: String,
    pub column: String,
}

#[derive(Debug, Default)]
pub(super) struct Reading {
    pub outputs: Vec<Output>,
    pub can_reach_masked: bool,
    pub copies: Vec<Copied>,
}

#[derive(Debug)]
pub(super) struct Catalog {
    served: String,
    masked_columns: Vec<String>,
    relations: Vec<Relation>,
    routines: Vec<Routine>,
}

#[derive(Debug, Clone)]
struct Range {
    schema: Option<String>,
    alias: Option<String>,
    columns: Columns,
}

impl Range {
    fn named(alias: &str, columns: Columns) -> Self {
        Self {
            schema: None,
            alias: Some(alias.to_owned()),
            columns,
        }
    }
}

#[derive(Debug, Default)]
struct Scope<'a> {
    parent: Option<&'a Scope<'a>>,
    ranges: Vec<Range>,
    star: Vec<Output>,
    ctes: Vec<(String, Columns)>,
}

impl<'a> Scope<'a> {
    fn inside(parent: &'a Scope<'a>) -> Self {
        Self {
            parent: Some(parent),
            ..Self::default()
        }
    }

    fn beside(&self, ranges: Vec<Range>) -> Self {
        Self {
            parent: self.parent,
            ranges,
            star: Vec::new(),
            ctes: self.ctes.clone(),
        }
    }

    fn add(&mut self, (ranges, star): (Vec<Range>, Columns)) {
        self.ranges.extend(ranges);
        self.star.extend(as_outputs(star));
    }

    fn levels(&self) -> impl Iterator<Item = &Scope<'a>> {
        std::iter::successors(Some(self), |scope| scope.parent)
    }

    fn cte(&self, name: &str) -> Option<&Columns> {
        self.levels()
            .find_map(|scope| scope.ctes.iter().rev().find(|(cte, _)| cte == name))
            .map(|(_, columns)| columns)
    }

    fn set_cte(&mut self, name: &str, columns: Columns) -> bool {
        match self.ctes.iter_mut().find(|(cte, _)| cte == name) {
            Some((_, held)) => {
                let has_changed = *held != columns;
                *held = columns;
                has_changed
            }
            None => {
                self.ctes.push((name.to_owned(), columns));
                true
            }
        }
    }

    fn range(&self, schema: Option<&str>, alias: &str) -> Option<&Range> {
        self.levels().flat_map(|scope| &scope.ranges).find(|range| {
            range.alias.as_deref() == Some(alias)
                && (schema.is_none() || range.schema.is_none() || range.schema.as_deref() == schema)
        })
    }
}

struct Reader<'a> {
    catalog: &'a Catalog,
    copies: RefCell<Vec<Copied>>,
}

impl Catalog {
    pub(super) fn new(served: &str, masked_columns: Vec<String>) -> Self {
        Self {
            served: served.to_owned(),
            masked_columns,
            relations: Vec::new(),
            routines: Vec::new(),
        }
    }

    pub(super) fn add(&mut self, found: Found, names: &mut Names) {
        for mut relation in found.relations {
            relation.origins = vec![Origin::Clean; relation.columns.len()];
            for (origin, remote) in relation
                .origins
                .iter_mut()
                .zip(relation.remote.take().unwrap_or_default())
            {
                *origin = remote.map_or(Origin::Clean, |name| self.by_rule(&name));
            }
            if let Some(definition) = relation.definition.take() {
                relation.tree = parse(&definition);
                match &relation.tree {
                    Some(tree) => names.add_tree(tree),
                    None => relation.origins.fill(Origin::Unknown(format!(
                        "the definition of the view `{}` could not be read",
                        relation.name
                    ))),
                }
            }
            self.relations.push(relation);
        }
        for mut routine in found.routines {
            routine.body = if self.is_other_path(routine.search_path.as_deref())
                && !matches!(routine.language.as_str(), "c" | "internal")
            {
                Body::Unreadable(OTHER_PATH)
            } else {
                routine_body(&routine.language, &routine.source)
            };
            routine.answer = routine.columns(Origin::Clean);
            names.add_body(&routine.body);
            self.routines.push(routine);
        }
    }

    fn is_other_path(&self, search_path: Option<&str>) -> bool {
        search_path
            .into_iter()
            .flat_map(|path| path.split(','))
            .map(|schema| schema.trim().trim_matches('"'))
            .any(|schema| !["", "pg_catalog", "pg_temp"].contains(&schema) && schema != self.served)
    }

    pub(super) fn settle(&mut self) {
        for pass in 0..MAX_PASSES {
            let views: Vec<(usize, Vec<Origin>)> = self
                .relations
                .iter()
                .enumerate()
                .filter_map(|(index, relation)| {
                    Some((index, self.view(relation, relation.tree.as_ref()?)))
                })
                .collect();
            let answers: Vec<Columns> = self
                .routines
                .iter()
                .map(|routine| self.answer(routine))
                .collect();
            let is_last = pass.saturating_add(1) == MAX_PASSES;
            let mut has_changed = false;
            for (index, origins) in views {
                let Some(relation) = self.relations.get_mut(index) else {
                    continue;
                };
                for (held, origin) in relation.origins.iter_mut().zip(origins) {
                    let settled = held.clone().either(origin);
                    if settled != *held {
                        has_changed = true;
                        *held = if is_last {
                            Origin::unknown("a view depends on itself in a way that never settles")
                        } else {
                            settled
                        };
                    }
                }
            }
            for (routine, answer) in self.routines.iter_mut().zip(answers) {
                if routine.answer != answer {
                    has_changed = true;
                    routine.answer = if is_last {
                        routine.columns(Origin::unknown("a routine calls itself"))
                    } else {
                        answer
                    };
                }
            }
            if !has_changed {
                return;
            }
        }
    }

    pub(super) fn is_masked(&self, name: &str) -> bool {
        self.masked_columns.iter().any(|masked| masked == name)
    }

    fn by_rule(&self, name: &str) -> Origin {
        if self.is_masked(name) {
            Origin::Column(name.to_owned())
        } else {
            Origin::Clean
        }
    }

    fn relation(&self, node: &Value) -> Option<&Relation> {
        let schema = text(node, "/schemaname");
        let name = text(node, "/relname")?;
        let within = |schema: &str| {
            self.relations
                .iter()
                .find(|relation| relation.name == name && relation.schema == schema)
        };
        match schema {
            Some(schema) => within(schema),
            None => ["pg_temp", "pg_catalog", self.served.as_str()]
                .into_iter()
                .find_map(within),
        }
    }

    fn relation_columns(&self, node: &Value) -> Columns {
        let name = text(node, "/relname").unwrap_or_default();
        let known = known_columns(name).unwrap_or_default();
        let Some(relation) = self.relation(node) else {
            return Columns {
                rest: Some(if known.is_empty() {
                    Origin::Unknown(format!("the table `{name}` was not found in the catalog"))
                } else {
                    Origin::Clean
                }),
                named: known,
            };
        };
        let mut columns = Columns {
            named: relation
                .columns
                .iter()
                .zip(&relation.origins)
                .map(|(name, origin)| (name.clone(), origin.clone().either(self.by_rule(name))))
                .collect(),
            rest: None,
        };
        for (name, origin) in known {
            if columns.find(&name).is_some() {
                columns.mark(&name, origin);
            }
        }
        columns
    }

    fn routines<'a>(&'a self, names: &'a [&str]) -> impl Iterator<Item = &'a Routine> {
        let (name, schema) = match names {
            [name] => (Some(*name), None),
            [.., schema, name] => (Some(*name), Some(*schema)),
            [] => (None, None),
        };
        self.routines.iter().filter(move |routine| {
            Some(routine.name.as_str()) == name
                && routine.schema == schema.unwrap_or(self.served.as_str())
        })
    }

    fn view(&self, relation: &Relation, tree: &Value) -> Vec<Origin> {
        let columns = as_columns(self.outputs(tree));
        if columns.rest.is_none() && columns.named.len() == relation.columns.len() {
            return columns
                .named
                .into_iter()
                .map(|(_, origin)| origin)
                .collect();
        }
        relation
            .columns
            .iter()
            .map(|name| columns.lookup(name).either(columns.all()))
            .collect()
    }

    fn outputs(&self, tree: &Value) -> Vec<Output> {
        let reader = Reader {
            catalog: self,
            copies: RefCell::default(),
        };
        let mut statements = Vec::new();
        body_statements(tree, &mut statements);
        statements.last().map_or_else(Vec::new, |(kind, body)| {
            reader.statement(kind, body, &Scope::default())
        })
    }

    fn answer(&self, routine: &Routine) -> Columns {
        let unknown = |reason: &str| {
            routine.columns(Origin::Unknown(format!(
                "the routine `{}` could return a masked column: {reason}",
                routine.name
            )))
        };
        match &routine.body {
            Body::Native => routine.columns(Origin::Clean),
            Body::Unreadable(reason) => unknown(reason),
            Body::Sql(tree) => {
                let reader = Reader {
                    catalog: self,
                    copies: RefCell::default(),
                };
                let mut scope = Scope::default();
                scope.ranges.push(Range::named(
                    &routine.name,
                    Columns::clean(routine.arguments.clone().unwrap_or_default()),
                ));
                let mut statements = Vec::new();
                body_statements(tree, &mut statements);
                let Some((kind, body)) = statements.last() else {
                    return routine.columns(Origin::Clean);
                };
                let columns = as_columns(reader.statement(kind, body, &scope));
                let names = routine.outputs.clone().unwrap_or_default();
                if columns.rest.is_none() && names.len() == columns.named.len() {
                    let named = names
                        .into_iter()
                        .zip(columns.named)
                        .map(|(name, (_, origin))| (name, origin));
                    return Columns {
                        named: named.collect(),
                        rest: None,
                    };
                }
                routine.columns(columns.as_value())
            }
            Body::Words(words) => words
                .iter()
                .find(|word| self.word_reaches_masked(word))
                .map_or_else(
                    || routine.columns(Origin::Clean),
                    |word| unknown(&format!("its body uses `{word}`")),
                ),
        }
    }

    fn word_reaches_masked(&self, word: &str) -> bool {
        is_special(word)
            || self
                .relations
                .iter()
                .any(|relation| relation.name == word && self.holds_masked(relation))
            || self
                .routines
                .iter()
                .any(|routine| routine.name == word && !routine.answer.all().is_clean())
    }

    fn holds_masked(&self, relation: &Relation) -> bool {
        known_columns(&relation.name).is_some()
            || relation.origins.iter().any(|origin| !origin.is_clean())
            || relation.columns.iter().any(|column| self.is_masked(column))
    }

    fn can_reach_masked(&self, node: &Value, ctes: &BTreeSet<&str>) -> bool {
        if let (Some(name), Some(_)) = (text(node, "/relname"), node.get("schemaname")) {
            let does_reach = match self.relation(node) {
                Some(relation) => self.holds_masked(relation),
                None => text(node, "/schemaname").is_some() || !ctes.contains(name),
            };
            if does_reach {
                return true;
            }
        }
        node.as_object()
            .into_iter()
            .flatten()
            .any(|(key, child)| self.can_reach_masked_in_field(key, child, ctes))
            || node
                .as_array()
                .into_iter()
                .flatten()
                .any(|child| self.can_reach_masked(child, ctes))
    }

    fn can_reach_masked_in_field(&self, key: &str, child: &Value, ctes: &BTreeSet<&str>) -> bool {
        let does_call = called_names(key, child)
            .into_iter()
            .chain(dotted_names(key, child))
            .any(|names| {
                names.last().is_some_and(|name| {
                    known_columns(name).is_some() || known_value(name).is_some()
                }) || self
                    .routines(&names)
                    .any(|routine| !routine.answer.all().is_clean())
            });
        let is_given = key == "FuncCall"
            && given_by(child).iter().any(|given| match given {
                GivenText::Statement(tree) => {
                    let mut inner = BTreeSet::new();
                    cte_names(tree, &mut inner);
                    self.can_reach_masked(tree, &inner)
                }
                GivenText::Schema(_) | GivenText::Hidden => true,
            });
        if does_call || is_given {
            return true;
        }
        let created = match key {
            "LockingClause" => return false,
            "CreateStmt" => "relation",
            "ViewStmt" => "view",
            "into" | "into_clause" => "rel",
            "CreateSeqStmt" => "sequence",
            "CompositeTypeStmt" => "typevar",
            _ => return self.can_reach_masked(child, ctes),
        };
        child
            .as_object()
            .into_iter()
            .flatten()
            .filter(|(field, _)| field.as_str() != created)
            .any(|(field, part)| self.can_reach_masked_in_field(field, part, ctes))
    }

    pub(super) fn read(&self, tree: &Value) -> Reading {
        let reader = Reader {
            catalog: self,
            copies: RefCell::default(),
        };
        let mut ctes = BTreeSet::new();
        cte_names(tree, &mut ctes);
        let outputs = object(tree, "/stmts/0/stmt")
            .and_then(tagged)
            .map_or_else(Vec::new, |(kind, body)| {
                reader.statement(kind, body, &Scope::default())
            });
        Reading {
            outputs,
            can_reach_masked: self.can_reach_masked(tree, &ctes),
            copies: reader.copies.into_inner(),
        }
    }

    pub(super) fn learn(&mut self, tree: &Value) {
        let Some((kind, body)) = object(tree, "/stmts/0/stmt").and_then(tagged) else {
            return;
        };
        match kind {
            "CreateStmt" => {
                if let Some(columns) = self.new_table(body) {
                    self.learn_relation(object(body, "/relation"), columns, false);
                }
            }
            "AlterTableStmt" => {
                let added = own_columns(body);
                let place = object(body, "/relation").and_then(|node| {
                    let relation = self.relation(node)?;
                    Some((relation.schema.clone(), relation.name.clone()))
                });
                let known = self.relations.iter_mut().find(|held| {
                    place
                        .as_ref()
                        .is_some_and(|(schema, name)| &held.schema == schema && &held.name == name)
                });
                if let Some(relation) = known {
                    relation
                        .origins
                        .extend(std::iter::repeat_n(Origin::Clean, added.len()));
                    relation.columns.extend(added);
                }
            }
            "ViewStmt" => {
                let reader = Reader {
                    catalog: self,
                    copies: RefCell::default(),
                };
                let query = body.get("query").and_then(tagged);
                let columns = query.map_or_else(Columns::default, |(kind, query)| {
                    as_columns(reader.statement(kind, query, &Scope::default()))
                });
                if columns.rest.is_none() {
                    let columns = columns.renamed(&strings(body, "/aliases"));
                    self.learn_relation(object(body, "/view"), columns.named, true);
                }
            }
            _ => {}
        }
        self.settle();
    }

    fn new_table(&self, body: &Value) -> Option<Vec<(String, Origin)>> {
        if object(body, "/of_typename").is_some() {
            return None;
        }
        let parents = items(body, "/inh_relations")
            .iter()
            .filter_map(|parent| object(parent, "/node/RangeVar"));
        let copied = items(body, "/table_elts")
            .iter()
            .filter_map(|element| object(element, "/node/TableLikeClause/relation"));
        let mut columns = Vec::new();
        for parent in parents.chain(copied) {
            let relation = self.relation(parent)?;
            columns.extend(
                relation
                    .columns
                    .iter()
                    .cloned()
                    .zip(relation.origins.iter().cloned()),
            );
        }
        let own = own_columns(body).into_iter();
        columns.extend(own.map(|name| (name, Origin::Clean)));
        Some(columns)
    }

    fn learn_relation(
        &mut self,
        target: Option<&Value>,
        columns: Vec<(String, Origin)>,
        does_replace: bool,
    ) {
        let Some(name) = target.and_then(|node| text(node, "/relname")) else {
            return;
        };
        let schema = target
            .and_then(|node| text(node, "/schemaname"))
            .unwrap_or(&self.served)
            .to_owned();
        let is_held = |held: &Relation| held.schema == schema && held.name == name;
        if does_replace {
            self.relations.retain(|held| !is_held(held));
        } else if self.relations.iter().any(is_held) {
            return;
        }
        let (columns, origins) = columns.into_iter().unzip();
        self.relations.push(Relation {
            schema,
            name: name.to_owned(),
            columns,
            definition: None,
            remote: None,
            tree: None,
            origins,
        });
    }
}

impl Routine {
    fn columns(&self, origin: Origin) -> Columns {
        match &self.outputs {
            Some(names) if !names.is_empty() => Columns {
                named: names
                    .iter()
                    .map(|name| (name.clone(), origin.clone()))
                    .collect(),
                rest: None,
            },
            _ => Columns::open(origin),
        }
    }
}

fn cte_names<'a>(node: &'a Value, names: &mut BTreeSet<&'a str>) {
    names.extend(text(node, "/ctename"));
    for child in children(node) {
        cte_names(child, names);
    }
}

fn own_columns(body: &Value) -> Vec<String> {
    let created = items(body, "/table_elts")
        .iter()
        .filter_map(|element| text(element, "/node/ColumnDef/colname"));
    let added = items(body, "/cmds").iter().filter_map(|command| {
        let command = object(command, "/node/AlterTableCmd")?;
        text(command, "/def/node/ColumnDef/colname")
    });
    created.chain(added).map(str::to_owned).collect()
}

fn output_name(value: &Value) -> Option<String> {
    let (kind, body) = tagged(value)?;
    let last = |path: &str| strings(body, path).last().map(|name| (*name).to_owned());
    let argument = || body.get("arg").and_then(output_name);
    let fixed = |name: &str| Some(name.to_owned());
    match kind {
        "ColumnRef" => last("/fields"),
        "FuncCall" => last("/funcname"),
        "AIndirection" => last("/indirection").or_else(argument),
        "TypeCast" => argument().or_else(|| last("/type_name/names")),
        "CollateClause" => argument(),
        "CaseExpr" => body
            .get("defresult")
            .and_then(output_name)
            .or_else(|| fixed("case")),
        "CoalesceExpr" => fixed("coalesce"),
        "MinMaxExpr" if is_kind(body, "/op", pg_query::protobuf::MinMaxOp::IsGreatest as i32) => {
            fixed("greatest")
        }
        "MinMaxExpr" => fixed("least"),
        "AExpr" if is_kind(body, "/kind", AExprKind::AexprNullif as i32) => fixed("nullif"),
        "AArrayExpr" => fixed("array"),
        "RowExpr" => fixed("row"),
        "GroupingFunc" => fixed("grouping"),
        "SubLink" if is_kind(body, "/sub_link_type", SubLinkType::ExistsSublink as i32) => {
            fixed("exists")
        }
        "SubLink" if is_kind(body, "/sub_link_type", SubLinkType::ArraySublink as i32) => {
            fixed("array")
        }
        "SubLink" => {
            let target = body.pointer("/subselect/node/SelectStmt/target_list/0/node/ResTarget")?;
            text(target, "/name")
                .map(str::to_owned)
                .or_else(|| target.get("val").and_then(output_name))
        }
        _ => None,
    }
}

impl Reader<'_> {
    fn statement(&self, kind: &str, body: &Value, parent: &Scope<'_>) -> Vec<Output> {
        match kind {
            "SelectStmt" => self.select(body, parent),
            "InsertStmt" => self.insert(body, parent),
            "UpdateStmt" | "DeleteStmt" => self.change(body, parent),
            "MergeStmt" => self.merge(body, parent),
            "ReturnStmt" => {
                let return_value = body.get("returnval").unwrap_or(&Value::Null);
                vec![Output::One(
                    "return".to_owned(),
                    self.value(return_value, parent),
                )]
            }
            "ExplainStmt" => vec![Output::Many(Columns::open(Origin::Clean))],
            "CallStmt" => {
                let call = body.get("funccall").unwrap_or(&Value::Null);
                as_outputs(self.call(call, parent))
            }
            "VariableShowStmt" => vec![Output::Many(Columns::open(Origin::Clean))],
            _ => Vec::new(),
        }
    }

    fn note_copy(&self, table: &str, column: &str, origin: &Origin) {
        if self.catalog.is_masked(column) {
            return;
        }
        let Some(source) = origin.description() else {
            return;
        };
        let copied = Copied {
            source,
            table: table.to_owned(),
            column: column.to_owned(),
        };
        let mut copies = self.copies.borrow_mut();
        if !copies.contains(&copied) {
            copies.push(copied);
        }
    }

    fn with_clause(&self, statement: &Value, scope: &mut Scope<'_>) {
        let ctes: Vec<&Value> = items(statement, "/with_clause/ctes")
            .iter()
            .filter_map(|child| object(child, "/node/CommonTableExpr"))
            .collect();
        let is_recursive = is_set(statement, "/with_clause/recursive");
        if is_recursive {
            for cte in &ctes {
                let name = text(cte, "/ctename").unwrap_or_default();
                scope.set_cte(name, Columns::open(Origin::Clean));
            }
            for cte in &ctes {
                let name = text(cte, "/ctename").unwrap_or_default();
                if let Some(start) = object(cte, "/ctequery/node/SelectStmt/larg") {
                    let first = as_columns(self.select(start, &scope.beside(Vec::new())));
                    scope.set_cte(name, first.renamed(&strings(cte, "/aliascolnames")));
                }
            }
        }
        for _ in 0..MAX_PASSES {
            let mut has_changed = false;
            for cte in &ctes {
                let columns = self.cte(cte, scope);
                let name = text(cte, "/ctename").unwrap_or_default();
                has_changed |= scope.set_cte(name, columns);
            }
            if !is_recursive || !has_changed {
                return;
            }
        }
        for cte in ctes {
            let name = text(cte, "/ctename").unwrap_or_default();
            let unsettled = Origin::Unknown(format!("the recursive query `{name}` never settles"));
            scope.set_cte(name, Columns::open(unsettled));
        }
    }

    fn cte(&self, cte: &Value, scope: &Scope<'_>) -> Columns {
        let Some((kind, query)) = cte.get("ctequery").and_then(tagged) else {
            return Columns::default();
        };
        let mut columns = as_columns(self.statement(kind, query, &scope.beside(Vec::new())))
            .renamed(&strings(cte, "/aliascolnames"));
        let traced = columns.all();
        for path in [
            "/search_clause/search_seq_column",
            "/cycle_clause/cycle_path_column",
        ] {
            if let Some(name) = text(cte, path) {
                columns.named.push((name.to_owned(), traced.clone()));
            }
        }
        if let Some(name) = text(cte, "/cycle_clause/cycle_mark_column") {
            columns.named.push((name.to_owned(), Origin::Clean));
        }
        columns
    }

    fn select(&self, select: &Value, parent: &Scope<'_>) -> Vec<Output> {
        let mut scope = Scope::inside(parent);
        self.with_clause(select, &mut scope);
        if let (Some(left), Some(right)) = (object(select, "/larg"), object(select, "/rarg")) {
            let left = self.select(left, &scope);
            if is_kind(select, "/op", SetOperation::SetopExcept as i32) {
                return left;
            }
            return combined(left, self.select(right, &scope));
        }
        let rows = items(select, "/values_lists");
        if !rows.is_empty() {
            return self.listed_rows(rows, &scope);
        }
        for from_item in items(select, "/from_clause") {
            let found = self.read_from_item(from_item, &scope);
            scope.add(found);
        }
        self.targets(items(select, "/target_list"), &scope)
    }

    fn listed_rows(&self, rows: &[Value], scope: &Scope<'_>) -> Vec<Output> {
        let mut origins: Vec<Origin> = Vec::new();
        for row in rows {
            for (index, cell) in items(row, "/node/List/items").iter().enumerate() {
                let origin = self.value(cell, scope);
                match origins.get_mut(index) {
                    Some(held) => *held = std::mem::take(held).either(origin),
                    None => origins.push(origin),
                }
            }
        }
        (1_usize..)
            .zip(origins)
            .map(|(number, origin)| Output::One(format!("column{number}"), origin))
            .collect()
    }

    fn targets(&self, targets: &[Value], scope: &Scope<'_>) -> Vec<Output> {
        let mut outputs = Vec::new();
        for target in targets
            .iter()
            .filter_map(|target| object(target, "/node/ResTarget"))
        {
            let target_value = target.get("val").unwrap_or(&Value::Null);
            if let Some(column) =
                object(target_value, "/node/ColumnRef").filter(|column| is_star(column))
            {
                match strings(column, "/fields").as_slice() {
                    [] => outputs.extend(scope.star.iter().cloned()),
                    [.., schema, alias] => {
                        outputs.extend(self.whole_range(scope.range(Some(schema), alias), alias));
                    }
                    [alias] => outputs.extend(self.whole_range(scope.range(None, alias), alias)),
                }
                continue;
            }
            if let Some(indirection) = object(target_value, "/node/AIndirection")
                && items(indirection, "/indirection")
                    .last()
                    .is_some_and(|last| object(last, "/node/AStar").is_some())
            {
                let row = self.value(target_value, scope);
                outputs.push(Output::Many(match row {
                    Origin::Row(fields) => Columns {
                        named: fields.into_iter().collect(),
                        rest: Some(Origin::Clean),
                    },
                    other => Columns::open(other.derived()),
                }));
                continue;
            }
            let name = text(target, "/name")
                .map(str::to_owned)
                .or_else(|| output_name(target_value))
                .unwrap_or_else(|| "?column?".to_owned());
            outputs.push(Output::One(name, self.value(target_value, scope)));
        }
        outputs
    }

    fn whole_range(&self, range: Option<&Range>, alias: &str) -> Vec<Output> {
        range.map_or_else(
            || {
                vec![Output::Many(Columns::open(Origin::Unknown(format!(
                    "`{alias}` is not a table of this statement"
                ))))]
            },
            |range| as_outputs(range.columns.clone()),
        )
    }

    fn read_from_item(&self, from_item: &Value, scope: &Scope<'_>) -> (Vec<Range>, Columns) {
        let Some((kind, body)) = tagged(from_item) else {
            return (Vec::new(), Columns::open(Origin::Clean));
        };
        let alias = text(body, "/alias/aliasname");
        let mut range = match kind {
            "RangeVar" => {
                let name = text(body, "/relname").unwrap_or_default();
                let cte = scope
                    .cte(name)
                    .filter(|_| text(body, "/schemaname").is_none());
                match cte {
                    Some(columns) => Range::named(alias.unwrap_or(name), columns.clone()),
                    None => self.target(body),
                }
            }
            "RangeSubselect" => {
                let query = body.get("subquery").and_then(tagged);
                let columns = query.map_or_else(Columns::default, |(kind, query)| {
                    let outputs = if is_set(body, "/lateral") {
                        self.statement(kind, query, scope)
                    } else {
                        self.statement(kind, query, &scope.beside(Vec::new()))
                    };
                    as_columns(outputs)
                });
                Range {
                    schema: None,
                    alias: alias.map(str::to_owned),
                    columns,
                }
            }
            "JoinExpr" => return self.join(body, scope),
            "RangeTableSample" => {
                let relation = body.get("relation").unwrap_or(&Value::Null);
                return self.read_from_item(relation, scope);
            }
            "RangeFunction" => self.range_function(body, scope),
            _ => Range {
                schema: None,
                alias: alias.map(str::to_owned),
                columns: Columns::open(self.inside(body, scope)),
            },
        };
        range.columns = range.columns.renamed(&strings(body, "/alias/colnames"));
        let star = range.columns.clone();
        (vec![range], star)
    }

    fn range_function(&self, body: &Value, scope: &Scope<'_>) -> Range {
        let defined = |definitions: &[Value]| -> Vec<String> {
            definitions
                .iter()
                .filter_map(|column| text(column, "/node/ColumnDef/colname"))
                .map(str::to_owned)
                .collect()
        };
        let with_definition = |columns: Columns, names: Vec<String>| {
            if names.is_empty() {
                return columns;
            }
            let names: Vec<&str> = names.iter().map(String::as_str).collect();
            Columns {
                rest: None,
                ..columns.renamed(&names)
            }
        };
        let mut columns = Columns::default();
        let mut first_name = None;
        for function in items(body, "/functions") {
            let parts = items(function, "/node/List/items");
            let Some(value) = parts.first() else {
                continue;
            };
            first_name = first_name.or_else(|| output_name(value));
            let found = match tagged(value) {
                Some(("FuncCall", call)) => self.call(call, scope),
                _ => Columns::open(self.value(value, scope)),
            };
            let own = parts
                .get(1)
                .map(|definitions| defined(items(definitions, "/node/List/items")))
                .unwrap_or_default();
            columns.append(with_definition(found, own));
        }
        columns = with_definition(columns, defined(items(body, "/coldeflist")));
        if is_set(body, "/ordinality") {
            columns.named.push(("ordinality".to_owned(), Origin::Clean));
        }
        Range {
            schema: None,
            alias: text(body, "/alias/aliasname")
                .map(str::to_owned)
                .or(first_name),
            columns,
        }
    }

    fn join(&self, join: &Value, scope: &Scope<'_>) -> (Vec<Range>, Columns) {
        let side = |name: &str| join.get(name).unwrap_or(&Value::Null);
        let (mut ranges, left) = self.read_from_item(side("larg"), scope);
        let beside_left = scope.beside([scope.ranges.clone(), ranges.clone()].concat());
        let (right_ranges, right) = self.read_from_item(side("rarg"), &beside_left);
        ranges.extend(right_ranges);
        let shared_names: Vec<String> = if is_set(join, "/is_natural") {
            left.named
                .iter()
                .filter(|(name, _)| right.find(name).is_some())
                .map(|(name, _)| name.clone())
                .collect()
        } else {
            strings(join, "/using_clause")
                .into_iter()
                .map(str::to_owned)
                .collect()
        };
        let merged = Columns {
            named: shared_names
                .iter()
                .map(|name| (name.clone(), left.lookup(name).either(right.lookup(name))))
                .collect(),
            rest: None,
        };
        let mut star = merged.clone();
        for mut columns in [left, right] {
            columns
                .named
                .retain(|(name, _)| !shared_names.contains(name));
            star.append(columns);
        }
        if let Some(alias) = text(join, "/join_using_alias/aliasname") {
            ranges.push(Range::named(alias, merged));
        }
        if let Some(alias) = text(join, "/alias/aliasname") {
            star = star.renamed(&strings(join, "/alias/colnames"));
            ranges = vec![Range::named(alias, star.clone())];
        }
        (ranges, star)
    }

    fn target(&self, node: &Value) -> Range {
        let alias = text(node, "/alias/aliasname");
        Range {
            schema: self
                .catalog
                .relation(node)
                .filter(|_| alias.is_none())
                .map(|relation| relation.schema.clone()),
            alias: alias.or_else(|| text(node, "/relname")).map(str::to_owned),
            columns: self.catalog.relation_columns(node),
        }
    }

    fn write(&self, range: &mut Range, table: &str, column: &str, origin: Origin) {
        self.note_copy(table, column, &origin);
        if !origin.is_clean() {
            range.columns.mark(column, origin);
        }
    }

    fn assignments(&self, range: &mut Range, table: &str, targets: &[Value], scope: &Scope<'_>) {
        for target in targets
            .iter()
            .filter_map(|target| object(target, "/node/ResTarget"))
        {
            if let Some(column) = text(target, "/name") {
                self.write(range, table, column, self.assigned(target, scope));
            }
        }
    }

    fn assigned(&self, target: &Value, scope: &Scope<'_>) -> Origin {
        let target_value = target.get("val").unwrap_or(&Value::Null);
        let Some(part) = object(target_value, "/node/MultiAssignRef") else {
            return self.value(target_value, scope);
        };
        let source = part.get("source").unwrap_or(&Value::Null);
        let index = part
            .get("colno")
            .and_then(Value::as_u64)
            .and_then(|column_number| usize::try_from(column_number).ok())
            .and_then(|column_number| column_number.checked_sub(1));
        if let Some(target_value) =
            index.and_then(|index| items(source, "/node/RowExpr/args").get(index))
        {
            return self.value(target_value, scope);
        }
        let outputs = source
            .pointer("/node/SubLink/subselect")
            .and_then(tagged)
            .map(|(kind, query)| self.statement(kind, query, scope));
        match (outputs, index) {
            (Some(outputs), Some(index)) => positioned(&outputs, index),
            _ => self.inside(source, scope),
        }
    }

    fn returning(&self, statement: &Value, target: &Range, scope: &mut Scope<'_>) -> Vec<Output> {
        let named = items(statement, "/returning_clause/options")
            .iter()
            .filter_map(|option| text(option, "/node/ReturningOption/value"));
        for alias in named.chain(["old", "new"]) {
            scope
                .ranges
                .push(Range::named(alias, target.columns.clone()));
        }
        self.targets(items(statement, "/returning_clause/exprs"), scope)
    }

    fn insert(&self, insert: &Value, parent: &Scope<'_>) -> Vec<Output> {
        let mut scope = Scope::inside(parent);
        self.with_clause(insert, &mut scope);
        let node = insert.get("relation").unwrap_or(&Value::Null);
        let table = text(node, "/relname").unwrap_or_default();
        let mut target = self.target(node);
        let mut column_names: Vec<String> = items(insert, "/cols")
            .iter()
            .filter_map(|column| text(column, "/node/ResTarget/name"))
            .map(str::to_owned)
            .collect();
        if column_names.is_empty() {
            column_names = target
                .columns
                .named
                .iter()
                .map(|(name, _)| name.clone())
                .collect();
        }
        if let Some((kind, source)) = insert.get("select_stmt").and_then(tagged) {
            let outputs = self.statement(kind, source, &scope);
            let is_open = outputs
                .iter()
                .any(|output| matches!(output, Output::Many(_)));
            for (index, column) in column_names.iter().enumerate() {
                if is_open || index < outputs.len() {
                    self.write(&mut target, table, column, positioned(&outputs, index));
                }
            }
        }
        let proposed = target.columns.clone();
        scope.add((vec![target.clone()], target.columns.clone()));
        if let Some(conflict) = object(insert, "/on_conflict_clause") {
            let mut ranges = scope.ranges.clone();
            ranges.push(Range::named("excluded", proposed));
            let action = scope.beside(ranges);
            self.assignments(&mut target, table, items(conflict, "/target_list"), &action);
        }
        self.finish_write(insert, target, scope)
    }

    fn finish_write(&self, statement: &Value, target: Range, scope: Scope<'_>) -> Vec<Output> {
        let mut after = scope;
        let is_target = |range: &Range| range.alias == target.alias;
        if let Some(held) = after.ranges.iter_mut().find(|range| is_target(range)) {
            held.columns = target.columns.clone();
        }
        for output in &mut after.star {
            if let Output::One(name, origin) = output {
                let written = target.columns.find(name).unwrap_or_default();
                *origin = std::mem::take(origin).either(written);
            }
        }
        self.returning(statement, &target, &mut after)
    }

    fn change(&self, statement: &Value, parent: &Scope<'_>) -> Vec<Output> {
        let mut scope = Scope::inside(parent);
        self.with_clause(statement, &mut scope);
        let node = statement.get("relation").unwrap_or(&Value::Null);
        let table = text(node, "/relname").unwrap_or_default();
        let mut target = self.target(node);
        scope.add((vec![target.clone()], target.columns.clone()));
        let sources = items(statement, "/from_clause")
            .iter()
            .chain(items(statement, "/using_clause"));
        for item in sources {
            let found = self.read_from_item(item, &scope);
            scope.add(found);
        }
        self.assignments(&mut target, table, items(statement, "/target_list"), &scope);
        self.finish_write(statement, target, scope)
    }

    fn merge(&self, merge: &Value, parent: &Scope<'_>) -> Vec<Output> {
        let mut scope = Scope::inside(parent);
        self.with_clause(merge, &mut scope);
        let source = merge.get("source_relation").unwrap_or(&Value::Null);
        let found = self.read_from_item(source, &scope);
        scope.add(found);
        let node = merge.get("relation").unwrap_or(&Value::Null);
        let table = text(node, "/relname").unwrap_or_default();
        let mut target = self.target(node);
        scope.add((vec![target.clone()], target.columns.clone()));
        for clause in items(merge, "/merge_when_clauses")
            .iter()
            .filter_map(|clause| object(clause, "/node/MergeWhenClause"))
        {
            let value_nodes = items(clause, "/values");
            if value_nodes.is_empty() {
                self.assignments(&mut target, table, items(clause, "/target_list"), &scope);
                continue;
            }
            let mut column_names: Vec<String> = items(clause, "/target_list")
                .iter()
                .filter_map(|column| text(column, "/node/ResTarget/name"))
                .map(str::to_owned)
                .collect();
            if column_names.is_empty() {
                let columns = target.columns.named.iter();
                column_names = columns.map(|(name, _)| name.clone()).collect();
            }
            for (column, value_node) in column_names.iter().zip(value_nodes) {
                self.write(&mut target, table, column, self.value(value_node, &scope));
            }
        }
        self.finish_write(merge, target, scope)
    }

    fn column(&self, fields: &[&str], scope: &Scope<'_>) -> Origin {
        let (schema, alias, name) = match fields {
            [name] => return self.unqualified(name, scope),
            [alias, name] => (None, *alias, *name),
            [.., schema, alias, name] => (Some(*schema), *alias, *name),
            [] => return Origin::Clean,
        };
        let Some(range) = scope.range(schema, alias) else {
            return Origin::Unknown(format!("`{alias}` is not a table of this statement"));
        };
        if let Some(origin) = range.columns.find(name) {
            return origin;
        }
        if SYSTEM_COLUMNS.contains(&name) {
            return Origin::Clean;
        }
        let called = self
            .routine(&[name], &[range.columns.as_row()], &Value::Null)
            .as_value();
        match &range.columns.rest {
            Some(rest) => rest.clone().either(called),
            None => called,
        }
    }

    fn unqualified(&self, name: &str, scope: &Scope<'_>) -> Origin {
        let mut open: Option<Origin> = None;
        for level in scope.levels() {
            let found = level
                .ranges
                .iter()
                .filter_map(|range| range.columns.find(name))
                .reduce(Origin::either);
            if let Some(origin) = found {
                return open.unwrap_or_default().either(origin);
            }
            let rests = level
                .ranges
                .iter()
                .filter_map(|range| range.columns.rest.clone());
            open = rests.fold(open, |all, rest| Some(all.unwrap_or_default().either(rest)));
        }
        if SYSTEM_COLUMNS.contains(&name) {
            return Origin::Clean;
        }
        let row = scope.range(None, name).map(|range| range.columns.as_row());
        match (row, open) {
            (Some(row), open) => row.either(open.unwrap_or_default()),
            (None, Some(open)) => open,
            (None, None) => Origin::Unknown(format!(
                "`{name}` was not found in a table of this statement"
            )),
        }
    }

    fn values(&self, nodes: &[Value], scope: &Scope<'_>) -> Vec<Origin> {
        nodes.iter().map(|node| self.value(node, scope)).collect()
    }

    fn inside(&self, node: &Value, scope: &Scope<'_>) -> Origin {
        if tagged(node).is_some() {
            return self.value(node, scope);
        }
        mixed(children(node).map(|child| self.inside(child, scope)))
    }

    fn value(&self, node: &Value, scope: &Scope<'_>) -> Origin {
        let Some((kind, body)) = tagged(node) else {
            return Origin::Clean;
        };
        let part = |name: &str| self.value(body.get(name).unwrap_or(&Value::Null), scope);
        match kind {
            "ColumnRef" if is_star(body) => match strings(body, "/fields").as_slice() {
                [] => as_columns(scope.star.clone()).as_row(),
                [.., alias] => scope
                    .range(None, alias)
                    .map_or_else(Origin::default, |range| range.columns.as_row()),
            },
            "ColumnRef" => self.column(&strings(body, "/fields"), scope),
            "AConst" | "ParamRef" | "SetToDefault" | "NullTest" | "GroupingFunc"
            | "SqlvalueFunction" | "CurrentOfExpr" => Origin::Clean,
            "NamedArgExpr" | "CollateClause" => part("arg"),
            "TypeCast" => cast(part("arg"), body.get("type_name").unwrap_or(&Value::Null)),
            "FuncCall" => self.call(body, scope).as_value(),
            "CoalesceExpr" | "MinMaxExpr" => self
                .values(items(body, "/args"), scope)
                .into_iter()
                .fold(Origin::Clean, Origin::either),
            "AExpr" if is_kind(body, "/kind", AExprKind::AexprNullif as i32) => {
                match (part("lexpr"), part("rexpr")) {
                    (left, Origin::Clean) => left,
                    (left, right) => mixed([left, right]),
                }
            }
            "CaseExpr" => self.case(body, scope),
            "SubLink" => self.sub_select_link(body, scope),
            "AIndirection" => self.indirection(body, scope),
            kind if kind.ends_with("Stmt") => as_columns(self.statement(kind, body, scope)).all(),
            _ => mixed(children(body).map(|child| self.inside(child, scope))),
        }
    }

    fn case(&self, body: &Value, scope: &Scope<'_>) -> Origin {
        let part =
            |node: &Value, name: &str| self.value(node.get(name).unwrap_or(&Value::Null), scope);
        let branches: Vec<&Value> = items(body, "/args")
            .iter()
            .filter_map(|branch| object(branch, "/node/CaseWhen"))
            .collect();
        let conditions = mixed(
            branches
                .iter()
                .map(|branch| part(branch, "expr"))
                .chain([part(body, "arg")]),
        );
        let result_origins = branches
            .iter()
            .map(|branch| part(branch, "result"))
            .fold(part(body, "defresult"), Origin::either);
        if conditions.is_clean() {
            result_origins
        } else {
            mixed([result_origins, conditions])
        }
    }

    fn sub_select_link(&self, link: &Value, scope: &Scope<'_>) -> Origin {
        if is_kind(link, "/sub_link_type", SubLinkType::ExistsSublink as i32) {
            return Origin::Clean;
        }
        let outputs = link
            .get("subselect")
            .and_then(tagged)
            .map_or_else(Vec::new, |(kind, query)| self.statement(kind, query, scope));
        let columns = as_columns(outputs);
        if is_kind(link, "/sub_link_type", SubLinkType::ExprSublink as i32) {
            return columns.as_value();
        }
        let tested = self.value(link.get("testexpr").unwrap_or(&Value::Null), scope);
        mixed([columns.all(), tested])
    }

    fn indirection(&self, body: &Value, scope: &Scope<'_>) -> Origin {
        let mut origin = self.value(body.get("arg").unwrap_or(&Value::Null), scope);
        for step in items(body, "/indirection") {
            if object(step, "/node/AStar").is_some() {
                break;
            }
            origin = match text(step, "/node/String/sval") {
                Some(name) => match &origin {
                    Origin::Row(fields) if fields.contains_key(name) => {
                        fields.get(name).cloned().unwrap_or_default()
                    }
                    _ if self.catalog.is_masked(name) => Origin::Column(name.to_owned()),
                    _ => self
                        .routine(&[name], &[origin.clone()], &Value::Null)
                        .as_value(),
                },
                None => mixed([origin, self.inside(step, scope)]),
            };
        }
        origin
    }

    fn call(&self, call: &Value, scope: &Scope<'_>) -> Columns {
        let names = strings(call, "/funcname");
        let mut args = self.values(items(call, "/args"), scope);
        if is_set(call, "/agg_within_group") {
            let ordered = items(call, "/agg_order")
                .iter()
                .filter_map(|key| object(key, "/node/SortBy"))
                .map(|key| self.value(key.get("node").unwrap_or(&Value::Null), scope));
            args = vec![mixed(args.into_iter().chain(ordered))];
        }
        self.routine(&names, &args, call)
    }

    fn routine(&self, names: &[&str], args: &[Origin], call: &Value) -> Columns {
        let Some(name) = names.last().copied() else {
            return Columns::open(mixed(args.iter().cloned()));
        };
        if let Some(named) = known_columns(name) {
            return Columns {
                named,
                rest: Some(Origin::Clean),
            };
        }
        if let Some(origin) = known_value(name) {
            return Columns::open(origin);
        }
        let passed = mixed(args.iter().cloned());
        if let Some(texts) = given_texts(name, items(call, "/args")) {
            let given = texts.iter().map(|text| self.given(name, text));
            return Columns::open(mixed(given.chain([passed])));
        }
        let own = self
            .catalog
            .routines(names)
            .map(|routine| routine.answer.clone())
            .reduce(|mut all, other| {
                if all == other {
                    return all;
                }
                all.append(other);
                all
            });
        match own {
            Some(answer) => answer.mixed_with(&passed),
            None => Columns::open(built_in(name, args).unwrap_or(passed)),
        }
    }

    fn given(&self, name: &str, given: &GivenText) -> Origin {
        match given {
            GivenText::Statement(tree) => as_columns(self.catalog.outputs(tree)).all(),
            GivenText::Schema(schema) => Origin::Unknown(format!(
                "`{name}` reads every table of the schema `{schema}`"
            )),
            GivenText::Hidden => Origin::Unknown(format!(
                "`{name}` reads tables that the statement does not name"
            )),
        }
    }
}

fn built_in(name: &str, args: &[Origin]) -> Option<Origin> {
    match (name, args) {
        (
            "count" | "row_number" | "rank" | "dense_rank" | "percent_rank" | "cume_dist"
            | "pg_typeof",
            _,
        ) => Some(Origin::Clean),
        ("min" | "max" | "any_value" | "first_value" | "last_value", [value])
        | ("nth_value" | "lag" | "lead", [value] | [value, Origin::Clean]) => Some(value.clone()),
        ("lag" | "lead", [value, Origin::Clean, default]) => {
            Some(value.clone().either(default.clone()))
        }
        ("lower" | "upper" | "btrim" | "ltrim" | "rtrim", [Origin::Column(column)]) => {
            Some(Origin::Column(column.clone()))
        }
        ("lower" | "upper", [Origin::Statement]) | ("left", [Origin::Statement, Origin::Clean]) => {
            Some(Origin::Statement)
        }
        (name, [Origin::Row(fields)] | [Origin::Row(fields), Origin::Clean])
            if JSON_ROW_FUNCTIONS.contains(&name) =>
        {
            Some(Origin::Row(fields.clone()))
        }
        _ => None,
    }
}

fn cast(origin: Origin, type_name: &Value) -> Origin {
    let names = strings(type_name, "/names");
    let name = names.last().copied().unwrap_or_default();
    let is_plain =
        items(type_name, "/typmods").is_empty() && items(type_name, "/array_bounds").is_empty();
    let is_text = TEXT_TYPES.contains(&name);
    let does_keep = match &origin {
        Origin::Clean | Origin::Unknown(_) => true,
        Origin::Column(_) => is_plain && is_text,
        Origin::Statement => is_text && items(type_name, "/array_bounds").is_empty(),
        Origin::Row(_) => is_plain && (is_text || JSON_TYPES.contains(&name)),
        Origin::Computed(_) => false,
    };
    if does_keep { origin } else { origin.derived() }
}

fn positioned(outputs: &[Output], index: usize) -> Origin {
    let is_open = outputs
        .iter()
        .take(index.saturating_add(1))
        .any(|output| matches!(output, Output::Many(_)));
    if is_open {
        return as_columns(outputs.to_vec()).all();
    }
    match outputs.get(index) {
        Some(Output::One(_, origin)) => origin.clone(),
        _ => Origin::Clean,
    }
}

fn combined(left_outputs: Vec<Output>, right_outputs: Vec<Output>) -> Vec<Output> {
    let is_closed = |outputs: &[Output]| {
        outputs
            .iter()
            .all(|output| matches!(output, Output::One(_, _)))
    };
    if left_outputs.len() == right_outputs.len()
        && is_closed(&left_outputs)
        && is_closed(&right_outputs)
    {
        return left_outputs
            .into_iter()
            .zip(right_outputs)
            .map(
                |(left_outputs, right_outputs)| match (left_outputs, right_outputs) {
                    (Output::One(name, left_outputs), Output::One(_, right_outputs)) => {
                        Output::One(name, left_outputs.either(right_outputs))
                    }
                    (left_outputs, _) => left_outputs,
                },
            )
            .collect();
    }
    let all = mixed([
        as_columns(left_outputs).all(),
        as_columns(right_outputs).all(),
    ]);
    vec![Output::Many(Columns::open(all))]
}

pub(super) fn origins_by_position(outputs: &[Output], names: &[&str]) -> Option<Vec<Origin>> {
    let is_many = |output: &Output| matches!(output, Output::Many(_));
    let single = |output: &Output| match output {
        Output::One(_, origin) => origin.clone(),
        Output::Many(columns) => columns.all(),
    };
    let Some(first) = outputs.iter().position(is_many) else {
        return (outputs.len() == names.len()).then(|| outputs.iter().map(single).collect());
    };
    let last = outputs.iter().rposition(is_many)?;
    let before = outputs.get(..first)?;
    let middle = outputs.get(first..=last)?;
    let after = outputs.get(last.checked_add(1)?..)?;
    let middle_end = names.len().checked_sub(after.len())?;
    let looked_up = |name: &&str| {
        middle.iter().fold(Origin::Clean, |all, output| {
            all.either(match output {
                Output::One(column, origin) if column == name => origin.clone(),
                Output::One(_, _) => Origin::Clean,
                Output::Many(columns) => columns.lookup(name),
            })
        })
    };
    let between = names.get(first..middle_end)?.iter().map(looked_up);
    Some(
        before
            .iter()
            .map(single)
            .chain(between)
            .chain(after.iter().map(single))
            .collect(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn found() -> Found {
        serde_json::from_value(serde_json::json!({
            "relations": [
                {"schema": "app", "name": "users", "columns": ["id", "email", "note"]},
                {"schema": "app", "name": "log", "columns": ["id", "note"]},
                {"schema": "app", "name": "t", "columns": ["id", "a", "b", "c"]},
                {"schema": "app", "name": "archive", "columns": ["id", "email"]},
                {"schema": "app", "name": "orders", "columns": ["id", "user_id", "total"]},
                {"schema": "app", "name": "contacts", "columns": ["id", "e"],
                 "definition": " SELECT id,\n    email AS e\n   FROM users;"},
                {"schema": "app", "name": "outer_contacts", "columns": ["id", "who"],
                 "definition": " SELECT id,\n    e AS who\n   FROM contacts;"},
                {"schema": "app", "name": "nested", "columns": ["id", "doc"],
                 "definition": " SELECT id,\n    to_jsonb(p.*) AS doc\n   FROM users p;"},
                {"schema": "app", "name": "waiting", "columns": ["pid", "query"],
                 "definition": " SELECT pid, query\n   FROM pg_stat_activity;"},
                {"schema": "pg_catalog", "name": "pg_stat_activity",
                 "columns": ["pid", "state", "query"]},
                {"schema": "pg_catalog", "name": "pg_stats",
                 "columns": ["tablename", "attname", "n_distinct", "most_common_vals"]},
                {"schema": "pg_catalog", "name": "pg_class", "columns": ["oid", "relname"]}
            ],
            "routines": [
                {"schema": "app", "name": "leak", "language": "sql", "outputs": ["a", "b"],
                 "source": "SELECT id, email FROM app.users"},
                {"schema": "app", "name": "atomic_leak", "language": "sql",
                 "source": "BEGIN ATOMIC\n SELECT users.email FROM app.users;\nEND"},
                {"schema": "app", "name": "returned", "language": "sql",
                 "source": "RETURN (SELECT max(email) FROM app.users)"},
                {"schema": "app", "name": "calls_leak", "language": "sql",
                 "source": "SELECT b FROM app.leak()"},
                {"schema": "app", "name": "user_count", "language": "sql", "arguments": ["least"],
                 "source": "SELECT count(*) FROM app.users WHERE id > least"},
                {"schema": "app", "name": "procedural", "language": "plpgsql",
                 "source": "BEGIN RETURN (SELECT string_agg(email, ',') FROM app.users); END"},
                {"schema": "app", "name": "dynamic", "language": "plpgsql",
                 "source": "BEGIN RETURN QUERY EXECUTE 'SELECT em' || 'ail FROM app.users'; END"},
                {"schema": "app", "name": "every_order", "language": "plpgsql",
                 "source": "DECLARE r record; BEGIN RETURN QUERY SELECT * FROM app.orders; END"},
                {"schema": "app", "name": "elsewhere", "language": "sql", "search_path": "hr, pg_temp",
                 "source": "SELECT note FROM people"},
                {"schema": "app", "name": "digest", "language": "c", "source": "pg_digest"},
                {"schema": "app", "name": "scripted", "language": "plpython3u", "source": "return 1"},
                {"schema": "app", "name": "fib", "language": "sql", "arguments": ["n"],
                 "source": "SELECT CASE WHEN n < 2 THEN n ELSE app.fib(n - 1) + app.fib(n - 2) END"}
            ]
        }))
        .unwrap()
    }

    fn catalog() -> Catalog {
        let mut catalog = Catalog::new("app", vec!["email".to_owned()]);
        catalog.add(found(), &mut Names::default());
        catalog.settle();
        catalog
    }

    fn reading(sql: &str) -> Reading {
        let tree = parse(sql).unwrap_or_else(|| panic!("{sql} does not parse"));
        catalog().read(&tree)
    }

    fn last_origin(sql: &str) -> Origin {
        match reading(sql).outputs.pop() {
            Some(Output::One(_, origin)) => origin,
            Some(Output::Many(columns)) => columns.as_value(),
            None => panic!("{sql} gives no column"),
        }
    }

    fn ends_with(statements: &[&str], kind: &str, is_expected: fn(&Origin) -> bool) {
        for sql in statements {
            let origin = last_origin(sql);
            assert!(is_expected(&origin), "{sql} is not {kind}: {origin:?}");
        }
    }

    #[test]
    fn the_value_of_a_masked_column_is_followed_under_any_name() {
        ends_with(
            &[
                "SELECT email FROM app.users",
                "SELECT id, email AS contact FROM app.users WHERE email LIKE 'a%' ORDER BY email",
                "SELECT u.email FROM app.users u JOIN app.archive a ON a.email = u.email",
                "SELECT email FROM app.users JOIN app.archive USING (email)",
                "SELECT email FROM app.users NATURAL JOIN app.archive",
                "SELECT DISTINCT email FROM app.users",
                "SELECT count(*), email FROM app.users GROUP BY 2 HAVING min(email) > 'b'",
                "SELECT s.b FROM (SELECT id, email FROM app.users) AS s(a, b)",
                "WITH d(a, b) AS (SELECT id, email FROM app.users) SELECT b FROM d",
                "WITH a AS (SELECT email AS x FROM app.users), b AS (SELECT x AS y FROM a) SELECT y FROM b",
                "SELECT 'q' AS x UNION SELECT email FROM app.users",
                "SELECT note FROM app.log EXCEPT ALL SELECT note FROM app.log UNION ALL SELECT email FROM app.users",
                "SELECT lower(trim(email))::text FROM app.users",
                "SELECT email COLLATE \"C\" FROM app.users",
                "SELECT max(email) FROM app.users",
                "SELECT coalesce(email, note, 'none') FROM app.users",
                "SELECT nullif(email, 'x') FROM app.users",
                "SELECT CASE WHEN id = 1 THEN email ELSE 'x' END FROM app.users",
                "SELECT lag(email) OVER (ORDER BY id) FROM app.users",
                "SELECT (SELECT u.email FROM app.users u WHERE u.id = o.user_id) FROM app.orders o",
                "SELECT l.v FROM app.users u, LATERAL (VALUES (u.email)) AS l(v)",
                "SELECT l.v FROM app.users u, LATERAL (SELECT u.email AS v) l",
                "SELECT (u).email FROM app.users u",
                "SELECT e FROM app.contacts",
                "SELECT who FROM app.outer_contacts",
                "SELECT b FROM app.leak()",
                "SELECT app.calls_leak()",
                "SELECT atomic_leak()",
                "SELECT app.returned()",
                "WITH RECURSIVE r(n, x) AS (SELECT id, 'q'::text FROM app.log UNION ALL SELECT n + 1, u.email FROM r JOIN app.users u ON u.id = n) SELECT x FROM r",
                "UPDATE app.users SET note = 'x' WHERE id = 1 RETURNING email AS e",
                "DELETE FROM app.users WHERE email = 'x' RETURNING id, email",
                "INSERT INTO app.users (email) VALUES ('x') RETURNING email",
                "WITH d AS (DELETE FROM app.users RETURNING email AS e) SELECT e FROM d",
                "SELECT email FROM app.users INTERSECT SELECT note FROM app.log",
            ],
            "the masked column",
            |origin| *origin == Origin::Column("email".to_owned()),
        );
    }

    #[test]
    fn what_is_computed_from_a_masked_column_is_told_apart() {
        ends_with(
            &[
                "SELECT substr(email, 2) FROM app.users",
                "SELECT reverse(email) AS email FROM app.users",
                "SELECT email || 'x' FROM app.users",
                "SELECT length(email) FROM app.users",
                "SELECT email::varchar(5) FROM app.users",
                "SELECT email = 'a@b.c' AS hit FROM app.users",
                "SELECT CASE WHEN email LIKE 'a%' THEN 'a' ELSE 'b' END FROM app.users",
                "SELECT string_agg(email, ',') FROM app.users",
                "SELECT array_agg(email) FROM app.users",
                "SELECT percentile_disc(0.5) WITHIN GROUP (ORDER BY email) FROM app.users",
                "SELECT ARRAY(SELECT email FROM app.users)",
                "SELECT note IN (SELECT email FROM app.users) FROM app.log",
                "SELECT ROW(u.*) FROM app.users u",
                "SELECT json_build_object('mail', email) FROM app.users",
                "SELECT to_jsonb(u) ->> 'email' FROM app.users u",
                "SELECT l.v FROM app.users u, LATERAL unnest(ARRAY[u.email]) AS l(v)",
                "SELECT app.digest(email) FROM app.users",
                "SELECT upper(e) || '!' FROM app.contacts",
                "UPDATE app.users SET note = 'x' RETURNING upper(email) || ''",
                "SELECT query_to_xml('SELECT * FROM app.users', true, false, '')",
                "SELECT a FROM crosstab('SELECT id, note, email FROM app.users') AS t(a text)",
                "SELECT word FROM ts_stat('SELECT to_tsvector(email) FROM app.users')",
                "SELECT table_to_xml('app.users', true, false, '')",
                "SELECT v FROM connectby('app.users', 'email', 'id', '1', 0) AS t(v text)",
                "SELECT most_common_vals FROM pg_stats WHERE tablename = 'users'",
                "SELECT get_raw_page('app.users', 0)",
            ],
            "computed",
            |origin| matches!(origin, Origin::Computed(_)),
        );
    }

    #[test]
    fn a_whole_row_keeps_the_names_of_its_masked_fields() {
        ends_with(
            &[
                "SELECT u FROM app.users u",
                "SELECT to_jsonb(u) FROM app.users u",
                "SELECT u.to_jsonb FROM app.users u",
                "SELECT row_to_json(users) FROM app.users",
                "SELECT json_agg(u.*) FROM app.users u",
                "SELECT to_jsonb(u)::text FROM app.users u",
                "SELECT to_jsonb(j) FROM (app.users u JOIN app.log l ON l.id = u.id) AS j",
                "SELECT doc FROM app.nested",
                "UPDATE app.users SET note = 'x' RETURNING WITH (OLD AS o, NEW AS n) to_jsonb(n)",
                "DELETE FROM app.users RETURNING to_jsonb(users)",
            ],
            "a row",
            |origin| {
                matches!(origin, Origin::Row(fields)
                    if fields["email"] == Origin::Column("email".to_owned())
                        && fields["id"].is_clean())
            },
        );
    }

    #[test]
    fn an_origin_that_cannot_be_known_says_why() {
        ends_with(
            &[
                "SELECT id FROM app.missing",
                "SELECT nothing FROM app.log",
                "SELECT app.procedural()",
                "SELECT app.dynamic()",
                "SELECT app.elsewhere()",
                "SELECT app.scripted()",
                "SELECT * FROM app.dynamic()",
                "SELECT o.dynamic FROM app.orders o",
                "CALL app.dynamic()",
                "SELECT query_to_xml('SELECT * FROM ' || note, true, false, '') FROM app.log",
                "SELECT database_to_xml(true, false, '')",
                "SELECT a FROM dblink('host=x', 'select 1') AS t(a int)",
                "SELECT data FROM pg_logical_slot_peek_changes('s', NULL, NULL)",
                "SELECT x.ts_stat FROM unnest(ARRAY['SELECT v FROM app.t']) AS x",
            ],
            "unknown",
            |origin| matches!(origin, Origin::Unknown(reason) if !reason.is_empty()),
        );
    }

    #[test]
    fn a_column_without_a_masked_value_stays_readable() {
        ends_with(
            &[
                "SELECT note FROM app.users WHERE email = 'x'",
                "SELECT count(DISTINCT email) FROM app.users",
                "SELECT email IS NULL FROM app.users",
                "SELECT rank() OVER (ORDER BY email) FROM app.users",
                "SELECT EXISTS (SELECT email FROM app.users)",
                "SELECT sum(id) FILTER (WHERE email LIKE 'a%') FROM app.users",
                "SELECT to_jsonb(o) FROM app.orders o",
                "SELECT string_agg(note, ',' ORDER BY email) FROM app.users",
                "SELECT (u).id FROM app.users u",
                "SELECT u.ctid FROM app.users u",
                "SELECT a FROM app.leak()",
                "SELECT id FROM app.contacts",
                "SELECT app.user_count(1)",
                "SELECT app.fib(5)",
                "SELECT app.every_order()",
                "SELECT g FROM generate_series(1, 3) g",
                "SELECT g.n FROM generate_series(1, 3) WITH ORDINALITY AS g(v, n), app.users",
                "SELECT source.email FROM jsonb_populate_recordset(NULL::app.users, '[]') AS source",
                "SELECT n_distinct FROM pg_stats",
                "SELECT pid FROM pg_stat_activity",
                "SELECT lsn FROM pg_logical_slot_peek_changes('s', NULL, NULL)",
                "SELECT note FROM app.log EXCEPT SELECT email FROM app.users",
                "SELECT table_to_xml('app.orders', true, false, '')",
                "SHOW work_mem",
                "WITH RECURSIVE r AS (SELECT 1 AS n UNION ALL SELECT n + 1 FROM r WHERE n < 5) SELECT n FROM r",
            ],
            "clean",
            Origin::is_clean,
        );
    }

    #[test]
    fn the_text_of_a_statement_is_followed_as_text() {
        ends_with(
            &[
                "SELECT query FROM pg_stat_activity",
                "SELECT query FROM pg_catalog.pg_stat_activity",
                "SELECT left(query, 80) FROM pg_stat_activity",
                "SELECT query FROM app.waiting",
                "SELECT query FROM pg_stat_get_activity(NULL)",
                "SELECT pg_stat_get_backend_activity(1)",
            ],
            "statement text",
            |origin| *origin == Origin::Statement,
        );
    }

    #[test]
    fn a_star_masks_by_position_and_an_open_one_by_name() {
        let origins = |sql: &str, names: &[&str]| {
            origins_by_position(&reading(sql).outputs, names)
                .unwrap_or_else(|| panic!("{sql} does not match {names:?}"))
        };
        let is_masked = |sql: &str, names: &[&str]| -> Vec<bool> {
            origins(sql, names)
                .iter()
                .map(|origin| !origin.is_clean())
                .collect()
        };
        assert_eq!(
            is_masked("SELECT * FROM app.users", &["id", "email", "note"]),
            [false, true, false]
        );
        assert_eq!(
            is_masked("SELECT * FROM app.users AS u(a, b)", &["a", "b", "note"]),
            [false, true, false]
        );
        assert_eq!(
            is_masked(
                "SELECT * FROM app.users JOIN app.log USING (id)",
                &["id", "email", "note", "note"]
            ),
            [false, true, false, false]
        );
        assert_eq!(
            is_masked(
                "SELECT email AS a, s.*, note FROM app.users, pg_stat_get_activity(NULL) s",
                &["a", "pid", "query", "note"]
            ),
            [true, false, true, false]
        );
        assert_eq!(
            is_masked(
                "SELECT 1 AS id, 'x' AS note UNION ALL SELECT id, email FROM app.users",
                &["id", "note"]
            ),
            [false, true]
        );
        assert_eq!(
            is_masked(
                "INSERT INTO app.users (id) VALUES (1) RETURNING *",
                &["id", "email", "note"]
            ),
            [false, true, false]
        );
        assert!(origins_by_position(&reading("SELECT 1, 2").outputs, &["a"]).is_none());
    }

    #[test]
    fn a_write_that_copies_a_masked_value_runs_and_is_noted() {
        for (sql, table, column) in [
            (
                "INSERT INTO app.log (note) SELECT email FROM app.users",
                "log",
                "note",
            ),
            (
                "INSERT INTO app.log SELECT id, email FROM app.users",
                "log",
                "note",
            ),
            (
                "INSERT INTO app.log SELECT u.id, u.email FROM app.users u",
                "log",
                "note",
            ),
            (
                "INSERT INTO app.log (note) VALUES ((SELECT email FROM app.users LIMIT 1))",
                "log",
                "note",
            ),
            ("UPDATE app.users SET note = email", "users", "note"),
            (
                "UPDATE app.users SET (id, note) = (SELECT 1, email)",
                "users",
                "note",
            ),
            (
                "UPDATE app.users SET (id, note) = (1, email)",
                "users",
                "note",
            ),
            (
                "UPDATE app.log SET note = u.email FROM app.users u WHERE u.id = log.id",
                "log",
                "note",
            ),
            (
                "INSERT INTO app.users (email) VALUES ('x') ON CONFLICT (email) DO UPDATE SET note = EXCLUDED.email",
                "users",
                "note",
            ),
            (
                "MERGE INTO app.log l USING app.users u ON l.id = u.id WHEN MATCHED THEN UPDATE SET note = u.email",
                "log",
                "note",
            ),
            (
                "MERGE INTO app.log l USING app.users u ON l.id = u.id WHEN NOT MATCHED THEN INSERT (id, note) VALUES (u.id, u.email)",
                "log",
                "note",
            ),
            (
                "WITH d AS (DELETE FROM app.users RETURNING email AS e) INSERT INTO app.log (note) SELECT e FROM d",
                "log",
                "note",
            ),
        ] {
            let copies = reading(sql).copies;
            assert_eq!(copies.len(), 1, "{sql}: {copies:?}");
            assert_eq!(
                (copies[0].table.as_str(), copies[0].column.as_str()),
                (table, column),
                "{sql}"
            );
            assert!(copies[0].source.contains("`email`"), "{sql}: {copies:?}");
        }
        for sql in [
            "INSERT INTO app.archive SELECT id, email FROM app.users",
            "UPDATE app.users SET email = lower(email)",
            "INSERT INTO app.log (note) SELECT note FROM app.users WHERE email = 'x'",
            "INSERT INTO \"app\".\"users\" (\"email\", \"note\") SELECT source.\"email\", source.\"note\" FROM jsonb_populate_recordset(NULL::app.users, '[]'::jsonb) AS source ON CONFLICT (\"email\") DO UPDATE SET \"note\" = EXCLUDED.\"note\"",
            "UPDATE app.users SET (\"note\") = (SELECT source.\"note\" FROM jsonb_populate_record(NULL::app.users, '{}'::jsonb) AS source)",
            "CREATE VIEW app.v AS SELECT email AS e FROM app.users",
            "CREATE INDEX i ON app.users (lower(email))",
        ] {
            assert!(reading(sql).copies.is_empty(), "{sql}");
        }
    }

    #[test]
    fn returning_masks_the_column_that_took_a_masked_value() {
        ends_with(
            &[
                "INSERT INTO app.log (note) SELECT email FROM app.users RETURNING note",
                "INSERT INTO app.log SELECT id, email FROM app.users RETURNING *",
                "UPDATE app.users SET note = email RETURNING note",
                "UPDATE app.log SET note = u.email FROM app.users u RETURNING log.note",
                "MERGE INTO app.log l USING app.users u ON l.id = u.id WHEN MATCHED THEN UPDATE SET note = u.email RETURNING l.note",
                "WITH i AS (INSERT INTO app.log (note) SELECT email FROM app.users RETURNING note) SELECT note FROM i",
            ],
            "masked",
            |origin| *origin == Origin::Column("email".to_owned()),
        );
    }

    #[test]
    fn a_statement_reaches_a_masked_column_only_through_its_relations_and_routines() {
        for sql in [
            "SELECT id FROM app.users",
            "SELECT 1 FROM app.contacts",
            "SELECT app.dynamic()",
            "SELECT id FROM app.missing",
            "SELECT state FROM pg_stat_activity",
            "ALTER TABLE app.users ADD UNIQUE (email)",
            "SELECT query_to_xml('SELECT id FROM app.users', true, false, '')",
            "EXPLAIN SELECT 1 FROM app.users",
        ] {
            assert!(reading(sql).can_reach_masked, "{sql}");
        }
        for sql in [
            "SELECT total AS email FROM app.orders",
            "SELECT relname FROM pg_catalog.pg_class WHERE relname = 'email'",
            "INSERT INTO app.log (note) VALUES ('email')",
            "WITH unknown AS (SELECT 1 AS id) SELECT id FROM unknown",
            "CREATE TABLE app.n (id int, kind text)",
            "SELECT app.fib(5)",
        ] {
            assert!(!reading(sql).can_reach_masked, "{sql}");
        }
    }

    #[test]
    fn a_later_statement_of_a_file_sees_what_an_earlier_one_made() {
        let run = |statements: &[&str]| {
            let mut catalog = catalog();
            let mut last = Reading::default();
            for sql in statements {
                let tree = parse(sql).unwrap();
                last = catalog.read(&tree);
                catalog.learn(&tree);
            }
            last
        };
        let plain = run(&[
            "CREATE TABLE app.n (id int, kind text)",
            "INSERT INTO app.n (kind) VALUES ('x')",
        ]);
        assert!(!plain.can_reach_masked);
        for statements in [
            [
                "CREATE TABLE app.n (id int, email text)",
                "SELECT email FROM app.n",
            ],
            [
                "CREATE TABLE app.n (LIKE app.users)",
                "SELECT email FROM app.n",
            ],
            [
                "ALTER TABLE app.orders ADD COLUMN email text",
                "SELECT email FROM app.orders",
            ],
            [
                "CREATE VIEW app.v (x) AS SELECT email FROM app.users",
                "SELECT x FROM app.v",
            ],
        ] {
            let reading = run(&statements);
            assert!(reading.can_reach_masked, "{statements:?}");
            assert!(
                matches!(&reading.outputs[..], [Output::One(_, Origin::Column(name))] if name == "email"),
                "{statements:?}: {:?}",
                reading.outputs
            );
        }
    }
}
