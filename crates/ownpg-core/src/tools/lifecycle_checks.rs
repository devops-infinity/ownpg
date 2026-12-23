use serde_json::json;

use super::change::{TypedCall, next_call};
use super::triage::{Check, CheckStatus, column_i64, run_rows};
use super::{Call, catalog};
use crate::tool_specs;

const HISTORY_TABLES: [&str; 20] = [
    "ownpg_migrations",
    "schema_migrations",
    "flyway_schema_history",
    "databasechangelog",
    "_prisma_migrations",
    "__drizzle_migrations",
    "alembic_version",
    "django_migrations",
    "knex_migrations",
    "migrations",
    "typeorm_migrations",
    "goose_db_version",
    "_sqlx_migrations",
    "__diesel_schema_migrations",
    "pgmigrations",
    "SequelizeMeta",
    "__EFMigrationsHistory",
    "atlas_schema_revisions",
    "refinery_schema_history",
    "seaql_migrations",
];

const END_OF_SUPPORT_DATES: [(i32, &str); 6] = [
    (14, "2026-11-12"),
    (15, "2027-11-11"),
    (16, "2028-11-09"),
    (17, "2029-11-08"),
    (18, "2030-11-14"),
    (19, "2031-11-19"),
];
const OLDEST_LISTED_MAJOR: i32 = 14;

const HISTORY_SQL: &str = "SELECT \
     (SELECT count(*) FROM pg_catalog.pg_class c JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace WHERE n.nspname = $1 AND c.relkind IN ('r', 'p') AND NOT c.relispartition \
      AND NOT EXISTS (SELECT 1 FROM pg_catalog.pg_depend d WHERE d.classid = 'pg_catalog.pg_class'::pg_catalog.regclass AND d.objid = c.oid AND d.deptype = 'e'))::int8, \
     (SELECT pg_catalog.format('%I.%I', n.nspname, c.relname) FROM pg_catalog.pg_class c JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace \
      WHERE c.relkind = 'r' AND c.relname::text = ANY ($2::text[]) ORDER BY n.nspname <> $1, 1 LIMIT 1)::text";

const SETTINGS_SQL: &str = "SELECT pg_catalog.current_setting('fsync')::text, pg_catalog.current_setting('full_page_writes')::text, \
     pg_catalog.current_setting('autovacuum')::text, pg_catalog.current_setting('track_counts')::text, \
     (SELECT s.setting::int8 * pg_catalog.current_setting('block_size')::int8 FROM pg_catalog.pg_settings s WHERE s.name = 'shared_buffers')::int8, \
     pg_catalog.pg_database_size(pg_catalog.current_database())::int8";

const EXTENSIONS_SQL: &str = "SELECT e.extname::text, e.extversion::text, a.default_version::text \
     FROM pg_catalog.pg_extension e JOIN pg_catalog.pg_available_extensions a ON a.name = e.extname \
     WHERE a.default_version <> e.extversion ORDER BY 1";

const MEGABYTE_BYTES: i64 = 1_048_576;
const DEFAULT_SHARED_BUFFERS_BYTES: i64 = 128 * MEGABYTE_BYTES;
const LARGE_DATABASE_BYTES: i64 = 1_024 * MEGABYTE_BYTES;

fn check(
    name: &str,
    status: CheckStatus,
    measured: String,
    detail: String,
    next: Option<TypedCall>,
) -> Check {
    Check {
        name: name.to_owned(),
        status,
        measured: Some(measured),
        detail,
        next,
    }
}

fn support_status(major: i32, today: &str) -> (CheckStatus, String) {
    let end_of_support = END_OF_SUPPORT_DATES
        .iter()
        .find(|(version, _)| *version == major);
    match end_of_support {
        Some((_, day)) if today > *day => (
            CheckStatus::Warn,
            format!(
                "PostgreSQL {major} got its last fix on {day}; a newer major version gets them again"
            ),
        ),
        Some((_, day)) => (
            CheckStatus::Ok,
            format!("PostgreSQL {major} gets fixes until {day}"),
        ),
        None if major < OLDEST_LISTED_MAJOR => (
            CheckStatus::Warn,
            format!("PostgreSQL {major} gets no fixes any more"),
        ),
        None => (
            CheckStatus::Ok,
            format!("PostgreSQL {major} is newer than this OwnPG knows"),
        ),
    }
}

