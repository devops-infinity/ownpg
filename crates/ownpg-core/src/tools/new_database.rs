use std::time::Duration;

use serde_json::{Value, json};

use super::change::{self, RequiredPrivilege, next_call};
use super::listing::{field, missing_object, read_objects};
use super::{Call, ToolFailure};
use crate::error::Result;
use crate::render::{quote_identifier, quote_literal};
use crate::tool_specs;

const CREATE_TIMEOUT: Duration = Duration::from_secs(600);

pub(super) async fn exists(call: &Call, name: &str) -> Result<bool> {
    let sql = format!(
        "SELECT (EXISTS (SELECT 1 FROM pg_catalog.pg_database WHERE datname = {}))::text",
        quote_literal(name)
    );
    Ok(change::fetch_text(call, &sql, "").await?.as_deref() == Some("true"))
}

const EMPTY_TEMPLATE: &str = "template0";

pub(super) struct LikeAnother {
    pub(super) sql: String,
    pub(super) is_source_gone: bool,
}

pub(super) fn missing_extension_note(status: &str, steps: &str) -> Option<String> {
    let is_lacking = status.contains("does not exist") && !status.contains("role \"");
    is_lacking.then(|| {
        format!(
            "The archive holds no extension, as every dump of one schema or of single tables. When the missing name comes from one, {steps}"
        )
    })
}

pub(super) async fn create_like_sql(call: &Call, source: &str, name: &str) -> Result<LikeAnother> {
    let rows = read_objects(
        call,
        "SELECT pg_catalog.pg_encoding_to_char(d.encoding)::text AS encoding, d.datcollate::text AS collation, d.datctype::text AS characters, \
         coalesce(pg_catalog.to_jsonb(d)->>'datlocprovider', 'c') AS provider, coalesce(pg_catalog.to_jsonb(d)->>'datlocale', pg_catalog.to_jsonb(d)->>'daticulocale') AS locale, \
         d.datname::text AS name \
         FROM pg_catalog.pg_database d WHERE d.datname IN ($1, $2) ORDER BY (d.datname = $1) DESC",
        &[&source.to_owned(), &EMPTY_TEMPLATE.to_owned()],
    )
    .await?;
    let row = rows
        .first()
        .ok_or_else(|| missing_object("database", "database", source))?;
    let provider = match field(row, "provider") {
        "i" => format!(
            " LOCALE_PROVIDER = icu ICU_LOCALE = {}",
            quote_literal(field(row, "locale"))
        ),
        "b" => format!(
            " LOCALE_PROVIDER = builtin BUILTIN_LOCALE = {}",
            quote_literal(field(row, "locale"))
        ),
        _ => String::new(),
    };
    Ok(LikeAnother {
        sql: format!(
            "CREATE DATABASE {} TEMPLATE = {EMPTY_TEMPLATE} ENCODING = {} LC_COLLATE = {} LC_CTYPE = {}{provider}",
            quote_identifier(name),
            quote_literal(field(row, "encoding")),
            quote_literal(field(row, "collation")),
            quote_literal(field(row, "characters"))
        ),
        is_source_gone: field(row, "name") != source,
    })
}

pub(super) async fn create(call: &Call, sql: &str) -> std::result::Result<(), ToolFailure> {
    let made = call
        .engine()
        .run_write_with(
            sql,
            call.caps(1),
            &call.principal,
            None,
            true,
            Some(CREATE_TIMEOUT),
        )
        .await;
    let Err(error) = made else {
        return Ok(());
    };
    let role = change::connected_role(call).await;
    let required_privilege = RequiredPrivilege {
        needed: "the CREATEDB attribute".to_owned(),
        statement: format!("ALTER ROLE {} CREATEDB", quote_identifier(&role)),
    };
    Err(change::with_required_privilege(call, error.into(), &required_privilege).await)
}

pub(super) async fn drop_after_failure(
    call: &Call,
    name: &str,
    failure: ToolFailure,
) -> ToolFailure {
    let Err(error) = crate::engine::outside_the_call(drop_made(call, name)).await else {
        return failure;
    };
    tracing::warn!(%error, database = name, "a database that was made for this call is still there");
    let retry = next_call(
        call,
        tool_specs::PG_DATABASE.name,
        json!({"operation": "drop", "name": name, "force": true}),
        "removes the unfinished database",
    )
    .and_then(|typed| serde_json::to_value(typed).ok());
    let mut calls = failure.next_calls().to_vec();
    calls.extend(retry);
    failure
        .with_note(format!(
            "The database `{name}` that this call made is still there, because it could not be dropped ({error}); pg_database drop removes it."
        ))
        .with_next_calls(calls)
}

