use std::collections::BTreeMap;

use super::super::change::{self, first_cell_text};
use super::super::ddl::run_ddl;
use super::super::{Call, ToolFailure, catalog};
use crate::error::{Error, Result};
use crate::render::{quote_identifier, quote_literal};
use crate::server::saved_tables;

pub(super) const REGISTRY_TABLE: &str = "ownpg_migrations";

const NEWER_COLUMN_COUNT: &str = "3";

const STANDING: &str = "coalesce(pg_catalog.to_jsonb(r)->>'state', 'applied') || ' ' || coalesce(extract(epoch FROM (pg_catalog.to_jsonb(r)->>'started_at')::timestamptz)::text, '')";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum RecordState {
    Applied,
    Applying,
    Undoing,
}

impl RecordState {
    pub(super) const ALL: [Self; 3] = [Self::Applied, Self::Applying, Self::Undoing];

    pub(super) const fn as_str(self) -> &'static str {
        match self {
            Self::Applied => "applied",
            Self::Applying => "applying",
            Self::Undoing => "undoing",
        }
    }

    pub(super) fn of_standing(standing: &str) -> Self {
        let word = standing.split(' ').next().unwrap_or_default();
        Self::ALL
            .into_iter()
            .find(|state| state.as_str() == word)
            .unwrap_or(Self::Applying)
    }

    pub(super) fn is_finished(self) -> bool {
        self == Self::Applied
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct RegistryRow {
    pub(super) checksum: String,
    pub(super) applied_at: Option<String>,
    pub(super) is_in_transaction: bool,
    pub(super) started_at: Option<String>,
    pub(super) standing: String,
    pub(super) place: i64,
}

impl RegistryRow {
    pub(super) fn state(&self) -> RecordState {
        RecordState::of_standing(&self.standing)
    }
}

pub(super) type History = BTreeMap<String, RegistryRow>;

pub(super) fn newest_first(history: &History) -> Vec<String> {
    let mut rows: Vec<(&String, &RegistryRow)> = history.iter().collect();
    rows.sort_by_key(|(_, row)| row.place);
    rows.into_iter()
        .map(|(version, _)| version.clone())
        .collect()
}

pub(super) fn registry_table(schema: &str) -> String {
    format!(
        "{}.{}",
        quote_identifier(schema),
        quote_identifier(REGISTRY_TABLE)
    )
}

pub(super) async fn registry_exists(call: &Call, schema: &str) -> Result<bool> {
    let rows = call
        .engine()
        .catalog_rows("SELECT to_regclass($1)::text", &[&registry_table(schema)])
        .await?;
    Ok(match rows.first() {
        Some(row) => catalog::read_column::<Option<String>>(row, 0)?.is_some(),
        None => false,
    })
}

fn read_sql(schema: &str) -> String {
    format!(
        "SELECT r.version::text, r.checksum::text, r.applied_at::text, \
         coalesce((pg_catalog.to_jsonb(r)->>'is_in_transaction')::boolean, true), \
         pg_catalog.to_jsonb(r)->>'started_at', {STANDING}, \
         pg_catalog.row_number() OVER (ORDER BY r.applied_at DESC, r.version DESC)::int8 \
         FROM {} r ORDER BY r.version",
        registry_table(schema)
    )
}

pub(super) async fn read_registry(call: &Call, schema: &str) -> Result<History> {
    let mut history = History::new();
    for row in call.engine().catalog_rows(&read_sql(schema), &[]).await? {
        history.insert(
            catalog::read_column::<String>(&row, 0)?,
            RegistryRow {
                checksum: catalog::read_column::<String>(&row, 1)?,
                applied_at: catalog::read_column::<Option<String>>(&row, 2)?,
                is_in_transaction: catalog::read_column::<bool>(&row, 3)?,
                started_at: catalog::read_column::<Option<String>>(&row, 4)?,
                standing: catalog::read_column::<String>(&row, 5)?,
                place: catalog::read_column::<i64>(&row, 6)?,
            },
        );
    }
    Ok(history)
}

pub(super) fn newest_finished_sql(schema: &str) -> String {
    format!(
        "SELECT r.version::text, r.fingerprint::text FROM {} r WHERE coalesce(pg_catalog.to_jsonb(r)->>'state', 'applied') = 'applied' ORDER BY r.applied_at DESC, r.version DESC LIMIT 1",
        registry_table(schema)
    )
}

pub(super) async fn history_of(call: &Call, schema: &str) -> Result<History> {
    if registry_exists(call, schema).await? {
        read_registry(call, schema).await
    } else {
        Ok(History::new())
    }
}

pub(super) async fn ensure_registry(
    call: &Call,
    tool: &str,
    schema: &str,
) -> std::result::Result<(), ToolFailure> {
    let qualified = registry_table(schema);
    if !registry_exists(call, schema).await? {
        let create = format!(
            "CREATE TABLE IF NOT EXISTS {qualified} (version text PRIMARY KEY, checksum text NOT NULL, applied_at timestamptz NOT NULL DEFAULT now(), fingerprint text NOT NULL, approval_id text NOT NULL DEFAULT '', is_in_transaction boolean NOT NULL DEFAULT true, state text NOT NULL DEFAULT 'applied', started_at timestamptz)"
        );
        let created = run_ddl(call, tool, create, &["CreateStmt"], false, true, "").await;
        if let Err(failure) = created
            && !registry_exists(call, schema).await?
        {
            return Err(failure);
        }
    }
    let sql = format!(
        "SELECT count(*)::text FROM pg_catalog.pg_attribute WHERE attrelid = {}::regclass AND attname IN ('is_in_transaction', 'state', 'started_at') AND NOT attisdropped",
        quote_literal(&qualified)
    );
    if change::fetch_text(call, &sql, "").await?.as_deref() != Some(NEWER_COLUMN_COUNT) {
        let convert = saved_tables::conversion(schema, REGISTRY_TABLE);
        run_ddl(call, tool, convert, &["AlterTableStmt"], false, true, "").await?;
        saved_tables::note_a_conversion(call).await;
    }
    Ok(())
}

fn lock_sql(schema: &str) -> String {
    format!(
        "SELECT pg_catalog.pg_advisory_xact_lock(pg_catalog.hashtextextended({}, 0))",
        quote_literal(&registry_table(schema))
    )
}

fn named_lock_failure(error: Error, schema: &str) -> Error {
    match error {
        Error::SqlFailed {
            sqlstate: Some(state),
            message,
        } if state == "55P03" => Error::SqlFailed {
            sqlstate: Some(state),
            message: format!(
                "another call applies or undoes a migration in the schema `{schema}` right now, so nothing of this one ran; send it again when that has ended: {message}"
            ),
        },
        other => other,
    }
}

pub(super) async fn lock_history(call: &Call, schema: &str, handle: &str) -> Result<()> {
    call.engine()
        .run_write(
            &lock_sql(schema),
            call.caps(1),
            &call.principal,
            Some(handle),
            false,
        )
        .await
        .map(|_| ())
        .map_err(|error| named_lock_failure(error, schema))
}

pub(super) async fn newest_version(
    call: &Call,
    schema: &str,
    handle: &str,
) -> Result<Option<String>> {
    let sql = format!(
        "SELECT version::text FROM {} ORDER BY applied_at DESC, version DESC LIMIT 1",
        registry_table(schema)
    );
    change::fetch_text(call, &sql, handle).await
}

pub(super) async fn standing_of(
    call: &Call,
    schema: &str,
    version: &str,
    handle: &str,
) -> Result<Option<String>> {
    let sql = format!(
        "SELECT {STANDING} FROM {} r WHERE r.version = {}",
        registry_table(schema),
        quote_literal(version)
    );
    change::fetch_text(call, &sql, handle).await
}

pub(super) struct NewRecord<'a> {
    pub(super) version: &'a str,
    pub(super) checksum: &'a str,
    pub(super) approval_id: &'a str,
}

