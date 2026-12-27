use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::Duration;

use super::environment::Environment;
use super::profile::{handle_permissions, is_absent, open_file, read_capped, read_capped_handle};
use super::{ChannelBinding, Secret, SslMode, SslNegotiation};
use crate::error::{Error, Result};

pub const LOCALHOST: &str = "localhost";
pub const DEFAULT_USER: &str = "postgres";

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LibpqLayer {
    pub host: Option<String>,
    pub hostaddr: Option<String>,
    pub port: Option<u16>,
    pub dbname: Option<String>,
    pub user: Option<String>,
    pub password: Option<Secret>,
    pub passfile: Option<PathBuf>,
    pub service: Option<String>,
    pub sslmode: Option<SslMode>,
    pub sslrootcert: Option<PathBuf>,
    pub sslcert: Option<PathBuf>,
    pub sslkey: Option<PathBuf>,
    pub connect_timeout: Option<Duration>,
    pub channel_binding: Option<ChannelBinding>,
    pub application_name: Option<String>,
    pub options: Option<String>,
    pub sslnegotiation: Option<SslNegotiation>,
    pub ignored_keys: Vec<String>,
}

const ENVIRONMENT_KEYWORDS: [(&str, &str); 36] = [
    ("PGHOST", "host"),
    ("PGHOSTADDR", "hostaddr"),
    ("PGPORT", "port"),
    ("PGDATABASE", "dbname"),
    ("PGUSER", "user"),
    ("PGPASSWORD", "password"),
    ("PGPASSFILE", "passfile"),
    ("PGSERVICE", "service"),
    ("PGSSLMODE", "sslmode"),
    ("PGSSLROOTCERT", "sslrootcert"),
    ("PGSSLCERT", "sslcert"),
    ("PGSSLKEY", "sslkey"),
    ("PGCONNECT_TIMEOUT", "connect_timeout"),
    ("PGCHANNELBINDING", "channel_binding"),
    ("PGAPPNAME", "application_name"),
    ("PGOPTIONS", "options"),
    ("PGSSLNEGOTIATION", "sslnegotiation"),
    ("PGREQUIREAUTH", "require_auth"),
    ("PGREQUIRESSL", "requiressl"),
    ("PGSSLCOMPRESSION", "sslcompression"),
    ("PGSSLCERTMODE", "sslcertmode"),
    ("PGSSLCRL", "sslcrl"),
    ("PGSSLCRLDIR", "sslcrldir"),
    ("PGSSLSNI", "sslsni"),
    ("PGREQUIREPEER", "requirepeer"),
    ("PGSSLMINPROTOCOLVERSION", "ssl_min_protocol_version"),
    ("PGSSLMAXPROTOCOLVERSION", "ssl_max_protocol_version"),
    ("PGGSSENCMODE", "gssencmode"),
    ("PGKRBSRVNAME", "krbsrvname"),
    ("PGGSSLIB", "gsslib"),
    ("PGGSSDELEGATION", "gssdelegation"),
    ("PGCLIENTENCODING", "client_encoding"),
    ("PGTARGETSESSIONATTRS", "target_session_attrs"),
    ("PGLOADBALANCEHOSTS", "load_balance_hosts"),
    ("PGMINPROTOCOLVERSION", "min_protocol_version"),
    ("PGMAXPROTOCOLVERSION", "max_protocol_version"),
];

const IGNORED_KEYWORDS: [&str; 15] = [
    "keepalives",
    "keepalives_idle",
    "keepalives_interval",
    "keepalives_count",
    "tcp_user_timeout",
    "client_encoding",
    "sslcompression",
    "sslsni",
    "sslkeylogfile",
    "ssl_max_protocol_version",
    "load_balance_hosts",
    "target_session_attrs",
    "krbsrvname",
    "gsslib",
    "gssdelegation",
];

const REFUSED_KEYWORDS: [&str; 12] = [
    "require_auth",
    "requiressl",
    "sslcrl",
    "sslcrldir",
    "sslpassword",
    "requirepeer",
    "replication",
    "oauth_issuer",
    "oauth_client_id",
    "oauth_client_secret",
    "oauth_scope",
    "scram_client_key",
];