pub(super) async fn drop_made(call: &Call, name: &str) -> Result<()> {
    call.context.databases.release(name).await;
    let sql = format!(
        "DROP DATABASE IF EXISTS {} WITH (FORCE)",
        quote_identifier(name)
    );
    let mut dropped = drop_once(call, &sql).await;
    if dropped.is_err() {
        dropped = drop_once(call, &sql).await;
    }
    dropped
}

async fn drop_once(call: &Call, sql: &str) -> Result<()> {
    call.engine()
        .run_write_with(
            sql,
            call.caps(1),
            &call.principal,
            None,
            true,
            Some(CREATE_TIMEOUT),
        )
        .await
        .map(|_| ())
}

pub(super) async fn call_in_database(call: &Call, name: &str) -> Result<Call> {
    let mut target_call = call.clone();
    target_call.context.engine = call.context.databases.open(name).await?;
    Ok(target_call)
}

pub(super) async fn may_drop_public(call: &Call) -> Result<bool> {
    if call.engine().features().major() >= 15 {
        return Ok(true);
    }
    let sql = "SELECT pg_catalog.pg_has_role(10::pg_catalog.oid, 'USAGE')::text";
    Ok(super::change::fetch_text(call, sql, "").await?.as_deref() == Some("true"))
}

pub(super) async fn drop_public(call: &Call, name: &str) -> Result<()> {
    let target_call = call_in_database(call, name).await?;
    target_call
        .engine()
        .run_write(
            "DROP SCHEMA IF EXISTS public",
            target_call.caps(1),
            &target_call.principal,
            None,
            false,
        )
        .await
        .map(|_| ())
}

pub(super) async fn create_missing_schema(
    target_call: &Call,
    schema: &str,
) -> std::result::Result<bool, ToolFailure> {
    let sql = format!(
        "SELECT (EXISTS (SELECT 1 FROM pg_catalog.pg_namespace WHERE nspname = {}))::text",
        quote_literal(schema)
    );
    if change::fetch_text(target_call, &sql, "").await?.as_deref() == Some("true") {
        return Ok(false);
    }
    let made = target_call
        .engine()
        .run_write(
            &format!("CREATE SCHEMA {}", quote_identifier(schema)),
            target_call.caps(1),
            &target_call.principal,
            None,
            false,
        )
        .await;
    let Err(error) = made else {
        return Ok(true);
    };
    let database = quote_identifier(&target_call.settings().database.value);
    let role = change::connected_role(target_call).await;
    let required_privilege = RequiredPrivilege {
        needed: format!("CREATE on the database {database}"),
        statement: format!(
            "GRANT CREATE ON DATABASE {database} TO {}",
            quote_identifier(&role)
        ),
    };
    Err(change::with_required_privilege(target_call, error.into(), &required_privilege).await)
}

pub(super) async fn count_table_rows(
    target_call: &Call,
    schema: &str,
    tables: &[String],
) -> Result<serde_json::Map<String, Value>> {
    let mut counts = serde_json::Map::new();
    for table in tables {
        let sql = format!(
            "SELECT count(*)::text FROM {}.{}",
            quote_identifier(schema),
            quote_identifier(table)
        );
        let row_count = change::fetch_text(target_call, &sql, "").await?;
        let row_count = row_count
            .and_then(|text| text.parse::<u64>().ok())
            .unwrap_or_default();
        counts.insert(table.clone(), Value::from(row_count));
    }
    Ok(counts)
}

pub(super) async fn plain_tables(target_call: &Call, schema: &str) -> Result<Vec<String>> {
    let rows = read_objects(
        target_call,
        "SELECT c.relname::text AS name FROM pg_catalog.pg_class c JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace WHERE n.nspname = $1 AND c.relkind IN ('r', 'p') AND NOT c.relispartition ORDER BY 1",
        &[&schema.to_owned()],
    )
    .await?;
    Ok(rows
        .iter()
        .map(|row| field(row, "name").to_owned())
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_missing_role_is_not_told_as_a_missing_extension() {
        let steps = "add it.";
        for status in [
            "code 1: pg_restore: error: could not execute query: ERROR:  type \"public.citext\" does not exist",
            "code 1: ERROR:  function app.uuid_generate_v4() does not exist",
        ] {
            let note = missing_extension_note(status, steps).unwrap();
            assert!(note.ends_with("add it."), "{note}");
        }
        for status in [
            "code 1: pg_restore: error: could not execute query: ERROR:  role \"app_owner\" does not exist",
            "code 1: ERROR:  relation \"t\" already exists",
        ] {
            assert_eq!(missing_extension_note(status, steps), None, "{status}");
        }
    }
}