impl NewRecord<'_> {
    pub(super) fn finished_sql(&self, qualified: &str, fingerprint: &str) -> String {
        format!(
            "INSERT INTO {qualified} (version, checksum, fingerprint, approval_id, is_in_transaction) VALUES ({}, {}, {}, {}, true)",
            quote_literal(self.version),
            quote_literal(self.checksum),
            quote_literal(fingerprint),
            quote_literal(self.approval_id)
        )
    }

    pub(super) fn started_sql(&self, qualified: &str) -> String {
        format!(
            "INSERT INTO {qualified} (version, checksum, fingerprint, approval_id, is_in_transaction, state, started_at) VALUES ({}, {}, '', {}, false, 'applying', pg_catalog.clock_timestamp())",
            quote_literal(self.version),
            quote_literal(self.checksum),
            quote_literal(self.approval_id)
        )
    }
}

pub(super) fn undo_started_sql(qualified: &str, version: &str) -> String {
    format!(
        "UPDATE {qualified} SET state = 'undoing', started_at = pg_catalog.clock_timestamp() WHERE version = {}",
        quote_literal(version)
    )
}

pub(super) fn removed_sql(qualified: &str, version: &str) -> String {
    format!(
        "DELETE FROM {qualified} WHERE version = {}",
        quote_literal(version)
    )
}

fn this_record(version: &str, standing: &str) -> String {
    format!(
        "r.version = {} AND {STANDING} = {}",
        quote_literal(version),
        quote_literal(standing)
    )
}

