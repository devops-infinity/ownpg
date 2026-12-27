use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::time::{Duration, Instant};

use futures_util::future::BoxFuture;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::json;
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio_util::sync::CancellationToken;

use super::approvals::APPROVALS_TABLE;
use super::backup_contents::{self, Contents, Scope};
use super::change::{self, AddedReport, WithChange, next_call};
use super::confirm::Verdict;
use super::ddl::{Toggle, parse_integer, scoped_name};
use super::leftover_files;
use super::new_database::{self, LikeAnother};
use super::point_in_time::{has_running_server, shell_word};
use super::upgrade::servers_still_running;
use super::{AuditFacts, Call, Outcome, Route, ToolFailure, ToolOutput, route};
use crate::audit::Decision;
use crate::classify::{Classification, StatementClass};
use crate::config::profile::PLATFORM_TRUST_STORE;
use crate::config::programs::find_program;
use crate::config::{ConnectionSettings, Mode, Settings};
use crate::connect::{Endpoint, Via};
use crate::error::{Error, PROGRAM_TIMED_OUT, Result};
use crate::hash::sha256_hex;
use crate::notices::{NotedProgram, NoticeBoard};
use crate::render::{append_indented_lines, quote_identifier, quote_literal};
use crate::secrets::quoted_connection_value;
use crate::shape::UNTRUSTED_NOTICE;
use crate::tied_programs::{self, Reach, StartedProgram};
use crate::tool_specs;

pub const PROGRAMS: [&str; 5] = [
    "pg_dump",
    "pg_dumpall",
    "pg_restore",
    "pg_basebackup",
    "pg_upgrade",
];
pub const TAIL_LINES: usize = 50;
pub const PROGRESS_LINES: usize = 1_000;
const FAILURE_LINES: usize = 6;
pub const VERSION_TIMEOUT: Duration = Duration::from_secs(5);

const DUMP_DESCRIPTION: &str = "Run pg_dump on the host against the connected database and write the archive into the configured output_dir with mode 0600. It holds every schema and extension of the database; name `schema` for one schema only, or `tables` for some tables of it. On a server that the operator limited to one schema it holds that schema. Choose the custom, directory, tar, or plain format, and dump only the data or only the definitions. Progress comes from the program's own verbose output when the client sends a progress token. The password never reaches the command line.";
const DUMPALL_DESCRIPTION: &str = "Run pg_dumpall --globals-only on the host to dump roles and tablespaces (no database contents) into the configured output_dir with mode 0600. Role password hashes are left out unless no_role_passwords is false. The maintenance connection uses the connected database.";
const RESTORE_DESCRIPTION: &str = "Load a dump from the backup folder with pg_restore, or with psql when it is a plain SQL file. Without new_database it goes into the database of the call, limited to one schema. new_database makes a database of that name first and restores the whole archive into it, or only the parts in schemas or tables; when the restore fails or is cancelled, the new database is dropped again. from_database names the database whose backup folder holds the file. It runs as one transaction by default, so a failed restore leaves the database untouched; parallel jobs or transaction_size switch that off and stop at the first error instead. clean drops the objects first (skipping ones that do not exist yet) and needs confirm or a confirmation prompt. A new database gets no subscription of the archive, and with only parts of it no publication; the notes say so. The ownpg_approvals table never comes back: an archive is restored without it, a new database made from a plain SQL dump loses it before the answer, and a plain SQL dump that holds it goes only into a new database. A restore that starts and ends without a clear answer reports commit.outcome_unknown, because part of it may be committed. Runs only in a write mode.";
const BASEBACKUP_DESCRIPTION: &str = "Run pg_basebackup on the host to take a physical copy of the whole cluster into a new directory under the configured output_dir (mode 0700). The connected role needs the REPLICATION attribute, and pg_hba.conf a line for replication from this host. It asks for a fast checkpoint, so the copy starts at once after a burst of writes that a busy server feels for some seconds; checkpoint spread writes gently and can wait for minutes, also on a small server. Progress comes from the program's own progress output when the client sends a progress token.";
const UPGRADE_CHECK_DESCRIPTION: &str = "Run pg_upgrade --check on the host to test whether the old cluster can be upgraded to the new binaries without changing anything. Both data directories and the old binary directory must be absolute paths on this host; the new binary directory defaults to the one that holds pg_upgrade. pg_upgrade 15 and later write their logs to pg_upgrade_output.d inside the new data directory and remove them when the check passes; earlier versions write them to the configured output_dir, where the check runs.";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, JsonSchema)]
pub struct HostProgram {
    pub name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
}

const FORWARDED_ENVIRONMENT: &[&str] = &[
    "PATH",
    "HOME",
    "SYSTEMROOT",
    "TEMP",
    "TMP",
    "PGCLIENTENCODING",
    "PGTZ",
    "PGDATESTYLE",
    "PGGEQO",
    "PGSSLNEGOTIATION",
    "PGSSLSNI",
    "PGSSLCERTMODE",
    "PGGSSENCMODE",
    "PGREQUIREPEER",
    "PGTARGETSESSIONATTRS",
];
const FORWARDED_PLACES: &[&str] = &["PGSSLCRL", "PGSSLCRLDIR", "PGSYSCONFDIR", "PGLOCALEDIR"];

fn whole_path(path: &Path) -> PathBuf {
    std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf())
}

fn base_command(program: &Path) -> tokio::process::Command {
    let mut command = tokio::process::Command::new(program);
    command.env_clear();
    for key in FORWARDED_ENVIRONMENT {
        if let Some(variable_value) = std::env::var_os(key) {
            command.env(key, variable_value);
        }
    }
    for key in FORWARDED_PLACES {
        if let Some(place) = std::env::var_os(key).filter(|place| !place.is_empty()) {
            command.env(key, whole_path(Path::new(&place)));
        }
    }
    if let Some(folder) = program.parent().filter(|folder| folder.is_absolute()) {
        command.current_dir(folder);
    }
    command.stdin(Stdio::null());
    command.kill_on_drop(true);
    command
}

const CAPTURE_BYTE_CAP: usize = 4 * 1024 * 1024;
const LISTING_BYTE_CAP: usize = 256 * 1024 * 1024;
const LISTING_TIMEOUT: Duration = Duration::from_secs(900);
const VERSION_LIMIT: Duration = Duration::from_secs(10);

pub(crate) struct Captured {
    pub exit_code: Option<i32>,
    pub stdout: String,
    pub stderr: String,
    pub timed_out: bool,
}

pub(crate) async fn capture_program(
    call: &Call,
    program: &str,
    arguments: &[String],
    timeout: Duration,
) -> Result<Captured> {
    let Some(path) = find_program(call.settings(), program) else {
        return Err(Error::HostBinaryMissing {
            name: program.to_owned(),
        });
    };
    capture_on_other_server(call, &path, arguments, &[], None, timeout).await
}

async fn capture_list(call: &Call, path: &Path, arguments: &[String]) -> Result<Captured> {
    let watch = Watch {
        cancel: Some(&call.cancel),
        notices: Some(&call.context.notices),
        byte_cap: LISTING_BYTE_CAP,
    };
    capture(
        base_command(path),
        path,
        arguments,
        None,
        watch,
        LISTING_TIMEOUT,
    )
    .await
}

pub(crate) async fn capture_on_other_server(
    call: &Call,
    path: &Path,
    arguments: &[String],
    changed_variables: &[(&str, String)],
    folder: Option<&Path>,
    timeout: Duration,
) -> Result<Captured> {
    let environment = environment_of(call, path, SignIn::At(changed_variables)).await?;
    let mut command = base_command(path);
    for (key, variable_value) in &environment.vars {
        command.env(key, variable_value);
    }
    for (key, variable_value) in changed_variables {
        command.env(key, variable_value);
    }
    capture(command, path, arguments, folder, Watch::of(call), timeout).await
}

struct KeptForTheProgram {
    login: Option<ConnectionEnv>,
    socket_folder: Option<tempfile::TempDir>,
    noted: Option<NotedProgram>,
    is_running: bool,
}

impl Drop for KeptForTheProgram {
    fn drop(&mut self) {
        if !self.is_running {
            return;
        }
        if let Some(passfile) = self.login.take().and_then(|login| login.passfile) {
            passfile.stay();
        }
        if let Some(folder) = self.socket_folder.take() {
            let place = folder.keep();
            tracing::debug!(folder = %place.display(), "the socket folder stays for the program that goes on");
        }
        if let Some(noted) = self.noted.take() {
            std::mem::forget(noted);
        }
    }
}

fn end_of_the_file(path: &Path) -> String {
    use std::io::{Read as _, Seek as _};
    let mut kept = Vec::new();
    let read = std::fs::File::open(path).and_then(|mut file| {
        let length = file.metadata()?.len();
        file.seek(std::io::SeekFrom::Start(
            length.saturating_sub(CAPTURE_BYTE_CAP as u64),
        ))?;
        file.read_to_end(&mut kept)
    });
    if let Err(error) = read {
        tracing::warn!(%error, path = %path.display(), "the output of a program could not be read");
    }
    String::from_utf8_lossy(&kept).into_owned()
}

fn detached_command(
    path: &Path,
    arguments: &[String],
    folder: &Path,
) -> std::io::Result<tokio::process::Command> {
    let output = std::fs::File::create(folder.join(leftover_files::UPGRADE_OUTPUT))?;
    let errors = std::fs::File::create(folder.join(leftover_files::UPGRADE_ERRORS))?;
    if cfg!(unix)
        && let Err(error) = output.try_lock()
    {
        tracing::debug!(%error, "the output of the program is not marked as in use");
    }
    let mut command = base_command(path);
    command.args(arguments);
    command.current_dir(folder);
    command.stdout(Stdio::from(output));
    command.stderr(Stdio::from(errors));
    command.kill_on_drop(false);
    #[cfg(unix)]
    command.process_group(0);
    Ok(command)
}

pub(crate) async fn capture_with_login(
    call: &Call,
    path: &Path,
    arguments: &[String],
    folder: &Path,
    socket_folder: Option<tempfile::TempDir>,
    timeout: Duration,
) -> Result<Captured> {
    let program = program_name(path);
    let failed = |error: std::io::Error| Error::SubprocessFailed {
        program: program_name(path),
        status: error.to_string(),
    };
    let mut command =
        detached_command(path, arguments, folder).map_err(|source| Error::ConfigUnwritable {
            path: folder.to_path_buf(),
            source,
        })?;
    let login = connection_env(call, SignIn::AnywhereFrom(folder))
        .await
        .ok();
    for (key, variable_value) in login.iter().flat_map(|login| &login.vars) {
        if key == "PGPASSFILE" && !variable_value.is_empty() {
            command.env(key, variable_value);
        }
    }
    let mut kept = KeptForTheProgram {
        login,
        socket_folder,
        noted: None,
        is_running: false,
    };
    let mut child = tied_programs::start(&program, command)
        .await
        .map_err(failed)?;
    kept.is_running = true;
    kept.noted = noted_program(&call.context.notices, &program, &child);
    let ended = tokio::time::timeout(timeout, child.wait()).await;
    if ended.is_err() {
        tied_programs::stop(&mut child, Reach::ItsGroup).await;
    }
    kept.is_running = false;
    drop(kept);
    let timed_out = ended.is_err();
    let exit_code = match ended {
        Ok(status) => status.map_err(failed)?.code(),
        Err(_) => None,
    };
    Ok(Captured {
        exit_code,
        stdout: end_of_the_file(&folder.join(leftover_files::UPGRADE_OUTPUT)),
        stderr: end_of_the_file(&folder.join(leftover_files::UPGRADE_ERRORS)),
        timed_out,
    })
}

pub(crate) async fn capture_offline(
    path: &Path,
    arguments: &[String],
    folder: Option<&Path>,
    cancel: Option<&CancellationToken>,
    timeout: Duration,
) -> Result<Captured> {
    let watch = Watch {
        cancel,
        notices: None,
        byte_cap: CAPTURE_BYTE_CAP,
    };
    capture(base_command(path), path, arguments, folder, watch, timeout).await
}

async fn wait_for_cancel(cancel: Option<&CancellationToken>) {
    match cancel {
        Some(cancel) if !crate::engine::is_cleaning_up() => cancel.cancelled().await,
        _ => std::future::pending().await,
    }
}

#[derive(Clone, Copy)]
struct Watch<'a> {
    cancel: Option<&'a CancellationToken>,
    notices: Option<&'a Arc<NoticeBoard>>,
    byte_cap: usize,
}

impl<'a> Watch<'a> {
    fn of(call: &'a Call) -> Self {
        Self {
            cancel: Some(&call.cancel),
            notices: Some(&call.context.notices),
            byte_cap: CAPTURE_BYTE_CAP,
        }
    }
}

fn program_name(path: &Path) -> String {
    path.file_name()
        .map_or_else(String::new, |name| name.to_string_lossy().into_owned())
}

fn noted_program(
    notices: &Arc<NoticeBoard>,
    name: &str,
    child: &tokio::process::Child,
) -> Option<NotedProgram> {
    let call = crate::engine::current_call()?;
    Some(notices.program_started(call, StartedProgram::of(name, child)?))
}

async fn capture(
    mut command: tokio::process::Command,
    path: &Path,
    arguments: &[String],
    folder: Option<&Path>,
    watch: Watch<'_>,
    timeout: Duration,
) -> Result<Captured> {
    let program = program_name(path);
    command.args(arguments);
    if let Some(folder) = folder {
        command.current_dir(folder);
    }
    command.stdout(Stdio::piped());
    command.stderr(Stdio::piped());
    command.kill_on_drop(true);
    let mut child = tied_programs::start(&program, command)
        .await
        .map_err(|error| Error::SubprocessFailed {
            program: program.clone(),
            status: error.to_string(),
        })?;
    let _noted = watch
        .notices
        .and_then(|notices| noted_program(notices, &program, &child));
    let stdout_pipe = child.stdout.take();
    let stderr_pipe = child.stderr.take();
    let collect = async {
        let (stdout, stderr) = tokio::join!(
            async {
                match stdout_pipe {
                    Some(pipe) => read_capped(pipe, watch.byte_cap).await,
                    None => Ok(Vec::new()),
                }
            },
            async {
                match stderr_pipe {
                    Some(pipe) => read_capped(pipe, watch.byte_cap).await,
                    None => Ok(Vec::new()),
                }
            },
        );
        let status = child.wait().await?;
        Ok::<_, std::io::Error>((status, stdout?, stderr?))
    };
    let ended = {
        let collected = tokio::time::timeout(timeout, collect);
        tokio::select! {
            collected = collected => Some(collected),
            () = wait_for_cancel(watch.cancel) => None,
        }
    };
    let Some(ended) = ended else {
        tied_programs::stop(&mut child, Reach::Program).await;
        return Err(Error::CallCancelled);
    };
    if ended.is_err() {
        tied_programs::stop(&mut child, Reach::Program).await;
    }
    match ended {
        Ok(Ok((status, stdout, stderr))) => Ok(Captured {
            exit_code: status.code(),
            stdout: String::from_utf8_lossy(&stdout).into_owned(),
            stderr: String::from_utf8_lossy(&stderr).into_owned(),
            timed_out: false,
        }),
        Ok(Err(error)) => Err(Error::SubprocessFailed {
            program,
            status: error.to_string(),
        }),
        Err(_) => Ok(Captured {
            exit_code: None,
            stdout: String::new(),
            stderr: String::new(),
            timed_out: true,
        }),
    }
}

async fn read_capped<R>(mut reader: R, byte_cap: usize) -> std::io::Result<Vec<u8>>
where
    R: tokio::io::AsyncRead + Unpin,
{
    use tokio::io::AsyncReadExt as _;
    let mut kept = Vec::new();
    let mut chunk = vec![0_u8; 16 * 1024];
    loop {
        let read = reader.read(&mut chunk).await?;
        if read == 0 {
            break;
        }
        let room = byte_cap.saturating_sub(kept.len());
        if let Some(part) = chunk.get(..read.min(room)) {
            kept.extend_from_slice(part);
        }
    }
    Ok(kept)
}

fn age_note(version: &str, server_major: i32) -> Option<String> {
    let major = super::upgrade::major_of(version)?;
    (major < server_major).then(|| {
        format!(
            "older than the server, PostgreSQL {server_major}; install the client programs of {server_major} and name their folder in pg_bindir"
        )
    })
}

pub async fn program_report(settings: &Settings, server_major: i32) -> Vec<HostProgram> {
    let mut report_lines = Vec::new();
    for name in PROGRAMS {
        let Some(path) = find_program(settings, name) else {
            report_lines.push(HostProgram {
                name: name.to_owned(),
                path: None,
                version: None,
                note: None,
            });
            continue;
        };
        let mut command = base_command(&path);
        command.arg("--version");
        command.stdout(Stdio::piped());
        command.stderr(Stdio::null());
        let version = match tokio::time::timeout(VERSION_TIMEOUT, command.output()).await {
            Ok(Ok(output)) if output.status.success() => String::from_utf8_lossy(&output.stdout)
                .lines()
                .next()
                .map(str::trim)
                .filter(|line| !line.is_empty())
                .map(str::to_owned),
            _ => None,
        };
        report_lines.push(HostProgram {
            name: name.to_owned(),
            path: Some(path.display().to_string()),
            note: version
                .as_deref()
                .and_then(|version| age_note(version, server_major)),
            version,
        });
    }
    report_lines
}

struct ConnectionEnv {
    needs_a_refusal: bool,
    vars: Vec<(String, String)>,
    passfile: Option<PrivateFile>,
}

fn pgpass_escape(text: &str) -> String {
    text.replace('\\', "\\\\").replace(':', "\\:")
}

#[derive(Clone, Copy)]
enum SignIn<'a> {
    At(&'a [(&'a str, String)]),
    AnywhereFrom(&'a Path),
}

impl SignIn<'_> {
    fn is_on_another_host(self) -> bool {
        matches!(self, Self::At(changed) if changed.iter().any(|(name, _)| *name == "PGHOST"))
    }

    fn is_at_the_connected_server(self) -> bool {
        matches!(self, Self::At(changed) if !changed.iter().any(|(name, _)| ["PGHOST", "PGPORT"].contains(name)))
    }
}

