use std::collections::BTreeSet;

use pg_query::protobuf::{AExprKind, KeywordKind, SetOperation, SubLinkType, Token};
use serde::Deserialize;
use serde_json::Value;

use crate::classify;

type Checked<T> = std::result::Result<T, String>;

const NAMES_OF_ONE_ROW: [&str; 6] = ["ctid", "xmin", "xmax", "cmin", "cmax", "tableoid"];
const STATEMENT_TEXT: [&str; 7] = [
    "pg_stat_activity",
    "pg_stat_get_activity",
    "pg_stat_get_backend_activity",
    "pg_prepared_statements",
    "pg_prepared_statement",
    "pg_cursors",
    "pg_cursor",
];
const STATEMENT_HISTORY: [&str; 4] = [
    "pg_stat_statements",
    "pg_stat_monitor",
    "pg_store_plans",
    "pg_qualstats",
];
const COLUMN_STATISTICS: [&str; 5] = [
    "pg_stats",
    "pg_statistic",
    "pg_stats_ext",
    "pg_stats_ext_exprs",
    "pg_statistic_ext_data",
];
const STORED_PAGES: [&str; 4] = [
    "get_raw_page",
    "heap_page_items",
    "bt_page_items",
    "pg_get_wal_block_info",
];

const MISPLACED: &str = "it may only be a plain output column under its own name";
const ROW_IMAGES: &str =
    "RETURNING WITH names whole row images, which carry every column of the row unmasked";
const COPIED: &str = "a definition, an INSERT source, a value sub-select, a routine, and COPY out would carry it to a place that no rule covers";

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

