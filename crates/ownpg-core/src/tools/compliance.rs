use std::collections::BTreeMap;

use futures_util::future::BoxFuture;
use schemars::JsonSchema;
use serde::Serialize;

use super::catalog;
use super::{Call, Outcome, Route, ToolOutput, route};
use crate::error::{Error, Result};
use crate::shape::UNTRUSTED_NOTICE;
use crate::tool_specs;

const COMPLIANCE_DESCRIPTION: &str = "Report the security-relevant settings and their state: SCRAM password storage, SSL, connection and disconnection logging, the number of superuser roles, tables in the schema of the call without row level security, whether pgaudit is installed, whether the public schema grants CREATE to PUBLIC, and data checksums. Each check reports pass, fail, or unknown with a short detail, and the report counts the passes and fails. A setting the server does not report is unknown rather than a failure.";

const SETTINGS_SQL: &str = "SELECT name, setting FROM pg_catalog.pg_settings \
     WHERE name IN ('password_encryption', 'ssl', 'log_connections', 'log_disconnections', 'data_checksums')";

const SUPERUSER_SQL: &str = "SELECT count(*)::int8 FROM pg_catalog.pg_roles WHERE rolsuper";

const RLS_SQL: &str = "SELECT count(*)::int8 FROM pg_catalog.pg_class c \
     JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace \
     WHERE n.nspname = $1 AND c.relkind = 'r' AND NOT c.relrowsecurity";

const PGAUDIT_SQL: &str =
    "SELECT EXISTS (SELECT 1 FROM pg_catalog.pg_extension WHERE extname = 'pgaudit')";

const SETTING_NAMES: [&str; 4] = [
    "password_encryption",
    "ssl",
    "log_connections",
    "log_disconnections",
];

#[derive(Debug, Clone, PartialEq, Eq, Serialize, JsonSchema)]
pub struct ComplianceCheck {
    pub name: String,
    pub state: String,
    pub detail: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, JsonSchema)]
pub struct ComplianceReport {
    pub checks_passed: u64,
    pub checks_failed: u64,
    pub checks: Vec<ComplianceCheck>,
}

impl ComplianceReport {
    fn render(&self) -> String {
        let mut text = format!(
            "{UNTRUSTED_NOTICE}\n{} check(s): {} pass, {} fail\n",
            self.checks.len(),
            self.checks_passed,
            self.checks_failed
        );
        for check in &self.checks {
            text.push_str(&format!(
                "{}  {}  {}\n",
                check.name, check.state, check.detail
            ));
        }
        text
    }
}

fn verdict(name: &str, is_pass: bool, detail: String) -> ComplianceCheck {
    ComplianceCheck {
        name: name.to_owned(),
        state: if is_pass { "pass" } else { "fail" }.to_owned(),
        detail,
    }
}

fn unknown(name: &str, detail: String) -> ComplianceCheck {
    ComplianceCheck {
        name: name.to_owned(),
        state: "unknown".to_owned(),
        detail,
    }
}

fn is_on(setting_value: &str) -> bool {
    matches!(
        setting_value.trim().to_ascii_lowercase().as_str(),
        "on" | "true" | "yes" | "1"
    )
}

fn logging_enabled(setting_value: &str) -> bool {
    !matches!(
        setting_value.trim().to_ascii_lowercase().as_str(),
        "" | "off" | "false" | "no" | "0"
    )
}

fn setting_check(name: &str, setting_value: Option<&str>) -> ComplianceCheck {
    let Some(setting_value) = setting_value else {
        return unknown(
            name,
            format!("the server does not report the {name} setting"),
        );
    };
    match name {
        "password_encryption" => verdict(
            name,
            setting_value == "scram-sha-256",
            format!("password_encryption is {setting_value}"),
        ),
        "log_connections" | "log_disconnections" => verdict(
            name,
            logging_enabled(setting_value),
            format!("{name} is {setting_value}"),
        ),
        "ssl" | "data_checksums" => verdict(
            name,
            is_on(setting_value),
            format!("{name} is {setting_value}"),
        ),
        _ => unknown(name, format!("no rule is defined for the {name} setting")),
    }
}