fn host_address(connection: &ConnectionSettings, sign_in: SignIn<'_>) -> Option<String> {
    let is_beside_a_name = connection.host.is_some() && !sign_in.is_on_another_host();
    let address = connection.hostaddr.as_ref().filter(|_| is_beside_a_name)?;
    let address: std::net::IpAddr = address.value.parse().ok()?;
    Some(address.to_string())
}

pub(super) fn connect_to(database: &str) -> String {
    format!("--dbname=dbname={}", quoted_connection_value(database))
}

fn password_lines(addresses: &[(String, String)], user: &str, password: &str) -> String {
    let (user, password) = (pgpass_escape(user), pgpass_escape(password));
    addresses
        .iter()
        .map(|(host, port)| format!("{host}:{port}:*:{user}:{password}\n"))
        .collect()
}

fn sign_in_addresses(vars: &[(String, String)], sign_in: SignIn<'_>) -> Vec<(String, String)> {
    let SignIn::At(changed) = sign_in else {
        return vec![("*".to_owned(), "*".to_owned())];
    };
    let chosen = |name: &str| {
        changed
            .iter()
            .find(|(key, _)| *key == name)
            .map(|(_, given)| given)
            .or_else(|| {
                vars.iter()
                    .find(|(key, _)| key == name)
                    .map(|(_, given)| given)
            })
            .map_or_else(|| "*".to_owned(), |given| pgpass_escape(given))
    };
    let (host, port) = (chosen("PGHOST"), chosen("PGPORT"));
    if host.starts_with('/') {
        return vec![(host, port.clone()), ("localhost".to_owned(), port)];
    }
    vec![(host, port)]
}

const NO_CLEAR_TEXT_PASSWORD: &str = "!password";

async fn connection_env(call: &Call, sign_in: SignIn<'_>) -> Result<ConnectionEnv> {
    let settings = call.settings();
    let details = call.engine().details();
    let endpoint = match (details.via, details.endpoint) {
        (Via::Ssh, _) | (_, None) => {
            return Err(Error::ConfigInvalid {
                setting: "ssh tunnel".to_owned(),
                value: details.target,
                detail: "host programs cannot use the in-process SSH tunnel; connect directly, or run the program on the far host".to_owned(),
            });
        }
        (_, Some(endpoint)) => endpoint,
    };
    let connection = &settings.connection;
    let is_connected_server = sign_in.is_at_the_connected_server();
    let is_in_the_open = is_connected_server
        && !details.is_tls_used
        && crate::connect::refuses_clear_text(connection, &endpoint);
    let mut vars = Vec::new();
    match endpoint {
        Endpoint::Socket { directory, port } => {
            vars.push(("PGHOST".to_owned(), directory.display().to_string()));
            vars.push(("PGPORT".to_owned(), port.to_string()));
        }
        Endpoint::Tcp { host, port } => {
            vars.push(("PGHOST".to_owned(), host));
            vars.push(("PGPORT".to_owned(), port.to_string()));
            vars.extend(
                host_address(connection, sign_in).map(|address| ("PGHOSTADDR".to_owned(), address)),
            );
            let sslmode = connection.sslmode.value;
            let sslmode_of_the_program = if is_connected_server && details.is_tls_used {
                sslmode.at_least_require()
            } else {
                sslmode
            };
            vars.push((
                "PGSSLMODE".to_owned(),
                sslmode_of_the_program.as_str().to_owned(),
            ));
            if is_in_the_open {
                vars.push((
                    "PGREQUIREAUTH".to_owned(),
                    NO_CLEAR_TEXT_PASSWORD.to_owned(),
                ));
            }
            vars.push((
                "PGCHANNELBINDING".to_owned(),
                connection.channel_binding.value.as_str().to_owned(),
            ));
            if connection.ssl_negotiation.value == crate::config::SslNegotiation::Direct {
                vars.push((
                    "PGSSLNEGOTIATION".to_owned(),
                    connection.ssl_negotiation.value.as_str().to_owned(),
                ));
            }
            for (key, path) in [
                ("PGSSLROOTCERT", &connection.sslrootcert),
                ("PGSSLCERT", &connection.sslcert),
                ("PGSSLKEY", &connection.sslkey),
            ] {
                if let Some(path) = path {
                    let place = if path.value == Path::new(PLATFORM_TRUST_STORE) {
                        path.value.clone()
                    } else {
                        whole_path(&path.value)
                    };
                    vars.push((key.to_owned(), place.display().to_string()));
                }
            }
        }
    }
    vars.push(("PGUSER".to_owned(), details.user.clone()));
    vars.push(("PGDATABASE".to_owned(), settings.database.value.clone()));
    vars.push((
        "PGCONNECT_TIMEOUT".to_owned(),
        connection
            .connect_timeout
            .value
            .as_secs()
            .max(1)
            .to_string(),
    ));
    vars.push((
        "PGAPPNAME".to_owned(),
        connection.application_name.value.clone(),
    ));
    if let Some(options) = &connection.options {
        vars.push(("PGOPTIONS".to_owned(), options.value.clone()));
    }
    let mut passfile = None;
    if let Some(password) = &connection.password {
        crate::config::profile::create_private_directory(&settings.paths.data_dir).map_err(
            |error| Error::ConfigUnwritable {
                path: settings.paths.data_dir.clone(),
                source: error,
            },
        )?;
        leftover_files::sweep_secrets(&settings.paths.data_dir);
        let folder = match sign_in {
            SignIn::At(_) => settings.paths.data_dir.as_path(),
            SignIn::AnywhereFrom(folder) => folder,
        };
        let file = private_file_in(
            folder,
            leftover_files::PASSWORD_PREFIX,
            &password_lines(
                &sign_in_addresses(&vars, sign_in),
                &details.user,
                password.value.expose(),
            ),
        )?;
        vars.push(("PGPASSFILE".to_owned(), file.path().display().to_string()));
        passfile = Some(file);
    } else {
        vars.push(("PGPASSFILE".to_owned(), String::new()));
    }
    let needs_a_refusal = is_in_the_open && passfile.is_some();
    Ok(ConnectionEnv {
        vars,
        passfile,
        needs_a_refusal,
    })
}

const FIRST_MAJOR_WITH_REQUIRE_AUTH: i32 = 16;

fn sends_what_is_asked(needs_a_refusal: bool, client_major: Option<i32>) -> bool {
    needs_a_refusal && client_major.is_none_or(|major| major < FIRST_MAJOR_WITH_REQUIRE_AUTH)
}

async fn environment_of(call: &Call, path: &Path, sign_in: SignIn<'_>) -> Result<ConnectionEnv> {
    let environment = connection_env(call, sign_in).await?;
    if !environment.needs_a_refusal {
        return Ok(environment);
    }
    let version = ["--version".to_owned()];
    let printed = capture_offline(path, &version, None, None, VERSION_LIMIT).await?;
    let client_major = super::upgrade::major_of(&printed.stdout);
    if sends_what_is_asked(environment.needs_a_refusal, client_major) {
        return Err(Error::ConfigInvalid {
            setting: "sslmode".to_owned(),
            value: call.settings().connection.sslmode.value.to_string(),
            detail: format!(
                "the server offers no TLS, and {} is older than PostgreSQL 16, so it would send the password in clear text when the server asks for that; nothing ran. Turn TLS on at the server and set sslmode=require or verify-full, or name the programs of 16 or newer in `pg_bindir`",
                program_name(path)
            ),
        });
    }
    Ok(environment)
}

fn restrict_mode(path: &Path, mode: u32) -> Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).map_err(|error| {
            Error::ConfigUnwritable {
                path: path.to_path_buf(),
                source: error,
            }
        })?;
    }
    #[cfg(not(unix))]
    let _ = (path, mode);
    Ok(())
}

pub(crate) async fn output_dir(call: &Call) -> Result<PathBuf> {
    let identity = call.engine().server_identity().await;
    output_dir_for(Arc::clone(call.settings()), identity).await
}

pub(crate) async fn output_dir_for(
    settings: Arc<Settings>,
    identity: Option<String>,
) -> Result<PathBuf> {
    super::off_the_runtime(move || output_dir_of(&settings, identity.as_deref())).await?
}

pub(crate) fn output_dir_of(settings: &Settings, identity: Option<&str>) -> Result<PathBuf> {
    let Some(directory) = super::backup_place::own_folder(settings, identity) else {
        return Err(Error::ConfigInvalid {
            setting: "output_dir".to_owned(),
            value: String::new(),
            detail: "no directory is configured for dump and backup files".to_owned(),
        });
    };
    let path = &directory;
    if !path.is_absolute() {
        return Err(Error::ConfigInvalid {
            setting: "output_dir".to_owned(),
            value: path.display().to_string(),
            detail: "output_dir must be an absolute path".to_owned(),
        });
    }
    crate::config::profile::create_private_directory(path).map_err(|error| {
        Error::ConfigUnwritable {
            path: path.clone(),
            source: error,
        }
    })?;
    if let Some(mode) = others_write_mode(path)? {
        return Err(Error::ConfigInvalid {
            setting: "output_dir".to_owned(),
            value: path.display().to_string(),
            detail: format!(
                "other users can write into the directory (mode {mode:o}), and dumps go only into one that they cannot change; take that right away with `chmod go-w {}`, or choose another directory",
                shell_word(&path.display().to_string())
            ),
        });
    }
    leftover_files::sweep_partials(path);
    leftover_files::sweep_secrets(path);
    Ok(path.clone())
}

#[cfg(unix)]
pub(crate) fn others_write_mode(path: &Path) -> Result<Option<u32>> {
    use std::os::unix::fs::MetadataExt;
    let metadata = std::fs::metadata(path).map_err(|source| Error::ConfigUnreadable {
        path: path.to_path_buf(),
        source,
    })?;
    let mode = metadata.mode() & 0o777;
    Ok((mode & 0o022 != 0).then_some(mode))
}

#[cfg(not(unix))]
pub(crate) fn others_write_mode(_path: &Path) -> Result<Option<u32>> {
    Ok(None)
}

const RESERVED_WINDOWS_STEMS: &[&str] = &[
    "con", "prn", "aux", "nul", "com1", "com2", "com3", "com4", "com5", "com6", "com7", "com8",
    "com9", "lpt1", "lpt2", "lpt3", "lpt4", "lpt5", "lpt6", "lpt7", "lpt8", "lpt9",
];

pub(crate) fn output_name(argument: &str, value_text: &str) -> Result<String> {
    let name = value_text.trim();
    let stem = name
        .split('.')
        .next()
        .unwrap_or_default()
        .to_ascii_lowercase();
    let is_valid = !name.is_empty()
        && name.len() <= 128
        && !name.starts_with('.')
        && !name.ends_with('.')
        && !RESERVED_WINDOWS_STEMS.contains(&stem.as_str())
        && !name.ends_with(PARTIAL_SUFFIX)
        && name.chars().all(|character| {
            character.is_ascii_alphanumeric() || matches!(character, '.' | '_' | '-')
        });
    if !is_valid {
        return Err(Error::ArgumentInvalid {
            argument: argument.to_owned(),
            detail: "use a plain file name of letters, digits, dots, underscores, and hyphens that does not start or end with a dot and is not a reserved device name; it lands inside output_dir".to_owned(),
        });
    }
    Ok(name.to_owned())
}

pub(crate) const PARTIAL_SUFFIX: &str = ".ownpg-partial";

fn refuse_existing(path: &Path) -> Result<()> {
    if std::fs::symlink_metadata(path).is_ok() {
        return Err(Error::ArgumentInvalid {
            argument: "file".to_owned(),
            detail: format!(
                "{} already exists inside output_dir; choose another name, nothing is overwritten",
                path.display()
            ),
        });
    }
    Ok(())
}

pub(crate) fn planned_output(directory: &Path, name: &str) -> Result<PathBuf> {
    let path = directory.join(name);
    refuse_existing(&path)?;
    Ok(path)
}

fn staging_path(directory: &Path, name: &str) -> PathBuf {
    directory.join(format!("{name}{PARTIAL_SUFFIX}"))
}

fn clear_abandoned_staging(staging: &Path, name: &str) -> Result<()> {
    if std::fs::symlink_metadata(staging).is_err() {
        return Ok(());
    }
    if leftover_files::is_abandoned(staging) {
        leftover_files::remove(staging);
        return Ok(());
    }
    Err(Error::ArgumentInvalid {
        argument: "file".to_owned(),
        detail: format!(
            "another run writes `{name}` right now; choose another name, or wait until it ends"
        ),
    })
}

#[derive(Debug)]
pub(crate) struct Prepared {
    pub(crate) path: PathBuf,
    pub(crate) staging: PathBuf,
    pub(crate) in_use: leftover_files::InUse,
}

pub(crate) fn prepared_file(directory: &Path, name: &str) -> Result<Prepared> {
    let path = directory.join(name);
    refuse_existing(&path)?;
    let staging = staging_path(directory, name);
    clear_abandoned_staging(&staging, name)?;
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    options
        .open(&staging)
        .map_err(|error| Error::ConfigUnwritable {
            path: staging.clone(),
            source: error,
        })?;
    restrict_mode(&staging, 0o600)?;
    Ok(Prepared {
        in_use: leftover_files::mark_in_use(&staging),
        path,
        staging,
    })
}

pub(crate) fn prepared_directory(directory: &Path, name: &str) -> Result<Prepared> {
    let path = directory.join(name);
    refuse_existing(&path)?;
    let staging = staging_path(directory, name);
    clear_abandoned_staging(&staging, name)?;
    std::fs::create_dir(&staging).map_err(|error| Error::ConfigUnwritable {
        path: staging.clone(),
        source: error,
    })?;
    restrict_mode(&staging, 0o700)?;
    Ok(Prepared {
        in_use: leftover_files::mark_in_use(&staging),
        path,
        staging,
    })
}

fn split_prepared(
    prepared: Option<Prepared>,
    directory: &Path,
    name: &str,
) -> (PathBuf, Option<PathBuf>, Option<leftover_files::InUse>) {
    match prepared {
        Some(prepared) => (prepared.path, Some(prepared.staging), Some(prepared.in_use)),
        None => (directory.join(name), None, None),
    }
}

pub(crate) fn existing_input(directory: &Path, argument: &str, name: &str) -> Result<PathBuf> {
    let path = directory.join(name);
    let metadata = std::fs::symlink_metadata(&path).map_err(|_| Error::ArgumentInvalid {
        argument: argument.to_owned(),
        detail: format!("{} does not exist inside output_dir", path.display()),
    })?;
    if metadata.file_type().is_symlink() {
        return Err(Error::ArgumentInvalid {
            argument: argument.to_owned(),
            detail: format!(
                "{} is a symbolic link; restore reads only files that live inside output_dir",
                path.display()
            ),
        });
    }
    Ok(path)
}

struct StagingGuard {
    path: Option<PathBuf>,
    is_directory: bool,
}

impl Drop for StagingGuard {
    fn drop(&mut self) {
        if let Some(path) = &self.path {
            discard_staging(path, self.is_directory);
        }
    }
}

fn discard_staging(staging: &Path, is_directory: bool) {
    let outcome = if is_directory {
        std::fs::remove_dir_all(staging)
    } else {
        std::fs::remove_file(staging)
    };
    if let Err(error) = outcome
        && error.kind() != std::io::ErrorKind::NotFound
    {
        tracing::warn!(%error, path = %staging.display(), "the partial output could not be removed");
    }
}

pub(super) fn absolute_directory(argument: &str, directory_text: &str) -> Result<PathBuf> {
    let path = PathBuf::from(directory_text.trim());
    if !path.is_absolute() || !path.is_dir() {
        return Err(Error::ArgumentInvalid {
            argument: argument.to_owned(),
            detail: "an absolute path to an existing directory on this host is required".to_owned(),
        });
    }
    Ok(path)
}

pub(super) fn private_bindir(argument: &str, path: PathBuf) -> Result<PathBuf> {
    if let Some(mode) = others_write_mode(&path)? {
        return Err(Error::ArgumentInvalid {
            argument: argument.to_owned(),
            detail: format!(
                "other users can write into the program directory (mode {mode:o}); an executable search path must be one only you or the package manager can change"
            ),
        });
    }
    Ok(path)
}

fn compress_spec(compression: &str) -> Result<Option<String>> {
    let spec = compression.trim();
    if spec.is_empty() {
        return Ok(None);
    }
    let (method, level) = spec.split_once(':').unwrap_or((spec, ""));
    let is_method_allowed = method.is_empty()
        || method.chars().all(|character| character.is_ascii_digit())
        || matches!(method, "gzip" | "lz4" | "zstd" | "none");
    let is_level_allowed = level.is_empty()
        || level.chars().all(|character| character.is_ascii_digit())
        || level.split(',').all(|part| {
            part.chars()
                .all(|character| character.is_ascii_alphanumeric() || character == '=')
        });
    if !is_method_allowed || !is_level_allowed {
        return Err(Error::ArgumentInvalid {
            argument: "compress".to_owned(),
            detail: "use a level such as 6, or a method such as gzip, lz4, zstd, or none with an optional :level".to_owned(),
        });
    }
    Ok(Some(spec.to_owned()))
}

fn refuse_a_packed_plain_dump(format: DumpFormat, compress: &str) -> Result<()> {
    if format != DumpFormat::Plain || matches!(compress, "0" | "none") {
        return Ok(());
    }
    Err(Error::ArgumentInvalid {
        argument: "compress".to_owned(),
        detail: "pg_restore cannot read a plain SQL dump that is compressed; use format custom, which is compressed by itself, or leave compress out".to_owned(),
    })
}

fn plain_text(argument: &str, text: &str, max: usize) -> Result<Option<String>> {
    let text = text.trim();
    if text.is_empty() {
        return Ok(None);
    }
    if text.len() > max
        || text
            .chars()
            .any(|character| character.is_control() || matches!(character, '\'' | '"' | '\\'))
    {
        return Err(Error::ArgumentInvalid {
            argument: argument.to_owned(),
            detail: format!("use at most {max} printable characters without quotes"),
        });
    }
    Ok(Some(text.to_owned()))
}

fn table_patterns(call: &Call, argument: &str, names: &[String]) -> Result<Vec<String>> {
    names
        .iter()
        .map(|name| scoped_name(call, argument, name).map(|qualified| qualified.sql()))
        .collect()
}

