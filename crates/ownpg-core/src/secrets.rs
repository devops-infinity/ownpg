use std::ops::Range;

pub const HIDDEN: &str = "***";

const SECRET_WORDS: [&str; 7] = [
    "password",
    "passwd",
    "secret",
    "token",
    "credential",
    "api_key",
    "passphrase",
];

const PUBLIC_ENDINGS: [&str; 4] = ["_required", "_encryption", "_warnings", "_supports_reload"];

const KINDS_WITH_A_CONNECTION: [&str; 17] = [
    "CreateSubscriptionStmt",
    "AlterSubscriptionStmt",
    "CreateFdwStmt",
    "AlterFdwStmt",
    "CreateForeignServerStmt",
    "AlterForeignServerStmt",
    "CreateUserMappingStmt",
    "AlterUserMappingStmt",
    "CreateForeignTableStmt",
    "ImportForeignSchemaStmt",
    "AlterSystemStmt",
    "AlterDatabaseSetStmt",
    "AlterRoleSetStmt",
    "VariableSetStmt",
    "CreateRoleStmt",
    "AlterRoleStmt",
    "DoStmt",
];

const CATALOGS_WITH_A_CONNECTION: [&str; 13] = [
    "pg_subscription",
    "pg_user_mapping",
    "user_mapping",
    "umoptions",
    "pg_foreign_server",
    "foreign_server_options",
    "pg_options_to_table",
    "pg_stat_activity",
    "pg_stat_get_activity",
    "pg_stat_statements",
    "pg_settings",
    "pg_file_settings",
    "current_setting",
];

#[must_use]
pub fn is_secret_name(name: &str) -> bool {
    let name = name.to_ascii_lowercase();
    SECRET_WORDS.iter().any(|key| name.contains(key))
        && !PUBLIC_ENDINGS.iter().any(|ending| name.ends_with(ending))
}

#[must_use]
pub fn may_hold_a_connection(kind: &str) -> bool {
    KINDS_WITH_A_CONNECTION.contains(&kind)
}

#[must_use]
pub fn names_a_connection_catalog(sql: &str) -> bool {
    let sql = sql.to_ascii_lowercase();
    CATALOGS_WITH_A_CONNECTION
        .iter()
        .any(|name| sql.contains(name))
}

fn skip_spaces(bytes: &[u8], mut index: usize) -> usize {
    while bytes.get(index).is_some_and(u8::is_ascii_whitespace) {
        index += 1;
    }
    index
}

fn quoted_end(bytes: &[u8], start: usize) -> (usize, usize) {
    let is_doubled = bytes.get(start + 1) == Some(&b'\'') && bytes.get(start + 2) != Some(&b'\'');
    let width = if is_doubled { 2 } else { 1 };
    let from = start + width;
    let mut index = from;
    while let Some(byte) = bytes.get(index) {
        match byte {
            b'\\' => index += 2,
            b'\'' if is_doubled => {
                if bytes.get(index + 1) == Some(&b'\'') {
                    return (from, index);
                }
                return if index == from {
                    (from, from)
                } else {
                    (from, index)
                };
            }
            b'\'' if bytes.get(index + 1) == Some(&b'\'') => index += 2,
            b'\'' => return (from, index),
            _ => index += 1,
        }
    }
    (from, bytes.len())
}

fn plain_end(bytes: &[u8], start: usize, is_in_array: bool, is_in_address: bool) -> usize {
    let mut index = start;
    while let Some(byte) = bytes.get(index) {
        let after = bytes.get(index + 1);
        match byte {
            b'\\' if after.is_some() => {
                index += 2;
                continue;
            }
            b'\'' if after == Some(&b'\'') => {
                index += 2;
                continue;
            }
            b'\'' | b'"' if !after.is_some_and(u8::is_ascii_alphanumeric) => break,
            _ => {}
        }
        let is_end = byte.is_ascii_whitespace()
            || (is_in_array && matches!(byte, b',' | b'}'))
            || (is_in_address && *byte == b'&');
        if is_end {
            break;
        }
        index += 1;
    }
    index.min(bytes.len())
}