fn owned(names: &[&str]) -> Vec<String> {
    names.iter().map(|name| (*name).to_owned()).collect()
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

fn raw_source(name: &str) -> Option<String> {
    let instead = if STATEMENT_TEXT.contains(&name) {
        "pg_activity"
    } else if STATEMENT_HISTORY.contains(&name) {
        "pg_top_queries"
    } else if COLUMN_STATISTICS.contains(&name) {
        "pg_describe"
    } else if STORED_PAGES.contains(&name) || classify::hides_what_it_reads(name) {
        "pg_sample"
    } else {
        return None;
    };
    Some(format!(
        "`{name}` can show the value of a masked column in a form that no rule covers; use {instead} instead"
    ))
}

pub(super) fn parse(sql: &str) -> Option<Value> {
    let parsed = pg_query::parse(sql, 0).ok()?;
    serde_json::to_value(&parsed.protobuf).ok()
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
            if key == "CreateFunctionStmt" {
                self.add_body(&created_body(child));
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
        "FuncCall" | "funccall" | "CreateTrigStmt" => strings(child, "/funcname"),
        "RenameStmt" => strings(child, "/object/node/ObjectWithArgs/objname"),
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
const OTHER_LANGUAGE: &str = "its language is not sql or plpgsql, so its body cannot be checked";

fn routine_body(language: &str, source: &str) -> Body {
    match language.to_ascii_lowercase().as_str() {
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

fn created_body(statement: &Value) -> Body {
    if let Some(body) = object(statement, "/sql_body") {
        return Body::Sql(body.clone());
    }
    let option = |wanted: &str| {
        items(statement, "/options")
            .iter()
            .filter_map(|option| object(option, "/node/DefElem"))
            .find(|option| text(option, "/defname") == Some(wanted))
    };
    let language = option("language").and_then(|option| text(option, "/arg/node/String/sval"));
    let source = option("as").map(|option| strings(option, "/arg/node/List/items"));
    match (language, source.as_deref()) {
        (Some(language), Some([source])) => routine_body(language, source),
        _ => Body::Unreadable(NOT_READ),
    }
}

fn procedural_words(source: &str) -> std::result::Result<Vec<String>, &'static str> {
    let scanned = pg_query::scan(source).map_err(|_| NOT_READ)?;
    let mut tokens = Vec::new();
    for token in &scanned.tokens {
        let kind = token.token();
        if matches!(kind, Token::SqlComment | Token::CComment) {
            continue;
        }
        let range = usize::try_from(token.start)
            .ok()
            .zip(usize::try_from(token.end).ok());
        let word = range
            .and_then(|(start, end)| source.get(start..end))
            .ok_or(NOT_READ)?;
        let is_name = kind == Token::Ident || token.keyword_kind() != KeywordKind::NoKeyword;
        let is_operand = match kind {
            Token::Iconst | Token::Fconst | Token::Param | Token::Ascii40 | Token::Ascii45 => true,
            _ => is_name && token.keyword_kind() != KeywordKind::ReservedKeyword,
        };
        let word = match word
            .strip_prefix('"')
            .and_then(|word| word.strip_suffix('"'))
        {
            Some(quoted) => quoted.replace("\"\"", "\""),
            None => word.to_lowercase(),
        };
        tokens.push((kind, is_name, is_operand, word));
    }
    let word_at = |index: Option<usize>| {
        index
            .and_then(|index| tokens.get(index))
            .map_or("", |(_, _, _, word)| word.as_str())
    };
    let mut words = Vec::new();
    for (index, (kind, is_name, _, word)) in tokens.iter().enumerate() {
        let before = word_at(index.checked_sub(1));
        let after = word_at(index.checked_add(1));
        let is_before_operand = tokens
            .get(index.saturating_add(1))
            .is_some_and(|(_, _, is_operand, _)| *is_operand);
        match word.as_str() {
            _ if *kind == Token::Uident => return Err("it names an object by escape codes"),
            "execute" => return Err("it runs SQL that it builds as text"),
            "record" | "rowtype" => return Err("it holds a whole row in one variable"),
            "new" | "old" if after != "." && !(before == "return" && after == ";") => {
                return Err("it uses NEW or OLD as one value, which carries every column");
            }
            "*" if !(is_before_operand && ends_operand(before))
                && !(before == "(" && after == ")") =>
            {
                return Err("it selects *, which carries every column");
            }
            _ => {}
        }
        if *is_name {
            words.push(word.clone());
        }
    }
    Ok(words)
}

fn ends_operand(word: &str) -> bool {
    !matches!(
        word,
        "" | "." | "," | "(" | "select" | "all" | "distinct" | "returning"
    )
}

#[derive(Debug, Clone, Deserialize)]
pub(super) struct Relation {
    pub schema: String,
    pub name: String,
    pub columns: Vec<String>,
    #[serde(default)]
    definition: Option<String>,
    #[serde(skip)]
    tree: Option<Value>,
    #[serde(skip)]
    is_unreadable: bool,
    #[serde(skip)]
    can_reach_masked: bool,
}

#[derive(Debug, Clone, Deserialize)]
pub(super) struct Routine {
    pub schema: String,
    pub name: String,
    #[serde(default)]
    arguments: Option<Vec<String>>,
    #[serde(default)]
    search_path: Option<String>,
    language: String,
    source: String,
    #[serde(skip, default = "unread_body")]
    body: Body,
    #[serde(skip)]
    refusal: Option<String>,
    #[serde(skip)]
    can_reach_masked: bool,
}

const fn unread_body() -> Body {
    Body::Unreadable(NOT_READ)
}

#[derive(Debug, Default, Deserialize)]
pub(super) struct Found {
    pub relations: Vec<Relation>,
    pub routines: Vec<Routine>,
}

#[derive(Debug)]
pub(super) struct Catalog {
    served: String,
    masked_columns: Vec<String>,
    relations: Vec<Relation>,
    routines: Vec<Routine>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Column {
    name: String,
    is_masked: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct Columns {
    named: Vec<Column>,
    is_open: bool,
    is_unreadable: bool,
}

impl Columns {
    fn open() -> Self {
        Self {
            is_open: true,
            ..Self::default()
        }
    }

    fn unreadable() -> Self {
        Self {
            is_unreadable: true,
            ..Self::default()
        }
    }

    fn clean(names: Vec<String>) -> Self {
        Self {
            named: names
                .into_iter()
                .map(|name| Column {
                    name,
                    is_masked: false,
                })
                .collect(),
            ..Self::default()
        }
    }

    fn masked_name(&self) -> Option<&str> {
        self.named
            .iter()
            .find(|column| column.is_masked)
            .map(|column| column.name.as_str())
    }

    fn find(&self, name: &str) -> Option<bool> {
        let mut found = self.named.iter().filter(|column| column.name == name);
        let first = found.next()?.is_masked;
        Some(first || found.any(|column| column.is_masked))
    }

    fn append(&mut self, other: Self) {
        self.named.extend(other.named);
        self.is_open |= other.is_open;
        self.is_unreadable |= other.is_unreadable;
    }

    fn renamed(mut self, names: &[&str]) -> Checked<Self> {
        if names.is_empty() {
            return Ok(self);
        }
        if let Some(name) = self.masked_name() {
            return Err(misplaced(name, "an alias list renames columns by position"));
        }
        if self.is_unreadable {
            return Ok(self);
        }
        let rest = self.named.split_off(names.len().min(self.named.len()));
        self.named = Self::clean(owned(names)).named;
        self.named.extend(rest);
        Ok(self)
    }

    fn carries_no_mask(&self) -> Checked<()> {
        if let Some(name) = self.masked_name() {
            return Err(misplaced(name, COPIED));
        }
        if self.is_unreadable {
            return Err(
                "the columns of a relation could not be read, so it counts as masked".to_owned(),
            );
        }
        Ok(())
    }
}

fn misplaced(column: &str, detail: &str) -> String {
    format!("the masked column `{column}` stands where its mask cannot follow it: {detail}")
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
    star: Columns,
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
            star: Columns::default(),
            ctes: self.ctes.clone(),
        }
    }

    fn add(&mut self, (ranges, star): (Vec<Range>, Columns)) {
        self.ranges.extend(ranges);
        self.star.append(star);
    }

    fn levels(&self) -> impl Iterator<Item = &Scope<'a>> {
        std::iter::successors(Some(self), |scope| scope.parent)
    }

    fn cte(&self, name: &str) -> Option<&Columns> {
        self.levels()
            .find_map(|scope| scope.ctes.iter().rev().find(|(cte, _)| cte == name))
            .map(|(_, columns)| columns)
    }

    fn set_cte(&mut self, name: &str, columns: Columns) {
        match self.ctes.iter_mut().find(|(cte, _)| cte == name) {
            Some((_, held)) => *held = columns,
            None => self.ctes.push((name.to_owned(), columns)),
        }
    }

    fn range(&self, schema: Option<&str>, alias: &str) -> Checked<&Range> {
        for scope in self.levels() {
            let mut found = scope.ranges.iter().filter(|range| {
                range.alias.as_deref() == Some(alias)
                    && (schema.is_none() || range.schema.as_deref() == schema)
            });
            if let Some(range) = found.next() {
                return if found.next().is_none() {
                    Ok(range)
                } else {
                    Err(format!("`{alias}` names more than one table"))
                };
            }
        }
        Err(format!("`{alias}` is not a table of this statement"))
    }
}

fn not_a_column(name: &str) -> String {
    format!(
        "`{name}` is not a column of a table in this statement, so it can be a whole row or a function call that carries a masked column; name real columns, and give an expression an alias"
    )
}

struct Guard<'a> {
    catalog: &'a Catalog,
    allows_guess: bool,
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
            if let Some(definition) = relation.definition.take() {
                relation.tree = parse(&definition);
                relation.is_unreadable = relation.tree.is_none();
            }
            if let Some(tree) = &relation.tree {
                names.add_tree(tree);
            }
            self.relations.push(relation);
        }
        for mut routine in found.routines {
            routine.body = if matches!(routine.language.as_str(), "c" | "internal") {
                Body::Native
            } else if self.is_other_path(routine.search_path.as_deref()) {
                Body::Unreadable("it sets a search_path outside the served schema")
            } else {
                routine_body(&routine.language, &routine.source)
            };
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
        loop {
            let views: Vec<(usize, Checked<bool>)> = self
                .relations
                .iter()
                .enumerate()
                .filter(|(_, relation)| !relation.is_unreadable)
                .filter_map(|(index, relation)| {
                    Some((index, self.view(relation, relation.tree.as_ref()?)))
                })
                .collect();
            let routines: Vec<(usize, Checked<bool>)> = self
                .routines
                .iter()
                .enumerate()
                .filter(|(_, routine)| routine.refusal.is_none())
                .map(|(index, routine)| {
                    let arguments = routine.arguments.clone().unwrap_or_default();
                    (index, self.body(&routine.name, arguments, &routine.body))
                })
                .collect();
            let mut has_changed = false;
            for (index, verdict) in views {
                if let Some(relation) = self.relations.get_mut(index) {
                    let can_reach_masked = relation.can_reach_masked || verdict == Ok(true);
                    has_changed |=
                        verdict.is_err() || can_reach_masked != relation.can_reach_masked;
                    relation.is_unreadable = verdict.is_err();
                    relation.can_reach_masked = can_reach_masked;
                }
            }
            for (index, verdict) in routines {
                if let Some(routine) = self.routines.get_mut(index) {
                    let can_reach_masked = routine.can_reach_masked || verdict == Ok(true);
                    has_changed |= verdict.is_err() || can_reach_masked != routine.can_reach_masked;
                    routine.refusal = verdict.err();
                    routine.can_reach_masked = can_reach_masked;
                }
            }
            if !has_changed {
                return;
            }
        }
    }

    fn is_masked(&self, name: &str) -> bool {
        self.masked_columns.iter().any(|masked| masked == name)
    }

    fn columns(&self, names: &[String]) -> Columns {
        Columns {
            named: names
                .iter()
                .map(|name| Column {
                    name: name.clone(),
                    is_masked: self.is_masked(name),
                })
                .collect(),
            ..Columns::default()
        }
    }

    fn relation(&self, node: &Value) -> Option<&Relation> {
        let schema = text(node, "/schemaname");
        let name = text(node, "/relname")?;
        let mut found = self.relations.iter().filter(|relation| {
            relation.name == name
                && schema.map_or_else(
                    || {
                        relation.schema == self.served
                            || ["pg_catalog", "pg_temp"].contains(&relation.schema.as_str())
                    },
                    |schema| relation.schema == schema,
                )
        });
        let first = found.next()?;
        found.next().is_none().then_some(first)
    }

    fn holds_masked(&self, relation: &Relation) -> bool {
        relation.can_reach_masked
            || relation.is_unreadable
            || relation.columns.iter().any(|column| self.is_masked(column))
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

    fn routine_refusal(&self, names: &[&str]) -> Option<String> {
        let name = names.last()?;
        raw_source(name).or_else(|| {
            self.routines(names).find_map(|routine| {
                let reason = routine.refusal.as_deref()?;
                Some(format!(
                    "the routine `{name}` can carry a masked column: {reason}"
                ))
            })
        })
    }

    fn can_reach_masked(&self, node: &Value, ctes: &BTreeSet<&str>) -> Checked<bool> {
        let mut can_reach_masked = false;
        if let (Some(name), Some(_)) = (text(node, "/relname"), node.get("schemaname")) {
            if let Some(reason) = raw_source(name) {
                return Err(reason);
            }
            can_reach_masked = match self.relation(node) {
                Some(relation) => self.holds_masked(relation),
                None => {
                    text(node, "/schemaname").is_some()
                        || !ctes.contains(name)
                        || self.relations.iter().any(|relation| relation.name == name)
                }
            };
        }
        for (key, child) in node.as_object().into_iter().flatten() {
            can_reach_masked |= self.can_reach_masked_in_field(key, child, ctes)?;
        }
        for item in node.as_array().into_iter().flatten() {
            can_reach_masked |= self.can_reach_masked(item, ctes)?;
        }
        Ok(can_reach_masked)
    }

    fn can_reach_masked_in_field(
        &self,
        key: &str,
        child: &Value,
        ctes: &BTreeSet<&str>,
    ) -> Checked<bool> {
        let mut can_reach_masked = false;
        if let Some(names) = called_names(key, child) {
            if let Some(reason) = self.routine_refusal(&names) {
                return Err(reason);
            }
            can_reach_masked = self
                .routines(&names)
                .any(|routine| routine.can_reach_masked);
        }
        can_reach_masked |= dotted_names(key, child)
            .iter()
            .any(|names| self.routine_refusal(names).is_some());
        let created = match key {
            "LockingClause" => return Ok(can_reach_masked),
            "CreateStmt" => "relation",
            "ViewStmt" => "view",
            "into" | "into_clause" => "rel",
            "CreateSeqStmt" => "sequence",
            "CompositeTypeStmt" => "typevar",
            _ => return Ok(self.can_reach_masked(child, ctes)? || can_reach_masked),
        };
        for (field, part) in child.as_object().into_iter().flatten() {
            if field != created {
                can_reach_masked |= self.can_reach_masked_in_field(field, part, ctes)?;
            }
        }
        Ok(can_reach_masked)
    }

    fn view(&self, relation: &Relation, tree: &Value) -> Checked<bool> {
        let (can_reach_masked, output) = self.checked(tree)?;
        let keeps_names = output.masked_name().is_none()
            || (!output.is_open
                && output.named.len() == relation.columns.len()
                && output
                    .named
                    .iter()
                    .zip(&relation.columns)
                    .all(|(column, name)| !column.is_masked || &column.name == name));
        if keeps_names {
            return Ok(can_reach_masked);
        }
        Err(unreadable(&relation.name))
    }

    pub(super) fn check(&self, tree: &Value) -> Checked<bool> {
        self.checked(tree)
            .map(|(can_reach_masked, _)| can_reach_masked)
    }

    fn checked(&self, tree: &Value) -> Checked<(bool, Columns)> {
        let mut output = Columns::default();
        let mut ctes = BTreeSet::new();
        cte_names(tree, &mut ctes);
        let can_reach_masked = self.can_reach_masked(tree, &ctes)?;
        let guard = Guard {
            catalog: self,
            allows_guess: true,
        };
        for statement in items(tree, "/stmts") {
            let Some((kind, body)) = object(statement, "/stmt").and_then(tagged) else {
                continue;
            };
            let names_masked = || {
                own_columns(body)
                    .iter()
                    .any(|column| self.is_masked(column))
            };
            if can_reach_masked || kind == "CreateFunctionStmt" || names_masked() {
                output = guard.statement(kind, body, &Scope::default())?;
            }
        }
        Ok((can_reach_masked, output))
    }

    fn body(&self, name: &str, arguments: Vec<String>, body: &Body) -> Checked<bool> {
        match body {
            Body::Native => Ok(false),
            Body::Unreadable(reason) => Err((*reason).to_owned()),
            Body::Sql(tree) => {
                let mut ctes = BTreeSet::new();
                cte_names(tree, &mut ctes);
                let can_reach_masked = self.can_reach_masked(tree, &ctes)?;
                if can_reach_masked {
                    let mut scope = Scope::default();
                    scope
                        .ranges
                        .push(Range::named(name, Columns::clean(arguments)));
                    Guard {
                        catalog: self,
                        allows_guess: true,
                    }
                    .walk(tree, &scope)?;
                }
                Ok(can_reach_masked)
            }
            Body::Words(words) => {
                for word in words {
                    if self.is_masked(word) {
                        return Err(format!("its text names the masked column `{word}`"));
                    }
                    let is_masked = self
                        .relations
                        .iter()
                        .any(|relation| &relation.name == word && self.holds_masked(relation));
                    if is_masked {
                        return Err(format!(
                            "its text names `{word}`, which holds a masked column"
                        ));
                    }
                    let is_refused = self
                        .routines
                        .iter()
                        .any(|routine| &routine.name == word && routine.refusal.is_some());
                    if let Some(reason) = raw_source(word) {
                        return Err(reason);
                    }
                    if is_refused {
                        return Err(format!(
                            "its text names the routine `{word}`, which can carry a masked column"
                        ));
                    }
                }
                Ok(false)
            }
        }
    }

    pub(super) fn learn(&mut self, tree: &Value) {
        for statement in items(tree, "/stmts") {
            match object(statement, "/stmt").and_then(tagged) {
                Some(("CreateStmt", body)) => {
                    if let Some(columns) = self.new_table(body) {
                        self.learn_relation(body, "/relation", columns, false);
                    }
                }
                Some(("AlterTableStmt", body)) => {
                    let known = object(body, "/relation").and_then(|node| self.relation(node));
                    if let Some((schema, name)) =
                        known.map(|known| (known.schema.clone(), known.name.clone()))
                        && let Some(relation) = self
                            .relations
                            .iter_mut()
                            .find(|held| held.schema == schema && held.name == name)
                    {
                        relation.columns.extend(own_columns(body));
                    }
                }
                Some(("ViewStmt", body)) => self.learn_view(body),
                _ => {}
            }
        }
        self.settle();
    }

    fn new_table(&self, body: &Value) -> Option<Vec<String>> {
        let mut columns = Vec::new();
        let parents = items(body, "/inh_relations")
            .iter()
            .filter_map(|parent| object(parent, "/node/RangeVar"));
        let copied = items(body, "/table_elts")
            .iter()
            .filter_map(|element| object(element, "/node/TableLikeClause/relation"));
        for parent in parents.chain(copied) {
            columns.extend(self.relation(parent)?.columns.iter().cloned());
        }
        if object(body, "/of_typename").is_some() {
            return None;
        }
        columns.extend(own_columns(body));
        Some(columns)
    }

    fn learn_view(&mut self, body: &Value) {
        let guard = Guard {
            catalog: self,
            allows_guess: true,
        };
        let columns = body
            .get("query")
            .and_then(tagged)
            .and_then(|(kind, query)| guard.statement(kind, query, &Scope::default()).ok())
            .and_then(|columns| columns.renamed(&strings(body, "/aliases")).ok())
            .filter(|columns| !columns.is_open && !columns.is_unreadable);
        let mut ctes = BTreeSet::new();
        cte_names(body, &mut ctes);
        let can_reach_masked = body
            .get("query")
            .is_none_or(|query| self.can_reach_masked(query, &ctes) != Ok(false));
        if let Some(columns) = columns {
            let names = columns.named.into_iter().map(|column| column.name);
            self.learn_relation(body, "/view", names.collect(), can_reach_masked);
        }
    }

    fn learn_relation(
        &mut self,
        body: &Value,
        path: &str,
        columns: Vec<String>,
        can_reach_masked: bool,
    ) {
        let Some(name) = body
            .pointer(path)
            .and_then(|relation| text(relation, "/relname"))
        else {
            return;
        };
        let schema = body
            .pointer(path)
            .and_then(|relation| text(relation, "/schemaname"))
            .unwrap_or(&self.served)
            .to_owned();
        let is_held = |held: &Relation| held.schema == schema && held.name == name;
        if path == "/view" {
            self.relations.retain(|held| !is_held(held));
        } else if self.relations.iter().any(is_held) {
            return;
        }
        self.relations.push(Relation {
            schema,
            name: name.to_owned(),
            columns,
            definition: None,
            tree: None,
            is_unreadable: false,
            can_reach_masked,
        });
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
    match kind {
        "ColumnRef" => last("/fields"),
        "FuncCall" => last("/funcname"),
        "TypeCast" => body
            .get("arg")
            .and_then(output_name)
            .or_else(|| last("/type_name/names")),
        "CoalesceExpr" => Some("coalesce".to_owned()),
        _ => None,
    }
}

impl Guard<'_> {
    fn resolve(&self, fields: &[&str], scope: &Scope<'_>) -> Checked<bool> {
        let (schema, alias, name) = match fields {
            [name] => return resolve_unqualified(name, scope),
            [alias, name] => (None, *alias, *name),
            [schema, alias, name] => (Some(*schema), *alias, *name),
            _ => return Err(not_a_column(&fields.join("."))),
        };
        let columns = &scope.range(schema, alias)?.columns;
        if columns.is_unreadable {
            return Err(unreadable(alias));
        }
        if let Some(is_masked) = columns.find(name) {
            return Ok(is_masked);
        }
        if columns.is_open && columns.masked_name().is_none() {
            return self.catalog.routine_refusal(&[name]).map_or(Ok(false), Err);
        }
        if NAMES_OF_ONE_ROW.contains(&name) {
            return Ok(false);
        }
        Err(not_a_column(&fields.join(".")))
    }

    fn expression_column(&self, fields: &[&str], scope: &Scope<'_>) -> Checked<()> {
        if self.resolve(fields, scope)? {
            return Err(misplaced(fields.last().unwrap_or(&""), MISPLACED));
        }
        Ok(())
    }

    fn refuse_named(&self, names: &[&str]) -> Checked<()> {
        names
            .iter()
            .find(|name| self.catalog.is_masked(name))
            .map_or(Ok(()), |name| Err(misplaced(name, MISPLACED)))
    }

    fn walk(&self, node: &Value, scope: &Scope<'_>) -> Checked<()> {
        for item in node.as_array().into_iter().flatten() {
            self.walk(item, scope)?;
        }
        for (key, child) in node.as_object().into_iter().flatten() {
            match key.as_str() {
                "ColumnRef" if is_star(child) => {
                    return Err(
                        "* inside an expression carries every column unmasked; name the columns"
                            .to_owned(),
                    );
                }
                "ColumnRef" => {
                    self.expression_column(&strings(child, "/fields"), scope)?;
                    continue;
                }
                "SubLink" => {
                    self.sub_link(child, scope)?;
                    continue;
                }
                "AIndirection" => {
                    for name in strings(child, "/indirection") {
                        if let Some(reason) = self.catalog.routine_refusal(&[name]) {
                            return Err(reason);
                        }
                    }
                }
                "IndexElem" | "StatsElem" | "PartitionElem" => {
                    if let Some(name) = text(child, "/name") {
                        self.expression_column(&[name], scope)?;
                    }
                }
                "Constraint" => {
                    for path in ["/keys", "/including", "/fk_attrs", "/pk_attrs"] {
                        self.refuse_named(&strings(child, path))?;
                    }
                }
                "partition_clause" | "order_clause" => {
                    let has_position = child.as_array().into_iter().flatten().any(|key| {
                        position(key).is_some()
                            || object(key, "/node/SortBy/node")
                                .is_some_and(|key| position(key).is_some())
                    });
                    if has_position {
                        return Err("a window names a column by its position; name it".to_owned());
                    }
                }
                "pubtable" if child.is_object() => {
                    let mut inner = Scope::inside(scope);
                    inner.ranges.extend(self.target(child, "/relation"));
                    self.walk(child, &inner)?;
                    continue;
                }
                kind if kind.ends_with("Stmt") && child.is_object() => {
                    self.statement(kind, child, scope)?.carries_no_mask()?;
                    continue;
                }
                _ => {}
            }
            self.walk(child, scope)?;
        }
        Ok(())
    }

    fn sub_link(&self, link: &Value, scope: &Scope<'_>) -> Checked<()> {
        if let Some(test) = object(link, "/testexpr") {
            self.walk(test, scope)?;
        }
        let output = match link.get("subselect").and_then(tagged) {
            Some((kind, body)) => self.statement(kind, body, scope)?,
            None => Columns::default(),
        };
        if is_kind(link, "/sub_link_type", SubLinkType::ExistsSublink as i32) {
            return Ok(());
        }
        output.carries_no_mask()
    }

    fn statement(&self, kind: &str, body: &Value, parent: &Scope<'_>) -> Checked<Columns> {
        match kind {
            "SelectStmt" => {
                let output = self.select(body, parent)?;
                if object(body, "/into_clause").is_some() {
                    output.carries_no_mask()?;
                }
                Ok(output)
            }
            "InsertStmt" => self.insert(body, parent),
            "UpdateStmt" | "DeleteStmt" => self.change(body, parent),
            "MergeStmt" => self.merge(body, parent),
            "ExplainStmt" => {
                let planned = Guard {
                    catalog: self.catalog,
                    allows_guess: false,
                };
                if let Some((kind, query)) = body.get("query").and_then(tagged) {
                    planned.statement(kind, query, parent)?;
                }
                Ok(Columns::default())
            }
            "CopyStmt" => {
                let target = self.target(body, "/relation");
                if let Some(target) = &target
                    && !is_set(body, "/is_from")
                {
                    let listed = strings(body, "/attlist");
                    if listed.is_empty() {
                        target.columns.carries_no_mask()?;
                    }
                    self.refuse_named(&listed)?;
                }
                let mut scope = Scope::inside(parent);
                scope.ranges.extend(target);
                self.walk(body, &scope)?;
                Ok(Columns::default())
            }
            "CreateFunctionStmt" => {
                let name = strings(body, "/funcname");
                let name = name.last().copied().unwrap_or_default();
                let arguments = items(body, "/parameters")
                    .iter()
                    .filter_map(|item| text(item, "/node/FunctionParameter/name"))
                    .map(str::to_owned)
                    .collect();
                self.catalog
                    .body(name, arguments, &created_body(body))
                    .map_err(|reason| {
                        format!("the routine `{name}` could carry a masked column: {reason}")
                    })?;
                Ok(Columns::default())
            }
            _ => self.definition(body, parent),
        }
    }

    fn definition(&self, body: &Value, parent: &Scope<'_>) -> Checked<Columns> {
        if let (Some(old), Some(new)) = (text(body, "/subname"), text(body, "/newname"))
            && old != new
        {
            self.refuse_named(&[old])?;
        }
        let renamed = object(body, "/relation")
            .filter(|_| text(body, "/newname").is_some() && text(body, "/subname").is_none());
        if let Some(relation) = renamed.and_then(|node| self.catalog.relation(node))
            && self.catalog.holds_masked(relation)
        {
            return Err(format!(
                "`{}` holds a masked column, and a routine that was checked before could reach it under a new name",
                relation.name
            ));
        }
        self.refuse_named(&strings(body, "/columns"))?;
        let mut scope = Scope::inside(parent);
        let own = own_columns(body);
        if body.get("table_elts").is_some() {
            let columns = self
                .catalog
                .new_table(body)
                .map_or_else(Columns::unreadable, |columns| {
                    self.catalog.columns(&columns)
                });
            scope.ranges.push(Range::named(
                body.pointer("/relation")
                    .and_then(|relation| text(relation, "/relname"))
                    .unwrap_or_default(),
                columns,
            ));
        } else {
            for path in ["/relation", "/table"] {
                if let Some(mut range) = self.target(body, path) {
                    range.columns.append(self.catalog.columns(&own));
                    if body.get("timing").is_some() {
                        for row in ["old", "new"] {
                            scope.ranges.push(Range::named(row, range.columns.clone()));
                        }
                    } else {
                        scope.ranges.push(range);
                    }
                }
            }
            for item in items(body, "/relations") {
                let found = self.read_from_item(item, &scope)?;
                scope.add(found);
            }
        }
        self.walk(body, &scope)?;
        Ok(Columns::default())
    }

    fn target(&self, statement: &Value, path: &str) -> Option<Range> {
        let node = object(statement, path)?;
        let relation = self.catalog.relation(node);
        let alias = text(node, "/alias/aliasname");
        Some(Range {
            schema: relation
                .filter(|_| alias.is_none())
                .map(|relation| relation.schema.clone()),
            alias: alias.or_else(|| text(node, "/relname")).map(str::to_owned),
            columns: relation
                .filter(|relation| !relation.is_unreadable)
                .map_or_else(Columns::unreadable, |relation| {
                    self.catalog.columns(&relation.columns)
                }),
        })
    }

    fn with_clause(&self, statement: &Value, scope: &mut Scope<'_>) -> Checked<()> {
        let ctes = items(statement, "/with_clause/ctes")
            .iter()
            .filter_map(|item| object(item, "/node/CommonTableExpr"));
        let is_recursive = is_set(statement, "/with_clause/recursive");
        if is_recursive {
            for name in ctes.clone().filter_map(|cte| text(cte, "/ctename")) {
                scope.set_cte(name, Columns::unreadable());
            }
        }
        for cte in ctes {
            let name = text(cte, "/ctename").unwrap_or_default();
            let aliases = strings(cte, "/aliascolnames");
            let Some((kind, query)) = cte.get("ctequery").and_then(tagged) else {
                continue;
            };
            let mut first = None;
            if is_recursive && let Some(start) = object(query, "/larg") {
                let columns = self
                    .select(start, &scope.beside(Vec::new()))?
                    .renamed(&aliases)?;
                scope.set_cte(name, columns.clone());
                first = Some(columns);
            }
            let columns = self
                .statement(kind, query, &scope.beside(Vec::new()))?
                .renamed(&aliases)?;
            if first.is_some_and(|first| first != columns) {
                return Err(format!(
                    "the columns of the recursive query `{name}` could not be settled"
                ));
            }
            let adds_columns =
                object(cte, "/search_clause").is_some() || object(cte, "/cycle_clause").is_some();
            if adds_columns {
                columns.carries_no_mask()?;
            }
            scope.set_cte(name, columns);
        }
        Ok(())
    }

    fn select(&self, select: &Value, parent: &Scope<'_>) -> Checked<Columns> {
        let mut scope = Scope::inside(parent);
        self.with_clause(select, &mut scope)?;
        let rows = items(select, "/values_lists");
        let output =
            if let (Some(left), Some(right)) = (object(select, "/larg"), object(select, "/rarg")) {
                let left = self.select(left, &scope)?;
                let right = self.select(right, &scope)?;
                let is_union_all = is_kind(select, "/op", SetOperation::SetopUnion as i32)
                    && is_set(select, "/all");
                combined(left, &right, is_union_all)?
            } else if let Some(row) = rows.first() {
                self.walk(select.get("values_lists").unwrap_or(&Value::Null), &scope)?;
                let width = items(row, "/node/List/items").len();
                Columns::clean((1..=width).map(|index| format!("column{index}")).collect())
            } else {
                for item in items(select, "/from_clause") {
                    let found = self.read_from_item(item, &scope)?;
                    scope.add(found);
                }
                self.outputs(items(select, "/target_list"), &scope)?
            };
        for path in [
            "/where_clause",
            "/having_clause",
            "/window_clause",
            "/limit_offset",
            "/limit_count",
        ] {
            if let Some(clause) = select.pointer(path) {
                self.walk(clause, &scope)?;
            }
        }
        let distinct = items(select, "/distinct_clause");
        if distinct.iter().any(|item| tagged(item).is_none())
            && let Some(name) = output.masked_name()
        {
            return Err(misplaced(name, "DISTINCT compares its values"));
        }
        let keys = items(select, "/sort_clause")
            .iter()
            .chain(items(select, "/group_clause"))
            .chain(distinct);
        for key in keys {
            self.sort_key(key, &scope, &output)?;
        }
        Ok(output)
    }

    fn sort_key(&self, key: &Value, scope: &Scope<'_>, output: &Columns) -> Checked<()> {
        if let Some(inner) = object(key, "/node/SortBy/node") {
            return self.sort_key(inner, scope, output);
        }
        for path in ["/node/GroupingSet/content", "/node/RowExpr/args"] {
            for inner in items(key, path) {
                self.sort_key(inner, scope, output)?;
            }
        }
        if matches!(tagged(key), Some(("GroupingSet" | "RowExpr", _))) {
            return Ok(());
        }
        if let Some(position) = position(key) {
            let Some(name) = output.masked_name() else {
                return Ok(());
            };
            let is_plain = !output.is_open
                && position
                    .checked_sub(1)
                    .and_then(|index| output.named.get(index))
                    .is_some_and(|column| !column.is_masked);
            return if is_plain {
                Ok(())
            } else {
                Err(misplaced(name, MISPLACED))
            };
        }
        if let Some(column) = object(key, "/node/ColumnRef")
            && let [name] = strings(column, "/fields").as_slice()
            && !is_star(column)
        {
            let found = output.find(name);
            if found == Some(true) {
                return Err(misplaced(name, MISPLACED));
            }
            return match self.expression_column(&[name], scope) {
                Err(_) if found == Some(false) && !self.catalog.is_masked(name) => Ok(()),
                other => other,
            };
        }
        self.walk(key, scope)
    }

    fn outputs(&self, targets: &[Value], scope: &Scope<'_>) -> Checked<Columns> {
        let mut output = Columns::default();
        for target in targets {
            let Some(target) = object(target, "/node/ResTarget") else {
                return Err(not_a_column("an output column"));
            };
            let Some(value) = object(target, "/val") else {
                continue;
            };
            if let Some(column) = object(value, "/node/ColumnRef") {
                let fields = strings(column, "/fields");
                if is_star(column) {
                    let columns = match fields.as_slice() {
                        [] => &scope.star,
                        [alias] => &scope.range(None, alias)?.columns,
                        [schema, alias] => &scope.range(Some(schema), alias)?.columns,
                        _ => return Err(not_a_column(&fields.join("."))),
                    };
                    if columns.is_unreadable {
                        return Err(unreadable(&fields.join(".")));
                    }
                    output.append(columns.clone());
                    continue;
                }
                let is_masked = self.resolve(&fields, scope)?;
                let own = fields.last().copied().unwrap_or_default();
                let name = text(target, "/name").unwrap_or(own);
                if is_masked && name != own {
                    return Err(misplaced(own, "an alias gives it another name"));
                }
                output.named.push(Column {
                    name: name.to_owned(),
                    is_masked,
                });
                continue;
            }
            self.walk(value, scope)?;
            if let Some(last) = items(value, "/node/AIndirection/indirection").last()
                && object(last, "/node/AStar").is_some()
            {
                output.is_open = true;
                continue;
            }
            let column = match text(target, "/name") {
                Some(name) => Column {
                    name: name.to_owned(),
                    is_masked: false,
                },
                None => {
                    let name = output_name(value).unwrap_or_else(|| "?column?".to_owned());
                    Column {
                        is_masked: self.catalog.is_masked(&name),
                        name,
                    }
                }
            };
            output.named.push(column);
        }
        Ok(output)
    }

    fn read_from_item(&self, item: &Value, scope: &Scope<'_>) -> Checked<(Vec<Range>, Columns)> {
        let Some((kind, body)) = tagged(item) else {
            return Err(unreadable("FROM"));
        };
        let alias = text(body, "/alias/aliasname");
        let aliases = strings(body, "/alias/colnames");
        let mut range = match kind {
            "RangeVar" => {
                let name = text(body, "/relname").unwrap_or_default();
                let cte = scope
                    .cte(name)
                    .filter(|_| text(body, "/schemaname").is_none());
                match cte {
                    Some(columns) => Range::named(alias.unwrap_or(name), columns.clone()),
                    None => self
                        .target(item, "/node/RangeVar")
                        .ok_or_else(|| unreadable(name))?,
                }
            }
            "RangeSubselect" => {
                let query = body.get("subquery").and_then(tagged);
                let (kind, query) = query.ok_or_else(|| unreadable("a sub-select"))?;
                let columns = if is_set(body, "/lateral") {
                    self.statement(kind, query, scope)?
                } else {
                    self.statement(kind, query, &scope.beside(Vec::new()))?
                };
                Range {
                    schema: None,
                    alias: alias.map(str::to_owned),
                    columns,
                }
            }
            "JoinExpr" => return self.join(body, scope),
            "RangeTableSample" => {
                self.walk(body.get("args").unwrap_or(&Value::Null), scope)?;
                self.walk(body.get("repeatable").unwrap_or(&Value::Null), scope)?;
                let relation = body.get("relation").unwrap_or(&Value::Null);
                return self.read_from_item(relation, scope);
            }
            _ => {
                self.walk(body, scope)?;
                let function = items(body, "/functions")
                    .first()
                    .and_then(|list| items(list, "/node/List/items").first())
                    .and_then(output_name);
                Range {
                    schema: None,
                    alias: alias.map(str::to_owned).or(function),
                    columns: Columns::open(),
                }
            }
        };
        range.columns = range.columns.renamed(&aliases)?;
        let star = range.columns.clone();
        Ok((vec![range], star))
    }

    fn join(&self, join: &Value, scope: &Scope<'_>) -> Checked<(Vec<Range>, Columns)> {
        let side = |name: &str| join.get(name).unwrap_or(&Value::Null);
        let (mut ranges, left) = self.read_from_item(side("larg"), scope)?;
        let beside_left = scope.beside([scope.ranges.clone(), ranges.clone()].concat());
        let (right_ranges, right) = self.read_from_item(side("rarg"), &beside_left)?;
        ranges.extend(right_ranges);
        let mut shared = owned(&strings(join, "/using_clause"));
        if is_set(join, "/is_natural") {
            if left.is_open || right.is_open || left.is_unreadable || right.is_unreadable {
                return Err(
                    "NATURAL JOIN compares columns that could not be read; join ON named columns"
                        .to_owned(),
                );
            }
            let common = left.named.iter().map(|column| column.name.clone());
            shared = common.filter(|name| right.find(name).is_some()).collect();
        }
        for name in &shared {
            if left.find(name) == Some(true) || right.find(name) == Some(true) {
                return Err(misplaced(name, "a join compares its values"));
            }
        }
        if let Some(condition) = object(join, "/quals") {
            self.walk(condition, &scope.beside(ranges.clone()))?;
        }
        let mut star = Columns::clean(shared.clone());
        for mut columns in [left, right] {
            columns
                .named
                .retain(|column| !shared.contains(&column.name));
            star.append(columns);
        }
        if let Some(alias) = text(join, "/join_using_alias/aliasname") {
            ranges.push(Range::named(alias, Columns::clean(shared)));
        }
        if let Some(alias) = text(join, "/alias/aliasname") {
            star = star.renamed(&strings(join, "/alias/colnames"))?;
            ranges = vec![Range::named(alias, star.clone())];
        }
        Ok((ranges, star))
    }

    fn returning(&self, statement: &Value, scope: &Scope<'_>) -> Checked<Columns> {
        if !items(statement, "/returning_clause/options").is_empty() {
            return Err(ROW_IMAGES.to_owned());
        }
        self.outputs(items(statement, "/returning_clause/exprs"), scope)
    }

    fn insert(&self, insert: &Value, parent: &Scope<'_>) -> Checked<Columns> {
        let mut scope = Scope::inside(parent);
        self.with_clause(insert, &mut scope)?;
        if let Some((kind, source)) = insert.get("select_stmt").and_then(tagged) {
            self.statement(kind, source, &scope)?.carries_no_mask()?;
        }
        self.add_target(insert, &mut scope);
        self.walk(insert.get("cols").unwrap_or(&Value::Null), &scope)?;
        if let Some(conflict) = object(insert, "/on_conflict_clause") {
            let proposed = self
                .target(insert, "/relation")
                .map_or_else(Columns::unreadable, |target| target.columns);
            self.conflict(conflict, proposed, &scope)?;
        }
        self.returning(insert, &scope)
    }

    fn conflict(&self, conflict: &Value, proposed: Columns, scope: &Scope<'_>) -> Checked<()> {
        if let Some(target) = object(conflict, "/infer") {
            match plain_conflict_columns(target).filter(|_| self.allows_guess) {
                Some(names) => {
                    for name in names {
                        self.resolve(&[name], scope)?;
                    }
                }
                None => self.walk(target, scope)?,
            }
        }
        let mut ranges = scope.ranges.clone();
        ranges.push(Range::named("excluded", proposed));
        let action = scope.beside(ranges);
        for assignment in items(conflict, "/target_list") {
            let Some(target) = object(assignment, "/node/ResTarget") else {
                return Err(not_a_column("an assignment"));
            };
            self.walk(target.get("indirection").unwrap_or(&Value::Null), &action)?;
            let value = assigned_value(target);
            if !keeps_proposed_value(target, value) {
                self.walk(value, &action)?;
            }
        }
        if let Some(condition) = object(conflict, "/where_clause") {
            self.walk(condition, &action)?;
        }
        Ok(())
    }

    fn add_target(&self, statement: &Value, scope: &mut Scope<'_>) {
        if let Some(range) = self.target(statement, "/relation") {
            let star = range.columns.clone();
            scope.add((vec![range], star));
        }
    }

    fn change(&self, statement: &Value, parent: &Scope<'_>) -> Checked<Columns> {
        let mut scope = Scope::inside(parent);
        self.with_clause(statement, &mut scope)?;
        self.add_target(statement, &mut scope);
        let sources = items(statement, "/from_clause")
            .iter()
            .chain(items(statement, "/using_clause"));
        for item in sources {
            let found = self.read_from_item(item, &scope)?;
            scope.add(found);
        }
        self.walk(statement.get("target_list").unwrap_or(&Value::Null), &scope)?;
        if let Some(filter) = object(statement, "/where_clause") {
            self.filter(filter, &scope)?;
        }
        self.returning(statement, &scope)
    }

    fn filter(&self, node: &Value, scope: &Scope<'_>) -> Checked<()> {
        let and = pg_query::protobuf::BoolExprType::AndExpr as i32;
        if is_kind(node, "/node/BoolExpr/boolop", and) {
            return items(node, "/node/BoolExpr/args")
                .iter()
                .try_for_each(|part| self.filter(part, scope));
        }
        if self.allows_guess
            && is_kind(node, "/node/AExpr/kind", AExprKind::AexprOp as i32)
            && strings(node, "/node/AExpr/name") == ["="]
        {
            let side = |name: &str| node.pointer(&format!("/node/AExpr/{name}"));
            for (column, value) in [("lexpr", "rexpr"), ("rexpr", "lexpr")] {
                let column = side(column).and_then(|side| object(side, "/node/ColumnRef"));
                let is_plain = side(value)
                    .and_then(tagged)
                    .is_some_and(|(kind, _)| ["AConst", "ParamRef"].contains(&kind));
                if let Some(column) = column
                    && is_plain
                    && !is_star(column)
                {
                    return self.resolve(&strings(column, "/fields"), scope).map(|_| ());
                }
            }
        }
        self.walk(node, scope)
    }

    fn merge(&self, merge: &Value, parent: &Scope<'_>) -> Checked<Columns> {
        let mut scope = Scope::inside(parent);
        self.with_clause(merge, &mut scope)?;
        let source = merge.get("source_relation").unwrap_or(&Value::Null);
        let found = self.read_from_item(source, &scope)?;
        scope.add(found);
        self.add_target(merge, &mut scope);
        for part in ["join_condition", "merge_when_clauses"] {
            self.walk(merge.get(part).unwrap_or(&Value::Null), &scope)?;
        }
        self.returning(merge, &scope)
    }
}

fn plain_conflict_columns(target: &Value) -> Option<Vec<&str>> {
    if object(target, "/where_clause").is_some() {
        return None;
    }
    items(target, "/index_elems")
        .iter()
        .map(|item| {
            let element = object(item, "/node/IndexElem")?;
            let is_plain = object(element, "/expr").is_none()
                && ["/collation", "/opclass", "/opclassopts"]
                    .iter()
                    .all(|path| items(element, path).is_empty());
            text(element, "/name").filter(|_| is_plain)
        })
        .collect()
}

fn assigned_value(target: &Value) -> &Value {
    let value = target.get("val").unwrap_or(&Value::Null);
    object(value, "/node/MultiAssignRef")
        .and_then(|part| {
            let number = usize::try_from(part.get("colno")?.as_u64()?).ok()?;
            items(part, "/source/node/RowExpr/args").get(number.checked_sub(1)?)
        })
        .unwrap_or(value)
}

fn keeps_proposed_value(target: &Value, value: &Value) -> bool {
    items(target, "/indirection").is_empty()
        && text(target, "/name")
            .zip(object(value, "/node/ColumnRef"))
            .is_some_and(|(name, column)| {
                !is_star(column) && strings(column, "/fields") == ["excluded", name]
            })
}

fn unreadable(name: &str) -> String {
    format!(
        "the columns of `{name}` could not be resolved, so it counts as masked; it does not exist, or its definition hides which column is masked"
    )
}

fn position(key: &Value) -> Option<usize> {
    let constant = object(key, "/node/AConst")?;
    let number = constant.pointer("/val/Ival/ival")?.as_i64()?;
    usize::try_from(number).ok()
}

fn combined(mut left: Columns, right: &Columns, is_union_all: bool) -> Checked<Columns> {
    let masked = left.masked_name().or_else(|| right.masked_name());
    let Some(name) = masked.map(str::to_owned) else {
        left.is_open |= right.is_open;
        left.is_unreadable |= right.is_unreadable;
        return Ok(left);
    };
    if !is_union_all {
        return Err(misplaced(
            &name,
            "UNION without ALL, INTERSECT, and EXCEPT compare its values",
        ));
    }
    let is_matched =
        !left.is_open
            && !right.is_open
            && left.named.len() == right.named.len()
            && left.named.iter().zip(&right.named).all(|(left, right)| {
                left.name == right.name || !(left.is_masked || right.is_masked)
            });
    if !is_matched {
        return Err(misplaced(
            &name,
            "every branch of a UNION ALL must give it the same name at the same position",
        ));
    }
    for (left, right) in left.named.iter_mut().zip(&right.named) {
        left.is_masked |= right.is_masked;
    }
    Ok(left)
}

fn resolve_unqualified(name: &str, scope: &Scope<'_>) -> Checked<bool> {
    let mut is_open = false;
    for level in scope.levels() {
        let mut found = None;
        for range in &level.ranges {
            if range.columns.is_unreadable {
                return Err(unreadable(range.alias.as_deref().unwrap_or("a sub-select")));
            }
            is_open |= range.columns.is_open;
            if let Some(is_masked) = range.columns.find(name) {
                found = Some(found.unwrap_or(false) || is_masked);
            }
        }
        match found {
            Some(true) => return Ok(true),
            Some(false) if !is_open => return Ok(false),
            Some(false) => {}
            None => continue,
        }
        let is_masked_outside = level.levels().skip(1).any(|outer| {
            outer
                .ranges
                .iter()
                .any(|range| range.columns.find(name) == Some(true))
        });
        return Ok(is_masked_outside);
    }
    if NAMES_OF_ONE_ROW.contains(&name) {
        return Ok(false);
    }
    let is_row = scope.levels().flat_map(|level| &level.ranges).any(|range| {
        range.alias.as_deref() == Some(name)
            && (!range.columns.is_open || range.columns.masked_name().is_some())
    });
    if is_open && !is_row {
        return Ok(false);
    }
    Err(not_a_column(name))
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
                {"schema": "app", "name": "emails", "columns": ["email"]},
                {"schema": "app", "name": "twins", "columns": ["id", "email"]},
                {"schema": "pg_temp", "name": "twins", "columns": ["id", "email"]},
                {"schema": "app", "name": "guesses", "columns": ["email"]},
                {"schema": "app", "name": "archive", "columns": ["id", "email"]},
                {"schema": "app", "name": "status", "columns": ["id", "status"]},
                {"schema": "app", "name": "channels", "columns": ["id", "kind"]},
                {"schema": "app", "name": "orders", "columns": ["id", "user_id", "total"]},
                {"schema": "app", "name": "contacts", "columns": ["id", "e"],
                 "definition": " SELECT id,\n    email AS e\n   FROM users;"},
                {"schema": "app", "name": "people", "columns": ["id", "email"],
                 "definition": " SELECT id,\n    email\n   FROM users;"},
                {"schema": "app", "name": "nested", "columns": ["id", "doc"],
                 "definition": " SELECT id,\n    to_jsonb(p.*) AS doc\n   FROM people p;"},
                {"schema": "app", "name": "renamed", "columns": ["id", "e"],
                 "definition": " SELECT id,\n    email\n   FROM users;"},
                {"schema": "app", "name": "waiting", "columns": ["query"],
                 "definition": " SELECT query\n   FROM pg_stat_activity;"},
                {"schema": "information_schema", "name": "columns",
                 "columns": ["table_name", "column_name"]},
                {"schema": "pg_catalog", "name": "pg_class", "columns": ["oid", "relname"]}
            ],
            "routines": [
                {"schema": "app", "name": "leak", "language": "sql", "arguments": ["a", "b"],
                 "source": "SELECT id, email FROM app.users"},
                {"schema": "app", "name": "user_count", "language": "sql", "arguments": ["least"],
                 "source": "SELECT count(*) FROM app.users WHERE id > least"},
                {"schema": "app", "name": "atomic_leak", "language": "sql",
                 "source": "BEGIN ATOMIC\n SELECT users.email FROM app.users;\nEND"},
                {"schema": "app", "name": "calls_leak", "language": "sql",
                 "source": "SELECT b FROM app.leak()"},
                {"schema": "app", "name": "whole_order", "language": "plpgsql",
                 "source": "BEGIN RETURN (SELECT string_agg(email, ',') FROM app.users); END"},
                {"schema": "app", "name": "dynamic", "language": "plpgsql",
                 "source": "BEGIN RETURN QUERY EXECUTE 'SELECT em' || 'ail FROM app.users'; END"},
                {"schema": "app", "name": "total_of", "language": "plpgsql",
                 "source": "BEGIN RETURN price * amount; END"},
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

    fn check(sql: &str) -> Checked<bool> {
        let tree = parse(sql).unwrap_or_else(|| panic!("{sql} does not parse"));
        catalog().check(&tree)
    }

    fn refused(statements: &[&str]) {
        for sql in statements {
            assert!(check(sql).is_err(), "{sql} was let through");
        }
    }

    fn allowed(statements: &[&str]) {
        for sql in statements {
            if let Err(reason) = check(sql) {
                panic!("{sql} was refused: {reason}");
            }
        }
    }

    #[test]
    fn a_plan_never_measures_a_masked_condition() {
        refused(&[
            "EXPLAIN (ANALYZE) SELECT 1 FROM app.users WHERE id = 1 AND (email || 'x')::int = 0",
            "EXPLAIN SELECT 1 FROM app.users WHERE email < 'm'",
            "EXPLAIN SELECT 1 FROM app.users WHERE email = 'guess'",
            "EXPLAIN UPDATE app.users SET note = 'x' WHERE email = 'guess'",
            "EXPLAIN (ANALYZE) DELETE FROM app.users WHERE email = 'guess'",
        ]);
        allowed(&[
            "EXPLAIN SELECT id, email FROM app.users WHERE id = 1",
            "EXPLAIN (ANALYZE) UPDATE app.users SET note = 'x' WHERE id = 1",
        ]);
    }

    #[test]
    fn dot_notation_is_not_read_as_a_column() {
        refused(&[
            "SELECT u.to_jsonb FROM app.users u",
            "SELECT u.row_to_json FROM app.users u",
            "SELECT users.to_jsonb FROM app.users",
            "SELECT app.users.to_jsonb FROM app.users",
            "SELECT (u).to_jsonb FROM app.users u",
            "COPY (SELECT u.to_jsonb FROM app.users u) TO STDOUT",
            "CREATE VIEW app.v AS SELECT u.to_jsonb AS doc FROM app.users u",
            "INSERT INTO app.log (note) SELECT u.to_jsonb FROM app.users u",
            "SELECT s.to_jsonb FROM (SELECT * FROM app.users, generate_series(1, 2)) s",
        ]);
        allowed(&[
            "SELECT u.id FROM app.users u",
            "SELECT u.ctid, u.id FROM app.users u",
        ]);
    }

    #[test]
    fn a_star_in_a_value_sub_select_is_refused() {
        refused(&[
            "UPDATE app.t SET (a, b, c) = (SELECT * FROM app.users WHERE id = 1) WHERE id = 1 RETURNING b",
            "SELECT (1, 'm', NULL) < (SELECT * FROM app.users WHERE id = 1) AS hit",
            "SELECT (1, 'a@b.c', NULL) IN (SELECT * FROM app.users) AS hit",
            "SELECT (SELECT * FROM app.emails LIMIT 1) AS v",
            "SELECT ARRAY(SELECT * FROM app.emails) AS v",
        ]);
        allowed(&["SELECT id FROM app.t WHERE EXISTS (SELECT * FROM app.users)"]);
    }

    #[test]
    fn a_write_cannot_rename_a_masked_column_inside_itself() {
        refused(&[
            "INSERT INTO app.log (note) SELECT s.b FROM (SELECT id, email FROM app.users) AS s(a, b) RETURNING note",
            "WITH d(a, b) AS (SELECT id, email FROM app.users) INSERT INTO app.log (note) SELECT b FROM d RETURNING note",
            "INSERT INTO app.log (note) SELECT s.x FROM (SELECT 'q' AS x UNION ALL SELECT email FROM app.users) s RETURNING note",
            "WITH d AS (UPDATE app.users SET note = note WHERE id = 1 RETURNING email AS e) INSERT INTO app.log (note) SELECT e FROM d RETURNING note",
            "CREATE VIEW app.v AS SELECT 'q' AS x UNION ALL SELECT email FROM app.users",
            "CREATE TABLE app.v AS SELECT 'q' AS x UNION ALL SELECT email FROM app.users",
        ]);
    }

    #[test]
    fn a_write_filter_compares_a_masked_column_only_with_a_literal() {
        refused(&[
            "DELETE FROM app.users WHERE id = 1 AND (email || 'x')::int = 0",
            "UPDATE app.users SET note = 'x' WHERE email LIKE 'a%'",
            "UPDATE app.users SET note = 'x' WHERE email > 'm'",
            "UPDATE app.users SET note = 'x' WHERE lower(email) = 'y'",
            "UPDATE app.users SET note = 'x' WHERE email = lower('Y')",
            "UPDATE app.users SET note = 'x' WHERE email = 'y'::text",
            "UPDATE app.users SET note = 'x' WHERE id = 1 OR email = 'y'",
            "UPDATE app.users SET note = 'x' WHERE NOT email = 'y'",
            "UPDATE app.users SET note = 'x' WHERE email IN ('y', 'z')",
            "UPDATE app.users SET note = 'x' WHERE email = note",
            "UPDATE app.users SET note = 'x' WHERE email OPERATOR(app.=) 'y'",
            "CREATE INDEX i ON app.users (((email || 'x')::int))",
            "ALTER TABLE app.users ADD CHECK ((email || 'x')::int = 0)",
            "ALTER TABLE app.users ALTER COLUMN email TYPE int USING (email || 'x')::int",
        ]);
        allowed(&[
            "UPDATE app.users SET email = 'x' WHERE email = 'y' RETURNING id, email",
            "DELETE FROM app.users WHERE email = $1 AND id > 3 AND note = 'x'",
            "DELETE FROM app.users AS u WHERE 'x' = u.email",
        ]);
    }

    #[test]
    fn a_new_routine_cannot_carry_a_masked_column() {
        let sql = |body: &str| {
            format!(
                "CREATE FUNCTION app.f() RETURNS TABLE(a int, b text, c text) LANGUAGE sql AS $f${body}$f$"
            )
        };
        let procedural = |body: &str| {
            format!("CREATE FUNCTION app.f() RETURNS trigger LANGUAGE plpgsql AS $f${body}$f$")
        };
        for statement in [
            sql("SELECT * FROM app.users"),
            sql("SELECT to_jsonb(u) FROM app.users u"),
            sql("SELECT id, email FROM app.users"),
            sql("SELECT 1; SELECT id, email FROM app.users"),
            sql("SELECT query_to_xml('SELECT * FROM app.users', true, false, '')"),
            sql("SELECT e FROM app.contacts"),
            sql("SELECT not valid sql ("),
            procedural("BEGIN RETURN QUERY EXECUTE 'SELECT em' || 'ail FROM app.users'; END"),
            procedural("BEGIN RETURN QUERY SELECT * FROM app.orders; END"),
            procedural("BEGIN RETURN QUERY SELECT DISTINCT ON (id) * FROM app.orders; END"),
            procedural("DECLARE r record; BEGIN RETURN NEW; END"),
            procedural("DECLARE r app.orders%ROWTYPE; BEGIN RETURN NEW; END"),
            procedural("BEGIN INSERT INTO app.log (note) VALUES (to_jsonb(NEW)::text); RETURN NEW; END"),
            procedural("BEGIN NEW.email := lower(NEW.\"email\"); RETURN NEW; END"),
            procedural("BEGIN PERFORM id FROM app.users; RETURN NEW; END"),
            procedural("BEGIN PERFORM app.leak(); RETURN NEW; END"),
            procedural("BEGIN PERFORM U&\"em\\0061il\"; RETURN NEW; END"),
            "CREATE FUNCTION app.f() RETURNS text LANGUAGE sql BEGIN ATOMIC SELECT email FROM app.users; END".to_owned(),
            "CREATE FUNCTION app.f() RETURNS text LANGUAGE plpython3u AS 'return 1'".to_owned(),
        ] {
            assert!(check(&statement).is_err(), "{statement} was let through");
        }
        for statement in [
            sql("SELECT 1, 'email', 'x'"),
            sql("SELECT id, note, 'x' FROM app.users"),
            procedural("BEGIN -- email\n NEW.total := NEW.price * NEW.amount; RETURN NEW; END"),
            procedural("DECLARE n int; BEGIN SELECT count(*) INTO n FROM app.orders; RETURN OLD; END"),
            "CREATE FUNCTION app.f(floor int) RETURNS bigint LANGUAGE sql AS 'SELECT count(*) FROM app.users WHERE id > floor AND id < $1'".to_owned(),
        ] {
            allowed(&[&statement]);
        }
    }

    #[test]
    fn a_view_or_routine_from_before_the_rule_counts_as_masked() {
        refused(&[
            "SELECT e FROM app.contacts",
            "SELECT * FROM app.contacts",
            "SELECT e FROM app.renamed",
            "SELECT doc FROM app.nested",
            "SELECT query FROM app.waiting",
            "SELECT lower(email) FROM app.people",
            "SELECT b FROM app.leak()",
            "SELECT app.calls_leak()",
            "SELECT * FROM database.app.leak()",
            "WITH a AS (SELECT to_jsonb(t) AS doc FROM twins t), twins AS (SELECT 1 AS id) SELECT doc FROM a",
            "SELECT atomic_leak()",
            "SELECT app.whole_order()",
            "SELECT app.dynamic()",
            "SELECT app.elsewhere()",
            "SELECT app.scripted()",
            "SELECT o.whole_order FROM app.orders o",
            "SELECT (o).whole_order FROM app.orders o",
            "SELECT x.whole_order FROM unnest(ARRAY[1]) AS x",
            "CALL app.leak()",
            "CREATE TRIGGER g BEFORE UPDATE ON app.orders FOR EACH ROW EXECUTE FUNCTION app.dynamic()",
        ]);
        allowed(&[
            "SELECT id, email FROM app.people",
            "SELECT app.user_count(1)",
            "SELECT app.fib(5), app.digest(note), app.total_of() FROM app.log",
        ]);
        assert_eq!(check("SELECT app.user_count(1)"), Ok(true));
        assert_eq!(check("SELECT app.fib(5)"), Ok(false));
    }

    #[test]
    fn a_masked_column_is_never_sorted_grouped_or_joined() {
        refused(&[
            "SELECT id, email FROM app.users ORDER BY 2",
            "SELECT * FROM app.users ORDER BY 2",
            "SELECT id, email FROM app.users ORDER BY email",
            "SELECT id, email FROM app.users ORDER BY id, email DESC",
            "SELECT 'x' AS email, count(*) FROM app.users GROUP BY email",
            "SELECT email, count(*) FROM app.users GROUP BY 1",
            "SELECT email, count(*) FROM app.users GROUP BY ROLLUP (1)",
            "SELECT email, count(*) FROM app.users GROUP BY (1, 1)",
            "SELECT DISTINCT ON (1) email FROM app.users",
            "SELECT DISTINCT email FROM app.users",
            "SELECT id, row_number() OVER (ORDER BY email) AS n FROM app.users",
            "SELECT id, rank() OVER w AS n FROM app.users WINDOW w AS (PARTITION BY email)",
            "SELECT email, rank() OVER (ORDER BY 1) AS n FROM app.users",
            "SELECT u.id FROM app.users u NATURAL JOIN app.guesses",
            "SELECT u.id FROM app.users u JOIN app.guesses g USING (email)",
            "SELECT u.id FROM app.users u JOIN app.guesses g ON g.email = u.email",
            "SELECT email FROM app.users INTERSECT SELECT 'a@b.c' AS email",
            "SELECT email FROM app.users UNION SELECT 'a@b.c' AS email",
        ]);
        allowed(&[
            "SELECT * FROM app.users ORDER BY 1",
            "SELECT id, email FROM app.users ORDER BY id DESC, 1 LIMIT 5",
            "SELECT lower(note) AS n, count(*) FROM app.users GROUP BY n ORDER BY n, 2",
            "SELECT u.id, o.total FROM app.users u JOIN app.orders o ON o.user_id = u.id",
            "SELECT * FROM app.users u JOIN app.log l USING (id)",
            "SELECT id, rank() OVER (PARTITION BY note ORDER BY id) AS n FROM app.users",
        ]);
    }

    #[test]
    fn the_views_with_statement_text_and_statistics_name_the_tool_to_use() {
        for (sql, tool) in [
            ("SELECT query FROM pg_stat_activity", "pg_activity"),
            (
                "SELECT query FROM pg_catalog.pg_stat_activity",
                "pg_activity",
            ),
            (
                "SELECT query FROM pg_stat_get_activity(NULL)",
                "pg_activity",
            ),
            (
                "SELECT x.pg_stat_get_backend_activity FROM unnest(ARRAY[7]) AS x",
                "pg_activity",
            ),
            (
                "SELECT statement FROM pg_prepared_statements",
                "pg_activity",
            ),
            ("SELECT statement FROM pg_cursors", "pg_activity"),
            ("SELECT query FROM pg_stat_statements", "pg_top_queries"),
            (
                "SELECT most_common_vals FROM pg_catalog.pg_stats",
                "pg_describe",
            ),
            ("SELECT stavalues1 FROM pg_statistic", "pg_describe"),
            ("SELECT * FROM pg_stats_ext", "pg_describe"),
            ("SELECT get_raw_page('app.users', 0)", "pg_sample"),
        ] {
            let reason = check(sql).unwrap_err();
            assert!(
                reason.contains(&format!("use {tool} instead")),
                "{sql}: {reason}"
            );
        }
    }

    #[test]
    fn ordinary_query_a_a_table_that_holds_a_column_of_its_own_name() {
        allowed(&[
            "INSERT INTO \"app\".\"status\" (\"id\", \"status\") SELECT source.\"id\", source.\"status\" FROM jsonb_populate_recordset(NULL::\"app\".\"status\", '[]'::jsonb) AS source RETURNING \"status\"",
            "UPDATE \"app\".\"status\" SET (\"status\") = (SELECT source.\"status\" FROM jsonb_populate_record(NULL::\"app\".\"status\", '{}'::jsonb) AS source) WHERE id = 1",
        ]);
    }

    #[test]
    fn ordinary_queries_b_c_d_a_literal_that_equals_the_name_of_a_rule() {
        allowed(&[
            "SELECT id FROM app.channels WHERE kind = 'email'",
            "INSERT INTO app.channels (kind) VALUES ('email')",
            "UPDATE app.channels SET kind = 'email' WHERE id = 1",
            "SELECT table_name FROM information_schema.columns WHERE column_name = 'email'",
        ]);
        assert_eq!(
            check("INSERT INTO app.channels (kind) VALUES ('email')"),
            Ok(false)
        );
    }

    #[test]
    fn ordinary_queries_e_and_g_a_table_without_a_masked_column() {
        allowed(&[
            "SELECT status FROM app.status",
            "SELECT to_jsonb(o) FROM app.orders o",
            "SELECT o.to_jsonb FROM app.orders o FOR UPDATE OF o",
            "SELECT * FROM app.orders AS o(x, y, z) ORDER BY 2",
            "SELECT id FROM app.orders UNION SELECT id FROM app.log",
            "INSERT INTO app.t (id) VALUES (1) RETURNING id, now()",
            "WITH unknown AS (SELECT 1 AS id) SELECT u.to_jsonb FROM unknown u",
        ]);
    }

    #[test]
    fn ordinary_query_f_a_name_that_stays_the_same_up_to_the_outermost_output() {
        allowed(&[
            "WITH a AS (SELECT id, email FROM app.users) SELECT id, email FROM a",
            "SELECT id, email FROM app.users UNION ALL SELECT id, email FROM app.archive",
            "SELECT s.email FROM (SELECT * FROM app.users) s",
            "WITH d AS (DELETE FROM app.users WHERE id = 1 RETURNING *) SELECT id, email FROM d",
            "WITH RECURSIVE r AS (SELECT id, email FROM app.users WHERE id = 1 UNION ALL SELECT u.id, u.email FROM app.users u JOIN r ON u.id = r.id + 1) SELECT id, email FROM r",
        ]);
    }

    #[test]
    fn a_read_that_hides_a_masked_column_is_refused() {
        refused(&[
            "SELECT u FROM app.users u",
            "SELECT to_jsonb(users) FROM app.users",
            "SELECT json_agg(app.users) FROM app.users",
            "SELECT to_jsonb(u.*) FROM app.users u",
            "SELECT ROW(u.*) FROM app.users u",
            "SELECT * FROM app.users AS u(a, b)",
            "SELECT * FROM (SELECT * FROM app.users) AS s(a, b)",
            "WITH c(a, b) AS (SELECT * FROM app.users) SELECT b FROM c",
            "SELECT 1 AS id, 'x' AS note UNION ALL SELECT * FROM app.users",
            "SELECT email AS contact FROM app.users",
            "SELECT * FROM (SELECT email AS contact FROM app.users) s",
            "SELECT (users).email AS contact FROM app.users",
            "SELECT email::text FROM app.users",
            "SELECT count(*) FROM app.users WHERE email LIKE 'a%'",
            "SELECT count(*) FROM app.users WHERE email = 'a@b.c'",
            "SELECT id FROM app.users LIMIT (SELECT length(email) FROM app.users LIMIT 1)",
            "SELECT o.id, (SELECT email FROM app.users u WHERE u.id = o.user_id) AS email FROM app.orders o",
            "SELECT l.v FROM app.users u, LATERAL (VALUES (u.email)) AS l(v)",
            "SELECT l.v FROM app.users u, LATERAL unnest(ARRAY[u.email]) AS l(v)",
            "SELECT (SELECT s.v FROM jsonb_to_record('{}') AS u(email text), (SELECT u.email AS v) AS s) FROM app.users u",
            "SELECT (SELECT 1 FROM app.orders o JOIN app.log l ON email = 'a') AS hit FROM app.users",
            "WITH RECURSIVE a AS (SELECT to_jsonb(orders) AS doc FROM orders), orders AS (SELECT id, email FROM app.users) SELECT doc FROM a",
            "WITH RECURSIVE r AS (SELECT id, email FROM app.users UNION ALL SELECT id, email FROM r) SEARCH DEPTH FIRST BY id SET path SELECT path FROM r",
            "SELECT id FROM app.missing",
            "SELECT (SELECT lower(email) FROM generate_series(1, 1) g) AS v FROM app.users",
            "SELECT (SELECT to_jsonb(u) FROM generate_series(1, 1) g) AS v FROM app.users u",
            "SELECT count(DISTINCT email) FROM app.users",
            "SELECT count(*) FROM app.users GROUP BY users.*",
            "SELECT j.to_jsonb FROM (app.users u JOIN app.log l ON l.id = u.id) AS j",
            "SELECT id FROM app.users WHERE email IS NULL",
        ]);
    }

    #[test]
    fn a_write_keeps_a_masked_value_where_it_is() {
        refused(&[
            "UPDATE app.users SET note = email WHERE id = 1",
            "UPDATE app.users SET email = lower(email) WHERE id = 1",
            "UPDATE app.users SET (id, note) = (SELECT 1, email) WHERE id = 1",
            "UPDATE app.log SET note = u.email FROM app.users u WHERE u.id = log.id",
            "UPDATE app.users SET note = 'x' WHERE id = 1 RETURNING upper(email)",
            "UPDATE app.users SET note = 'x' WHERE id = 1 RETURNING email AS e",
            "DELETE FROM app.users u WHERE id = 1 RETURNING to_jsonb(u)",
            "INSERT INTO app.log SELECT id, email FROM app.users",
            "INSERT INTO app.archive (id, email) SELECT id, email FROM app.users",
            "INSERT INTO app.log TABLE app.users",
            "INSERT INTO app.log (note) VALUES ((SELECT email FROM app.users LIMIT 1))",
            "INSERT INTO app.archive (id) VALUES (1) ON CONFLICT (id) DO UPDATE SET id = length(archive.email)",
            "MERGE INTO app.log AS l USING app.users AS u ON l.id = u.id WHEN MATCHED THEN UPDATE SET note = u.email",
            "MERGE INTO app.log AS l USING app.users AS u ON l.id = u.id WHEN NOT MATCHED THEN INSERT (id, note) VALUES (u.id, u.email)",
            "MERGE INTO app.users AS u USING app.log AS l ON l.note = u.email WHEN MATCHED THEN DELETE",
            "SELECT email INTO app.copy FROM app.users",
            "COPY app.users TO STDOUT",
            "COPY app.users (id, email) TO STDOUT",
            "COPY (SELECT email FROM app.users) TO STDOUT",
        ]);
        allowed(&[
            "INSERT INTO app.users (id, email) VALUES (1, 'x'), (2, 'y') RETURNING id, email",
            "INSERT INTO app.log (id) SELECT id FROM app.users WHERE note = 'x'",
            "INSERT INTO app.users (\"email\", \"note\") SELECT source.\"email\", source.\"note\" FROM jsonb_populate_recordset(NULL::app.users, '[]'::jsonb) AS source ON CONFLICT (\"id\") DO UPDATE SET \"email\" = EXCLUDED.\"email\" RETURNING \"note\"",
            "UPDATE \"app\".\"users\" SET (\"email\", \"note\") = (SELECT source.\"email\", source.\"note\" FROM jsonb_populate_record(NULL::\"app\".\"users\", '{}'::jsonb) AS source) WHERE id = 1 RETURNING \"note\"",
            "MERGE INTO app.users AS target USING (SELECT given.item AS ownpg_given, populated.email, populated.id FROM jsonb_array_elements('[]'::jsonb) AS given(item), jsonb_populate_record(NULL::app.users, given.item) AS populated) AS source ON target.id = source.id WHEN MATCHED THEN UPDATE SET email = source.email WHEN NOT MATCHED THEN INSERT (email, id) VALUES (source.email, source.id) RETURNING target.id",
            "COPY app.users (id, note) TO STDOUT",
            "COPY app.users (id, email) FROM STDIN",
            "TRUNCATE app.users",
        ]);
    }

    #[test]
    fn an_upsert_may_name_a_masked_column_as_its_conflict_target() {
        let upsert = |clause: &str| {
            format!(
                "INSERT INTO app.users (id, email, note) VALUES (1, 'x', 'n') ON CONFLICT {clause}"
            )
        };
        for clause in [
            "(email) DO NOTHING",
            "(id, email) DO NOTHING",
            "(email) DO NOTHING RETURNING id, email",
            "(email) DO UPDATE SET note = 'x'",
            "(email) DO UPDATE SET email = 'y', note = $1",
            "(email) DO UPDATE SET note = EXCLUDED.note RETURNING id, email",
            "(email) DO UPDATE SET note = users.note || EXCLUDED.note",
            "(email) DO UPDATE SET email = EXCLUDED.email, note = EXCLUDED.note",
            "(email) DO UPDATE SET (email, note) = (EXCLUDED.email, EXCLUDED.note)",
            "(email) DO UPDATE SET (email, note) = ROW (EXCLUDED.email, 'x')",
            "(email) DO UPDATE SET note = 'x' WHERE users.id > 5 AND EXCLUDED.note <> 'n'",
            "(id) WHERE id > 5 DO NOTHING",
            "(lower(note)) DO NOTHING",
            "ON CONSTRAINT users_email_key DO NOTHING",
        ] {
            allowed(&[&upsert(clause)]);
        }
        for clause in [
            "(lower(email)) DO NOTHING",
            "((email || 'x')) DO NOTHING",
            "(id, lower(email)) DO NOTHING",
            "(email COLLATE \"C\") DO NOTHING",
            "(email text_pattern_ops) DO NOTHING",
            "(email) WHERE email > 'm' DO NOTHING",
            "(email) WHERE id > 5 DO NOTHING",
            "(id) WHERE email = 'x' DO NOTHING",
            "(unknown) DO NOTHING",
            "(email) DO UPDATE SET note = 'x' WHERE users.email = 'y'",
            "(email) DO UPDATE SET note = 'x' WHERE users.email > 'm'",
            "(email) DO UPDATE SET note = 'x' WHERE EXCLUDED.email <> users.email",
            "(email) DO UPDATE SET note = users.email",
            "(email) DO UPDATE SET note = EXCLUDED.email",
            "(email) DO UPDATE SET note = lower(EXCLUDED.email)",
            "(email) DO UPDATE SET note = to_jsonb(EXCLUDED)::text",
            "(email) DO UPDATE SET note = EXCLUDED.to_jsonb",
            "(email) DO UPDATE SET email = users.email",
            "(email) DO UPDATE SET email = lower(users.email)",
            "(email) DO UPDATE SET (email, note) = (EXCLUDED.note, EXCLUDED.email)",
            "(email) DO UPDATE SET (id, note) = (SELECT u.id, u.email FROM app.users u LIMIT 1)",
            "(email) DO UPDATE SET note = CASE WHEN users.email = 'y' THEN 'a' ELSE 'b' END",
            "(email) DO UPDATE SET note = 'x' RETURNING lower(email)",
        ] {
            refused(&[&upsert(clause)]);
        }
        refused(&[
            "INSERT INTO app.users (email) SELECT email FROM app.archive ON CONFLICT (email) DO NOTHING",
            "INSERT INTO app.missing (email) VALUES ('x') ON CONFLICT (email) DO NOTHING",
            "EXPLAIN INSERT INTO app.users (email) VALUES ('x') ON CONFLICT (email) DO NOTHING",
            "EXPLAIN (ANALYZE) INSERT INTO app.users (email) VALUES ('x') ON CONFLICT (email) DO NOTHING",
        ]);
        allowed(&[
            "EXPLAIN INSERT INTO app.users (id, email) VALUES (1, 'x') ON CONFLICT (id) DO NOTHING",
        ]);
    }

    #[test]
    fn the_structured_upserts_follow_the_rule_of_the_conflict_target() {
        let source = "INSERT INTO \"app\".\"users\" (\"email\", \"note\") SELECT source.\"email\", source.\"note\" FROM jsonb_populate_recordset(NULL::\"app\".\"users\", '[]'::jsonb) AS source ON CONFLICT";
        for clause in [
            "(\"email\") DO NOTHING RETURNING *",
            "(\"email\") DO UPDATE SET \"note\" = EXCLUDED.\"note\" RETURNING *",
            "(\"email\") DO UPDATE SET \"email\" = EXCLUDED.\"email\", \"note\" = EXCLUDED.\"note\"",
        ] {
            allowed(&[&format!("{source} {clause}")]);
        }
        refused(&[
            "MERGE INTO app.users AS target USING (SELECT given.item AS ownpg_given, populated.email, populated.note FROM jsonb_array_elements('[]'::jsonb) AS given(item), jsonb_populate_record(NULL::app.users, given.item) AS populated) AS source ON target.email = source.email WHEN MATCHED THEN UPDATE SET note = source.note",
        ]);
    }

    #[test]
    fn a_definition_never_uses_a_masked_column() {
        refused(&[
            "CREATE VIEW app.v AS SELECT id, email FROM app.users",
            "CREATE VIEW app.v (id, e) AS SELECT id, email FROM app.users",
            "CREATE TABLE app.copy AS SELECT * FROM app.users",
            "CREATE MATERIALIZED VIEW app.copy AS SELECT upper(email) FROM app.users",
            "CREATE TABLE app.n (email text, note text GENERATED ALWAYS AS (lower(email)) STORED)",
            "CREATE TABLE app.n (email text CHECK (email <> ''))",
            "CREATE TABLE app.n (g text REFERENCES app.users (email))",
            "ALTER TABLE app.users ADD COLUMN copy text GENERATED ALWAYS AS (email) STORED",
            "ALTER TABLE app.users ALTER COLUMN note TYPE text USING email",
            "ALTER TABLE app.users ADD UNIQUE (email)",
            "ALTER TABLE app.users RENAME COLUMN email TO mail",
            "ALTER TABLE app.users RENAME TO people_2",
            "ALTER VIEW app.contacts RENAME TO people_2",
            "ALTER FUNCTION app.leak() RENAME TO helper",
            "CREATE INDEX i ON app.users (email)",
            "CREATE INDEX i ON app.users (id) WHERE email > 'm'",
            "CREATE STATISTICS s ON id, email FROM app.users",
            "CREATE POLICY p ON app.users USING (email = current_user)",
            "CREATE TRIGGER g BEFORE UPDATE OF email ON app.users FOR EACH ROW EXECUTE FUNCTION app.digest()",
            "CREATE TRIGGER g BEFORE UPDATE ON app.users FOR EACH ROW WHEN (OLD.email <> NEW.email) EXECUTE FUNCTION app.digest()",
            "CREATE TRIGGER g BEFORE UPDATE ON app.users FOR EACH ROW WHEN (OLD.* IS DISTINCT FROM NEW.*) EXECUTE FUNCTION app.digest()",
            "CREATE PUBLICATION p FOR TABLE app.users WHERE (email = 'x')",
        ]);
        allowed(&[
            "CREATE TABLE app.n (id int PRIMARY KEY, email text NOT NULL, CHECK (id > 0))",
            "CREATE TABLE app.n (id int REFERENCES app.users (id), CHECK (id > 0))",
            "CREATE VIEW app.v AS SELECT id, note FROM app.users",
            "ALTER TABLE app.users ADD COLUMN age int CHECK (age > 0)",
            "ALTER TABLE app.users RENAME COLUMN note TO remark",
            "CREATE INDEX i ON app.users (lower(note), id) WHERE id > 5",
            "CREATE POLICY p ON app.users USING (note = current_user)",
            "CREATE TRIGGER g BEFORE UPDATE ON app.users FOR EACH ROW WHEN (OLD.note <> NEW.note) EXECUTE FUNCTION app.digest()",
            "CREATE STATISTICS s ON id, note FROM app.users",
            "GRANT SELECT (id, note) ON app.users TO reader",
            "COMMENT ON COLUMN app.users.email IS 'x'",
            "DROP TABLE app.users",
            "DROP FUNCTION app.leak()",
            "ALTER TABLE app.orders RENAME TO sales",
            "ALTER TABLE app.users RENAME CONSTRAINT a TO b",
        ]);
    }

    #[test]
    fn a_later_statement_of_a_file_sees_what_an_earlier_one_made() {
        let run = |statements: &[&str]| {
            let mut catalog = catalog();
            statements.iter().try_for_each(|sql| {
                let tree = parse(sql).unwrap();
                catalog.check(&tree)?;
                catalog.learn(&tree);
                Ok::<(), String>(())
            })
        };
        for statements in [
            [
                "CREATE TABLE app.n (id int, kind text)",
                "CREATE INDEX i ON app.n (lower(kind))",
            ],
            [
                "ALTER TABLE app.users ADD COLUMN age int",
                "CREATE INDEX i ON app.users (age)",
            ],
            [
                "CREATE VIEW app.v AS SELECT id AS n FROM app.users",
                "CREATE VIEW app.w AS SELECT v.n FROM app.v",
            ],
        ] {
            run(&statements).unwrap_or_else(|reason| panic!("{statements:?}: {reason}"));
        }
        for statements in [
            [
                "CREATE TABLE app.n (id int, email text)",
                "CREATE VIEW app.v AS SELECT to_jsonb(n) AS doc FROM app.n",
            ],
            [
                "ALTER TABLE app.orders ADD COLUMN email text",
                "CREATE VIEW app.v AS SELECT to_jsonb(o) AS doc FROM app.orders o",
            ],
            [
                "CREATE TABLE IF NOT EXISTS app.users (id int)",
                "CREATE VIEW app.v AS SELECT to_jsonb(u) AS doc FROM app.users u",
            ],
            [
                "CREATE TEMP TABLE users (id int)",
                "CREATE VIEW app.v AS SELECT to_jsonb(u) AS doc FROM users u",
            ],
            [
                "CREATE TABLE app.n (LIKE app.users)",
                "CREATE VIEW app.v AS SELECT to_jsonb(n) AS doc FROM app.n",
            ],
        ] {
            assert!(run(&statements).is_err(), "{statements:?} were let through");
        }
    }
}
