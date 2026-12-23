use std::ops::Range;

use pg_query::ParseResult;
use pg_query::protobuf::Token;

#[derive(Debug, Clone, Copy)]
struct Word<'a> {
    text: &'a str,
    start: usize,
    end: usize,
}

impl Word<'_> {
    fn is(&self, name: &str) -> bool {
        self.text.eq_ignore_ascii_case(name)
    }
}

type Edit = (Range<usize>, &'static str);

fn words(sql: &str) -> Option<Vec<Word<'_>>> {
    pg_query::scan(sql)
        .ok()?
        .tokens
        .iter()
        .filter(|token| !matches!(token.token(), Token::SqlComment | Token::CComment))
        .map(|token| {
            let start = usize::try_from(token.start).ok()?;
            let end = usize::try_from(token.end).ok()?;
            Some(Word {
                text: sql.get(start..end)?,
                start,
                end,
            })
        })
        .collect()
}

fn reads(words: &[Word<'_>], names: &[&str]) -> bool {
    words.len() >= names.len()
        && words
            .iter()
            .zip(names)
            .all(|(word, name)| *name == "?" || word.is(name))
}

fn range_of(words: &[Word<'_>]) -> Option<Range<usize>> {
    Some(words.first()?.start..words.last()?.end)
}

fn after_brackets(words: &[Word<'_>]) -> usize {
    let mut depth = 0_usize;
    for (index, word) in words.iter().enumerate() {
        match word.text {
            "(" => depth = depth.saturating_add(1),
            ")" => depth = depth.saturating_sub(1),
            _ => {}
        }
        if depth == 0 {
            return if index == 0 {
                0
            } else {
                index.saturating_add(1)
            };
        }
    }
    words.len()
}

fn outside_brackets<'a, 'w>(
    words: &'a [Word<'w>],
) -> impl Iterator<Item = (usize, &'a Word<'w>)> + use<'a, 'w> {
    let mut depth = 0_usize;
    words.iter().enumerate().filter(move |(_, word)| {
        match word.text {
            "(" => depth = depth.saturating_add(1),
            ")" => depth = depth.saturating_sub(1),
            _ => return depth == 0,
        }
        false
    })
}

fn repack_edits(words: &[Word<'_>]) -> Vec<Edit> {
    let mut edits = Vec::new();
    let Some((command, rest)) = words.split_first() else {
        return edits;
    };
    edits.push((command.start..command.end, "CLUSTER"));
    let rest = rest.get(after_brackets(rest)..).unwrap_or_default();
    let mut remove =
        |removed: &[Word<'_>]| edits.extend(range_of(removed).map(|range| (range, "")));
    if reads(rest, &["using", "index"]) {
        remove(rest);
        return edits;
    }
    let mut name_length = 1;
    while rest.get(name_length).is_some_and(|word| word.text == ".") {
        name_length += 2;
    }
    let rest = rest.get(name_length..).unwrap_or_default();
    let (columns, rest) = rest.split_at(after_brackets(rest));
    remove(columns);
    if reads(rest, &["using", "index"]) {
        let kept = usize::from(rest.len() > 2);
        remove(rest.get(kept..2).unwrap_or_default());
    }
    edits
}

fn publication_edits(words: &[Word<'_>]) -> Vec<Edit> {
    if reads(words, &["alter", "publication", "?", "set", "all"]) {
        return words
            .get(3..)
            .and_then(range_of)
            .map(|range| (range, "SET (publish = 'insert')"))
            .into_iter()
            .collect();
    }
    if !reads(words, &["create", "publication", "?", "for", "all"]) {
        return Vec::new();
    }
    let options = outside_brackets(words)
        .find(|(_, word)| word.is("with"))
        .map_or(words.len(), |(index, _)| index);
    words
        .get(4..options)
        .and_then(range_of)
        .map(|range| (range, "ALL TABLES"))
        .into_iter()
        .collect()
}

fn subscription_edits(words: &[Word<'_>]) -> Vec<Edit> {
    let (changed, known) = if reads(words, &["?", "subscription", "?", "server", "?"]) {
        (words.get(3..5), "CONNECTION ''")
    } else if reads(
        words,
        &["alter", "subscription", "?", "refresh", "sequences"],
    ) {
        (words.get(4..5), "PUBLICATION")
    } else {
        return Vec::new();
    };
    changed
        .and_then(range_of)
        .map(|range| (range, known))
        .into_iter()
        .collect()
}

fn copy_edits(words: &[Word<'_>]) -> Vec<Edit> {
    let Some(target) = outside_brackets(words)
        .filter(|(_, word)| word.is("to"))
        .map(|(index, _)| index)
        .last()
    else {
        return Vec::new();
    };
    let options = words.get(target..).unwrap_or_default();
    let mut edits: Vec<Edit> = outside_brackets(options)
        .filter(|(_, word)| word.is("json"))
        .map(|(_, word)| (word.start..word.end, "csv"))
        .collect();
    edits.extend(options.windows(2).filter_map(|pair| match pair {
        [option, format] if option.is("format") && format.is("json") => {
            Some((format.start..format.end, "text"))
        }
        _ => None,
    }));
    edits
}

fn emptied_setting_edits(words: &[Word<'_>]) -> Vec<Edit> {
    let is_setting = |end: usize| {
        let Some(mut name) = end.checked_sub(1) else {
            return false;
        };
        while name >= 2
            && name
                .checked_sub(1)
                .and_then(|dot| words.get(dot))
                .is_some_and(|word| word.text == ".")
        {
            name -= 2;
        }
        name.checked_sub(1)
            .and_then(|before| words.get(before))
            .is_some_and(|word| word.is("set") || word.is("local") || word.is("session"))
    };
    words
        .windows(2)
        .enumerate()
        .filter_map(|(index, pair)| match pair {
            [sign, setting]
                if (sign.is("to") || sign.text == "=")
                    && setting.is("null")
                    && is_setting(index) =>
            {
                Some((setting.start..setting.end, "DEFAULT"))
            }
            _ => None,
        })
        .collect()
}

fn null_treatment_edits(words: &[Word<'_>]) -> impl Iterator<Item = Edit> {
    words.windows(4).filter_map(|window| match window {
        [bracket, treatment, nulls, over]
            if bracket.text == ")"
                && (treatment.is("ignore") || treatment.is("respect"))
                && nulls.is("nulls")
                && over.is("over") =>
        {
            Some((treatment.start..nulls.end, ""))
        }
        _ => None,
    })
}

fn conflict_edits(words: &[Word<'_>]) -> Vec<Edit> {
    const LOCKS: [&[&str]; 4] = [
        &["for", "no", "key", "update"],
        &["for", "key", "share"],
        &["for", "update"],
        &["for", "share"],
    ];
    let mut edits = Vec::new();
    let mut is_in_conflict = false;
    for index in 0..words.len() {
        let rest = words.get(index..).unwrap_or_default();
        if reads(rest, &["on", "conflict"]) {
            is_in_conflict = true;
        } else if is_in_conflict && reads(rest, &["do"]) {
            is_in_conflict = false;
            if !reads(rest, &["do", "select"]) {
                continue;
            }
            let lock = rest
                .get(2..)
                .and_then(|after| LOCKS.iter().find(|lock| reads(after, lock)))
                .map_or(0, |lock| lock.len());
            edits.extend(
                rest.get(1..lock.saturating_add(2))
                    .and_then(range_of)
                    .map(|range| (range, "UPDATE SET locked = DEFAULT")),
            );
        }
    }
    edits
}

fn statement_edits(words: &[Word<'_>]) -> Vec<Edit> {
    let whole = |known: &'static str| {
        range_of(words)
            .map(|range| (range, known))
            .into_iter()
            .collect()
    };
    if reads(words, &["checkpoint", "("]) {
        return whole("CHECKPOINT");
    }
    if reads(words, &["wait", "for", "lsn", "?"]) {
        return whole("SHOW lsn");
    }
    if reads(words, &["repack"]) {
        return repack_edits(words);
    }
    let mut edits = match words {
        [_, object, ..] if object.is("publication") => publication_edits(words),
        [_, object, ..] if object.is("subscription") => subscription_edits(words),
        [_, foreign, data, wrapper, ..]
            if foreign.is("foreign") && data.is("data") && wrapper.is("wrapper") =>
        {
            outside_brackets(words)
                .filter(|(index, word)| *index > 4 && word.is("connection"))
                .map(|(_, word)| (word.start..word.end, "VALIDATOR"))
                .collect()
        }
        [command, ..] if command.is("copy") => copy_edits(words),
        [command, ..] if command.is("set") || command.is("alter") || command.is("create") => {
            emptied_setting_edits(words)
        }
        _ => Vec::new(),
    };
    edits.extend(null_treatment_edits(words));
    edits.extend(conflict_edits(words));
    edits
}

fn in_known_syntax(sql: &str) -> Option<String> {
    let words = words(sql)?;
    let mut edits: Vec<Edit> = words
        .split(|word| word.text == ";")
        .flat_map(statement_edits)
        .collect();
    if edits.is_empty() {
        return None;
    }
    edits.sort_by_key(|(range, _)| range.start);
    let mut known = String::with_capacity(sql.len());
    let mut position = 0;
    for (range, replacement) in edits {
        known.push_str(sql.get(position..range.start)?);
        known.push_str(replacement);
        position = range.end;
    }
    known.push_str(sql.get(position..)?);
    Some(known)
}

pub(crate) struct Parsed {
    pub(crate) result: ParseResult,
    known: Option<String>,
}

impl Parsed {
    pub(crate) fn fingerprint(&self, sql: &str) -> String {
        pg_query::fingerprint(self.known.as_deref().unwrap_or(sql), 0, 0)
            .map(|fingerprint| fingerprint.hex)
            .unwrap_or_default()
    }

    pub(crate) fn normalized(&self, sql: &str) -> String {
        if self.known.is_none() {
            return pg_query::normalize(sql).unwrap_or_default();
        }
        without_constants(sql).unwrap_or_default()
    }
}

fn without_constants(sql: &str) -> Option<String> {
    let scanned = pg_query::scan(sql).ok()?;
    let mut shown = String::with_capacity(sql.len());
    let mut position = 0;
    let mut count = 0_usize;
    for token in &scanned.tokens {
        let is_constant = matches!(
            token.token(),
            Token::Sconst
                | Token::Usconst
                | Token::Bconst
                | Token::Xconst
                | Token::Iconst
                | Token::Fconst
        );
        if !is_constant {
            continue;
        }
        count = count.saturating_add(1);
        shown.push_str(sql.get(position..usize::try_from(token.start).ok()?)?);
        shown.push_str(&format!("${count}"));
        position = usize::try_from(token.end).ok()?;
    }
    shown.push_str(sql.get(position..)?);
    Some(shown)
}

pub(crate) fn parse(sql: &str) -> pg_query::Result<Parsed> {
    let refusal = match pg_query::parse(sql, 0) {
        Ok(result) => {
            return Ok(Parsed {
                result,
                known: None,
            });
        }
        Err(refusal) => refusal,
    };
    let Some(known) = in_known_syntax(sql) else {
        return Err(refusal);
    };
    match pg_query::parse(&known, 0) {
        Ok(result) => Ok(Parsed {
            result,
            known: Some(known),
        }),
        Err(_) => Err(refusal),
    }
}

fn is_one_statement(sql: &str) -> bool {
    parse(sql).is_ok_and(|parsed| parsed.result.protobuf.stmts.len() == 1)
}

fn split_by_words(sql: &str) -> Option<Vec<&str>> {
    let words = words(sql)?;
    let mut ends: Vec<usize> = outside_brackets(&words)
        .filter(|(_, word)| word.text == ";")
        .map(|(index, _)| index)
        .collect();
    ends.push(words.len());
    let mut statements = Vec::new();
    let (mut first, mut start) = (0, 0);
    for end in ends {
        let held = words.get(first..end)?;
        let semicolon = words.get(end);
        let text = sql.get(start..semicolon.map_or(sql.len(), |word| word.start))?;
        if !held.is_empty() {
            if is_one_statement(text) {
                statements.push(text);
            } else if semicolon.is_some() && held.iter().any(|word| word.is("atomic")) {
                continue;
            } else {
                return None;
            }
        }
        first = end.saturating_add(1);
        start = semicolon.map_or(sql.len(), |word| word.end);
    }
    Some(statements)
}

pub(crate) fn split(sql: &str) -> pg_query::Result<Vec<&str>> {
    pg_query::split_with_parser(sql).or_else(|refusal| {
        split_by_words(sql)
            .filter(|found| !found.is_empty())
            .ok_or(refusal)
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::classify::{StatementClass, classify};

    fn known(sql: &str) -> String {
        assert!(pg_query::parse(sql, 0).is_err(), "{sql}");
        parse(sql).unwrap_or_else(|error| panic!("{sql}: {error}"));
        in_known_syntax(sql).unwrap()
    }

    #[test]
    fn each_statement_of_postgresql_19_gets_the_class_of_what_it_does() {
        for (sql, kind, class) in [
            ("REPACK", "ClusterStmt", StatementClass::Maintenance),
            (
                "REPACK (VERBOSE)",
                "ClusterStmt",
                StatementClass::Maintenance,
            ),
            (
                "REPACK USING INDEX",
                "ClusterStmt",
                StatementClass::Maintenance,
            ),
            ("repack app.t", "ClusterStmt", StatementClass::Maintenance),
            (
                "REPACK (ANALYZE, CONCURRENTLY) app.\"T\" (a, b) USING INDEX t_pkey",
                "ClusterStmt",
                StatementClass::Maintenance,
            ),
            (
                "REPACK t USING INDEX",
                "ClusterStmt",
                StatementClass::Maintenance,
            ),
            (
                "CHECKPOINT (MODE spread, FLUSH_UNLOGGED)",
                "CheckPointStmt",
                StatementClass::Maintenance,
            ),
            (
                "WAIT FOR LSN '0/306EE20' WITH (MODE 'standby_flush', TIMEOUT '100ms', NO_THROW)",
                "VariableShowStmt",
                StatementClass::Read,
            ),
            (
                "SELECT lag(a) IGNORE NULLS OVER (ORDER BY b), first_value(a) RESPECT NULLS OVER w FROM t WINDOW w AS (ORDER BY b)",
                "SelectStmt",
                StatementClass::Read,
            ),
            (
                "INSERT INTO t (a) VALUES (1) ON CONFLICT (a) DO SELECT FOR NO KEY UPDATE WHERE t.a > 0 RETURNING *",
                "InsertStmt",
                StatementClass::Write,
            ),
            (
                "INSERT INTO t VALUES (1) ON CONFLICT ON CONSTRAINT t_pkey DO SELECT RETURNING a",
                "InsertStmt",
                StatementClass::Write,
            ),
            (
                "CREATE PUBLICATION p FOR ALL TABLES EXCEPT (TABLE a, app.b), ALL SEQUENCES WITH (publish = 'insert')",
                "CreatePublicationStmt",
                StatementClass::Ddl,
            ),
            (
                "CREATE PUBLICATION p FOR ALL SEQUENCES",
                "CreatePublicationStmt",
                StatementClass::Ddl,
            ),
            (
                "ALTER PUBLICATION p SET ALL TABLES EXCEPT (TABLE a)",
                "AlterPublicationStmt",
                StatementClass::Ddl,
            ),
            (
                "CREATE SUBSCRIPTION s SERVER far PUBLICATION p",
                "CreateSubscriptionStmt",
                StatementClass::Ddl,
            ),
            (
                "ALTER SUBSCRIPTION s SERVER far",
                "AlterSubscriptionStmt",
                StatementClass::Ddl,
            ),
            (
                "ALTER SUBSCRIPTION s REFRESH SEQUENCES",
                "AlterSubscriptionStmt",
                StatementClass::Ddl,
            ),
            (
                "CREATE FOREIGN DATA WRAPPER w HANDLER h CONNECTION c OPTIONS (connection 'x')",
                "CreateFdwStmt",
                StatementClass::Ddl,
            ),
            (
                "ALTER ROLE r SET search_path TO NULL",
                "AlterRoleSetStmt",
                StatementClass::Roles,
            ),
            (
                "COPY t TO STDOUT (FORMAT json, FORCE_ARRAY)",
                "CopyStmt",
                StatementClass::Read,
            ),
            (
                "COPY t TO STDOUT WITH JSON",
                "CopyStmt",
                StatementClass::Read,
            ),
        ] {
            known(sql);
            let classification = classify(sql).unwrap();
            assert_eq!(classification.kind, kind, "{sql}");
            assert_eq!(classification.class, class, "{sql}");
            assert!(!classification.fingerprint.is_empty(), "{sql}");
        }
    }

    #[test]
    fn what_the_rewriting_leaves_is_still_seen() {
        let found = classify(
            "WITH gone AS (DELETE FROM app.t RETURNING a) SELECT lag(a) IGNORE NULLS OVER (), pg_terminate_backend(1) FROM gone",
        )
        .unwrap();
        assert_eq!(found.class, StatementClass::Write);
        assert!(!found.refusals.is_empty());
        let conflict = classify(
            "INSERT INTO t VALUES (1) ON CONFLICT (a) DO SELECT WHERE lo_unlink(1) = 1 RETURNING *",
        )
        .unwrap();
        assert!(conflict.functions.iter().any(|name| name == "lo_unlink"));
        assert!(
            classify("COPY t TO PROGRAM 'id' (FORMAT json)")
                .unwrap()
                .refusals
                .iter()
                .any(|rule| rule.contains("PROGRAM"))
        );
        assert!(classify("SET search_path TO NULL").unwrap().refusals.len() == 1);
    }

    #[test]
    fn a_rewrite_that_cannot_share_a_transaction_says_so() {
        for (sql, is_outside) in [
            ("REPACK (CONCURRENTLY) t", true),
            ("REPACK (CONCURRENTLY off) t", false),
            ("REPACK t", false),
            ("REPACK", true),
            ("CLUSTER", true),
            ("CLUSTER t USING i", false),
            ("ALTER SUBSCRIPTION s REFRESH SEQUENCES", true),
        ] {
            assert_eq!(
                classify(sql).unwrap().runs_outside_transaction,
                is_outside,
                "{sql}"
            );
        }
    }

    #[test]
    fn the_audited_text_is_the_statement_that_ran_without_its_constants() {
        let found = classify(
            "INSERT INTO t VALUES (7, 'secret') ON CONFLICT (a) DO SELECT WHERE t.a > 3 RETURNING *",
        )
        .unwrap();
        assert_eq!(
            found.normalized,
            "INSERT INTO t VALUES ($1, $2) ON CONFLICT (a) DO SELECT WHERE t.a > $3 RETURNING *"
        );
    }

    #[test]
    fn a_file_with_newer_statements_is_split_and_a_mistake_keeps_its_first_error() {
        let text = "CREATE TABLE t (a int);\nREPACK t;\nSELECT ';' AS b;";
        let statements = split(text).unwrap();
        assert_eq!(statements.len(), 3, "{statements:?}");
        let body = "CREATE FUNCTION f() RETURNS int LANGUAGE sql BEGIN ATOMIC SELECT 1; SELECT 2; END; REPACK t; -- done\n";
        let statements = split(body).unwrap();
        assert_eq!(statements.len(), 2, "{statements:?}");
        assert!(statements.last().unwrap().contains("REPACK t"));
        assert!(split("CREATE TABLE t (a int); REPACK t; SELEC 1").is_err());
        let error = parse("SELEC lag(a) IGNORE NULLS OVER ()").err().unwrap();
        assert!(error.to_string().contains("SELEC"), "{error}");
        assert_eq!(
            classify("REPACK t; DROP TABLE t").unwrap_err().id(),
            crate::error::ErrorId::StatementMultiple
        );
    }

    #[test]
    fn known_words_as_names_stay_names() {
        for sql in [
            "SELECT repack, wait, lsn, ignore, respect FROM checkpoint",
            "SELECT 'DO SELECT', $$ IGNORE NULLS OVER $$ FROM t",
        ] {
            assert!(parse(sql).unwrap().known.is_none(), "{sql}");
        }
        assert_eq!(
            known("SELECT ' IGNORE NULLS OVER ', lag(a) IGNORE NULLS OVER () FROM t"),
            "SELECT ' IGNORE NULLS OVER ', lag(a)  OVER () FROM t"
        );
    }
}