fn dollar_quoted(text: &str, start: usize) -> Option<Range<usize>> {
    let rest = text.get(start..)?.strip_prefix('$')?;
    let tag_length = rest.find('$')?;
    let is_tag = rest
        .get(..tag_length)?
        .chars()
        .all(|character| character.is_alphanumeric() || character == '_');
    if !is_tag {
        return None;
    }
    let from = start + tag_length + 2;
    let tag = text.get(start..from)?;
    let length = text.get(from..)?.find(tag)?;
    Some(from..from + length)
}

fn value_after(
    text: &str,
    lowercase_bytes: &[u8],
    key_start: usize,
    key_end: usize,
) -> Option<Range<usize>> {
    let bytes = text.as_bytes();
    let mut word_end = key_end;
    while bytes
        .get(word_end)
        .is_some_and(|byte| byte.is_ascii_alphanumeric() || *byte == b'_')
    {
        word_end += 1;
    }
    if lowercase_bytes
        .get(key_end..word_end)
        .and_then(|rest| std::str::from_utf8(rest).ok())
        .is_some_and(|rest| PUBLIC_ENDINGS.iter().any(|ending| rest.ends_with(ending)))
    {
        return None;
    }
    let mut index = word_end;
    if bytes.get(index) == Some(&b'"') {
        index += 1;
    }
    let after_word = index;
    index = skip_spaces(bytes, index);
    let mut has_sign = bytes.get(index) == Some(&b'=');
    if has_sign {
        index = skip_spaces(bytes, index + 1);
    } else if index > after_word
        && lowercase_bytes.get(index..).is_some_and(|rest| {
            rest.starts_with(b"to") && rest.get(2).is_some_and(u8::is_ascii_whitespace)
        })
    {
        let quoted = skip_spaces(bytes, index + 2);
        if matches!(bytes.get(quoted), Some(b'\'' | b'$' | b'E' | b'e')) {
            has_sign = matches!(bytes.get(quoted), Some(b'\'' | b'$'));
            index = quoted;
        }
    }
    if matches!(bytes.get(index), Some(b'E' | b'e')) && bytes.get(index + 1) == Some(&b'\'') {
        index += 1;
    } else if matches!(bytes.get(index), Some(b'U' | b'u'))
        && bytes.get(index + 1) == Some(&b'&')
        && bytes.get(index + 2) == Some(&b'\'')
    {
        index += 2;
    }
    if index > after_word
        && let Some(found) = dollar_quoted(text, index)
    {
        return (!found.is_empty()).then_some(found);
    }
    if bytes.get(index) == Some(&b'\'') {
        if !has_sign && index == after_word {
            return None;
        }
        let (from, to) = quoted_end(bytes, index);
        return (from < to).then_some(from..to);
    }
    if !has_sign {
        return None;
    }
    let word_start = lowercase_bytes
        .get(..key_start)
        .unwrap_or_default()
        .iter()
        .rposition(|byte| !byte.is_ascii_alphanumeric() && *byte != b'_');
    let before = word_start.and_then(|index| bytes.get(index));
    let is_in_array = matches!(before, Some(b'{' | b','));
    let is_in_address = matches!(before, Some(b'?' | b'&'));
    let end = plain_end(bytes, index, is_in_array, is_in_address);
    (index < end).then_some(index..end)
}

fn address_passwords(text: &str) -> Vec<Range<usize>> {
    let mut password_ranges = Vec::new();
    for (scheme_end, _) in text.match_indices("://") {
        let start = scheme_end + 3;
        let rest = text.get(start..).unwrap_or_default();
        let length = rest
            .match_indices(|character: char| {
                character.is_whitespace() || matches!(character, '/' | '\'' | '"')
            })
            .scan(None, |last_quote, (place, password_ranges)| {
                let is_doubled = password_ranges == "'"
                    && (rest.as_bytes().get(place + 1) == Some(&b'\'')
                        || *last_quote == place.checked_sub(1));
                *last_quote = is_doubled.then_some(place);
                Some((place, is_doubled))
            })
            .find(|(_, is_doubled)| !is_doubled)
            .map_or(rest.len(), |(place, _)| place);
        let place = rest.get(..length).unwrap_or_default();
        let Some(at_sign) = place.rfind('@') else {
            continue;
        };
        if let Some(colon) = place.get(..at_sign).and_then(|user| user.find(':'))
            && colon + 1 < at_sign
        {
            password_ranges.push(start + colon + 1..start + at_sign);
        }
    }
    password_ranges
}

