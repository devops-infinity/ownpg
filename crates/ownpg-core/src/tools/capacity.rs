use futures_util::future::BoxFuture;
use schemars::JsonSchema;
use serde::Serialize;

use super::catalog;
use super::{Call, Outcome, Route, ToolOutput, route};
use crate::error::{Error, Result};
use crate::render::quote_literal;
use crate::shape::UNTRUSTED_NOTICE;
use crate::tool_specs;

const CAPACITY_DESCRIPTION: &str = "Report capacity for the connected database: its on-disk size, the ten largest tables and materialized views in the schema of the call by total relation size, client connections used against max_connections, the temporary bytes this database has written, WAL bytes on disk when the role may read them, and the age of the oldest open transaction. When the role cannot list the WAL directory, wal_bytes is null and wal_unread says why. Without pg_read_all_stats the role sees its own sessions only, so connections_used and oldest_transaction_seconds are null and statistics_unread says why.";

const SUMMARY_SQL: &str = "SELECT \
     pg_catalog.current_database()::text, \
     pg_catalog.pg_database_size(pg_catalog.current_database())::int8, \
     (SELECT count(*) FROM pg_catalog.pg_stat_activity WHERE backend_type = 'client backend')::int8, \
     pg_catalog.current_setting('max_connections')::int8, \
     COALESCE((SELECT temp_bytes FROM pg_catalog.pg_stat_database \
               WHERE datname = pg_catalog.current_database()), 0)::int8, \
     COALESCE((SELECT max(EXTRACT(EPOCH FROM pg_catalog.now() - xact_start)) \
               FROM pg_catalog.pg_stat_activity \
               WHERE backend_type = 'client backend' AND xact_start IS NOT NULL), 0)::int8";

const WAL_SQL: &str = "SELECT COALESCE(sum(size), 0)::int8 FROM pg_catalog.pg_ls_waldir()";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, JsonSchema)]
pub struct TableSize {
    pub name: String,
    pub total_bytes: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, JsonSchema)]
pub struct CapacityReport {
    pub database: String,
    pub database_bytes: i64,
    pub tables: Vec<TableSize>,
    pub connections_used: Option<i64>,
    pub connections_max: i64,
    pub temp_bytes: i64,
    pub wal_bytes: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub wal_unread: Option<String>,
    pub oldest_transaction_seconds: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub statistics_unread: Option<String>,
}

fn shown_or_unknown(count: Option<i64>, unit: &str) -> String {
    count.map_or_else(|| "unknown".to_owned(), |count| format!("{count}{unit}"))
}

impl CapacityReport {
    fn render(&self) -> String {
        let mut text = format!(
            "{UNTRUSTED_NOTICE}\ndatabase: {}\ndatabase bytes: {}\nconnections: {} of {}\ntemp bytes: {}\nwal bytes: {}\noldest transaction: {}\n",
            self.database,
            self.database_bytes,
            shown_or_unknown(self.connections_used, ""),
            self.connections_max,
            self.temp_bytes,
            match (self.wal_bytes, &self.wal_unread) {
                (Some(bytes), _) => bytes.to_string(),
                (None, Some(reason)) => format!("not read ({reason})"),
                (None, None) => "not read".to_owned(),
            },
            shown_or_unknown(self.oldest_transaction_seconds, " s")
        );
        if let Some(reason) = &self.statistics_unread {
            text.push_str(&format!("statistics not read: {reason}\n"));
        }
        for table in &self.tables {
            text.push_str(&format!("{}  {} bytes\n", table.name, table.total_bytes));
        }
        text
    }
}

pub(crate) fn tables_sql(schema: &str) -> String {
    format!(
        "SELECT n.nspname || '.' || c.relname AS name, \
         pg_catalog.pg_total_relation_size(c.oid)::int8 AS total_bytes \
         FROM pg_catalog.pg_class c JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace \
         WHERE n.nspname = {} AND c.relkind IN ('r', 'm', 'p') \
         ORDER BY total_bytes DESC, name LIMIT 10",
        quote_literal(schema)
    )
}

