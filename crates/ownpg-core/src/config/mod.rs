pub mod describe;
pub mod environment;
pub mod http;
pub mod key_table;
pub mod keychain;
pub mod libpq;
pub mod presets;
pub mod profile;
pub mod programs;
mod resolve;
pub mod rule_files;
pub mod upkeep;
pub mod variables;

use std::fmt;
use std::path::PathBuf;
use std::time::Duration;

use secrecy::SecretString;
use serde::{Deserialize, Serialize};

pub use environment::Environment;
pub use http::{
    AuthMode, AuthSettings, HttpEntry, HttpFlags, HttpSettings, MCP_PATH, OauthSettings,
};
pub use resolve::{
    FlagLayer, KeychainLookup, Sources, SshTarget, Warning, ci_no_input, no_input_from_env,
    parse_ssh_target, parse_tool_groups, resolve, resolve_bind, trace_endpoint,
};

pub(crate) use resolve::bool_word;

pub const FILE_CAP_BYTES: u64 = 1_048_576;
pub const PROFILE_FORMAT: u32 = 1;
pub const DEFAULT_SCHEMA: &str = "public";
pub const DEFAULT_PORT: u16 = 5432;
pub const DEFAULT_ROW_CAP: u32 = 100;
pub const MAX_ROW_CAP: u32 = 1_000;
pub const DEFAULT_BYTE_CAP: u32 = 262_144;
pub const DEFAULT_CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
pub const DEFAULT_STATEMENT_TIMEOUT: Duration = Duration::from_secs(30);
pub const DEFAULT_LOCK_TIMEOUT: Duration = Duration::from_secs(5);
pub const DEFAULT_TRANSACTION_TIMEOUT: Duration = Duration::from_secs(300);
pub const DEFAULT_HANDLE_EXPIRY: Duration = Duration::from_secs(60);
pub const DEFAULT_CURSOR_EXPIRY: Duration = Duration::from_secs(30);

pub const DEFAULT_AUDIT_MAX_BYTES: u64 = 52_428_800;
pub const DEFAULT_AUDIT_KEEP_DAYS: u32 = 7;
pub const DEFAULT_AUDIT_KEEP_FILE_COUNT: u32 = 30;
pub const EXPIRY_HEADROOM: Duration = Duration::from_secs(5);

#[must_use]
pub fn expiry_headroom(handle_expiry: Duration) -> Duration {
    handle_expiry + EXPIRY_HEADROOM
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "kebab-case")]
pub enum Mode {
    #[serde(alias = "readonly", alias = "ro")]
    ReadOnly,
    #[serde(alias = "writeonly", alias = "wo")]
    WriteOnly,
    #[serde(alias = "readwrite", alias = "rw")]
    ReadWrite,
}

impl Mode {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::ReadOnly => "read-only",
            Self::WriteOnly => "write-only",
            Self::ReadWrite => "read-write",
        }
    }

    #[must_use]
    pub const fn allows_reads(self) -> bool {
        matches!(self, Self::ReadOnly | Self::ReadWrite)
    }

    #[must_use]
    pub const fn allows_writes(self) -> bool {
        matches!(self, Self::WriteOnly | Self::ReadWrite)
    }

    pub fn parse(text: &str) -> Option<Self> {
        match text.trim().to_ascii_lowercase().as_str() {
            "read-only" | "readonly" | "ro" => Some(Self::ReadOnly),
            "write-only" | "writeonly" | "wo" => Some(Self::WriteOnly),
            "read-write" | "readwrite" | "rw" => Some(Self::ReadWrite),
            _ => None,
        }
    }
}

impl fmt::Display for Mode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "kebab-case")]
pub enum SslMode {
    Disable,
    Allow,
    Prefer,
    Require,
    VerifyCa,
    VerifyFull,
}

impl SslMode {
    pub const ALL: [Self; 6] = [
        Self::Disable,
        Self::Allow,
        Self::Prefer,
        Self::Require,
        Self::VerifyCa,
        Self::VerifyFull,
    ];