pub(super) fn version_support(call: &Call) -> Check {
    let major = call.engine().features().major();
    let today = time::OffsetDateTime::now_utc().date().to_string();
    let (status, detail) = support_status(major, &today);
    let next = (status == CheckStatus::Warn).then(|| {
        next_call(
            call,
            tool_specs::PG_UPGRADE.name,
            json!({"operation": "plan"}),
            "see the way to a newer major version, step by step",
        )
    });
    check(
        "version_support",
        status,
        major.to_string(),
        detail,
        next.flatten(),
    )
}

pub(super) async fn migration_history(call: &Call, schema: &str) -> Result<Check, String> {
    let names: Vec<String> = HISTORY_TABLES.iter().map(|&name| name.to_owned()).collect();
    let rows = run_rows(call, HISTORY_SQL, &[&schema, &names]).await?;
    let row = rows.first().ok_or("the check returned no row")?;
    let tables = column_i64(row, 0)?;
    let history: Option<String> =
        catalog::read_column(row, 1).map_err(|error| error.to_string())?;
    let (status, detail) = match (&history, tables) {
        (Some(history), _) => (
            CheckStatus::Ok,
            format!("the table {history} holds the history of the changes"),
        ),
        (None, 0) => (
            CheckStatus::Ok,
            format!("the schema {schema} has no table yet"),
        ),
        (None, _) => (
            CheckStatus::Warn,
            format!(
                "the schema {schema} has {tables} table(s) and no migration history, so nothing says how it came to be"
            ),
        ),
    };
    let next = (status == CheckStatus::Warn).then(|| {
        next_call(
            call,
            tool_specs::PG_MIGRATION_CREATE.name,
            json!({"directory": "/absolute/path/to/migrations", "name": "WHAT_IT_CHANGES", "with_undo": true}),
            "write the next change as a migration file",
        )
    });
    Ok(check(
        "migration_history",
        status,
        history.unwrap_or_else(|| "none".to_owned()),
        detail,
        next.flatten(),
    ))
}

fn total_memory_bytes(text: &str) -> Option<i64> {
    let line = text.lines().find(|line| line.starts_with("MemTotal:"))?;
    let kilobytes = line.split_whitespace().nth(1)?.parse::<i64>().ok()?;
    kilobytes.checked_mul(1_024)
}