fn command_line(program: &Path, arguments: &[String]) -> String {
    let mut parts = vec![program.display().to_string()];
    parts.extend(arguments.iter().cloned());
    parts.join(" ")
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, JsonSchema)]
pub struct HostRun {
    pub program: String,
    pub path: String,
    pub arguments: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub output_path: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub output_bytes: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub output_sha256: Option<String>,
    pub dry_run: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub exit_code: Option<i32>,
    pub duration_ms: u64,
    pub stdout_tail: Vec<String>,
    pub stderr_tail: Vec<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub notes: Vec<String>,
    pub notice: &'static str,
}

impl HostRun {
    fn render(&self) -> String {
        let mut text = format!("{}\n{}", UNTRUSTED_NOTICE, self.path);
        for argument in &self.arguments {
            text.push(' ');
            text.push_str(argument);
        }
        text.push('\n');
        for note in &self.notes {
            text.push_str(&format!("note: {note}\n"));
        }
        if self.dry_run {
            text.push_str("dry run: the program did not run\n");
            return text;
        }
        text.push_str(&format!(
            "exit {} after {} ms\n",
            self.exit_code
                .map_or("signal".to_owned(), |code| code.to_string()),
            self.duration_ms
        ));
        if let Some(output_path) = &self.output_path {
            text.push_str(&format!(
                "output: {output_path} ({} bytes{})\n",
                self.output_bytes.unwrap_or(0),
                self.output_sha256
                    .as_ref()
                    .map_or(String::new(), |digest| format!(", sha256 {digest}"))
            ));
        }
        append_indented_lines(&mut text, &self.stderr_tail);
        text
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DatabaseEffect {
    None,
    NewDatabase,
    OneTransaction,
    ManyTransactions,
}

impl DatabaseEffect {
    fn is_settled(
        self,
        status: Option<&std::process::ExitStatus>,
        has_lost_the_server: bool,
    ) -> bool {
        match self {
            Self::None | Self::NewDatabase => true,
            Self::OneTransaction => {
                status.is_some_and(|status| status.code().is_some()) && !has_lost_the_server
            }
            Self::ManyTransactions => status.is_some_and(std::process::ExitStatus::success),
        }
    }
}

fn reports_lost_connection(line: &str) -> bool {
    [
        "server closed the connection unexpectedly",
        "connection to server was lost",
        "could not receive data from server",
        "could not send data to server",
        "SSL connection has been closed unexpectedly",
        "SSL SYSCALL error",
        "terminating connection",
        "no connection to the server",
    ]
    .iter()
    .any(|sign| line.contains(sign))
}

struct Job {
    notes: Vec<String>,
    tool: &'static str,
    program: &'static str,
    arguments: Vec<String>,
    output: Option<PathBuf>,
    staging: Option<PathBuf>,
    is_output_directory: bool,
    cwd: Option<PathBuf>,
    bindir: Option<PathBuf>,
    dry_run: bool,
    confirm: bool,
    destructive_reason: Option<String>,
    timeout_seconds: u64,
    effect: DatabaseEffect,
}

pub(crate) fn synthetic_classification(
    kind: &str,
    command: &str,
    destructive_reason: Option<String>,
) -> Classification {
    Classification {
        class: StatementClass::Maintenance,
        kind: kind.to_owned(),
        destructive_reason,
        refusals: Vec::new(),
        relations: Vec::new(),
        functions: Vec::new(),
        fingerprint: sha256_hex(command.as_bytes()).chars().take(16).collect(),
        sql_sha256: sha256_hex(command.as_bytes()),
        normalized: command.to_owned(),
        runs_outside_transaction: true,
        explain_analyze: false,
        returning: false,
        returns_rows: false,
        cascade_targets: Vec::new(),
        routine_bodies: Vec::new(),
        local_setting: None,
        has_dotted_name: false,
    }
}

fn tail(lines: &VecDeque<String>) -> Vec<String> {
    lines.iter().cloned().collect()
}

fn push_tail(lines: &mut VecDeque<String>, line: String) {
    if lines.len() == TAIL_LINES {
        lines.pop_front();
    }
    lines.push_back(line);
}

fn audit_facts(tool: &str, classification: &Classification, command: &str) -> AuditFacts {
    AuditFacts {
        operation: Some(tool.to_owned()),
        statement_class: Some("host".to_owned()),
        statement_hash: Some(classification.fingerprint.clone()),
        statement: Some(crate::shape::cut_graphemes(
            command,
            crate::audit::SHORT_STATEMENT_CAP,
        )),
        ..AuditFacts::default()
    }
}

fn dry_run_outcome(
    job: Job,
    path: &Path,
    output_text: Option<String>,
    facts: AuditFacts,
) -> Outcome {
    let run = HostRun {
        program: job.program.to_owned(),
        path: path.display().to_string(),
        arguments: job.arguments,
        output_path: output_text,
        output_bytes: None,
        output_sha256: None,
        dry_run: true,
        exit_code: None,
        duration_ms: 0,
        stdout_tail: Vec::new(),
        stderr_tail: Vec::new(),
        notes: job.notes,
        notice: UNTRUSTED_NOTICE,
    };
    let text = run.render();
    Ok(ToolOutput::structured(&run, text)?.with_facts(facts).into())
}

fn configured_command(path: &Path, job: &Job, env: &ConnectionEnv) -> tokio::process::Command {
    let mut command = base_command(path);
    command.args(&job.arguments);
    command.envs(
        env.vars
            .iter()
            .map(|(key, variable_value)| (key, variable_value)),
    );
    if let Some(cwd) = &job.cwd {
        command.current_dir(cwd);
    }
    command.stdout(Stdio::piped());
    command.stderr(Stdio::piped());
    command
}

struct Supervised {
    status: Result<std::process::ExitStatus>,
    stdout_tail: VecDeque<String>,
    stderr_tail: VecDeque<String>,
    has_lost_the_server: bool,
}

const WITHHELD_LINE: &str = "(withheld: masking rules are set, and a line of pg_restore can hold row values; the operator reads it by running the command that `dry_run: true` shows)";

fn known_cause(line: &str) -> Option<&'static str> {
    let is_error = ["ERROR:", "FATAL:", "error:"]
        .iter()
        .any(|sign| line.contains(sign));
    if !is_error {
        return None;
    }
    let is_missing = line.contains("does not exist");
    Some(match line {
        line if line.contains("server version: ") || line.contains("unsupported version (") => {
            "incompatible server version: the program is older than the server or the file"
        }
        line if line.contains("No space left on device") => "No space left on device",
        line if line.contains("permission denied") || line.contains("must be owner of") => {
            "the role lacks a right on an object of the file"
        }
        line if line.contains("already exists") => "an object of the file already exists here",
        line if is_missing && line.contains("role \"") => "a role \"...\" does not exist here",
        line if is_missing && line.contains("schema \"") => "a schema \"...\" does not exist here",
        _ if is_missing => "a name that the file uses does not exist here",
        _ => return None,
    })
}

fn shown_line(raw_line: &[u8], is_withheld: bool) -> String {
    let line = String::from_utf8_lossy(raw_line);
    if !is_withheld {
        return line.trim_end_matches('\r').to_owned();
    }
    known_cause(&line).map_or_else(
        || WITHHELD_LINE.to_owned(),
        |cause| format!("ERROR: {cause} {WITHHELD_LINE}"),
    )
}

async fn supervise_child(
    child: &mut tokio::process::Child,
    program: &str,
    call: &Call,
    timeout_seconds: u64,
    is_output_withheld: bool,
) -> Supervised {
    let stdout = child.stdout.take();
    let stderr = child.stderr.take();
    let mut stdout_lines = VecDeque::with_capacity(TAIL_LINES);
    let mut stderr_lines = VecDeque::with_capacity(TAIL_LINES);
    let progress = call.progress.clone();
    let mut sent = 0usize;
    let mut has_lost_the_server = false;
    let mut out_reader = stdout.map(|pipe| BufReader::new(pipe).split(b'\n'));
    let mut stderr_reader = stderr.map(|pipe| BufReader::new(pipe).split(b'\n'));
    let deadline = tokio::time::sleep(Duration::from_secs(timeout_seconds.clamp(1, 86_400)));
    tokio::pin!(deadline);
    let status = loop {
        tokio::select! {
            line = async {
                match out_reader.as_mut() {
                    Some(reader) => reader.next_segment().await,
                    None => std::future::pending().await,
                }
            } => match line {
                Ok(Some(line)) => push_tail(&mut stdout_lines, shown_line(&line, is_output_withheld)),
                _ => out_reader = None,
            },
            line = async {
                match stderr_reader.as_mut() {
                    Some(reader) => reader.next_segment().await,
                    None => std::future::pending().await,
                }
            } => match line {
                Ok(Some(line)) => {
                    has_lost_the_server |=
                        reports_lost_connection(&String::from_utf8_lossy(&line));
                    let line = shown_line(&line, is_output_withheld);
                    if let Some(progress) = &progress
                        && sent < PROGRESS_LINES
                    {
                        sent += 1;
                        progress.report(sent as f64, None, line.clone()).await;
                    }
                    push_tail(&mut stderr_lines, line);
                }
                _ => stderr_reader = None,
            },
            status = child.wait(), if out_reader.is_none() && stderr_reader.is_none() => {
                break status.map_err(|error| Error::SubprocessFailed {
                    program: program.to_owned(),
                    status: format!("could not be waited for: {error}"),
                });
            }
            () = call.cancel.cancelled() => {
                tied_programs::stop(child, Reach::Program).await;
                break Err(Error::SubprocessFailed {
                    program: program.to_owned(),
                    status: "a stop, because the client cancelled the request".to_owned(),
                });
            }
            () = &mut deadline => {
                tied_programs::stop(child, Reach::Program).await;
                break Err(Error::SubprocessFailed {
                    program: program.to_owned(),
                    status: format!("no code: {PROGRAM_TIMED_OUT}, {timeout_seconds} seconds"),
                });
            }
        }
    };
    Supervised {
        status,
        stdout_tail: stdout_lines,
        stderr_tail: stderr_lines,
        has_lost_the_server,
    }
}

async fn discard_later(staging: &Path, is_directory: bool) {
    let staging = staging.to_path_buf();
    let _ = super::off_the_runtime(move || discard_staging(&staging, is_directory)).await;
}

async fn settle_staging(job: &Job, has_succeeded: bool) -> Result<()> {
    let Some(staging) = &job.staging else {
        return Ok(());
    };
    if has_succeeded {
        if let (Some(output), Err(error)) = (
            &job.output,
            std::fs::rename(staging, job.output.as_deref().unwrap_or(staging)),
        ) {
            discard_later(staging, job.is_output_directory).await;
            return Err(Error::ConfigUnwritable {
                path: output.clone(),
                source: error,
            });
        }
    } else {
        discard_later(staging, job.is_output_directory).await;
    }
    Ok(())
}

pub(crate) fn error_line<'a>(lines: impl DoubleEndedIterator<Item = &'a str> + Clone) -> &'a str {
    let mut newest_first = lines.rev().map(str::trim).filter(|line| !line.is_empty());
    let last = newest_first.clone().next().unwrap_or_default();
    newest_first
        .find(|line| line.contains("ERROR:") || line.contains("FATAL:"))
        .unwrap_or(last)
}

pub(crate) fn tail_error(program: &str, captured: &Captured) -> Error {
    let last = error_line(captured.stderr.lines());
    let status = match captured.exit_code {
        Some(code) => format!("code {code}"),
        None if captured.timed_out => format!("no code: {PROGRAM_TIMED_OUT}"),
        None => "a signal".to_owned(),
    };
    Error::SubprocessFailed {
        program: program.to_owned(),
        status: if last.is_empty() {
            status
        } else {
            format!("{status}: {}", crate::shape::sanitize(last))
        },
    }
}

fn subprocess_failure(
    program: &str,
    status: &std::process::ExitStatus,
    stdout_lines: &VecDeque<String>,
    stderr_lines: &VecDeque<String>,
) -> Error {
    let mut last = error_line(stderr_lines.iter().map(String::as_str)).to_owned();
    if last.is_empty() {
        last = last_lines(stdout_lines);
    }
    Error::SubprocessFailed {
        program: program.to_owned(),
        status: format!(
            "{}{}",
            status
                .code()
                .map_or("a signal".to_owned(), |code| format!("code {code}")),
            if last.is_empty() {
                String::new()
            } else {
                format!(": {last}")
            }
        ),
    }
}

fn last_lines(lines: &VecDeque<String>) -> String {
    let words: Vec<&str> = lines
        .iter()
        .map(|line| line.trim())
        .filter(|line| !line.is_empty())
        .collect();
    let start = words.len().saturating_sub(FAILURE_LINES);
    words
        .into_iter()
        .skip(start)
        .collect::<Vec<_>>()
        .join(" / ")
}

fn unknown_outcome(failure: &Error) -> Error {
    Error::CommitOutcomeUnknown {
        operation: match failure {
            Error::SubprocessFailed { program, status } => format!("{program} ({status})"),
            other => other.to_string(),
        },
    }
}

async fn output_measurements(job: &Job) -> (Option<u64>, Option<String>) {
    let output_bytes = match &job.output {
        Some(path) => size_of(path).await,
        None => None,
    };
    let output_sha256 = match job.output.clone().filter(|_| !job.is_output_directory) {
        Some(file) => tokio::task::spawn_blocking(move || file_sha256(&file))
            .await
            .ok()
            .flatten(),
        None => None,
    };
    (output_bytes, output_sha256)
}

pub(super) fn program_in(
    settings: &Settings,
    bindir: Option<&Path>,
    name: &str,
) -> Result<PathBuf> {
    match bindir {
        Some(folder) => Some(folder.join(format!("{name}{}", std::env::consts::EXE_SUFFIX)))
            .filter(|path| path.is_file()),
        None => find_program(settings, name),
    }
    .ok_or_else(|| Error::HostBinaryMissing {
        name: name.to_owned(),
    })
}

async fn run_program(call: &Call, job: Job) -> Outcome {
    let _staging = StagingGuard {
        path: job.staging.clone(),
        is_directory: job.is_output_directory,
    };
    let path = program_in(call.settings(), job.bindir.as_deref(), job.program)?;
    let command = command_line(&path, &job.arguments);
    let classification =
        synthetic_classification(job.tool, &command, job.destructive_reason.clone());
    let mut facts = audit_facts(job.tool, &classification, &command);
    let output_text = job.output.as_ref().map(|path| path.display().to_string());
    if job.dry_run {
        facts.decision = Some(Decision::DryRun);
        return dry_run_outcome(job, &path, output_text, facts);
    }
    let decision =
        match call
            .context
            .gate
            .check(call, job.tool, &classification, job.confirm, true)?
        {
            Verdict::Proceed(decision) => decision,
            Verdict::Ask(result) => return Ok(super::Reply::InputRequired(*result)),
        };
    facts.decision = Some(decision);
    let is_output_withheld =
        job.effect != DatabaseEffect::None && super::masking::may_hide_something(call);
    let env = environment_of(call, &path, SignIn::At(&[]))
        .await
        .map_err(|error| ToolFailure::from(error).with_facts(facts.clone()))?;
    let command = configured_command(&path, &job, &env);
    let started = Instant::now();
    let mut child = tied_programs::start(job.program, command)
        .await
        .map_err(|error| {
            ToolFailure::from(Error::SubprocessFailed {
                program: job.program.to_owned(),
                status: format!("could not start: {error}"),
            })
            .with_facts(facts.clone())
        })?;
    let noted = noted_program(&call.context.notices, job.program, &child);
    let supervised = supervise_child(
        &mut child,
        job.program,
        call,
        job.timeout_seconds,
        is_output_withheld,
    )
    .await;
    drop(noted);
    drop(env);
    let duration_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
    let has_succeeded = supervised
        .status
        .as_ref()
        .is_ok_and(std::process::ExitStatus::success);
    if let Err(error) = settle_staging(&job, has_succeeded).await {
        return Err(ToolFailure::from(error).with_facts(facts));
    }
    let is_settled = job.effect.is_settled(
        supervised.status.as_ref().ok(),
        supervised.has_lost_the_server,
    );
    let status = match supervised.status {
        Ok(status) if status.success() => Ok(status),
        Ok(status) => Err(subprocess_failure(
            job.program,
            &status,
            &supervised.stdout_tail,
            &supervised.stderr_tail,
        )),
        Err(error) => Err(error),
    }
    .map_err(|failure| {
        ToolFailure::from(if is_settled {
            failure
        } else {
            unknown_outcome(&failure)
        })
        .with_facts(facts.clone())
    })?;
    let (output_bytes, output_sha256) = output_measurements(&job).await;
    let run = HostRun {
        program: job.program.to_owned(),
        path: path.display().to_string(),
        arguments: job.arguments,
        output_path: output_text,
        output_bytes,
        output_sha256,
        dry_run: false,
        exit_code: status.code(),
        duration_ms,
        stdout_tail: tail(&supervised.stdout_tail),
        stderr_tail: tail(&supervised.stderr_tail),
        notes: job.notes,
        notice: UNTRUSTED_NOTICE,
    };
    let text = run.render();
    Ok(ToolOutput::structured(&run, text)?.with_facts(facts).into())
}

fn file_sha256(path: &Path) -> Option<String> {
    use sha2::Digest as _;
    use std::io::Read as _;
    let mut file = std::fs::File::open(path).ok()?;
    let mut hasher = sha2::Sha256::new();
    let mut buffer = vec![0u8; 64 * 1024];
    loop {
        let read = file.read(&mut buffer).ok()?;
        if read == 0 {
            break;
        }
        hasher.update(buffer.get(..read)?);
    }
    Some(
        hasher
            .finalize()
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect(),
    )
}

async fn size_of(path: &Path) -> Option<u64> {
    let metadata = std::fs::metadata(path).ok()?;
    if !metadata.is_dir() {
        return Some(metadata.len());
    }
    let path = path.to_path_buf();
    super::off_the_runtime(move || directory_size(&path))
        .await
        .ok()
        .flatten()
}

