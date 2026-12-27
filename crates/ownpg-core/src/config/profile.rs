use std::collections::BTreeMap;
use std::fs;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use super::{
    AuditFailure, ChannelBinding, FILE_CAP_BYTES, KeychainScope, Mode, PROFILE_FORMAT, ResultText,
    SshTransport, SslMode, SslNegotiation, ToolGroup, upkeep,
};
use crate::error::{Error, Result};

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ProfileFile {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub format: Option<u32>,
    #[serde(default)]
    pub profiles: BTreeMap<String, ProfileEntry>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ProfileEntry {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mode: Option<Mode>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub database: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub schema: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dsn: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub service: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub host: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hostaddr: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub port: Option<u16>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub user: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub password: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub password_env: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub password_keychain: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub keychain_scope: Option<KeychainScope>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub result_text: Option<ResultText>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sslmode: Option<SslMode>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sslrootcert: Option<PathBuf>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sslcert: Option<PathBuf>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sslkey: Option<PathBuf>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub channel_binding: Option<ChannelBinding>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sslnegotiation: Option<SslNegotiation>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub connect_timeout_seconds: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub application_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub options: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pooled: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub statement_timeout_seconds: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lock_timeout_seconds: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub transaction_timeout_seconds: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub handle_expiry_seconds: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cursor_expiry_seconds: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub row_cap: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub byte_cap: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub strict_role: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tools: Option<Vec<ToolGroup>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub allow_masking_changes: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub require_migration_approval: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub audit: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub audit_path: Option<PathBuf>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub audit_max_bytes: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub audit_keep_file_count: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub audit_keep_days: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub audit_on_failure: Option<AuditFailure>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pg_bindir: Option<PathBuf>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output_dir: Option<PathBuf>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub no_input: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ssh: Option<SshEntry>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub http: Option<super::http::HttpEntry>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SshEntry {
    pub host: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub port: Option<u16>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub user: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub key_file: Option<PathBuf>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub password_env: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub passphrase_keychain: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub trust_new_host: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub transport: Option<SshTransport>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub jump: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub known_hosts: Option<PathBuf>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub config_file: Option<PathBuf>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub connect_timeout_seconds: Option<u64>,
}

fn count_from(folder: &Path, path: &mut Option<PathBuf>) {
    if let Some(path) = path
        && !path.as_os_str().is_empty()
        && path.is_relative()
        && !path.starts_with("~")
    {
        *path = folder.join(&*path);
    }
}

impl ProfileEntry {
    pub(super) fn count_paths_from(&mut self, folder: &Path) {
        if self.sslrootcert.as_deref() != Some(Path::new(PLATFORM_TRUST_STORE)) {
            count_from(folder, &mut self.sslrootcert);
        }
        for path in [
            &mut self.sslcert,
            &mut self.sslkey,
            &mut self.audit_path,
            &mut self.pg_bindir,
            &mut self.output_dir,
        ] {
            count_from(folder, path);
        }
        if let Some(ssh) = &mut self.ssh {
            count_from(folder, &mut ssh.key_file);
            count_from(folder, &mut ssh.known_hosts);
            count_from(folder, &mut ssh.config_file);
        }
        if let Some(http) = &mut self.http {
            count_from(folder, &mut http.tokens_file);
            count_from(folder, &mut http.state_key_file);
        }
    }
}

impl ProfileFile {
    pub fn load(path: &Path) -> Result<Option<Self>> {
        Ok(ProfileText::load(path)?.map(|profiles| profiles.file))
    }

    fn parse(text: &str, path: &Path) -> Result<Self> {
        let parsed: Self = toml::from_str(text).map_err(|error| Error::ConfigMalformed {
            path: path.to_path_buf(),
            line: error.span().map(|span| line_of(text, span.start)),
            detail: error.message().to_owned(),
        })?;
        let format = parsed.format.unwrap_or(PROFILE_FORMAT);
        if format > PROFILE_FORMAT {
            return Err(Error::ConfigFormat {
                path: path.to_path_buf(),
                found: format,
                supported: PROFILE_FORMAT,
            });
        }
        Ok(parsed)
    }

    pub fn save(&self, path: &Path) -> Result<()> {
        let mut on_disk = self.clone();
        on_disk.format = Some(PROFILE_FORMAT);
        let text = toml::to_string_pretty(&on_disk).map_err(|error| Error::ConfigUnwritable {
            path: path.to_path_buf(),
            source: std::io::Error::other(error.to_string()),
        })?;
        write_private(path, text.as_bytes())
    }

    pub fn profile(&self, name: &str, path: &Path) -> Result<&ProfileEntry> {
        self.profiles
            .get(name)
            .ok_or_else(|| Error::ProfileUnknown {
                name: name.to_owned(),
                path: path.to_path_buf(),
                known_names: self.profiles.keys().cloned().collect(),
            })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StoredSecret {
    Password,
    SshPassphrase,
}

impl StoredSecret {
    #[must_use]
    pub const fn setting(self) -> &'static str {
        match self {
            Self::Password => "password_keychain",
            Self::SshPassphrase => "ssh.passphrase_keychain",
        }
    }

    #[must_use]
    pub const fn store_command(self) -> &'static str {
        match self {
            Self::Password => "config set-password",
            Self::SshPassphrase => "config set-ssh-passphrase",
        }
    }

    #[must_use]
    pub const fn remove_command(self) -> &'static str {
        match self {
            Self::Password => "config unset-password",
            Self::SshPassphrase => "config unset-ssh-passphrase",
        }
    }
}

pub struct ProfileText {
    path: PathBuf,
    text: String,
    file: ProfileFile,
}

impl std::fmt::Debug for ProfileText {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ProfileText")
            .field("path", &self.path)
            .finish_non_exhaustive()
    }
}