async fn summary(call: &Call) -> Result<(String, i64, i64, i64, i64, i64)> {
    let rows = call.engine().catalog_rows(SUMMARY_SQL, &[]).await?;
    let Some(row) = rows.first() else {
        return Err(Error::ProtocolFailed {
            detail: "the capacity query returned no row".to_owned(),
        });
    };
    Ok((
        catalog::read_column::<String>(row, 0)?,
        catalog::read_column::<i64>(row, 1)?,
        catalog::read_column::<i64>(row, 2)?,
        catalog::read_column::<i64>(row, 3)?,
        catalog::read_column::<i64>(row, 4)?,
        catalog::read_column::<i64>(row, 5)?,
    ))
}

async fn tables(call: &Call) -> Result<Vec<TableSize>> {
    let schema = call.settings().schema.value.clone();
    let rows = call
        .engine()
        .catalog_rows(&tables_sql(&schema), &[])
        .await?;
    let mut sizes = Vec::new();
    for row in &rows {
        sizes.push(TableSize {
            name: catalog::read_column(row, 0)?,
            total_bytes: catalog::read_column(row, 1)?,
        });
    }
    Ok(sizes)
}

async fn wal_bytes(call: &Call) -> Result<i64> {
    let rows = call.engine().catalog_rows(WAL_SQL, &[]).await?;
    let row = rows.first().ok_or_else(|| Error::ProtocolFailed {
        detail: "the size of the WAL has no row".to_owned(),
    })?;
    catalog::read_column::<i64>(row, 0)
}

pub fn capacity(call: Call, _args: super::health::NoArgs) -> BoxFuture<'static, Outcome> {
    Box::pin(async move {
        let (
            database,
            database_bytes,
            connections_used,
            connections_max,
            temp_bytes,
            oldest_transaction_seconds,
        ) = summary(&call).await?;
        let statistics_unread = super::monitoring::hidden_statistics(call.engine()).await?;
        let is_seen = statistics_unread.is_none();
        let tables = tables(&call).await?;
        let (wal_bytes, wal_unread) = match wal_bytes(&call).await {
            Ok(bytes) => (Some(bytes), None),
            Err(error) => (None, Some(error.to_string())),
        };
        let payload = CapacityReport {
            database,
            database_bytes,
            tables,
            connections_used: is_seen.then_some(connections_used),
            connections_max,
            temp_bytes,
            wal_bytes,
            wal_unread,
            oldest_transaction_seconds: is_seen.then_some(oldest_transaction_seconds),
            statistics_unread,
        };
        let text = payload.render();
        Ok(ToolOutput::structured(&payload, text)?.into())
    })
}

pub fn routes() -> Result<Vec<Route>> {
    Ok(vec![route::<super::health::NoArgs, CapacityReport, _>(
        &tool_specs::PG_CAPACITY,
        CAPACITY_DESCRIPTION,
        capacity,
    )?])
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::render::verify;

    #[test]
    fn every_capacity_statement_parses_as_one_select() {
        for statement in [
            SUMMARY_SQL.to_owned(),
            tables_sql("app"),
            tables_sql("it's"),
        ] {
            let parsed = verify(&statement, &["SelectStmt"]).unwrap();
            assert!(parsed.refusals.is_empty(), "{statement}");
        }
        let wal = crate::classify::classify(WAL_SQL).unwrap();
        assert_eq!(wal.kind, "SelectStmt");
    }

    #[test]
    fn hidden_statistics_are_unknown_and_never_a_number() {
        let report = CapacityReport {
            database: "app".to_owned(),
            database_bytes: 1,
            tables: Vec::new(),
            connections_used: None,
            connections_max: 100,
            temp_bytes: 0,
            wal_bytes: Some(1),
            wal_unread: None,
            oldest_transaction_seconds: None,
            statistics_unread: Some(super::super::monitoring::note_of_hidden_statistics("app")),
        };
        let text = report.render();
        assert!(text.contains("connections: unknown of 100"), "{text}");
        assert!(text.contains("oldest transaction: unknown"), "{text}");
        assert!(text.contains("GRANT pg_read_all_stats"), "{text}");
    }

    #[test]
    fn the_table_statement_scopes_to_the_quoted_schema_and_caps_at_ten() {
        let sql = tables_sql("it's");
        assert!(sql.contains("n.nspname = 'it''s'"));
        assert!(sql.contains("LIMIT 10"));
        assert!(sql.contains("relkind IN ('r', 'm', 'p')"));
    }
}