fn directory_size(path: &Path) -> Option<u64> {
    let mut total_bytes = 0;
    let mut pending_directories = vec![path.to_path_buf()];
    while let Some(directory) = pending_directories.pop() {
        let directory_entries = std::fs::read_dir(&directory).ok()?;
        for directory_entry in directory_entries {
            let directory_entry = directory_entry.ok()?;
            let metadata = directory_entry.metadata().ok()?;
            if metadata.is_dir() {
                pending_directories.push(directory_entry.path());
            } else {
                total_bytes += metadata.len();
            }
        }
    }
    Some(total_bytes)
}

const fn default_true() -> bool {
    true
}

const fn default_program_timeout() -> u64 {
    3_600
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Deserialize, Serialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum DumpFormat {
    #[default]
    Unset,
    Plain,
    Custom,
    Directory,
    Tar,
}

impl DumpFormat {
    fn or_for_file(self, name: &str) -> Self {
        let is_sql = Path::new(name)
            .extension()
            .is_some_and(|extension| extension.eq_ignore_ascii_case("sql"));
        match self {
            Self::Unset if is_sql => Self::Plain,
            Self::Unset => Self::Custom,
            named => named,
        }
    }

    const fn format_value(self) -> &'static str {
        match self {
            Self::Plain => "plain",
            Self::Unset | Self::Custom => "custom",
            Self::Directory => "directory",
            Self::Tar => "tar",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct DumpArgs {
    #[schemars(
        description = "File (or directory for the directory format) name inside output_dir."
    )]
    pub file: String,
    #[serde(default)]
    #[schemars(
        description = "Leave it out for custom, which pg_restore reads whole or in parts, or for plain SQL when the file name ends in .sql."
    )]
    pub format: DumpFormat,
    #[serde(default)]
    #[schemars(
        description = "Tables in the schema of the call to include; empty takes every table."
    )]
    pub tables: Vec<String>,
    #[serde(default)]
    #[schemars(description = "Tables in the schema of the call to leave out.")]
    pub exclude_tables: Vec<String>,
    #[serde(default)]
    pub data_only: bool,
    #[serde(default)]
    pub schema_only: bool,
    #[serde(default)]
    pub no_owner: bool,
    #[serde(default)]
    pub no_privileges: bool,
    #[serde(default)]
    #[schemars(
        description = "Compression as a level (6) or method:level (zstd:3); empty keeps the default."
    )]
    pub compress: String,
    #[serde(default)]
    #[schemars(description = "Parallel jobs for the directory format as text; empty keeps one.")]
    pub jobs: String,
    #[serde(default = "default_program_timeout")]
    #[schemars(description = "Seconds before the program is killed (default 3600).")]
    pub timeout_seconds: u64,
    #[serde(default)]
    pub dry_run: bool,
}

const CLUSTER_DUMP: &str = "dump of the roles and tablespaces";

async fn file_report(call: &Call, outcome: &Outcome, what: &str, name: &str) -> AddedReport {
    let written = match outcome {
        Ok(super::Reply::Output(output)) => output
            .structured
            .get("output_path")
            .and_then(serde_json::Value::as_str)
            .map(PathBuf::from),
        _ => None,
    };
    let path = written.unwrap_or_default();
    let bytes = size_of(&path).await.unwrap_or_default();
    let is_base = what == "base backup";
    let next = if is_base {
        next_call(
            call,
            tool_specs::PG_RECOVERY.name,
            json!({"operation": "prepare", "backup": name, "data_directory": "/absolute/path/of/a/new/folder", "dry_run": true}),
            "bring this backup back to a point in time, in a folder of its own",
        )
    } else if what == "plain dump" {
        next_call(
            call,
            tool_specs::PG_RESTORE.name,
            json!({"file": name, "new_database": "NEW_DATABASE", "dry_run": true}),
            "bring it back into a new database of its own",
        )
    } else if what == CLUSTER_DUMP {
        None
    } else {
        next_call(
            call,
            tool_specs::PG_BACKUP_CHECK.name,
            json!({"file": name}),
            "prove that the archive can be read",
        )
    };
    let added_report = AddedReport::new(
        format!("wrote a {what} to {}", path.display()),
        change::known_check(
            bytes > 0,
            format!("the file is there and holds {bytes} bytes"),
        ),
        change::no_undo(format!(
            "it changed nothing in the database; delete {} when it is no longer needed",
            path.display()
        )),
    )
    .next(next);
    if what == CLUSTER_DUMP {
        added_report.note(way_back_of_a_cluster_dump(&path))
    } else {
        added_report
    }
}

fn way_back_of_a_cluster_dump(path: &Path) -> String {
    format!(
        "the file is SQL for a whole server and holds no database: a superuser loads it on the new server with `psql -f {} postgres`, where an error that a role already exists is normal; load it before the dumps of the databases, whose objects belong to these roles",
        shell_word(&path.display().to_string())
    )
}

const LISTED_SCHEMAS: usize = 10;

const SCHEMAS_WITH_TABLES_SQL: &str = "SELECT n.nspname::text \
     FROM pg_catalog.pg_class c JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace \
     WHERE c.relkind IN ('r', 'p', 'm') AND n.nspname <> 'information_schema' AND n.nspname !~ '^pg_' \
       AND NOT EXISTS (SELECT 1 FROM pg_catalog.pg_depend d \
                       WHERE d.classid = 'pg_catalog.pg_class'::pg_catalog.regclass AND d.objid = c.oid AND d.deptype = 'e') \
     GROUP BY 1 ORDER BY 1";

fn left_out_note(schema: &str, filled_schemas: &[String]) -> Option<String> {
    let others: Vec<String> = filled_schemas
        .iter()
        .filter(|name| *name != schema)
        .map(|name| format!("`{name}`"))
        .collect();
    if others.is_empty() {
        return None;
    }
    let listed = others
        .iter()
        .take(LISTED_SCHEMAS)
        .cloned()
        .collect::<Vec<String>>()
        .join(", ");
    let more = match others.len().saturating_sub(LISTED_SCHEMAS) {
        0 => String::new(),
        count => format!(" and {count} more"),
    };
    let own = if filled_schemas.iter().any(|name| name == schema) {
        ""
    } else {
        ", which has no table"
    };
    Some(format!(
        "the file holds only the schema `{schema}`{own}; the tables of {listed}{more} are not in it: leave `schema` out to take the whole database"
    ))
}

pub(super) async fn schemas_with_tables(call: &Call) -> Vec<String> {
    match call
        .engine()
        .catalog_rows(SCHEMAS_WITH_TABLES_SQL, &[])
        .await
    {
        Ok(rows) => rows
            .iter()
            .filter_map(|row| super::catalog::read_column::<String>(row, 0).ok())
            .collect(),
        Err(error) => {
            tracing::debug!(%error, "the schemas with tables could not be read");
            Vec::new()
        }
    }
}

pub(super) async fn note_of_the_scope(call: &Call, scope: &Scope) -> Option<String> {
    let schema = scope.schema.as_deref()?;
    if call.settings().reach().is_limit {
        return Some(format!(
            "the operator limited this server to the schema `{schema}`, so the file holds only that one"
        ));
    }
    left_out_note(schema, &schemas_with_tables(call).await)
}

pub(super) async fn table_count_of(call: &Call, path: &Path, is_plain: bool) -> Option<u64> {
    if is_plain {
        let path = path.to_path_buf();
        return super::off_the_runtime(move || backup_contents::tables_of_a_plain_dump(&path))
            .await
            .ok()
            .flatten();
    }
    match archive_listing(call, path).await {
        Ok(listing) => Some(listed_tables(&listing).len() as u64),
        Err(error) => {
            tracing::debug!(%error, "the tables of a dump could not be counted");
            None
        }
    }
}

pub(crate) fn refuse_beyond_the_limit(settings: &Settings) -> Result<()> {
    let reach = settings.reach();
    if !reach.is_limit {
        return Ok(());
    }
    Err(Error::StatementRefused {
        file: None,
        rule: format!(
            "the operator limited this server to the schema `{}`, and this call reads the whole database",
            reach.schema
        ),
        mode: settings.mode.value.to_string(),
    })
}

pub fn dump(call: Call, args: DumpArgs) -> BoxFuture<'static, Outcome> {
    Box::pin(async move {
        let mut notes = super::masking::file_notes(&call);
        let named = (!args.tables.is_empty()).then(|| call.settings().schema.value.clone());
        let directory = output_dir(&call).await?;
        let mut scope = Scope::of_call(&call, named.as_deref());
        if args.tables.is_empty() {
            notes.extend(note_of_the_scope(&call, &scope).await);
        }
        if args.data_only && args.schema_only {
            return Err(Error::ArgumentInvalid {
                argument: "data_only".to_owned(),
                detail: "data_only and schema_only cannot both be set".to_owned(),
            }
            .into());
        }
        let name = output_name("file", &args.file)?;
        let format = args.format.or_for_file(&name);
        let mut arguments = vec![
            connect_to(&scope.database),
            format!("--format={}", format.format_value()),
            "--no-password".to_owned(),
        ];
        if let Some(schema) = &scope.schema {
            arguments.insert(1, format!("--schema={}", quote_identifier(schema)));
        }
        for table in table_patterns(&call, "tables", &args.tables)? {
            arguments.push(format!("--table={table}"));
        }
        for table in table_patterns(&call, "exclude_tables", &args.exclude_tables)? {
            arguments.push(format!("--exclude-table={table}"));
        }
        if args.data_only {
            arguments.push("--data-only".to_owned());
        }
        if args.schema_only {
            arguments.push("--schema-only".to_owned());
        }
        if args.no_owner {
            arguments.push("--no-owner".to_owned());
        }
        if args.no_privileges {
            arguments.push("--no-privileges".to_owned());
        }
        if let Some(compress) = compress_spec(&args.compress)? {
            refuse_a_packed_plain_dump(format, &compress)?;
            arguments.push(format!("--compress={compress}"));
        }
        if let Some(jobs) = parse_integer("jobs", &args.jobs)? {
            if format != DumpFormat::Directory {
                return Err(Error::ArgumentInvalid {
                    argument: "jobs".to_owned(),
                    detail: "parallel jobs need the directory format".to_owned(),
                }
                .into());
            }
            arguments.push(format!("--jobs={}", jobs.clamp(1, 64)));
        }
        if call.progress.is_some() {
            arguments.push("--verbose".to_owned());
        }
        let prepared = if args.dry_run {
            None
        } else if format == DumpFormat::Directory {
            Some(prepared_directory(&directory, &name)?)
        } else {
            Some(prepared_file(&directory, &name)?)
        };
        let (output, staging, in_use) = split_prepared(prepared, &directory, &name);
        arguments.push(format!(
            "--file={}",
            staging.as_deref().unwrap_or(&output).display()
        ));
        let written = output.clone();
        let outcome = run_program(
            &call,
            Job {
                notes,
                tool: "pg_dump",
                program: "pg_dump",
                arguments,
                output: Some(output),
                staging,
                is_output_directory: format == DumpFormat::Directory,
                cwd: None,
                bindir: None,
                dry_run: args.dry_run,
                confirm: true,
                destructive_reason: None,
                timeout_seconds: args.timeout_seconds,
                effect: DatabaseEffect::None,
            },
        )
        .await;
        drop(in_use);
        let mut unnoted = None;
        if outcome.is_ok() && !args.dry_run {
            let table_count = table_count_of(&call, &written, format == DumpFormat::Plain).await;
            scope.forget_a_server_that_changed(&call).await;
            let contents = Contents {
                has_missed_tables: table_count == Some(0)
                    && super::backup_lifecycle::tables_there(&call, None).await > Some(0),
                table_count,
                is_part: !args.tables.is_empty()
                    || !args.exclude_tables.is_empty()
                    || args.data_only
                    || args.schema_only,
                scope,
            };
            if let Err(error) = backup_contents::write(&written, &contents) {
                tracing::warn!(%error, "what a dump holds could not be noted");
                unnoted = Some(format!(
                    "the dump is written, and what it holds could not be noted beside it ({}: {error}), so the backup policy may not count it; free space in that folder or make it writable, then write the dump again under another name",
                    directory.display()
                ));
            }
        }
        let what = if format == DumpFormat::Plain {
            "plain dump"
        } else {
            "dump"
        };
        let mut added_report = file_report(&call, &outcome, what, &name).await;
        added_report.notes.extend(unnoted);
        change::add_report(&call, outcome, "", added_report).await
    })
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct DumpallArgs {
    #[schemars(description = "File name inside output_dir.")]
    pub file: String,
    #[serde(default = "default_true")]
    #[schemars(
        description = "Leave password hashes out of the role definitions (default true). A stored hash works as a login credential for MD5 roles and is needed for nothing but a full cluster copy; false writes the hashes into an owner-only file, and needs a role allowed to read them."
    )]
    pub no_role_passwords: bool,
    #[serde(default = "default_program_timeout")]
    #[schemars(description = "Seconds before the program is killed (default 3600).")]
    pub timeout_seconds: u64,
    #[serde(default)]
    pub dry_run: bool,
}

pub fn dumpall_globals(call: Call, args: DumpallArgs) -> BoxFuture<'static, Outcome> {
    Box::pin(async move {
        let notes = super::masking::file_notes(&call);
        let directory = output_dir(&call).await?;
        let name = output_name("file", &args.file)?;
        let settings = call.settings();
        let mut arguments = vec![
            "--globals-only".to_owned(),
            format!(
                "--database=dbname={}",
                quoted_connection_value(&settings.database.value)
            ),
            "--no-password".to_owned(),
        ];
        if args.no_role_passwords {
            arguments.push("--no-role-passwords".to_owned());
        }
        if call.progress.is_some() {
            arguments.push("--verbose".to_owned());
        }
        let prepared = if args.dry_run {
            None
        } else {
            Some(prepared_file(&directory, &name)?)
        };
        let (output, staging, in_use) = split_prepared(prepared, &directory, &name);
        arguments.push(format!(
            "--file={}",
            staging.as_deref().unwrap_or(&output).display()
        ));
        let outcome = run_program(
            &call,
            Job {
                notes,
                tool: "pg_dumpall_globals",
                program: "pg_dumpall",
                arguments,
                output: Some(output),
                staging,
                is_output_directory: false,
                cwd: None,
                bindir: None,
                dry_run: args.dry_run,
                confirm: true,
                destructive_reason: None,
                timeout_seconds: args.timeout_seconds,
                effect: DatabaseEffect::None,
            },
        )
        .await;
        drop(in_use);
        let added_report = file_report(&call, &outcome, CLUSTER_DUMP, &name).await;
        change::add_report(&call, outcome, "", added_report).await
    })
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct RestoreArgs {
    #[schemars(description = "Archive file or directory name inside output_dir.")]
    pub file: String,
    #[serde(default)]
    #[schemars(
        description = "Tables to restore; empty restores everything in the schema of the call."
    )]
    pub tables: Vec<String>,
    #[serde(default)]
    #[schemars(
        description = "Make this database and restore into it: the whole archive, or only `schemas` or `tables`. Empty restores into the database of the call."
    )]
    pub new_database: String,
    #[serde(default)]
    #[schemars(description = "With new_database: only these schemas of the archive.")]
    pub schemas: Vec<String>,
    #[serde(default)]
    #[schemars(
        description = "The database whose backup folder holds the file; empty is the database of the call."
    )]
    pub from_database: String,
    #[serde(default)]
    pub data_only: bool,
    #[serde(default)]
    pub schema_only: bool,
    #[serde(default)]
    #[schemars(description = "Drop the objects before recreating them; destructive.")]
    pub clean: bool,
    #[serde(default)]
    #[schemars(
        description = "With clean, skip objects that do not exist yet instead of failing; defaults to on whenever clean is on."
    )]
    pub if_exists: Toggle,
    #[serde(default)]
    pub no_owner: bool,
    #[serde(default)]
    pub no_privileges: bool,
    #[serde(default)]
    #[schemars(
        description = "Restore inside one transaction, so a failure leaves the database untouched. Defaults to on when jobs and transaction_size are empty; parallel jobs cannot use it."
    )]
    pub single_transaction: Toggle,
    #[serde(default)]
    #[schemars(
        description = "Stop at the first error instead of continuing past it (default true). A single transaction always stops at the first error."
    )]
    pub exit_on_error: Toggle,
    #[serde(default)]
    #[schemars(description = "Parallel jobs as text; empty keeps one.")]
    pub jobs: String,
    #[serde(default)]
    #[schemars(
        description = "Commit every N objects as text (pg_restore 17 and later); lets a parallel or very large restore run in batches. Empty leaves it off."
    )]
    pub transaction_size: String,
    #[serde(default = "default_program_timeout")]
    #[schemars(description = "Seconds before the program is killed (default 3600).")]
    pub timeout_seconds: u64,
    #[serde(default)]
    pub dry_run: bool,
    #[serde(default)]
    pub confirm: bool,
}

fn refuse_approvals_restore(tables: &[String], mode: Mode) -> Result<()> {
    if !tables.iter().any(|table| table == APPROVALS_TABLE) {
        return Ok(());
    }
    Err(match super::approvals::refused_change(mode) {
        Error::StatementRefused { rule, mode, file } => Error::StatementRefused {
            rule: format!(
                "{rule}; pg_restore can bring back a used approval, so name the other tables of the archive in `tables`"
            ),
            mode,
            file,
        },
        other => other,
    })
}

fn listing_failure(captured: &Captured) -> Error {
    let program = "pg_restore --list";
    let status = if captured.timed_out {
        format!(
            "no code: reading what the archive holds took longer than {} seconds, so the disk of the backup is too slow",
            LISTING_TIMEOUT.as_secs()
        )
    } else if captured.exit_code == Some(0) {
        format!(
            "code 0: the archive holds more objects than OwnPG reads, whose list is over {} MB; run pg_restore by hand for it",
            LISTING_BYTE_CAP >> 20
        )
    } else {
        match tail_error(program, captured) {
            Error::SubprocessFailed { status, .. } => status,
            other => other.to_string(),
        }
    };
    Error::SubprocessFailed {
        program: program.to_owned(),
        status: format!("{status}; nothing was restored"),
    }
}