impl LibpqLayer {
    pub fn from_environment(env: &Environment) -> Result<Self> {
        let mut pairs = BTreeMap::new();
        for (variable, key) in ENVIRONMENT_KEYWORDS {
            if let Some(value) = env.var(variable) {
                pairs.insert(key.to_owned(), value.to_owned());
            }
        }
        Self::from_pairs(&pairs).map_err(|error| match error {
            Error::ConfigInvalid {
                setting,
                value,
                detail,
            } => Error::ConfigInvalid {
                setting: ENVIRONMENT_KEYWORDS
                    .iter()
                    .find(|(_, key)| *key == setting)
                    .map_or(setting, |(variable, _)| (*variable).to_owned()),
                value,
                detail,
            },
            other => other,
        })
    }

    pub fn from_pairs(pairs: &BTreeMap<String, String>) -> Result<Self> {
        let mut layer = Self::default();
        for (key, keyword_value) in pairs {
            let keyword_value = keyword_value.trim();
            if keyword_value.is_empty() {
                continue;
            }
            match key.as_str() {
                "host" => layer.host = Some(single_host(keyword_value)?),
                "hostaddr" => layer.hostaddr = Some(single_host(keyword_value)?),
                "port" => layer.port = Some(parse_port(keyword_value)?),
                "dbname" => layer.dbname = Some(keyword_value.to_owned()),
                "user" => layer.user = Some(keyword_value.to_owned()),
                "password" => layer.password = Some(Secret::new(keyword_value.to_owned())),
                "passfile" => layer.passfile = Some(PathBuf::from(keyword_value)),
                "service" => layer.service = Some(keyword_value.to_owned()),
                "sslmode" => {
                    layer.sslmode = Some(SslMode::parse(keyword_value).ok_or_else(|| {
                        Error::ConfigInvalid {
                            setting: "sslmode".to_owned(),
                            value: keyword_value.to_owned(),
                            detail: "expected disable, allow, prefer, require, verify-ca, or verify-full".to_owned(),
                        }
                    })?);
                }
                "sslrootcert" => layer.sslrootcert = Some(PathBuf::from(keyword_value)),
                "sslcert" => layer.sslcert = Some(PathBuf::from(keyword_value)),
                "sslkey" => layer.sslkey = Some(PathBuf::from(keyword_value)),
                "connect_timeout" => {
                    let seconds: u64 = keyword_value.parse().map_err(|_| Error::ConfigInvalid {
                        setting: "connect_timeout".to_owned(),
                        value: keyword_value.to_owned(),
                        detail: "expected a whole number of seconds".to_owned(),
                    })?;
                    layer.connect_timeout = Some(Duration::from_secs(seconds));
                }
                "channel_binding" => {
                    layer.channel_binding =
                        Some(ChannelBinding::parse(keyword_value).ok_or_else(|| {
                            Error::ConfigInvalid {
                                setting: "channel_binding".to_owned(),
                                value: keyword_value.to_owned(),
                                detail: "expected disable, prefer, or require".to_owned(),
                            }
                        })?);
                }
                "application_name" => layer.application_name = Some(keyword_value.to_owned()),
                "fallback_application_name" => {
                    if layer.application_name.is_none() {
                        layer.application_name = Some(keyword_value.to_owned());
                    }
                }
                "options" => layer.options = Some(keyword_value.to_owned()),
                "sslnegotiation" => {
                    layer.sslnegotiation =
                        Some(SslNegotiation::parse(keyword_value).ok_or_else(|| {
                            Error::ConfigInvalid {
                                setting: "sslnegotiation".to_owned(),
                                value: keyword_value.to_owned(),
                                detail: "expected postgres or direct".to_owned(),
                            }
                        })?);
                }
                "gssencmode" if keyword_value == "require" => {
                    return Err(cannot_honor(key));
                }
                "gssencmode" | "sslcertmode"
                    if keyword_value == "disable" || keyword_value == "allow" => {}
                "gssencmode" => layer.ignored_keys.push(key.clone()),
                "ssl_min_protocol_version"
                    if matches!(keyword_value, "TLSv1" | "TLSv1.1" | "TLSv1.2") => {}
                "min_protocol_version" | "max_protocol_version"
                    if keyword_value == "3.0"
                        || (key == "max_protocol_version" && keyword_value == "latest") => {}
                "sslcertmode"
                | "ssl_min_protocol_version"
                | "min_protocol_version"
                | "max_protocol_version"
                | "scram_server_key" => return Err(cannot_honor(key)),
                other if IGNORED_KEYWORDS.contains(&other) => {
                    if !layer.ignored_keys.iter().any(|seen| seen == other) {
                        layer.ignored_keys.push(other.to_owned());
                    }
                }
                other if REFUSED_KEYWORDS.contains(&other) => {
                    return Err(cannot_honor(other));
                }
                other => {
                    return Err(Error::ConfigInvalid {
                        setting: other.to_owned(),
                        value: "<withheld>".to_owned(),
                        detail: "not a libpq connection keyword, and the value is never echoed because a mistyped keyword can carry a secret".to_owned(),
                    });
                }
            }
        }
        Ok(layer)
    }

