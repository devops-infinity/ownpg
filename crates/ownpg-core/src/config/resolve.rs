use std::path::PathBuf;
use std::time::Duration;

use super::KeychainScope;
use super::environment::{Environment, REMOVED_REQUEST_LIMIT_VARIABLE};
use super::keychain::{self, Target};
use super::libpq::{self, LibpqLayer, PasswordFileOutcome};
use super::presets;
use super::profile::{ProfileEntry, ProfileFile};
use super::variables::{
    EMPTY_ACCESS_VARIABLE, UNKNOWN_ACCESS_VARIABLE, UNKNOWN_VARIABLE, empty_access_variables,
    unknown_variables,
};
use super::{
    AppPaths, AuditFailure, AuditSettings, ChannelBinding, ConnectionSettings,
    DEFAULT_AUDIT_KEEP_DAYS, DEFAULT_AUDIT_KEEP_FILE_COUNT, DEFAULT_AUDIT_MAX_BYTES,
    DEFAULT_BYTE_CAP, DEFAULT_CONNECT_TIMEOUT, DEFAULT_CURSOR_EXPIRY, DEFAULT_HANDLE_EXPIRY,
    DEFAULT_LOCK_TIMEOUT, DEFAULT_PORT, DEFAULT_ROW_CAP, DEFAULT_SCHEMA, DEFAULT_STATEMENT_TIMEOUT,
    DEFAULT_TRANSACTION_TIMEOUT, LimitSettings, MAX_ROW_CAP, Mode, Origin, PatroniSettings,
    Resolved, ResultText, Secret, Settings, SshSettings, SshTransport, SslMode, SslNegotiation,
    ToolGroup,
};
use crate::error::{Error, Result};

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FlagLayer {
    pub profile: Option<String>,
    pub mode: Option<Mode>,
    pub database: Option<String>,
    pub schema: Option<String>,
    pub host: Option<String>,
    pub port: Option<u16>,
    pub user: Option<String>,
    pub sslmode: Option<SslMode>,
    pub sslrootcert: Option<PathBuf>,
    pub tools: Option<Vec<ToolGroup>>,
    pub strict_role: Option<bool>,
    pub ssh: Option<String>,
    pub ssh_transport: Option<SshTransport>,
    pub ssh_trust_new_host: Option<bool>,
    pub no_input: Option<bool>,
    pub audit: Option<bool>,
    pub audit_path: Option<PathBuf>,
    pub pg_bindir: Option<PathBuf>,
    pub output_dir: Option<PathBuf>,
    pub http: super::http::HttpFlags,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Warning {
    pub code: &'static str,
    pub message: String,
}

impl Warning {
    #[must_use]
    pub fn is_about_an_ignored_setting(&self) -> bool {
        matches!(
            self.code,
            "hostaddr_ignored"
                | "keychain_entry_missing"
                | "libpq_setting_ignored"
                | "password_file_ignored"
                | "removed_setting_ignored"
                | "variable_unreadable"
                | UNKNOWN_VARIABLE
        )
    }

    #[must_use]
    pub fn is_about_ignored_access(&self) -> bool {
        matches!(self.code, UNKNOWN_ACCESS_VARIABLE | EMPTY_ACCESS_VARIABLE)
    }
}

pub type KeychainLookup<'a> = &'a dyn Fn(&str) -> Result<Option<String>>;

pub struct Sources<'a> {
    pub env: &'a Environment,
    pub paths: AppPaths,
    pub keychain: Option<KeychainLookup<'a>>,
}

impl std::fmt::Debug for Sources<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Sources")
            .field("env", self.env)
            .field("paths", &self.paths)
            .field("keychain", &self.keychain.is_some())
            .finish()
    }
}

struct Pick<T> {
    flag: Option<T>,
    env: Option<T>,
    profile: Option<T>,
    libpq: Option<T>,
}

impl<T> Pick<T> {
    const fn new(flag_value: Option<T>, env: Option<T>, profile: Option<T>) -> Self {
        Self {
            flag: flag_value,
            env,
            profile,
            libpq: None,
        }
    }

    fn with_libpq(mut self, libpq: Option<T>) -> Self {
        self.libpq = libpq;
        self
    }

    fn resolve(self) -> Option<Resolved<T>> {
        if let Some(value) = self.flag {
            return Some(Resolved::new(value, Origin::Flag));
        }
        if let Some(value) = self.env {
            return Some(Resolved::new(value, Origin::Environment));
        }
        if let Some(value) = self.profile {
            return Some(Resolved::new(value, Origin::Profile));
        }
        self.libpq
            .map(|libpq_value| Resolved::new(libpq_value, Origin::Libpq))
    }

    fn or_preset(self, preset: T) -> Resolved<T> {
        self.resolve().unwrap_or_else(|| Resolved::preset(preset))
    }
}

pub(crate) fn invalid(setting: &str, setting_value: &str, detail: &str) -> Error {
    Error::ConfigInvalid {
        setting: setting.to_owned(),
        value: setting_value.to_owned(),
        detail: detail.to_owned(),
    }
}

pub(crate) fn env_bool(env: &Environment, name: &str) -> Result<Option<bool>> {
    let Some(raw) = env.var(name) else {
        return Ok(None);
    };
    bool_word(raw).map(Some).ok_or_else(|| {
        invalid(
            name,
            &raw.trim().to_ascii_lowercase(),
            "expected true or false",
        )
    })
}

pub(crate) fn bool_word(text: &str) -> Option<bool> {
    match text.trim().to_ascii_lowercase().as_str() {
        "1" | "true" | "yes" | "on" => Some(true),
        "0" | "false" | "no" | "off" => Some(false),
        _ => None,
    }
}

pub(crate) fn env_u64(env: &Environment, name: &str) -> Result<Option<u64>> {
    let Some(raw) = env.var(name) else {
        return Ok(None);
    };
    raw.trim()
        .parse::<u64>()
        .map(Some)
        .map_err(|_| invalid(name, raw, "expected a whole number"))
}

pub fn no_input_from_env(env: &Environment) -> Result<Option<bool>> {
    Ok(env_bool(env, "OWNPG_NO_INPUT")?.or(ci_no_input(env)))
}

#[must_use]
pub fn ci_no_input(env: &Environment) -> Option<bool> {
    let raw = env.var("CI")?;
    let lowered = raw.trim().to_ascii_lowercase();
    (!matches!(lowered.as_str(), "0" | "false" | "no" | "off")).then_some(true)
}

pub(crate) fn env_u32(env: &Environment, name: &str) -> Result<Option<u32>> {
    let Some(raw) = env.var(name) else {
        return Ok(None);
    };
    raw.trim().parse::<u32>().map(Some).map_err(|_| {
        invalid(
            name,
            raw,
            &format!("expected a whole number of at most {}", u32::MAX),
        )
    })
}

fn env_parsed<T>(
    env: &Environment,
    name: &str,
    parse: fn(&str) -> Option<T>,
    accepted: &str,
) -> Result<Option<T>> {
    let Some(raw) = env.var(name) else {
        return Ok(None);
    };
    parse(raw).map(Some).ok_or_else(|| Error::ConfigInvalid {
        setting: name.to_owned(),
        value: raw.to_owned(),
        detail: format!("expected {accepted}"),
    })
}

fn env_path(env: &Environment, name: &str) -> Option<PathBuf> {
    env.var(name).map(PathBuf::from)
}