pub(super) fn start_taken_back_sql(
    qualified: &str,
    version: &str,
    standing: &str,
    is_undo: bool,
) -> String {
    let record = this_record(version, standing);
    if is_undo {
        format!("UPDATE {qualified} AS r SET state = 'applied', started_at = NULL WHERE {record}")
    } else {
        format!("DELETE FROM {qualified} AS r WHERE {record}")
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Direction<'a> {
    Apply,
    Undo { previous: Option<&'a str> },
}

pub(super) fn closing_sql(
    qualified: &str,
    direction: Direction<'_>,
    version: &str,
    standing: &str,
    fingerprint: &str,
) -> String {
    let record = this_record(version, standing);
    let fingerprint = quote_literal(fingerprint);
    match direction {
        Direction::Apply => {
            let applied_at = if RecordState::of_standing(standing) == RecordState::Applying {
                ", applied_at = now()"
            } else {
                ""
            };
            format!(
                "WITH closed AS (UPDATE {qualified} AS r SET state = 'applied', started_at = NULL, fingerprint = {fingerprint}{applied_at} WHERE {record} RETURNING r.version) SELECT count(*)::text FROM closed"
            )
        }
        Direction::Undo { previous: None } => format!(
            "WITH closed AS (DELETE FROM {qualified} AS r WHERE {record} RETURNING r.version) SELECT count(*)::text FROM closed"
        ),
        Direction::Undo {
            previous: Some(previous),
        } => format!(
            "WITH closed AS (DELETE FROM {qualified} AS r WHERE {record} RETURNING r.version), \
             kept AS (UPDATE {qualified} AS p SET fingerprint = {fingerprint} WHERE p.version = {} AND EXISTS (SELECT 1 FROM closed) RETURNING p.version) \
             SELECT count(*)::text FROM closed",
            quote_literal(previous)
        ),
    }
}

pub(super) async fn close_record(call: &Call, sql: &str, handle: Option<&str>) -> Result<bool> {
    let closed = call
        .engine()
        .run_write(sql, call.caps(1), &call.principal, handle, false)
        .await?;
    Ok(first_cell_text(&closed).as_deref() == Some("1"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::render::verify;

    fn standing_text(state: RecordState) -> String {
        format!("{} 1798000000.5", state.as_str())
    }

    #[test]
    fn every_state_is_read_back_from_what_the_table_holds_and_an_unknown_one_is_unfinished() {
        for state in RecordState::ALL {
            assert_eq!(RecordState::of_standing(&standing_text(state)), state);
            assert_eq!(RecordState::of_standing(state.as_str()), state);
        }
        assert!(RecordState::of_standing("applied ").is_finished());
        for odd in ["", "half", "Applied 1"] {
            assert!(!RecordState::of_standing(odd).is_finished(), "{odd}");
        }
    }

    #[test]
    fn the_statements_of_the_history_parse_and_touch_one_record() {
        let table = registry_table("My App");
        let record = NewRecord {
            version: "0001's",
            checksum: "sum",
            approval_id: "a1",
        };
        verify(&record.started_sql(&table), &["InsertStmt"]).unwrap();
        verify(&record.finished_sql(&table, "print"), &["InsertStmt"]).unwrap();
        verify(&undo_started_sql(&table, "0001"), &["UpdateStmt"]).unwrap();
        verify(&removed_sql(&table, "0001"), &["DeleteStmt"]).unwrap();
        verify(
            &start_taken_back_sql(&table, "0001", "undoing 1", true),
            &["UpdateStmt"],
        )
        .unwrap();
        verify(
            &start_taken_back_sql(&table, "0001", "applying 1", false),
            &["DeleteStmt"],
        )
        .unwrap();
        for sql in [
            read_sql("My App"),
            lock_sql("My App"),
            newest_finished_sql("My App"),
        ] {
            pg_query::parse(&sql, 0).unwrap();
        }
        assert!(lock_sql("My App").contains("'\"My App\".\"ownpg_migrations\"'"));
        for direction in [
            Direction::Apply,
            Direction::Undo { previous: None },
            Direction::Undo {
                previous: Some("0000"),
            },
        ] {
            for state in RecordState::ALL {
                let sql = closing_sql(&table, direction, "0001", &standing_text(state), "print");
                pg_query::parse(&sql, 0).unwrap();
                assert!(sql.contains(&standing_text(state)), "{sql}");
                assert_eq!(
                    sql.contains("applied_at = now()"),
                    direction == Direction::Apply && state == RecordState::Applying,
                    "{sql}"
                );
            }
        }
    }

    #[test]
    fn a_wait_for_the_history_names_what_it_waited_for() {
        let failed = |state: &str| Error::SqlFailed {
            sqlstate: Some(state.to_owned()),
            message: "canceling statement due to lock timeout".to_owned(),
        };
        let shown = named_lock_failure(failed("55P03"), "app").to_string();
        assert!(shown.contains("another call applies or undoes"), "{shown}");
        let other = named_lock_failure(failed("57014"), "app").to_string();
        assert!(!other.contains("another call"), "{other}");
    }

    #[test]
    fn the_newest_version_comes_first() {
        let row = |place: i64| RegistryRow {
            checksum: String::new(),
            applied_at: None,
            is_in_transaction: true,
            started_at: None,
            standing: "applied ".to_owned(),
            place,
        };
        let history = History::from([
            ("0001".to_owned(), row(2)),
            ("0002".to_owned(), row(3)),
            ("0003".to_owned(), row(1)),
        ]);
        assert_eq!(newest_first(&history), ["0003", "0001", "0002"]);
    }
}