pub(super) async fn archive_listing(call: &Call, archive: &Path) -> Result<String> {
    if archive_kind(archive)? == ArchiveKind::Plain {
        return Err(Error::ArgumentInvalid {
            argument: "file".to_owned(),
            detail: "this is a plain SQL dump, which holds no list of its contents; pg_restore with `new_database` proves it, because it restores the whole file into a database of its own".to_owned(),
        });
    }
    let program =
        find_program(call.settings(), "pg_restore").ok_or_else(|| Error::HostBinaryMissing {
            name: "pg_restore".to_owned(),
        })?;
    let arguments = [
        "--list".to_owned(),
        "--".to_owned(),
        archive.display().to_string(),
    ];
    let captured = capture_list(call, &program, &arguments).await?;
    if captured.exit_code == Some(0) && captured.stdout.len() < LISTING_BYTE_CAP {
        return Ok(captured.stdout);
    }
    Err(listing_failure(&captured))
}

const ARCHIVE_PEEK: u64 = 4_096;
const ARCHIVE_START: &[u8] = b"PGDMP";
const BYTE_ORDER_MARK: &[u8] = b"\xef\xbb\xbf";
const CLUSTER_DUMP_HEADER: &[u8] = b"PostgreSQL database cluster dump";
const PACKED_STARTS: [(&[u8], &str); 3] = [
    (b"\x1f\x8b", "gunzip -c"),
    (b"\x04\x22\x4d\x18", "lz4 -d -c"),
    (b"\x28\xb5\x2f\xfd", "zstd -q -d -c"),
];
const COUNTED_TABLES_CAP: usize = 200;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ArchiveKind {
    Listed,
    Plain,
}

fn refuse_a_packed_file(path: &Path, first_bytes: &[u8]) -> Result<()> {
    let Some((_, unpack)) = PACKED_STARTS
        .iter()
        .find(|(start, _)| first_bytes.starts_with(start))
    else {
        return Ok(());
    };
    let shown = |path: &Path| shell_word(&path.display().to_string());
    Err(Error::ArgumentInvalid {
        argument: "file".to_owned(),
        detail: format!(
            "the file is compressed as a whole, which pg_restore and psql do not read; unpack it first with `{unpack} {} > {}`, then name the new file",
            shown(path),
            shown(&path.with_extension("unpacked.sql"))
        ),
    })
}

fn refuse_a_cluster_dump(path: &Path, first_bytes: &[u8]) -> Result<()> {
    let is_cluster_dump = first_bytes
        .windows(CLUSTER_DUMP_HEADER.len())
        .any(|part| part == CLUSTER_DUMP_HEADER);
    if !is_cluster_dump {
        return Ok(());
    }
    Err(Error::ArgumentInvalid {
        argument: "file".to_owned(),
        detail: format!(
            "this is no dump of one database: {}",
            way_back_of_a_cluster_dump(path)
        ),
    })
}

fn archive_kind(path: &Path) -> Result<ArchiveKind> {
    use std::io::Read as _;
    if path.is_dir() {
        return Ok(ArchiveKind::Listed);
    }
    let mut first_bytes = Vec::new();
    std::fs::File::open(path)
        .and_then(|file| file.take(ARCHIVE_PEEK).read_to_end(&mut first_bytes))
        .map_err(|source| Error::ConfigUnreadable {
            path: path.to_path_buf(),
            source,
        })?;
    refuse_a_packed_file(path, &first_bytes)?;
    refuse_a_cluster_dump(path, &first_bytes)?;
    let is_archive = first_bytes.starts_with(ARCHIVE_START)
        || first_bytes.get(257..262) == Some(b"ustar")
        || first_bytes.starts_with(b"toc.dat");
    let looks_like_sql =
        first_bytes.contains(&b';') || first_bytes.windows(2).any(|pair| pair == b"--");
    Ok(if !is_archive && looks_like_sql {
        ArchiveKind::Plain
    } else {
        ArchiveKind::Listed
    })
}

#[derive(Debug, Clone, Copy, Default)]
struct PlainDump {
    creates_public_schema: bool,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Approvals {
    Refused,
    DroppedLater,
}

fn refuse_approvals_line(line: &str, mode: Mode) -> Result<()> {
    if !line.contains(APPROVALS_TABLE) {
        return Ok(());
    }
    Err(match super::approvals::refused_change(mode) {
        Error::StatementRefused { rule, mode, file } => Error::StatementRefused {
            rule: format!(
                "{rule}; this plain SQL dump brings that table back, so restore it into a new database with new_database, where OwnPG drops that table again, and bring the rest over with pg_copy_objects"
            ),
            mode,
            file,
        },
        other => other,
    })
}

fn refuse_psql_command(line: &str, command_start: usize, mode: Mode) -> Result<()> {
    if super::sql_file::is_dump_command(line, command_start) {
        return Ok(());
    }
    let word = line
        .get(command_start..)
        .and_then(|rest| rest.split_whitespace().next())
        .unwrap_or("\\");
    Err(Error::StatementRefused {
        file: None,
        rule: format!(
            "the file holds the psql command `{word}`, which no pg_dump file has and which can reach the shell of this host"
        ),
        mode: mode.to_string(),
    })
}

fn check_plain_file(path: &Path, approvals: Approvals, mode: Mode) -> Result<PlainDump> {
    use std::io::BufRead as _;
    let unreadable = |source| Error::ConfigUnreadable {
        path: path.to_path_buf(),
        source,
    };
    let mut reader = std::io::BufReader::new(std::fs::File::open(path).map_err(unreadable)?);
    let mut is_in_rows = false;
    let mut found = PlainDump::default();
    let mut scanner = super::sql_file::Scanner::default();
    let mut line_bytes = Vec::new();
    let mut is_first = true;
    loop {
        line_bytes.clear();
        if reader
            .read_until(b'\n', &mut line_bytes)
            .map_err(unreadable)?
            == 0
        {
            return Ok(found);
        }
        let read = line_bytes
            .strip_prefix(BYTE_ORDER_MARK)
            .filter(|_| is_first)
            .unwrap_or(&line_bytes);
        is_first = false;
        let text: String = read.iter().map(|byte| char::from(*byte)).collect();
        if is_in_rows {
            is_in_rows = !super::sql_file::ends_rows(&text) || scanner.next_rows();
            continue;
        }
        let text = text.trim_end_matches(['\n', '\r']);
        if approvals == Approvals::Refused {
            refuse_approvals_line(text, mode)?;
        }
        found.creates_public_schema |=
            scanner.is_between_statements() && text.trim_end() == "CREATE SCHEMA public;";
        if let Some(command_start) = scanner.command_in(text) {
            refuse_psql_command(text, command_start, mode)?;
        }
        is_in_rows = scanner.next_rows();
    }
}

fn listing_without_approvals(listing: &str) -> (String, bool) {
    let mut has_left_out = false;
    let lines: Vec<String> = listing
        .lines()
        .map(|line| {
            let names_approvals_table = !line.starts_with(';')
                && line
                    .split_whitespace()
                    .any(|word| word.starts_with(APPROVALS_TABLE));
            if names_approvals_table {
                has_left_out = true;
                format!(";{line}")
            } else {
                line.to_owned()
            }
        })
        .collect();
    (lines.join("\n") + "\n", has_left_out)
}

fn listing_without_the_public_schema(listing: &str) -> String {
    let mut kept = String::with_capacity(listing.len());
    for line in listing.lines() {
        let entry = line.split_once(';').map_or("", |(_, entry)| entry);
        let words: Vec<&str> = entry.split_whitespace().skip(2).take(4).collect();
        let is_about_public = matches!(
            words.as_slice(),
            ["SCHEMA", "-", "public", ..] | ["COMMENT" | "ACL", "-", "SCHEMA", "public"]
        );
        if is_about_public && !line.starts_with(';') {
            kept.push(';');
        }
        kept.push_str(line);
        kept.push('\n');
    }
    kept
}

fn creates_public_schema(listing: &str) -> bool {
    listing
        .lines()
        .filter(|line| !line.starts_with(';'))
        .filter_map(|line| line.split_once(';'))
        .any(|(_, line)| {
            line.split_whitespace()
                .skip(2)
                .take(3)
                .eq(["SCHEMA", "-", "public"])
        })
}

fn approvals_left_out_note() -> String {
    format!("left out the table {APPROVALS_TABLE}, because only pg_approval writes approvals")
}

async fn drop_restored_approvals(call: &Call, name: &str) -> Result<bool> {
    let target_call = new_database::call_in_database(call, name).await?;
    let rows = target_call
        .engine()
        .catalog_rows(
            "SELECT n.nspname::text FROM pg_catalog.pg_class c JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace WHERE c.relname = $1 AND c.relkind IN ('r', 'p')",
            &[&APPROVALS_TABLE],
        )
        .await?;
    for row in &rows {
        let schema = super::catalog::read_column::<String>(row, 0)?;
        let sql = format!(
            "DROP TABLE {}.{} CASCADE",
            quote_identifier(&schema),
            quote_identifier(APPROVALS_TABLE)
        );
        target_call
            .engine()
            .run_write(
                &sql,
                target_call.caps(1),
                &target_call.principal,
                None,
                false,
            )
            .await?;
    }
    Ok(!rows.is_empty())
}

fn lists_kind(listing: &str, kind: &str) -> bool {
    listing
        .lines()
        .filter(|line| !line.starts_with(';'))
        .filter_map(|line| line.split_once(';'))
        .any(|(_, line)| line.split_whitespace().nth(2) == Some(kind))
}

pub(super) fn listed_tables(listing: &str) -> Vec<(String, String)> {
    listing
        .lines()
        .filter(|line| !line.starts_with(';'))
        .filter_map(|line| {
            let mut words = line.split_once(';')?.1.split_whitespace().skip(2);
            (words.next() == Some("TABLE")).then_some(())?;
            let schema = words.next()?;
            (!matches!(schema, "DATA" | "ATTACH")).then_some(())?;
            Some((schema.to_owned(), words.next()?.to_owned()))
        })
        .collect()
}

#[derive(Debug)]
pub(crate) struct PrivateFile {
    file: tempfile::NamedTempFile,
    _in_use: leftover_files::InUse,
}

impl PrivateFile {
    pub(crate) fn path(&self) -> &Path {
        self.file.path()
    }

    fn stay(self) {
        if let Err(error) = self.file.keep() {
            tracing::warn!(%error, "the password file of a program that goes on was removed");
        }
    }
}

fn private_file_in(directory: &Path, prefix: &str, text: &str) -> Result<PrivateFile> {
    let unwritable = |source| Error::ConfigUnwritable {
        path: directory.to_path_buf(),
        source,
    };
    crate::config::profile::create_private_directory(directory).map_err(unwritable)?;
    let mut file = tempfile::Builder::new()
        .prefix(prefix)
        .tempfile_in(directory)
        .map_err(unwritable)?;
    let in_use = leftover_files::mark_in_use(file.path());
    restrict_mode(file.path(), 0o600)?;
    std::io::Write::write_all(&mut file, text.as_bytes()).map_err(unwritable)?;
    Ok(PrivateFile {
        file,
        _in_use: in_use,
    })
}

pub(super) fn private_file(call: &Call, prefix: &str, text: &str) -> Result<PrivateFile> {
    private_file_in(&call.settings().paths.data_dir, prefix, text)
}

async fn archive_path(call: &Call, args: &RestoreArgs) -> Result<(PathBuf, Option<String>)> {
    let from = args.from_database.trim();
    let identity = call.engine().server_identity().await;
    let settings = if from.is_empty() {
        Settings::clone(call.settings())
    } else {
        crate::render::validate_identifier("from_database", from)?;
        call.settings().for_database(from)?
    };
    let own = output_dir_for(Arc::new(settings.clone()), identity).await?;
    let name = output_name("file", &args.file)?;
    let path = super::backup_place::find_input(&settings, &own, "file", &name)?;
    let note = super::backup_place::note_of_another_server(&settings, &own, &path);
    Ok((path, note))
}

fn psql_restore_arguments(database: &str, path: &Path) -> Vec<String> {
    vec![
        connect_to(database),
        "--no-psqlrc".to_owned(),
        "--no-password".to_owned(),
        "--quiet".to_owned(),
        "--set=ON_ERROR_STOP=1".to_owned(),
        "--single-transaction".to_owned(),
        format!("--file={}", path.display()),
    ]
}

async fn check_plain(
    call: &Call,
    args: &RestoreArgs,
    path: &Path,
    approvals: Approvals,
) -> Result<PlainDump> {
    if !args.tables.is_empty() || !args.schemas.is_empty() || args.data_only || args.schema_only {
        return Err(Error::ArgumentInvalid {
            argument: "file".to_owned(),
            detail: "this is a plain SQL dump, which comes back whole; make the dump with format custom to restore parts of it".to_owned(),
        });
    }
    if args.clean {
        return Err(Error::ArgumentInvalid {
            argument: "clean".to_owned(),
            detail: "a plain SQL dump cannot drop the objects first; make the dump with format custom, or restore it with new_database".to_owned(),
        });
    }
    refuse_beyond_the_limit(call.settings())?;
    let (path, mode) = (path.to_path_buf(), call.settings().mode.value);
    super::off_the_runtime(move || check_plain_file(&path, approvals, mode)).await?
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Restored<'a> {
    IntoNew,
    WholeFile,
    OneSchema(&'a str),
}

impl Restored<'_> {
    fn sentence(self, database: &str) -> String {
        match self {
            Self::IntoNew => format!("restored the archive into the new database `{database}`"),
            Self::WholeFile => format!("restored the file into the database `{database}`"),
            Self::OneSchema(schema) => format!(
                "restored the schema `{schema}` of the archive into the database `{database}`"
            ),
        }
    }
}

fn schemas_left_in_the_archive(listing: &str, schema: &str) -> Vec<String> {
    listed_tables(listing)
        .into_iter()
        .map(|(held, _)| held)
        .filter(|held| held != schema)
        .collect::<std::collections::BTreeSet<String>>()
        .into_iter()
        .collect()
}

fn holds_something_of(listing: &str, schema: &str) -> bool {
    listed_tables(listing)
        .iter()
        .any(|(held, _)| held == schema)
        || listing
            .lines()
            .filter(|line| !line.starts_with(';'))
            .filter_map(|line| line.split_once(';'))
            .any(|(_, entry)| {
                entry
                    .split_whitespace()
                    .skip(2)
                    .find(|word| !word.bytes().all(|byte| byte.is_ascii_uppercase()))
                    == Some(schema)
            })
}

fn shown_schemas(schemas: &[String]) -> String {
    let listed: Vec<String> = schemas
        .iter()
        .take(LISTED_SCHEMAS)
        .map(|schema| format!("`{schema}`"))
        .collect();
    match schemas.len().saturating_sub(LISTED_SCHEMAS) {
        0 => listed.join(", "),
        more => format!("{} and {more} more", listed.join(", ")),
    }
}

fn way_to_the_other_schemas(is_limited: bool) -> &'static str {
    if is_limited {
        "the operator limited this server to that schema, so the others come back only through a server without that limit"
    } else {
        "send one call per schema with `schema`, which has to exist, or bring the whole archive into a database of its own with `new_database`"
    }
}

fn whole_archive_call(call: &Call, args: &RestoreArgs, name: &str) -> Option<change::TypedCall> {
    let mut arguments = json!({"file": args.file, "new_database": name});
    if let Some(fields) = arguments.as_object_mut() {
        if !args.from_database.trim().is_empty() {
            fields.insert("from_database".to_owned(), json!(args.from_database));
        }
        let reach = call.settings().reach();
        if reach.is_limit {
            fields.insert("schemas".to_owned(), json!([reach.schema]));
        }
    }
    next_call(
        call,
        tool_specs::PG_RESTORE.name,
        arguments,
        "makes the database and brings the archive back into it",
    )
}

fn as_values(call: Option<change::TypedCall>) -> Vec<serde_json::Value> {
    call.and_then(|typed| serde_json::to_value(typed).ok())
        .into_iter()
        .collect()
}

fn others_in_the_archive(
    call: &Call,
    args: &RestoreArgs,
    listing: &str,
) -> std::result::Result<Vec<String>, ToolFailure> {
    let schema = &call.settings().schema.value;
    let others = schemas_left_in_the_archive(listing, schema);
    if others.is_empty() || holds_something_of(listing, schema) {
        return Ok(others);
    }
    let is_limited = call.settings().reach().is_limit;
    let whole = whole_archive_call(call, args, "NEW_DATABASE").filter(|_| !is_limited);
    Err(ToolFailure::from(Error::ArgumentInvalid {
        argument: "file".to_owned(),
        detail: format!(
            "the archive holds nothing of the schema `{schema}`, and this call restores only that one; its tables are in {}: {}",
            shown_schemas(&others),
            way_to_the_other_schemas(is_limited)
        ),
    })
    .with_next_calls(as_values(whole)))
}

fn gone_database(call: &Call, args: &RestoreArgs) -> ToolFailure {
    let database = call.settings().database.value.clone();
    let whole = whole_archive_call(call, args, &database);
    ToolFailure::from(Error::DatabaseNotCreated {
        database: database.clone(),
    })
    .with_note(format!(
        "To bring a backup back, make no empty database first: pg_restore with `new_database`: `{database}` makes it and restores the whole archive."
    ))
    .with_next_calls(as_values(whole))
}

async fn beside_a_gone_database(call: &Call) -> Call {
    let mut other_call = call.clone();
    if call.engine().is_absent() {
        other_call.context.engine = call.context.databases.for_the_server().await;
    }
    other_call
}

