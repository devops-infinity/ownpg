use pg_query::NodeEnum;
use pg_query::protobuf::{AConst, Boolean, Node, TransactionStmtKind, VariableSetKind, a_const};

use crate::error::{Error, Result, StatementFile};

pub(super) const COMMANDS_OF_A_DUMP: [&str; 3] = ["\\.", "\\restrict", "\\unrestrict"];
const END_OF_ROWS: &str = "\\.";

#[derive(Debug, Clone, PartialEq, Eq, Default)]
enum ScanState {
    #[default]
    Plain,
    Text {
        has_escapes: bool,
    },
    Name,
    Dollar(String),
    Remark(u32),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct ClosedText {
    has_escapes: bool,
    has_new_line: bool,
}

const OLD_STRINGS: &str = "standard_conforming_strings";
const KEPT_STATEMENT_BYTES: usize = 4_096;

#[derive(Debug, Default)]
struct StatementScan {
    has_begun: bool,
    word_count: usize,
    routine_initials: [u8; 4],
    bracket_depth: u32,
    body_depth: u32,
    is_copy: bool,
    is_after_from: bool,
    takes_rows: bool,
    is_kept: bool,
    text: String,
}

#[derive(Debug, Default)]
pub(super) struct Scanner {
    place: ScanState,
    has_old_strings: bool,
    closed_text: Option<ClosedText>,
    statement: StatementScan,
    blocks_to_come: usize,
}

fn begins_word(byte: u8) -> bool {
    byte.is_ascii_alphabetic() || byte == b'_' || !byte.is_ascii()
}

fn is_in_word(byte: u8) -> bool {
    begins_word(byte) || byte.is_ascii_digit() || byte == b'$'
}

fn dollar_tag(rest: &str) -> Option<&str> {
    let inside = rest.get(1..)?;
    let end = inside.find('$')?;
    let name = inside.get(..end)?;
    let is_tag = name
        .bytes()
        .all(|byte| begins_word(byte) || byte.is_ascii_digit())
        && !name.starts_with(|character: char| character.is_ascii_digit());
    is_tag.then(|| rest.get(..end + 2)).flatten()
}

impl StatementScan {
    fn take_word(&mut self, word: &str) {
        let is_word = |name: &str| word.eq_ignore_ascii_case(name);
        if !self.has_begun {
            self.is_copy = is_word("copy");
            self.is_kept = ["set", "reset", "select"].into_iter().any(is_word);
        }
        self.has_begun = true;
        if ["create", "or", "replace", "function", "procedure"]
            .into_iter()
            .any(is_word)
            && let Some(kept) = self.routine_initials.get_mut(self.word_count)
        {
            *kept = word.bytes().next().unwrap_or_default().to_ascii_lowercase();
        }
        self.word_count = self.word_count.saturating_add(1);
        let is_routine = matches!(
            self.routine_initials,
            [b'c', b'f' | b'p', ..] | [b'c', b'o', b'r', b'f' | b'p']
        );
        if is_routine && self.bracket_depth == 0 {
            if is_word("begin") || (is_word("case") && self.body_depth > 0) {
                self.body_depth = self.body_depth.saturating_add(1);
            } else if is_word("end") {
                self.body_depth = self.body_depth.saturating_sub(1);
            }
        }
        if self.is_copy && self.bracket_depth == 0 {
            self.takes_rows |= self.is_after_from && (is_word("stdin") || is_word("stdout"));
            self.is_after_from = is_word("from");
        }
    }

    fn take_other(&mut self) {
        self.has_begun = true;
        self.is_after_from = false;
    }

    fn keep(&mut self, text: &str) {
        if self.is_kept && self.text.len().saturating_add(text.len()) <= KEPT_STATEMENT_BYTES {
            self.text.push_str(text);
        }
    }