    #[must_use]
    pub const fn at_least_require(self) -> Self {
        match self {
            Self::Disable | Self::Allow | Self::Prefer | Self::Require => Self::Require,
            Self::VerifyCa => Self::VerifyCa,
            Self::VerifyFull => Self::VerifyFull,
        }
    }

    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Disable => "disable",
            Self::Allow => "allow",
            Self::Prefer => "prefer",
            Self::Require => "require",
            Self::VerifyCa => "verify-ca",
            Self::VerifyFull => "verify-full",
        }
    }

    pub fn parse(text: &str) -> Option<Self> {
        match text.trim() {
            "disable" => Some(Self::Disable),
            "allow" => Some(Self::Allow),
            "prefer" => Some(Self::Prefer),
            "require" => Some(Self::Require),
            "verify-ca" => Some(Self::VerifyCa),
            "verify-full" => Some(Self::VerifyFull),
            _ => None,
        }
    }
}

impl fmt::Display for SslMode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "kebab-case")]
pub enum ChannelBinding {
    Disable,
    Prefer,
    Require,
}

impl ChannelBinding {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Disable => "disable",
            Self::Prefer => "prefer",
            Self::Require => "require",
        }
    }

    pub fn parse(text: &str) -> Option<Self> {
        match text.trim() {
            "disable" => Some(Self::Disable),
            "prefer" => Some(Self::Prefer),
            "require" => Some(Self::Require),
            _ => None,
        }
    }
}

impl fmt::Display for ChannelBinding {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "kebab-case")]
pub enum KeychainScope {
    File,
    Target,
}

impl KeychainScope {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::File => "file",
            Self::Target => "target",
        }
    }

    pub fn parse(text: &str) -> Option<Self> {
        match text.trim() {
            "file" => Some(Self::File),
            "target" => Some(Self::Target),
            _ => None,
        }
    }
}

impl fmt::Display for KeychainScope {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "kebab-case")]
pub enum AuditFailure {
    Continue,
    RefuseWrites,
    RefuseAll,
}

impl AuditFailure {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Continue => "continue",
            Self::RefuseWrites => "refuse-writes",
            Self::RefuseAll => "refuse-all",
        }
    }

    pub fn parse(text: &str) -> Option<Self> {
        match text.trim() {
            "continue" => Some(Self::Continue),
            "refuse-writes" => Some(Self::RefuseWrites),
            "refuse-all" => Some(Self::RefuseAll),
            _ => None,
        }
    }

    #[must_use]
    pub const fn refuses(self, is_read_only: bool) -> bool {
        match self {
            Self::Continue => false,
            Self::RefuseWrites => !is_read_only,
            Self::RefuseAll => true,
        }
    }
}

impl fmt::Display for AuditFailure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "kebab-case")]
pub enum ResultText {
    Full,
    Summary,
}

impl ResultText {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Full => "full",
            Self::Summary => "summary",
        }
    }

    pub fn parse(text: &str) -> Option<Self> {
        match text.trim() {
            "full" => Some(Self::Full),
            "summary" => Some(Self::Summary),
            _ => None,
        }
    }
}

impl fmt::Display for ResultText {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "kebab-case")]
pub enum SslNegotiation {
    Postgres,
    Direct,
}

impl SslNegotiation {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Postgres => "postgres",
            Self::Direct => "direct",
        }
    }

    pub fn parse(text: &str) -> Option<Self> {
        match text.trim() {
            "postgres" => Some(Self::Postgres),
            "direct" => Some(Self::Direct),
            _ => None,
        }
    }
}

impl fmt::Display for SslNegotiation {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "kebab-case")]
pub enum SshTransport {
    InProcess,
    System,
}

impl SshTransport {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::InProcess => "in-process",
            Self::System => "system",
        }
    }

    pub fn parse(text: &str) -> Option<Self> {
        match text.trim() {
            "in-process" | "inprocess" | "russh" => Some(Self::InProcess),
            "system" | "openssh" => Some(Self::System),
            _ => None,
        }
    }
}

impl fmt::Display for SshTransport {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

#[derive(
    Debug,
    Clone,
    Copy,
    PartialEq,
    Eq,
    Hash,
    PartialOrd,
    Ord,
    Serialize,
    Deserialize,
    schemars::JsonSchema,
)]
#[serde(rename_all = "kebab-case")]
pub enum ToolGroup {
    Write,
    Transactions,
    Ddl,
    Roles,
    Maintenance,
    Monitoring,
    Host,
}