async fn restore_report(
    call: &Call,
    name: &str,
    tables: &[(String, String)],
    restored: Restored<'_>,
) -> AddedReport {
    let pairs: Vec<String> = tables
        .iter()
        .take(COUNTED_TABLES_CAP)
        .map(|(schema, table)| format!("({}, {})", quote_literal(schema), quote_literal(table)))
        .collect();
    let check = match new_database::call_in_database(call, name).await {
        Err(error) => {
            change::known_check(false, format!("the database could not be opened: {error}"))
        }
        Ok(target_call) if pairs.is_empty() => {
            let sql = "SELECT count(*)::text FROM pg_catalog.pg_class c JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace WHERE n.nspname NOT LIKE 'pg\\_%' AND n.nspname <> 'information_schema'";
            match change::fetch_text(&target_call, sql, "").await {
                Ok(count) => change::known_check(
                    true,
                    format!(
                        "the program ended without an error, and the database `{name}` now holds {} relation(s)",
                        count.unwrap_or_default()
                    ),
                ),
                Err(error) => {
                    change::known_check(false, format!("the check could not run: {error}"))
                }
            }
        }
        Ok(target_call) => {
            let sql = format!(
                "SELECT count(*)::text FROM pg_catalog.pg_class c JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace WHERE (n.nspname::text, c.relname::text) IN ({})",
                pairs.join(", ")
            );
            match change::fetch_text(&target_call, &sql, "").await {
                Ok(found) => change::known_check(
                    found.as_deref() == Some(pairs.len().to_string().as_str()),
                    format!(
                        "{} of the {} table(s) of the archive are in the database `{name}`",
                        found.unwrap_or_default(),
                        pairs.len()
                    ),
                ),
                Err(error) => {
                    change::known_check(false, format!("the check could not run: {error}"))
                }
            }
        }
    };
    let undo = if restored == Restored::IntoNew {
        change::undo_with(
            next_call(
                call,
                tool_specs::PG_DATABASE.name,
                json!({"operation": "drop", "name": name}),
                "removes the new database; the archive stays",
            ),
            "drop the new database; the archive stays",
        )
    } else {
        change::no_undo(
            "nothing brings back what the restore replaced; restored tables can be dropped with pg_table",
        )
    };
    let first_schema = tables.first().map(|(schema, _)| schema.clone());
    let mut describe_fields = json!({"database": name});
    if let (Some(fields), Some(schema)) = (describe_fields.as_object_mut(), first_schema) {
        fields.insert("schema".to_owned(), json!(schema));
    }
    let added_report = AddedReport::new(restored.sentence(name), check, undo).next(next_call(
        call,
        tool_specs::PG_LIST_OBJECTS.name,
        describe_fields,
        "see what came back",
    ));
    let named: std::collections::BTreeSet<&str> =
        tables.iter().map(|(schema, _)| schema.as_str()).collect();
    named
        .into_iter()
        .fold(added_report, |added_report, schema| {
            added_report.next(next_call(
                call,
                tool_specs::PG_ANALYZE.name,
                json!({"database": name, "schema": schema}),
                "give the planner statistics for the restored tables",
            ))
        })
}

fn parts_to_restore(call: &Call, args: &RestoreArgs) -> Result<(Vec<String>, Vec<String>)> {
    let mut schemas: Vec<String> = Vec::new();
    let mut tables: Vec<String> = Vec::new();
    for schema in &args.schemas {
        crate::render::validate_identifier("schemas", schema)?;
        if !call.settings().reach().admits(schema) {
            return Err(Error::StatementRefused {
                file: None,
                rule: format!(
                    "the schema `{schema}` is outside the schema the operator limited this server to"
                ),
                mode: call.settings().mode.value.to_string(),
            });
        }
        schemas.push(schema.clone());
    }
    for table in &args.tables {
        let named = scoped_name(call, "tables", table)?;
        if !schemas.contains(&named.schema) {
            schemas.push(named.schema);
        }
        tables.push(named.name);
    }
    if schemas.is_empty() {
        refuse_beyond_the_limit(call.settings())?;
    }
    Ok((schemas, tables))
}

struct NewRestore {
    creates_public_schema: bool,
    program: &'static str,
    arguments: Vec<String>,
    list_file: Option<PrivateFile>,
    expected_tables: Vec<(String, String)>,
    missing_schemas: Vec<String>,
    may_lack_extensions: bool,
    left_out: Vec<String>,
}

fn schemas_not_in_the_archive(listing: &str, tables: &[(String, String)]) -> Vec<String> {
    let is_made = |schema: &str| {
        schema == "public"
            || listing
                .lines()
                .filter(|line| !line.starts_with(';'))
                .filter_map(|line| line.split_once(';'))
                .any(|(_, line)| {
                    let mut words = line.split_whitespace().skip(2);
                    (words.next(), words.next(), words.next())
                        == (Some("SCHEMA"), Some("-"), Some(schema))
                })
    };
    let mut schemas: Vec<String> = Vec::new();
    for (schema, _) in tables {
        if !schemas.contains(schema) && !is_made(schema) {
            schemas.push(schema.clone());
        }
    }
    schemas
}

fn archive_arguments(
    args: &RestoreArgs,
    name: &str,
    list: &Path,
    parts: &(Vec<String>, Vec<String>),
    path: &Path,
) -> Result<Vec<String>> {
    let mut arguments = vec![
        connect_to(name),
        "--no-password".to_owned(),
        "--no-subscriptions".to_owned(),
        format!("--use-list={}", list.display()),
    ];
    if !parts.0.is_empty() {
        arguments.push("--no-publications".to_owned());
    }
    arguments.extend(parts.0.iter().map(|schema| format!("--schema={schema}")));
    arguments.extend(parts.1.iter().map(|table| format!("--table={table}")));
    let jobs = parse_integer("jobs", &args.jobs)?;
    let size = parse_integer("transaction_size", &args.transaction_size)?;
    let is_one_transaction = jobs.is_none() && size.is_none();
    for (flag_name, is_set) in [
        ("--data-only", args.data_only),
        ("--schema-only", args.schema_only),
        ("--no-owner", args.no_owner),
        ("--no-privileges", args.no_privileges),
        ("--single-transaction", is_one_transaction),
        ("--exit-on-error", !is_one_transaction),
    ] {
        if is_set {
            arguments.push(flag_name.to_owned());
        }
    }
    arguments.extend(jobs.map(|jobs| format!("--jobs={}", jobs.clamp(1, 64))));
    arguments.extend(size.map(|size| format!("--transaction-size={}", size.max(1))));
    arguments.push("--".to_owned());
    arguments.push(path.display().to_string());
    Ok(arguments)
}

async fn new_restore(
    call: &Call,
    args: &RestoreArgs,
    name: &str,
    path: &Path,
    parts: &(Vec<String>, Vec<String>),
) -> Result<NewRestore> {
    if archive_kind(path)? == ArchiveKind::Plain {
        let dump = check_plain(call, args, path, Approvals::DroppedLater).await?;
        return Ok(NewRestore {
            creates_public_schema: dump.creates_public_schema,
            program: "psql",
            arguments: psql_restore_arguments(name, path),
            list_file: None,
            expected_tables: Vec::new(),
            missing_schemas: Vec::new(),
            may_lack_extensions: false,
            left_out: Vec::new(),
        });
    }
    let (schemas, tables) = parts;
    let listing = archive_listing(call, path).await?;
    let (listing, has_approvals) = listing_without_approvals(&listing);
    let mut left_out = Vec::new();
    if has_approvals {
        left_out.push(approvals_left_out_note());
    }
    if lists_kind(&listing, "SUBSCRIPTION") {
        left_out.push(
            "left out the subscriptions, because a copy would share the slot of the original; make one with pg_subscription when this database takes its place".to_owned(),
        );
    }
    if !schemas.is_empty() && lists_kind(&listing, "PUBLICATION") {
        left_out.push(
            "left out the publications, because they belong to the whole database".to_owned(),
        );
    }
    let listing = if creates_public_schema(&listing) && !new_database::may_drop_public(call).await?
    {
        left_out.push(
            "left out the comment and the rights of the schema public, because before PostgreSQL 15 it belongs to the superuser in each new database".to_owned(),
        );
        listing_without_the_public_schema(&listing)
    } else {
        listing
    };
    let mut expected_tables = listed_tables(&listing);
    expected_tables.retain(|(schema, table)| {
        !args.data_only
            && (schemas.is_empty() || schemas.contains(schema))
            && (tables.is_empty() || tables.contains(table))
    });
    let list_file = private_file(call, leftover_files::RESTORE_PREFIX, &listing)?;
    let arguments = archive_arguments(args, name, list_file.path(), parts, path)?;
    Ok(NewRestore {
        creates_public_schema: creates_public_schema(&listing),
        program: "pg_restore",
        arguments,
        list_file: Some(list_file),
        missing_schemas: schemas_not_in_the_archive(&listing, &expected_tables),
        may_lack_extensions: !lists_kind(&listing, "EXTENSION"),
        expected_tables,
        left_out,
    })
}

async fn create_restore_target(
    call: &Call,
    name: &str,
    create_sql: &str,
    schemas: &[String],
    restore_plan: &NewRestore,
) -> std::result::Result<(), ToolFailure> {
    new_database::create(call, create_sql).await?;
    if restore_plan.creates_public_schema
        && schemas.is_empty()
        && let Err(error) = new_database::drop_public(call, name).await
    {
        let mut failure = ToolFailure::from(error);
        if call.engine().features().major() < 15 {
            failure = failure.with_note(
                "Before PostgreSQL 15 the schema public of a new database belongs to the superuser. A dump in the custom format goes in without it, also with this role.",
            );
        }
        return Err(new_database::drop_after_failure(call, name, failure).await);
    }
    let missing_schemas = restore_plan
        .missing_schemas
        .iter()
        .filter(|schema| !schemas.contains(schema));
    for schema in schemas.iter().chain(missing_schemas) {
        let made = match new_database::call_in_database(call, name).await {
            Ok(target_call) => new_database::create_missing_schema(&target_call, schema).await,
            Err(error) => Err(error.into()),
        };
        if let Err(failure) = made {
            return Err(new_database::drop_after_failure(call, name, failure).await);
        }
    }
    call.context.databases.release(name).await;
    Ok(())
}

fn way_to_an_extension(name: &str, from: &str) -> String {
    format!(
        "make the database `{name}` with pg_database, add the extension with pg_extension and `database`: `{name}`, make each schema of the archive with pg_schema, and call pg_restore for each one with `database`: `{name}`, `from_database`: `{from}`, and `schema`, without new_database."
    )
}

async fn restore_into_new(
    call: &Call,
    args: &RestoreArgs,
    source: &str,
    path: PathBuf,
    place_note: Option<String>,
) -> Outcome {
    let name = args.new_database.trim();
    crate::render::validate_identifier("new_database", name)?;
    if args.clean {
        return Err(Error::ArgumentInvalid {
            argument: "clean".to_owned(),
            detail: "a new database is empty, so there is nothing to clean".to_owned(),
        }
        .into());
    }
    let from = match args.from_database.trim() {
        "" => source,
        given => given,
    };
    if new_database::exists(call, name).await? {
        return Err(Error::ArgumentInvalid {
            argument: "new_database".to_owned(),
            detail: format!(
                "the database `{name}` exists already; choose a new name, or restore into it, one schema per call, with `database`: `{name}`, `from_database`: `{from}`, and `schema`"
            ),
        }
        .into());
    }
    let parts = parts_to_restore(call, args)?;
    let LikeAnother {
        sql: create_sql,
        is_source_gone,
    } = new_database::create_like_sql(call, source, name).await?;
    let restore_plan = new_restore(call, args, name, &path, &parts).await?;
    program_in(call.settings(), None, restore_plan.program)?;
    let mut notes = vec![if is_source_gone {
        format!(
            "the database `{source}` is gone, so the new database has the encoding and the locale of template0, the default of this server"
        )
    } else {
        format!("the new database has the encoding and the locale of `{source}`")
    }];
    notes.extend(place_note);
    notes.extend(restore_plan.left_out.iter().cloned());
    if !args.dry_run {
        create_restore_target(call, name, &create_sql, &parts.0, &restore_plan).await?;
    }
    let outcome = run_program(
        call,
        Job {
            notes,
            tool: "pg_restore",
            program: restore_plan.program,
            arguments: restore_plan.arguments,
            output: None,
            staging: None,
            is_output_directory: false,
            cwd: None,
            bindir: None,
            dry_run: args.dry_run,
            confirm: true,
            destructive_reason: None,
            timeout_seconds: args.timeout_seconds,
            effect: DatabaseEffect::NewDatabase,
        },
    )
    .await;
    drop(restore_plan.list_file);
    if args.dry_run {
        return outcome;
    }
    match outcome {
        Ok(done) => {
            let has_dropped = match drop_restored_approvals(call, name).await {
                Ok(has_dropped) => has_dropped,
                Err(error) => {
                    return Err(new_database::drop_after_failure(call, name, error.into()).await);
                }
            };
            let mut added_report =
                restore_report(call, name, &restore_plan.expected_tables, Restored::IntoNew)
                    .await
                    .ran(&create_sql);
            if has_dropped {
                added_report.notes.push(approvals_left_out_note());
            }
            change::add_report(call, Ok(done), "", added_report).await
        }
        Err(failure) => {
            let note = new_database::missing_extension_note(
                &failure.error().to_string(),
                &way_to_an_extension(name, from),
            )
            .filter(|_| restore_plan.may_lack_extensions);
            let failure = new_database::drop_after_failure(call, name, failure).await;
            Err(match note {
                Some(note) => failure.with_note(note),
                None => failure,
            })
        }
    }
}

