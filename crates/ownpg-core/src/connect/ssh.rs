use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use russh::client::{self, AuthResult, Handle, Handler};
use russh::keys::agent::AgentIdentity;
use russh::keys::agent::client::AgentClient;
use russh::keys::known_hosts::{check_known_hosts_path, learn_known_hosts_path};
use russh::keys::{
    HashAlg, PrivateKey, PrivateKeyWithHashAlg, PublicKeyOrCertificate, decode_secret_key,
};

#[cfg(unix)]
use crate::config::programs::find_on_path;
use crate::config::{Secret, SshSettings, SshTransport, parse_ssh_target};
use crate::error::{Error, Result};
use crate::local_network::{is_local_name, reaches_a_local_address};
use crate::notices::{HOST_KEY, failing_outside, recovered_outside};

use super::TunnelStream;
use super::rsa_key_file;
use super::rsa_signer::RsaSigner;

const DEFAULT_KEY_FILES: [&str; 3] = [".ssh/id_ed25519", ".ssh/id_ecdsa", ".ssh/id_rsa"];

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Hop {
    pub host: String,
    pub port: u16,
    pub user: String,
    pub key_files: Vec<PathBuf>,
}

#[derive(Debug, Clone, Default)]
pub struct Hints {
    pub home: Option<PathBuf>,
    pub agent_socket: Option<PathBuf>,
    pub os_user: Option<String>,
}

pub struct Tunnel {
    pub stream: TunnelStream,
    pub hops: Vec<String>,
    reopen: Reopen,
    lifetime_guards: Vec<Box<dyn std::any::Any + Send + Sync>>,
}

pub struct Reopen {
    path: ReopenPath,
    target_host: String,
    target_port: u16,
}

enum ReopenPath {
    Channel(Arc<Vec<Handle<HostKeyHandler>>>),
    #[cfg(unix)]
    Unix(PathBuf),
}

impl std::fmt::Debug for Reopen {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Reopen")
            .field("target_host", &self.target_host)
            .field("target_port", &self.target_port)
            .finish_non_exhaustive()
    }
}

impl Reopen {
    #[must_use]
    pub fn target_host(&self) -> &str {
        &self.target_host
    }

    pub async fn open(&self, timeout: Duration) -> Result<TunnelStream> {
        match &self.path {
            ReopenPath::Channel(handles) => {
                let last = handles
                    .last()
                    .ok_or_else(|| ssh_error(&self.target_host, "no hop"))?;
                let channel = tokio::time::timeout(
                    timeout,
                    last.channel_open_direct_tcpip(
                        self.target_host.as_str(),
                        u32::from(self.target_port),
                        "127.0.0.1",
                        0,
                    ),
                )
                .await
                .map_err(|_| {
                    ssh_error(&self.target_host, "the cancel channel did not open in time")
                })?
                .map_err(|error| {
                    ssh_error(
                        &self.target_host,
                        format!("the cancel channel could not open: {error}"),
                    )
                })?;
                Ok(TunnelStream::Channel {
                    inner: channel.into_stream(),
                })
            }
            #[cfg(unix)]
            ReopenPath::Unix(path) => {
                let stream = tokio::time::timeout(timeout, tokio::net::UnixStream::connect(path))
                    .await
                    .map_err(|_| {
                        ssh_error(
                            &self.target_host,
                            "the forward socket did not answer in time",
                        )
                    })?
                    .map_err(|error| {
                        ssh_error(
                            &self.target_host,
                            format!("the forward socket did not answer: {error}"),
                        )
                    })?;
                Ok(TunnelStream::Unix { inner: stream })
            }
        }
    }
}

impl std::fmt::Debug for Tunnel {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Tunnel").field("hops", &self.hops).finish()
    }
}