impl ToolGroup {
    pub const ALL: [Self; 7] = [
        Self::Write,
        Self::Transactions,
        Self::Ddl,
        Self::Roles,
        Self::Maintenance,
        Self::Monitoring,
        Self::Host,
    ];

    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Write => "write",
            Self::Transactions => "transactions",
            Self::Ddl => "ddl",
            Self::Roles => "roles",
            Self::Maintenance => "maintenance",
            Self::Monitoring => "monitoring",
            Self::Host => "host",
        }
    }

    pub fn parse(text: &str) -> Option<Self> {
        match text.trim() {
            "write" => Some(Self::Write),
            "transactions" => Some(Self::Transactions),
            "ddl" => Some(Self::Ddl),
            "roles" => Some(Self::Roles),
            "maintenance" => Some(Self::Maintenance),
            "monitoring" => Some(Self::Monitoring),
            "host" => Some(Self::Host),
            _ => None,
        }
    }

    #[must_use]
    pub fn all_in(mode: Mode) -> Vec<Self> {
        Self::ALL
            .into_iter()
            .filter(|group| group.allowed_in(mode))
            .collect()
    }

    #[must_use]
    pub const fn loads_by_mode(self, mode: Mode) -> bool {
        matches!(self, Self::Write | Self::Transactions) && mode.allows_writes()
    }

    #[must_use]
    pub const fn allowed_in(self, mode: Mode) -> bool {
        match self {
            Self::Write | Self::Transactions | Self::Ddl | Self::Roles | Self::Maintenance => {
                mode.allows_writes()
            }
            Self::Monitoring => mode.allows_reads(),
            Self::Host => true,
        }
    }
}

impl fmt::Display for ToolGroup {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum Origin {
    Flag,
    Environment,
    Profile,
    Libpq,
    Preset,
}

impl Origin {
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Flag => "flag",
            Self::Environment => "environment",
            Self::Profile => "profile",
            Self::Libpq => "libpq",
            Self::Preset => "built-in default",
        }
    }
}

impl Origin {
    pub(crate) const fn is_at_least(self, other: Self) -> bool {
        self.rank() >= other.rank()
    }

    const fn rank(self) -> u8 {
        match self {
            Self::Flag => 4,
            Self::Environment => 3,
            Self::Profile => 2,
            Self::Libpq => 1,
            Self::Preset => 0,
        }
    }
}

impl fmt::Display for Origin {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.label())
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Resolved<T> {
    pub value: T,
    pub origin: Origin,
}

impl<T> Resolved<T> {
    #[must_use]
    pub const fn new(value: T, origin: Origin) -> Self {
        Self { value, origin }
    }

    #[must_use]
    pub const fn preset(value: T) -> Self {
        Self {
            value,
            origin: Origin::Preset,
        }
    }
}

#[derive(Debug, Clone)]
pub struct Secret(SecretString);

impl Secret {
    #[must_use]
    pub fn new(value: String) -> Self {
        Self(SecretString::from(value))
    }

    #[must_use]
    pub fn expose(&self) -> &str {
        use secrecy::ExposeSecret;
        self.0.expose_secret()
    }
}

impl PartialEq for Secret {
    fn eq(&self, other: &Self) -> bool {
        self.expose() == other.expose()
    }
}

impl Eq for Secret {}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PasswordSource {
    OwnVariable,
    ProfileText,
    NamedVariable,
    Keychain,
    ConnectionString,
    ServiceFile,
    LibpqVariable,
    PasswordFile(PathBuf),
}