pub fn parse_tool_groups(text: &str) -> Result<Vec<ToolGroup>> {
    let mut groups = Vec::new();
    for part in text
        .split(',')
        .map(str::trim)
        .filter(|part| !part.is_empty())
    {
        let group = ToolGroup::parse(part).ok_or_else(|| Error::ConfigInvalid {
            setting: "tool group".to_owned(),
            value: part.to_owned(),
            detail: "expected write, transactions, ddl, roles, maintenance, monitoring, or host"
                .to_owned(),
        })?;
        if !groups.contains(&group) {
            groups.push(group);
        }
    }
    Ok(groups)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SshTarget {
    pub user: Option<String>,
    pub host: String,
    pub port: Option<u16>,
}

pub fn parse_ssh_target(text: &str) -> Result<SshTarget> {
    let shown = match text.rsplit_once('@') {
        Some((login, place)) if login.contains(':') => {
            format!("***@{place}")
        }
        _ => text.to_owned(),
    };
    let invalid = |detail: &str| Error::ConfigInvalid {
        setting: "ssh".to_owned(),
        value: shown.clone(),
        detail: detail.to_owned(),
    };
    let text = text.trim();
    let (user, rest) = match text.rsplit_once('@') {
        Some((user, rest)) => (Some(user.to_owned()), rest),
        None => (None, text),
    };
    let (host, port) = if let Some(inner) = rest.strip_prefix('[') {
        let (host, tail) = inner
            .split_once(']')
            .ok_or_else(|| invalid("an IPv6 host needs a closing bracket"))?;
        (host.to_owned(), tail.strip_prefix(':'))
    } else {
        match rest.rsplit_once(':') {
            Some((host, port)) if !host.contains(':') => (host.to_owned(), Some(port)),
            _ => (rest.to_owned(), None),
        }
    };
    if host.is_empty() {
        return Err(invalid("expected `user@host`, `host`, or `user@host:port`"));
    }
    let port = match port {
        Some(port) => Some(
            port.parse::<u16>()
                .ok()
                .filter(|port| *port != 0)
                .ok_or_else(|| invalid("the port must be a number from 1 to 65535"))?,
        ),
        None => None,
    };
    Ok(SshTarget { user, host, port })
}

fn seconds(raw_seconds: Option<u64>) -> Option<Duration> {
    raw_seconds.map(Duration::from_secs)
}

fn selected_profile(
    flag_text: Option<&str>,
    sources: &Sources<'_>,
) -> Result<(Option<Resolved<String>>, ProfileEntry)> {
    let named = Pick::new(
        flag_text.map(str::to_owned),
        sources.env.var("OWNPG_PROFILE").map(str::to_owned),
        None,
    )
    .resolve();
    let name = named.as_ref().map(|named| &named.value);
    let file = ProfileFile::load(&sources.paths.config_file)?;
    let profile = match (name, &file) {
        (Some(name), Some(file)) => file.profile(name, &sources.paths.config_file)?.clone(),
        (Some(name), None) => {
            return Err(Error::ProfileUnknown {
                name: name.clone(),
                path: sources.paths.config_file.clone(),
                known_names: Vec::new(),
            });
        }
        (None, _) => ProfileEntry::default(),
    };
    Ok((named, profile))
}

#[must_use]
pub fn trace_endpoint(profile: Option<&str>, sources: &Sources<'_>) -> Option<String> {
    let from_profile = || {
        selected_profile(profile, sources)
            .ok()?
            .1
            .http?
            .otel_endpoint
    };
    super::http::otel_endpoint(sources.env).or_else(from_profile)
}

pub fn resolve_bind(flag_layer: &FlagLayer, sources: &Sources<'_>) -> Result<std::net::SocketAddr> {
    let (_, profile) = selected_profile(flag_layer.profile.as_deref(), sources)?;
    Ok(super::http::pick_bind(
        flag_layer.http.bind.as_deref(),
        sources.env,
        profile
            .http
            .as_ref()
            .and_then(|profile_entry| profile_entry.bind.as_deref()),
    )?
    .value)
}

struct ConnectionValues {
    mode: Resolved<Mode>,
    database: Resolved<String>,
    schema: Resolved<String>,
    host: Option<Resolved<String>>,
    hostaddr: Option<Resolved<String>>,
    port: Resolved<u16>,
    user: Resolved<String>,
}

struct TlsValues {
    sslmode: Resolved<SslMode>,
    sslrootcert: Option<Resolved<PathBuf>>,
    sslcert: Option<Resolved<PathBuf>>,
    sslkey: Option<Resolved<PathBuf>>,
    channel_binding: Resolved<ChannelBinding>,
    ssl_negotiation: Resolved<SslNegotiation>,
}

struct PathValues {
    no_input: Resolved<bool>,
    pg_bindir: Option<Resolved<PathBuf>>,
    output_dir: Option<Resolved<PathBuf>>,
}

pub fn resolve(flag_layer: FlagLayer, sources: Sources<'_>) -> Result<(Settings, Vec<Warning>)> {
    let env = sources.env;
    let mut warnings = Vec::new();

    let (profile_name, profile) = selected_profile(flag_layer.profile.as_deref(), &sources)?;

    let env_layer = LibpqLayer::from_environment(env)?;
    let service_name = Pick::new(None, None, profile.service.clone())
        .with_libpq(env_layer.service.clone())
        .resolve();
    let service_layer = match &service_name {
        Some(service) => libpq::service_section(env, &service.value)?.unwrap_or_default(),
        None => LibpqLayer::default(),
    };
    let dsn_text = Pick::new(
        None,
        env.var("OWNPG_DSN").map(str::to_owned),
        profile.dsn.clone(),
    )
    .resolve();
    let dsn_layer = match &dsn_text {
        Some(dsn) => libpq::parse_dsn(&dsn.value)?,
        None => LibpqLayer::default(),
    };
    let libpq_layer = dsn_layer.over(service_layer.over(env_layer));

    let ConnectionValues {
        mode,
        database,
        schema,
        host,
        hostaddr,
        port,
        user,
    } = resolve_connection(&flag_layer, env, &profile, &libpq_layer)?;

    if profile.password.is_some() && env.var("OWNPG_PASSWORD").is_none() {
        warnings.push(Warning {
            code: "profile_password_plaintext",
            message:
                "the profile file stores this password in plain text; run `ownpg config set-password` to move it to the platform keychain instead"
                    .to_owned(),
        });
    }
    let keychain_scope = Pick::new(
        None,
        env_parsed(
            env,
            "OWNPG_KEYCHAIN_SCOPE",
            KeychainScope::parse,
            "file or target",
        )?,
        profile.keychain_scope,
    )
    .or_preset(KeychainScope::File);
    let result_text = Pick::new(
        None,
        env_parsed(
            env,
            "OWNPG_RESULT_TEXT",
            ResultText::parse,
            "full or summary",
        )?,
        profile.result_text,
    )
    .or_preset(ResultText::Full);
    let mut ssh = resolve_ssh(&flag_layer, env, &profile)?;
    if let (Some(Resolved { value: name, .. }), Some(ssh_settings)) = (&profile_name, ssh.as_mut())
        && ssh_settings.password.is_none()
        && profile
            .ssh
            .as_ref()
            .and_then(|profile_entry| profile_entry.passphrase_keychain)
            == Some(true)
        && let Some(lookup) = sources.keychain
    {
        let account = keychain::ssh_secret_account(
            keychain_scope.value,
            &sources.paths.config_file,
            ssh_settings,
        );
        match lookup(&account)? {
            Some(value) => {
                ssh_settings.password = Some(Resolved::new(Secret::new(value), Origin::Profile));
            }
            None => warnings.push(missing_keychain_entry(
                name,
                &account,
                "ssh.passphrase_keychain",
                "set-ssh-passphrase",
            )),
        }
    }
    let mut password = Pick::new(
        None,
        env.var("OWNPG_PASSWORD")
            .map(|secret_text| Secret::new(secret_text.to_owned())),
        profile.password.clone().map(Secret::new),
    )
    .resolve();
    if password.is_none()
        && let Some(variable) = &profile.password_env
    {
        password = env
            .var(variable)
            .map(|secret_text| Resolved::new(Secret::new(secret_text.to_owned()), Origin::Profile));
    }
    if password.is_none()
        && profile.password_keychain == Some(true)
        && let (Some(Resolved { value: name, .. }), Some(lookup)) =
            (&profile_name, sources.keychain)
    {
        let account = keychain::password_account(
            keychain_scope.value,
            &sources.paths.config_file,
            Target {
                user: &user.value,
                host: host.as_ref().map(|host| host.value.as_str()),
                hostaddr: hostaddr.as_ref().map(|address| address.value.as_str()),
                port: port.value,
            },
            ssh.as_ref(),
        );
        match lookup(&account)? {
            Some(value) => password = Some(Resolved::new(Secret::new(value), Origin::Profile)),
            None => warnings.push(missing_keychain_entry(
                name,
                &account,
                "password_keychain",
                "set-password",
            )),
        }
    }
    if password.is_none() {
        password = libpq_layer
            .password
            .clone()
            .map(|libpq_value| Resolved::new(libpq_value, Origin::Libpq));
    }
    let password_file = libpq::password_file_path(env, libpq_layer.passfile.as_deref());
    let mut is_from_password_file = false;
    if password.is_none()
        && let Some(path) = &password_file
    {
        match libpq::password_from_file(
            path,
            host.as_ref().map(|host| host.value.as_str()),
            hostaddr.as_ref().map(|address| address.value.as_str()),
            port.value,
            &database.value,
            &user.value,
        )? {
            PasswordFileOutcome::Found(secret) => {
                password = Some(Resolved::new(secret, Origin::Libpq));
                is_from_password_file = true;
            }
            PasswordFileOutcome::IgnoredPermissions { path, mode } => warnings.push(Warning {
                code: "password_file_ignored",
                message: format!(
                    "password file ignored: permissions ({} has mode {mode:o}; run chmod 600 on it)",
                    path.display()
                ),
            }),
            PasswordFileOutcome::NoMatch | PasswordFileOutcome::Missing => {}
        }
    }
    let can_read_password_file = password.is_none() || is_from_password_file;
    let is_using_fallback = user.origin == Origin::Preset
        && host.is_none()
        && hostaddr.is_none()
        && ssh.is_none()
        && user.value != presets::FALLBACK_TCP_USER;
    let fallback_password = if !is_using_fallback {
        None
    } else if password.is_some() && !is_from_password_file {
        password.clone()
    } else {
        match &password_file {
            Some(path) => match libpq::password_from_file(
                path,
                Some(presets::FALLBACK_TCP_HOST),
                None,
                port.value,
                &database.value,
                presets::FALLBACK_TCP_USER,
            )? {
                PasswordFileOutcome::Found(secret) => Some(Resolved::new(secret, Origin::Libpq)),
                _ => None,
            },
            None => None,
        }
    };

    let TlsValues {
        sslmode,
        sslrootcert,
        sslcert,
        sslkey,
        channel_binding,
        ssl_negotiation,
    } = resolve_tls(&flag_layer, env, &profile, &libpq_layer)?;
    for keyword in &libpq_layer.ignored_keys {
        warnings.push(Warning {
            code: "libpq_setting_ignored",
            message: format!("the libpq setting `{keyword}` has no effect in OwnPG and is ignored"),
        });
    }
    warnings.extend(removed_request_limit(env, &profile));
    warnings.extend(unknown_variables(env));
    warnings.extend(empty_access_variables(env));
    if let (Some(address), Some(host)) = (&hostaddr, &host)
        && address.value.parse::<std::net::IpAddr>().is_err()
    {
        warnings.push(Warning {
            code: "hostaddr_ignored",
            message: format!(
                "hostaddr `{}` is no IP address, so the name `{}` is looked up instead",
                address.value, host.value
            ),
        });
    }
    for name in env.unreadable_variables() {
        warnings.push(Warning {
            code: "variable_unreadable",
            message: format!(
                "the variable {name} holds bytes that are no UTF-8 text, so it does not count"
            ),
        });
    }
    let connect_timeout = Pick::new(
        None,
        seconds(env_u64(env, "OWNPG_CONNECT_TIMEOUT")?),
        seconds(profile.connect_timeout_seconds),
    )
    .with_libpq(libpq_layer.connect_timeout)
    .or_preset(DEFAULT_CONNECT_TIMEOUT);
    let application_name = Pick::new(None, None, profile.application_name.clone())
        .with_libpq(libpq_layer.application_name.clone())
        .or_preset(format!("ownpg/{}", crate::VERSION));
    let options = Pick::new(None, None, profile.options.clone())
        .with_libpq(libpq_layer.options.clone())
        .resolve();
    let pooled = Pick::new(None, env_bool(env, "OWNPG_POOLED")?, profile.pooled)
        .resolve()
        .map_or(Resolved::preset(None), |profile_value| {
            Resolved::new(Some(profile_value.value), profile_value.origin)
        });

    let limits = resolve_limits(env, &profile)?;

    let strict_role = Pick::new(
        flag_layer.strict_role,
        env_bool(env, "OWNPG_STRICT_ROLE")?,
        profile.strict_role,
    )
    .or_preset(flag_layer.http.enabled);

    let allow_masking_changes = Pick::new(
        None,
        env_bool(env, "OWNPG_ALLOW_MASKING_CHANGES")?,
        profile.allow_masking_changes,
    )
    .or_preset(true);
    let require_migration_approval = Pick::new(
        None,
        env_bool(env, "OWNPG_REQUIRE_MIGRATION_APPROVAL")?,
        profile.require_migration_approval,
    )
    .or_preset(false);

    let tools = Pick::new(
        flag_layer.tools.clone(),
        env.var("OWNPG_TOOLS").map(parse_tool_groups).transpose()?,
        profile.tools.clone(),
    )
    .or_preset(ToolGroup::all_in(mode.value));
    for group in &tools.value {
        if !group.allowed_in(mode.value) {
            return Err(Error::ConfigInvalid {
                setting: "tool group".to_owned(),
                value: group.to_string(),
                detail: format!(
                    "the `{group}` group is not available in {} mode",
                    mode.value
                ),
            });
        }
    }

    if cfg!(windows)
        && (profile.password.is_some()
            || profile.sslkey.is_some()
            || profile
                .ssh
                .as_ref()
                .is_some_and(|ssh| ssh.key_file.is_some())
            || profile
                .http
                .as_ref()
                .is_some_and(|http| http.tokens_file.is_some() || http.state_key_file.is_some()))
    {
        warnings.push(Warning {
            code: "permissions_unchecked",
            message: "file permissions are not checked on Windows; keep the profile and token files under your own user profile directory".to_owned(),
        });
    }
    let audit = resolve_audit(&flag_layer, env, &profile)?;

    let PathValues {
        no_input,
        pg_bindir,
        output_dir,
    } = resolve_paths(&flag_layer, env, &profile)?;

    for (name, path) in [
        ("pg_bindir", pg_bindir.as_ref()),
        ("audit_path", audit.path.as_ref()),
        ("output_dir", output_dir.as_ref()),
    ] {
        if let Some(path) = path
            && !path.value.is_absolute()
        {
            return Err(Error::ConfigInvalid {
                setting: name.to_owned(),
                value: path.value.display().to_string(),
                detail: "an absolute path is required; a relative path would depend on the directory the client started the server in".to_owned(),
            });
        }
    }
    let http = super::http::resolve_http(&flag_layer.http, env, profile.http.as_ref(), mode.value)?;
    let mut settings = Settings {
        profile: profile_name,
        mode,
        database,
        schema,
        connection: ConnectionSettings {
            dsn: dsn_text.map(|dsn| Resolved::new(Secret::new(dsn.value), dsn.origin)),
            service: service_name,
            host,
            hostaddr,
            port,
            user,
            password,
            fallback_password,
            password_file: password_file.filter(|_| can_read_password_file),
            sslmode,
            sslrootcert,
            sslcert,
            sslkey,
            channel_binding,
            ssl_negotiation,
            connect_timeout,
            application_name,
            options,
            pooled,
        },
        limits,
        strict_role,
        tools,
        allow_masking_changes,
        require_migration_approval,
        result_text,
        ssh,
        keychain_scope,
        audit,
        pg_bindir,
        output_dir,
        no_input,
        http,
        patroni: PatroniSettings {
            url: env
                .var("OWNPG_PATRONI_URL")
                .map(|url| Resolved::new(url.trim().to_owned(), Origin::Environment)),
            token: env.var("OWNPG_PATRONI_TOKEN").map(|token| {
                Resolved::new(Secret::new(token.trim().to_owned()), Origin::Environment)
            }),
        },
        paths: sources.paths,
    };
    if settings.output_dir.is_none() {
        settings.output_dir = Some(Resolved::preset(settings.own_output_dir()));
    }
    Ok((settings, warnings))
}

fn resolve_connection(
    flag_layer: &FlagLayer,
    env: &Environment,
    profile: &ProfileEntry,
    libpq_layer: &LibpqLayer,
) -> Result<ConnectionValues> {
    let mode = Pick::new(
        flag_layer.mode,
        env_parsed(
            env,
            "OWNPG_MODE",
            Mode::parse,
            "read-only, write-only, or read-write",
        )?,
        profile.mode,
    )
    .or_preset(Mode::ReadWrite);

    let database = Pick::new(
        flag_layer.database.clone(),
        env.var("OWNPG_DATABASE").map(str::to_owned),
        profile.database.clone(),
    )
    .with_libpq(libpq_layer.dbname.clone())
    .resolve()
    .ok_or(Error::DatabaseMissing)?;

    let schema = Pick::new(
        flag_layer.schema.clone(),
        env.var("OWNPG_SCHEMA").map(str::to_owned),
        profile.schema.clone(),
    )
    .or_preset(DEFAULT_SCHEMA.to_owned());

    let host = Pick::new(
        flag_layer.host.clone(),
        env.var("OWNPG_HOST").map(str::to_owned),
        profile.host.clone(),
    )
    .with_libpq(libpq_layer.host.clone())
    .resolve();
    let hostaddr = Pick::new(None, None, profile.hostaddr.clone())
        .with_libpq(libpq_layer.hostaddr.clone())
        .resolve();
    let port = Pick::new(
        flag_layer.port,
        env_u64(env, "OWNPG_PORT")?
            .map(|raw_port| {
                u16::try_from(raw_port)
                    .ok()
                    .filter(|port| *port != 0)
                    .ok_or_else(|| Error::ConfigInvalid {
                        setting: "OWNPG_PORT".to_owned(),
                        value: raw_port.to_string(),
                        detail: "expected a number from 1 to 65535".to_owned(),
                    })
            })
            .transpose()?,
        profile.port,
    )
    .with_libpq(libpq_layer.port)
    .or_preset(DEFAULT_PORT);
    let user = Pick::new(
        flag_layer.user.clone(),
        env.var("OWNPG_USER").map(str::to_owned),
        profile.user.clone(),
    )
    .with_libpq(libpq_layer.user.clone())
    .or_preset(
        env.os_user()
            .map_or_else(|| libpq::DEFAULT_USER.to_owned(), str::to_owned),
    );
    Ok(ConnectionValues {
        mode,
        database,
        schema,
        host,
        hostaddr,
        port,
        user,
    })
}

fn resolve_tls(
    flag_layer: &FlagLayer,
    env: &Environment,
    profile: &ProfileEntry,
    libpq_layer: &LibpqLayer,
) -> Result<TlsValues> {
    let sslmode = Pick::new(
        flag_layer.sslmode,
        env_parsed(
            env,
            "OWNPG_SSLMODE",
            SslMode::parse,
            "disable, allow, prefer, require, verify-ca, or verify-full",
        )?,
        profile.sslmode,
    )
    .with_libpq(libpq_layer.sslmode)
    .or_preset(SslMode::Prefer);
    let sslrootcert = Pick::new(
        flag_layer.sslrootcert.clone(),
        env_path(env, "OWNPG_SSLROOTCERT"),
        profile.sslrootcert.clone(),
    )
    .with_libpq(libpq_layer.sslrootcert.clone())
    .resolve();
    let sslcert = Pick::new(
        None,
        env_path(env, "OWNPG_SSLCERT"),
        profile.sslcert.clone(),
    )
    .with_libpq(libpq_layer.sslcert.clone())
    .resolve();
    let sslkey = Pick::new(None, env_path(env, "OWNPG_SSLKEY"), profile.sslkey.clone())
        .with_libpq(libpq_layer.sslkey.clone())
        .resolve();
    let channel_binding = Pick::new(None, None, profile.channel_binding)
        .with_libpq(libpq_layer.channel_binding)
        .or_preset(ChannelBinding::Prefer);
    let ssl_negotiation = Pick::new(None, None, profile.sslnegotiation)
        .with_libpq(libpq_layer.sslnegotiation)
        .or_preset(SslNegotiation::Postgres);
    if ssl_negotiation.value == SslNegotiation::Direct
        && matches!(
            sslmode.value,
            SslMode::Disable | SslMode::Allow | SslMode::Prefer
        )
    {
        return Err(Error::ConfigInvalid {
            setting: "sslnegotiation".to_owned(),
            value: SslNegotiation::Direct.as_str().to_owned(),
            detail: format!(
                "direct TLS needs sslmode require, verify-ca, or verify-full; sslmode {} could fall back to plaintext authentication",
                sslmode.value
            ),
        });
    }
    Ok(TlsValues {
        sslmode,
        sslrootcert,
        sslcert,
        sslkey,
        channel_binding,
        ssl_negotiation,
    })
}

fn resolve_limits(env: &Environment, profile: &ProfileEntry) -> Result<LimitSettings> {
    let limits = LimitSettings {
        statement_timeout: Pick::new(
            None,
            seconds(env_u64(env, "OWNPG_STATEMENT_TIMEOUT")?),
            seconds(profile.statement_timeout_seconds),
        )
        .or_preset(DEFAULT_STATEMENT_TIMEOUT),
        lock_timeout: Pick::new(
            None,
            seconds(env_u64(env, "OWNPG_LOCK_TIMEOUT")?),
            seconds(profile.lock_timeout_seconds),
        )
        .or_preset(DEFAULT_LOCK_TIMEOUT),
        transaction_timeout: Pick::new(
            None,
            seconds(env_u64(env, "OWNPG_TRANSACTION_TIMEOUT")?),
            seconds(profile.transaction_timeout_seconds),
        )
        .or_preset(DEFAULT_TRANSACTION_TIMEOUT),
        handle_expiry: Pick::new(
            None,
            seconds(env_u64(env, "OWNPG_HANDLE_EXPIRY")?),
            seconds(profile.handle_expiry_seconds),
        )
        .or_preset(DEFAULT_HANDLE_EXPIRY),
        cursor_expiry: Pick::new(
            None,
            seconds(env_u64(env, "OWNPG_CURSOR_EXPIRY")?),
            seconds(profile.cursor_expiry_seconds),
        )
        .or_preset(DEFAULT_CURSOR_EXPIRY),
        row_cap: Pick::new(None, env_u32(env, "OWNPG_ROW_CAP")?, profile.row_cap)
            .or_preset(DEFAULT_ROW_CAP),
        byte_cap: Pick::new(None, env_u32(env, "OWNPG_BYTE_CAP")?, profile.byte_cap)
            .or_preset(DEFAULT_BYTE_CAP),
    };
    if limits.row_cap.value == 0 || limits.row_cap.value > MAX_ROW_CAP {
        return Err(Error::ConfigInvalid {
            setting: "row_cap".to_owned(),
            value: limits.row_cap.value.to_string(),
            detail: format!("expected 1 to {MAX_ROW_CAP}"),
        });
    }
    if limits.handle_expiry.value.is_zero() {
        return Err(Error::ConfigInvalid {
            setting: "handle_expiry_seconds".to_owned(),
            value: "0".to_owned(),
            detail: "a handle needs an expiry above zero".to_owned(),
        });
    }
    if limits.cursor_expiry.value.is_zero()
        || limits.cursor_expiry.value > limits.handle_expiry.value
    {
        return Err(Error::ConfigInvalid {
            setting: "cursor_expiry_seconds".to_owned(),
            value: limits.cursor_expiry.value.as_secs().to_string(),
            detail: format!(
                "a cursor expiry is above zero and at most the handle expiry ({} s), because the server-side idle timeout is derived from the handle expiry",
                limits.handle_expiry.value.as_secs()
            ),
        });
    }
    Ok(limits)
}

fn removed_request_limit(env: &Environment, profile: &ProfileEntry) -> Option<Warning> {
    let place = if env.var(REMOVED_REQUEST_LIMIT_VARIABLE).is_some() {
        REMOVED_REQUEST_LIMIT_VARIABLE
    } else if profile
        .http
        .as_ref()
        .is_some_and(|http| http.names_removed_request_limit)
    {
        "`rate_limit_per_minute` in the http table of the profile"
    } else {
        return None;
    };
    Some(Warning {
        code: "removed_setting_ignored",
        message: format!(
            "{place} no longer does anything, because OwnPG does not limit requests; remove it, and set such a limit in the reverse proxy when you need one"
        ),
    })
}

fn resolve_audit(
    flag_layer: &FlagLayer,
    env: &Environment,
    profile: &ProfileEntry,
) -> Result<AuditSettings> {
    Ok(AuditSettings {
        enabled: Pick::new(
            flag_layer.audit,
            env_bool(env, "OWNPG_AUDIT")?,
            profile.audit,
        )
        .or_preset(true),
        path: Pick::new(
            flag_layer.audit_path.clone(),
            env_path(env, "OWNPG_AUDIT_PATH"),
            profile.audit_path.clone(),
        )
        .resolve(),
        max_bytes: Pick::new(
            None,
            env_u64(env, "OWNPG_AUDIT_MAX_BYTES")?,
            profile.audit_max_bytes,
        )
        .or_preset(DEFAULT_AUDIT_MAX_BYTES),
        keep_file_count: Pick::new(
            None,
            env_u32(env, "OWNPG_AUDIT_KEEP_FILES")?,
            profile.audit_keep_file_count,
        )
        .or_preset(DEFAULT_AUDIT_KEEP_FILE_COUNT),
        keep_days: Pick::new(
            None,
            env_u32(env, "OWNPG_AUDIT_KEEP_DAYS")?,
            profile.audit_keep_days,
        )
        .or_preset(DEFAULT_AUDIT_KEEP_DAYS),
        on_failure: Pick::new(
            None,
            env_parsed(
                env,
                "OWNPG_AUDIT_ON_FAILURE",
                AuditFailure::parse,
                "continue, refuse-writes, or refuse-all",
            )?,
            profile.audit_on_failure,
        )
        .or_preset(AuditFailure::Continue),
    })
}

fn resolve_paths(
    flag_layer: &FlagLayer,
    env: &Environment,
    profile: &ProfileEntry,
) -> Result<PathValues> {
    let no_input = Pick::new(
        flag_layer.no_input,
        no_input_from_env(env)?,
        profile.no_input,
    )
    .or_preset(false);
    let pg_bindir = Pick::new(
        flag_layer.pg_bindir.clone(),
        env_path(env, "OWNPG_PG_BINDIR"),
        profile.pg_bindir.clone(),
    )
    .resolve();
    let output_dir = Pick::new(
        flag_layer.output_dir.clone(),
        env_path(env, "OWNPG_OUTPUT_DIR"),
        profile.output_dir.clone(),
    )
    .resolve();
    Ok(PathValues {
        no_input,
        pg_bindir,
        output_dir,
    })
}

fn missing_keychain_entry(profile: &str, account: &str, setting: &str, command: &str) -> Warning {
    Warning {
        code: "keychain_entry_missing",
        message: format!(
            "profile `{profile}` sets {setting} = true, but the keychain has no entry for service `{}`, account `{account}`; the target, the SSH route, or the profile file changed since the secret was saved. Run: ownpg config {command} {profile}",
            keychain::SERVICE
        ),
    }
}

fn resolve_ssh(
    flag_layer: &FlagLayer,
    env: &Environment,
    profile: &ProfileEntry,
) -> Result<Option<SshSettings>> {
    let target = Pick::new(
        flag_layer
            .ssh
            .as_deref()
            .map(parse_ssh_target)
            .transpose()?,
        env.var("OWNPG_SSH").map(parse_ssh_target).transpose()?,
        profile.ssh.as_ref().map(|ssh_entry| SshTarget {
            user: ssh_entry.user.clone(),
            host: ssh_entry.host.clone(),
            port: ssh_entry.port,
        }),
    )
    .resolve();
    let Some(target) = target else {
        return Ok(None);
    };
    let ssh_entry = profile.ssh.clone().unwrap_or_default();
    let origin = target.origin;
    let password = ssh_entry
        .password_env
        .as_deref()
        .and_then(|variable| env.var(variable))
        .map(|secret_text| Resolved::new(Secret::new(secret_text.to_owned()), Origin::Profile));
    let resolved = SshSettings {
        host: Resolved::new(target.value.host, origin),
        port: target
            .value
            .port
            .map_or_else(|| Resolved::preset(22), |port| Resolved::new(port, origin)),
        user: target
            .value
            .user
            .map(|user| Resolved::new(user, origin))
            .or_else(|| env.os_user().map(|user| Resolved::preset(user.to_owned()))),
        key_file: ssh_entry
            .key_file
            .clone()
            .map(|path| Resolved::new(path, Origin::Profile)),
        agent: ssh_entry.agent.map_or(Resolved::preset(true), |agent| {
            Resolved::new(agent, Origin::Profile)
        }),
        password,
        trust_new_host: Pick::new(
            flag_layer.ssh_trust_new_host,
            env_bool(env, "OWNPG_SSH_TRUST_NEW_HOST")?,
            ssh_entry.trust_new_host,
        )
        .or_preset(false),
        transport: Pick::new(
            flag_layer.ssh_transport,
            env_parsed(
                env,
                "OWNPG_SSH_TRANSPORT",
                SshTransport::parse,
                "in-process or system",
            )?,
            ssh_entry.transport,
        )
        .or_preset(SshTransport::InProcess),
        jump: ssh_entry
            .jump
            .clone()
            .map_or(Resolved::preset(Vec::new()), |jump| {
                Resolved::new(jump, Origin::Profile)
            }),
        known_hosts: ssh_entry
            .known_hosts
            .clone()
            .map(|path| Resolved::new(path, Origin::Profile))
            .or_else(|| env.in_home(".ssh/known_hosts").map(Resolved::preset)),
        config_file: ssh_entry
            .config_file
            .clone()
            .map(|path| Resolved::new(path, Origin::Profile))
            .or_else(|| env.in_home(".ssh/config").map(Resolved::preset)),
        connect_timeout: ssh_entry
            .connect_timeout_seconds
            .map_or(Resolved::preset(Duration::from_secs(10)), |seconds| {
                Resolved::new(Duration::from_secs(seconds), Origin::Profile)
            }),
    };
    if resolved.transport.value == SshTransport::System && resolved.trust_new_host.value {
        return Err(Error::ConfigInvalid {
            setting: "ssh.trust_new_host".to_owned(),
            value: "true".to_owned(),
            detail: "the system ssh command keeps its own known hosts, so trust_new_host has no effect with it; drop trust_new_host or use the in-process transport".to_owned(),
        });
    }
    Ok(Some(resolved))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::profile::ProfileFile;
    use crate::error::ErrorId;
    use std::collections::BTreeMap;

    fn paths_under(directory: &std::path::Path) -> AppPaths {
        AppPaths::from_base(directory.join("config"), directory.join("data"))
    }

    fn resolve_with(
        flag_layer: FlagLayer,
        env: &Environment,
        paths: AppPaths,
    ) -> Result<(Settings, Vec<Warning>)> {
        resolve(
            flag_layer,
            Sources {
                env,
                paths,
                keychain: None,
            },
        )
    }

    fn write_profiles(paths: &AppPaths, file: &ProfileFile) {
        file.save(&paths.config_file).unwrap();
    }

    #[test]
    fn a_bare_run_with_a_database_flag_uses_the_presets() {
        let directory = tempfile::tempdir().unwrap();
        let env = Environment::default().with_os_user("sharkar");
        let paths = paths_under(directory.path());
        let flag_layer = FlagLayer {
            database: Some("app".to_owned()),
            ..FlagLayer::default()
        };
        let (settings, warnings) = resolve_with(flag_layer, &env, paths).unwrap();
        assert!(warnings.is_empty());
        assert_eq!(settings.mode.value, Mode::ReadWrite);
        assert_eq!(settings.mode.origin, Origin::Preset);
        assert!(!settings.reach().is_limit);
        assert!(settings.reach().admits("other"));
        let output_dir = settings.output_dir.clone().unwrap();
        assert_eq!(output_dir.origin, Origin::Preset);
        assert!(
            output_dir.value.ends_with("output/local_5432/app"),
            "{}",
            output_dir.value.display()
        );
        assert_eq!(settings.database.value, "app");
        assert_eq!(settings.database.origin, Origin::Flag);
        assert_eq!(settings.schema.value, "public");
        assert_eq!(settings.connection.host, None);
        assert_eq!(settings.connection.port.value, 5432);
        assert_eq!(settings.connection.user.value, "sharkar");
        assert_eq!(settings.connection.user.origin, Origin::Preset);
        assert_eq!(settings.connection.sslmode.value, SslMode::Prefer);
        assert!(settings.connection.password.is_none());
        assert!(settings.audit.enabled.value);
        assert_eq!(
            settings.audit.keep_file_count.value,
            DEFAULT_AUDIT_KEEP_FILE_COUNT
        );
        assert!(settings.audit.keep_file_count.value > 0);
        assert!(!settings.strict_role.value);
        assert_eq!(settings.limits.cursor_expiry.value.as_secs(), 30);
        assert_eq!(settings.loaded_groups(), ToolGroup::ALL);
        assert_eq!(settings.result_text.value, ResultText::Full);
    }

    #[test]
    fn the_audit_log_is_kept_for_a_week_and_never_stops_a_call_by_default() {
        let directory = tempfile::tempdir().unwrap();
        let env = Environment::default()
            .with_os_user("sharkar")
            .with_var("OWNPG_DATABASE", "app");
        let audit = |env: &Environment| {
            resolve_with(FlagLayer::default(), env, paths_under(directory.path()))
                .unwrap()
                .0
                .audit
        };
        let preset = audit(&env);
        assert_eq!(preset.keep_days.value, 7);
        assert_eq!(preset.on_failure.value, AuditFailure::Continue);
        let chosen = audit(
            &env.with_var("OWNPG_AUDIT_KEEP_DAYS", "366")
                .with_var("OWNPG_AUDIT_ON_FAILURE", "refuse-writes"),
        );
        assert_eq!(chosen.keep_days.value, 366);
        assert_eq!(chosen.on_failure.value, AuditFailure::RefuseWrites);
    }

    #[test]
    fn the_removed_request_limit_stops_no_start_and_says_that_it_does_nothing() {
        let directory = tempfile::tempdir().unwrap();
        let paths = paths_under(directory.path());
        std::fs::create_dir_all(&paths.config_dir).unwrap();
        let text = "[profiles.app]\ndatabase = \"app\"\n[profiles.app.http]\nrate_limit_per_minute = 60\npool_size = 2\n";
        crate::config::profile::write_private(&paths.config_file, text.as_bytes()).unwrap();
        let env = Environment::default().with_os_user("sharkar");
        let with_variable = env.clone().with_var(REMOVED_REQUEST_LIMIT_VARIABLE, "many");
        for (profile, env, place) in [
            (Some("app"), &env, "rate_limit_per_minute"),
            (None, &with_variable, REMOVED_REQUEST_LIMIT_VARIABLE),
        ] {
            let flag_layer = FlagLayer {
                profile: profile.map(str::to_owned),
                database: Some("app".to_owned()),
                ..FlagLayer::default()
            };
            let (_, warnings) = resolve_with(flag_layer, env, paths.clone()).unwrap();
            assert_eq!(warnings.len(), 1, "{warnings:?}");
            assert_eq!(warnings[0].code, "removed_setting_ignored");
            assert!(warnings[0].message.contains(place), "{warnings:?}");
        }
        let kept = ProfileFile::load(&paths.config_file).unwrap().unwrap();
        kept.save(&paths.config_file).unwrap();
        let saved = std::fs::read_to_string(&paths.config_file).unwrap();
        assert!(!saved.contains("rate_limit"), "{saved}");
    }

    #[test]
    fn a_mode_loads_every_group_it_allows_and_a_named_list_loads_fewer() {
        let directory = tempfile::tempdir().unwrap();
        let groups = |mode: Mode, tools: Option<Vec<ToolGroup>>| {
            let flag_layer = FlagLayer {
                database: Some("app".to_owned()),
                mode: Some(mode),
                tools,
                ..FlagLayer::default()
            };
            resolve_with(
                flag_layer,
                &Environment::default(),
                paths_under(directory.path()),
            )
            .unwrap()
            .0
            .loaded_groups()
        };
        assert_eq!(
            groups(Mode::ReadOnly, None),
            [ToolGroup::Monitoring, ToolGroup::Host]
        );
        assert!(!groups(Mode::WriteOnly, None).contains(&ToolGroup::Monitoring));
        assert_eq!(
            groups(Mode::ReadOnly, Some(vec![ToolGroup::Monitoring])),
            [ToolGroup::Monitoring]
        );
        assert_eq!(
            groups(Mode::ReadWrite, Some(vec![ToolGroup::Ddl])),
            [ToolGroup::Write, ToolGroup::Transactions, ToolGroup::Ddl]
        );
    }

    #[test]
    fn another_database_gets_its_own_password_line_and_its_own_folder() {
        let directory = tempfile::tempdir().unwrap();
        let passfile = directory.path().join("pass");
        std::fs::write(
            &passfile,
            "db.lan:5432:app:me:first\ndb.lan:5432:shop:me:second\n",
        )
        .unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&passfile, std::fs::Permissions::from_mode(0o600)).unwrap();
        }
        let env = Environment::default().with_var("PGPASSFILE", passfile.to_str().unwrap());
        let flag_layer = FlagLayer {
            database: Some("app".to_owned()),
            host: Some("db.lan".to_owned()),
            user: Some("me".to_owned()),
            ..FlagLayer::default()
        };
        let (settings, _) = resolve_with(flag_layer, &env, paths_under(directory.path())).unwrap();
        let password = |settings: &Settings| {
            settings
                .connection
                .password
                .as_ref()
                .map(|password| password.value.expose().to_owned())
        };
        assert_eq!(password(&settings).as_deref(), Some("first"));
        let shop = settings.for_database("shop").unwrap();
        assert_eq!(shop.database.value, "shop");
        assert_eq!(password(&shop).as_deref(), Some("second"));
        assert_eq!(password(&settings.for_database("none").unwrap()), None);
        let odd = settings.for_database("a/../b").unwrap();
        let folder = odd.output_dir.unwrap().value;
        assert!(
            folder.ends_with("db%2elan_5432/a%2f%2e%2e%2fb"),
            "{folder:?}"
        );
        let app = settings.for_schema("app");
        assert_eq!(app.schema.value, "app");
        assert!(!app.reach().is_limit);
    }

    #[test]
    fn masking_changes_are_open_and_approvals_optional_until_the_operator_says_otherwise() {
        let directory = tempfile::tempdir().unwrap();
        let resolved = |env: Environment| {
            let flag_layer = FlagLayer {
                database: Some("app".to_owned()),
                ..FlagLayer::default()
            };
            resolve_with(flag_layer, &env, paths_under(directory.path()))
                .unwrap()
                .0
        };
        let settings = resolved(Environment::default());
        assert!(settings.allow_masking_changes.value);
        assert!(!settings.require_migration_approval.value);
        let settings = resolved(
            Environment::default()
                .with_var("OWNPG_ALLOW_MASKING_CHANGES", "false")
                .with_var("OWNPG_REQUIRE_MIGRATION_APPROVAL", "on"),
        );
        assert!(!settings.allow_masking_changes.value);
        assert!(settings.require_migration_approval.value);
        assert_eq!(settings.allow_masking_changes.origin, Origin::Environment);
    }

    #[test]
    fn the_result_text_setting_reads_full_or_summary_and_refuses_the_rest() {
        let directory = tempfile::tempdir().unwrap();
        let flag_layer = || FlagLayer {
            database: Some("app".to_owned()),
            ..FlagLayer::default()
        };
        let summary = Environment::default().with_var("OWNPG_RESULT_TEXT", "summary");
        let (settings, _) =
            resolve_with(flag_layer(), &summary, paths_under(directory.path())).unwrap();
        assert_eq!(settings.result_text.value, ResultText::Summary);
        assert_eq!(settings.result_text.origin, Origin::Environment);
        let wrong = Environment::default().with_var("OWNPG_RESULT_TEXT", "json");
        let error = resolve_with(flag_layer(), &wrong, paths_under(directory.path())).unwrap_err();
        assert_eq!(error.id(), ErrorId::ConfigInvalid);
    }

    #[test]
    fn remote_mode_refuses_elevated_roles_unless_told_otherwise() {
        let directory = tempfile::tempdir().unwrap();
        let env = Environment::default().with_os_user("sharkar");
        let flag_layer = FlagLayer {
            database: Some("app".to_owned()),
            http: crate::config::HttpFlags {
                enabled: true,
                bind: None,
                auth: None,
            },
            ..FlagLayer::default()
        };
        let (settings, _) =
            resolve_with(flag_layer.clone(), &env, paths_under(directory.path())).unwrap();
        assert!(settings.strict_role.value);
        assert_eq!(settings.strict_role.origin, Origin::Preset);
        let relaxed = Environment::default()
            .with_os_user("sharkar")
            .with_var("OWNPG_STRICT_ROLE", "false");
        let (settings, _) =
            resolve_with(flag_layer, &relaxed, paths_under(directory.path())).unwrap();
        assert!(!settings.strict_role.value);
        let tight = Environment::default()
            .with_os_user("sharkar")
            .with_var("OWNPG_CURSOR_EXPIRY", "90");
        let error = resolve_with(
            FlagLayer {
                database: Some("app".to_owned()),
                ..FlagLayer::default()
            },
            &tight,
            paths_under(directory.path()),
        )
        .unwrap_err();
        assert!(
            error.to_string().contains("cursor_expiry_seconds"),
            "{error}"
        );
    }

    #[test]
    fn relative_path_settings_are_refused() {
        let directory = tempfile::tempdir().unwrap();
        for (name, env_value) in [
            ("OWNPG_PG_BINDIR", "bin"),
            ("OWNPG_AUDIT_PATH", "logs/audit.jsonl"),
            ("OWNPG_OUTPUT_DIR", "dumps"),
        ] {
            let env = Environment::default()
                .with_os_user("sharkar")
                .with_var(name, env_value);
            let error = resolve_with(
                FlagLayer {
                    database: Some("app".to_owned()),
                    ..FlagLayer::default()
                },
                &env,
                paths_under(directory.path()),
            )
            .unwrap_err();
            assert!(
                error.to_string().contains("absolute path"),
                "{name}: {error}"
            );
        }
    }

    #[test]
    fn no_database_anywhere_is_refused() {
        let directory = tempfile::tempdir().unwrap();
        let env = Environment::default();
        let paths = paths_under(directory.path());
        let error = resolve_with(FlagLayer::default(), &env, paths).unwrap_err();
        assert_eq!(error.id(), ErrorId::DatabaseMissing);
        assert!(error.remedy().contains("--database"));
    }

    #[test]
    fn a_flag_beats_the_environment_which_beats_the_profile_which_beats_libpq() {
        let directory = tempfile::tempdir().unwrap();
        let env = Environment::default()
            .with_var("OWNPG_MODE", "read-write")
            .with_var("OWNPG_PROFILE", "local")
            .with_var("PGHOST", "env-host")
            .with_var("PGDATABASE", "env-db");
        let paths = paths_under(directory.path());
        let mut file = ProfileFile::default();
        file.profiles.insert(
            "local".to_owned(),
            ProfileEntry {
                mode: Some(Mode::WriteOnly),
                host: Some("profile-host".to_owned()),
                schema: Some("app".to_owned()),
                ..ProfileEntry::default()
            },
        );
        write_profiles(&paths, &file);
        let flag_layer = FlagLayer {
            mode: Some(Mode::ReadOnly),
            ..FlagLayer::default()
        };
        let (settings, _) = resolve_with(flag_layer, &env, paths).unwrap();
        assert_eq!(settings.mode.value, Mode::ReadOnly);
        assert_eq!(settings.mode.origin, Origin::Flag);
        assert_eq!(settings.schema.value, "app");
        assert_eq!(settings.schema.origin, Origin::Profile);
        assert_eq!(
            settings.connection.host.as_ref().unwrap().value,
            "profile-host"
        );
        assert_eq!(settings.database.value, "env-db");
        assert_eq!(settings.database.origin, Origin::Libpq);
    }

    #[test]
    fn an_exported_preference_never_stands_in_for_a_flag_in_the_origin() {
        let directory = tempfile::tempdir().unwrap();
        let env = Environment::default()
            .with_var("OWNPG_MODE", "read-write")
            .with_var("OWNPG_DATABASE", "app");
        let paths = paths_under(directory.path());
        let (settings, _) = resolve_with(FlagLayer::default(), &env, paths).unwrap();
        assert_eq!(settings.mode.value, Mode::ReadWrite);
        assert_eq!(settings.mode.origin, Origin::Environment);
    }

    #[test]
    fn a_named_profile_that_does_not_exist_is_refused() {
        let directory = tempfile::tempdir().unwrap();
        let env = Environment::default();
        let paths = paths_under(directory.path());
        let flag_layer = FlagLayer {
            profile: Some("staging".to_owned()),
            database: Some("x".to_owned()),
            ..FlagLayer::default()
        };
        let error = resolve_with(flag_layer, &env, paths).unwrap_err();
        assert_eq!(error.id(), ErrorId::ProfileUnknown);
    }

    #[test]
    fn the_service_file_wins_over_the_environment_and_the_dsn_wins_over_the_service() {
        let directory = tempfile::tempdir().unwrap();
        let service_file = directory.path().join("service.conf");
        std::fs::write(
            &service_file,
            "[staging]\nhost=service-host\nport=5433\nuser=svc\n",
        )
        .unwrap();
        let env = Environment::default()
            .with_var("PGSERVICE", "staging")
            .with_var("PGSERVICEFILE", service_file.to_str().unwrap())
            .with_var("PGHOST", "env-host")
            .with_var("PGUSER", "env-user")
            .with_var("OWNPG_DSN", "postgresql://dsn-user@dsn-host/dsn-db");
        let paths = paths_under(directory.path());
        let (settings, _) = resolve_with(FlagLayer::default(), &env, paths).unwrap();
        assert_eq!(settings.connection.host.as_ref().unwrap().value, "dsn-host");
        assert_eq!(settings.connection.user.value, "dsn-user");
        assert_eq!(settings.connection.port.value, 5433);
        assert_eq!(settings.database.value, "dsn-db");
        assert_eq!(
            settings.connection.service.as_ref().unwrap().value,
            "staging"
        );
    }

    #[cfg(unix)]
    #[test]
    fn the_password_file_supplies_a_password_and_a_loose_one_only_warns() {
        use std::os::unix::fs::PermissionsExt;
        let directory = tempfile::tempdir().unwrap();
        let pgpass = directory.path().join("pgpass");
        std::fs::write(&pgpass, "db.internal:5432:app:reader:from-file\n").unwrap();
        std::fs::set_permissions(&pgpass, std::fs::Permissions::from_mode(0o600)).unwrap();
        let env = Environment::default()
            .with_var("PGPASSFILE", pgpass.to_str().unwrap())
            .with_var("PGHOST", "db.internal")
            .with_var("PGUSER", "reader")
            .with_var("PGDATABASE", "app");
        let paths = paths_under(directory.path());
        let (settings, warnings) = resolve_with(FlagLayer::default(), &env, paths.clone()).unwrap();
        assert_eq!(
            settings
                .connection
                .password
                .as_ref()
                .map(|resolved_secret| resolved_secret.value.expose()),
            Some("from-file")
        );
        assert!(warnings.is_empty());
        std::fs::set_permissions(&pgpass, std::fs::Permissions::from_mode(0o644)).unwrap();
        let (settings, warnings) = resolve_with(FlagLayer::default(), &env, paths).unwrap();
        assert!(settings.connection.password.is_none());
        assert_eq!(warnings.len(), 1);
        assert!(
            warnings[0]
                .message
                .starts_with("password file ignored: permissions")
        );
    }

    #[cfg(unix)]
    #[test]
    fn the_postgres_fallback_gets_its_own_password_file_entry_but_shares_a_plain_password() {
        use std::os::unix::fs::PermissionsExt;
        let directory = tempfile::tempdir().unwrap();
        let pgpass = directory.path().join("pgpass");
        std::fs::write(
            &pgpass,
            "localhost:*:*:alice:for-alice\n127.0.0.1:*:*:postgres:for-postgres\n",
        )
        .unwrap();
        std::fs::set_permissions(&pgpass, std::fs::Permissions::from_mode(0o600)).unwrap();
        let env = Environment::default()
            .with_var("PGPASSFILE", pgpass.to_str().unwrap())
            .with_var("PGDATABASE", "app")
            .with_os_user("alice");
        let paths = paths_under(directory.path());
        let (settings, _) = resolve_with(FlagLayer::default(), &env, paths.clone()).unwrap();
        let expose = |resolved_secret: &Option<Resolved<Secret>>| {
            resolved_secret
                .as_ref()
                .map(|secret| secret.value.expose().to_owned())
        };
        assert_eq!(
            expose(&settings.connection.password).as_deref(),
            Some("for-alice")
        );
        assert_eq!(
            expose(&settings.connection.fallback_password).as_deref(),
            Some("for-postgres")
        );
        let plain = env.clone().with_var("PGPASSWORD", "shared");
        let (settings, _) = resolve_with(FlagLayer::default(), &plain, paths.clone()).unwrap();
        assert_eq!(
            expose(&settings.connection.fallback_password).as_deref(),
            Some("shared")
        );
        let explicit = env
            .with_var("PGUSER", "alice")
            .with_var("PGHOST", "db.internal");
        let (settings, _) = resolve_with(FlagLayer::default(), &explicit, paths).unwrap();
        assert!(settings.connection.fallback_password.is_none());
    }

    #[test]
    fn a_keychain_secret_is_never_released_to_another_profile_file_or_target() {
        let directory = tempfile::tempdir().unwrap();
        let env = Environment::default().with_os_user("alice");
        let owner = paths_under(&directory.path().join("owner"));
        let foreign = paths_under(&directory.path().join("foreign"));
        let profile_entry = |host: &str| ProfileEntry {
            database: Some("app".to_owned()),
            host: Some(host.to_owned()),
            password_keychain: Some(true),
            ..ProfileEntry::default()
        };
        let mut file = ProfileFile::default();
        file.profiles
            .insert("prod".to_owned(), profile_entry("db.internal"));
        write_profiles(&owner, &file);
        let owner_settings = resolve_with(
            FlagLayer {
                profile: Some("prod".to_owned()),
                ..FlagLayer::default()
            },
            &env,
            owner.clone(),
        )
        .unwrap()
        .0;
        let stored = super::keychain::password_account_for(&owner_settings);
        let lookup = |account: &str| -> Result<Option<String>> {
            Ok((account == stored).then(|| "owner-secret".to_owned()))
        };
        let resolve_profile = |paths: AppPaths| {
            resolve(
                FlagLayer {
                    profile: Some("prod".to_owned()),
                    ..FlagLayer::default()
                },
                Sources {
                    env: &env,
                    paths,
                    keychain: Some(&lookup),
                },
            )
            .unwrap()
        };
        let (released, _) = resolve_profile(owner.clone());
        assert_eq!(
            released.connection.password.unwrap().value.expose(),
            "owner-secret"
        );
        let mut foreign_file = ProfileFile::default();
        foreign_file
            .profiles
            .insert("prod".to_owned(), profile_entry("attacker.example"));
        write_profiles(&foreign, &foreign_file);
        let (withheld, warnings) = resolve_profile(foreign.clone());
        assert!(withheld.connection.password.is_none());
        assert!(
            warnings
                .iter()
                .any(|warning| warning.code == "keychain_entry_missing"),
            "{warnings:?}"
        );
        write_profiles(&foreign, &file);
        let (same_host_other_file, _) = resolve_profile(foreign);
        assert!(same_host_other_file.connection.password.is_none());
        file.profiles
            .insert("prod".to_owned(), profile_entry("moved.internal"));
        write_profiles(&owner, &file);
        let (moved, _) = resolve_profile(owner);
        assert!(moved.connection.password.is_none());
    }

    #[test]
    fn a_profile_password_and_a_password_env_and_the_keychain_are_all_honored() {
        let directory = tempfile::tempdir().unwrap();
        let env = Environment::default()
            .with_var("OWNPG_PROFILE", "plain")
            .with_var("APP_DB_PASSWORD", "from-env");
        let paths = paths_under(directory.path());
        let mut file = ProfileFile::default();
        file.profiles.insert(
            "plain".to_owned(),
            ProfileEntry {
                database: Some("app".to_owned()),
                password: Some("plain-text".to_owned()),
                ..ProfileEntry::default()
            },
        );
        file.profiles.insert(
            "env".to_owned(),
            ProfileEntry {
                database: Some("app".to_owned()),
                password_env: Some("APP_DB_PASSWORD".to_owned()),
                ..ProfileEntry::default()
            },
        );
        file.profiles.insert(
            "chain".to_owned(),
            ProfileEntry {
                database: Some("app".to_owned()),
                password_keychain: Some(true),
                ..ProfileEntry::default()
            },
        );
        write_profiles(&paths, &file);
        let (settings, _) = resolve_with(FlagLayer::default(), &env, paths.clone()).unwrap();
        assert_eq!(
            settings
                .connection
                .password
                .as_ref()
                .unwrap()
                .value
                .expose(),
            "plain-text"
        );
        let flag_layer = FlagLayer {
            profile: Some("env".to_owned()),
            ..FlagLayer::default()
        };
        let (settings, _) = resolve_with(flag_layer, &env, paths.clone()).unwrap();
        assert_eq!(
            settings
                .connection
                .password
                .as_ref()
                .unwrap()
                .value
                .expose(),
            "from-env"
        );
        let lookup = |account: &str| -> Result<Option<String>> {
            Ok(if account.starts_with("pg:") {
                Some("from-keychain".to_owned())
            } else if account.starts_with("ssh:") {
                Some("key-phrase".to_owned())
            } else {
                None
            })
        };
        let flag_layer = FlagLayer {
            profile: Some("chain".to_owned()),
            ..FlagLayer::default()
        };
        let (settings, _) = resolve(
            flag_layer,
            Sources {
                env: &env,
                paths: paths.clone(),
                keychain: Some(&lookup),
            },
        )
        .unwrap();
        assert_eq!(
            settings
                .connection
                .password
                .as_ref()
                .unwrap()
                .value
                .expose(),
            "from-keychain"
        );
        assert!(settings.ssh.is_none());
        if let Some(entry) = file.profiles.get_mut("chain") {
            entry.ssh = Some(super::super::profile::SshEntry {
                host: "bastion".to_owned(),
                passphrase_keychain: Some(true),
                ..super::super::profile::SshEntry::default()
            });
        }
        write_profiles(&paths, &file);
        let flag_layer = FlagLayer {
            profile: Some("chain".to_owned()),
            ..FlagLayer::default()
        };
        let (settings, _) = resolve(
            flag_layer,
            Sources {
                env: &env,
                paths,
                keychain: Some(&lookup),
            },
        )
        .unwrap();
        let ssh = settings.ssh.unwrap();
        assert_eq!(ssh.password.as_ref().unwrap().value.expose(), "key-phrase");
    }

    #[test]
    fn a_bad_environment_value_names_the_variable() {
        let directory = tempfile::tempdir().unwrap();
        let env = Environment::default()
            .with_var("OWNPG_DATABASE", "app")
            .with_var("OWNPG_STRICT_ROLE", "maybe");
        let paths = paths_under(directory.path());
        let error = resolve_with(FlagLayer::default(), &env, paths).unwrap_err();
        assert_eq!(error.id(), ErrorId::ConfigInvalid);
        assert!(error.to_string().contains("OWNPG_STRICT_ROLE"));
    }

    #[test]
    fn a_tool_group_the_mode_forbids_is_refused_at_resolution() {
        let directory = tempfile::tempdir().unwrap();
        let env = Environment::default().with_var("OWNPG_DATABASE", "app");
        let paths = paths_under(directory.path());
        let flag_layer = FlagLayer {
            mode: Some(Mode::ReadOnly),
            tools: Some(vec![ToolGroup::Ddl]),
            ..FlagLayer::default()
        };
        let error = resolve_with(flag_layer, &env, paths).unwrap_err();
        assert_eq!(error.id(), ErrorId::ConfigInvalid);
        assert!(error.to_string().contains("read-only"));
        assert!(error.to_string().contains("ddl"), "{error}");
        assert!(error.remedy().contains("--tools"), "{}", error.remedy());
        assert!(error.remedy().contains("OWNPG_TOOLS"), "{}", error.remedy());
    }

    #[test]
    fn write_groups_load_in_read_write_mode_and_named_groups_join_them() {
        let directory = tempfile::tempdir().unwrap();
        let env = Environment::default()
            .with_var("OWNPG_DATABASE", "app")
            .with_var("OWNPG_MODE", "read-write")
            .with_var("OWNPG_TOOLS", "monitoring, ddl");
        let paths = paths_under(directory.path());
        let (settings, _) = resolve_with(FlagLayer::default(), &env, paths).unwrap();
        assert_eq!(
            settings.loaded_groups(),
            vec![
                ToolGroup::Write,
                ToolGroup::Transactions,
                ToolGroup::Ddl,
                ToolGroup::Monitoring
            ]
        );
    }

    #[test]
    fn a_row_cap_past_the_ceiling_is_refused() {
        let directory = tempfile::tempdir().unwrap();
        let env = Environment::default()
            .with_var("OWNPG_DATABASE", "app")
            .with_var("OWNPG_ROW_CAP", "5000");
        let paths = paths_under(directory.path());
        let error = resolve_with(FlagLayer::default(), &env, paths).unwrap_err();
        assert_eq!(error.id(), ErrorId::ConfigInvalid);
        assert!(error.to_string().contains("row_cap"));
    }

    #[test]
    fn a_byte_cap_past_the_range_is_refused_by_name() {
        let directory = tempfile::tempdir().unwrap();
        let env = Environment::default()
            .with_var("OWNPG_DATABASE", "app")
            .with_var("OWNPG_BYTE_CAP", "4294967296");
        let paths = paths_under(directory.path());
        let error = resolve_with(FlagLayer::default(), &env, paths).unwrap_err();
        assert_eq!(error.id(), ErrorId::ConfigInvalid);
        assert!(error.to_string().contains("OWNPG_BYTE_CAP"));
    }

    #[test]
    fn the_ci_variable_implies_no_input_unless_a_flag_says_otherwise() {
        let directory = tempfile::tempdir().unwrap();
        let env = Environment::default()
            .with_var("OWNPG_DATABASE", "app")
            .with_var("CI", "true");
        let paths = paths_under(directory.path());
        let (settings, _) = resolve_with(FlagLayer::default(), &env, paths.clone()).unwrap();
        assert!(settings.no_input.value);
        assert_eq!(settings.no_input.origin, Origin::Environment);
        let flag_layer = FlagLayer {
            no_input: Some(false),
            ..FlagLayer::default()
        };
        let (settings, _) = resolve_with(flag_layer, &env, paths).unwrap();
        assert!(!settings.no_input.value);
    }

    #[test]
    fn an_ssh_flag_parses_user_host_and_port() {
        let target = parse_ssh_target("deploy@bastion.example.com:2222").unwrap();
        assert_eq!(target.user.as_deref(), Some("deploy"));
        assert_eq!(target.host, "bastion.example.com");
        assert_eq!(target.port, Some(2222));
        let bare = parse_ssh_target("bastion").unwrap();
        assert_eq!(bare.user, None);
        assert_eq!(bare.port, None);
        let ipv6 = parse_ssh_target("root@[fe80::1]:22").unwrap();
        assert_eq!(ipv6.host, "fe80::1");
        assert!(parse_ssh_target("deploy@").is_err());
        assert!(parse_ssh_target("host:0").is_err());
    }

    #[test]
    fn the_system_ssh_transport_refuses_trust_on_first_use_from_any_layer() {
        let directory = tempfile::tempdir().unwrap();
        let paths = paths_under(directory.path());
        let mut file = ProfileFile::default();
        file.profiles.insert(
            "staging".to_owned(),
            ProfileEntry {
                ssh: Some(super::super::profile::SshEntry {
                    host: "bastion".to_owned(),
                    trust_new_host: Some(true),
                    ..Default::default()
                }),
                ..ProfileEntry::default()
            },
        );
        write_profiles(&paths, &file);
        let env = Environment::default()
            .with_var("OWNPG_DATABASE", "app")
            .with_var("OWNPG_PROFILE", "staging")
            .with_var("OWNPG_SSH_TRANSPORT", "system");
        let refused = resolve_with(FlagLayer::default(), &env, paths.clone()).unwrap_err();
        assert_eq!(refused.id().as_str(), "config.invalid");
        assert!(
            refused.to_string().contains("ssh.trust_new_host"),
            "{refused}"
        );
        let flagged = FlagLayer {
            ssh_transport: Some(SshTransport::System),
            ssh_trust_new_host: Some(true),
            ..FlagLayer::default()
        };
        let plain_env = Environment::default()
            .with_var("OWNPG_DATABASE", "app")
            .with_var("OWNPG_PROFILE", "staging");
        assert!(resolve_with(flagged, &plain_env, paths.clone()).is_err());
        let in_process_layer = FlagLayer {
            ssh_transport: Some(SshTransport::InProcess),
            ..FlagLayer::default()
        };
        assert!(resolve_with(in_process_layer, &plain_env, paths).is_ok());
    }

    #[test]
    fn ssh_settings_come_from_the_flag_with_profile_details_underneath() {
        let directory = tempfile::tempdir().unwrap();
        let env = Environment::default()
            .with_var("OWNPG_DATABASE", "app")
            .with_var("OWNPG_PROFILE", "staging")
            .with_home("/home/u".into())
            .with_os_user("u");
        let paths = paths_under(directory.path());
        let mut file = ProfileFile::default();
        file.profiles.insert(
            "staging".to_owned(),
            ProfileEntry {
                ssh: Some(super::super::profile::SshEntry {
                    host: "profile-bastion".to_owned(),
                    key_file: Some("/keys/id".into()),
                    trust_new_host: Some(true),
                    ..Default::default()
                }),
                ..ProfileEntry::default()
            },
        );
        write_profiles(&paths, &file);
        let flag_layer = FlagLayer {
            ssh: Some("deploy@flag-bastion".to_owned()),
            ssh_trust_new_host: Some(false),
            ..FlagLayer::default()
        };
        let (settings, _) = resolve_with(flag_layer, &env, paths).unwrap();
        let ssh = settings.ssh.unwrap();
        assert_eq!(ssh.host.value, "flag-bastion");
        assert_eq!(ssh.host.origin, Origin::Flag);
        assert_eq!(ssh.user.unwrap().value, "deploy");
        assert_eq!(ssh.port.value, 22);
        assert_eq!(ssh.key_file.unwrap().value, PathBuf::from("/keys/id"));
        assert!(!ssh.trust_new_host.value);
        assert_eq!(ssh.transport.value, SshTransport::InProcess);
        assert_eq!(
            ssh.known_hosts.unwrap().value,
            PathBuf::from("/home/u/.ssh/known_hosts")
        );
    }

    #[test]
    fn tool_group_lists_parse_and_dedupe() {
        assert_eq!(
            parse_tool_groups("ddl, roles,ddl").unwrap(),
            vec![ToolGroup::Ddl, ToolGroup::Roles]
        );
        assert_eq!(
            parse_tool_groups("nope").unwrap_err().id(),
            ErrorId::ConfigInvalid
        );
        let empty: BTreeMap<String, String> = BTreeMap::new();
        assert!(empty.is_empty());
    }

    #[test]
    fn a_setting_that_does_not_count_is_a_warning_about_an_ignored_one() {
        let directory = tempfile::tempdir().unwrap();
        let env = Environment::default()
            .with_var("OWNPG_DATABASE", "app")
            .with_var("PGHOST", "db.example")
            .with_var("PGHOSTADDR", "not-an-address")
            .with_unreadable_variables(vec!["OWNPG_PASSWORD".to_owned()]);
        let (_, warnings) =
            resolve_with(FlagLayer::default(), &env, paths_under(directory.path())).unwrap();
        let codes: Vec<&str> = warnings
            .iter()
            .filter(|warning| warning.is_about_an_ignored_setting())
            .map(|warning| warning.code)
            .collect();
        assert_eq!(codes, ["hostaddr_ignored", "variable_unreadable"]);
        let misspelt = env
            .with_var(&["OWNPG_MODE", "E"].concat(), "read-only")
            .with_var(&["OWNPG_POOL", "SIZE"].concat(), "9");
        let (_, warnings) = resolve_with(
            FlagLayer::default(),
            &misspelt,
            paths_under(directory.path()),
        )
        .unwrap();
        let about_access: Vec<&str> = warnings
            .iter()
            .filter(|warning| warning.is_about_ignored_access())
            .map(|warning| warning.message.as_str())
            .collect();
        assert_eq!(about_access.len(), 1);
        assert!(about_access[0].contains("did you mean OWNPG_MODE?"));
        assert!(warnings.iter().any(|warning| {
            warning.is_about_an_ignored_setting()
                && warning.message.contains("did you mean OWNPG_POOL_SIZE?")
        }));
        let empty = Environment::default()
            .with_var("OWNPG_DATABASE", "app")
            .with_var("OWNPG_MODE", "");
        let (settings, warnings) =
            resolve_with(FlagLayer::default(), &empty, paths_under(directory.path())).unwrap();
        assert_eq!(settings.mode.value, Mode::ReadWrite, "the default stays");
        assert_eq!(settings.mode.origin, Origin::Preset);
        assert_eq!(warnings.len(), 1, "{warnings:?}");
        assert!(warnings[0].is_about_ignored_access());
        assert!(!warnings[0].is_about_an_ignored_setting());
        assert!(warnings[0].message.contains("variable OWNPG_MODE is empty"));
    }

    #[test]
    fn a_password_in_an_ssh_target_never_stands_in_the_message() {
        let refused = parse_ssh_target("sam:hunter2@bastion:none").unwrap_err();
        let shown = refused.to_string();
        assert!(shown.contains("***@bastion:none"), "{shown}");
        assert!(!shown.contains("hunter2"), "{shown}");
    }
}