fn secret_ranges(text: &str) -> Vec<Range<usize>> {
    let lower = text.to_ascii_lowercase();
    let mut ranges = address_passwords(text);
    for key in SECRET_WORDS {
        ranges.extend(lower.match_indices(key).filter_map(|(start, word)| {
            value_after(text, lower.as_bytes(), start, start + word.len())
        }));
    }
    ranges.sort_by_key(|range| (range.start, std::cmp::Reverse(range.end)));
    let mut separate_ranges: Vec<Range<usize>> = Vec::new();
    for range in ranges {
        if separate_ranges
            .last()
            .is_none_or(|last| range.start >= last.end)
        {
            separate_ranges.push(range);
        }
    }
    separate_ranges
}

#[must_use]
pub fn text_without_secrets(text: &str) -> String {
    let ranges = secret_ranges(text);
    if ranges.is_empty() {
        return text.to_owned();
    }
    let mut out = String::with_capacity(text.len());
    let mut position = 0;
    for range in ranges {
        out.push_str(text.get(position..range.start).unwrap_or_default());
        out.push_str(HIDDEN);
        position = range.end;
    }
    out.push_str(text.get(position..).unwrap_or_default());
    out
}

#[must_use]
pub fn sql_without_secrets(kind: &str, sql: &str) -> String {
    if may_hold_a_connection(kind) {
        text_without_secrets(sql)
    } else {
        sql.to_owned()
    }
}

fn percent_decoded(text: &str) -> Option<String> {
    let mut decoded_bytes = Vec::with_capacity(text.len());
    let mut bytes = text.bytes();
    while let Some(byte) = bytes.next() {
        if byte != b'%' {
            decoded_bytes.push(byte);
            continue;
        }
        let pair = [bytes.next()?, bytes.next()?];
        let digits = std::str::from_utf8(&pair).ok()?;
        decoded_bytes.push(u8::from_str_radix(digits, 16).ok()?);
    }
    String::from_utf8(decoded_bytes).ok()
}

#[must_use]
pub fn secrets_in(text: &str) -> Vec<String> {
    let mut words = Vec::new();
    for range in secret_ranges(text) {
        let raw = text.get(range).unwrap_or_default();
        words.push(raw.to_owned());
        words.push(raw.replace("''", "'"));
        words.push(
            raw.replace("''", "'")
                .replace("\\\\", "\\")
                .replace("\\'", "'"),
        );
        words.extend(percent_decoded(raw));
    }
    words.retain(|word| !word.is_empty() && word != HIDDEN);
    words.sort_by_key(|word| std::cmp::Reverse(word.len()));
    words.dedup();
    words
}

#[must_use]
pub fn hide(text: &str, words: &[String]) -> String {
    words.iter().fold(text.to_owned(), |text, word| {
        text.replace(word.as_str(), HIDDEN)
    })
}

#[must_use]
pub fn error_without_secrets(
    error: crate::error::Error,
    kind: &str,
    sql: &str,
) -> crate::error::Error {
    if !may_hold_a_connection(kind) {
        return error;
    }
    match error {
        crate::error::Error::SqlFailed { sqlstate, message } => crate::error::Error::SqlFailed {
            sqlstate,
            message: text_without_secrets(&hide(&message, &secrets_in(sql))),
        },
        other => other,
    }
}

#[must_use]
pub fn arguments_without_secrets(
    arguments: &rmcp::model::JsonObject,
) -> (rmcp::model::JsonObject, bool) {
    let mut kept = rmcp::model::JsonObject::new();
    let mut is_changed = false;
    for (name, argument) in arguments {
        let shown = match argument {
            serde_json::Value::String(text) if is_secret_name(name) => {
                is_changed |= !text.is_empty();
                continue;
            }
            serde_json::Value::String(text) => {
                let shown = text_without_secrets(text);
                if shown != *text && name != "sql" {
                    is_changed = true;
                    continue;
                }
                serde_json::Value::String(shown)
            }
            serde_json::Value::Object(fields) => {
                let (fields, has_secret) = arguments_without_secrets(fields);
                is_changed |= has_secret;
                serde_json::Value::Object(fields)
            }
            other => other.clone(),
        };
        kept.insert(name.clone(), shown);
    }
    (kept, is_changed)
}