fn report_from(
    settings: &BTreeMap<String, String>,
    superuser_count: i64,
    rls_off: i64,
    schema: &str,
    has_pgaudit: bool,
    allows_public_create: bool,
) -> ComplianceReport {
    let mut checks = Vec::new();
    for name in SETTING_NAMES {
        checks.push(setting_check(name, settings.get(name).map(String::as_str)));
    }
    checks.push(verdict(
        "superuser_roles",
        superuser_count <= 1,
        format!("{superuser_count} role(s) have rolsuper"),
    ));
    checks.push(verdict(
        "row_level_security",
        rls_off == 0,
        if rls_off == 0 {
            format!("no table in schema {schema} has row level security disabled")
        } else {
            format!("{rls_off} table(s) in schema {schema} have row level security disabled")
        },
    ));
    checks.push(verdict(
        "pgaudit",
        has_pgaudit,
        if has_pgaudit {
            "pgaudit is installed in this database".to_owned()
        } else {
            "pgaudit is not installed in this database".to_owned()
        },
    ));
    checks.push(verdict(
        "public_schema_create",
        !allows_public_create,
        if allows_public_create {
            "the public schema grants CREATE to PUBLIC".to_owned()
        } else {
            "the public schema does not grant CREATE to PUBLIC".to_owned()
        },
    ));
    checks.push(setting_check(
        "data_checksums",
        settings.get("data_checksums").map(String::as_str),
    ));
    let passed_check_count = checks.iter().filter(|check| check.state == "pass").count() as u64;
    let failed_check_count = checks.iter().filter(|check| check.state == "fail").count() as u64;
    ComplianceReport {
        checks_passed: passed_check_count,
        checks_failed: failed_check_count,
        checks,
    }
}

async fn load_settings(call: &Call) -> Result<BTreeMap<String, String>> {
    let rows = call.engine().catalog_rows(SETTINGS_SQL, &[]).await?;
    let mut settings = BTreeMap::new();
    for row in &rows {
        let name: String = catalog::read_column(row, 0)?;
        let setting: String = catalog::read_column(row, 1)?;
        settings.insert(name, setting);
    }
    Ok(settings)
}

async fn scalar(call: &Call, sql: &str) -> Result<i64> {
    let rows = call.engine().catalog_rows(sql, &[]).await?;
    match rows.first() {
        Some(row) => catalog::read_column(row, 0),
        None => Err(Error::ProtocolFailed {
            detail: "the compliance query returned no row".to_owned(),
        }),
    }
}

async fn scalar_for_schema(call: &Call, sql: &str, schema: &str) -> Result<i64> {
    let rows = call.engine().catalog_rows(sql, &[&schema]).await?;
    match rows.first() {
        Some(row) => catalog::read_column(row, 0),
        None => Err(Error::ProtocolFailed {
            detail: "the compliance query returned no row".to_owned(),
        }),
    }
}

async fn scalar_bool(call: &Call, sql: &str) -> Result<bool> {
    let rows = call.engine().catalog_rows(sql, &[]).await?;
    match rows.first() {
        Some(row) => catalog::read_column(row, 0),
        None => Err(Error::ProtocolFailed {
            detail: "the compliance query returned no row".to_owned(),
        }),
    }
}