    #[must_use]
    pub fn over(self, lower: Self) -> Self {
        Self {
            host: self.host.or(lower.host),
            hostaddr: self.hostaddr.or(lower.hostaddr),
            port: self.port.or(lower.port),
            dbname: self.dbname.or(lower.dbname),
            user: self.user.or(lower.user),
            password: self.password.or(lower.password),
            passfile: self.passfile.or(lower.passfile),
            service: self.service.or(lower.service),
            sslmode: self.sslmode.or(lower.sslmode),
            sslrootcert: self.sslrootcert.or(lower.sslrootcert),
            sslcert: self.sslcert.or(lower.sslcert),
            sslkey: self.sslkey.or(lower.sslkey),
            connect_timeout: self.connect_timeout.or(lower.connect_timeout),
            channel_binding: self.channel_binding.or(lower.channel_binding),
            application_name: self.application_name.or(lower.application_name),
            options: self.options.or(lower.options),
            sslnegotiation: self.sslnegotiation.or(lower.sslnegotiation),
            ignored_keys: {
                let mut merged_keys = self.ignored_keys;
                for keyword in lower.ignored_keys {
                    if !merged_keys.contains(&keyword) {
                        merged_keys.push(keyword);
                    }
                }
                merged_keys
            },
        }
    }
}

fn cannot_honor(keyword: &str) -> Error {
    Error::ConfigInvalid {
        setting: keyword.to_owned(),
        value: "<withheld>".to_owned(),
        detail: "OwnPG cannot honor this libpq setting, so it refuses to connect without it; the value is never echoed because a refused setting can carry a secret; remove it or connect with a client that supports it".to_owned(),
    }
}

fn single_host(host: &str) -> Result<String> {
    if host.contains(',') {
        return Err(Error::ConfigInvalid {
            setting: "host".to_owned(),
            value: host.to_owned(),
            detail: "one host per profile; a comma-separated list is not supported".to_owned(),
        });
    }
    Ok(host.to_owned())
}

fn parse_port(port_text: &str) -> Result<u16> {
    port_text
        .parse::<u16>()
        .ok()
        .filter(|port| *port != 0)
        .ok_or_else(|| Error::ConfigInvalid {
            setting: "port".to_owned(),
            value: port_text.to_owned(),
            detail: "expected a number from 1 to 65535".to_owned(),
        })
}

pub fn parse_dsn(text: &str) -> Result<LibpqLayer> {
    let text = text.trim();
    if text.starts_with("postgresql://") || text.starts_with("postgres://") {
        parse_uri(text)
    } else {
        parse_key_values(text)
    }
}

fn parse_uri(text: &str) -> Result<LibpqLayer> {
    let invalid = |detail: &str| Error::DsnInvalid {
        detail: detail.to_owned(),
    };
    let rest = text
        .strip_prefix("postgresql://")
        .or_else(|| text.strip_prefix("postgres://"))
        .ok_or_else(|| invalid("expected a postgresql:// or postgres:// prefix"))?;
    let (before_query, query) = match rest.split_once('?') {
        Some((head, query)) => (head, Some(query)),
        None => (rest, None),
    };
    let (authority, path) = match before_query.split_once('/') {
        Some((authority, path)) => (authority, Some(path)),
        None => (before_query, None),
    };
    let (userinfo, hostport) = match authority.rsplit_once('@') {
        Some((userinfo, hostport)) => (Some(userinfo), hostport),
        None => (None, authority),
    };
    let mut pairs: BTreeMap<String, String> = BTreeMap::new();
    if let Some(userinfo) = userinfo {
        let (user, password) = match userinfo.split_once(':') {
            Some((user, password)) => (user, Some(password)),
            None => (userinfo, None),
        };
        if !user.is_empty() {
            pairs.insert("user".to_owned(), percent_decode(user)?);
        }
        if let Some(password) = password {
            pairs.insert("password".to_owned(), percent_decode(password)?);
        }
    }
    if !hostport.is_empty() {
        let (host, port) = if let Some(closing) = hostport.strip_prefix('[') {
            let (host, tail) = closing
                .split_once(']')
                .ok_or_else(|| invalid("an IPv6 host needs a closing bracket"))?;
            (host.to_owned(), tail.strip_prefix(':'))
        } else {
            match hostport.rsplit_once(':') {
                Some((host, port)) => (host.to_owned(), Some(port)),
                None => (hostport.to_owned(), None),
            }
        };
        if !host.is_empty() {
            pairs.insert("host".to_owned(), percent_decode(&host)?);
        }
        if let Some(port) = port.filter(|port| !port.is_empty()) {
            pairs.insert("port".to_owned(), port.to_owned());
        }
    }
    if let Some(path) = path.filter(|path| !path.is_empty()) {
        pairs.insert("dbname".to_owned(), percent_decode(path)?);
    }
    if let Some(query) = query {
        for pair in query.split('&').filter(|pair| !pair.is_empty()) {
            let (key, value) = pair
                .split_once('=')
                .ok_or_else(|| invalid("a query parameter needs a key and a value"))?;
            pairs.insert(percent_decode(key)?, percent_decode(value)?);
        }
    }
    LibpqLayer::from_pairs(&pairs)
}