impl Tunnel {
    pub fn into_parts(
        self,
    ) -> (
        TunnelStream,
        Vec<String>,
        Reopen,
        Vec<Box<dyn std::any::Any + Send + Sync>>,
    ) {
        (self.stream, self.hops, self.reopen, self.lifetime_guards)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum HostKeyVerdict {
    Known,
    Learned(String),
    Unknown(String),
    NoFile(String),
    Unreadable(String),
    Changed { line: usize, fingerprint: String },
    Certificate,
}

#[derive(Debug, Clone)]
struct HostKeyHandler {
    host: String,
    port: u16,
    known_hosts: Option<PathBuf>,
    trust_new_host: bool,
    is_local: bool,
    verdict: Arc<Mutex<Option<HostKeyVerdict>>>,
}

impl HostKeyHandler {
    fn record(&self, verdict: HostKeyVerdict) -> bool {
        let accepted = matches!(verdict, HostKeyVerdict::Known | HostKeyVerdict::Learned(_));
        if let Ok(mut slot) = self.verdict.lock() {
            *slot = Some(verdict);
        }
        accepted
    }
}

impl Handler for HostKeyHandler {
    type Error = russh::Error;

    async fn check_server_key(
        &mut self,
        server_public_key: &PublicKeyOrCertificate,
    ) -> std::result::Result<bool, Self::Error> {
        let PublicKeyOrCertificate::PublicKey { key, .. } = server_public_key else {
            return Ok(self.record(HostKeyVerdict::Certificate));
        };
        let fingerprint = key.fingerprint(HashAlg::Sha256).to_string();
        let Some(path) = &self.known_hosts else {
            return Ok(self.record(HostKeyVerdict::NoFile(fingerprint)));
        };
        match check_known_hosts_path(&self.host, self.port, key, path) {
            Ok(true) => {
                recovered_outside(&HOST_KEY, "the key of the bastion is recorded now");
                Ok(self.record(HostKeyVerdict::Known))
            }
            Ok(false) => {
                if self.trust_new_host || self.is_local {
                    match learn_known_hosts_path(&self.host, self.port, key, path) {
                        Ok(()) => {
                            tracing::warn!(
                                host = %self.host,
                                port = self.port,
                                fingerprint = %fingerprint,
                                reason = if self.trust_new_host { "ssh_trust_new_host is on" } else { "the host is on a local address" },
                                "a new host key was recorded; a different key is refused from now on"
                            );
                            recovered_outside(&HOST_KEY, "the key of the bastion is recorded now");
                        }
                        Err(error) => failing_outside(
                            HOST_KEY
                                .report(&format!(
                                    "the new host key of {}:{} was accepted and could not be recorded",
                                    self.host, self.port
                                ))
                                .because(&error.to_string()),
                        ),
                    }
                    Ok(self.record(HostKeyVerdict::Learned(fingerprint)))
                } else {
                    Ok(self.record(HostKeyVerdict::Unknown(fingerprint)))
                }
            }
            Err(russh::keys::Error::KeyChanged { line }) => {
                Ok(self.record(HostKeyVerdict::Changed { line, fingerprint }))
            }
            Err(error) => {
                tracing::warn!(%error, "the known hosts file could not be read");
                Ok(self.record(HostKeyVerdict::Unreadable(format!(
                    "{}: {error}",
                    path.display()
                ))))
            }
        }
    }
}

fn ssh_error(host: &str, detail: impl Into<String>) -> Error {
    Error::SshFailed {
        host: host.to_owned(),
        detail: detail.into(),
        source: None,
    }
}

pub fn plan_route(settings: &SshSettings, hints: &Hints) -> Result<Vec<Hop>> {
    let mut hops: Vec<Hop> = Vec::new();
    let mut specs: Vec<(Option<String>, String, Option<u16>)> = Vec::new();
    for jump in &settings.jump.value {
        let target = parse_ssh_target(jump)?;
        specs.push((target.user, target.host, target.port));
    }
    specs.push((
        settings
            .user
            .as_ref()
            .filter(|user| user.origin != crate::config::Origin::Preset)
            .map(|user| user.value.clone()),
        settings.host.value.clone(),
        (settings.port.origin != crate::config::Origin::Preset).then_some(settings.port.value),
    ));
    let alias_config = settings.config_file.as_ref().map(|file| file.value.clone());
    let mut extra_jumps: Vec<(Option<String>, String, Option<u16>)> = Vec::new();
    for (index, (user, host, port)) in specs.iter().enumerate() {
        let mut hop = Hop {
            host: host.clone(),
            port: port.unwrap_or(22),
            user: user
                .clone()
                .or_else(|| hints.os_user.clone())
                .unwrap_or_else(|| "root".to_owned()),
            key_files: Vec::new(),
        };
        if let Some(config) = &alias_config
            && config.is_file()
        {
            let resolved = russh_config::parse_path(config, host).map_err(|error| {
                ssh_error(
                    host,
                    format!(
                        "the SSH config file {} could not be parsed: {error}",
                        config.display()
                    ),
                )
            })?;
            if let Some(real_host) = resolved.host_config.hostname.clone() {
                hop.host = real_host;
            }
            if user.is_none()
                && let Some(alias_user) = resolved.host_config.user.clone()
            {
                hop.user = alias_user;
            }
            if port.is_none()
                && let Some(alias_port) = resolved.host_config.port
            {
                hop.port = alias_port;
            }
            if let Some(files) = &resolved.host_config.identity_file {
                hop.key_files.extend(files.iter().cloned());
            }
            if index + 1 == specs.len()
                && let Some(proxy) = &resolved.host_config.proxy_jump
            {
                for jump in proxy
                    .split(',')
                    .map(str::trim)
                    .filter(|jump| !jump.is_empty())
                {
                    let target = parse_ssh_target(jump)?;
                    extra_jumps.push((target.user, target.host, target.port));
                }
            }
        }
        if let Some(key) = &settings.key_file {
            hop.key_files.push(key.value.clone());
        }
        if hop.key_files.is_empty()
            && let Some(home) = &hints.home
        {
            for relative in DEFAULT_KEY_FILES {
                let candidate = home.join(relative);
                if candidate.is_file() {
                    hop.key_files.push(candidate);
                }
            }
        }
        hops.push(hop);
    }
    if !extra_jumps.is_empty() {
        let last = hops
            .pop()
            .ok_or_else(|| ssh_error(&settings.host.value, "no hop"))?;
        for (user, host, port) in extra_jumps {
            hops.push(Hop {
                host,
                port: port.unwrap_or(22),
                user: user
                    .or_else(|| hints.os_user.clone())
                    .unwrap_or_else(|| last.user.clone()),
                key_files: last.key_files.clone(),
            });
        }
        hops.push(last);
    }
    Ok(hops)
}

async fn spawn_plan_route(settings: &SshSettings, hints: &Hints) -> Result<Vec<Hop>> {
    let host = settings.host.value.clone();
    let owned_settings = settings.clone();
    let owned_hints = hints.clone();
    tokio::task::spawn_blocking(move || plan_route(&owned_settings, &owned_hints))
        .await
        .map_err(|error| ssh_error(&host, format!("the route planner panicked: {error}")))?
}

pub async fn open(
    settings: &SshSettings,
    target_host: &str,
    target_port: u16,
    hints: &Hints,
) -> Result<Tunnel> {
    let hops = spawn_plan_route(settings, hints).await?;
    if settings.transport.value == SshTransport::System {
        return open_system(settings, &hops, None, target_host, target_port).await;
    }
    let keys = load_keys(&hops, settings).await?;
    let rsa_key = hops.last().and_then(|hop| rsa_key_of(hop, &keys));
    let failure = if rsa_key.is_some() && !has_another_way_in(&hops, &keys, settings, hints) {
        None
    } else {
        match open_in_process(settings, &hops, &keys, target_host, target_port, hints).await {
            Ok(tunnel) => return Ok(tunnel),
            Err(InProcessFailure::SignIn(error)) if rsa_key.is_some() => Some(error),
            Err(InProcessFailure::SignIn(error) | InProcessFailure::Other(error)) => {
                return Err(error);
            }
        }
    };
    tracing::info!(
        first_failure = failure.map(|error| error.to_string()),
        "an RSA key of an unusual form signs in through the ssh program of the system"
    );
    open_system(settings, &hops, rsa_key, target_host, target_port).await
}

enum InProcessFailure {
    SignIn(Error),
    Other(Error),
}

impl From<Error> for InProcessFailure {
    fn from(error: Error) -> Self {
        Self::Other(error)
    }
}

struct RsaKey {
    file: PathBuf,
    #[cfg(unix)]
    key: Arc<PrivateKey>,
    #[cfg(unix)]
    is_locked: bool,
}

fn rsa_key_of(hop: &Hop, keys: &LoadedKeys) -> Option<RsaKey> {
    hop.key_files.iter().find_map(|file| {
        let loaded = keys.get(file)?.as_ref().ok()?;
        (!loaded.signs_here()).then(|| RsaKey {
            file: file.clone(),
            #[cfg(unix)]
            key: Arc::clone(&loaded.key),
            #[cfg(unix)]
            is_locked: loaded.has_passphrase,
        })
    })
}

fn has_another_way_in(
    hops: &[Hop],
    keys: &LoadedKeys,
    settings: &SshSettings,
    hints: &Hints,
) -> bool {
    let has_agent = settings.agent.value && hints.agent_socket.is_some();
    let has_other_key = |hop: &Hop| {
        hop.key_files
            .iter()
            .any(|file| matches!(keys.get(file), Some(Ok(loaded)) if loaded.signs_here()))
    };
    has_agent || settings.password.is_some() || hops.iter().all(has_other_key)
}

async fn open_in_process(
    settings: &SshSettings,
    hops: &[Hop],
    keys: &LoadedKeys,
    target_host: &str,
    target_port: u16,
    hints: &Hints,
) -> std::result::Result<Tunnel, InProcessFailure> {
    let timeout = settings.connect_timeout.value;
    let mut config = client::Config::default();
    config.inactivity_timeout = None;
    config.keepalive_interval = Some(Duration::from_secs(30));
    config.keepalive_max = 3;
    let config = Arc::new(config);
    let mut hop_names: Vec<String> = Vec::new();
    let mut handles: Vec<Handle<HostKeyHandler>> = Vec::new();
    let last_hop = hops.len().saturating_sub(1);
    for (index, hop) in hops.iter().enumerate() {
        let verdict = Arc::new(Mutex::new(None));
        let handler = HostKeyHandler {
            host: hop.host.clone(),
            port: hop.port,
            known_hosts: settings.known_hosts.as_ref().map(|path| path.value.clone()),
            trust_new_host: settings.trust_new_host.value,
            is_local: if handles.is_empty() {
                reaches_a_local_address(&hop.host, hop.port).await
            } else {
                is_local_name(&hop.host)
            },
            verdict: Arc::clone(&verdict),
        };
        let connected = match handles.last() {
            None => {
                tokio::time::timeout(
                    timeout,
                    client::connect(Arc::clone(&config), (hop.host.as_str(), hop.port), handler),
                )
                .await
            }
            Some(previous) => {
                let channel = tokio::time::timeout(
                    timeout,
                    previous.channel_open_direct_tcpip(
                        hop.host.as_str(),
                        u32::from(hop.port),
                        "127.0.0.1",
                        0,
                    ),
                )
                .await
                .map_err(|_| ssh_error(&hop.host, "the jump host did not answer in time"))?
                .map_err(|error| {
                    ssh_error(&hop.host, format!("the jump channel failed: {error}"))
                })?;
                tokio::time::timeout(
                    timeout,
                    client::connect_stream(Arc::clone(&config), channel.into_stream(), handler),
                )
                .await
            }
        };
        let mut handle = match connected {
            Ok(Ok(handle)) => handle,
            Ok(Err(error)) => {
                let recorded = verdict.lock().ok().and_then(|slot| slot.clone());
                return Err(host_key_error(&hop.host, hop.port, recorded, error).into());
            }
            Err(_) => {
                return Err(ssh_error(
                    &hop.host,
                    format!("no answer within {} seconds", timeout.as_secs()),
                )
                .into());
            }
        };
        let should_offer_password = index == last_hop;
        authenticate(
            &mut handle,
            hop,
            settings,
            should_offer_password,
            hints,
            keys,
            timeout,
        )
        .await
        .map_err(InProcessFailure::SignIn)?;
        hop_names.push(format!("{}@{}:{}", hop.user, hop.host, hop.port));
        handles.push(handle);
    }
    let last = handles
        .last()
        .ok_or_else(|| ssh_error(&settings.host.value, "no hop"))?;
    let channel = tokio::time::timeout(
        timeout,
        last.channel_open_direct_tcpip(target_host, u32::from(target_port), "127.0.0.1", 0),
    )
    .await
    .map_err(|_| {
        ssh_error(
            &settings.host.value,
            "the forwarded channel did not open in time",
        )
    })?
    .map_err(|error| {
        ssh_error(
            &settings.host.value,
            format!("the bastion could not reach {target_host}:{target_port}: {error}"),
        )
    })?;
    let stream = TunnelStream::Channel {
        inner: channel.into_stream(),
    };
    let handles = Arc::new(handles);
    Ok(Tunnel {
        stream,
        hops: hop_names,
        reopen: Reopen {
            path: ReopenPath::Channel(Arc::clone(&handles)),
            target_host: target_host.to_owned(),
            target_port,
        },
        lifetime_guards: vec![Box::new(handles)],
    })
}

fn host_key_error(
    host: &str,
    port: u16,
    verdict: Option<HostKeyVerdict>,
    error: russh::Error,
) -> Error {
    match verdict {
        Some(HostKeyVerdict::Unknown(fingerprint)) => Error::SshHostKeyUnknown {
            host: format!("{host}:{port}"),
            fingerprint,
        },
        Some(HostKeyVerdict::NoFile(fingerprint)) => ssh_error(
            host,
            format!(
                "no known hosts file is there to check the host key (fingerprint {fingerprint}); set `known_hosts` in the `ssh` table of the profile, or HOME"
            ),
        ),
        Some(HostKeyVerdict::Unreadable(cause)) => ssh_error(
            host,
            format!(
                "the known hosts file could not be read, so the host key was not checked ({cause}); correct or remove the line of this host"
            ),
        ),
        Some(HostKeyVerdict::Changed { line, fingerprint }) => ssh_error(
            host,
            format!(
                "the host key does not match the one recorded at line {line} of the known hosts file; this can be a changed server or an attack, so nothing was sent. Compare the fingerprint {fingerprint} with the owner of the host; when the change was planned, remove that line, and the next connection records the key anew"
            ),
        ),
        Some(HostKeyVerdict::Certificate) => ssh_error(
            host,
            "the server presented a host certificate, which this build does not check; record the host key with ssh first",
        ),
        _ if matches!(error, russh::Error::NoCommonAlgo { .. }) => ssh_error(
            host,
            format!(
                "{error}; `--ssh-transport system` goes through the program `ssh`, which knows more algorithms"
            ),
        ),
        _ => ssh_error(host, error.to_string()),
    }
}

#[derive(Debug)]
struct LoadedKey {
    key: Arc<PrivateKey>,
    rsa_signer: Option<RsaSigner>,
    #[cfg(unix)]
    has_passphrase: bool,
}

impl LoadedKey {
    fn new(key: PrivateKey, has_passphrase: bool) -> Self {
        #[cfg(not(unix))]
        let _ = has_passphrase;
        Self {
            rsa_signer: RsaSigner::of(&key),
            key: Arc::new(key),
            #[cfg(unix)]
            has_passphrase,
        }
    }

    fn signs_here(&self) -> bool {
        !self.key.algorithm().is_rsa() || self.rsa_signer.is_some()
    }
}

type LoadedKeys = HashMap<PathBuf, std::result::Result<LoadedKey, String>>;

fn read_private_key(path: &Path) -> std::result::Result<String, String> {
    let file = crate::config::profile::open_private(path).map_err(|error| error.to_string())?;
    crate::config::profile::read_capped_handle(file, path).map_err(|error| error.to_string())
}

fn decode_private_key(
    text: &str,
    passphrase: Option<&str>,
) -> std::result::Result<LoadedKey, String> {
    let first = match decode_secret_key(text, None) {
        Ok(key) => return Ok(LoadedKey::new(key, false)),
        Err(error) => error.to_string(),
    };
    if let Some(key) = rsa_key_file::open(text) {
        return Ok(LoadedKey::new(key, false));
    }
    if let Some(key) = passphrase.and_then(|phrase| decode_secret_key(text, Some(phrase)).ok()) {
        return Ok(LoadedKey::new(key, true));
    }
    Err(if rsa_key_file::is_locked_in_an_older_form(text) {
        "the key is encrypted in an older form; `ssh-keygen -p -f FILE` writes the file in the form of today, with the same key".to_owned()
    } else if passphrase.is_some() {
        format!("{first}, and the stored passphrase does not open it")
    } else if text.contains("ENCRYPTED") || first.contains("encrypted") {
        format!(
            "{first}; store its passphrase with `ownpg config set-ssh-passphrase PROFILE`, or load the key into the SSH agent"
        )
    } else {
        first
    })
}

async fn load_keys(hops: &[Hop], settings: &SshSettings) -> Result<LoadedKeys> {
    let mut files: Vec<PathBuf> = hops.iter().flat_map(|hop| hop.key_files.clone()).collect();
    files.sort();
    files.dedup();
    if files.is_empty() {
        return Ok(HashMap::new());
    }
    let passphrase = settings
        .password
        .as_ref()
        .map(|resolved_secret| resolved_secret.value.clone());
    let host = settings.host.value.clone();
    tokio::task::spawn_blocking(move || {
        files
            .into_iter()
            .map(|file| {
                let loaded = read_private_key(&file).and_then(|text| {
                    decode_private_key(&text, passphrase.as_ref().map(Secret::expose))
                });
                (file, loaded)
            })
            .collect()
    })
    .await
    .map_err(|error| ssh_error(&host, format!("the key loading task failed: {error}")))
}

async fn within<T>(
    limit: Duration,
    step: impl Future<Output = std::result::Result<T, russh::keys::Error>>,
) -> std::result::Result<T, String> {
    match tokio::time::timeout(limit, step).await {
        Ok(ended) => ended.map_err(|error| error.to_string()),
        Err(_) => Err(format!("no answer within {} seconds", limit.as_secs())),
    }
}

async fn connect_agent(
    socket: &Path,
) -> std::result::Result<AgentClient<AgentStream>, russh::keys::Error> {
    #[cfg(unix)]
    {
        AgentClient::connect_uds(socket).await
    }
    #[cfg(windows)]
    {
        AgentClient::connect_named_pipe(socket).await
    }
}

#[cfg(unix)]
type AgentStream = tokio::net::UnixStream;
#[cfg(windows)]
type AgentStream = tokio::net::windows::named_pipe::NamedPipeClient;

async fn authenticate(
    handle: &mut Handle<HostKeyHandler>,
    hop: &Hop,
    settings: &SshSettings,
    should_offer_password: bool,
    hints: &Hints,
    keys: &LoadedKeys,
    timeout: Duration,
) -> Result<()> {
    let hash_alg = tokio::time::timeout(timeout, handle.best_supported_rsa_hash())
        .await
        .map_err(|_| ssh_error(&hop.host, "no answer while negotiating authentication"))?
        .map_err(|error| ssh_error(&hop.host, format!("authentication setup failed: {error}")))?
        .flatten();
    let mut tried_addresses = Vec::new();

    if settings.agent.value
        && let Some(socket) = &hints.agent_socket
    {
        match within(timeout, connect_agent(socket)).await {
            Ok(mut agent) => match within(timeout, agent.request_identities()).await {
                Ok(identities) => {
                    for identity in identities {
                        let AgentIdentity::PublicKey { key, comment } = identity else {
                            continue;
                        };
                        let outcome = tokio::time::timeout(
                            timeout,
                            handle.authenticate_publickey_with(
                                hop.user.clone(),
                                key,
                                hash_alg,
                                &mut agent,
                            ),
                        )
                        .await;
                        match outcome {
                            Ok(Ok(AuthResult::Success)) => return Ok(()),
                            Ok(Ok(AuthResult::Failure { .. })) => {
                                tried_addresses.push(format!("agent key {comment}"));
                            }
                            Ok(Err(error)) => {
                                tried_addresses.push(format!("agent key {comment} ({error})"));
                            }
                            Err(_) => {
                                return Err(ssh_error(
                                    &hop.host,
                                    "no answer during agent authentication",
                                ));
                            }
                        }
                    }
                }
                Err(error) => tried_addresses.push(format!("agent ({error})")),
            },
            Err(error) => tried_addresses.push(format!("agent socket ({error})")),
        }
    }

    for key_file in &hop.key_files {
        let loaded = match keys.get(key_file) {
            Some(Ok(loaded)) if !loaded.signs_here() => {
                tried_addresses.push(format!(
                    "{} (an RSA key of an unusual form, which signs in through the ssh program of the system)",
                    key_file.display()
                ));
                continue;
            }
            Some(Ok(loaded)) => loaded,
            Some(Err(error)) => {
                tried_addresses.push(format!("{} ({error})", key_file.display()));
                continue;
            }
            None => {
                tried_addresses.push(format!("{} (not loaded)", key_file.display()));
                continue;
            }
        };
        let signing = async {
            match &loaded.rsa_signer {
                Some(signer) => signer
                    .sign_in(handle, &hop.user, &loaded.key, hash_alg)
                    .await
                    .map_err(|error| error.to_string()),
                None => handle
                    .authenticate_publickey(
                        hop.user.clone(),
                        PrivateKeyWithHashAlg::new(Arc::clone(&loaded.key), hash_alg),
                    )
                    .await
                    .map_err(|error| error.to_string()),
            }
        };
        match tokio::time::timeout(timeout, signing).await {
            Ok(Ok(AuthResult::Success)) => return Ok(()),
            Ok(Ok(AuthResult::Failure { .. })) => {
                let is_old_server = loaded.rsa_signer.is_some() && hash_alg.is_none();
                tried_addresses.push(if is_old_server {
                    format!(
                        "{} (the server names no SHA-2 signature for RSA keys; `--ssh-transport system` can use an older one)",
                        key_file.display()
                    )
                } else {
                    key_file.display().to_string()
                });
            }
            Ok(Err(error)) => tried_addresses.push(format!("{} ({error})", key_file.display())),
            Err(_) => return Err(ssh_error(&hop.host, "no answer during key authentication")),
        }
    }

    if let Some(password) = settings.password.as_ref().filter(|_| should_offer_password) {
        let outcome = tokio::time::timeout(
            timeout,
            handle.authenticate_password(hop.user.clone(), password.value.expose().to_owned()),
        )
        .await;
        match outcome {
            Ok(Ok(AuthResult::Success)) => return Ok(()),
            Ok(Ok(AuthResult::Failure { .. })) => tried_addresses.push("password".to_owned()),
            Ok(Err(error)) => tried_addresses.push(format!("password ({error})")),
            Err(_) => {
                return Err(ssh_error(
                    &hop.host,
                    "no answer during password authentication",
                ));
            }
        }
    }

    Err(ssh_error(
        &hop.host,
        if tried_addresses.is_empty() {
            format!("no authentication method is configured for {}", hop.user)
        } else {
            format!(
                "every authentication method was refused for {}: {}",
                hop.user,
                tried_addresses.join(", ")
            )
        },
    ))
}

#[cfg(unix)]
fn system_known_hosts(settings: &SshSettings, host: &str) -> Result<PathBuf> {
    settings
        .known_hosts
        .as_ref()
        .map(|path| path.value.clone())
        .ok_or_else(|| {
            ssh_error(
                host,
                "no known hosts file is configured, so the system ssh transport would fall back to whichever file the ssh binary picks; name one in ssh.known_hosts or use the in-process transport",
            )
        })
}

#[cfg(unix)]
fn system_jumps(hops: &[Hop]) -> Vec<String> {
    hops.iter()
        .take(hops.len().saturating_sub(1))
        .map(|hop| format!("{}@{}:{}", hop.user, hop.host, hop.port))
        .collect()
}

#[cfg(unix)]
struct KeyAgent {
    socket: PathBuf,
    _process: tokio::process::Child,
}

#[cfg(unix)]
const AGENT_CHECKS: usize = 100;
#[cfg(unix)]
const AGENT_CHECK: Duration = Duration::from_millis(20);

#[cfg(unix)]
impl KeyAgent {
    async fn holding(rsa_key: &RsaKey, folder: &Path, host: &str, limit: Duration) -> Result<Self> {
        use tokio::io::AsyncWriteExt as _;
        let failed = |detail: String| {
            ssh_error(
                host,
                format!(
                    "the RSA key {} has a passphrase and could not be handed to ssh-agent: {detail}",
                    rsa_key.file.display()
                ),
            )
        };
        let quiet = || std::process::Stdio::null();
        let key_text = rsa_key
            .key
            .to_openssh(russh::keys::ssh_key::LineEnding::LF)
            .map_err(|error| failed(error.to_string()))?;
        let socket = folder.join("agent.sock");
        let program = |name: &str| {
            let path = find_on_path(name)
                .ok_or_else(|| failed(format!("`{name}` is not on the PATH of this server")))?;
            let mut command = tokio::process::Command::new(path);
            command.env_clear();
            for kept in ["PATH", "HOME", "TMPDIR"] {
                if let Some(value) = std::env::var_os(kept) {
                    command.env(kept, value);
                }
            }
            Ok::<_, Error>(command)
        };
        let process = program("ssh-agent")?
            .arg("-D")
            .arg("-a")
            .arg(&socket)
            .stdin(quiet())
            .stdout(quiet())
            .stderr(quiet())
            .kill_on_drop(true)
            .spawn()
            .map_err(|error| failed(format!("ssh-agent did not start: {error}")))?;
        for _ in 0..AGENT_CHECKS {
            if socket.exists() {
                break;
            }
            tokio::time::sleep(AGENT_CHECK).await;
        }
        let mut adding = program("ssh-add")?
            .arg("-q")
            .arg("-")
            .env("SSH_AUTH_SOCK", &socket)
            .stdin(std::process::Stdio::piped())
            .stdout(quiet())
            .stderr(quiet())
            .kill_on_drop(true)
            .spawn()
            .map_err(|error| failed(format!("ssh-add did not start: {error}")))?;
        let handing_over = async {
            if let Some(mut stdin) = adding.stdin.take() {
                stdin.write_all(key_text.as_bytes()).await?;
            }
            adding.wait().await
        };
        let ended = tokio::time::timeout(limit, handing_over)
            .await
            .map_err(|_| {
                failed(format!(
                    "ssh-add gave no answer within {} seconds",
                    limit.as_secs()
                ))
            })?
            .map_err(|error| failed(error.to_string()))?;
        if !ended.success() {
            return Err(failed(format!("ssh-add ended with {ended}")));
        }
        Ok(Self {
            socket,
            _process: process,
        })
    }
}

#[cfg(unix)]
fn system_ssh_error(host: &str, rsa_key: Option<&RsaKey>, error: &openssh::Error) -> Error {
    let is_missing = match error {
        openssh::Error::Master(source)
        | openssh::Error::Connect(source)
        | openssh::Error::Ssh(source) => source.kind() == std::io::ErrorKind::NotFound,
        _ => false,
    };
    let why = rsa_key
        .map(|rsa_key| {
            format!(
                "the RSA key {} has an unusual form, so it signs in through the program `ssh`",
                rsa_key.file.display()
            )
        })
        .unwrap_or_else(|| "the system transport runs the program `ssh`".to_owned());
    if is_missing {
        return ssh_error(
            host,
            format!(
                "{why}, and it was not found on this machine; install the OpenSSH client, or use an Ed25519 or ECDSA key"
            ),
        );
    }
    ssh_error(host, format!("{why}, and it failed: {error}"))
}

#[cfg(unix)]
async fn open_system(
    settings: &SshSettings,
    hops: &[Hop],
    rsa_key: Option<RsaKey>,
    target_host: &str,
    target_port: u16,
) -> Result<Tunnel> {
    use openssh::{ForwardType, KnownHosts, SessionBuilder, Socket};

    let bastion = hops
        .last()
        .ok_or_else(|| ssh_error(&settings.host.value, "no hop"))?;
    let known_hosts = system_known_hosts(settings, &bastion.host)?;
    let jumps = system_jumps(hops);
    let should_record = settings.trust_new_host.value
        || if jumps.is_empty() {
            reaches_a_local_address(&bastion.host, bastion.port).await
        } else {
            is_local_name(&bastion.host)
        };
    let mut builder = SessionBuilder::default();
    builder
        .known_hosts_check(if should_record {
            KnownHosts::Add
        } else {
            KnownHosts::Strict
        })
        .user_known_hosts_file(&known_hosts)
        .connect_timeout(settings.connect_timeout.value)
        .control_persist(openssh::ControlPersist::IdleFor(
            std::num::NonZeroUsize::new(30).unwrap_or(std::num::NonZeroUsize::MIN),
        ))
        .user(bastion.user.clone())
        .port(bastion.port);
    if !jumps.is_empty() {
        builder.jump_hosts(&jumps);
    }
    let key_file = rsa_key
        .as_ref()
        .map(|rsa_key| &rsa_key.file)
        .or(settings.key_file.as_ref().map(|key| &key.value));
    if let Some(key_file) = key_file {
        builder.keyfile(key_file);
    }
    if let Some(config) = &settings.config_file
        && config.value.is_file()
    {
        builder.config_file(&config.value);
    }
    let mut socket_directory = tempfile::Builder::new();
    socket_directory.prefix(SOCKET_DIR_PREFIX);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        socket_directory.permissions(std::fs::Permissions::from_mode(0o700));
    }
    let socket_directory = tokio::task::spawn_blocking(move || {
        sweep_stale_socket_directories(&std::env::temp_dir());
        socket_directory.tempdir()
    })
    .await
    .map_err(|error| {
        ssh_error(
            &bastion.host,
            format!("the socket directory setup panicked: {error}"),
        )
    })?
    .map_err(|error| {
        ssh_error(
            &bastion.host,
            format!("no directory for the ssh sockets: {error}"),
        )
    })?;
    builder.control_directory(socket_directory.path());
    let agent = match rsa_key.as_ref().filter(|rsa_key| rsa_key.is_locked) {
        Some(rsa_key) => Some(
            KeyAgent::holding(
                rsa_key,
                socket_directory.path(),
                &bastion.host,
                settings.connect_timeout.value,
            )
            .await?,
        ),
        None => None,
    };
    if let Some(agent) = &agent {
        builder.ssh_auth_sock(agent.socket.clone());
    }
    let session = tokio::time::timeout(
        settings.connect_timeout.value,
        builder.connect(&bastion.host),
    )
    .await
    .map_err(|_| ssh_error(&bastion.host, "the system ssh connect timed out"))?
    .map_err(|error| system_ssh_error(&bastion.host, rsa_key.as_ref(), &error))?;
    drop(agent);
    let socket_path = socket_directory.path().join("forward.sock");
    tokio::time::timeout(
        settings.connect_timeout.value,
        session.request_port_forward(
            ForwardType::Local,
            Socket::UnixSocket {
                path: std::borrow::Cow::Borrowed(socket_path.as_path()),
            },
            Socket::TcpSocket {
                host: std::borrow::Cow::Borrowed(target_host),
                port: target_port,
            },
        ),
    )
    .await
    .map_err(|_| ssh_error(&bastion.host, "the port forward timed out"))?
    .map_err(|error| {
        ssh_error(
            &bastion.host,
            format!("the port forward was refused: {error}"),
        )
    })?;
    let stream = tokio::time::timeout(
        settings.connect_timeout.value,
        tokio::net::UnixStream::connect(&socket_path),
    )
    .await
    .map_err(|_| ssh_error(&bastion.host, "the forward socket did not answer in time"))?
    .map_err(|error| {
        ssh_error(
            &bastion.host,
            format!("the forward socket did not answer: {error}"),
        )
    })?;
    let mut hop_names = jumps;
    hop_names.push(format!(
        "{}@{}:{} (system ssh)",
        bastion.user, bastion.host, bastion.port
    ));
    Ok(Tunnel {
        stream: TunnelStream::Unix { inner: stream },
        hops: hop_names,
        reopen: Reopen {
            path: ReopenPath::Unix(socket_path),
            target_host: target_host.to_owned(),
            target_port,
        },
        lifetime_guards: vec![Box::new(session), Box::new(socket_directory)],
    })
}

#[cfg(unix)]
const SOCKET_DIR_PREFIX: &str = "ownpg-ssh-";
#[cfg(unix)]
const STALE_SOCKET_DIR_AGE: Duration = Duration::from_secs(86_400);

#[cfg(unix)]
fn sweep_stale_socket_directories(parent: &Path) {
    let Ok(entries) = std::fs::read_dir(parent) else {
        return;
    };
    for directory_entry in entries.filter_map(std::result::Result::ok) {
        if !directory_entry
            .file_name()
            .to_string_lossy()
            .starts_with(SOCKET_DIR_PREFIX)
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
            .is_some_and(|age| age >= STALE_SOCKET_DIR_AGE);
        let live =
            std::os::unix::net::UnixStream::connect(directory_entry.path().join("forward.sock"))
                .is_ok();
        if stale
            && !live
            && metadata.is_dir()
            && let Err(error) = std::fs::remove_dir_all(directory_entry.path())
        {
            tracing::debug!(%error, path = %directory_entry.path().display(), "a stale ssh socket directory could not be removed");
        }
    }
}

#[cfg(not(unix))]
async fn open_system(
    settings: &SshSettings,
    _hops: &[Hop],
    rsa_key: Option<RsaKey>,
    _target_host: &str,
    _target_port: u16,
) -> Result<Tunnel> {
    Err(ssh_error(
        &settings.host.value,
        match rsa_key {
            Some(rsa_key) => format!(
                "the RSA key {} has an unusual form and signs in through the program `ssh`, which OwnPG runs on macOS and Linux only; use an RSA key of 2048 to 4096 bits, or an Ed25519 or ECDSA key",
                rsa_key.file.display()
            ),
            None => "the system ssh transport is available on macOS and Linux only; use the in-process transport".to_owned(),
        },
    ))
}

pub fn agent_socket_from(socket_text: Option<&str>) -> Option<PathBuf> {
    let explicit = socket_text
        .filter(|socket_text| !socket_text.trim().is_empty())
        .map(PathBuf::from);
    if cfg!(windows) {
        return explicit.or_else(|| Some(PathBuf::from(r"\\.\pipe\openssh-ssh-agent")));
    }
    explicit
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test(start_paused = true)]
    async fn a_silent_agent_ends_at_the_time_limit() {
        let silent = std::future::pending::<std::result::Result<(), russh::keys::Error>>();
        let ended = within(Duration::from_secs(10), silent).await;
        assert_eq!(ended.unwrap_err(), "no answer within 10 seconds");
    }

