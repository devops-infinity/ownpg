use std::sync::Arc;
use std::time::Duration;

use crate::engine::Engine;
use crate::error::{Error, Result};
use crate::notices::{NoticeBoard, SAVED_TABLES};
use crate::render::quote_identifier;
use crate::shape::Caps;
use crate::tools::Call;

const CONVERSION_TIMEOUT: Duration = Duration::from_secs(10);
const CONVERTER: &str = "ownpg";
const HAS_THE_NEW_FORM: &str = "the tables of an earlier release have the new form";

const OLDER_TABLES_SQL: &str = "SELECT n.nspname::text, c.relname::text FROM pg_catalog.pg_class c \
     JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace \
     WHERE c.relkind = 'r' AND (\
       (c.relname = 'ownpg_migrations' AND (SELECT count(*) FROM pg_catalog.pg_attribute a \
          WHERE a.attrelid = c.oid AND NOT a.attisdropped AND a.attname IN ('is_in_transaction', 'state', 'started_at')) < 3 \
          AND EXISTS (SELECT 1 FROM pg_catalog.pg_attribute a WHERE a.attrelid = c.oid AND a.attname = 'fingerprint')) \
       OR (c.relname = 'ownpg_approvals' AND (SELECT count(*) FROM pg_catalog.pg_attribute a \
          WHERE a.attrelid = c.oid AND NOT a.attisdropped AND a.attname IN ('requested_by', 'decided_by', 'checksum')) < 3 \
          AND EXISTS (SELECT 1 FROM pg_catalog.pg_attribute a WHERE a.attrelid = c.oid AND a.attname = 'subject'))) \
     ORDER BY 1, 2";

pub(crate) fn conversion(schema: &str, table: &str) -> String {
    let columns = if table == "ownpg_migrations" {
        "ADD COLUMN IF NOT EXISTS is_in_transaction boolean NOT NULL DEFAULT true, ADD COLUMN IF NOT EXISTS state text NOT NULL DEFAULT 'applied', ADD COLUMN IF NOT EXISTS started_at timestamptz"
    } else {
        "ADD COLUMN IF NOT EXISTS requested_by text NOT NULL DEFAULT '', ADD COLUMN IF NOT EXISTS decided_by text NOT NULL DEFAULT '', ADD COLUMN IF NOT EXISTS checksum text NOT NULL DEFAULT ''"
    };
    format!(
        "ALTER TABLE {}.{} {columns}",
        quote_identifier(schema),
        quote_identifier(table)
    )
}

pub(crate) async fn older_tables(engine: &Engine) -> Result<Vec<(String, String)>> {
    let settings = engine.settings();
    let mut tables = Vec::new();
    for row in engine.catalog_rows(OLDER_TABLES_SQL, &[]).await? {
        let text = |index: usize| {
            row.try_get::<_, String>(index)
                .map_err(|error| Error::ProtocolFailed {
                    detail: error.to_string(),
                })
        };
        let schema = text(0)?;
        if settings.reach().admits(&schema) {
            tables.push((schema, text(1)?));
        }
    }
    Ok(tables)
}

pub(crate) async fn note_a_conversion(call: &Call) {
    let notices = &call.context.notices;
    if !notices.is_failing(&SAVED_TABLES) {
        return;
    }
    match older_tables(call.context.databases.served()).await {
        Ok(tables) if tables.is_empty() => notices.recovered(&SAVED_TABLES, HAS_THE_NEW_FORM),
        Ok(_) => {}
        Err(error) => {
            tracing::debug!(%error, "whether every saved table has the new form could not be read");
        }
    }
}

pub(super) async fn convert(engine: Arc<Engine>, notices: Arc<NoticeBoard>) -> Vec<String> {
    if !engine.settings().mode.value.allows_writes() || engine.is_absent() {
        return Vec::new();
    }
    let tables = match older_tables(&engine).await {
        Ok(tables) => tables,
        Err(error) => {
            notices.failing(
                SAVED_TABLES
                    .report("whether tables of an earlier release are here could not be read")
                    .because(&error.to_string()),
            );
            return Vec::new();
        }
    };
    let caps = Caps {
        row_cap: 1,
        byte_cap: usize::MAX,
        cell_cap: usize::MAX,
    };
    let mut converted = Vec::new();
    let mut failures = Vec::new();
    for (schema, table) in tables {
        let sql = conversion(&schema, &table);
        let altered = engine
            .run_write_with(&sql, caps, CONVERTER, None, false, Some(CONVERSION_TIMEOUT))
            .await;
        match altered {
            Ok(_) => {
                tracing::info!(
                    schema,
                    table,
                    "a table of an earlier release has the new form now"
                );
                converted.push(format!("{schema}.{table}"));
            }
            Err(error) => failures.push(format!("{schema}.{table}: {error}")),
        }
    }
    if failures.is_empty() {
        notices.recovered(&SAVED_TABLES, HAS_THE_NEW_FORM);
    } else {
        notices.failing(
            SAVED_TABLES
                .report(
                    "a table that an earlier release of OwnPG made could not be moved to the new form",
                )
                .because(&failures.join("; ")),
        );
    }
    converted
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn each_older_table_gets_the_columns_it_lacks() {
        for (table, column) in [
            ("ownpg_migrations", "is_in_transaction"),
            ("ownpg_migrations", "state text NOT NULL DEFAULT 'applied'"),
            ("ownpg_migrations", "started_at timestamptz"),
            ("ownpg_approvals", "checksum"),
        ] {
            let sql = conversion("My Schema", table);
            assert!(
                sql.starts_with(&format!("ALTER TABLE \"My Schema\".\"{table}\" ")),
                "{sql}"
            );
            assert!(sql.contains(column), "{sql}");
            crate::render::verify(&sql, &["AlterTableStmt"]).unwrap();
        }
    }
}