impl ProfileText {
    pub fn load(path: &Path) -> Result<Option<Self>> {
        if is_absent(path)? {
            return Ok(None);
        }
        let text = read_capped_handle(open_private(path)?, path)?;
        let file = ProfileFile::parse(&text, path)?;
        Ok(Some(Self {
            path: path.to_path_buf(),
            text,
            file,
        }))
    }

    #[must_use]
    pub const fn file(&self) -> &ProfileFile {
        &self.file
    }

    pub fn with_secret(
        &self,
        profile: &str,
        secret: StoredSecret,
        is_in_keychain: bool,
    ) -> Result<String> {
        let wanted = is_in_keychain.then_some(true);
        let changed = match secret {
            StoredSecret::Password if is_in_keychain => upkeep::set_keys(
                &self.text,
                &["profiles", profile],
                &[("password_keychain", wanted), ("password", None)],
            ),
            StoredSecret::Password => upkeep::set_keys(
                &self.text,
                &["profiles", profile],
                &[("password_keychain", wanted)],
            ),
            StoredSecret::SshPassphrase => upkeep::set_keys(
                &self.text,
                &["profiles", profile, "ssh"],
                &[("passphrase_keychain", wanted)],
            ),
        };
        changed.ok_or_else(|| Error::ConfigUnwritable {
            path: self.path.clone(),
            source: std::io::Error::other(format!(
                "`{}` of profile `{profile}` cannot be changed in this file without a change of other lines; {} it by hand",
                secret.setting(),
                if is_in_keychain { "set" } else { "remove" }
            )),
        })
    }