fn parse_key_values(text: &str) -> Result<LibpqLayer> {
    let invalid = |detail: &str| Error::DsnInvalid {
        detail: detail.to_owned(),
    };
    let mut pairs: BTreeMap<String, String> = BTreeMap::new();
    let mut chars = text.chars().peekable();
    loop {
        while chars
            .peek()
            .is_some_and(|character| character.is_whitespace())
        {
            chars.next();
        }
        if chars.peek().is_none() {
            break;
        }
        let mut key = String::new();
        while let Some(&c) = chars.peek() {
            if c == '=' || c.is_whitespace() {
                break;
            }
            key.push(c);
            chars.next();
        }
        while chars
            .peek()
            .is_some_and(|character| character.is_whitespace())
        {
            chars.next();
        }
        if chars.next() != Some('=') {
            return Err(invalid("expected `key=value` pairs separated by spaces"));
        }
        while chars
            .peek()
            .is_some_and(|character| character.is_whitespace())
        {
            chars.next();
        }
        let mut unescaped = String::new();
        if chars.peek() == Some(&'\'') {
            chars.next();
            loop {
                match chars.next() {
                    Some('\\') => match chars.next() {
                        Some(escaped) => unescaped.push(escaped),
                        None => return Err(invalid("a quoted value ended inside an escape")),
                    },
                    Some('\'') => break,
                    Some(c) => unescaped.push(c),
                    None => return Err(invalid("a quoted value has no closing quote")),
                }
            }
        } else {
            while let Some(&c) = chars.peek() {
                if c.is_whitespace() {
                    break;
                }
                if c == '\\' {
                    chars.next();
                    match chars.next() {
                        Some(escaped) => unescaped.push(escaped),
                        None => return Err(invalid("a value ended inside an escape")),
                    }
                    continue;
                }
                unescaped.push(c);
                chars.next();
            }
        }
        if key.is_empty() {
            return Err(invalid("a pair has an empty key"));
        }
        pairs.insert(key, unescaped);
    }
    LibpqLayer::from_pairs(&pairs)
}

fn percent_decode(text: &str) -> Result<String> {
    let bytes = text.as_bytes();
    let mut unescaped_bytes = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        let byte = bytes.get(index).copied().unwrap_or(0);
        if byte == b'%' {
            let pair = bytes
                .get(index + 1..index + 3)
                .and_then(|pair| std::str::from_utf8(pair).ok())
                .and_then(|pair| u8::from_str_radix(pair, 16).ok())
                .ok_or_else(|| Error::DsnInvalid {
                    detail: "a percent escape needs two hex digits".to_owned(),
                })?;
            unescaped_bytes.push(pair);
            index += 3;
        } else {
            unescaped_bytes.push(byte);
            index += 1;
        }
    }
    String::from_utf8(unescaped_bytes).map_err(|_| Error::DsnInvalid {
        detail: "a percent escape produced text that is not UTF-8".to_owned(),
    })
}