pub fn restore(call: Call, args: RestoreArgs) -> BoxFuture<'static, Outcome> {
    Box::pin(async move {
        if args.data_only && args.schema_only {
            return Err(Error::ArgumentInvalid {
                argument: "data_only".to_owned(),
                detail: "data_only and schema_only cannot both be set".to_owned(),
            }
            .into());
        }
        let jobs = parse_integer("jobs", &args.jobs)?;
        let transaction_size = parse_integer("transaction_size", &args.transaction_size)?;
        let is_batched = jobs.is_some() || transaction_size.is_some();
        let single_transaction = args.single_transaction.as_bool().unwrap_or(!is_batched);
        if single_transaction && is_batched {
            return Err(Error::ArgumentInvalid {
                argument: if jobs.is_some() { "jobs" } else { "transaction_size" }.to_owned(),
                detail: "parallel jobs and transaction_size cannot run inside a single transaction; leave single_transaction unset or false".to_owned(),
            }
            .into());
        }
        if args.if_exists == Toggle::On && !args.clean {
            return Err(Error::ArgumentInvalid {
                argument: "if_exists".to_owned(),
                detail: "if_exists only applies together with clean".to_owned(),
            }
            .into());
        }
        let if_exists = args.clean && args.if_exists.as_bool().unwrap_or(true);
        let should_exit_on_error =
            !single_transaction && args.exit_on_error.as_bool().unwrap_or(true);
        let (existing, place_note) = archive_path(&call, &args).await?;
        if !args.new_database.trim().is_empty() {
            let source = call.settings().database.value.clone();
            let server_call = beside_a_gone_database(&call).await;
            return restore_into_new(&server_call, &args, &source, existing, place_note).await;
        }
        if call.engine().is_absent() {
            return Err(gone_database(&call, &args));
        }
        if !args.schemas.is_empty() {
            return Err(Error::ArgumentInvalid {
                argument: "schemas".to_owned(),
                detail: "it goes with new_database; a restore into an existing database works in one schema, named in `schema`".to_owned(),
            }
            .into());
        }
        let settings = call.settings();
        if archive_kind(&existing)? == ArchiveKind::Plain {
            check_plain(&call, &args, &existing, Approvals::Refused).await?;
            let database = settings.database.value.clone();
            let outcome = run_program(
                &call,
                Job {
                    notes: place_note.into_iter().collect(),
                    tool: "pg_restore",
                    program: "psql",
                    arguments: psql_restore_arguments(&database, &existing),
                    output: None,
                    staging: None,
                    is_output_directory: false,
                    cwd: None,
                    bindir: None,
                    dry_run: args.dry_run,
                    confirm: args.confirm,
                    destructive_reason: Some(format!(
                        "a plain SQL dump runs as it is in the database {database}, and only its text says what it changes"
                    )),
                    timeout_seconds: args.timeout_seconds,
                    effect: DatabaseEffect::OneTransaction,
                },
            )
            .await;
            if !change::is_done(&outcome) {
                return outcome;
            }
            let added_report = restore_report(&call, &database, &[], Restored::WholeFile).await;
            return change::add_report(&call, outcome, "", added_report).await;
        }
        let mut arguments = vec![
            connect_to(&settings.database.value),
            format!("--schema={}", settings.schema.value),
            "--no-password".to_owned(),
        ];
        let has_publications = change::fetch_text(
            &call,
            "SELECT (EXISTS (SELECT 1 FROM pg_catalog.pg_publication))::text",
            "",
        )
        .await?;
        if has_publications.as_deref() == Some("false") {
            arguments.push("--no-publications".to_owned());
        }
        let mut tables = Vec::new();
        for table in &args.tables {
            tables.push(scoped_name(&call, "tables", table)?.name);
        }
        arguments.extend(tables.iter().map(|table| format!("--table={table}")));
        refuse_approvals_restore(&tables, settings.mode.value)?;
        let listing = if tables.is_empty() {
            archive_listing(&call, &existing).await?
        } else {
            String::new()
        };
        let others = others_in_the_archive(&call, &args, &listing)?;
        let (listing, has_approvals) = listing_without_approvals(&listing);
        let mut notes: Vec<String> = place_note.into_iter().collect();
        if !others.is_empty() {
            notes.push(format!(
                "only the schema `{}` of the archive comes back here; the archive also holds tables of {}: {}",
                settings.schema.value,
                shown_schemas(&others),
                way_to_the_other_schemas(settings.reach().is_limit)
            ));
        }
        let mut list_file = None;
        if has_approvals {
            let file = private_file(&call, leftover_files::RESTORE_PREFIX, &listing)?;
            arguments.push(format!("--use-list={}", file.path().display()));
            notes.push(approvals_left_out_note());
            list_file = Some(file);
        }
        let mut expected_tables = if args.data_only {
            Vec::new()
        } else if tables.is_empty() {
            listed_tables(&listing)
        } else {
            tables
                .iter()
                .map(|table| (settings.schema.value.clone(), table.clone()))
                .collect()
        };
        expected_tables.retain(|(schema, _)| *schema == settings.schema.value);
        for (flag_name, is_set) in [
            ("--data-only", args.data_only),
            ("--schema-only", args.schema_only),
            ("--clean", args.clean),
            ("--if-exists", if_exists),
            ("--no-owner", args.no_owner),
            ("--no-privileges", args.no_privileges),
            ("--single-transaction", single_transaction),
            ("--exit-on-error", should_exit_on_error),
        ] {
            if is_set {
                arguments.push(flag_name.to_owned());
            }
        }
        if let Some(jobs) = jobs {
            arguments.push(format!("--jobs={}", jobs.clamp(1, 64)));
        }
        if let Some(size) = transaction_size {
            arguments.push(format!("--transaction-size={}", size.max(1)));
        }
        if call.progress.is_some() {
            arguments.push("--verbose".to_owned());
        }
        arguments.push("--".to_owned());
        arguments.push(existing.display().to_string());
        let outcome = run_program(
            &call,
            Job {
                notes,
                tool: "pg_restore",
                program: "pg_restore",
                arguments,
                output: None,
                staging: None,
                is_output_directory: false,
                cwd: None,
                bindir: None,
                dry_run: args.dry_run,
                confirm: args.confirm,
                destructive_reason: args.clean.then(|| {
                    format!(
                        "pg_restore --clean drops the objects in schema {} before it recreates them",
                        settings.schema.value
                    )
                }),
                timeout_seconds: args.timeout_seconds,
                effect: if single_transaction {
                    DatabaseEffect::OneTransaction
                } else {
                    DatabaseEffect::ManyTransactions
                },
            },
        )
        .await;
        drop(list_file);
        if !change::is_done(&outcome) {
            return outcome;
        }
        let database = settings.database.value.clone();
        let restored = Restored::OneSchema(&settings.schema.value);
        let mut added_report = restore_report(&call, &database, &expected_tables, restored).await;
        if !others.is_empty() && !settings.reach().is_limit {
            added_report = added_report.next(whole_archive_call(&call, &args, "NEW_DATABASE"));
        }
        change::add_report(&call, outcome, "", added_report).await
    })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Deserialize, Serialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum BackupFormat {
    #[default]
    Plain,
    Tar,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Deserialize, Serialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum WalMethod {
    #[default]
    Stream,
    Fetch,
    None,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Deserialize, Serialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum Checkpoint {
    #[default]
    Fast,
    Spread,
}

impl Checkpoint {
    const fn note(self) -> &'static str {
        match self {
            Self::Fast => {
                "the checkpoint at the start is a fast one: PostgreSQL writes all changed pages at once, which slows a busy server for some seconds; send `checkpoint: spread` for a gentle one, which can take minutes"
            }
            Self::Spread => {
                "the copy waits for a gentle checkpoint, which can take minutes; `checkpoint: fast` starts at once"
            }
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct BasebackupArgs {
    #[schemars(description = "New directory name inside output_dir that receives the backup.")]
    pub directory: String,
    #[serde(default)]
    pub format: BackupFormat,
    #[serde(default)]
    pub wal_method: WalMethod,
    #[serde(default)]
    pub checkpoint: Checkpoint,
    #[serde(default)]
    #[schemars(description = "Backup label written into the backup; empty keeps the default.")]
    pub label: String,
    #[serde(default)]
    #[schemars(
        description = "Compression as a level (6) or method:level (zstd:3); empty keeps none."
    )]
    pub compress: String,
    #[serde(default = "default_program_timeout")]
    #[schemars(description = "Seconds before the program is killed (default 3600).")]
    pub timeout_seconds: u64,
    #[serde(default)]
    pub dry_run: bool,
}

fn note_of_missing_wal(archive_mode: Option<&str>) -> Result<String> {
    if archive_mode == Some("off") {
        return Err(Error::ArgumentInvalid {
            argument: "wal_method".to_owned(),
            detail: "this server does not archive its WAL, so a backup without WAL could never start; use stream, or set archive_mode and archive_command first".to_owned(),
        });
    }
    Ok("the backup holds no WAL, so it starts only together with the archived WAL files from its start to its end; keep them as long as the backup".to_owned())
}

pub fn basebackup(call: Call, args: BasebackupArgs) -> BoxFuture<'static, Outcome> {
    Box::pin(async move {
        let mut notes = super::masking::file_notes(&call);
        notes.push(args.checkpoint.note().to_owned());
        if args.wal_method == WalMethod::None {
            let sql = "SELECT pg_catalog.current_setting('archive_mode')";
            let archive_mode = change::fetch_text(&call, sql, "").await?;
            notes.push(note_of_missing_wal(archive_mode.as_deref())?);
        }
        let directory = output_dir(&call).await?;
        let name = output_name("directory", &args.directory)?;
        let mut arguments = vec![
            format!(
                "--format={}",
                match args.format {
                    BackupFormat::Plain => "plain",
                    BackupFormat::Tar => "tar",
                }
            ),
            format!(
                "--wal-method={}",
                match args.wal_method {
                    WalMethod::Stream => "stream",
                    WalMethod::Fetch => "fetch",
                    WalMethod::None => "none",
                }
            ),
            format!(
                "--checkpoint={}",
                match args.checkpoint {
                    Checkpoint::Spread => "spread",
                    Checkpoint::Fast => "fast",
                }
            ),
            "--no-password".to_owned(),
        ];
        if let Some(label) = plain_text("label", &args.label, 100)? {
            arguments.push(format!("--label={label}"));
        }
        if let Some(compress) = compress_spec(&args.compress)? {
            arguments.push(format!("--compress={compress}"));
        }
        if call.progress.is_some() {
            arguments.push("--progress".to_owned());
            arguments.push("--verbose".to_owned());
        }
        let prepared = if args.dry_run {
            None
        } else {
            Some(prepared_directory(&directory, &name)?)
        };
        let (output, staging, in_use) = split_prepared(prepared, &directory, &name);
        arguments.push(format!(
            "--pgdata={}",
            staging.as_deref().unwrap_or(&output).display()
        ));
        let outcome = run_program(
            &call,
            Job {
                notes,
                tool: "pg_basebackup",
                program: "pg_basebackup",
                arguments,
                output: Some(output),
                staging,
                is_output_directory: true,
                cwd: None,
                bindir: None,
                dry_run: args.dry_run,
                confirm: true,
                destructive_reason: None,
                timeout_seconds: args.timeout_seconds,
                effect: DatabaseEffect::None,
            },
        )
        .await;
        drop(in_use);
        let added_report = file_report(&call, &outcome, "base backup", &name).await;
        change::add_report(&call, outcome, "", added_report).await
    })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Deserialize, Serialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum TransferMethod {
    #[default]
    Copy,
    Link,
    Clone,
    CopyFileRange,
    Swap,
}

impl TransferMethod {
    pub(super) const fn flag_name(self) -> Option<&'static str> {
        match self {
            Self::Copy => None,
            Self::Link => Some("--link"),
            Self::Clone => Some("--clone"),
            Self::CopyFileRange => Some("--copy-file-range"),
            Self::Swap => Some("--swap"),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct UpgradeCheckArgs {
    #[schemars(description = "Absolute path of the old cluster's binary directory.")]
    pub old_bindir: String,
    #[serde(default)]
    #[schemars(
        description = "Absolute path of the new binary directory; empty uses the directory that holds pg_upgrade."
    )]
    pub new_bindir: String,
    #[schemars(description = "Absolute path of the old data directory.")]
    pub old_datadir: String,
    #[schemars(description = "Absolute path of the new, initialized data directory.")]
    pub new_datadir: String,
    #[serde(default)]
    #[schemars(description = "Port for the old cluster as text; empty keeps the default.")]
    pub old_port: String,
    #[serde(default)]
    #[schemars(description = "Port for the new cluster as text; empty keeps the default.")]
    pub new_port: String,
    #[serde(default)]
    #[schemars(
        description = "The first superuser of both clusters; empty takes the one of the connected server."
    )]
    pub user: String,
    #[serde(default)]
    pub method: TransferMethod,
    #[serde(default)]
    #[schemars(description = "Parallel jobs as text; empty keeps one.")]
    pub jobs: String,
    #[serde(default = "default_program_timeout")]
    #[schemars(description = "Seconds before the program is killed (default 3600).")]
    pub timeout_seconds: u64,
    #[serde(default)]
    pub dry_run: bool,
}

pub(super) fn upgrade_arguments(
    settings: &Settings,
    args: &UpgradeCheckArgs,
    user: &str,
) -> Result<Vec<String>> {
    let old_bindir = private_bindir(
        "old_bindir",
        absolute_directory("old_bindir", &args.old_bindir)?,
    )?;
    let old_datadir = absolute_directory("old_datadir", &args.old_datadir)?;
    let new_datadir = absolute_directory("new_datadir", &args.new_datadir)?;
    let new_bindir = if args.new_bindir.trim().is_empty() {
        find_program(settings, "pg_upgrade")
            .and_then(|path| path.parent().map(Path::to_path_buf))
            .ok_or_else(|| Error::HostBinaryMissing {
                name: "pg_upgrade".to_owned(),
            })?
    } else {
        private_bindir(
            "new_bindir",
            absolute_directory("new_bindir", &args.new_bindir)?,
        )?
    };
    let mut arguments = vec![
        format!("--old-bindir={}", old_bindir.display()),
        format!("--new-bindir={}", new_bindir.display()),
        format!("--old-datadir={}", old_datadir.display()),
        format!("--new-datadir={}", new_datadir.display()),
        format!("--username={user}"),
    ];
    for (flag_name, flag_value) in [
        ("--old-port", &args.old_port),
        ("--new-port", &args.new_port),
    ] {
        if let Some(port) = parse_integer(flag_name.trim_start_matches("--"), flag_value)? {
            if !(1..=65_535).contains(&port) {
                return Err(Error::ArgumentInvalid {
                    argument: flag_name.trim_start_matches("--").to_owned(),
                    detail: "a port between 1 and 65535 is required".to_owned(),
                });
            }
            arguments.push(format!("{flag_name}={port}"));
        }
    }
    arguments.extend(args.method.flag_name().map(str::to_owned));
    if let Some(jobs) = parse_integer("jobs", &args.jobs)? {
        arguments.push(format!("--jobs={}", jobs.clamp(1, 64)));
    }
    Ok(arguments)
}

pub(super) fn short_socket_folder() -> Result<tempfile::TempDir> {
    let system_temp_folder = std::env::temp_dir();
    tempfile::Builder::new()
        .prefix(leftover_files::SOCKET_PREFIX)
        .tempdir_in(&system_temp_folder)
        .map_err(|source| Error::ConfigUnwritable {
            path: system_temp_folder,
            source,
        })
}

async fn user_of_the_upgrade(call: &Call, given: &str) -> Result<String> {
    let given = given.trim();
    if !given.is_empty() {
        crate::render::validate_identifier("user", given)?;
        return Ok(given.to_owned());
    }
    let sql = "SELECT r.rolname::text FROM pg_catalog.pg_roles r WHERE r.oid = 10";
    Ok(match change::fetch_text(call, sql, "").await {
        Ok(Some(install_user)) => install_user,
        Ok(None) => call.engine().details().user,
        Err(error) => {
            tracing::debug!(%error, "the first superuser could not be read");
            call.engine().details().user
        }
    })
}

pub fn upgrade_check(call: Call, args: UpgradeCheckArgs) -> BoxFuture<'static, Outcome> {
    Box::pin(async move {
        let directory = output_dir(&call).await?;
        let user = user_of_the_upgrade(&call, &args.user).await?;
        let new_bindir = program_in(
            call.settings(),
            Some(Path::new(args.new_bindir.trim())).filter(|folder| !folder.as_os_str().is_empty()),
            "pg_upgrade",
        )
        .ok()
        .and_then(|path| path.parent().map(|folder| folder.display().to_string()))
        .unwrap_or_default();
        let stopped_clusters: Vec<(PathBuf, &str)> = [
            (args.old_datadir.trim(), args.old_bindir.trim()),
            (args.new_datadir.trim(), new_bindir.as_str()),
        ]
        .into_iter()
        .map(|(folder, bindir)| (PathBuf::from(folder), bindir))
        .filter(|(folder, _)| !has_running_server(folder))
        .collect();
        let bindir = Some(PathBuf::from(args.new_bindir.trim()))
            .filter(|folder| !folder.as_os_str().is_empty());
        let mut arguments = vec!["--check".to_owned()];
        arguments.extend(upgrade_arguments(call.settings(), &args, &user)?);
        let sockets = if args.dry_run || cfg!(windows) {
            None
        } else {
            Some(short_socket_folder()?)
        };
        arguments.extend(
            sockets
                .iter()
                .map(|folder| format!("--socketdir={}", folder.path().display())),
        );
        if call.progress.is_some() {
            arguments.push("--verbose".to_owned());
        }
        let outcome = run_program(
            &call,
            Job {
                notes: Vec::new(),
                tool: "pg_upgrade_check",
                program: "pg_upgrade",
                arguments,
                output: None,
                staging: None,
                is_output_directory: false,
                cwd: Some(directory),
                bindir,
                dry_run: args.dry_run,
                confirm: true,
                destructive_reason: None,
                timeout_seconds: args.timeout_seconds,
                effect: DatabaseEffect::None,
            },
        )
        .await
        .map_err(|failure| {
            let left_running = servers_still_running(
                stopped_clusters
                    .iter()
                    .map(|(folder, bindir)| (folder.as_path(), *bindir)),
            );
            match left_running {
                Some(note) => failure.with_note(note),
                None => failure,
            }
        });
        drop(sockets);
        let added_report = AddedReport::new(
            "checked the two clusters; nothing was changed",
            change::known_check(true, "pg_upgrade --check ended without an error"),
            change::no_undo("a check changes nothing, so there is nothing to undo"),
        )
        .next(next_call(
            &call,
            tool_specs::PG_UPGRADE.name,
            json!({"operation": "plan", "old_bindir": args.old_bindir, "new_bindir": args.new_bindir, "new_datadir": args.new_datadir}),
            "see the whole way to the new version, step by step",
        ));
        change::add_report(&call, outcome, "", added_report).await
    })
}