pub fn compliance(call: Call, _args: super::health::NoArgs) -> BoxFuture<'static, Outcome> {
    Box::pin(async move {
        let settings = load_settings(&call).await?;
        let superuser_count = scalar(&call, SUPERUSER_SQL).await?;
        let schema = call.settings().schema.value.clone();
        let rls_off = scalar_for_schema(&call, RLS_SQL, &schema).await?;
        let has_pgaudit = scalar_bool(&call, PGAUDIT_SQL).await?;
        let allows_public_create =
            super::health::public_schema_grants_create(call.engine()).await?;
        let payload = report_from(
            &settings,
            superuser_count,
            rls_off,
            &schema,
            has_pgaudit,
            allows_public_create,
        );
        let text = payload.render();
        Ok(ToolOutput::structured(&payload, text)?.into())
    })
}

pub fn routes() -> Result<Vec<Route>> {
    Ok(vec![route::<super::health::NoArgs, ComplianceReport, _>(
        &tool_specs::PG_COMPLIANCE_REPORT,
        COMPLIANCE_DESCRIPTION,
        compliance,
    )?])
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::render::verify;

    fn settings() -> BTreeMap<String, String> {
        let mut settings = BTreeMap::new();
        settings.insert("password_encryption".to_owned(), "scram-sha-256".to_owned());
        settings.insert("ssl".to_owned(), "on".to_owned());
        settings.insert("log_connections".to_owned(), "on".to_owned());
        settings.insert("log_disconnections".to_owned(), "on".to_owned());
        settings.insert("data_checksums".to_owned(), "on".to_owned());
        settings
    }

    #[test]
    fn the_check_names_are_stable_and_ordered() {
        let report = report_from(&settings(), 1, 0, "app", true, false);
        let names: Vec<&str> = report
            .checks
            .iter()
            .map(|check| check.name.as_str())
            .collect();
        assert_eq!(
            names,
            [
                "password_encryption",
                "ssl",
                "log_connections",
                "log_disconnections",
                "superuser_roles",
                "row_level_security",
                "pgaudit",
                "public_schema_create",
                "data_checksums",
            ]
        );
        assert_eq!(report.checks_passed, 9);
        assert_eq!(report.checks_failed, 0);
    }

    #[test]
    fn each_failing_setting_is_reported_with_its_actual_value() {
        let mut settings = settings();
        settings.insert("password_encryption".to_owned(), "md5".to_owned());
        settings.insert("ssl".to_owned(), "off".to_owned());
        settings.insert("log_connections".to_owned(), "off".to_owned());
        settings.insert("data_checksums".to_owned(), "off".to_owned());
        let report = report_from(&settings, 2, 3, "app", false, true);
        assert_eq!(report.checks_failed, 8);
        assert_eq!(report.checks_passed, 1);
        let failing_checks: Vec<&str> = report
            .checks
            .iter()
            .filter(|check| check.state == "fail")
            .map(|check| check.name.as_str())
            .collect();
        assert!(failing_checks.contains(&"password_encryption"));
        assert!(failing_checks.contains(&"ssl"));
        assert!(failing_checks.contains(&"log_connections"));
        assert!(failing_checks.contains(&"data_checksums"));
        assert!(failing_checks.contains(&"superuser_roles"));
        assert!(failing_checks.contains(&"row_level_security"));
        assert!(failing_checks.contains(&"pgaudit"));
        assert!(failing_checks.contains(&"public_schema_create"));
    }

    #[test]
    fn a_missing_setting_is_unknown_and_not_a_failure() {
        let mut settings = settings();
        settings.remove("ssl");
        let report = report_from(&settings, 1, 0, "app", true, false);
        let ssl = report
            .checks
            .iter()
            .find(|check| check.name == "ssl")
            .unwrap();
        assert_eq!(ssl.state, "unknown");
        assert_eq!(report.checks_passed, 8);
        assert_eq!(report.checks_failed, 0);
    }

    #[test]
    fn every_compliance_statement_parses_as_one_select() {
        for statement in [SETTINGS_SQL, SUPERUSER_SQL, RLS_SQL, PGAUDIT_SQL] {
            let parsed = verify(statement, &["SelectStmt"]).unwrap();
            assert!(parsed.refusals.is_empty(), "{statement}");
        }
    }
}