pub fn service_file_paths(env: &Environment) -> Vec<PathBuf> {
    let mut paths = Vec::new();
    match env.var("PGSERVICEFILE") {
        Some(path) => paths.push(PathBuf::from(path)),
        None => {
            if let Some(path) = env.in_home(".pg_service.conf") {
                paths.push(path);
            }
        }
    }
    if let Some(directory) = env.var("PGSYSCONFDIR") {
        paths.push(Path::new(directory).join("pg_service.conf"));
    }
    paths
}

pub fn service_section(env: &Environment, name: &str) -> Result<Option<LibpqLayer>> {
    for path in service_file_paths(env) {
        if is_absent(&path)? {
            continue;
        }
        let text = read_capped(&path)?;
        if let Some(pairs) = section_of(&text, name) {
            return LibpqLayer::from_pairs(&pairs).map(Some);
        }
    }
    Ok(None)
}

pub(super) fn unknown_service(env: &Environment, name: &str) -> Error {
    let places: Vec<String> = service_file_paths(env)
        .into_iter()
        .map(|path| {
            let found = match read_capped(&path) {
                Ok(text) => {
                    let sections: Vec<&str> = text
                        .lines()
                        .filter_map(|line| section_name(line.trim()))
                        .collect();
                    if sections.is_empty() {
                        "no section".to_owned()
                    } else {
                        format!("sections: {}", sections.join(", "))
                    }
                }
                Err(_) => "not there".to_owned(),
            };
            format!("{} ({found})", path.display())
        })
        .collect();
    Error::ConfigInvalid {
        setting: "service".to_owned(),
        value: name.to_owned(),
        detail: if places.is_empty() {
            "no service file is known, because neither HOME nor PGSERVICEFILE is set".to_owned()
        } else {
            format!("no section has this name; looked in {}", places.join(", "))
        },
    }
}

fn section_name(line: &str) -> Option<&str> {
    line.strip_prefix('[')
        .and_then(|rest| rest.strip_suffix(']'))
        .map(str::trim)
}

fn section_of(text: &str, wanted: &str) -> Option<BTreeMap<String, String>> {
    let mut is_inside = false;
    let mut pairs = BTreeMap::new();
    let mut is_found = false;
    for raw in text.lines() {
        let line = raw.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        if let Some(name) = section_name(line) {
            if is_inside {
                break;
            }
            is_inside = name == wanted;
            is_found |= is_inside;
            continue;
        }
        if is_inside && let Some((key, value)) = line.split_once('=') {
            pairs.insert(key.trim().to_owned(), value.trim().to_owned());
        }
    }
    is_found.then_some(pairs)
}

