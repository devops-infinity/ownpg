use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::{Duration, Instant};

use futures_util::future::BoxFuture;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncBufReadExt, BufReader};

use super::approvals::APPROVALS_TABLE;
use super::confirm::Verdict;
use super::ddl::{Toggle, parse_integer, scoped_name};
use super::{AuditFacts, Call, Outcome, Route, ToolFailure, ToolOutput, route};
use crate::audit::Decision;
use crate::classify::{Classification, StatementClass};
use crate::config::programs::find_program;
use crate::config::{Mode, Settings};
use crate::connect::{Endpoint, Via};
use crate::error::{Error, Result};
use crate::hash::sha256_hex;
use crate::render::{append_indented_lines, quote_identifier};
use crate::shape::UNTRUSTED_NOTICE;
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
pub const VERSION_TIMEOUT: Duration = Duration::from_secs(5);

const DUMP_DESCRIPTION: &str = "Run pg_dump on the host against the connected database, pinned to the scoped schema, and write the archive into the configured output_dir with mode 0600. Choose the plain, custom, directory, or tar format, restrict it to named tables, and dump only the data or only the definitions. Progress comes from the program's own verbose output when the client sends a progress token. The password never reaches the command line.";
const DUMPALL_DESCRIPTION: &str = "Run pg_dumpall --globals-only on the host to dump roles and tablespaces (no database contents) into the configured output_dir with mode 0600. Role password hashes are left out unless no_role_passwords is false. The maintenance connection uses the connected database.";
const RESTORE_DESCRIPTION: &str = "Run pg_restore on the host to load a custom, directory, or tar archive from the configured output_dir into the connected database, pinned to the scoped schema. It runs as one transaction by default, so a failed restore leaves the database untouched; parallel jobs or transaction_size switch that off and stop at the first error instead. clean drops the objects first (skipping ones that do not exist yet) and needs confirm or a confirmation prompt. An archive that would bring back the ownpg_approvals table is refused: name the other tables in tables. A restore that starts and ends without a clear answer reports commit.outcome_unknown, because part of it may be committed. Runs only in a write mode.";
const BASEBACKUP_DESCRIPTION: &str = "Run pg_basebackup on the host to take a physical copy of the whole cluster into a new directory under the configured output_dir (mode 0700). The connected role needs the REPLICATION attribute. Progress comes from the program's own progress output when the client sends a progress token.";
const UPGRADE_CHECK_DESCRIPTION: &str = "Run pg_upgrade --check on the host to test whether the old cluster can be upgraded to the new binaries without changing anything. Both data directories and the old binary directory must be absolute paths on this host; the new binary directory defaults to the one that holds pg_upgrade. pg_upgrade 15 and later write their logs to pg_upgrade_output.d inside the new data directory and remove them when the check passes; earlier versions write them to the configured output_dir, where the check runs.";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, JsonSchema)]
pub struct HostProgram {
    pub name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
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
    "PGSYSCONFDIR",
    "PGLOCALEDIR",
    "PGSSLNEGOTIATION",
    "PGSSLSNI",
    "PGSSLCERTMODE",
    "PGSSLCRL",
    "PGSSLCRLDIR",
    "PGGSSENCMODE",
    "PGREQUIREPEER",
    "PGTARGETSESSIONATTRS",
];

fn base_command(program: &Path) -> tokio::process::Command {
    let mut command = tokio::process::Command::new(program);
    command.env_clear();
    for key in FORWARDED_ENVIRONMENT {
        if let Some(variable_value) = std::env::var_os(key) {
            command.env(key, variable_value);
        }
    }
    command.stdin(Stdio::null());
    command.kill_on_drop(true);
    command
}