    pub fn save(&self, text: &str) -> Result<()> {
        if text == self.text {
            return Ok(());
        }
        let unwritable = |source: std::io::Error| Error::ConfigUnwritable {
            path: self.path.clone(),
            source,
        };
        let real = real_file(&self.path).map_err(unwritable)?;
        let like = fs::metadata(&real).map_err(unwritable)?;
        upkeep::replace(&real, text, &like, &self.text).map_err(|error| {
            unwritable(if error.kind() == std::io::ErrorKind::ResourceBusy {
                std::io::Error::new(
                    std::io::ErrorKind::ResourceBusy,
                    "the file was changed while this command worked, so it stays as it is",
                )
            } else {
                error
            })
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Starter {
    pub has_replaced: bool,
    pub backup: Option<PathBuf>,
}

pub fn write_starter(path: &Path, should_replace: bool) -> Result<Starter> {
    let is_first = is_absent(path)?;
    if is_first || !should_replace {
        create_private(path, PROFILE_TEMPLATE.as_bytes())?;
        return Ok(Starter {
            has_replaced: false,
            backup: None,
        });
    }
    let unwritable = |source: std::io::Error| Error::ConfigUnwritable {
        path: path.to_path_buf(),
        source,
    };
    let real = real_file(path).map_err(unwritable)?;
    let previous = fs::read(&real).map_err(|source| Error::ConfigUnreadable {
        path: path.to_path_buf(),
        source,
    })?;
    let backup = if previous == PROFILE_TEMPLATE.as_bytes() {
        None
    } else {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs();
        let name = upkeep::keep_old_file(&real, &previous, now).ok_or_else(|| {
            unwritable(std::io::Error::other(
                "no copy of the old file could be written beside it, so nothing was replaced",
            ))
        })?;
        Some(real.with_file_name(name))
    };
    write_private(&real, PROFILE_TEMPLATE.as_bytes())?;
    Ok(Starter {
        has_replaced: true,
        backup,
    })
}

#[must_use]
pub fn copies_with_a_password(path: &Path) -> Vec<PathBuf> {
    let real = real_file(path).unwrap_or_else(|_| path.to_path_buf());
    let (Some(folder), Some(name), Some(stem)) = (
        real.parent(),
        real.file_name().map(|name| name.to_string_lossy()),
        real.file_stem().map(|stem| stem.to_string_lossy()),
    ) else {
        return Vec::new();
    };
    let is_a_copy = |found: &str| {
        found != name
            && (found == format!("{name}.bak")
                || found
                    .strip_prefix(&*stem)
                    .and_then(|rest| rest.strip_prefix(".2"))
                    .is_some_and(|rest| rest.starts_with(|digit: char| digit.is_ascii_digit())))
    };
    let mut copies: Vec<PathBuf> = fs::read_dir(folder)
        .into_iter()
        .flatten()
        .filter_map(std::result::Result::ok)
        .filter(|found| is_a_copy(&found.file_name().to_string_lossy()))
        .map(|found| found.path())
        .filter(|copy| {
            read_capped(copy)
                .ok()
                .and_then(|text| text.parse::<toml::Table>().ok())
                .is_some_and(|table| names_a_password(&table))
        })
        .collect();
    copies.sort();
    copies
}

fn names_a_password(table: &toml::Table) -> bool {
    table
        .get("profiles")
        .and_then(toml::Value::as_table)
        .is_some_and(|profiles| {
            profiles.values().any(|profile| {
                profile
                    .as_table()
                    .is_some_and(|profile| profile.contains_key("password"))
            })
        })
}

pub fn is_absent(path: &Path) -> Result<bool> {
    match fs::symlink_metadata(path) {
        Ok(_) => Ok(false),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(true),
        Err(source) => Err(Error::ConfigUnreadable {
            path: path.to_path_buf(),
            source,
        }),
    }
}

fn real_file(path: &Path) -> std::io::Result<PathBuf> {
    let is_link = fs::symlink_metadata(path).is_ok_and(|metadata| metadata.is_symlink());
    if !is_link {
        return Ok(path.to_path_buf());
    }
    fs::canonicalize(path).map_err(|error| {
        if error.kind() == std::io::ErrorKind::NotFound {
            std::io::Error::new(
                std::io::ErrorKind::NotFound,
                "this is a link to a file that is not there; correct the link or remove it",
            )
        } else {
            error
        }
    })
}

pub(crate) const PLATFORM_TRUST_STORE: &str = "system";

pub const PROFILE_TEMPLATE: &str = r#"format = 1

[profiles.local]
database = "your-database"
"#;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KeyTable {
    pub table: &'static str,
    pub keys: Vec<String>,
}

#[must_use]
pub fn key_reference() -> Vec<KeyTable> {
    let schema = serde_json::to_value(schemars::schema_for!(ProfileFile)).unwrap_or_default();
    let names = |pointer: &str| -> Vec<String> {
        schema
            .pointer(pointer)
            .and_then(serde_json::Value::as_object)
            .map(|properties| properties.keys().cloned().collect())
            .unwrap_or_default()
    };
    vec![
        KeyTable {
            table: "profiles.<name>",
            keys: names("/$defs/ProfileEntry/properties"),
        },
        KeyTable {
            table: "profiles.<name>.ssh",
            keys: names("/$defs/SshEntry/properties"),
        },
        KeyTable {
            table: "profiles.<name>.http",
            keys: names("/$defs/HttpEntry/properties"),
        },
    ]
}

pub fn open_file(path: &Path) -> Result<fs::File> {
    fs::File::open(path).map_err(|source| Error::ConfigUnreadable {
        path: path.to_path_buf(),
        source,
    })
}

pub fn read_capped(path: &Path) -> Result<String> {
    read_capped_handle(open_file(path)?, path)
}

pub fn read_capped_handle(file: fs::File, path: &Path) -> Result<String> {
    let bytes = read_capped_bytes(file, path)?;
    String::from_utf8(bytes).map_err(|error| Error::ConfigUnreadable {
        path: path.to_path_buf(),
        source: std::io::Error::new(std::io::ErrorKind::InvalidData, error),
    })
}

pub fn read_capped_bytes(mut file: fs::File, path: &Path) -> Result<Vec<u8>> {
    let mut buffer = Vec::new();
    Read::by_ref(&mut file)
        .take(FILE_CAP_BYTES + 1)
        .read_to_end(&mut buffer)
        .map_err(|source| Error::ConfigUnreadable {
            path: path.to_path_buf(),
            source,
        })?;
    if buffer.len() as u64 > FILE_CAP_BYTES {
        return Err(Error::ConfigTooLarge {
            path: path.to_path_buf(),
            cap_bytes: FILE_CAP_BYTES,
        });
    }
    Ok(buffer)
}

#[cfg(unix)]
fn shared_mode(raw: u32) -> Option<u32> {
    let mode = raw & 0o777;
    (mode & 0o077 != 0).then_some(mode)
}

#[cfg(unix)]
pub fn open_permissions(path: &Path) -> Result<Option<u32>> {
    use std::os::unix::fs::MetadataExt;
    let metadata = fs::metadata(path).map_err(|source| Error::ConfigUnreadable {
        path: path.to_path_buf(),
        source,
    })?;
    Ok(shared_mode(metadata.mode()))
}

#[cfg(not(unix))]
pub fn open_permissions(_path: &Path) -> Result<Option<u32>> {
    Ok(None)
}

#[cfg(unix)]
pub fn handle_permissions(file: &fs::File, path: &Path) -> Result<Option<u32>> {
    use std::os::unix::fs::MetadataExt;
    let metadata = file.metadata().map_err(|source| Error::ConfigUnreadable {
        path: path.to_path_buf(),
        source,
    })?;
    Ok(shared_mode(metadata.mode()))
}

#[cfg(not(unix))]
pub fn handle_permissions(_file: &fs::File, _path: &Path) -> Result<Option<u32>> {
    Ok(None)
}

pub fn open_private(path: &Path) -> Result<fs::File> {
    let file = open_file(path)?;
    match handle_permissions(&file, path)? {
        Some(mode) => Err(Error::ConfigPermissions {
            path: path.to_path_buf(),
            mode,
        }),
        None => Ok(file),
    }
}

const TEMPORARY_PREFIX: &str = ".ownpg-";
const STALE_TEMPORARY_AGE: std::time::Duration = std::time::Duration::from_secs(86_400);

pub fn write_private(path: &Path, bytes: &[u8]) -> Result<()> {
    write_private_file(path, bytes, true)
}

pub fn create_private(path: &Path, bytes: &[u8]) -> Result<()> {
    write_private_file(path, bytes, false)
}

fn write_private_file(path: &Path, bytes: &[u8], should_replace: bool) -> Result<()> {
    let unwritable = |source: std::io::Error| Error::ConfigUnwritable {
        path: path.to_path_buf(),
        source,
    };
    let target = if should_replace {
        real_file(path).map_err(unwritable)?
    } else {
        path.to_path_buf()
    };
    let directory = target
        .parent()
        .ok_or_else(|| unwritable(std::io::Error::other("the path has no parent directory")))?;
    create_private_directory(directory).map_err(unwritable)?;
    sweep_stale_temporaries(directory, TEMPORARY_PREFIX);
    let mut temporary = tempfile::Builder::new()
        .prefix(TEMPORARY_PREFIX)
        .tempfile_in(directory)
        .map_err(unwritable)?;
    temporary.write_all(bytes).map_err(unwritable)?;
    temporary.flush().map_err(unwritable)?;
    temporary.as_file().sync_all().map_err(unwritable)?;
    restrict_to_owner(temporary.path()).map_err(unwritable)?;
    if should_replace {
        temporary
            .persist(&target)
            .map_err(|error| unwritable(error.error))?;
    } else {
        temporary.persist_noclobber(&target).map_err(|error| {
            if error.error.kind() == std::io::ErrorKind::AlreadyExists {
                unwritable(std::io::Error::new(
                    std::io::ErrorKind::AlreadyExists,
                    "the file exists; pass --force to replace it",
                ))
            } else {
                unwritable(error.error)
            }
        })?;
    }
    sync_directory(directory);
    Ok(())
}

#[cfg(unix)]
pub(crate) fn sync_directory(directory: &Path) {
    if let Ok(handle) = fs::File::open(directory)
        && let Err(error) = handle.sync_all()
    {
        tracing::debug!(%error, directory = %directory.display(), "the directory entry could not be flushed");
    }
}

#[cfg(not(unix))]
pub(crate) fn sync_directory(_directory: &Path) {}

pub(crate) fn sweep_stale_temporaries(directory: &Path, prefix: &str) {
    let Ok(entries) = fs::read_dir(directory) else {
        return;
    };
    for directory_entry in entries.flatten() {
        let name = directory_entry.file_name();
        if !name.to_string_lossy().starts_with(prefix) {
            continue;
        }
        let Ok(metadata) = fs::symlink_metadata(directory_entry.path()) else {
            continue;
        };
        let stale = metadata
            .modified()
            .ok()
            .and_then(|modified| modified.elapsed().ok())
            .is_some_and(|age| age > STALE_TEMPORARY_AGE);
        if metadata.is_file()
            && stale
            && let Err(error) = fs::remove_file(directory_entry.path())
        {
            tracing::warn!(%error, path = %directory_entry.path().display(), "a stale temporary file could not be removed");
        }
    }
}

pub fn lock_profiles(path: &Path) -> Result<fs::File> {
    let mut lock_name = path.as_os_str().to_owned();
    lock_name.push(".lock");
    let lock_path = std::path::PathBuf::from(lock_name);
    let unwritable = |source: std::io::Error| Error::ConfigUnwritable {
        path: lock_path.clone(),
        source,
    };
    if let Some(directory) = lock_path.parent() {
        create_private_directory(directory).map_err(unwritable)?;
    }
    let mut options = fs::OpenOptions::new();
    options.create(true).truncate(false).write(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let file = options.open(&lock_path).map_err(unwritable)?;
    match file.try_lock() {
        Ok(()) => Ok(file),
        Err(fs::TryLockError::WouldBlock) => Err(unwritable(std::io::Error::new(
            std::io::ErrorKind::ResourceBusy,
            "another ownpg config command is changing the profile file; try again when it finishes",
        ))),
        Err(fs::TryLockError::Error(source)) => Err(unwritable(source)),
    }
}

pub fn create_private_directory(directory: &Path) -> std::io::Result<()> {
    if directory.as_os_str().is_empty() || directory.is_dir() {
        return Ok(());
    }
    let mut builder = fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    builder.create(directory)?;
    restrict_directory_to_owner(directory)
}

#[cfg(unix)]
fn restrict_to_owner(path: &Path) -> std::io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    fs::set_permissions(path, fs::Permissions::from_mode(0o600))
}

#[cfg(not(unix))]
fn restrict_to_owner(_path: &Path) -> std::io::Result<()> {
    Ok(())
}

#[cfg(unix)]
fn restrict_directory_to_owner(path: &Path) -> std::io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    fs::set_permissions(path, fs::Permissions::from_mode(0o700))
}

#[cfg(not(unix))]
fn restrict_directory_to_owner(_path: &Path) -> std::io::Result<()> {
    Ok(())
}

fn line_of(text: &str, offset: usize) -> usize {
    text.get(..offset).map_or(1, |head| {
        head.bytes().filter(|byte| *byte == b'\n').count() + 1
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn property_names(schema: &serde_json::Value, pointer: &str) -> Vec<String> {
        schema
            .pointer(pointer)
            .and_then(serde_json::Value::as_object)
            .map(|properties| properties.keys().cloned().collect())
            .unwrap_or_default()
    }

    #[test]
    fn the_starter_template_parses_and_carries_no_comment_lines() {
        let parsed: ProfileFile = toml::from_str(PROFILE_TEMPLATE).unwrap();
        assert_eq!(parsed.format, Some(PROFILE_FORMAT));
        assert_eq!(
            parsed.profiles["local"],
            ProfileEntry {
                database: Some("your-database".to_owned()),
                ..ProfileEntry::default()
            }
        );
        assert!(
            PROFILE_TEMPLATE
                .lines()
                .all(|line| !line.trim_start().starts_with('#'))
        );
    }

    #[test]
    fn the_key_reference_lists_every_table_with_its_keys() {
        let reference = key_reference();
        let tables: Vec<&str> = reference
            .iter()
            .map(|table_entry| table_entry.table)
            .collect();
        assert_eq!(
            tables,
            [
                "profiles.<name>",
                "profiles.<name>.ssh",
                "profiles.<name>.http"
            ]
        );
        let profile = &reference[0].keys;
        for key in [
            "mode",
            "database",
            "schema",
            "audit_keep_file_count",
            "ssh",
            "http",
        ] {
            assert!(profile.iter().any(|known| known == key), "{key} missing");
        }
        assert!(reference[1].keys.iter().any(|key| key == "host"));
        assert!(reference[2].keys.iter().any(|key| key == "bind"));
        let schema = serde_json::to_value(schemars::schema_for!(ProfileFile)).unwrap();
        assert_eq!(
            reference[0].keys,
            property_names(&schema, "/$defs/ProfileEntry/properties")
        );
    }

    #[test]
    fn the_profile_keys_are_pinned_to_the_profile_format() {
        let schema = serde_json::to_value(schemars::schema_for!(ProfileFile)).unwrap();
        let mut keys = Vec::new();
        keys.push(format!("format {PROFILE_FORMAT}"));
        keys.push(format!(
            "profile: {}",
            property_names(&schema, "/$defs/ProfileEntry/properties").join(", ")
        ));
        keys.push(format!(
            "ssh: {}",
            property_names(&schema, "/$defs/SshEntry/properties").join(", ")
        ));
        keys.push(format!(
            "http: {}",
            property_names(&schema, "/$defs/HttpEntry/properties").join(", ")
        ));
        insta::assert_snapshot!(
            format!("profile-keys-format-{PROFILE_FORMAT}"),
            keys.join("\n")
        );
    }
    use crate::error::ErrorId;

    fn temporary_file(name: &str, text: &str) -> (tempfile::TempDir, PathBuf) {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join(name);
        fs::write(&path, text).unwrap();
        restrict_to_owner(&path).unwrap();
        (directory, path)
    }

    #[cfg(unix)]
    #[test]
    fn only_a_file_that_is_not_there_counts_as_absent() {
        use std::os::unix::fs::PermissionsExt;
        let directory = tempfile::tempdir().unwrap();
        let link = directory.path().join("profiles.toml");
        std::os::unix::fs::symlink(directory.path().join("gone.toml"), &link).unwrap();
        let error = ProfileFile::load(&link).unwrap_err();
        assert_eq!(error.id(), ErrorId::ConfigUnreadable);
        let error = write_starter(&link, true).unwrap_err();
        assert_eq!(error.id(), ErrorId::ConfigUnwritable);
        assert!(link.is_symlink());
        let closed = directory.path().join("closed");
        fs::create_dir(&closed).unwrap();
        fs::set_permissions(&closed, fs::Permissions::from_mode(0o000)).unwrap();
        let is_open_to_this_user = fs::read_dir(&closed).is_ok();
        let outcome = ProfileFile::load(&closed.join("profiles.toml"));
        fs::set_permissions(&closed, fs::Permissions::from_mode(0o700)).unwrap();
        if !is_open_to_this_user {
            assert_eq!(outcome.unwrap_err().id(), ErrorId::ConfigUnreadable);
        }
    }

    #[test]
    fn two_forced_starters_keep_the_real_file_and_an_unreadable_one_stops_the_command() {
        let (directory, path) = temporary_file("profiles.toml", "[profiles.real]\nport = 1\n");
        let first = write_starter(&path, true).unwrap();
        assert!(first.has_replaced);
        let kept = first.backup.unwrap();
        let second = write_starter(&path, true).unwrap();
        assert_eq!(second.backup, None);
        assert_eq!(
            fs::read_to_string(&kept).unwrap(),
            "[profiles.real]\nport = 1\n"
        );
        assert_eq!(fs::read_to_string(&path).unwrap(), PROFILE_TEMPLATE);
        fs::write(&path, "[profiles.other]\n").unwrap();
        let third = write_starter(&path, true).unwrap().backup.unwrap();
        assert_ne!(third, kept);
        assert!(write_starter(&path, false).is_err());
        let folder = directory.path().join("a-folder.toml");
        fs::create_dir(&folder).unwrap();
        let error = write_starter(&folder, true).unwrap_err();
        assert_eq!(error.id(), ErrorId::ConfigUnreadable);
        assert!(folder.is_dir());
    }

    const COMMENTED: &str = "# mine\nformat = 1\n\n[profiles.zoo] # first\ndatabase = \"zoo\"\n# the old one\npassword = \"plain\"\n\n[profiles.app]\ndatabase = \"app\"\n\n[profiles.app.ssh]\nhost = \"bastion\" # near\n";

    #[test]
    fn a_stored_secret_changes_its_own_lines_and_nothing_else() {
        let (_dir, path) = temporary_file("profiles.toml", COMMENTED);
        let profiles = ProfileText::load(&path).unwrap().unwrap();
        let stored = profiles
            .with_secret("zoo", StoredSecret::Password, true)
            .unwrap();
        assert_eq!(
            stored,
            COMMENTED.replace("password = \"plain\"", "password_keychain = true")
        );
        profiles.save(&stored).unwrap();
        let profiles = ProfileText::load(&path).unwrap().unwrap();
        let entry = profiles.file().profile("zoo", &path).unwrap();
        assert_eq!(entry.password_keychain, Some(true));
        assert_eq!(entry.password, None);
        let cleared = profiles
            .with_secret("zoo", StoredSecret::Password, false)
            .unwrap();
        assert_eq!(cleared, COMMENTED.replace("password = \"plain\"\n", ""));
        let ssh = profiles
            .with_secret("app", StoredSecret::SshPassphrase, true)
            .unwrap();
        assert_eq!(
            ssh,
            format!("{stored}passphrase_keychain = true\n"),
            "the last line of the ssh table"
        );
        assert!(!format!("{profiles:?}").contains("zoo"));
    }

    #[test]
    fn a_file_that_changed_meanwhile_is_never_overwritten() {
        let (_dir, path) = temporary_file("profiles.toml", COMMENTED);
        let profiles = ProfileText::load(&path).unwrap().unwrap();
        let edited = COMMENTED.replace("\"app\"", "\"shop\"");
        fs::write(&path, &edited).unwrap();
        let stored = profiles
            .with_secret("zoo", StoredSecret::Password, true)
            .unwrap();
        let error = profiles.save(&stored).unwrap_err();
        assert!(error.remedy().contains("Try again"), "{}", error.remedy());
        assert_eq!(fs::read_to_string(&path).unwrap(), edited);
    }

    #[cfg(unix)]
    #[test]
    fn a_linked_profile_file_stays_a_link_whoever_writes_it() {
        let (directory, real) = temporary_file("real.toml", COMMENTED);
        let link = directory.path().join("profiles.toml");
        std::os::unix::fs::symlink(&real, &link).unwrap();
        let profiles = ProfileText::load(&link).unwrap().unwrap();
        let stored = profiles
            .with_secret("zoo", StoredSecret::Password, true)
            .unwrap();
        profiles.save(&stored).unwrap();
        assert!(link.is_symlink());
        assert_eq!(fs::read_to_string(&real).unwrap(), stored);
        let backup = write_starter(&link, true).unwrap().backup.unwrap();
        assert!(link.is_symlink());
        assert_eq!(fs::read_to_string(&real).unwrap(), PROFILE_TEMPLATE);
        assert_eq!(fs::read_to_string(&backup).unwrap(), stored);
        starter().save(&link).unwrap();
        assert!(link.is_symlink());
    }

    #[test]
    fn a_second_command_is_told_to_try_again_and_not_to_check_the_disk() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("profiles.toml");
        let _held = lock_profiles(&path).unwrap();
        let error = lock_profiles(&path).unwrap_err();
        assert!(error.remedy().contains("Try again"), "{}", error.remedy());
        assert!(!error.remedy().contains("disk"), "{}", error.remedy());
    }

    #[test]
    fn every_copy_that_still_holds_a_password_is_named() {
        let (directory, path) = temporary_file("profiles.toml", COMMENTED);
        for (name, text) in [
            ("profiles.toml.bak", COMMENTED),
            ("profiles.2026-12-01.toml", COMMENTED),
            ("profiles.2026-12-02.toml", PROFILE_TEMPLATE),
            ("profiles.mine.toml", COMMENTED),
            ("other.toml", COMMENTED),
        ] {
            fs::write(directory.path().join(name), text).unwrap();
        }
        let names: Vec<String> = copies_with_a_password(&path)
            .iter()
            .map(|copy| crate::notices::file_name_of(copy))
            .collect();
        assert_eq!(names, ["profiles.2026-12-01.toml", "profiles.toml.bak"]);
    }

    #[test]
    fn a_relative_path_counts_from_the_folder_of_the_profile_file() {
        let mut entry: ProfileEntry = toml::from_str(
            "sslrootcert = \"certs/root.pem\"\nsslkey = \"~/key.pem\"\naudit_path = \"/var/a.jsonl\"\n[ssh]\nhost = \"b\"\nkey_file = \"keys/id\"\n[http]\ntokens_file = \"tokens\"\n",
        )
        .unwrap();
        let folder = Path::new("/home/sam/ownpg");
        entry.count_paths_from(folder);
        assert_eq!(entry.sslrootcert, Some(folder.join("certs/root.pem")));
        assert_eq!(entry.sslkey, Some(PathBuf::from("~/key.pem")));
        assert_eq!(entry.audit_path, Some(PathBuf::from("/var/a.jsonl")));
        assert_eq!(entry.ssh.unwrap().key_file, Some(folder.join("keys/id")));
        assert_eq!(entry.http.unwrap().tokens_file, Some(folder.join("tokens")));
        let mut store = ProfileEntry {
            sslrootcert: Some("system".into()),
            ..ProfileEntry::default()
        };
        store.count_paths_from(folder);
        assert_eq!(store.sslrootcert, Some(PathBuf::from("system")));
    }

    #[test]
    fn a_missing_file_is_not_an_error() {
        let directory = tempfile::tempdir().unwrap();
        assert_eq!(
            ProfileFile::load(&directory.path().join("none.toml")).unwrap(),
            None
        );
    }

    fn starter() -> ProfileFile {
        toml::from_str(PROFILE_TEMPLATE).unwrap()
    }

    #[test]
    fn a_profile_round_trips_through_the_file() {
        let example = starter();
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("nested").join("profiles.toml");
        example.save(&path).unwrap();
        let loaded = ProfileFile::load(&path).unwrap().unwrap();
        assert_eq!(loaded, example);
        assert_eq!(loaded.profile("local", &path).unwrap().mode, None);
    }

    #[cfg(unix)]
    #[test]
    fn a_saved_file_and_its_directory_belong_to_the_owner_only() {
        use std::os::unix::fs::MetadataExt;
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("private").join("profiles.toml");
        starter().save(&path).unwrap();
        assert_eq!(fs::metadata(&path).unwrap().mode() & 0o777, 0o600);
        assert_eq!(
            fs::metadata(path.parent().unwrap()).unwrap().mode() & 0o777,
            0o700
        );
    }

    #[test]
    fn an_unknown_key_names_the_file_the_line_and_the_key() {
        let (_dir, path) = temporary_file(
            "profiles.toml",
            "format = 1\n\n[profiles.local]\ndatabase = \"app\"\nstrict_rol = true\n",
        );
        let error = ProfileFile::load(&path).unwrap_err();
        assert_eq!(error.id(), ErrorId::ConfigMalformed);
        let text = error.to_string();
        assert!(text.contains("at line 5"), "{text}");
        assert!(text.contains("strict_rol"), "{text}");
    }

    #[test]
    fn a_newer_format_is_refused_with_an_upgrade_message() {
        let (_dir, path) = temporary_file("profiles.toml", "format = 2\n");
        let error = ProfileFile::load(&path).unwrap_err();
        assert_eq!(error.id(), ErrorId::ConfigFormat);
        assert!(error.remedy().contains("Upgrade"));
    }

    #[test]
    fn a_format_one_file_written_by_the_first_release_still_loads() {
        let text = r#"format = 1

[profiles.local]
database = "app"
schema = "public"
mode = "read-only"
host = "127.0.0.1"
port = 5432
user = "app"
tools = ["monitoring"]

[profiles.local.http]
bind = "127.0.0.1:8765"
auth = "bearer"
tokens_file = "/etc/ownpg/tokens"
"#;
        let (_dir, path) = temporary_file("profiles.toml", text);
        let loaded = ProfileFile::load(&path).unwrap().unwrap();
        assert_eq!(loaded.format, Some(PROFILE_FORMAT));
        let local = loaded.profile("local", &path).unwrap();
        assert_eq!(local.database.as_deref(), Some("app"));
        assert_eq!(local.mode, Some(Mode::ReadOnly));
        assert_eq!(
            local.http.as_ref().and_then(|http| http.auth),
            Some(super::super::http::AuthMode::Bearer)
        );
    }

    #[test]
    fn a_missing_format_reads_as_the_current_one() {
        let (_dir, path) = temporary_file("profiles.toml", "[profiles.a]\ndatabase = \"x\"\n");
        let loaded = ProfileFile::load(&path).unwrap().unwrap();
        assert_eq!(loaded.format, None);
        assert!(loaded.profiles.contains_key("a"));
    }

    #[test]
    fn an_unknown_profile_lists_the_known_ones() {
        let file = starter();
        let error = file.profile("staging", Path::new("/p")).unwrap_err();
        assert_eq!(error.id(), ErrorId::ProfileUnknown);
        assert_eq!(error.remedy(), "Use one of: local.");
    }

    #[cfg(unix)]
    #[test]
    fn a_readable_by_others_file_is_refused_and_never_tightened() {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};
        let (_dir, path) = temporary_file("profiles.toml", "format = 1\n");
        fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();
        let error = ProfileFile::load(&path).unwrap_err();
        assert_eq!(error.id(), ErrorId::ConfigPermissions);
        assert!(error.to_string().contains("644"), "{error}");
        assert_eq!(fs::metadata(&path).unwrap().mode() & 0o777, 0o644);
    }

    #[cfg(unix)]
    #[test]
    fn a_private_open_refuses_every_shared_mode_and_accepts_an_owner_only_one() {
        use std::os::unix::fs::PermissionsExt;
        let (_dir, path) = temporary_file("secret", "owner only\n");
        let mut file = open_private(&path).unwrap();
        let mut text = String::new();
        file.read_to_string(&mut text).unwrap();
        assert_eq!(text, "owner only\n");
        for mode in [0o640, 0o604, 0o644, 0o660, 0o666] {
            fs::set_permissions(&path, fs::Permissions::from_mode(mode)).unwrap();
            let error = open_private(&path).unwrap_err();
            assert_eq!(error.id(), ErrorId::ConfigPermissions);
            assert!(error.to_string().contains(&format!("{mode:o}")), "{error}");
        }
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
        assert!(open_private(&path).is_ok());
    }

    #[cfg(unix)]
    #[test]
    fn a_private_open_reads_the_file_it_checked_even_when_the_path_is_swapped() {
        use std::os::unix::fs::PermissionsExt;
        let (directory, path) = temporary_file("secret", "owner only\n");
        let checked = open_private(&path).unwrap();
        let planted = directory.path().join("planted");
        fs::write(&planted, "someone else\n").unwrap();
        fs::set_permissions(&planted, fs::Permissions::from_mode(0o644)).unwrap();
        fs::rename(&planted, &path).unwrap();
        assert_eq!(read_capped_handle(checked, &path).unwrap(), "owner only\n");
        let error = open_private(&path).unwrap_err();
        assert_eq!(error.id(), ErrorId::ConfigPermissions);
    }

    #[test]
    fn a_file_over_the_cap_is_refused() {
        let big = "x".repeat((FILE_CAP_BYTES + 1) as usize);
        let (_dir, path) = temporary_file("profiles.toml", &big);
        let error = ProfileFile::load(&path).unwrap_err();
        assert_eq!(error.id(), ErrorId::ConfigTooLarge);
    }

    #[test]
    fn the_ssh_section_needs_a_host() {
        let (_dir, path) = temporary_file(
            "profiles.toml",
            "[profiles.a]\ndatabase = \"x\"\n[profiles.a.ssh]\nuser = \"deploy\"\n",
        );
        let error = ProfileFile::load(&path).unwrap_err();
        assert_eq!(error.id(), ErrorId::ConfigMalformed);
        assert!(error.to_string().contains("host"), "{error}");
    }
}