pub fn password_file_path(env: &Environment, layer_passfile: Option<&Path>) -> Option<PathBuf> {
    if let Some(path) = layer_passfile {
        return Some(path.to_path_buf());
    }
    if cfg!(windows) {
        env.var("APPDATA")
            .map(|appdata| Path::new(appdata).join("postgresql").join("pgpass.conf"))
    } else {
        env.in_home(".pgpass")
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PasswordFileOutcome {
    Found(Secret),
    NoMatch,
    Missing,
    IgnoredPermissions { path: PathBuf, mode: u32 },
}

pub fn password_from_file(
    path: &Path,
    host: Option<&str>,
    hostaddr: Option<&str>,
    port: u16,
    database: &str,
    user: &str,
) -> Result<PasswordFileOutcome> {
    if is_absent(path)? {
        return Ok(PasswordFileOutcome::Missing);
    }
    let file = open_file(path)?;
    if let Some(mode) = handle_permissions(&file, path)? {
        return Ok(PasswordFileOutcome::IgnoredPermissions {
            path: path.to_path_buf(),
            mode,
        });
    }
    let text = read_capped_handle(file, path)?;
    let host_key = match host {
        Some(host) if !super::presets::is_socket_directory(host) => host,
        _ => hostaddr
            .map(str::trim)
            .filter(|address| !address.is_empty())
            .unwrap_or(LOCALHOST),
    };
    let port_text = port.to_string();
    for raw in text.lines() {
        let line = raw.trim_end_matches(['\r', '\n']);
        if line.trim().is_empty() || line.trim_start().starts_with('#') {
            continue;
        }
        let fields = split_password_line(line);
        if fields.len() < 5 {
            continue;
        }
        let field_matches = |field: &str, want: &str| field == "*" || field == want;
        let (Some(host_field), Some(port_field), Some(database_field), Some(user_field)) =
            (fields.first(), fields.get(1), fields.get(2), fields.get(3))
        else {
            continue;
        };
        if field_matches(host_field, host_key)
            && field_matches(port_field, &port_text)
            && field_matches(database_field, database)
            && field_matches(user_field, user)
        {
            let password = fields
                .get(4..)
                .map(|tail| tail.join(":"))
                .unwrap_or_default();
            return Ok(PasswordFileOutcome::Found(Secret::new(password)));
        }
    }
    Ok(PasswordFileOutcome::NoMatch)
}

fn split_password_line(line: &str) -> Vec<String> {
    let mut fields = Vec::new();
    let mut current = String::new();
    let mut chars = line.chars();
    while let Some(c) = chars.next() {
        match c {
            '\\' => {
                if let Some(next) = chars.next() {
                    current.push(next);
                }
            }
            ':' => {
                fields.push(std::mem::take(&mut current));
            }
            other => current.push(other),
        }
    }
    fields.push(current);
    fields
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::error::ErrorId;
    use std::fs;

    #[test]
    fn the_environment_layer_reads_every_documented_variable() {
        let env = Environment::default()
            .with_var("PGHOST", "db.internal")
            .with_var("PGPORT", "5433")
            .with_var("PGDATABASE", "app")
            .with_var("PGUSER", "reader")
            .with_var("PGSSLMODE", "verify-full")
            .with_var("PGCONNECT_TIMEOUT", "7")
            .with_var("PGCHANNELBINDING", "require")
            .with_var("PGAPPNAME", "custom");
        let layer = LibpqLayer::from_environment(&env).unwrap();
        assert_eq!(layer.host.as_deref(), Some("db.internal"));
        assert_eq!(layer.port, Some(5433));
        assert_eq!(layer.dbname.as_deref(), Some("app"));
        assert_eq!(layer.user.as_deref(), Some("reader"));
        assert_eq!(layer.sslmode, Some(SslMode::VerifyFull));
        assert_eq!(layer.connect_timeout, Some(Duration::from_secs(7)));
        assert_eq!(layer.channel_binding, Some(ChannelBinding::Require));
        assert_eq!(layer.application_name.as_deref(), Some("custom"));
    }

    #[test]
    fn an_invalid_environment_value_is_refused_and_named_by_its_variable() {
        let env = Environment::default()
            .with_var("PGHOST", "a,b")
            .with_var("PGSSLMODE", "verify-full");
        let error = LibpqLayer::from_environment(&env).unwrap_err();
        assert!(error.to_string().contains("PGHOST"), "{error}");
        let env = Environment::default().with_var("PGCONNECT_TIMEOUT", "10s");
        let error = LibpqLayer::from_environment(&env).unwrap_err();
        assert!(error.to_string().contains("PGCONNECT_TIMEOUT"), "{error}");
        let env = Environment::default().with_var("PGREQUIREAUTH", "scram-sha-256");
        let error = LibpqLayer::from_environment(&env).unwrap_err();
        assert!(error.to_string().contains("PGREQUIREAUTH"), "{error}");
    }

    #[test]
    fn libpq_keywords_are_honored_ignored_or_refused_but_never_silently_dropped() {
        let layer = parse_dsn(
            "host=db port=5432 sslmode=require sslnegotiation=direct keepalives=1 client_encoding=UTF8 fallback_application_name=tool gssencmode=disable sslcertmode=allow ssl_min_protocol_version=TLSv1.2",
        )
        .unwrap();
        assert_eq!(layer.sslnegotiation, Some(SslNegotiation::Direct));
        assert_eq!(layer.application_name.as_deref(), Some("tool"));
        assert_eq!(layer.ignored_keys, ["client_encoding", "keepalives"]);
        for refused in [
            "host=db require_auth=scram-sha-256",
            "host=db sslcrl=/etc/crl.pem",
            "host=db gssencmode=require",
            "host=db sslcertmode=require",
            "host=db ssl_min_protocol_version=TLSv1.3",
            "host=db min_protocol_version=3.2",
            "host=db sslmodee=require",
        ] {
            assert!(parse_dsn(refused).is_err(), "{refused} was accepted");
        }
        assert!(parse_dsn("postgresql://db/app?sslnegotiation=sideways").is_err());
    }

    #[test]
    fn a_uri_dsn_yields_every_component() {
        let layer = parse_dsn(
            "postgresql://rea%20der:p%40ss@db.internal:5433/app?sslmode=require&connect_timeout=3",
        )
        .unwrap();
        assert_eq!(layer.user.as_deref(), Some("rea der"));
        assert_eq!(layer.password.as_ref().map(Secret::expose), Some("p@ss"));
        assert_eq!(layer.host.as_deref(), Some("db.internal"));
        assert_eq!(layer.port, Some(5433));
        assert_eq!(layer.dbname.as_deref(), Some("app"));
        assert_eq!(layer.sslmode, Some(SslMode::Require));
        assert_eq!(layer.connect_timeout, Some(Duration::from_secs(3)));
    }

    #[test]
    fn an_ipv6_uri_host_keeps_its_brackets_out_of_the_host() {
        let layer = parse_dsn("postgres://[::1]:5432/app").unwrap();
        assert_eq!(layer.host.as_deref(), Some("::1"));
        assert_eq!(layer.port, Some(5432));
    }

    #[test]
    fn a_socket_uri_with_a_percent_encoded_directory_works() {
        let layer = parse_dsn("postgresql://%2Ftmp/app").unwrap();
        assert_eq!(layer.host.as_deref(), Some("/tmp"));
        assert_eq!(layer.dbname.as_deref(), Some("app"));
    }

    #[test]
    fn a_key_value_dsn_handles_quotes_and_escapes() {
        let layer =
            parse_dsn("host=/tmp dbname=app user=u password='it\\'s' options='-c search_path=x'")
                .unwrap();
        assert_eq!(layer.host.as_deref(), Some("/tmp"));
        assert_eq!(layer.dbname.as_deref(), Some("app"));
        assert_eq!(layer.password.as_ref().map(Secret::expose), Some("it's"));
        assert_eq!(layer.options.as_deref(), Some("-c search_path=x"));
    }

    #[test]
    fn a_broken_dsn_is_refused_with_the_dsn_id() {
        assert_eq!(
            parse_dsn("postgresql://[::1/app").unwrap_err().id(),
            ErrorId::DsnInvalid
        );
        assert_eq!(parse_dsn("host").unwrap_err().id(), ErrorId::DsnInvalid);
        assert_eq!(
            parse_dsn("postgresql://a%zz@h/d").unwrap_err().id(),
            ErrorId::DsnInvalid
        );
    }

    #[test]
    fn a_host_list_is_refused() {
        let error = parse_dsn("host=a,b dbname=x").unwrap_err();
        assert_eq!(error.id(), ErrorId::ConfigInvalid);
    }

    #[test]
    fn the_upper_layer_wins_field_by_field() {
        let lower = LibpqLayer {
            host: Some("lower".to_owned()),
            port: Some(1),
            ..LibpqLayer::default()
        };
        let upper = LibpqLayer {
            host: Some("upper".to_owned()),
            ..LibpqLayer::default()
        };
        let merged = upper.over(lower);
        assert_eq!(merged.host.as_deref(), Some("upper"));
        assert_eq!(merged.port, Some(1));
    }

    #[test]
    fn a_service_section_is_read_from_the_user_file_before_the_system_file() {
        let directory = tempfile::tempdir().unwrap();
        let user_file = directory.path().join("user.conf");
        fs::write(&user_file, "# user\n[staging]\nhost=user-host\nport=5433\n").unwrap();
        let system_directory = directory.path().join("sys");
        fs::create_dir_all(&system_directory).unwrap();
        fs::write(
            system_directory.join("pg_service.conf"),
            "[staging]\nhost=system-host\n[other]\nhost=other-host\n",
        )
        .unwrap();
        let env = Environment::default()
            .with_var("PGSERVICEFILE", user_file.to_str().unwrap())
            .with_var("PGSYSCONFDIR", system_directory.to_str().unwrap());
        let staging = service_section(&env, "staging").unwrap().unwrap();
        assert_eq!(staging.host.as_deref(), Some("user-host"));
        assert_eq!(staging.port, Some(5433));
        let other = service_section(&env, "other").unwrap().unwrap();
        assert_eq!(other.host.as_deref(), Some("other-host"));
        assert!(service_section(&env, "missing").unwrap().is_none());
    }

    #[cfg(unix)]
    fn private_file(directory: &Path, name: &str, text: &str) -> PathBuf {
        use std::os::unix::fs::PermissionsExt;
        let path = directory.join(name);
        fs::write(&path, text).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
        path
    }

    #[cfg(unix)]
    #[test]
    fn the_password_file_matches_by_field_with_wildcards_and_escapes() {
        let directory = tempfile::tempdir().unwrap();
        let path = private_file(
            directory.path(),
            "pgpass",
            "# comment\ndb.internal:5432:app:reader:first\n*:*:app:writer:se\\:cret\nlocalhost:*:*:*:local\n",
        );
        let found =
            password_from_file(&path, Some("db.internal"), None, 5432, "app", "reader").unwrap();
        assert_eq!(
            found,
            PasswordFileOutcome::Found(Secret::new("first".to_owned()))
        );
        let escaped =
            password_from_file(&path, Some("other"), None, 5433, "app", "writer").unwrap();
        assert_eq!(
            escaped,
            PasswordFileOutcome::Found(Secret::new("se:cret".to_owned()))
        );
        let socket = password_from_file(&path, None, None, 5432, "any", "anyone").unwrap();
        assert_eq!(
            socket,
            PasswordFileOutcome::Found(Secret::new("local".to_owned()))
        );
        let socket_outcome =
            password_from_file(&path, Some("/tmp"), None, 5432, "any", "anyone").unwrap();
        assert_eq!(
            socket_outcome,
            PasswordFileOutcome::Found(Secret::new("local".to_owned()))
        );
        let none = password_from_file(&path, Some("nope"), None, 1, "x", "y").unwrap();
        assert_eq!(none, PasswordFileOutcome::NoMatch);
    }

    #[cfg(unix)]
    #[test]
    fn a_localhost_entry_is_not_released_to_a_chosen_address() {
        let directory = tempfile::tempdir().unwrap();
        let path = private_file(
            directory.path(),
            "pgpass",
            "localhost:*:*:*:local\n10.0.0.7:5432:*:*:address\n",
        );
        let chosen =
            password_from_file(&path, None, Some("10.0.0.7"), 5432, "app", "reader").unwrap();
        assert_eq!(
            chosen,
            PasswordFileOutcome::Found(Secret::new("address".to_owned()))
        );
        let unlisted =
            password_from_file(&path, None, Some("10.0.0.8"), 5432, "app", "reader").unwrap();
        assert_eq!(unlisted, PasswordFileOutcome::NoMatch);
    }

    #[cfg(unix)]
    #[test]
    fn a_password_file_readable_by_others_is_ignored_not_refused() {
        use std::os::unix::fs::PermissionsExt;
        let directory = tempfile::tempdir().unwrap();
        let path = private_file(directory.path(), "pgpass", "*:*:*:*:pw\n");
        fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();
        let outcome = password_from_file(&path, None, None, 5432, "a", "b").unwrap();
        assert!(matches!(
            outcome,
            PasswordFileOutcome::IgnoredPermissions { mode: 0o644, .. }
        ));
    }

    #[test]
    fn a_missing_password_file_is_reported_as_missing() {
        let directory = tempfile::tempdir().unwrap();
        let outcome =
            password_from_file(&directory.path().join("none"), None, None, 5432, "a", "b").unwrap();
        assert_eq!(outcome, PasswordFileOutcome::Missing);
    }

    #[test]
    fn the_password_file_path_honors_the_layer_then_the_home() {
        let env = Environment::default().with_home("/home/u".into());
        assert_eq!(
            password_file_path(&env, Some(Path::new("/x/pgpass"))),
            Some(PathBuf::from("/x/pgpass"))
        );
        if cfg!(unix) {
            assert_eq!(
                password_file_path(&env, None),
                Some(PathBuf::from("/home/u/.pgpass"))
            );
        }
    }
}

#[cfg(test)]
mod properties {
    use proptest::prelude::*;

    use super::*;

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(512))]

        #[test]
        fn any_text_parses_as_a_dsn_or_is_refused_without_a_panic(text in "\\PC{0,120}") {
            let _ = parse_dsn(&text);
        }

        #[test]
        fn a_url_dsn_round_trips_its_parts(
            user in "[a-z][a-z0-9_]{0,11}",
            host in "[a-z][a-z0-9.-]{0,20}",
            port in 1u16..=65535,
            database in "[a-z][a-z0-9_]{0,15}",
        ) {
            let text = format!("postgresql://{user}@{host}:{port}/{database}");
            let layer = parse_dsn(&text).unwrap();
            prop_assert_eq!(layer.user.as_deref(), Some(user.as_str()));
            prop_assert_eq!(layer.host.as_deref(), Some(host.as_str()));
            prop_assert_eq!(layer.port, Some(port));
            prop_assert_eq!(layer.dbname.as_deref(), Some(database.as_str()));
        }
    }
}