const CAPTURE_BYTE_CAP: usize = 4 * 1024 * 1024;
const LISTING_TIMEOUT: Duration = Duration::from_secs(120);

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
    let settings = call.settings();
    let Some(path) = find_program(settings, program) else {
        return Err(Error::HostBinaryMissing {
            name: program.to_owned(),
        });
    };
    let environment = connection_env(call).await?;
    let mut command = base_command(&path);
    for (key, variable_value) in &environment.vars {
        command.env(key, variable_value);
    }
    for argument in arguments {
        command.arg(argument);
    }
    command.stdout(Stdio::piped());
    command.stderr(Stdio::piped());
    command.kill_on_drop(true);
    let mut child = command.spawn().map_err(|error| Error::SubprocessFailed {
        program: program.to_owned(),
        status: error.to_string(),
    })?;
    let stdout_pipe = child.stdout.take();
    let stderr_pipe = child.stderr.take();
    let collect = async {
        let (stdout, stderr) = tokio::join!(
            async {
                match stdout_pipe {
                    Some(pipe) => read_capped(pipe).await,
                    None => Ok(Vec::new()),
                }
            },
            async {
                match stderr_pipe {
                    Some(pipe) => read_capped(pipe).await,
                    None => Ok(Vec::new()),
                }
            },
        );
        let status = child.wait().await?;
        Ok::<_, std::io::Error>((status, stdout?, stderr?))
    };
    match tokio::time::timeout(timeout, collect).await {
        Ok(Ok((status, stdout, stderr))) => Ok(Captured {
            exit_code: status.code(),
            stdout: String::from_utf8_lossy(&stdout).into_owned(),
            stderr: String::from_utf8_lossy(&stderr).into_owned(),
            timed_out: false,
        }),
        Ok(Err(error)) => Err(Error::SubprocessFailed {
            program: program.to_owned(),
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

async fn read_capped<R>(mut reader: R) -> std::io::Result<Vec<u8>>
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
        let room = CAPTURE_BYTE_CAP.saturating_sub(kept.len());
        if let Some(part) = chunk.get(..read.min(room)) {
            kept.extend_from_slice(part);
        }
    }
    Ok(kept)
}

pub async fn program_report(settings: &Settings) -> Vec<HostProgram> {
    let mut report_lines = Vec::new();
    for name in PROGRAMS {
        let Some(path) = find_program(settings, name) else {
            report_lines.push(HostProgram {
                name: name.to_owned(),
                path: None,
                version: None,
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
            version,
        });
    }
    report_lines
}

struct ConnectionEnv {
    vars: Vec<(String, String)>,
    _passfile: Option<tempfile::NamedTempFile>,
}

fn pgpass_escape(password: &str) -> String {
    password.replace('\\', "\\\\").replace(':', "\\:")
}

async fn connection_env(call: &Call) -> Result<ConnectionEnv> {
    let settings = call.settings();
    let details = call.engine().details().await;
    let endpoint = match (details.via, details.endpoint) {
        (Via::Ssh, _) | (_, None) => {
            return Err(Error::ConfigInvalid {
                setting: "ssh".to_owned(),
                value: details.target,
                detail: "host programs cannot use the in-process SSH tunnel; connect directly, or run the program on the far host".to_owned(),
            });
        }
        (_, Some(endpoint)) => endpoint,
    };
    let connection = &settings.connection;
    let mut vars = Vec::new();
    match endpoint {
        Endpoint::Socket { directory, port } => {
            vars.push(("PGHOST".to_owned(), directory.display().to_string()));
            vars.push(("PGPORT".to_owned(), port.to_string()));
        }
        Endpoint::Tcp { host, port } => {
            vars.push(("PGHOST".to_owned(), host));
            vars.push(("PGPORT".to_owned(), port.to_string()));
            vars.push((
                "PGSSLMODE".to_owned(),
                connection.sslmode.value.as_str().to_owned(),
            ));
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
                    vars.push((key.to_owned(), path.value.display().to_string()));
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
        sweep_stale_passfiles(&settings.paths.data_dir);
        let mut file = tempfile::Builder::new()
            .prefix(PASSFILE_PREFIX)
            .tempfile_in(&settings.paths.data_dir)
            .map_err(|error| Error::ConfigUnwritable {
                path: settings.paths.data_dir.clone(),
                source: error,
            })?;
        restrict_mode(file.path(), 0o600)?;
        std::io::Write::write_all(
            &mut file,
            format!(
                "*:*:*:{}:{}\n",
                pgpass_escape(&details.user),
                pgpass_escape(password.value.expose())
            )
            .as_bytes(),
        )
        .map_err(|error| Error::ConfigUnwritable {
            path: file.path().to_path_buf(),
            source: error,
        })?;
        vars.push(("PGPASSFILE".to_owned(), file.path().display().to_string()));
        passfile = Some(file);
    } else {
        vars.push(("PGPASSFILE".to_owned(), String::new()));
    }
    Ok(ConnectionEnv {
        vars,
        _passfile: passfile,
    })
}

const PASSFILE_PREFIX: &str = "ownpg-pgpass-";
const STALE_PASSFILE_AGE: Duration = Duration::from_secs(86_400);

pub fn sweep_stale_passfiles(data_dir: &Path) {
    let Ok(directory_entries) = std::fs::read_dir(data_dir) else {
        return;
    };
    for directory_entry in directory_entries.filter_map(|candidate| candidate.ok()) {
        let name = directory_entry.file_name();
        if !name.to_string_lossy().starts_with(PASSFILE_PREFIX) {
            continue;
        }
        let stale = directory_entry
            .metadata()
            .and_then(|meta| meta.modified())
            .ok()
            .and_then(|modified| modified.elapsed().ok())
            .is_some_and(|age| age >= STALE_PASSFILE_AGE);
        if stale && let Err(error) = std::fs::remove_file(directory_entry.path()) {
            tracing::debug!(%error, "a stale password file could not be removed");
        }
    }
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

pub(crate) fn output_dir(call: &Call) -> Result<PathBuf> {
    let Some(directory) = &call.settings().output_dir else {
        return Err(Error::ConfigInvalid {
            setting: "output_dir".to_owned(),
            value: String::new(),
            detail: "no directory is configured for dump and backup files".to_owned(),
        });
    };
    let path = &directory.value;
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
                "other users can write into the directory (mode {mode:o}); dumps go only into a directory that other users cannot change"
            ),
        });
    }
    sweep_stale_partials(path);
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

pub(crate) fn prepared_file(directory: &Path, name: &str) -> Result<(PathBuf, PathBuf)> {
    let path = directory.join(name);
    refuse_existing(&path)?;
    let staging = staging_path(directory, name);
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
    Ok((path, staging))
}

pub(crate) fn prepared_directory(directory: &Path, name: &str) -> Result<(PathBuf, PathBuf)> {
    let path = directory.join(name);
    refuse_existing(&path)?;
    let staging = staging_path(directory, name);
    std::fs::create_dir(&staging).map_err(|error| Error::ConfigUnwritable {
        path: staging.clone(),
        source: error,
    })?;
    restrict_mode(&staging, 0o700)?;
    Ok((path, staging))
}

pub(crate) fn existing_input(directory: &Path, name: &str) -> Result<PathBuf> {
    let path = directory.join(name);
    let metadata = std::fs::symlink_metadata(&path).map_err(|_| Error::ArgumentInvalid {
        argument: "file".to_owned(),
        detail: format!("{} does not exist inside output_dir", path.display()),
    })?;
    if metadata.file_type().is_symlink() {
        return Err(Error::ArgumentInvalid {
            argument: "file".to_owned(),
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

const STALE_PARTIAL_AGE: Duration = Duration::from_secs(90_000);

fn sweep_stale_partials(directory: &Path) {
    let Ok(directory_entries) = std::fs::read_dir(directory) else {
        return;
    };
    for directory_entry in directory_entries.filter_map(std::result::Result::ok) {
        if !directory_entry
            .file_name()
            .to_string_lossy()
            .ends_with(PARTIAL_SUFFIX)
        {
            continue;
        }
        let Ok(metadata) = std::fs::symlink_metadata(directory_entry.path()) else {
            continue;
        };
        let stale = metadata
            .modified()
            .ok()
            .and_then(|modified| modified.elapsed().ok())
            .is_some_and(|age| age >= STALE_PARTIAL_AGE);
        if stale && !metadata.file_type().is_symlink() {
            tracing::info!(path = %directory_entry.path().display(), "removing a partial output left by an earlier run");
            discard_staging(&directory_entry.path(), metadata.is_dir());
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

fn absolute_directory(argument: &str, directory_text: &str) -> Result<PathBuf> {
    let path = PathBuf::from(directory_text.trim());
    if !path.is_absolute() || !path.is_dir() {
        return Err(Error::ArgumentInvalid {
            argument: argument.to_owned(),
            detail: "an absolute path to an existing directory on this host is required".to_owned(),
        });
    }
    Ok(path)
}

fn private_bindir(argument: &str, path: PathBuf) -> Result<PathBuf> {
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
    OneTransaction,
    ManyTransactions,
}

impl DatabaseEffect {
    fn is_settled(self, status: Option<&std::process::ExitStatus>) -> bool {
        match self {
            Self::None => true,
            Self::OneTransaction => status.is_some_and(|status| status.code().is_some()),
            Self::ManyTransactions => status.is_some_and(std::process::ExitStatus::success),
        }
    }
}

struct Job {
    tool: &'static str,
    program: &'static str,
    arguments: Vec<String>,
    output: Option<PathBuf>,
    staging: Option<PathBuf>,
    is_output_directory: bool,
    cwd: Option<PathBuf>,
    dry_run: bool,
    confirm: bool,
    destructive_reason: Option<String>,
    timeout_seconds: u64,
    effect: DatabaseEffect,
}

fn synthetic_classification(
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
        named_schemas: Vec::new(),
        routine_bodies: Vec::new(),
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
}

fn shown_line(line: String, is_withheld: bool) -> String {
    if is_withheld {
        "(withheld: masking rules are set, and a line of pg_restore can hold row values)".to_owned()
    } else {
        line
    }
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
    let mut out_reader = stdout.map(|pipe| BufReader::new(pipe).lines());
    let mut stderr_reader = stderr.map(|pipe| BufReader::new(pipe).lines());
    let deadline = tokio::time::sleep(Duration::from_secs(timeout_seconds.clamp(1, 86_400)));
    tokio::pin!(deadline);
    let status = loop {
        tokio::select! {
            line = async {
                match out_reader.as_mut() {
                    Some(reader) => reader.next_line().await,
                    None => std::future::pending().await,
                }
            } => match line {
                Ok(Some(line)) => push_tail(&mut stdout_lines, shown_line(line, is_output_withheld)),
                _ => out_reader = None,
            },
            line = async {
                match stderr_reader.as_mut() {
                    Some(reader) => reader.next_line().await,
                    None => std::future::pending().await,
                }
            } => match line {
                Ok(Some(line)) => {
                    let line = shown_line(line, is_output_withheld);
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
                let _ = child.kill().await;
                break Err(Error::SubprocessFailed {
                    program: program.to_owned(),
                    status: "killed after the client cancelled the request".to_owned(),
                });
            }
            () = &mut deadline => {
                let _ = child.kill().await;
                break Err(Error::SubprocessFailed {
                    program: program.to_owned(),
                    status: format!("killed after {timeout_seconds} seconds"),
                });
            }
        }
    };
    Supervised {
        status,
        stdout_tail: stdout_lines,
        stderr_tail: stderr_lines,
    }
}

fn settle_staging(job: &Job, has_succeeded: bool) -> Result<()> {
    let Some(staging) = &job.staging else {
        return Ok(());
    };
    if has_succeeded {
        if let (Some(output), Err(error)) = (
            &job.output,
            std::fs::rename(staging, job.output.as_deref().unwrap_or(staging)),
        ) {
            discard_staging(staging, job.is_output_directory);
            return Err(Error::ConfigUnwritable {
                path: output.clone(),
                source: error,
            });
        }
    } else {
        discard_staging(staging, job.is_output_directory);
    }
    Ok(())
}

fn subprocess_failure(
    program: &str,
    status: &std::process::ExitStatus,
    stderr_lines: &VecDeque<String>,
) -> Error {
    let last = stderr_lines
        .iter()
        .rev()
        .find(|line| !line.trim().is_empty())
        .cloned()
        .unwrap_or_default();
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

fn unknown_outcome(failure: &Error) -> Error {
    Error::CommitOutcomeUnknown {
        operation: match failure {
            Error::SubprocessFailed { program, status } => format!("{program} ({status})"),
            other => other.to_string(),
        },
    }
}

async fn output_measurements(job: &Job) -> (Option<u64>, Option<String>) {
    let output_bytes = job.output.as_ref().and_then(|path| {
        if job.is_output_directory {
            directory_size(path)
        } else {
            std::fs::metadata(path).ok().map(|meta| meta.len())
        }
    });
    let output_sha256 = match job.output.clone().filter(|_| !job.is_output_directory) {
        Some(file) => tokio::task::spawn_blocking(move || file_sha256(&file))
            .await
            .ok()
            .flatten(),
        None => None,
    };
    (output_bytes, output_sha256)
}

async fn run_program(call: &Call, job: Job) -> Outcome {
    let _staging = StagingGuard {
        path: job.staging.clone(),
        is_directory: job.is_output_directory,
    };
    let Some(path) = find_program(call.settings(), job.program) else {
        return Err(Error::HostBinaryMissing {
            name: job.program.to_owned(),
        }
        .into());
    };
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
    let is_output_withheld = job.effect != DatabaseEffect::None
        && !super::masking::read_rules(&call.settings().paths.data_dir)?.is_empty();
    let env = connection_env(call)
        .await
        .map_err(|error| ToolFailure::from(error).with_facts(facts.clone()))?;
    let mut command = configured_command(&path, &job, &env);
    let started = Instant::now();
    let mut child = command.spawn().map_err(|error| {
        ToolFailure::from(Error::SubprocessFailed {
            program: job.program.to_owned(),
            status: format!("could not start: {error}"),
        })
        .with_facts(facts.clone())
    })?;
    let supervised = supervise_child(
        &mut child,
        job.program,
        call,
        job.timeout_seconds,
        is_output_withheld,
    )
    .await;
    drop(env);
    let duration_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
    let has_succeeded = supervised
        .status
        .as_ref()
        .is_ok_and(std::process::ExitStatus::success);
    if let Err(error) = settle_staging(&job, has_succeeded) {
        return Err(ToolFailure::from(error).with_facts(facts));
    }
    let is_settled = job.effect.is_settled(supervised.status.as_ref().ok());
    let status = match supervised.status {
        Ok(status) if status.success() => Ok(status),
        Ok(status) => Err(subprocess_failure(
            job.program,
            &status,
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
    Plain,
    Custom,
    Directory,
    Tar,
}

impl DumpFormat {
    const fn format_value(self) -> &'static str {
        match self {
            Self::Plain => "plain",
            Self::Custom => "custom",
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
    pub format: DumpFormat,
    #[serde(default)]
    #[schemars(
        description = "Tables in the scoped schema to include; empty dumps the whole schema."
    )]
    pub tables: Vec<String>,
    #[serde(default)]
    #[schemars(description = "Tables in the scoped schema to leave out.")]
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

pub fn dump(call: Call, args: DumpArgs) -> BoxFuture<'static, Outcome> {
    Box::pin(async move {
        super::masking::refuse_when_rules_exist(&call, "pg_dump")?;
        if args.data_only && args.schema_only {
            return Err(Error::ArgumentInvalid {
                argument: "data_only".to_owned(),
                detail: "data_only and schema_only cannot both be set".to_owned(),
            }
            .into());
        }
        let directory = output_dir(&call)?;
        let name = output_name("file", &args.file)?;
        let settings = call.settings();
        let mut arguments = vec![
            format!("--dbname={}", settings.database.value),
            format!("--schema={}", quote_identifier(&settings.schema.value)),
            format!("--format={}", args.format.format_value()),
            "--no-password".to_owned(),
        ];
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
            arguments.push(format!("--compress={compress}"));
        }
        if let Some(jobs) = parse_integer("jobs", &args.jobs)? {
            if args.format != DumpFormat::Directory {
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
        let (output, staging) = if args.dry_run {
            (directory.join(&name), None)
        } else if args.format == DumpFormat::Directory {
            let (output, staging) = prepared_directory(&directory, &name)?;
            (output, Some(staging))
        } else {
            let (output, staging) = prepared_file(&directory, &name)?;
            (output, Some(staging))
        };
        arguments.push(format!(
            "--file={}",
            staging.as_deref().unwrap_or(&output).display()
        ));
        run_program(
            &call,
            Job {
                tool: "pg_dump",
                program: "pg_dump",
                arguments,
                output: Some(output),
                staging,
                is_output_directory: args.format == DumpFormat::Directory,
                cwd: None,
                dry_run: args.dry_run,
                confirm: true,
                destructive_reason: None,
                timeout_seconds: args.timeout_seconds,
                effect: DatabaseEffect::None,
            },
        )
        .await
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
        super::masking::refuse_when_rules_exist(&call, "pg_dumpall_globals")?;
        let directory = output_dir(&call)?;
        let name = output_name("file", &args.file)?;
        let settings = call.settings();
        let mut arguments = vec![
            "--globals-only".to_owned(),
            format!("--database={}", settings.database.value),
            "--no-password".to_owned(),
        ];
        if args.no_role_passwords {
            arguments.push("--no-role-passwords".to_owned());
        }
        if call.progress.is_some() {
            arguments.push("--verbose".to_owned());
        }
        let (output, staging) = if args.dry_run {
            (directory.join(&name), None)
        } else {
            let (output, staging) = prepared_file(&directory, &name)?;
            (output, Some(staging))
        };
        arguments.push(format!(
            "--file={}",
            staging.as_deref().unwrap_or(&output).display()
        ));
        run_program(
            &call,
            Job {
                tool: "pg_dumpall_globals",
                program: "pg_dumpall",
                arguments,
                output: Some(output),
                staging,
                is_output_directory: false,
                cwd: None,
                dry_run: args.dry_run,
                confirm: true,
                destructive_reason: None,
                timeout_seconds: args.timeout_seconds,
                effect: DatabaseEffect::None,
            },
        )
        .await
    })
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct RestoreArgs {
    #[schemars(description = "Archive file or directory name inside output_dir.")]
    pub file: String,
    #[serde(default)]
    #[schemars(description = "Tables to restore; empty restores everything in the scoped schema.")]
    pub tables: Vec<String>,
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

fn refuse_approvals_restore(
    schema: &str,
    tables: &[String],
    listing: &str,
    mode: Mode,
) -> Result<()> {
    let entry = format!(" {schema} {APPROVALS_TABLE} ");
    let is_named = tables.iter().any(|table| table == APPROVALS_TABLE);
    let is_listed = tables.is_empty()
        && listing
            .lines()
            .any(|line| !line.starts_with(';') && line.contains(&entry));
    if !is_named && !is_listed {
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

async fn archive_listing(call: &Call, archive: &Path) -> Result<String> {
    let arguments = [
        "--list".to_owned(),
        "--".to_owned(),
        archive.display().to_string(),
    ];
    let captured = capture_program(call, "pg_restore", &arguments, LISTING_TIMEOUT).await?;
    if captured.exit_code == Some(0) && captured.stdout.len() < CAPTURE_BYTE_CAP {
        return Ok(captured.stdout);
    }
    Err(Error::SubprocessFailed {
        program: "pg_restore --list".to_owned(),
        status: "no complete list of what the archive holds, so nothing was restored".to_owned(),
    })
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
        let directory = output_dir(&call)?;
        let name = output_name("file", &args.file)?;
        let existing = existing_input(&directory, &name)?;
        let settings = call.settings();
        let mut arguments = vec![
            format!("--dbname={}", settings.database.value),
            format!("--schema={}", settings.schema.value),
            "--no-password".to_owned(),
        ];
        let mut tables = Vec::new();
        for table in &args.tables {
            tables.push(scoped_name(&call, "tables", table)?.name);
        }
        arguments.extend(tables.iter().map(|table| format!("--table={table}")));
        let listing = if args.dry_run || !tables.is_empty() {
            String::new()
        } else {
            archive_listing(&call, &existing).await?
        };
        refuse_approvals_restore(
            &settings.schema.value,
            &tables,
            &listing,
            settings.mode.value,
        )?;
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
        run_program(
            &call,
            Job {
                tool: "pg_restore",
                program: "pg_restore",
                arguments,
                output: None,
                staging: None,
                is_output_directory: false,
                cwd: None,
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
        .await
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
    Spread,
    Fast,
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

pub fn basebackup(call: Call, args: BasebackupArgs) -> BoxFuture<'static, Outcome> {
    Box::pin(async move {
        super::masking::refuse_when_rules_exist(&call, "pg_basebackup")?;
        let directory = output_dir(&call)?;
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
        let (output, staging) = if args.dry_run {
            (directory.join(&name), None)
        } else {
            let (output, staging) = prepared_directory(&directory, &name)?;
            (output, Some(staging))
        };
        arguments.push(format!(
            "--pgdata={}",
            staging.as_deref().unwrap_or(&output).display()
        ));
        run_program(
            &call,
            Job {
                tool: "pg_basebackup",
                program: "pg_basebackup",
                arguments,
                output: Some(output),
                staging,
                is_output_directory: true,
                cwd: None,
                dry_run: args.dry_run,
                confirm: true,
                destructive_reason: None,
                timeout_seconds: args.timeout_seconds,
                effect: DatabaseEffect::None,
            },
        )
        .await
    })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Deserialize, Serialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum TransferMethod {
    #[default]
    Copy,
    Link,
    Clone,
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

pub fn upgrade_check(call: Call, args: UpgradeCheckArgs) -> BoxFuture<'static, Outcome> {
    Box::pin(async move {
        let directory = output_dir(&call)?;
        let old_bindir = private_bindir(
            "old_bindir",
            absolute_directory("old_bindir", &args.old_bindir)?,
        )?;
        let old_datadir = absolute_directory("old_datadir", &args.old_datadir)?;
        let new_datadir = absolute_directory("new_datadir", &args.new_datadir)?;
        let new_bindir = if args.new_bindir.trim().is_empty() {
            find_program(call.settings(), "pg_upgrade")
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
        let details = call.engine().details().await;
        let mut arguments = vec![
            "--check".to_owned(),
            format!("--old-bindir={}", old_bindir.display()),
            format!("--new-bindir={}", new_bindir.display()),
            format!("--old-datadir={}", old_datadir.display()),
            format!("--new-datadir={}", new_datadir.display()),
            format!("--username={}", details.user),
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
                    }
                    .into());
                }
                arguments.push(format!("{flag_name}={port}"));
            }
        }
        match args.method {
            TransferMethod::Copy => {}
            TransferMethod::Link => arguments.push("--link".to_owned()),
            TransferMethod::Clone => arguments.push("--clone".to_owned()),
        }
        if let Some(jobs) = parse_integer("jobs", &args.jobs)? {
            arguments.push(format!("--jobs={}", jobs.clamp(1, 64)));
        }
        if call.progress.is_some() {
            arguments.push("--verbose".to_owned());
        }
        run_program(
            &call,
            Job {
                tool: "pg_upgrade_check",
                program: "pg_upgrade",
                arguments,
                output: None,
                staging: None,
                is_output_directory: false,
                cwd: Some(directory),
                dry_run: args.dry_run,
                confirm: true,
                destructive_reason: None,
                timeout_seconds: args.timeout_seconds,
                effect: DatabaseEffect::None,
            },
        )
        .await
    })
}

pub fn routes() -> Result<Vec<Route>> {
    Ok(vec![
        route::<DumpArgs, HostRun, _>(&tool_specs::PG_DUMP, DUMP_DESCRIPTION, dump)?,
        route::<DumpallArgs, HostRun, _>(
            &tool_specs::PG_DUMPALL_GLOBALS,
            DUMPALL_DESCRIPTION,
            dumpall_globals,
        )?,
        route::<RestoreArgs, HostRun, _>(&tool_specs::PG_RESTORE, RESTORE_DESCRIPTION, restore)?,
        route::<BasebackupArgs, HostRun, _>(
            &tool_specs::PG_BASEBACKUP,
            BASEBACKUP_DESCRIPTION,
            basebackup,
        )?,
        route::<UpgradeCheckArgs, HostRun, _>(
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
    fn a_staging_file_is_removed_when_the_run_stops_early() {
        let directory = tempfile::tempdir().unwrap();
        let (output, staging) = prepared_file(directory.path(), "app.dump").unwrap();
        assert!(staging.exists());
        drop(StagingGuard {
            path: Some(staging.clone()),
            is_directory: false,
        });
        assert!(!staging.exists());
        let (_, again) = prepared_file(directory.path(), "app.dump").unwrap();
        assert_eq!(again, staging);
        assert!(!output.exists());
    }

    #[test]
    fn only_old_partial_outputs_are_swept() {
        let directory = tempfile::tempdir().unwrap();
        let old_file = directory.path().join(format!("old.dump{PARTIAL_SUFFIX}"));
        let old_directory = directory.path().join(format!("base{PARTIAL_SUFFIX}"));
        let fresh = directory.path().join(format!("fresh.dump{PARTIAL_SUFFIX}"));
        let finished = directory.path().join("done.dump");
        std::fs::write(&old_file, "x").unwrap();
        std::fs::create_dir(&old_directory).unwrap();
        std::fs::write(old_directory.join("part"), "x").unwrap();
        std::fs::write(&fresh, "x").unwrap();
        std::fs::write(&finished, "x").unwrap();
        let long_ago = std::time::SystemTime::now() - STALE_PARTIAL_AGE - Duration::from_secs(60);
        for path in [&old_file, &finished] {
            std::fs::File::options()
                .write(true)
                .open(path)
                .unwrap()
                .set_modified(long_ago)
                .unwrap();
        }
        std::fs::File::open(&old_directory)
            .unwrap()
            .set_modified(long_ago)
            .unwrap();
        sweep_stale_partials(directory.path());
        assert!(!old_file.exists());
        assert!(!old_directory.exists());
        assert!(fresh.exists());
        assert!(finished.exists());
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
                effect.is_settled(status),
                is_settled,
                "{effect:?} {status:?}"
            );
        }
        let unknown = unknown_outcome(&Error::SubprocessFailed {
            program: "pg_restore".to_owned(),
            status: "killed after 1 seconds".to_owned(),
        });
        assert!(unknown.leaves_outcome_unknown());
        assert!(
            unknown.to_string().contains("killed after 1 seconds"),
            "{unknown}"
        );
    }

    #[test]
    fn a_restore_never_brings_back_the_approvals_table() {
        let listing = ";\n; Archive created at 2026-12-22\n;  app ownpg_approvals \n\
             215; 1259 16385 TABLE app orders owner\n\
             216; 1259 16386 TABLE app ownpg_approvals owner\n";
        let without = "215; 1259 16385 TABLE app orders owner\n; app ownpg_approvals x\n";
        let check = |tables: &[&str], listing: &str| {
            let tables: Vec<String> = tables.iter().map(|name| (*name).to_owned()).collect();
            refuse_approvals_restore("app", &tables, listing, Mode::ReadWrite)
        };
        for (tables, listing) in [(&["orders", "ownpg_approvals"][..], ""), (&[][..], listing)] {
            let refused = check(tables, listing).unwrap_err();
            assert_eq!(refused.id().as_str(), "statement.refused");
            assert!(refused.to_string().contains("`tables`"), "{refused}");
        }
        check(&["orders"], listing).unwrap();
        check(&[], without).unwrap();
    }

    #[test]
    fn a_line_of_a_restore_is_withheld_while_rules_exist() {
        let line = "CONTEXT: COPY users, line 1: \"1 alice@example.com\"";
        assert!(!shown_line(line.to_owned(), true).contains("alice"));
        assert_eq!(shown_line(line.to_owned(), false), line);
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

    #[test]
    fn a_missing_program_is_reported_without_a_path() {
        let directory = tempfile::tempdir().unwrap();
        let env = crate::config::Environment::new(
            std::collections::BTreeMap::from([("OWNPG_DATABASE".to_owned(), "app".to_owned())]),
            Some(directory.path().to_path_buf()),
            None,
        );
        let paths = crate::config::AppPaths::from_base(
            directory.path().join("c"),
            directory.path().join("d"),
        );
        let (settings, _) = crate::config::resolve(
            crate::config::FlagLayer {
                pg_bindir: Some(directory.path().to_path_buf()),
                ..crate::config::FlagLayer::default()
            },
            crate::config::Sources {
                env: &env,
                paths,
                keychain: None,
            },
        )
        .unwrap();
        assert!(find_program(&settings, "pg_dump").is_none());
        assert!(is_output_dir_missing(&settings));
    }

    fn is_output_dir_missing(settings: &Settings) -> bool {
        settings.output_dir.is_none()
    }
}