impl fmt::Display for PasswordSource {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::OwnVariable => f.write_str("the variable OWNPG_PASSWORD"),
            Self::ProfileText => f.write_str("the `password` key of the profile"),
            Self::NamedVariable => {
                f.write_str("the variable that `password_env` of the profile names")
            }
            Self::Keychain => f.write_str("the keychain"),
            Self::ConnectionString => f.write_str("the connection string (OWNPG_DSN or `dsn`)"),
            Self::ServiceFile => f.write_str("the service file"),
            Self::LibpqVariable => f.write_str("the variable PGPASSWORD"),
            Self::PasswordFile(path) => write!(f, "the password file {}", path.display()),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConnectionSettings {
    pub dsn: Option<Resolved<Secret>>,
    pub service: Option<Resolved<String>>,
    pub host: Option<Resolved<String>>,
    pub hostaddr: Option<Resolved<String>>,
    pub port: Resolved<u16>,
    pub user: Resolved<String>,
    pub password: Option<Resolved<Secret>>,
    pub fallback_password: Option<Resolved<Secret>>,
    pub password_file: Option<PathBuf>,
    pub sslmode: Resolved<SslMode>,
    pub sslrootcert: Option<Resolved<PathBuf>>,
    pub sslcert: Option<Resolved<PathBuf>>,
    pub sslkey: Option<Resolved<PathBuf>>,
    pub channel_binding: Resolved<ChannelBinding>,
    pub ssl_negotiation: Resolved<SslNegotiation>,
    pub connect_timeout: Resolved<Duration>,
    pub application_name: Resolved<String>,
    pub options: Option<Resolved<String>>,
    pub pooled: Resolved<Option<bool>>,
}

impl ConnectionSettings {
    fn read_password_file(&mut self, database: &str) -> crate::error::Result<()> {
        let Some(path) = &self.password_file else {
            return Ok(());
        };
        let outcome = libpq::password_from_file(
            path,
            self.host.as_ref().map(|host| host.value.as_str()),
            self.hostaddr.as_ref().map(|address| address.value.as_str()),
            self.port.value,
            database,
            &self.user.value,
        )?;
        self.password = match outcome {
            libpq::PasswordFileOutcome::Found(secret) => Some(Resolved::new(secret, Origin::Libpq)),
            _ => None,
        };
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LimitSettings {
    pub statement_timeout: Resolved<Duration>,
    pub lock_timeout: Resolved<Duration>,
    pub transaction_timeout: Resolved<Duration>,
    pub handle_expiry: Resolved<Duration>,
    pub cursor_expiry: Resolved<Duration>,
    pub row_cap: Resolved<u32>,
    pub byte_cap: Resolved<u32>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SshSettings {
    pub host: Resolved<String>,
    pub port: Resolved<u16>,
    pub user: Option<Resolved<String>>,
    pub key_file: Option<Resolved<PathBuf>>,
    pub agent: Resolved<bool>,
    pub password: Option<Resolved<Secret>>,
    pub trust_new_host: Resolved<bool>,
    pub transport: Resolved<SshTransport>,
    pub jump: Resolved<Vec<String>>,
    pub known_hosts: Option<Resolved<PathBuf>>,
    pub config_file: Option<Resolved<PathBuf>>,
    pub connect_timeout: Resolved<Duration>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AuditSettings {
    pub enabled: Resolved<bool>,
    pub path: Option<Resolved<PathBuf>>,
    pub max_bytes: Resolved<u64>,
    pub keep_file_count: Resolved<u32>,
    pub keep_days: Resolved<u32>,
    pub on_failure: Resolved<AuditFailure>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AppPaths {
    pub config_dir: PathBuf,
    pub data_dir: PathBuf,
    pub log_dir: PathBuf,
    pub config_file: PathBuf,
}

const PROFILES_FILE: &str = "profiles.toml";

#[must_use]
pub fn shell_word(text: &str) -> String {
    let is_plain = |character: char| {
        character.is_ascii_alphanumeric() || matches!(character, '/' | '.' | '_' | '-' | ':' | '@')
    };
    if !text.is_empty() && text.chars().all(is_plain) {
        text.to_owned()
    } else {
        format!("'{}'", text.replace('\'', r"'\''"))
    }
}

impl AppPaths {
    #[must_use]
    pub fn command(&self, words: &str) -> String {
        if self.config_file == self.config_dir.join(PROFILES_FILE) {
            format!("ownpg {words}")
        } else {
            format!(
                "ownpg {words} --config {}",
                shell_word(&self.config_file.display().to_string())
            )
        }
    }

    #[must_use]
    pub fn from_base(config_dir: PathBuf, data_dir: PathBuf) -> Self {
        let config_file = config_dir.join(PROFILES_FILE);
        let log_dir = data_dir.join("logs");
        Self {
            config_dir,
            data_dir,
            log_dir,
            config_file,
        }
    }

    #[must_use]
    pub fn with_config_file(mut self, config_file: PathBuf) -> Self {
        self.config_file = config_file;
        self
    }

    #[must_use]
    pub fn with_log_dir(mut self, log_dir: PathBuf) -> Self {
        self.log_dir = log_dir;
        self
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Settings {
    pub profile: Option<Resolved<String>>,
    pub mode: Resolved<Mode>,
    pub database: Resolved<String>,
    pub schema: Resolved<String>,
    pub connection: ConnectionSettings,
    pub password_source: Option<PasswordSource>,
    pub limits: LimitSettings,
    pub strict_role: Resolved<bool>,
    pub tools: Resolved<Vec<ToolGroup>>,
    pub allow_masking_changes: Resolved<bool>,
    pub require_migration_approval: Resolved<bool>,
    pub result_text: Resolved<ResultText>,
    pub ssh: Option<SshSettings>,
    pub keychain_scope: Resolved<KeychainScope>,
    pub audit: AuditSettings,
    pub pg_bindir: Option<Resolved<PathBuf>>,
    pub output_dir: Option<Resolved<PathBuf>>,
    pub no_input: Resolved<bool>,
    pub http: HttpSettings,
    pub patroni: PatroniSettings,
    pub paths: AppPaths,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PatroniSettings {
    pub url: Option<Resolved<String>>,
    pub token: Option<Resolved<Secret>>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Reach<'a> {
    pub schema: &'a str,
    pub is_limit: bool,
}

impl<'a> Reach<'a> {
    #[must_use]
    pub const fn limited_to(schema: &'a str) -> Self {
        Self {
            schema,
            is_limit: true,
        }
    }

    #[must_use]
    pub fn admits(&self, schema: &str) -> bool {
        !self.is_limit
            || schema == self.schema
            || crate::classify::CATALOG_SCHEMAS.contains(&schema)
    }
}

fn folder_name(text: &str) -> String {
    use std::fmt::Write as _;
    let mut name = String::with_capacity(text.len());
    for byte in text.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-') {
            name.push(char::from(byte));
        } else {
            let _ = write!(name, "%{byte:02x}");
        }
    }
    name
}

pub const OUTPUT_FOLDER: &str = "output";

impl Settings {
    #[must_use]
    pub fn reach(&self) -> Reach<'_> {
        Reach {
            schema: &self.schema.value,
            is_limit: self.schema.origin != Origin::Preset,
        }
    }

    #[must_use]
    pub fn for_schema(&self, schema: &str) -> Self {
        let mut settings = self.clone();
        settings.schema.value = schema.to_owned();
        settings
    }

    pub fn for_database(&self, database: &str) -> crate::error::Result<Self> {
        let mut settings = self.clone();
        settings.database.value = database.to_owned();
        settings.connection.read_password_file(database)?;
        if settings.has_own_output_dir() {
            settings.output_dir = Some(Resolved::preset(settings.own_output_dir()));
        }
        Ok(settings)
    }

    #[must_use]
    pub fn server_label(&self) -> String {
        let connection = &self.connection;
        let host = connection
            .host
            .as_ref()
            .or(connection.hostaddr.as_ref())
            .map_or("local", |host| host.value.as_str());
        format!("{}_{}", folder_name(host), connection.port.value)
    }

    #[must_use]
    pub fn own_output_dir(&self) -> PathBuf {
        self.own_output_dir_at(&self.server_label())
    }

    fn own_output_dir_at(&self, server: &str) -> PathBuf {
        self.paths
            .data_dir
            .join(OUTPUT_FOLDER)
            .join(server)
            .join(folder_name(&self.database.value))
    }

    #[must_use]
    pub(crate) fn has_own_output_dir(&self) -> bool {
        self.output_dir
            .as_ref()
            .is_some_and(|directory| directory.origin == Origin::Preset)
    }

    #[must_use]
    pub(crate) fn output_dir_of_server(&self, identity: &str) -> PathBuf {
        self.own_output_dir_at(&format!("{}_{identity}", self.server_label()))
    }

    #[must_use]
    pub(crate) fn output_dirs_at_this_address(&self) -> Vec<PathBuf> {
        let label = self.server_label();
        let is_of_the_address = |name: &str| {
            name == label
                || name
                    .strip_prefix(&label)
                    .and_then(|rest| rest.strip_prefix('_'))
                    .is_some_and(|identity| {
                        identity.len() > 5 && identity.bytes().all(|byte| byte.is_ascii_digit())
                    })
        };
        let mut folders: Vec<PathBuf> = std::fs::read_dir(self.paths.data_dir.join(OUTPUT_FOLDER))
            .into_iter()
            .flatten()
            .filter_map(std::result::Result::ok)
            .map(|directory_entry| directory_entry.file_name().to_string_lossy().into_owned())
            .filter(|name| is_of_the_address(name))
            .map(|name| self.own_output_dir_at(&name))
            .filter(|folder| folder.is_dir())
            .collect();
        folders.sort();
        folders
    }

    #[must_use]
    pub fn loaded_groups(&self) -> Vec<ToolGroup> {
        let mode = self.mode.value;
        let mut groups: Vec<ToolGroup> = ToolGroup::ALL
            .into_iter()
            .filter(|group| group.loads_by_mode(mode))
            .collect();
        for group in &self.tools.value {
            if group.allowed_in(mode) && !groups.contains(group) {
                groups.push(*group);
            }
        }
        groups.sort_unstable();
        groups
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_server_side_idle_timeout_sits_five_seconds_past_the_handle_expiry() {
        assert_eq!(
            expiry_headroom(Duration::from_secs(60)),
            Duration::from_secs(65)
        );
    }

    #[test]
    fn a_mode_parses_its_documented_spellings() {
        assert_eq!(Mode::parse("read-only"), Some(Mode::ReadOnly));
        assert_eq!(Mode::parse("rw"), Some(Mode::ReadWrite));
        assert_eq!(Mode::parse("write-only"), Some(Mode::WriteOnly));
        assert_eq!(Mode::parse("all"), None);
        assert_eq!(Mode::parse(" Read-Only "), Some(Mode::ReadOnly));
        for (spelling, mode) in [
            ("\"readonly\"", Mode::ReadOnly),
            ("\"ro\"", Mode::ReadOnly),
            ("\"writeonly\"", Mode::WriteOnly),
            ("\"rw\"", Mode::ReadWrite),
            ("\"read-write\"", Mode::ReadWrite),
        ] {
            assert_eq!(serde_json::from_str::<Mode>(spelling).unwrap(), mode);
            assert_eq!(Mode::parse(spelling.trim_matches('"')), Some(mode));
        }
        assert_eq!(
            serde_json::to_string(&Mode::ReadOnly).unwrap(),
            "\"read-only\""
        );
        assert!(Mode::ReadOnly.allows_reads());
        assert!(!Mode::ReadOnly.allows_writes());
        assert!(!Mode::WriteOnly.allows_reads());
        assert!(Mode::ReadWrite.allows_writes());
    }

    #[test]
    fn write_groups_load_in_every_writing_mode_and_each_group_fits_its_modes() {
        assert!(ToolGroup::Write.loads_by_mode(Mode::ReadWrite));
        assert!(ToolGroup::Transactions.loads_by_mode(Mode::WriteOnly));
        assert!(!ToolGroup::Write.loads_by_mode(Mode::ReadOnly));
        assert!(!ToolGroup::Ddl.loads_by_mode(Mode::ReadWrite));
        assert!(ToolGroup::Ddl.allowed_in(Mode::ReadWrite));
        assert!(!ToolGroup::Ddl.allowed_in(Mode::ReadOnly));
        assert!(ToolGroup::Monitoring.allowed_in(Mode::ReadOnly));
        assert!(!ToolGroup::Monitoring.allowed_in(Mode::WriteOnly));
        assert!(ToolGroup::Host.allowed_in(Mode::ReadOnly));
    }

    #[test]
    fn a_secret_never_prints_its_value() {
        let secret = Secret::new("hunter2".to_owned());
        let shown = format!("{secret:?}");
        assert!(!shown.contains("hunter2"), "{shown}");
        assert_eq!(secret.expose(), "hunter2");
    }

    #[test]
    fn the_config_file_sits_in_the_config_dir_unless_overridden() {
        let paths = AppPaths::from_base("/c".into(), "/d".into());
        assert_eq!(paths.config_file, PathBuf::from("/c/profiles.toml"));
        assert_eq!(paths.command("doctor"), "ownpg doctor");
        let moved = paths.with_config_file("/elsewhere/my p.toml".into());
        assert_eq!(moved.config_file, PathBuf::from("/elsewhere/my p.toml"));
        assert_eq!(
            moved.command("doctor -p local"),
            "ownpg doctor -p local --config '/elsewhere/my p.toml'"
        );
    }

    #[test]
    fn a_shell_word_is_quoted_only_when_it_has_to_be() {
        assert_eq!(shell_word("/home/sam/a-b.toml"), "/home/sam/a-b.toml");
        assert_eq!(shell_word("/home/sam o'neil/a"), r"'/home/sam o'\''neil/a'");
        assert_eq!(shell_word("$(id)"), "'$(id)'");
        assert_eq!(shell_word(""), "''");
    }
}
