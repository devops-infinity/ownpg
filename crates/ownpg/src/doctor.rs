use std::path::{Path, PathBuf};
use std::sync::Arc;

use clap::ValueEnum as _;
use ownpg_core::config::{Settings, Sources, resolve};
use ownpg_core::connect::SessionDetails;
use ownpg_core::engine::Engine;
use ownpg_core::error::cause_chain;
use ownpg_core::notices::{Problem as StoredProblem, ProblemLevel, StoredNotices, stored_notices};
use ownpg_core::server::audit_probe;
use ownpg_core::skill::{SkillClient, SkillClientCopy, SkillCopy, SkillSwitch, inspect_clients};
use ownpg_core::tools::health::{
    AttemptLine, DoctorReport, doctor_report, public_schema_grants_create,
};
use ownpg_core::{Error, ExitClass, Result};
use serde::Serialize;

use crate::cli::{ConnectionArgs, DoctorArgs, GlobalArgs, OutputFormatOption};
use crate::context::{self, ProcessContext};
use crate::output::{FORMAT_VERSION, page, problem_of, shell_word, show, show_json};
use crate::ui::{self, Problem, Report, Section, Status};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum CheckStatus {
    Ok,
    Warning,
    Failed,
}

impl From<CheckStatus> for Status {
    fn from(status: CheckStatus) -> Self {
        match status {
            CheckStatus::Ok => Self::Ok,
            CheckStatus::Warning => Self::Warning,
            CheckStatus::Failed => Self::Failed,
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub(crate) struct Check {
    pub name: &'static str,
    pub status: CheckStatus,
    pub is_required: bool,
    pub detail: String,
    #[serde(skip)]
    pub value: String,
    #[serde(skip)]
    pub problem: Problem,
    #[serde(skip)]
    pub is_folder_missing: bool,
}

impl Check {
    fn valued(mut self, value: impl Into<String>) -> Self {
        self.value = value.into();
        self
    }

    fn explained(mut self, problem: Problem) -> Self {
        self.problem = problem;
        self
    }

    fn fixed_by(mut self, fix: &str, command: Option<String>) -> Self {
        fix.clone_into(&mut self.problem.fix);
        self.problem.commands = command.into_iter().collect();
        self
    }
}

#[derive(Debug, Serialize)]
pub(crate) struct Verdict {
    pub format_version: u32,
    pub version: &'static str,
    pub status: CheckStatus,
    pub checks: Vec<Check>,
    pub problems: Vec<StoredProblem>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub report: Option<DoctorReport>,
}

impl Verdict {
    fn overall(checks: &[Check]) -> CheckStatus {
        if checks
            .iter()
            .any(|check| check.is_required && check.status == CheckStatus::Failed)
        {
            CheckStatus::Failed
        } else if checks.iter().any(|check| check.status != CheckStatus::Ok) {
            CheckStatus::Warning
        } else {
            CheckStatus::Ok
        }
    }

    fn with_problems(mut self, problems: Vec<StoredProblem>) -> Self {
        self.problems = problems;
        self
    }

    pub(crate) fn exit_class(&self) -> ExitClass {
        if self.status == CheckStatus::Failed {
            ExitClass::Runtime
        } else {
            ExitClass::Success
        }
    }
}

const SETUP: &str = "Setup";
const CONNECTION: &str = "Connection";
const PERMISSIONS: &str = "Permissions";
const TOOLS: &str = "Tools";
const AGENT_SKILL: &str = "Agent skill";
const SECTIONS: [&str; 5] = [SETUP, CONNECTION, PERMISSIONS, TOOLS, AGENT_SKILL];
const EXPECTED: [&str; 10] = [
    "settings",
    "connection",
    "tls",
    "server_version",
    "search_path",
    "role",
    "public_schema",
    "audit",
    "tools",
    "host_programs",
];

fn section_of(name: &str) -> &'static str {
    match name {
        "profile_file" | "settings" | "settings_upkeep" | "access" | "problems" | "runtime"
        | "audit" => SETUP,
        "connection" | "tls" | "server_version" | "search_path" => CONNECTION,
        "role" | "public_schema" => PERMISSIONS,
        _ if name.starts_with("skill_") => AGENT_SKILL,
        _ => TOOLS,
    }
}

fn label_of(name: &str) -> String {
    match name {
        "audit" => "audit log".to_owned(),
        "tls" => "TLS".to_owned(),
        _ if ownpg_core::tools::host::PROGRAMS.contains(&name) => name.to_owned(),
        _ => name.trim_start_matches("skill_").replace('_', " "),
    }
}

fn is_host_check(check: &Check) -> bool {
    ownpg_core::tools::host::PROGRAMS.contains(&check.name)
}

fn shown_report(verdict: &Verdict) -> Report {
    let checks = &verdict.checks;
    let has_run = |name: &str| {
        checks.iter().any(|check| {
            check.name == name
                || (name == "tools" && check.name == "report")
                || (name == "host_programs" && (is_host_check(check) || check.name == "report"))
        })
    };
    let not_run: Vec<String> = EXPECTED
        .into_iter()
        .filter(|name| !has_run(name))
        .map(label_of)
        .collect();
    let blocker = checks
        .iter()
        .find(|check| check.is_required && check.status == CheckStatus::Failed)
        .map(|check| check.name);
    let not_run_reason = match blocker {
        Some("settings") => "the settings are not usable".to_owned(),
        Some("runtime") => "the runtime did not start".to_owned(),
        Some(name) => format!("the {} failed", label_of(name)),
        None => "an earlier check stopped the report".to_owned(),
    };
    let sections = SECTIONS
        .into_iter()
        .map(|heading| {
            let (absent, shown): (Vec<&Check>, Vec<&Check>) = checks
                .iter()
                .filter(|check| section_of(check.name) == heading)
                .partition(|check| check.is_folder_missing);
            let absent: Vec<String> = absent.iter().map(|check| label_of(check.name)).collect();
            Section {
                heading,
                checks: shown
                    .into_iter()
                    .map(|check| ui::Check {
                        status: check.status.into(),
                        name: label_of(check.name),
                        value: check.value.clone(),
                    })
                    .collect(),
                note: if absent.is_empty() {
                    String::new()
                } else {
                    format!("No folder here for: {}.", absent.join(", "))
                },
            }
        })
        .collect();
    let problems = checks
        .iter()
        .filter(|check| check.status != CheckStatus::Ok)
        .map(|check| (check.status.into(), check.problem.clone()))
        .collect();
    Report {
        title: format!("ownpg {} doctor", ownpg_core::VERSION),
        sections,
        not_run,
        not_run_reason,
        problems,
        result: verdict.status.into(),
    }
}

fn check(
    name: &'static str,
    status: CheckStatus,
    is_required: bool,
    detail: impl Into<String>,
) -> Check {
    let detail = detail.into();
    Check {
        name,
        status,
        is_required,
        value: detail.clone(),
        problem: Problem {
            what: detail.clone(),
            ..Problem::default()
        },
        is_folder_missing: false,
        detail,
    }
}

fn failed(name: &'static str, is_required: bool, detail: String, error: &Error) -> Check {
    check(name, CheckStatus::Failed, is_required, detail)
        .valued("could not be checked")
        .explained(problem_of(error))
}

pub(crate) fn run(
    global: &GlobalArgs,
    args: &DoctorArgs,
    process: &ProcessContext,
) -> Result<ExitClass> {
    let verdict = examine(global, args, process);
    match args.output.format {
        OutputFormatOption::Json => show_json(&verdict)?,
        OutputFormatOption::Text => {
            let mut page = page();
            page.report(&shown_report(&verdict));
            show(page)?;
        }
    }
    Ok(verdict.exit_class())
}

fn profile_file_check(config_file: &Path) -> Check {
    let shown = config_file.display();
    if !config_file.exists() {
        return check(
            "profile_file",
            CheckStatus::Ok,
            false,
            format!("{shown} is absent; flags, environment variables, and libpq settings apply"),
        )
        .valued("no file; flags, environment variables, and libpq settings apply");
    }
    match ownpg_core::config::profile::open_permissions(config_file) {
        Ok(None) => check(
            "profile_file",
            CheckStatus::Ok,
            false,
            format!("{shown} is readable by its owner only"),
        )
        .valued(shown.to_string()),
        Ok(Some(mode)) => check(
            "profile_file",
            CheckStatus::Failed,
            false,
            format!("{shown} has mode {mode:o}; run chmod 600 on it"),
        )
        .valued("other users can read it")
        .explained(problem_of(&Error::ConfigPermissions {
            path: config_file.to_path_buf(),
            mode,
        })),
        Err(error) => failed("profile_file", false, error.to_string(), &error),
    }
}

fn access_check(settings: &Settings) -> Check {
    let groups: Vec<&str> = settings
        .loaded_groups()
        .into_iter()
        .map(ownpg_core::config::ToolGroup::as_str)
        .collect();
    let change = if settings.mode.value.allows_writes() {
        "a call can change data; `--mode read-only` keeps a server to reading"
    } else {
        "a call can only read"
    };
    let schemas = if settings.reach().is_limit {
        "only this schema"
    } else {
        "every schema the role can reach"
    };
    check(
        "access",
        CheckStatus::Ok,
        true,
        format!("{change}; tool groups: {}; {schemas}", groups.join(", ")),
    )
    .valued(format!("{}, {schemas}", settings.mode.value))
}

fn problem_checks(problems: &[StoredProblem]) -> Vec<Check> {
    let unsolved: Vec<Check> = problems
        .iter()
        .filter(|problem| problem.level != ProblemLevel::Recovered)
        .map(problem_check)
        .collect();
    if !unsolved.is_empty() {
        return unsolved;
    }
    vec![check(
        "problems",
        CheckStatus::Ok,
        false,
        "nothing is failing, and no call was cut off",
    )]
}

const START_FAILED: &str = "server.start_failed";

fn problem_check(problem: &StoredProblem) -> Check {
    let mut found = check("problems", CheckStatus::Warning, false, problem.line()).valued(format!(
        "{} ({})",
        problem.code,
        problem.level.as_str()
    ));
    found.problem.what.clone_from(&problem.message);
    found.problem.causes = vec![
        format!(
            "{} time(s), first {}, last {}, in version {}",
            problem.count, problem.first_at, problem.last_at, problem.version
        ),
        format!("Effect: {}", problem.effect),
    ];
    if problem.code == START_FAILED && !problem.is_open {
        found.problem.causes.push(
            "That process has ended since, so a later start may have worked. This line goes after 7 days."
                .to_owned(),
        );
    }
    found
        .problem
        .causes
        .extend(problem.place.iter().map(|place| format!("Place: {place}")));
    found.problem.code.clone_from(&problem.code);
    found.problem.fix = match &problem.next_call {
        Some(call) => format!(
            "{}. Let the agent call {} {}: it {}.",
            problem.remedy,
            call.tool,
            serde_json::Value::Object(call.arguments.clone()),
            call.reason
        ),
        None => format!("{}.", problem.remedy.trim_end_matches('.')),
    };
    found
}

fn settings_warning(message: &str) -> Check {
    check("settings", CheckStatus::Warning, false, message).valued("see the problem below")
}

fn examine(global: &GlobalArgs, args: &DoctorArgs, process: &ProcessContext) -> Verdict {
    let mut checks = vec![profile_file_check(&process.paths.config_file)];
    push_skill_checks(process, &mut checks);
    checks.extend(
        ownpg_core::config::upkeep::changes(&process.paths.data_dir)
            .into_iter()
            .map(|change| check("settings_upkeep", CheckStatus::Ok, false, change)),
    );

    let flag_layer = match context::flag_layer(&args.connection, global, None) {
        Ok(flag_layer) => flag_layer,
        Err(error) => {
            checks.push(failed("settings", true, error.to_string(), &error).valued("not usable"));
            return finish_without_settings(process, checks);
        }
    };
    let lookup = context::keychain_lookup;
    let (settings, warnings) = match resolve(
        flag_layer,
        Sources {
            env: &process.env,
            paths: process.paths.clone(),
            keychain: Some(&lookup),
        },
    ) {
        Ok(resolved) => resolved,
        Err(error) => {
            let detail = format!("{error}. {}", error.remedy());
            checks.push(failed("settings", true, detail, &error).valued("not usable"));
            return finish_without_settings(process, checks);
        }
    };
    let settings = Arc::new(settings);
    checks.push(check(
        "settings",
        CheckStatus::Ok,
        true,
        format!(
            "database {}, schema {}, mode {}",
            settings.database.value, settings.schema.value, settings.mode.value
        ),
    ));
    checks.push(access_check(&settings));
    let notices = stored_notices(&process.paths.data_dir, Some(&settings));
    let problems = notices.problems.clone();
    checks.extend(problem_checks(&problems));
    checks.extend(
        warnings
            .iter()
            .map(|warning| settings_warning(&warning.message)),
    );

    let runtime = match tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    {
        Ok(runtime) => runtime,
        Err(error) => {
            let detail = format!("the runtime could not start: {error}");
            checks.push(
                check("runtime", CheckStatus::Failed, true, detail).valued("could not start"),
            );
            return finish(checks, None).with_problems(problems);
        }
    };
    let ssh_hints = context::ssh_hints(&process.env);
    let report = runtime.block_on(async {
        match Engine::start(Arc::clone(&settings), ssh_hints).await {
            Ok(engine) => run_connected_checks(&engine, &settings, notices, &mut checks).await,
            Err(error) => {
                let usual_command = doctor_command(&args.connection, global, Some(USUAL_PORT));
                checks.push(connection_failure(&error, &settings, usual_command));
                None
            }
        }
    });
    finish(checks, report).with_problems(problems)
}

fn finish_without_settings(process: &ProcessContext, mut checks: Vec<Check>) -> Verdict {
    let problems = stored_notices(&process.paths.data_dir, None).problems;
    if problems
        .iter()
        .any(|problem| problem.level != ProblemLevel::Recovered)
    {
        checks.extend(problem_checks(&problems));
    }
    finish(checks, None).with_problems(problems)
}

fn connection_failure(error: &Error, settings: &Settings, usual_command: String) -> Check {
    let mut problem = problem_of(error);
    let mut detail = error.to_string();
    if !problem.tried.is_empty() {
        detail.push_str(&format!(" (tried {})", problem.tried.join("; ")));
    }
    let causes = cause_chain(error);
    if !causes.is_empty() {
        detail.push_str(&format!("; caused by: {}", causes.join(" <- ")));
    }
    detail.push_str(&format!(". {}", error.remedy()));
    if matches!(error, Error::ConnectFailed { .. }) {
        let is_refused = causes.iter().any(|cause| cause.contains("refused"));
        let is_usual_port = settings.connection.port.value == USUAL_PORT;
        problem.commands.clear();
        problem.fix = if is_refused && !is_usual_port && settings.ssh.is_none() {
            problem.commands.push(usual_command);
            "Start PostgreSQL on that port, or try the usual one:".to_owned()
        } else if is_refused {
            "Start PostgreSQL there, or pass the right --host and --port.".to_owned()
        } else {
            "Check the address, and that PostgreSQL lets this role in with this password."
                .to_owned()
        };
    }
    check("connection", CheckStatus::Failed, true, detail)
        .valued(format!(
            "database {} could not be reached",
            settings.database.value
        ))
        .explained(problem)
}

const USUAL_PORT: u16 = 5432;

pub(crate) fn doctor_command(
    connection: &ConnectionArgs,
    global: &GlobalArgs,
    port: Option<u16>,
) -> String {
    let name_of = |option: Option<clap::builder::PossibleValue>| {
        option.map(|option| option.get_name().to_owned())
    };
    let path_of = |path: &PathBuf| path.display().to_string();
    let public = |typed: &Option<String>| typed.clone().filter(|typed| !may_hold_a_secret(typed));
    let config = global
        .config
        .as_ref()
        .filter(|_| global.is_config_typed)
        .map(path_of);
    let sslmode = connection.sslmode.and_then(|mode| mode.to_possible_value());
    let transport = connection
        .ssh_transport
        .and_then(|transport| transport.to_possible_value());
    let flags = [
        ("-d", public(&connection.database)),
        ("-s", public(&connection.schema)),
        ("-p", public(&connection.profile)),
        ("--host", public(&connection.host)),
        (
            "--port",
            port.or(connection.port).map(|port| port.to_string()),
        ),
        ("--user", public(&connection.user)),
        ("--sslmode", name_of(sslmode)),
        (
            "--sslrootcert",
            connection.sslrootcert.as_ref().map(path_of),
        ),
        ("--ssh", public(&connection.ssh)),
        ("--ssh-transport", name_of(transport)),
        ("--config", config),
    ];
    let mut command = "ownpg doctor".to_owned();
    for (flag, typed) in flags {
        if let Some(typed) = typed {
            let joint = if typed.starts_with('-') { '=' } else { ' ' };
            command.push_str(&format!(" {flag}{joint}{}", shell_word(&typed)));
        }
    }
    if connection.ssh_trust_new_host {
        command.push_str(" --ssh-trust-new-host");
    }
    command
}

fn may_hold_a_secret(typed: &str) -> bool {
    typed.contains("://")
        || typed.contains('=')
        || typed
            .rsplit_once('@')
            .is_some_and(|(login, _)| login.contains(':'))
}

fn push_skill_checks(process: &ProcessContext, checks: &mut Vec<Check>) {
    let switch = SkillSwitch::read(&process.env, &process.paths.data_dir);
    checks.push(
        check(
            "skill_auto_install",
            CheckStatus::Ok,
            false,
            format!("{}, decided by {}", switch.word(), switch.decided_by()),
        )
        .valued(switch.word()),
    );
    for problem in &switch.problems {
        checks.push(
            check(
                "skill_auto_install",
                CheckStatus::Warning,
                false,
                problem.clone(),
            )
            .valued("a setting is ignored")
            .fixed_by(
                "See what decides the switch:",
                Some("ownpg skill auto-install status".to_owned()),
            ),
        );
    }
    if let Some(home) = process.env.home() {
        checks.extend(inspect_clients(home).iter().map(skill_copy_check));
    }
}

fn skill_copy_check(copy: &SkillClientCopy) -> Check {
    let name = match copy.client {
        SkillClient::Claude => "skill_claude",
        SkillClient::Agents => "skill_agents",
        SkillClient::CommandCode => "skill_commandcode",
    };
    let client = copy.client.name();
    let file = copy.file.display().to_string();
    let install_command = format!("ownpg skill install --to {client}");
    let warned = |detail: String, value: String, what: String, fix: &str| {
        check(name, CheckStatus::Warning, false, detail)
            .valued(value)
            .explained(Problem {
                what,
                file: file.clone(),
                fix: fix.to_owned(),
                ..Problem::default()
            })
    };
    match &copy.copy {
        Ok(SkillCopy::Current) => {
            check(name, CheckStatus::Ok, false, format!("current: {file}")).valued("current")
        }
        Ok(SkillCopy::Missing) if copy.is_client_present => check(
            name,
            CheckStatus::Ok,
            false,
            format!("missing: {file}; run {install_command}"),
        )
        .valued("not installed; ownpg serve installs it when auto install is on"),
        Ok(SkillCopy::Missing) => Check {
            is_folder_missing: true,
            ..check(
                name,
                CheckStatus::Ok,
                false,
                format!("missing: {file}; that tool has no folder here, so serve writes nothing"),
            )
        },
        Ok(SkillCopy::Differs) => {
            let mut row = warned(
                format!("differs: {file} is not this build's copy; run {install_command}"),
                "differs from this build".to_owned(),
                format!("the {client} copy of the skill is not this build's copy"),
                "Replace it:",
            );
            row.problem.commands.push(install_command);
            row
        }
        Ok(SkillCopy::Newer { build }) => warned(
            format!("newer: ownpg {build} wrote {file}; use that build, and serve keeps the copy"),
            format!("written by the newer build {build}"),
            format!("the newer ownpg build {build} wrote the {client} copy of the skill"),
            "Use that build. ownpg serve keeps the copy.",
        ),
        Err(error) => {
            let detail = format!(
                "{error}: {}. {}",
                cause_chain(error).join(": "),
                error.remedy()
            );
            failed(name, false, detail, error).valued("could not be read")
        }
    }
}

async fn run_connected_checks(
    engine: &Engine,
    settings: &Settings,
    notices: StoredNotices,
    checks: &mut Vec<Check>,
) -> Option<DoctorReport> {
    let details = engine.details();
    push_connection_checks(&details, checks);
    push_role_check(engine, checks).await;
    push_search_path_check(&details, checks);
    push_schema_check(engine, checks).await;
    let audit_path = push_audit_check(settings, checks);
    push_tool_checks(engine, audit_path.as_deref(), notices, checks).await
}

fn push_connection_checks(details: &SessionDetails, checks: &mut Vec<Check>) {
    checks.push(check(
        "connection",
        CheckStatus::Ok,
        true,
        format!(
            "{} via {} as {}",
            details.target,
            details.via.as_str(),
            details.role
        ),
    ));
    checks.push(match details.tls_warning() {
        Some(warning) => check("tls", CheckStatus::Warning, false, warning)
            .valued("not verified")
            .fixed_by(
                "Set --sslmode verify-full and name the root certificate with --sslrootcert.",
                None,
            ),
        None => check(
            "tls",
            CheckStatus::Ok,
            false,
            match (&details.tls, details.is_tls_used) {
                (None, _) => "not applicable on a Unix socket".to_owned(),
                (Some(_), Some(false)) => "not encrypted, as configured".to_owned(),
                (Some(plan), _) if plan.verification == ownpg_core::connect::Verification::None => {
                    "encrypted, not verified".to_owned()
                }
                (Some(_), _) => "encrypted and verified as configured".to_owned(),
            },
        ),
    });
    let features = ownpg_core::engine::Features::from_version(details.server_version_num);
    checks.push(match features.version_warning(&details.server_version) {
        None => check(
            "server_version",
            CheckStatus::Ok,
            false,
            format!("PostgreSQL {}", details.server_version),
        ),
        Some(warning) => check("server_version", CheckStatus::Warning, false, warning)
            .valued(format!(
                "PostgreSQL {}, outside the tested range",
                details.server_version
            ))
            .fixed_by("Use a tested major version of PostgreSQL.", None),
    });
}

async fn push_role_check(engine: &Engine, checks: &mut Vec<Check>) {
    match engine.role().await {
        Ok(role) => checks.push(match role.warning() {
            Some(warning) => check("role", CheckStatus::Warning, false, warning)
                .valued(format!("{} is an elevated role", role.name))
                .fixed_by(
                    "Connect as a role without that attribute. --strict-role refuses such a role.",
                    None,
                ),
            None => check(
                "role",
                CheckStatus::Ok,
                false,
                format!("{} carries no elevated attribute", role.name),
            ),
        }),
        Err(error) => checks.push(failed("role", true, error.to_string(), &error)),
    }
}

fn push_search_path_check(details: &SessionDetails, checks: &mut Vec<Check>) {
    checks.push(check(
        "search_path",
        CheckStatus::Ok,
        false,
        if details.pooled {
            "empty; the connection is pooled and every name must be qualified".to_owned()
        } else {
            details.search_path.clone()
        },
    ));
}

async fn push_schema_check(engine: &Engine, checks: &mut Vec<Check>) {
    checks.push(match public_schema_grants_create(engine).await {
        Ok(true) => check(
            "public_schema",
            CheckStatus::Warning,
            false,
            "schema public grants CREATE to PUBLIC; run REVOKE CREATE ON SCHEMA public FROM PUBLIC"
                .to_owned(),
        )
        .valued("every role can create objects in it")
        .explained(Problem {
            what: "schema public grants CREATE to PUBLIC, so every role can create objects in it"
                .to_owned(),
            fix: "Run this as the owner of the schema:".to_owned(),
            commands: vec!["REVOKE CREATE ON SCHEMA public FROM PUBLIC;".to_owned()],
            ..Problem::default()
        }),
        Ok(false) => check(
            "public_schema",
            CheckStatus::Ok,
            false,
            "schema public grants no CREATE to PUBLIC".to_owned(),
        ),
        Err(error) => check(
            "public_schema",
            CheckStatus::Warning,
            false,
            error.to_string(),
        )
        .valued("could not be checked")
        .explained(problem_of(&error)),
    });
}

fn push_audit_check(settings: &Settings, checks: &mut Vec<Check>) -> Option<PathBuf> {
    match audit_probe(settings) {
        Ok(path) => {
            checks.push(match &path {
                Some(path) => {
                    let directory = path
                        .parent()
                        .filter(|parent| !parent.as_os_str().is_empty())
                        .map_or_else(|| path.as_path(), |parent| parent);
                    check(
                        "audit",
                        CheckStatus::Ok,
                        false,
                        format!(
                            "writable in {}; the running server writes its own file there",
                            directory.display()
                        ),
                    )
                    .valued(format!("writable in {}", directory.display()))
                }
                None => check("audit", CheckStatus::Warning, false, "off").explained(Problem {
                    what: "the audit log is off, so no call is recorded".to_owned(),
                    fix: "Remove audit = false from the profile, or OWNPG_AUDIT from the environment."
                        .to_owned(),
                    ..Problem::default()
                }),
            });
            path
        }
        Err(error) => {
            checks.push(
                failed("audit", false, error.to_string(), &error).valued("cannot be written"),
            );
            None
        }
    }
}

fn loaded_tools(report: &DoctorReport) -> String {
    let groups = if report.loaded_groups.is_empty() {
        "the default group only".to_owned()
    } else {
        format!("with the groups {}", report.loaded_groups.join(", "))
    };
    format!("{} tools loaded, {groups}", report.tools.len())
}

fn failed_attempts(attempts: &[AttemptLine]) -> Vec<String> {
    attempts
        .iter()
        .filter(|attempt| attempt.outcome.starts_with("failed"))
        .map(|attempt| format!("{} as {}", attempt.target, attempt.user))
        .collect()
}

async fn push_tool_checks(
    engine: &Engine,
    audit_path: Option<&Path>,
    notices: StoredNotices,
    checks: &mut Vec<Check>,
) -> Option<DoctorReport> {
    match doctor_report(engine, audit_path, None, notices).await {
        Ok(report) => {
            let missed = failed_attempts(&report.attempts);
            if !missed.is_empty()
                && let Some(connection) = checks.iter_mut().find(|check| check.name == "connection")
            {
                connection.value = format!(
                    "{}; no answer first from {}",
                    connection.value,
                    missed.join(", ")
                );
            }
            checks.push(
                check("tools", CheckStatus::Ok, false, report.tools.join(", "))
                    .valued(loaded_tools(&report)),
            );
            for program in &report.host_programs {
                let name: &'static str = ownpg_core::tools::host::PROGRAMS
                    .iter()
                    .copied()
                    .find(|known| *known == program.name)
                    .unwrap_or("host_program");
                checks.push(match (&program.path, &program.version) {
                    (Some(path), Some(version)) => program.note.as_ref().map_or_else(
                        || check(name, CheckStatus::Ok, false, format!("{path} ({version})")),
                        |note| {
                            check(
                                name,
                                CheckStatus::Warning,
                                false,
                                format!("{path} ({version}), {note}"),
                            )
                            .explained(Problem {
                                what: format!("{} is older than the server", program.name),
                                file: path.clone(),
                                fix: "Install the PostgreSQL client programs of the server's major version, and name their directory with OWNPG_PG_BINDIR."
                                    .to_owned(),
                                ..Problem::default()
                            })
                        },
                    ),
                    (Some(path), None) => check(
                        name,
                        CheckStatus::Warning,
                        false,
                        format!("{path} (the version could not be read)"),
                    )
                    .valued("the version could not be read")
                    .explained(Problem {
                        what: format!("{} did not say its version", program.name),
                        file: path.clone(),
                        fix: "Check that the program runs, or name another directory with OWNPG_PG_BINDIR."
                            .to_owned(),
                        ..Problem::default()
                    }),
                    (None, _) => check(
                        name,
                        CheckStatus::Warning,
                        false,
                        "not found through pg_bindir or an absolute PATH entry".to_owned(),
                    )
                    .valued("not found")
                    .explained(Problem {
                        what: format!("{} was not found", program.name),
                        fix: "Install the PostgreSQL client programs, or name their directory with OWNPG_PG_BINDIR."
                            .to_owned(),
                        ..Problem::default()
                    }),
                });
            }
            Some(report)
        }
        Err(error) => {
            checks.push(failed("report", false, error.to_string(), &error));
            None
        }
    }
}

fn finish(checks: Vec<Check>, report: Option<DoctorReport>) -> Verdict {
    Verdict {
        format_version: FORMAT_VERSION,
        version: crate::build_info::version_line(),
        status: Verdict::overall(&checks),
        checks,
        problems: Vec::new(),
        report,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn each_skill_copy_state_has_its_own_word_and_never_fails_the_verdict() {
        let states = [
            (Ok(SkillCopy::Current), CheckStatus::Ok, "current: "),
            (Ok(SkillCopy::Missing), CheckStatus::Ok, "missing: "),
            (Ok(SkillCopy::Differs), CheckStatus::Warning, "differs: "),
            (
                Ok(SkillCopy::Newer {
                    build: "9999.0.0".to_owned(),
                }),
                CheckStatus::Warning,
                "newer: ownpg 9999.0.0",
            ),
            (
                Err(Error::ConfigUnreadable {
                    path: PathBuf::from("/tmp/skill"),
                    source: std::io::Error::other("no"),
                }),
                CheckStatus::Failed,
                "/tmp/skill could not be read",
            ),
        ];
        for (copy, status, words) in states {
            let row = skill_copy_check(&SkillClientCopy {
                client: SkillClient::CommandCode,
                file: PathBuf::from("/tmp/skills/ownpg/SKILL.md"),
                is_client_present: true,
                copy,
            });
            assert_eq!(row.name, "skill_commandcode");
            assert_eq!(row.status, status, "{}", row.detail);
            assert!(row.detail.starts_with(words), "{}", row.detail);
            assert_eq!(finish(vec![row], None).exit_class(), ExitClass::Success);
        }
    }

    #[test]
    fn the_doctor_command_repeats_what_was_typed_and_never_a_secret() {
        let typed = |text: &str| Some(text.to_owned());
        let global = |is_config_typed| GlobalArgs {
            config: Some(PathBuf::from("/tmp/my file.toml")),
            is_config_typed,
            ..GlobalArgs::default()
        };
        let connection = ConnectionArgs {
            database: typed("app"),
            schema: typed("-odd"),
            port: Some(6543),
            sslmode: Some(crate::cli::SslModeOption::VerifyFull),
            ssh: typed("deploy@bastion.example:22"),
            ssh_transport: Some(crate::cli::SshTransportOption::System),
            ssh_trust_new_host: true,
            ..ConnectionArgs::default()
        };
        assert_eq!(
            doctor_command(&connection, &global(true), None),
            "ownpg doctor -d app -s=-odd --port 6543 --sslmode verify-full --ssh deploy@bastion.example:22 --ssh-transport system --config '/tmp/my file.toml' --ssh-trust-new-host"
        );
        let secret = ConnectionArgs {
            database: typed("postgresql://sam:hunter2@db.example/app"),
            host: typed("host=db.example password=hunter2"),
            ssh: typed("sam:hunter2@bastion.example"),
            ..ConnectionArgs::default()
        };
        assert_eq!(
            doctor_command(&secret, &global(false), Some(USUAL_PORT)),
            "ownpg doctor --port 5432"
        );
    }

    #[test]
    fn a_required_failure_fails_the_verdict_and_a_warning_does_not() {
        let warned = finish(
            vec![
                check("a", CheckStatus::Ok, true, ""),
                check("b", CheckStatus::Warning, false, ""),
            ],
            None,
        );
        assert_eq!(warned.status, CheckStatus::Warning);
        assert_eq!(warned.exit_class(), ExitClass::Success);
        let failed = finish(vec![check("a", CheckStatus::Failed, true, "")], None);
        assert_eq!(failed.status, CheckStatus::Failed);
        assert_eq!(failed.exit_class(), ExitClass::Runtime);
        let optional = finish(vec![check("a", CheckStatus::Failed, false, "")], None);
        assert_eq!(optional.status, CheckStatus::Warning);
    }

    #[test]
    fn the_report_names_what_did_not_run_and_why() {
        let row = |name, status| check(name, status, true, "detail");
        let stopped = finish(
            vec![
                row("profile_file", CheckStatus::Ok),
                row("settings", CheckStatus::Ok),
                row("connection", CheckStatus::Failed),
            ],
            None,
        );
        let report = shown_report(&stopped);
        assert_eq!(report.not_run_reason, "the connection failed");
        assert_eq!(report.not_run.len(), 8, "{:?}", report.not_run);
        assert_eq!(report.problems.len(), 1);
        assert_eq!(report.result, Status::Failed);

        let connected = finish(
            EXPECTED
                .into_iter()
                .filter(|name| *name != "host_programs")
                .chain(ownpg_core::tools::host::PROGRAMS.iter().copied())
                .map(|name| row(name, CheckStatus::Ok))
                .collect(),
            None,
        );
        let report = shown_report(&connected);
        assert!(report.not_run.is_empty(), "{:?}", report.not_run);
        assert!(report.problems.is_empty());
        let names: Vec<&str> = report
            .sections
            .iter()
            .flat_map(|section| section.checks.iter().map(|row| row.name.as_str()))
            .collect();
        assert!(names.contains(&"pg_dump") && names.contains(&"public schema"));
        assert_eq!(names.len(), connected.checks.len());
    }

    #[test]
    fn the_json_of_a_check_holds_only_its_four_fields() {
        let row = check("tls", CheckStatus::Warning, false, "not verified").fixed_by("x", None);
        assert_eq!(
            serde_json::to_value(row).unwrap(),
            serde_json::json!({
                "name": "tls",
                "status": "warning",
                "is_required": false,
                "detail": "not verified",
            })
        );
    }
}