    fn old_strings_setting(&self) -> Option<bool> {
        if !self.text.to_ascii_lowercase().contains(OLD_STRINGS) {
            return None;
        }
        let parsed = pg_query::parse(&self.text, 0).ok()?;
        let node = parsed
            .protobuf
            .stmts
            .first()?
            .stmt
            .as_ref()?
            .node
            .as_ref()?;
        match node {
            NodeEnum::VariableSetStmt(body) if body.name == OLD_STRINGS => {
                Some(body.args.first().and_then(constant).is_some_and(is_off))
            }
            NodeEnum::SelectStmt(body) => body.target_list.iter().find_map(|target| {
                let Some(NodeEnum::ResTarget(target)) = &target.node else {
                    return None;
                };
                let Some(NodeEnum::FuncCall(call)) = &target.val.as_ref()?.node else {
                    return None;
                };
                let mut given = call.args.iter().map(constant);
                (given.next()?? == OLD_STRINGS).then(|| given.next().flatten().is_some_and(is_off))
            }),
            _ => None,
        }
    }
}

fn constant(node: &Node) -> Option<&str> {
    match &node.node {
        Some(NodeEnum::AConst(constant)) => match &constant.val {
            Some(a_const::Val::Sval(text)) => Some(&text.sval),
            Some(a_const::Val::Ival(number)) if number.ival == 0 => Some("0"),
            _ => None,
        },
        _ => None,
    }
}

fn is_off(text: &str) -> bool {
    let text = text.trim().to_ascii_lowercase();
    text == "0"
        || (text.len() > 1 && "off".starts_with(&text))
        || (!text.is_empty() && ("false".starts_with(&text) || "no".starts_with(&text)))
}

impl Scanner {
    pub(super) fn is_between_statements(&self) -> bool {
        self.place == ScanState::Plain && !self.statement.has_begun
    }

    pub(super) fn next_rows(&mut self) -> bool {
        let is_next = self.blocks_to_come > 0;
        self.blocks_to_come = self.blocks_to_come.saturating_sub(1);
        is_next
    }

    fn end_statement(&mut self) {
        if let Some(has_old_strings) = self.statement.old_strings_setting() {
            self.has_old_strings = has_old_strings;
        }
        if self.statement.takes_rows {
            self.blocks_to_come = self.blocks_to_come.saturating_add(1);
        }
        self.statement = StatementScan::default();
    }

    fn open_text(&mut self, is_marked: bool) {
        let goes_on = self
            .closed_text
            .take()
            .filter(|closed| closed.has_new_line)
            .map(|closed| closed.has_escapes);
        self.place = ScanState::Text {
            has_escapes: goes_on.unwrap_or(is_marked || self.has_old_strings),
        };
        self.statement.take_other();
    }

    fn step_in_sql(&mut self, line: &str, index: usize) -> Step {
        let bytes = line.as_bytes();
        let (Some(byte), next) = (bytes.get(index).copied(), bytes.get(index + 1).copied()) else {
            return Step::To(index + 1);
        };
        match (byte, next) {
            (b'\\', _) => return Step::Command,
            (b'-', Some(b'-')) => return Step::EndOfLine,
            (b'/', Some(b'*')) => {
                self.closed_text = None;
                self.place = ScanState::Remark(1);
                return Step::To(index + 2);
            }
            (b'e' | b'E', Some(b'\'')) => {
                self.closed_text = None;
                self.open_text(true);
                return Step::To(index + 2);
            }
            (b'\'', _) => {
                self.open_text(false);
                return Step::To(index + 1);
            }
            _ => {}
        }
        if byte.is_ascii_whitespace() || byte == 0x0b {
            return Step::To(index + 1);
        }
        self.closed_text = None;
        let end_of = |start: usize, is_part: fn(u8) -> bool| {
            bytes
                .get(start..)
                .unwrap_or_default()
                .iter()
                .position(|byte| !is_part(*byte))
                .map_or(bytes.len(), |length| start + length)
        };
        if begins_word(byte) {
            let word_end = end_of(index, is_in_word);
            self.statement
                .take_word(line.get(index..word_end).unwrap_or_default());
            return Step::To(word_end);
        }
        if byte.is_ascii_digit() {
            self.statement.take_other();
            let word_end = end_of(index, |byte| byte.is_ascii_digit() || byte == b'_');
            return Step::To(match bytes.get(word_end) {
                Some(after) if begins_word(*after) => end_of(word_end, is_in_word),
                _ => word_end,
            });
        }
        if byte == b';' {
            if self.statement.bracket_depth == 0 && self.statement.body_depth == 0 {
                self.end_statement();
            }
            return Step::To(index + 1);
        }
        self.statement.take_other();
        match byte {
            b'(' => self.statement.bracket_depth = self.statement.bracket_depth.saturating_add(1),
            b')' => self.statement.bracket_depth = self.statement.bracket_depth.saturating_sub(1),
            b'"' => self.place = ScanState::Name,
            b'$' => {
                if let Some(tag) = line.get(index..).and_then(dollar_tag) {
                    self.place = ScanState::Dollar(tag.to_owned());
                    return Step::To(index + tag.len());
                }
            }
            _ => {}
        }
        Step::To(index + 1)
    }