pub fn routes() -> Result<Vec<Route>> {
    Ok(vec![
        route::<DumpArgs, WithChange<HostRun>, _>(&tool_specs::PG_DUMP, DUMP_DESCRIPTION, dump)?,
        route::<DumpallArgs, WithChange<HostRun>, _>(
            &tool_specs::PG_DUMPALL_GLOBALS,
            DUMPALL_DESCRIPTION,
            dumpall_globals,
        )?,
        route::<RestoreArgs, WithChange<HostRun>, _>(
            &tool_specs::PG_RESTORE,
            RESTORE_DESCRIPTION,
            restore,
        )?,
        route::<BasebackupArgs, WithChange<HostRun>, _>(
            &tool_specs::PG_BASEBACKUP,
            BASEBACKUP_DESCRIPTION,
            basebackup,
        )?,
        route::<UpgradeCheckArgs, WithChange<HostRun>, _>(
            &tool_specs::PG_UPGRADE_CHECK,
            UPGRADE_CHECK_DESCRIPTION,
            upgrade_check,
        )?,
    ])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_program_that_cannot_refuse_a_clear_text_password_does_not_run_in_the_open() {
        for (needs_a_refusal, client_major, is_stopped) in [
            (true, Some(14), true),
            (true, Some(15), true),
            (true, None, true),
            (true, Some(16), false),
            (true, Some(19), false),
            (false, Some(14), false),
            (false, None, false),
        ] {
            assert_eq!(
                sends_what_is_asked(needs_a_refusal, client_major),
                is_stopped,
                "{needs_a_refusal} {client_major:?}"
            );
        }
        let at = |names: &[&'static str]| {
            let changed: Vec<(&str, String)> =
                names.iter().map(|name| (*name, String::new())).collect();
            SignIn::At(&changed).is_at_the_connected_server()
        };
        assert!(at(&[]) && at(&["PGUSER"]));
        assert!(!at(&["PGPORT"]) && !at(&["PGHOST", "PGUSER"]));
    }

    #[test]
    fn a_file_of_one_schema_names_the_others_that_hold_tables() {
        let named = |names: &[&str]| -> Vec<String> {
            names.iter().map(|name| (*name).to_owned()).collect()
        };
        assert_eq!(left_out_note("app", &named(&["app"])), None);
        assert_eq!(left_out_note("app", &[]), None);
        let note = left_out_note("public", &named(&["app", "audit"])).unwrap();
        assert!(note.contains("`public`, which has no table"), "{note}");
        assert!(note.contains("`app`, `audit` are not in it"), "{note}");
        let many: Vec<String> = (0..13).map(|number| format!("s{number}")).collect();
        let note = left_out_note("s0", &many).unwrap();
        assert!(note.contains(" and 2 more"), "{note}");
        assert!(!note.contains("no table"), "{note}");
    }

    #[test]
    fn a_dump_without_a_format_takes_it_from_the_file_name() {
        for (given, name, expected) in [
            (DumpFormat::Unset, "a.dump", DumpFormat::Custom),
            (DumpFormat::Unset, "a.SQL", DumpFormat::Plain),
            (DumpFormat::Tar, "a.sql", DumpFormat::Tar),
        ] {
            assert_eq!(given.or_for_file(name), expected, "{name}");
        }
    }

    #[test]
    fn a_staging_file_is_removed_when_the_run_stops_early() {
        let directory = tempfile::tempdir().unwrap();
        let first = prepared_file(directory.path(), "app.dump").unwrap();
        assert!(first.staging.exists() && !first.path.exists());
        drop(StagingGuard {
            path: Some(first.staging.clone()),
            is_directory: false,
        });
        assert!(!first.staging.exists());
    }

    #[cfg(unix)]
    #[test]
    fn a_dump_that_was_killed_does_not_block_its_name_and_a_running_one_does() {
        let directory = tempfile::tempdir().unwrap();
        let running = prepared_file(directory.path(), "app.dump").unwrap();
        let refused = prepared_file(directory.path(), "app.dump").unwrap_err();
        assert!(refused.to_string().contains("right now"), "{refused}");
        let long_ago = std::time::SystemTime::now() - Duration::from_secs(30);
        let age = |path: &Path| {
            std::fs::File::open(path)
                .unwrap()
                .set_modified(long_ago)
                .unwrap();
        };
        age(&running.staging);
        assert!(prepared_file(directory.path(), "app.dump").is_err());
        drop(running);
        assert!(prepared_file(directory.path(), "app.dump").is_ok());
        let killed = prepared_directory(directory.path(), "base").unwrap();
        std::fs::write(killed.staging.join("toc.dat"), "x").unwrap();
        age(&killed.staging.join("toc.dat"));
        age(&killed.staging);
        drop(killed);
        let again = prepared_directory(directory.path(), "base").unwrap();
        assert!(!again.staging.join("toc.dat").exists());
    }

    #[test]
    fn output_names_stay_inside_the_output_directory() {
        assert_eq!(output_name("file", " app.dump ").unwrap(), "app.dump");
        for bad in [
            "",
            ".hidden",
            "../up",
            "a/b",
            "a b",
            "a\\b",
            "..",
            "\u{0}",
            "con",
            "CON",
            "nul.dump",
            "COM1.sql",
            "trailing.",
            "x.ownpg-partial",
        ] {
            assert!(output_name("file", bad).is_err(), "{bad:?}");
        }
        assert_eq!(output_name("file", "console.dump").unwrap(), "console.dump");
        let long = "a".repeat(129);
        assert!(output_name("file", &long).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn a_restore_without_a_clear_end_has_an_unknown_outcome() {
        use std::os::unix::process::ExitStatusExt;
        let success = std::process::ExitStatus::from_raw(0);
        let failed = std::process::ExitStatus::from_raw(1 << 8);
        let signalled = std::process::ExitStatus::from_raw(9);
        let batches = DatabaseEffect::ManyTransactions;
        let atomic = DatabaseEffect::OneTransaction;
        for (effect, status, is_settled) in [
            (batches, Some(&success), true),
            (batches, Some(&failed), false),
            (batches, Some(&signalled), false),
            (batches, None, false),
            (atomic, Some(&success), true),
            (atomic, Some(&failed), true),
            (atomic, Some(&signalled), false),
            (atomic, None, false),
            (DatabaseEffect::None, None, true),
        ] {
            assert_eq!(
                effect.is_settled(status, false),
                is_settled,
                "{effect:?} {status:?}"
            );
        }
        assert!(!atomic.is_settled(Some(&failed), true));
        for line in [
            "psql:a.sql:9: server closed the connection unexpectedly",
            "pg_restore: error: could not execute query: FATAL:  terminating connection due to administrator command",
        ] {
            assert!(reports_lost_connection(line), "{line}");
        }
        assert!(!reports_lost_connection(
            "ERROR:  relation \"t\" already exists"
        ));
        let unknown = unknown_outcome(&Error::SubprocessFailed {
            program: "pg_restore".to_owned(),
            status: PROGRAM_TIMED_OUT.to_owned(),
        });
        assert!(unknown.leaves_outcome_unknown());
        assert!(unknown.to_string().contains(PROGRAM_TIMED_OUT), "{unknown}");
    }

    #[test]
    fn a_restore_never_brings_back_the_approvals_table() {
        let check = |tables: &[&str]| {
            let tables: Vec<String> = tables.iter().map(|name| (*name).to_owned()).collect();
            refuse_approvals_restore(&tables, Mode::ReadWrite)
        };
        let refused = check(&["orders", "ownpg_approvals"]).unwrap_err();
        assert_eq!(refused.id().as_str(), "statement.refused");
        assert!(refused.to_string().contains("`tables`"), "{refused}");
        check(&["orders"]).unwrap();
        check(&[]).unwrap();
    }

    #[test]
    fn a_name_is_never_read_as_a_connection_string() {
        assert_eq!(connect_to("a=b"), "--dbname=dbname='a=b'");
        assert_eq!(connect_to("it's \\"), "--dbname=dbname='it\\'s \\\\'");
    }

    #[test]
    fn the_password_line_names_the_place_it_is_for() {
        let vars = [("PGHOST", "db:1"), ("PGPORT", "5433")]
            .map(|(name, given)| (name.to_owned(), given.to_owned()));
        let lines = |changed: &[(&str, String)]| {
            password_lines(&sign_in_addresses(&vars, SignIn::At(changed)), "ann", "p:w")
        };
        assert_eq!(lines(&[]), "db\\:1:5433:*:ann:p\\:w\n");
        assert_eq!(
            lines(&[("PGHOST", "/run/pg".to_owned())]),
            "/run/pg:5433:*:ann:p\\:w\nlocalhost:5433:*:ann:p\\:w\n"
        );
        assert_eq!(
            password_lines(
                &sign_in_addresses(&vars, SignIn::AnywhereFrom(Path::new("/w"))),
                "ann",
                "x"
            ),
            "*:*:*:ann:x\n"
        );
    }

    #[test]
    fn a_plain_dump_is_read_before_psql_runs_it() {
        let folder = tempfile::tempdir().unwrap();
        let file = folder.path().join("a.sql");
        let check = |text: &str| {
            std::fs::write(&file, text).unwrap();
            check_plain_file(&file, Approvals::Refused, Mode::ReadWrite)
        };
        check("\\restrict k\nCOPY app.t (a) FROM stdin;\n\\N\tx \\! id\n\\.\nSELECT 'a \\! b';\n\\unrestrict k\n")
            .unwrap();
        for (text, part) in [
            ("\\! id\n", "psql command"),
            ("SELECT 1 \\g |sh\n", "psql command"),
            (
                "SELECT 1\nCOPY a FROM stdin;\n\\! id\n\\.\n",
                "psql command",
            ),
            ("COPY a FROM stdin;\n\\. \n'\n\\.\n\\! id\n", "psql command"),
            (
                "\u{feff}COPY a FROM stdin;\n'\n\\.\n\\! id\n",
                "psql command",
            ),
            (
                "CREATE TABLE app.ownpg_approvals (id text);\n",
                "new_database",
            ),
        ] {
            let refused = check(text).unwrap_err();
            assert_eq!(refused.id().as_str(), "statement.refused");
            assert!(refused.to_string().contains(part), "{refused}");
        }
        check_plain_file(&file, Approvals::DroppedLater, Mode::ReadWrite).unwrap();
        assert_eq!(archive_kind(&file).unwrap(), ArchiveKind::Plain);
        std::fs::write(&file, b"PGDMP\x01").unwrap();
        assert_eq!(archive_kind(&file).unwrap(), ArchiveKind::Listed);
    }

    #[test]
    fn a_listing_loses_the_approvals_and_names_the_tables_that_must_come_back() {
        let listing = ";\n; Archive created\n215; 1259 16385 TABLE app orders owner\n216; 1259 16386 TABLE app ownpg_approvals owner\n\
             3400; 0 16386 TABLE DATA app ownpg_approvals owner\n3401; 0 16385 TABLE DATA app orders owner\n";
        assert!(age_note("pg_dump (PostgreSQL) 18.7 (Homebrew)", 19).is_some());
        assert!(age_note("pg_dump (PostgreSQL) 19.0", 19).is_none());
        assert!(age_note("pg_dump (PostgreSQL) 19.0", 14).is_none());
        let public = "; Archive\n3; 2615 2200 SCHEMA - public tester\n9; 0 0 COMMENT - SCHEMA public tester\n8; 0 0 ACL - SCHEMA public tester\n7; 0 0 COMMENT - SCHEMA publicity tester\n5; 1259 1 TABLE public t o\n";
        assert_eq!(
            listing_without_the_public_schema(public),
            "; Archive\n;3; 2615 2200 SCHEMA - public tester\n;9; 0 0 COMMENT - SCHEMA public tester\n;8; 0 0 ACL - SCHEMA public tester\n7; 0 0 COMMENT - SCHEMA publicity tester\n5; 1259 1 TABLE public t o\n"
        );
        let (kept, has_left_out) = listing_without_approvals(listing);
        assert!(has_left_out);
        assert_eq!(
            listed_tables(&kept),
            [("app".to_owned(), "orders".to_owned())]
        );
        assert!(kept.contains(";3400;"), "{kept}");
        assert!(!listing_without_approvals("1; 1259 1 TABLE app a o\n").1);
    }

    #[test]
    fn a_line_of_a_restore_is_withheld_while_rules_exist() {
        let line = "CONTEXT: COPY users, line 1: \"1 alice@example.com\"";
        assert!(!shown_line(line.as_bytes(), true).contains("alice"));
        assert_eq!(shown_line(line.as_bytes(), false), line);
        for (raw, part, remedy) in [
            (
                "pg_restore: error: could not execute query: ERROR:  role \"alice\" does not exist",
                "does not exist",
                "pg_role",
            ),
            (
                "pg_restore: error: could not execute query: ERROR:  schema \"alice\" does not exist",
                "does not exist",
                "pg_schema",
            ),
            (
                "pg_restore: error: could not execute query: ERROR:  relation \"alice\" already exists",
                "already exists",
                "`new_database`",
            ),
            (
                "pg_restore: error: unsupported version (1.16) in file header of alice",
                "incompatible server version",
                "pg_bindir",
            ),
            (
                "pg_restore: error: could not write alice: No space left on device",
                "No space left",
                "Free space",
            ),
        ] {
            let shown = shown_line(raw.as_bytes(), true);
            assert!(!shown.contains("alice") && shown.contains(part), "{shown}");
            let error = Error::SubprocessFailed {
                program: "pg_restore".to_owned(),
                status: format!("code 1: {shown}"),
            };
            assert!(error.remedy().contains(remedy), "{}", error.remedy());
        }
        let unknown = shown_line(b"ERROR:  duplicate key alice", true);
        assert_eq!(unknown, WITHHELD_LINE);
        assert!(unknown.contains("dry_run"));
        assert_eq!(shown_line(b"a \xff b\r", false), "a \u{fffd} b");
    }

    #[test]
    fn compression_specs_are_checked() {
        assert_eq!(compress_spec("").unwrap(), None);
        assert_eq!(compress_spec("6").unwrap().as_deref(), Some("6"));
        assert_eq!(compress_spec("zstd:3").unwrap().as_deref(), Some("zstd:3"));
        assert_eq!(
            compress_spec("zstd:level=3,long").unwrap().as_deref(),
            Some("zstd:level=3,long")
        );
        for bad in ["bzip2", "gzip:x;y", "6 --file=/etc/x", "zstd:3 4"] {
            assert!(compress_spec(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn pgpass_values_escape_colons_and_backslashes() {
        assert_eq!(pgpass_escape("a:b\\c"), "a\\:b\\\\c");
    }

    fn settings_in(folder: &Path, variables: &[(&str, &str)]) -> Settings {
        let variables = variables
            .iter()
            .chain(&[("OWNPG_DATABASE", "app")])
            .map(|(name, given)| ((*name).to_owned(), (*given).to_owned()))
            .collect();
        let env = crate::config::Environment::new(variables, Some(folder.to_path_buf()), None);
        let paths = crate::config::AppPaths::from_base(folder.join("c"), folder.join("d"));
        crate::config::resolve(
            crate::config::FlagLayer {
                pg_bindir: Some(folder.to_path_buf()),
                ..crate::config::FlagLayer::default()
            },
            crate::config::Sources {
                env: &env,
                paths,
                keychain: None,
            },
        )
        .unwrap()
        .0
    }

    #[test]
    fn a_missing_program_is_reported_without_a_path() {
        let directory = tempfile::tempdir().unwrap();
        let settings = settings_in(directory.path(), &[]);
        assert!(find_program(&settings, "pg_dump").is_none());
    }

    #[test]
    fn a_program_reaches_the_same_address_as_the_server() {
        let directory = tempfile::tempdir().unwrap();
        let address = |variables: &[(&str, &str)], changed: &[(&str, String)]| {
            let settings = settings_in(directory.path(), variables);
            host_address(&settings.connection, SignIn::At(changed))
        };
        let both = [("PGHOST", "db.example.com"), ("PGHOSTADDR", "192.0.2.7")];
        assert_eq!(address(&both, &[]).as_deref(), Some("192.0.2.7"));
        let other_port = [("PGPORT", "5444".to_owned())];
        assert_eq!(address(&both, &other_port).as_deref(), Some("192.0.2.7"));
        let other_host = [("PGHOST", "/run/new".to_owned())];
        assert_eq!(address(&both, &other_host), None);
        assert_eq!(address(&[("PGHOST", "db.example.com")], &[]), None);
        assert_eq!(address(&[("PGHOSTADDR", "192.0.2.7")], &[]), None);
    }

    #[cfg(unix)]
    #[test]
    fn a_program_starts_in_a_folder_that_is_there() {
        let command = base_command(Path::new("/opt/pg/bin/pg_dump"));
        assert_eq!(
            command.as_std().get_current_dir(),
            Some(Path::new("/opt/pg/bin"))
        );
        assert!(whole_path(Path::new("root.crt")).is_absolute());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_program_that_must_not_stop_outlives_the_call_that_started_it() {
        let folder = tempfile::tempdir().unwrap();
        let sockets = tempfile::tempdir().unwrap();
        let socket_place = sockets.path().to_path_buf();
        let password =
            private_file_in(folder.path(), leftover_files::PASSWORD_PREFIX, "x").unwrap();
        let password_place = password.path().to_path_buf();
        let script = "echo first; sleep 1; echo second; echo third >&2";
        let command = detached_command(
            Path::new("/bin/sh"),
            &["-c".to_owned(), script.to_owned()],
            folder.path(),
        )
        .unwrap();
        let child = tied_programs::start("sh", command).await.unwrap();
        let kept = KeptForTheProgram {
            login: Some(ConnectionEnv {
                needs_a_refusal: false,
                vars: Vec::new(),
                passfile: Some(password),
            }),
            socket_folder: Some(sockets),
            noted: None,
            is_running: true,
        };
        drop(child);
        drop(kept);
        assert!(socket_place.is_dir() && password_place.is_file());
        let output = folder.path().join(leftover_files::UPGRADE_OUTPUT);
        assert!(std::fs::File::open(&output).unwrap().try_lock().is_err());
        tokio::time::sleep(Duration::from_secs(3)).await;
        assert_eq!(end_of_the_file(&output), "first\nsecond\n");
        assert_eq!(
            end_of_the_file(&folder.path().join(leftover_files::UPGRADE_ERRORS)),
            "third\n"
        );
        assert!(std::fs::File::open(&output).unwrap().try_lock().is_ok());
        std::fs::remove_dir(&socket_place).unwrap();
    }

    #[test]
    fn a_restore_names_the_schemas_that_stay_in_the_archive() {
        let listing = "; Archive\n5; 2615 1 SCHEMA - app o\n6; 1259 2 TABLE app orders o\n7; 1259 3 TABLE audit log o\n8; 1255 4 FUNCTION tools now() o\n9; 0 2 TABLE DATA app orders o\n";
        assert_eq!(
            schemas_left_in_the_archive(listing, "public"),
            ["app", "audit"]
        );
        assert_eq!(schemas_left_in_the_archive(listing, "app"), ["audit"]);
        for (schema, is_there) in [
            ("app", true),
            ("tools", true),
            ("public", false),
            ("o", false),
        ] {
            assert_eq!(holds_something_of(listing, schema), is_there, "{schema}");
        }
        let many: Vec<String> = (0..12).map(|number| format!("s{number}")).collect();
        assert!(shown_schemas(&many).ends_with("`s9` and 2 more"));
        assert_eq!(
            Restored::OneSchema("app").sentence("shop"),
            "restored the schema `app` of the archive into the database `shop`"
        );
        assert!(way_to_the_other_schemas(false).contains("`new_database`"));
        assert!(!way_to_the_other_schemas(true).contains("new_database"));
    }

    #[test]
    fn a_file_that_no_program_reads_is_named_with_the_way_on() {
        let folder = tempfile::tempdir().unwrap();
        let file = folder.path().join("a.sql");
        for (bytes, part) in [
            (&b"\x1f\x8b\x08;--"[..], "gunzip -c"),
            (&b"\x04\x22\x4d\x18;"[..], "lz4 -d -c"),
            (&b"\x28\xb5\x2f\xfd;"[..], "zstd -q -d -c"),
            (
                &b"--\n-- PostgreSQL database cluster dump\n--\n"[..],
                "psql -f",
            ),
        ] {
            std::fs::write(&file, bytes).unwrap();
            let refused = archive_kind(&file).unwrap_err();
            assert_eq!(refused.id().as_str(), "argument.invalid");
            assert!(refused.to_string().contains(part), "{refused}");
        }
        for (format, compress, is_taken) in [
            (DumpFormat::Plain, "6", false),
            (DumpFormat::Plain, "zstd:3", false),
            (DumpFormat::Plain, "none", true),
            (DumpFormat::Plain, "0", true),
            (DumpFormat::Custom, "6", true),
        ] {
            assert_eq!(
                refuse_a_packed_plain_dump(format, compress).is_ok(),
                is_taken,
                "{format:?} {compress}"
            );
        }
    }

    #[test]
    fn a_list_that_failed_keeps_the_reason() {
        let failed = |exit_code, stderr: &str, timed_out| {
            let error = listing_failure(&Captured {
                exit_code,
                stdout: String::new(),
                stderr: stderr.to_owned(),
                timed_out,
            });
            (error.to_string(), error.remedy())
        };
        let (told, _) = failed(
            Some(1),
            "pg_restore: error: input file does not appear to be a valid archive",
            false,
        );
        assert!(
            told.contains("valid archive") && told.contains("nothing was restored"),
            "{told}"
        );
        let (_, remedy) = failed(
            Some(1),
            "pg_restore: error: unsupported version (1.16) in file header",
            false,
        );
        assert!(remedy.contains("pg_bindir"), "{remedy}");
        let (told, remedy) = failed(None, "", true);
        assert!(told.contains("900 seconds"), "{told}");
        assert!(!remedy.contains("timeout_seconds"), "{remedy}");
        let (told, _) = failed(Some(0), "", false);
        assert!(told.contains("256 MB"), "{told}");
    }

    #[test]
    fn a_program_at_its_time_limit_is_told_to_get_more_time() {
        let error = tail_error(
            "pg_dump",
            &Captured {
                exit_code: None,
                stdout: String::new(),
                stderr: String::new(),
                timed_out: true,
            },
        );
        assert!(error.remedy().contains("timeout_seconds"), "{error}");
    }

    #[test]
    fn a_backup_without_wal_needs_an_archive() {
        let refused = note_of_missing_wal(Some("off")).unwrap_err();
        assert!(refused.to_string().contains("stream"), "{refused}");
        for archive_mode in [Some("on"), Some("always"), None] {
            assert!(
                note_of_missing_wal(archive_mode)
                    .unwrap()
                    .contains("archived WAL")
            );
        }
    }
}