#[must_use]
pub fn quoted_connection_value(text: &str) -> String {
    format!("'{}'", text.replace('\\', "\\\\").replace('\'', "\\'"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_password_is_hidden_in_every_form_of_a_connection_string() {
        for text in [
            "host=a password=hunter2 dbname=x",
            "host=a password = 'hunter2' dbname=x",
            "host=a sslpassword=hunter2",
            "host=a password='hun\\'ter2' user=b",
            "postgresql://ann:hunter2@db.example/app",
            "postgresql://db.example/app?user=ann&password=hunter2&sslmode=require",
            "{user=ann,password=hunter2}",
            "{password=hunter2,user=ann}",
            "CREATE USER MAPPING FOR a SERVER s OPTIONS (user 'a', password 'hunter2')",
            "ALTER USER MAPPING FOR a SERVER s OPTIONS (SET \"password\" 'hunter2')",
            "CREATE SUBSCRIPTION s CONNECTION 'host=a password=hunter2' PUBLICATION p",
            "CREATE SUBSCRIPTION s CONNECTION 'host=a password=''hunter2'' dbname=x' PUBLICATION p",
            "CREATE USER MAPPING FOR a SERVER s OPTIONS (password E'hunter2\\\\')",
            "host=a password=hun\\ ter2 dbname=x",
            "host=a password=hun'ter2 dbname=x",
            "{\"password=hun\\\"ter2\",user=ann}",
            "postgresql://ann:hun?ter2@db.example/app",
            "CONNECTION 'postgresql://ann:hun''ter2@db.example/app' PUBLICATION p",
            "ALTER ROLE a PASSWORD $x$hun'ter2$x$",
            "ALTER ROLE a PASSWORD U&'hunter2'",
            "ALTER DATABASE a SET \"app\".\"api_token\" TO 'hunter2'",
            "SET app.secret = 'hunter2'",
        ] {
            let shown = text_without_secrets(text);
            assert!(!shown.contains("ter2"), "{shown}");
            assert!(shown.contains(HIDDEN), "{shown}");
            assert!(!secrets_in(text).is_empty(), "{text}");
        }
        assert_eq!(
            text_without_secrets("host=a password=hunter2 dbname=x"),
            "host=a password=*** dbname=x"
        );
        assert_eq!(
            text_without_secrets(
                "CREATE SUBSCRIPTION s CONNECTION 'host=a password=''hunter2'' dbname=x' PUBLICATION p"
            ),
            "CREATE SUBSCRIPTION s CONNECTION 'host=a password=''***'' dbname=x' PUBLICATION p"
        );
    }

    #[test]
    fn a_text_without_a_password_stays_as_it_is() {
        for text in [
            "host=a dbname=x user=ann",
            "SELECT password FROM users WHERE password IS NOT NULL",
            "OPTIONS (password_required 'false')",
            "password_required=false",
            "postgresql://ann@db.example/app",
            "the token bucket is full",
            "SET password_encryption = 'scram-sha-256'",
            "ALTER SYSTEM SET ssl_passphrase_command_supports_reload TO on",
            "postgresql://db.example?sslmode=require",
        ] {
            assert_eq!(text_without_secrets(text), text);
        }
        let update = "UPDATE app.users SET token = 'abc'";
        assert_eq!(sql_without_secrets("UpdateStmt", update), update);
    }

    #[test]
    fn an_error_text_loses_the_password_of_its_statement() {
        let sql = "CREATE SUBSCRIPTION s CONNECTION 'host=a password=p%40ss%20w' PUBLICATION p";
        let error = crate::error::Error::SqlFailed {
            sqlstate: Some("42601".to_owned()),
            message: "missing \"=\" after \"p%40ss%20w\" and p@ss w".to_owned(),
        };
        let shown = error_without_secrets(error, "CreateSubscriptionStmt", sql).to_string();
        assert!(
            !shown.contains("ss%20w") && !shown.contains("p@ss w"),
            "{shown}"
        );
    }

    #[test]
    fn a_retry_never_repeats_a_password() {
        let arguments = serde_json::json!({
            "name": "s", "password": "hunter2", "connection": "host=a password=hunter2",
            "options": {"user": "ann", "password": "hunter2"}, "port": 5
        });
        let (kept, is_changed) = arguments_without_secrets(arguments.as_object().unwrap());
        assert!(is_changed);
        assert!(!serde_json::to_string(&kept).unwrap().contains("hunter2"));
        assert_eq!(kept["options"]["user"], "ann");
        assert_eq!(kept["port"], 5);
    }
}