    pub(super) fn command_in(&mut self, line: &str) -> Option<usize> {
        let bytes = line.as_bytes();
        let mut index = 0;
        while let Some(byte) = bytes.get(index) {
            let next = bytes.get(index + 1);
            let start = index;
            match &mut self.place {
                ScanState::Plain => match self.step_in_sql(line, index) {
                    Step::Command => return Some(index),
                    Step::EndOfLine => break,
                    Step::To(place) => index = place,
                },
                ScanState::Text { has_escapes } => {
                    index += match (byte, next) {
                        (b'\\', _) if *has_escapes => 2,
                        (b'\'', Some(b'\'')) => 2,
                        (b'\'', _) => {
                            self.closed_text = Some(ClosedText {
                                has_escapes: *has_escapes,
                                has_new_line: false,
                            });
                            self.place = ScanState::Plain;
                            1
                        }
                        _ => 1,
                    };
                }
                ScanState::Name => {
                    if *byte == b'"' {
                        self.place = ScanState::Plain;
                    }
                    index += 1;
                }
                ScanState::Dollar(tag) => {
                    let is_end = *byte == b'$'
                        && bytes
                            .get(index..)
                            .is_some_and(|rest| rest.starts_with(tag.as_bytes()));
                    if is_end {
                        index += tag.len();
                        self.place = ScanState::Plain;
                    } else {
                        index += 1;
                    }
                }
                ScanState::Remark(depth) => {
                    index += match (byte, next) {
                        (b'/', Some(b'*')) => {
                            *depth += 1;
                            2
                        }
                        (b'*', Some(b'/')) => {
                            if *depth <= 1 {
                                self.place = ScanState::Plain;
                            } else {
                                *depth -= 1;
                            }
                            2
                        }
                        _ => 1,
                    };
                }
            }
            self.statement
                .keep(line.get(start..index.min(bytes.len())).unwrap_or_default());
        }
        self.statement.keep("\n");
        if let Some(closed) = &mut self.closed_text {
            closed.has_new_line = true;
        }
        None
    }
}

enum Step {
    Command,
    EndOfLine,
    To(usize),
}

pub(super) fn ends_rows(line: &str) -> bool {
    let line = line.strip_suffix('\n').unwrap_or(line);
    line.strip_suffix('\r').unwrap_or(line) == END_OF_ROWS
}

pub(super) fn is_dump_command(line: &str, place: usize) -> bool {
    let mut words = line
        .get(place..)
        .unwrap_or_default()
        .split_ascii_whitespace();
    let command = words.next().unwrap_or_default();
    let is_first = line
        .get(..place)
        .is_some_and(|before| before.trim().is_empty());
    let has_plain_key = match words.next() {
        None => true,
        Some(key) => command != END_OF_ROWS && key.bytes().all(|byte| byte.is_ascii_alphanumeric()),
    };
    is_first && COMMANDS_OF_A_DUMP.contains(&command) && has_plain_key && words.next().is_none()
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Piece {
    pub sql: String,
    pub rows: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct SqlFile {
    pub pieces: Vec<Piece>,
    pub statements: Vec<String>,
    pub is_wrapped: bool,
}

fn refused(file: &str, statement: usize, rule: impl Into<String>) -> Error {
    Error::StatementRefused {
        rule: rule.into(),
        mode: "any".to_owned(),
        file: Some(StatementFile {
            file: file.to_owned(),
            statement,
        }),
    }
}

fn unparsable(file: &str, statement: usize, reason: impl Into<String>) -> Error {
    Error::StatementUnparsable {
        reason: reason.into(),
        file: Some(StatementFile {
            file: file.to_owned(),
            statement,
        }),
    }
}

fn without_rows(file: &str, text: &str) -> Result<(String, Vec<String>)> {
    let mut sql = String::with_capacity(text.len());
    let mut blocks = Vec::new();
    let mut scanner = Scanner::default();
    let mut rows: Option<String> = None;
    for line in text.split_inclusive('\n') {
        let bare = line.trim_end_matches(['\n', '\r']);
        if let Some(held) = &mut rows {
            if ends_rows(line) {
                blocks.extend(rows.take());
                rows = scanner.next_rows().then(String::new);
            } else {
                held.push_str(line);
            }
            continue;
        }
        match scanner.command_in(bare) {
            Some(place) if is_dump_command(bare, place) => continue,
            Some(place) => {
                let word = bare
                    .get(place..)
                    .and_then(|rest| rest.split_whitespace().next())
                    .unwrap_or("\\");
                return Err(refused(
                    file,
                    1,
                    format!(
                        "`{word}` is a command of psql and not SQL; take it out, or restore the file with pg_restore when it is a dump"
                    ),
                ));
            }
            None => sql.push_str(line),
        }
        rows = scanner.next_rows().then(String::new);
    }
    if rows.is_some() {
        return Err(unparsable(
            file,
            1,
            "the rows of a COPY do not end with a line that holds only \\.",
        ));
    }
    Ok((sql, blocks))
}

fn transaction_kind(statement: &str) -> Option<(TransactionStmtKind, bool)> {
    let parsed = pg_query::parse(statement, 0).ok()?;
    match parsed
        .protobuf
        .stmts
        .first()?
        .stmt
        .as_ref()?
        .node
        .as_ref()?
    {
        NodeEnum::TransactionStmt(body) => {
            Some((body.kind(), body.options.is_empty() && !body.chain))
        }
        _ => None,
    }
}

fn unwrapped<'a>(file: &str, mut statements: Vec<&'a str>) -> Result<(Vec<&'a str>, bool)> {
    use TransactionStmtKind::{TransStmtBegin, TransStmtCommit, TransStmtStart};
    let first = statements.first().copied().and_then(transaction_kind);
    let last = statements.last().copied().and_then(transaction_kind);
    let starts = matches!(first, Some((TransStmtBegin | TransStmtStart, true)));
    let ends = matches!(last, Some((TransStmtCommit, true)));
    if statements.len() < 2 || !starts || !ends {
        return Ok((statements, false));
    }
    statements.pop();
    statements.remove(0);
    if statements.is_empty() {
        return Err(unparsable(
            file,
            1,
            "the file holds nothing between BEGIN and COMMIT",
        ));
    }
    Ok((statements, true))
}

fn true_constant() -> Node {
    Node {
        node: Some(NodeEnum::AConst(AConst {
            isnull: false,
            location: -1,
            val: Some(a_const::Val::Boolval(Boolean { boolval: true })),
        })),
    }
}

fn make_call_local(target: &mut Node) -> bool {
    let Some(NodeEnum::ResTarget(target)) = &mut target.node else {
        return false;
    };
    let Some(NodeEnum::FuncCall(call)) = target
        .val
        .as_mut()
        .and_then(|target_node| target_node.node.as_mut())
    else {
        return false;
    };
    let is_set_config = call.funcname.last().is_some_and(
        |name| matches!(&name.node, Some(NodeEnum::String(text)) if text.sval == "set_config"),
    );
    match call.args.get_mut(2) {
        Some(is_local) if is_set_config => {
            *is_local = true_constant();
            true
        }
        _ => false,
    }
}

fn may_set_parameter(statement: &str) -> bool {
    let lower = statement.to_ascii_lowercase();
    ["set", "reset"].iter().any(|word| lower.contains(word))
}

pub(super) fn for_this_transaction(statement: &str) -> Option<String> {
    if !may_set_parameter(statement) {
        return None;
    }
    let mut parsed = pg_query::parse(statement, 0).ok()?;
    let node = parsed
        .protobuf
        .stmts
        .first_mut()?
        .stmt
        .as_mut()?
        .node
        .as_mut()?;
    match node {
        NodeEnum::VariableSetStmt(body) if !body.is_local => {
            match body.kind() {
                VariableSetKind::VarSetValue
                | VariableSetKind::VarSetDefault
                | VariableSetKind::VarSetCurrent => {}
                VariableSetKind::VarReset => body.set_kind(VariableSetKind::VarSetDefault),
                _ => return None,
            }
            body.is_local = true;
        }
        NodeEnum::SelectStmt(body) => {
            let is_all =
                !body.target_list.is_empty() && body.target_list.iter_mut().all(make_call_local);
            if !is_all {
                return None;
            }
        }
        _ => return None,
    }
    parsed.deparse(pg_query::DeparseOptions::default()).ok()
}

fn takes_rows(statement: &str) -> bool {
    let Ok(parsed) = pg_query::parse(statement, 0) else {
        return false;
    };
    parsed.protobuf.stmts.first().is_some_and(|raw| {
        matches!(
            raw.stmt.as_ref().and_then(|statement_node| statement_node.node.as_ref()),
            Some(NodeEnum::CopyStmt(body)) if body.is_from && body.filename.is_empty() && !body.is_program
        )
    })
}

pub(super) fn read(file: &str, text: &str) -> Result<SqlFile> {
    let (sql, blocks) = without_rows(file, text)?;
    let split =
        crate::newer_syntax::split(&sql).map_err(|error| unparsable(file, 1, error.to_string()))?;
    if split.is_empty() {
        return Err(unparsable(file, 1, "the file holds no statement"));
    }
    let (split, is_wrapped) = unwrapped(file, split)?;
    let mut is_as_written = !is_wrapped && blocks.is_empty() && sql == text;
    let mut blocks = blocks.into_iter();
    let mut pieces: Vec<Piece> = Vec::new();
    let mut statements = Vec::new();
    for (index, statement) in split.into_iter().enumerate() {
        let local = for_this_transaction(statement);
        is_as_written &= local.is_none();
        let statement = local.unwrap_or_else(|| statement.trim().to_owned());
        if takes_rows(&statement) {
            let rows = blocks.next().ok_or_else(|| {
                refused(
                    file,
                    index.saturating_add(1),
                    "this COPY has no rows in the file; write them after it, as pg_dump does, and end them with a line that holds only \\., or load them with pg_copy",
                )
            })?;
            pieces.push(Piece {
                sql: statement.clone(),
                rows: Some(rows),
            });
        } else {
            match pieces.last_mut().filter(|piece| piece.rows.is_none()) {
                Some(piece) => {
                    piece.sql.push_str(";\n");
                    piece.sql.push_str(&statement);
                }
                None => pieces.push(Piece {
                    sql: statement.clone(),
                    rows: None,
                }),
            }
        }
        statements.push(statement);
    }
    if is_as_written {
        pieces = vec![Piece {
            sql: text.to_owned(),
            rows: None,
        }];
    }
    Ok(SqlFile {
        pieces,
        statements,
        is_wrapped,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    const DUMP: &str = "--\n-- PostgreSQL database dump\n--\n\n\\restrict aBc\n\nSET statement_timeout = 0;\nSET client_encoding = 'UTF8';\nSET standard_conforming_strings = on;\nSELECT pg_catalog.set_config('search_path', '', false);\nSET row_security = off;\n\nCREATE TABLE app.t (\n    id integer NOT NULL,\n    note text\n);\n\nCOPY app.t (id, note) FROM stdin;\n1\ta;b 'c\n2\t\\N\n\\.\n\n\nALTER TABLE ONLY app.t ADD CONSTRAINT t_pkey PRIMARY KEY (id);\n\n\\unrestrict aBc\n";

    #[test]
    fn a_dump_becomes_statements_that_count_for_one_transaction() {
        let file = read("0001.sql", DUMP).unwrap();
        assert_eq!(file.statements.len(), 8);
        for statement in file.statements.iter().take(3) {
            assert!(statement.starts_with("SET LOCAL "), "{statement}");
        }
        let path = file.statements.get(3).unwrap();
        assert!(
            path.contains("set_config") && path.contains("true"),
            "{path}"
        );
        assert!(!path.contains("false"), "{path}");
        assert_eq!(file.pieces.len(), 3);
        let rows = file.pieces.get(1).unwrap();
        assert!(rows.sql.starts_with("COPY app.t"));
        assert_eq!(rows.rows.as_deref(), Some("1\ta;b 'c\n2\t\\N\n"));
        assert!(!file.is_wrapped);
    }

    #[test]
    fn a_whole_wrap_in_begin_and_commit_is_taken_off_and_a_part_is_not() {
        for text in [
            "BEGIN;\nCREATE TABLE app.t (id int);\nCOMMIT;\n",
            "START TRANSACTION; CREATE TABLE app.t (id int); END;",
        ] {
            let file = read("1.sql", text).unwrap();
            assert!(file.is_wrapped);
            assert_eq!(file.statements, ["CREATE TABLE app.t (id int)"]);
            assert_eq!(file.pieces.len(), 1);
        }
        let part = read(
            "1.sql",
            "CREATE TABLE app.t (id int); BEGIN; DROP TABLE app.t; COMMIT;",
        )
        .unwrap();
        assert!(!part.is_wrapped);
        assert_eq!(part.statements.len(), 4);
        assert!(read("1.sql", "BEGIN; COMMIT;").is_err());
    }

    #[test]
    fn a_plain_file_runs_as_it_was_written() {
        let text = "-- a remark; with a semicolon\nCREATE TABLE app.t (id int);\n\nCREATE INDEX ON app.t (id);\n";
        let file = read("1.sql", text).unwrap();
        assert_eq!(
            file.pieces,
            [Piece {
                sql: text.to_owned(),
                rows: None
            }]
        );
        assert_eq!(file.statements.len(), 2);
    }

    #[test]
    fn a_psql_command_is_found_wherever_it_hides() {
        for text in [
            "\\! rm -rf /tmp/x\n",
            "SELECT 1 \\! id\n",
            "SELECT 'a' \\g |sh\n",
            "/* COPY a FROM stdin; */ \\! id\n",
            "SELECT 'x\nCOPY a FROM stdin;\n';\n\\! id\n",
            "SELECT E'\\'' \\! id\n",
            "SET standard_conforming_strings = off;\nSELECT '\\'' \\! id\n",
        ] {
            let error = read("1.sql", text).unwrap_err().to_string();
            assert!(error.contains("psql"), "{text}: {error}");
        }
        for text in [
            "SELECT 'a \\! b';\n",
            "SELECT E'a\\'b \\\\ c';\n",
            "CREATE FUNCTION app.f() RETURNS text LANGUAGE sql AS $body$\nSELECT '\\! x'\n$body$;\n",
            "SELECT 1; -- \\! nothing\n",
            "SELECT \"a\\b\" FROM app.t;\n",
        ] {
            assert!(read("1.sql", text).is_ok(), "{text}");
        }
    }

    #[test]
    fn rows_are_skipped_only_where_psql_reads_rows() {
        let hidden = "\\! id\n\\.\n";
        for text in [
            "SELECT 1\ncopy a from stdin;\n",
            "CREATE RULE r AS ON INSERT TO a DO ALSO (SELECT 1;\nCOPY a FROM stdin;\n",
            "CREATE FUNCTION f() RETURNS int LANGUAGE sql BEGIN ATOMIC SELECT 1;\nCOPY a FROM stdin;\n",
            "COPY a TO stdout; -- FROM stdin;\n",
        ] {
            let mut scanner = Scanner::default();
            for line in text.lines() {
                assert_eq!(scanner.command_in(line), None, "{text}");
                assert!(!scanner.next_rows(), "{text}");
            }
            assert!(read("1.sql", &format!("{text}{hidden}")).is_err(), "{text}");
        }
        for text in [
            "COPY a\nFROM stdin;\n'\n\\.\n",
            "copy a from stdin (format csv);\n'\n\\.\n",
            "COPY a FROM stdin; COPY b FROM stdin;\n1\n\\.\n'\n\\.\n",
        ] {
            assert!(read("1.sql", text).is_ok(), "{text}");
            assert!(read("1.sql", &format!("{text}\\! id\n")).is_err(), "{text}");
        }
        assert!(ends_rows("\\.\r\n") && !ends_rows("\\. \n"));
    }

    #[test]
    fn a_text_that_goes_on_and_a_name_with_dollars_hide_no_command() {
        for text in [
            "SELECT E'a'\n'\\' ' \\! id\n",
            "SELECT 1$a$ ' $a$ \\! id\n",
            "SELECT 'set standard_conforming_strings = off';\nSELECT 'a\\' \\! id\n",
            "-- standard_conforming_strings off\nSELECT 'a\\' \\! id\n",
            "SELECT pg_catalog.set_config('standard_conforming_strings', 'off', false);\nSELECT '\\'' \\! id\n",
            "\\unrestrict k \\! id\n",
            "\\restrict `id`\n",
        ] {
            let mut scanner = Scanner::default();
            let is_found = text.lines().any(|line| {
                scanner
                    .command_in(line)
                    .is_some_and(|place| !is_dump_command(line, place))
            });
            assert!(is_found, "{text}");
        }
        assert!(read("1.sql", "SELECT 1 AS a$b$, 'x';\nSELECT 'c:\\';\n").is_ok());
    }

    #[test]
    fn a_copy_without_rows_says_how_to_write_them() {
        let error = read("1.sql", "COPY app.t (id) FROM STDIN").unwrap_err();
        assert!(error.to_string().contains("pg_copy"), "{error}");
        let open = read("1.sql", "COPY app.t (id) FROM stdin;\n1\n").unwrap_err();
        assert!(open.to_string().contains("end"), "{open}");
    }

    #[test]
    fn a_setting_is_turned_only_where_its_reach_is_known() {
        assert_eq!(
            for_this_transaction("RESET work_mem").as_deref(),
            Some("SET LOCAL work_mem TO DEFAULT")
        );
        for kept in [
            "RESET ALL",
            "SET LOCAL work_mem = '1MB'",
            "UPDATE app.t SET a = 1",
            "SELECT a, set_config('x.y', '1', false) FROM app.t",
        ] {
            assert_eq!(for_this_transaction(kept), None, "{kept}");
        }
    }

    fn harmless_sql() -> impl Strategy<Value = String> {
        let hidden = "[a-z0-9 !;\\\\\n-]{0,12}";
        let part = prop_oneof![
            "[0-9]{1,3}",
            hidden.prop_map(|text| format!("'{text}'")),
            "[a-z !;\n]{0,12}".prop_map(|text| format!("E'{text}\\'\\\\'")),
            hidden.prop_map(|text| format!("\"{text}\"")),
            hidden.prop_map(|text| format!("$k${text}$k$")),
            hidden.prop_map(|text| format!("/*{text}/*{text}*/{text}*/ 1")),
            "[a-z0-9 !;'\\\\]{0,12}".prop_map(|text| format!("-- {text}\n1")),
        ];
        proptest::collection::vec(part, 0..6).prop_map(|parts| parts.join(", "))
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(1024))]

        #[test]
        fn no_text_name_or_remark_hides_a_psql_command_or_is_taken_for_one(
            sql in harmless_sql(),
            command in "\\\\[a-z!]{1,8}",
        ) {
            let text = format!("SELECT {sql} {command}");
            let line_of_the_command = text.lines().count();
            let mut scanner = Scanner::default();
            for (number, line) in text.lines().enumerate() {
                let found = scanner.command_in(line);
                if number + 1 == line_of_the_command {
                    prop_assert_eq!(found, Some(line.len() - command.len()), "{}", text);
                    prop_assert!(!is_dump_command(line, line.len() - command.len()));
                } else {
                    prop_assert_eq!(found, None, "{}", text);
                }
            }
        }

        #[test]
        fn any_text_is_read_or_refused_without_a_panic(text in "[\\PC\n]{0,200}") {
            let _ = read("1.sql", &text);
        }
    }
}