    #[test]
    fn a_changed_host_key_names_the_way_on() {
        let changed = host_key_error(
            "bastion",
            22,
            Some(HostKeyVerdict::Changed {
                line: 4,
                fingerprint: "SHA256:new".to_owned(),
            }),
            russh::Error::UnknownKey,
        );
        let text = changed.to_string();
        assert!(
            text.contains("SHA256:new") && text.contains("remove that line"),
            "{text}"
        );
        let unreadable = host_key_error(
            "bastion",
            22,
            Some(HostKeyVerdict::Unreadable("line 3".to_owned())),
            russh::Error::UnknownKey,
        );
        assert!(unreadable.to_string().contains("line 3"), "{unreadable}");
    }

    #[tokio::test]
    async fn an_unknown_key_is_refused_on_a_public_host_and_recorded_on_a_local_one() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("known_hosts");
        let key =
            russh::keys::PrivateKey::random(&mut rand::rng(), russh::keys::Algorithm::Ed25519)
                .unwrap()
                .public_key()
                .clone();
        let sent = PublicKeyOrCertificate::PublicKey {
            key,
            hash_alg: None,
        };
        for (is_local, accepted) in [(false, false), (true, true)] {
            let mut handler = HostKeyHandler {
                host: "bastion.example.com".to_owned(),
                port: 22,
                known_hosts: Some(path.clone()),
                trust_new_host: false,
                is_local,
                verdict: Arc::new(Mutex::new(None)),
            };
            assert_eq!(handler.check_server_key(&sent).await.unwrap(), accepted);
            assert_eq!(path.exists(), accepted);
        }
    }

    #[cfg(unix)]
    #[test]
    fn only_old_socket_directories_without_a_listener_are_swept() {
        let parent = tempfile::tempdir().unwrap();
        let previous = parent.path().join(format!("{SOCKET_DIR_PREFIX}old"));
        let live = parent.path().join(format!("{SOCKET_DIR_PREFIX}live"));
        let fresh = parent.path().join(format!("{SOCKET_DIR_PREFIX}fresh"));
        let other = parent.path().join("someone-else");
        for directory in [&previous, &live, &fresh, &other] {
            std::fs::create_dir(directory).unwrap();
        }
        let listener = std::os::unix::net::UnixListener::bind(live.join("forward.sock")).unwrap();
        let long_ago =
            std::time::SystemTime::now() - STALE_SOCKET_DIR_AGE - Duration::from_secs(60);
        for directory in [&previous, &live, &other] {
            std::fs::File::open(directory)
                .unwrap()
                .set_modified(long_ago)
                .unwrap();
        }
        sweep_stale_socket_directories(parent.path());
        assert!(!previous.exists());
        assert!(live.exists());
        assert!(fresh.exists());
        assert!(other.exists());
        drop(listener);
    }
    use crate::config::{Origin, Resolved, Secret};

    fn settings(host: &str, jump_hosts: Vec<String>, config_file: Option<PathBuf>) -> SshSettings {
        SshSettings {
            host: Resolved::new(host.to_owned(), Origin::Flag),
            port: Resolved::preset(22),
            user: Some(Resolved::new("deploy".to_owned(), Origin::Flag)),
            key_file: None,
            agent: Resolved::preset(true),
            password: None,
            trust_new_host: Resolved::preset(false),
            transport: Resolved::preset(SshTransport::InProcess),
            jump: Resolved::preset(jump_hosts),
            known_hosts: None,
            config_file: config_file.map(|path| Resolved::new(path, Origin::Profile)),
            connect_timeout: Resolved::preset(Duration::from_secs(10)),
        }
    }

    #[test]
    fn the_route_lists_every_jump_before_the_bastion() {
        let hints = Hints {
            os_user: Some("me".to_owned()),
            ..Hints::default()
        };
        let hops = plan_route(
            &settings(
                "bastion",
                vec!["first".to_owned(), "ops@second:2200".to_owned()],
                None,
            ),
            &hints,
        )
        .unwrap();
        assert_eq!(hops.len(), 3);
        assert_eq!(hops[0].host, "first");
        assert_eq!(hops[0].user, "me");
        assert_eq!(hops[1].host, "second");
        assert_eq!(hops[1].port, 2200);
        assert_eq!(hops[1].user, "ops");
        assert_eq!(hops[2].host, "bastion");
        assert_eq!(hops[2].user, "deploy");
    }

    #[test]
    fn an_alias_in_the_ssh_config_supplies_the_host_name_the_user_and_the_jump() {
        let directory = tempfile::tempdir().unwrap();
        let config = directory.path().join("config");
        std::fs::write(
            &config,
            "Host staging\n  HostName staging.internal\n  User ops\n  Port 2222\n  IdentityFile /keys/staging\n  ProxyJump edge@gate.example.com:2200\n",
        )
        .unwrap();
        let mut resolved = settings("staging", Vec::new(), Some(config.clone()));
        resolved.user = Some(Resolved::preset("sharkar".to_owned()));
        let hints = Hints::default();
        let hops = plan_route(&resolved, &hints).unwrap();
        assert_eq!(hops.len(), 2);
        assert_eq!(hops[0].host, "gate.example.com");
        assert_eq!(hops[0].port, 2200);
        assert_eq!(hops[0].user, "edge");
        assert_eq!(hops[1].host, "staging.internal");
        assert_eq!(hops[1].port, 2222, "a preset port yields to the alias");
        assert_eq!(hops[1].user, "ops", "a preset user yields to the alias");
        assert_eq!(hops[1].key_files, vec![PathBuf::from("/keys/staging")]);
        let mut explicit = settings("staging", Vec::new(), Some(config));
        explicit.port = Resolved::new(2022, Origin::Flag);
        let hops = plan_route(&explicit, &hints).unwrap();
        assert_eq!(hops[1].port, 2022, "an explicit port wins over the alias");
        assert_eq!(
            hops[1].user, "deploy",
            "an explicit user wins over the alias"
        );
    }

    #[test]
    fn a_malformed_ssh_config_is_reported() {
        let directory = tempfile::tempdir().unwrap();
        let config = directory.path().join("config");
        std::fs::write(&config, [0xff, 0xfe, 0x00]).unwrap();
        let error = plan_route(
            &settings("bastion", Vec::new(), Some(config)),
            &Hints::default(),
        )
        .unwrap_err();
        assert_eq!(error.id(), crate::error::ErrorId::SshFailed);
        assert!(error.to_string().contains("could not be parsed"), "{error}");
    }

    #[test]
    fn default_key_files_are_the_ones_that_exist_under_home() {
        let directory = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(directory.path().join(".ssh")).unwrap();
        std::fs::write(directory.path().join(".ssh/id_ed25519"), "x").unwrap();
        let hints = Hints {
            home: Some(directory.path().to_path_buf()),
            ..Hints::default()
        };
        let hops = plan_route(&settings("bastion", Vec::new(), None), &hints).unwrap();
        assert_eq!(
            hops[0].key_files,
            vec![directory.path().join(".ssh/id_ed25519")]
        );
    }

    #[cfg(unix)]
    #[test]
    fn the_system_transport_carries_every_jump_and_the_configured_known_hosts_file() {
        let hints = Hints {
            os_user: Some("me".to_owned()),
            ..Hints::default()
        };
        let mut resolved = settings(
            "bastion",
            vec!["first".to_owned(), "ops@second:2200".to_owned()],
            None,
        );
        resolved.transport = Resolved::preset(SshTransport::System);
        resolved.known_hosts = Some(Resolved::new(
            PathBuf::from("/keys/known_hosts"),
            Origin::Profile,
        ));
        let hops = plan_route(&resolved, &hints).unwrap();
        assert_eq!(
            system_jumps(&hops),
            vec!["me@first:22".to_owned(), "ops@second:2200".to_owned()]
        );
        assert_eq!(
            system_known_hosts(&resolved, "bastion").unwrap(),
            PathBuf::from("/keys/known_hosts")
        );
        resolved.known_hosts = None;
        let refused = system_known_hosts(&resolved, "bastion").unwrap_err();
        assert_eq!(refused.id(), crate::error::ErrorId::SshFailed);
        assert!(refused.to_string().contains("known hosts"));
    }

    #[tokio::test]
    async fn a_key_with_a_passphrase_opens_with_it_and_with_no_other() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("id_ed25519");
        let key =
            russh::keys::PrivateKey::random(&mut rand::rng(), russh::keys::Algorithm::Ed25519)
                .unwrap();
        let locked = key.encrypt(&mut rand::rng(), "right phrase").unwrap();
        let text = locked.to_openssh(ssh_key::LineEnding::LF).unwrap();
        std::fs::write(&path, text.as_bytes()).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
        }
        let hop = Hop {
            host: "bastion".to_owned(),
            port: 22,
            user: "deploy".to_owned(),
            key_files: vec![path.clone()],
        };
        for (phrase, opens) in [
            (Some("right phrase"), true),
            (Some("wrong phrase"), false),
            (None, false),
        ] {
            let mut with_phrase = settings("bastion", Vec::new(), None);
            with_phrase.password =
                phrase.map(|text| Resolved::new(Secret::new(text.to_owned()), Origin::Profile));
            let keys = load_keys(std::slice::from_ref(&hop), &with_phrase)
                .await
                .unwrap();
            match &keys[&path] {
                Ok(opened) => {
                    assert!(opens, "{phrase:?} opened the key");
                    assert_eq!(opened.key.public_key(), key.public_key());
                }
                Err(error) => {
                    assert!(!opens, "{phrase:?}: {error}");
                    assert!(error.contains("encrypted"), "{error}");
                    assert_eq!(
                        error.contains("does not open it"),
                        phrase.is_some(),
                        "{error}"
                    );
                }
            }
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_missing_ssh_program_is_named_with_the_key_that_needs_it() {
        let rsa_key = RsaKey {
            file: PathBuf::from("/keys/id_rsa"),
            key: Arc::new(
                russh::keys::PrivateKey::random(&mut rand::rng(), russh::keys::Algorithm::Ed25519)
                    .unwrap(),
            ),
            is_locked: false,
        };
        let missing = openssh::Error::Master(std::io::ErrorKind::NotFound.into());
        let told = system_ssh_error("bastion", Some(&rsa_key), &missing).to_string();
        assert!(told.contains("/keys/id_rsa"), "{told}");
        assert!(
            told.contains("`ssh`") && told.contains("not found"),
            "{told}"
        );
        let refused = openssh::Error::Disconnected;
        let told = system_ssh_error("bastion", Some(&rsa_key), &refused).to_string();
        assert!(!told.contains("not found"), "{told}");
    }

    #[test]
    fn an_unknown_host_key_becomes_the_refusal_with_its_fingerprint() {
        let error = host_key_error(
            "bastion",
            22,
            Some(HostKeyVerdict::Unknown("SHA256:abc".to_owned())),
            russh::Error::Disconnect,
        );
        assert_eq!(error.id(), crate::error::ErrorId::SshHostKeyUnknown);
        assert!(error.to_string().contains("SHA256:abc"));
        assert!(error.remedy().contains("--ssh-trust-new-host"));
        let changed = host_key_error(
            "bastion",
            22,
            Some(HostKeyVerdict::Changed {
                line: 4,
                fingerprint: "SHA256:new".to_owned(),
            }),
            russh::Error::Disconnect,
        );
        assert!(changed.to_string().contains("line 4"));
        let nothing_shared = russh::Error::NoCommonAlgo {
            kind: russh::AlgorithmKind::Cipher,
            ours: vec!["a".to_owned()],
            theirs: vec!["b".to_owned()],
        };
        assert!(
            host_key_error("bastion", 22, None, nothing_shared)
                .to_string()
                .contains("--ssh-transport system")
        );
    }

    #[test]
    fn the_password_secret_stays_out_of_debug_output() {
        let mut with_password = settings("bastion", Vec::new(), None);
        with_password.password = Some(Resolved::new(
            Secret::new("hunter2".to_owned()),
            Origin::Profile,
        ));
        let shown = format!("{with_password:?}");
        assert!(!shown.contains("hunter2"));
    }
}