fn local_memory_bytes(call: &Call) -> Option<i64> {
    let settings = call.settings();
    let is_local_server = settings.ssh.is_none()
        && settings.connection.host.as_ref().is_none_or(|host| {
            host.value.starts_with('/')
                || host.value.eq_ignore_ascii_case("localhost")
                || host
                    .value
                    .parse::<std::net::IpAddr>()
                    .is_ok_and(|address| address.is_loopback())
        });
    if !is_local_server {
        return None;
    }
    total_memory_bytes(&std::fs::read_to_string("/proc/meminfo").ok()?)
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Misfit {
    parameter: &'static str,
    setting: Option<String>,
    reason: String,
}

fn misfits(
    switches: &[(&'static str, String)],
    shared_buffers_bytes: i64,
    database_bytes: i64,
    memory_bytes: Option<i64>,
) -> Vec<Misfit> {
    let mut misfits_found = Vec::new();
    for (parameter, setting) in switches {
        if setting == "on" {
            continue;
        }
        misfits_found.push(Misfit {
            parameter,
            setting: Some("on".to_owned()),
            reason: match *parameter {
                "autovacuum" | "track_counts" => {
                    format!("{parameter} is off, so dead rows and old statistics stay")
                }
                _ => format!("{parameter} is off, so a crash can damage the data"),
            },
        });
    }
    match memory_bytes {
        Some(memory_bytes) if database_bytes > shared_buffers_bytes && shared_buffers_bytes < memory_bytes.div_euclid(10) => misfits_found.push(Misfit {
            parameter: "shared_buffers",
            setting: Some(format!("{}MB", memory_bytes.div_euclid(4 * MEGABYTE_BYTES))),
            reason: format!(
                "shared_buffers is {} MB on a host with {} MB, and the database is larger; a host that serves only PostgreSQL starts at a quarter of its memory",
                shared_buffers_bytes.div_euclid(MEGABYTE_BYTES),
                memory_bytes.div_euclid(MEGABYTE_BYTES)
            ),
        }),
        None if shared_buffers_bytes <= DEFAULT_SHARED_BUFFERS_BYTES && database_bytes > LARGE_DATABASE_BYTES => misfits_found.push(Misfit {
            parameter: "shared_buffers",
            setting: None,
            reason: format!(
                "shared_buffers is still {} MB for a database of {} MB; a host that serves only PostgreSQL starts at a quarter of its memory",
                shared_buffers_bytes.div_euclid(MEGABYTE_BYTES),
                database_bytes.div_euclid(MEGABYTE_BYTES)
            ),
        }),
        _ => {}
    }
    misfits_found
}

pub(super) async fn settings_fit(call: &Call) -> Result<Check, String> {
    let rows = run_rows(call, SETTINGS_SQL, &[]).await?;
    let row = rows.first().ok_or("the check returned no row")?;
    let mut switches = Vec::new();
    for (index, name) in ["fsync", "full_page_writes", "autovacuum", "track_counts"]
        .into_iter()
        .enumerate()
    {
        let setting: String =
            catalog::read_column(row, index).map_err(|error| error.to_string())?;
        switches.push((name, setting));
    }
    let misfits_found = misfits(
        &switches,
        column_i64(row, 4)?,
        column_i64(row, 5)?,
        local_memory_bytes(call),
    );
    let next = misfits_found.first().and_then(|first| match &first.setting {
        Some(setting) => next_call(
            call,
            tool_specs::PG_CONFIGURE.name,
            json!({"operation": "set", "parameter": first.parameter, "value": setting, "dry_run": true}),
            "see the change first; the answer to the real one says whether a restart is needed",
        ),
        None => next_call(
            call,
            tool_specs::PG_SETTINGS.name,
            json!({"pattern": first.parameter}),
            "read the setting, then set it with pg_configure",
        ),
    });
    Ok(check(
        "settings_fit",
        if misfits_found.is_empty() {
            CheckStatus::Ok
        } else {
            CheckStatus::Warn
        },
        format!("{} setting(s)", misfits_found.len()),
        if misfits_found.is_empty() {
            "no setting stands out against the database and the host".to_owned()
        } else {
            misfits_found
                .iter()
                .map(|misfit| misfit.reason.as_str())
                .collect::<Vec<_>>()
                .join("; ")
        },
        next,
    ))
}

pub(super) async fn extension_versions(call: &Call) -> Result<Check, String> {
    let rows = run_rows(call, EXTENSIONS_SQL, &[]).await?;
    let mut outdated = Vec::new();
    for row in &rows {
        let read = |index| -> Result<String, String> {
            catalog::read_column(row, index).map_err(|error| error.to_string())
        };
        outdated.push((read(0)?, read(1)?, read(2)?));
    }
    let next = outdated.first().and_then(|(name, _, _)| {
        next_call(
            call,
            tool_specs::PG_EXTENSION.name,
            json!({"operation": "update", "name": name}),
            "bring the extension to the version that is installed on the host",
        )
    });
    Ok(check(
        "extension_versions",
        if outdated.is_empty() {
            CheckStatus::Ok
        } else {
            CheckStatus::Warn
        },
        outdated.len().to_string(),
        if outdated.is_empty() {
            "every extension has the version of the host".to_owned()
        } else {
            outdated
                .iter()
                .map(|(name, installed, available)| {
                    format!("{name} is at {installed}, and the host has {available}")
                })
                .collect::<Vec<_>>()
                .join("; ")
        },
        next,
    ))
}

pub(super) async fn backup_age(call: &Call) -> Option<Check> {
    let policy = match super::backup_lifecycle::read_policy(
        &call.settings().paths.data_dir,
        &call.context.notices,
    ) {
        Ok(policy) => policy?,
        Err(error) => {
            return Some(check(
                "backup_age",
                CheckStatus::Warn,
                "unknown".to_owned(),
                format!(
                    "a backup policy is stored and cannot be read, so nothing reminds of a backup: {error}"
                ),
                next_call(
                    call,
                    tool_specs::PG_BACKUP_POLICY_SET.name,
                    json!({"schedule_hours": 24, "keep": 7, "format": "custom"}),
                    "writes the policy anew; put your own numbers in",
                ),
            ));
        }
    };
    let directory = super::host::output_dir(call).await.ok()?;
    let wanted = policy.wanted(call.settings(), call.engine().known_identity());
    let listing = super::off_the_runtime(move || {
        super::backup::list_backups(&directory, super::LIST_CAP, Some(&wanted))
    })
    .await
    .ok()?
    .ok()?;
    let hours = |seconds: u64| seconds.div_euclid(3_600);
    let limit = policy.due_after_seconds();
    let (is_due, measured, detail) = match listing.newest_seconds_ago {
        None => (
            true,
            "none".to_owned(),
            "the stored backup policy wants a backup, and there is none".to_owned(),
        ),
        Some(age) => (
            age >= limit,
            format!("{}h", hours(age)),
            format!(
                "the newest backup is {} hour(s) old, and the stored policy allows {}",
                hours(age),
                hours(limit)
            ),
        ),
    };
    let next = is_due.then(|| {
        next_call(
            call,
            tool_specs::PG_BACKUP_RUN.name,
            json!({}),
            "takes the backup that the policy asks for",
        )
    });
    Some(check(
        "backup_age",
        if is_due {
            CheckStatus::Warn
        } else {
            CheckStatus::Ok
        },
        measured,
        detail,
        next.flatten(),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_version_is_supported_until_its_last_day() {
        assert_eq!(support_status(14, "2026-11-12").0, CheckStatus::Ok);
        assert_eq!(support_status(14, "2026-11-13").0, CheckStatus::Warn);
        assert_eq!(support_status(18, "2026-12-22").0, CheckStatus::Ok);
        assert_eq!(support_status(13, "2026-12-22").0, CheckStatus::Warn);
        assert_eq!(support_status(40, "2026-12-22").0, CheckStatus::Ok);
    }

    #[test]
    fn a_setting_is_named_only_when_it_does_not_fit() {
        let enabled_switches: Vec<(&'static str, String)> = ["fsync", "autovacuum"]
            .into_iter()
            .map(|name| (name, "on".to_owned()))
            .collect();
        let gigabyte = 1_024 * MEGABYTE_BYTES;
        assert!(
            misfits(
                &enabled_switches,
                128 * MEGABYTE_BYTES,
                10 * MEGABYTE_BYTES,
                Some(64 * gigabyte)
            )
            .is_empty()
        );
        assert!(
            misfits(
                &enabled_switches,
                16 * gigabyte,
                90 * gigabyte,
                Some(64 * gigabyte)
            )
            .is_empty()
        );
        let small = misfits(
            &enabled_switches,
            128 * MEGABYTE_BYTES,
            2 * gigabyte,
            Some(64 * gigabyte),
        );
        assert_eq!(small[0].setting.as_deref(), Some("16384MB"));
        let far = misfits(&enabled_switches, 128 * MEGABYTE_BYTES, 2 * gigabyte, None);
        assert_eq!(
            (far[0].parameter, far[0].setting.as_ref()),
            ("shared_buffers", None)
        );
        let off = misfits(
            &[
                ("fsync", "off".to_owned()),
                ("autovacuum", "off".to_owned()),
            ],
            16 * gigabyte,
            gigabyte,
            None,
        );
        assert!(off[0].reason.contains("crash") && off[1].reason.contains("dead rows"));
    }

    #[test]
    fn the_memory_of_the_host_is_read_in_bytes() {
        assert_eq!(
            total_memory_bytes("MemFree: 1 kB\nMemTotal:       2048 kB\n"),
            Some(2_097_152)
        );
        assert_eq!(total_memory_bytes("nothing"), None);
    }
}
