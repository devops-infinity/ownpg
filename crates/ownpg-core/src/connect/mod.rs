pub mod role;
mod rsa_key_file;
mod rsa_signer;
pub mod ssh;
pub mod tls;

use std::fmt;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use tokio::io::{AsyncRead, AsyncWrite};
use tokio_postgres::error::{DbError, Severity};
use tokio_postgres::tls::MakeTlsConnect;
use tokio_postgres::{AsyncMessage, CancelToken, Client, Connection};

use crate::config::presets::{self, FALLBACK_TCP_HOST, FALLBACK_TCP_USER};
use crate::config::{ChannelBinding, Origin, Settings, SslMode, SslNegotiation};
use crate::error::{Error, Result};
use crate::notices::{LOGIN_WARNING, happened_outside};

pub use tls::{Tls, TlsPlan, Verification};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Endpoint {
    Socket { directory: PathBuf, port: u16 },
    Tcp { host: String, port: u16 },
}

impl Endpoint {
    #[must_use]
    pub fn is_socket(&self) -> bool {
        matches!(self, Self::Socket { .. })
    }
}

impl fmt::Display for Endpoint {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Socket { directory, port } => {
                write!(f, "{}", presets::socket_path(directory, *port).display())
            }
            Self::Tcp { host, port } => write!(f, "{host}:{port}"),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Candidate {
    pub endpoint: Endpoint,
    pub user: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Attempt {
    pub target: String,
    pub user: String,
    pub outcome: std::result::Result<(), String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Via {
    Socket,
    Tcp,
    Ssh,
}

impl Via {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Socket => "unix socket",
            Self::Tcp => "tcp",
            Self::Ssh => "ssh tunnel",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionDetails {
    pub target: String,
    pub via: Via,
    pub endpoint: Option<Endpoint>,
    pub user: String,
    pub tls: Option<TlsPlan>,
    pub is_tls_used: Option<bool>,
    pub server_version: String,
    pub server_version_num: i32,
    pub role: String,
    pub database: String,
    pub search_path: String,
    pub pooled: bool,
    pub attempts: Vec<Attempt>,
}

pub struct Session {
    pub client: Client,
    pub cancel: CancelToken,
    pub details: SessionDetails,
    tls: Arc<Tls>,
    driver: tokio::task::JoinHandle<()>,
    reopen: Option<Arc<ssh::Reopen>>,
    lifetime_guards: Vec<Box<dyn std::any::Any + Send + Sync>>,
    has_moved_schema: std::sync::atomic::AtomicBool,
    needs_clean_up: std::sync::atomic::AtomicBool,
}

#[derive(Clone)]
pub struct Canceller {
    token: CancelToken,
    tls: Arc<Tls>,
    reopen: Option<Arc<ssh::Reopen>>,
    target: String,
}

impl fmt::Debug for Canceller {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Canceller")
            .field("target", &self.target)
            .finish_non_exhaustive()
    }
}

impl Canceller {
    pub async fn cancel(&self) -> Result<()> {
        let failed = |error: tokio_postgres::Error| Error::ProtocolFailed {
            detail: format!("the cancel request failed: {error}"),
        };
        let Some(reopen) = &self.reopen else {
            return self
                .token
                .cancel_query(self.tls.connector.clone())
                .await
                .map_err(failed);
        };
        let stream = reopen.open(LIVENESS_TIMEOUT).await?;
        let mut make = self.tls.connector.clone();
        let connect = match <tokio_postgres_rustls::MakeRustlsConnect as MakeTlsConnect<
            TunnelStream,
        >>::make_tls_connect(&mut make, reopen.target_host())
        {
            Ok(connect) => connect,
            Err(never) => match never {},
        };
        self.token
            .cancel_query_raw(stream, connect)
            .await
            .map_err(failed)
    }
}

impl fmt::Debug for Session {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Session")
            .field("details", &self.details)
            .finish()
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        self.driver.abort();
    }
}

pub const LIVENESS_TIMEOUT: Duration = Duration::from_secs(5);
pub const KEEPALIVE_IDLE: Duration = Duration::from_secs(30);
pub const KEEPALIVE_INTERVAL: Duration = Duration::from_secs(10);

impl Session {
    pub async fn is_alive(&self) -> bool {
        if self.client.is_closed() {
            return false;
        }
        matches!(
            tokio::time::timeout(LIVENESS_TIMEOUT, self.client.check_connection()).await,
            Ok(Ok(()))
        )
    }

    pub async fn use_schema(&self, schema: &str) -> Result<()> {
        use std::sync::atomic::Ordering;
        if self.details.pooled
            || (schema == self.details.search_path
                && !self.has_moved_schema.load(Ordering::Relaxed))
        {
            return Ok(());
        }
        self.has_moved_schema.store(true, Ordering::Relaxed);
        self.client
            .batch_execute(&format!("SET search_path = {}", search_path_text(schema)))
            .await
            .map_err(|error| describe_sqlstate(&error))
    }

    pub fn close(&self) {
        self.driver.abort();
    }

    pub(crate) fn clean_up_statements(
        &self,
        transaction_timeout: Option<Duration>,
    ) -> Option<String> {
        let is_needed = self
            .needs_clean_up
            .swap(false, std::sync::atomic::Ordering::Relaxed);
        if !is_needed || self.details.pooled || self.client.is_closed() {
            return None;
        }
        let mut statements =
            "CLOSE ALL; SET SESSION AUTHORIZATION DEFAULT; RESET ROLE; RESET ALL; UNLISTEN *"
                .to_owned();
        if let Some(timeout) = transaction_timeout {
            statements.push_str(&format!(
                "; SET transaction_timeout = {}",
                timeout.as_millis()
            ));
        }
        self.expect_other_schema();
        Some(statements)
    }

    pub async fn clean_up(&self, transaction_timeout: Option<Duration>) -> Result<()> {
        let Some(statements) = self.clean_up_statements(transaction_timeout) else {
            return Ok(());
        };
        self.client
            .batch_execute(&format!(
                "{statements}; SELECT pg_catalog.pg_advisory_unlock_all()"
            ))
            .await
            .map_err(|error| {
                self.expect_a_block();
                describe_sqlstate(&error)
            })
    }

    pub fn expect_a_block(&self) {
        self.needs_clean_up
            .store(true, std::sync::atomic::Ordering::Relaxed);
    }

    pub fn expect_other_schema(&self) {
        self.has_moved_schema
            .store(true, std::sync::atomic::Ordering::Relaxed);
    }

    pub async fn ready_for_reuse(&self) -> bool {
        if self.client.is_closed() {
            return false;
        }
        let probe = tokio::time::timeout(
            LIVENESS_TIMEOUT,
            self.client.simple_query(
                "SELECT now() <> statement_timestamp(), EXISTS (SELECT 1 FROM pg_catalog.pg_class WHERE relnamespace = pg_catalog.pg_my_temp_schema())",
            ),
        )
        .await;
        let (open_block, temporary) = match probe {
            Ok(Ok(messages)) => messages
                .iter()
                .find_map(|message| match message {
                    tokio_postgres::SimpleQueryMessage::Row(row) => {
                        Some((row.get(0) == Some("t"), row.get(1) == Some("t")))
                    }
                    _ => None,
                })
                .unwrap_or((false, false)),
            Ok(Err(error))
                if error.code()
                    == Some(&tokio_postgres::error::SqlState::IN_FAILED_SQL_TRANSACTION) =>
            {
                (true, true)
            }
            Ok(Err(_)) | Err(_) => return false,
        };
        let mut reset_statements = Vec::new();
        if open_block {
            tracing::warn!(target = %self.details.target, "a pooled connection came back inside an open transaction; it is rolled back before reuse");
            reset_statements.push("ROLLBACK");
        }
        if temporary {
            reset_statements.push("DISCARD TEMP");
        }
        if reset_statements.is_empty() {
            return true;
        }
        matches!(
            tokio::time::timeout(
                LIVENESS_TIMEOUT,
                self.client.batch_execute(&reset_statements.join("; "))
            )
            .await,
            Ok(Ok(()))
        )
    }

    #[must_use]
    pub fn canceller(&self) -> Canceller {
        Canceller {
            token: self.cancel.clone(),
            tls: Arc::clone(&self.tls),
            reopen: self.reopen.clone(),
            target: self.details.target.clone(),
        }
    }

    pub async fn cancel_running_statement(&self) -> Result<()> {
        self.canceller().cancel().await
    }
}

#[cfg(unix)]
pin_project_lite::pin_project! {
    #[project = TunnelStreamProj]
    pub enum TunnelStream {
        Channel { #[pin] inner: russh::ChannelStream<russh::client::Msg> },
        Unix { #[pin] inner: tokio::net::UnixStream },
    }
}

#[cfg(not(unix))]
pin_project_lite::pin_project! {
    #[project = TunnelStreamProj]
    pub enum TunnelStream {
        Channel { #[pin] inner: russh::ChannelStream<russh::client::Msg> },
    }
}

impl std::fmt::Debug for TunnelStream {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Channel { .. } => f.write_str("TunnelStream::Channel"),
            #[cfg(unix)]
            Self::Unix { .. } => f.write_str("TunnelStream::Unix"),
        }
    }
}

impl AsyncRead for TunnelStream {
    fn poll_read(
        self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buffer: &mut tokio::io::ReadBuf<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        match self.project() {
            TunnelStreamProj::Channel { inner } => inner.poll_read(cx, buffer),
            #[cfg(unix)]
            TunnelStreamProj::Unix { inner } => inner.poll_read(cx, buffer),
        }
    }
}

impl AsyncWrite for TunnelStream {
    fn poll_write(
        self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buffer: &[u8],
    ) -> std::task::Poll<std::io::Result<usize>> {
        match self.project() {
            TunnelStreamProj::Channel { inner } => inner.poll_write(cx, buffer),
            #[cfg(unix)]
            TunnelStreamProj::Unix { inner } => inner.poll_write(cx, buffer),
        }
    }

    fn poll_flush(
        self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        match self.project() {
            TunnelStreamProj::Channel { inner } => inner.poll_flush(cx),
            #[cfg(unix)]
            TunnelStreamProj::Unix { inner } => inner.poll_flush(cx),
        }
    }

    fn poll_shutdown(
        self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        match self.project() {
            TunnelStreamProj::Channel { inner } => inner.poll_shutdown(cx),
            #[cfg(unix)]
            TunnelStreamProj::Unix { inner } => inner.poll_shutdown(cx),
        }
    }
}

#[derive(Clone)]
pub struct Connector {
    settings: Arc<Settings>,
    ssh_hints: ssh::Hints,
    tls: tokio::sync::OnceCell<Arc<Tls>>,
}

impl fmt::Debug for Connector {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Connector").finish_non_exhaustive()
    }
}

#[derive(Debug, Clone)]
struct LoginWarnings {
    told: Arc<Mutex<Option<Vec<String>>>>,
}

impl LoginWarnings {
    fn before_the_first_call() -> Self {
        Self {
            told: Arc::new(Mutex::new(Some(Vec::new()))),
        }
    }

    fn take_in(&self, notice: &DbError) {
        if notice.parsed_severity() != Some(Severity::Warning) {
            return;
        }
        let mut told = self.told.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(told) = told.as_mut() {
            told.push(notice.detail().map_or_else(
                || notice.message().to_owned(),
                |detail| format!("{}: {detail}", notice.message()),
            ));
        }
    }

    fn report(&self) {
        let told = self
            .told
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take()
            .unwrap_or_default();
        if !told.is_empty() {
            happened_outside(
                LOGIN_WARNING
                    .report("PostgreSQL gave a warning when OwnPG signed in")
                    .because(&told.join("; ")),
            );
        }
    }
}

async fn drive<S, T>(mut connection: Connection<S, T>, warnings: LoginWarnings)
where
    S: AsyncRead + AsyncWrite + Unpin,
    T: AsyncRead + AsyncWrite + Unpin,
{
    loop {
        match std::future::poll_fn(|context| connection.poll_message(context)).await {
            Some(Ok(AsyncMessage::Notice(notice))) => {
                warnings.take_in(&notice);
            }
            Some(Ok(_)) => {}
            Some(Err(error)) => {
                tracing::warn!(%error, "the database connection ended");
                return;
            }
            None => return,
        }
    }
}

impl Connector {
    #[must_use]
    pub fn new(settings: Arc<Settings>) -> Self {
        Self {
            settings,
            ssh_hints: ssh::Hints::default(),
            tls: tokio::sync::OnceCell::new(),
        }
    }

    pub async fn tls(&self) -> Result<Arc<Tls>> {
        self.tls
            .get_or_try_init(|| async {
                let settings = Arc::clone(&self.settings);
                let target = settings
                    .connection
                    .host
                    .as_ref()
                    .map_or_else(|| "the database".to_owned(), |host| host.value.clone());
                tokio::task::spawn_blocking(move || {
                    tls::build(&settings.connection, &target).map(Arc::new)
                })
                .await
                .map_err(|error| Error::ProtocolFailed {
                    detail: format!("the TLS setup task failed: {error}"),
                })?
            })
            .await
            .cloned()
    }

    #[must_use]
    pub const fn ssh_hints(&self) -> &ssh::Hints {
        &self.ssh_hints
    }

    #[must_use]
    pub fn with_ssh_hints(mut self, hints: ssh::Hints) -> Self {
        self.ssh_hints = hints;
        self
    }

    #[must_use]
    pub fn candidates(&self) -> Vec<Candidate> {
        let connection = &self.settings.connection;
        let port = connection.port.value;
        let user = connection.user.value.clone();
        if let Some(host) = &connection.host {
            let endpoint = if presets::is_socket_directory(&host.value) {
                Endpoint::Socket {
                    directory: PathBuf::from(&host.value),
                    port,
                }
            } else {
                Endpoint::Tcp {
                    host: host.value.clone(),
                    port,
                }
            };
            return vec![Candidate { endpoint, user }];
        }
        if let Some(hostaddr) = &connection.hostaddr {
            return vec![Candidate {
                endpoint: Endpoint::Tcp {
                    host: hostaddr.value.clone(),
                    port,
                },
                user,
            }];
        }
        let mut candidates: Vec<Candidate> = presets::discovery_socket_directories()
            .into_iter()
            .map(|directory| Candidate {
                endpoint: Endpoint::Socket { directory, port },
                user: user.clone(),
            })
            .collect();
        let fallback_user = if connection.user.origin == Origin::Preset {
            FALLBACK_TCP_USER.to_owned()
        } else {
            user
        };
        candidates.push(Candidate {
            endpoint: Endpoint::Tcp {
                host: FALLBACK_TCP_HOST.to_owned(),
                port,
            },
            user: fallback_user,
        });
        candidates
    }

    pub fn driver_config(
        &self,
        candidate: &Candidate,
        ssl_mode: SslMode,
    ) -> tokio_postgres::Config {
        self.base_config(candidate, ssl_mode, true)
    }

    #[must_use]
    pub fn admin_console_config(
        &self,
        candidate: &Candidate,
        database: &str,
    ) -> tokio_postgres::Config {
        let mut config = self.base_config(candidate, self.settings.connection.sslmode.value, false);
        config.dbname(database);
        config
    }

    fn base_config(
        &self,
        candidate: &Candidate,
        ssl_mode: SslMode,
        include_session_options: bool,
    ) -> tokio_postgres::Config {
        let settings = &self.settings;
        let connection = &settings.connection;
        let mut config = tokio_postgres::Config::new();
        match &candidate.endpoint {
            #[cfg(unix)]
            Endpoint::Socket { directory, port } => {
                config.host_path(directory);
                config.port(*port);
                config.ssl_mode(tokio_postgres::config::SslMode::Disable);
            }
            #[cfg(not(unix))]
            Endpoint::Socket { port, .. } => {
                config.port(*port);
                config.ssl_mode(tokio_postgres::config::SslMode::Disable);
            }
            Endpoint::Tcp { host, port } => {
                config.host(host);
                config.port(*port);
                config.ssl_mode(driver_ssl_mode(ssl_mode));
            }
        }
        if let Some(hostaddr) = &connection.hostaddr
            && connection.host.is_some()
            && let Ok(address) = hostaddr.value.parse()
        {
            config.hostaddr(address);
        }
        config.user(&candidate.user);
        config.dbname(&settings.database.value);
        let password = if candidate.user == connection.user.value {
            connection.password.as_ref()
        } else {
            connection.fallback_password.as_ref()
        };
        if let Some(password) = password {
            config.password(password.value.expose());
        }
        config.channel_binding(match connection.channel_binding.value {
            ChannelBinding::Disable => tokio_postgres::config::ChannelBinding::Disable,
            ChannelBinding::Prefer => tokio_postgres::config::ChannelBinding::Prefer,
            ChannelBinding::Require => tokio_postgres::config::ChannelBinding::Require,
        });
        config.ssl_negotiation(match connection.ssl_negotiation.value {
            SslNegotiation::Postgres => tokio_postgres::config::SslNegotiation::Postgres,
            SslNegotiation::Direct => tokio_postgres::config::SslNegotiation::Direct,
        });
        config.connect_timeout(connection.connect_timeout.value);
        config.application_name(&connection.application_name.value);
        config.keepalives(true);
        config.keepalives_idle(KEEPALIVE_IDLE);
        config.keepalives_interval(KEEPALIVE_INTERVAL);
        config.keepalives_retries(3);
        #[cfg(target_os = "linux")]
        config.tcp_user_timeout(connection.connect_timeout.value);
        let mut options = Vec::new();
        if include_session_options && settings.connection.pooled.value != Some(true) {
            options.extend(
                session_settings(settings, None)
                    .into_iter()
                    .map(|(name, value)| format!("-c {name}={value}")),
            );
        }
        if let Some(extra) = connection
            .options
            .as_ref()
            .filter(|_| include_session_options)
        {
            options.push(extra.value.clone());
        }
        if !options.is_empty() {
            config.options(options.join(" "));
        }
        config
    }

    pub async fn connect(&self) -> Result<Session> {
        if let Some(ssh) = &self.settings.ssh {
            return self.connect_through_ssh(ssh).await;
        }
        let candidates = self.candidates();
        let mut attempts = Vec::new();
        let mut last_error: Option<Box<dyn std::error::Error + Send + Sync>> = None;
        let tls = self.tls().await?;
        for candidate in candidates {
            let target = candidate.endpoint.to_string();
            match self.connect_candidate(&candidate, &tls).await {
                Ok(mut session) => {
                    attempts.push(Attempt {
                        target,
                        user: candidate.user.clone(),
                        outcome: Ok(()),
                    });
                    session.details.attempts = attempts;
                    return Ok(session);
                }
                Err(error) => {
                    attempts.push(Attempt {
                        target,
                        user: candidate.user.clone(),
                        outcome: Err(error.to_string()),
                    });
                    let is_told = last_error.as_deref().is_some_and(is_absent_database);
                    if !is_told {
                        last_error = Some(error);
                    }
                }
            }
        }
        Err(Error::ConnectFailed {
            tried_addresses: attempts
                .iter()
                .map(|attempt| format!("{} as {}", attempt.target, attempt.user))
                .collect(),
            source: last_error.unwrap_or_else(|| "no connection candidate".into()),
        })
    }

    async fn connect_candidate(
        &self,
        candidate: &Candidate,
        tls: &Arc<Tls>,
    ) -> std::result::Result<Session, Box<dyn std::error::Error + Send + Sync>> {
        let requested = self.settings.connection.sslmode.value;
        let first = if requested == SslMode::Allow {
            SslMode::Disable
        } else {
            requested
        };
        match self.connect_once(candidate, tls, first).await {
            Ok(session) => Ok(session),
            Err(error) if requested == SslMode::Allow && !candidate.endpoint.is_socket() => {
                tracing::debug!(%error, "retrying with TLS after the plain attempt was refused");
                self.connect_once(candidate, tls, SslMode::Prefer).await
            }
            Err(error) => Err(error),
        }
    }

    async fn connect_once(
        &self,
        candidate: &Candidate,
        tls: &Arc<Tls>,
        ssl_mode: SslMode,
    ) -> std::result::Result<Session, Box<dyn std::error::Error + Send + Sync>> {
        #[cfg(not(unix))]
        if let Endpoint::Socket { directory, .. } = &candidate.endpoint {
            return Err(format!(
                "{} is a Unix socket directory, and Unix socket connections need macOS or Linux; give a TCP host",
                directory.display()
            )
            .into());
        }
        let config = self.driver_config(candidate, ssl_mode);
        let budget = self.settings.connection.connect_timeout.value;
        let (client, connection) =
            tokio::time::timeout(budget, config.connect(tls.connector.clone()))
                .await
                .map_err(|_| {
                    std::io::Error::new(
                        std::io::ErrorKind::TimedOut,
                        format!(
                            "no answer from {} within {} seconds",
                            candidate.endpoint,
                            budget.as_secs()
                        ),
                    )
                })??;
        let warnings = LoginWarnings::before_the_first_call();
        let driver = tokio::spawn(drive(connection, warnings.clone()));
        let via = if candidate.endpoint.is_socket() {
            Via::Socket
        } else {
            Via::Tcp
        };
        self.build_session(
            client,
            driver,
            tls,
            candidate.endpoint.to_string(),
            via,
            Some(candidate.endpoint.clone()),
            candidate,
        )
        .await
        .inspect(|_| warnings.report())
    }

    async fn connect_through_ssh(&self, ssh: &crate::config::SshSettings) -> Result<Session> {
        let candidate = self
            .candidates()
            .into_iter()
            .find(|candidate| !candidate.endpoint.is_socket())
            .ok_or_else(|| Error::SshFailed {
                host: ssh.host.value.clone(),
                detail: "a tunnel needs a TCP host and port on the far side; a socket directory cannot be forwarded".to_owned(),
                source: None,
            })?;
        let (target_host, target_port) = match &candidate.endpoint {
            Endpoint::Tcp { host, port } => (host.clone(), *port),
            Endpoint::Socket { .. } => {
                return Err(Error::SshFailed {
                    host: ssh.host.value.clone(),
                    detail: "a tunnel needs a TCP host and port on the far side".to_owned(),
                    source: None,
                });
            }
        };
        let tunnel = ssh::open(ssh, &target_host, target_port, &self.ssh_hints).await?;
        let (stream, route, reopen, lifetime_guards) = tunnel.into_parts();
        let target_name = format!("{target_host}:{target_port} via {}", route.join(" -> "));
        let mut session = self
            .connect_over(stream, &target_name, Via::Ssh, &candidate)
            .await?;
        session.reopen = Some(Arc::new(reopen));
        session.lifetime_guards = lifetime_guards;
        Ok(session)
    }

    pub async fn connect_over<S>(
        &self,
        stream: S,
        target_name: &str,
        via: Via,
        candidate: &Candidate,
    ) -> Result<Session>
    where
        S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
    {
        let tls = self.tls().await?;
        let config = self.driver_config(candidate, self.settings.connection.sslmode.value);
        let host_name = match &candidate.endpoint {
            Endpoint::Tcp { host, .. } => host.clone(),
            Endpoint::Socket { .. } => "localhost".to_owned(),
        };
        let mut make = tls.connector.clone();
        let connect =
            match <tokio_postgres_rustls::MakeRustlsConnect as MakeTlsConnect<S>>::make_tls_connect(
                &mut make, &host_name,
            ) {
                Ok(connect) => connect,
                Err(never) => match never {},
            };
        let budget = self.settings.connection.connect_timeout.value;
        let (client, connection) =
            tokio::time::timeout(budget, config.connect_raw(stream, connect))
                .await
                .map_err(|_| Error::ConnectFailed {
                    tried_addresses: vec![format!("{target_name} as {}", candidate.user)],
                    source: format!("no answer within {} seconds", budget.as_secs()).into(),
                })?
                .map_err(|error| Error::ConnectFailed {
                    tried_addresses: vec![format!("{target_name} as {}", candidate.user)],
                    source: Box::new(error),
                })?;
        let warnings = LoginWarnings::before_the_first_call();
        let driver = tokio::spawn(drive(connection, warnings.clone()));
        self.build_session(
            client,
            driver,
            &tls,
            target_name.to_owned(),
            via,
            None,
            candidate,
        )
        .await
        .inspect(|_| warnings.report())
        .map_err(|error| Error::ConnectFailed {
            tried_addresses: vec![format!("{target_name} as {}", candidate.user)],
            source: error,
        })
    }

    async fn build_session(
        &self,
        client: Client,
        driver: tokio::task::JoinHandle<()>,
        tls: &Arc<Tls>,
        target: String,
        via: Via,
        endpoint: Option<Endpoint>,
        candidate: &Candidate,
    ) -> std::result::Result<Session, Box<dyn std::error::Error + Send + Sync>> {
        let used_ssl = match &candidate.endpoint {
            Endpoint::Socket { .. } => tokio_postgres::config::SslMode::Disable,
            Endpoint::Tcp { .. } => driver_ssl_mode(self.settings.connection.sslmode.value),
        };
        let is_pooled = self.settings.connection.pooled.value == Some(true);
        let schema = self.settings.schema.value.clone();
        let search_path = if is_pooled {
            String::new()
        } else {
            tokio::time::timeout(
                self.settings.connection.connect_timeout.value,
                client.query_typed(
                    "SELECT pg_catalog.set_config('search_path', $1, false)",
                    &[(
                        &search_path_text(&schema),
                        tokio_postgres::types::Type::TEXT,
                    )],
                ),
            )
            .await
            .map_err(|_| -> Box<dyn std::error::Error + Send + Sync> {
                "the session setup query timed out".into()
            })??;
            schema
        };
        let row = tokio::time::timeout(
            self.settings.connection.connect_timeout.value,
            client.query_typed_one(
                "SELECT current_setting('server_version_num')::int4, current_setting('server_version'), current_user::text, current_database()::text",
                &[],
            ),
        )
        .await
        .map_err(|_| -> Box<dyn std::error::Error + Send + Sync> {
            "the session setup query timed out".into()
        })??;
        let server_version_num: i32 = row.try_get(0)?;
        let server_version: String = row.try_get(1)?;
        let role: String = row.try_get(2)?;
        let database: String = row.try_get(3)?;
        if !is_pooled && server_version_num >= 170_000 {
            let millis = self.settings.limits.transaction_timeout.value.as_millis();
            tokio::time::timeout(
                self.settings.connection.connect_timeout.value,
                client.batch_execute(&format!("SET transaction_timeout = {millis}")),
            )
            .await
            .map_err(|_| -> Box<dyn std::error::Error + Send + Sync> {
                "the session setup query timed out".into()
            })??;
        }
        let is_tls_used = tls_used_from(used_ssl);
        let cancel = client.cancel_token();
        Ok(Session {
            client,
            cancel,
            details: SessionDetails {
                target,
                via,
                endpoint,
                user: candidate.user.clone(),
                tls: (via != Via::Socket).then_some(tls.plan),
                is_tls_used,
                server_version,
                server_version_num,
                role,
                database,
                search_path,
                pooled: is_pooled,
                attempts: Vec::new(),
            },
            tls: Arc::clone(tls),
            driver,
            reopen: None,
            lifetime_guards: Vec::new(),
            has_moved_schema: std::sync::atomic::AtomicBool::new(false),
            needs_clean_up: std::sync::atomic::AtomicBool::new(false),
        })
    }
}

fn search_path_text(schema: &str) -> String {
    let is_plain = schema.chars().enumerate().all(|(place, character)| {
        character == '_'
            || character.is_ascii_lowercase()
            || (place > 0 && character.is_ascii_digit())
    });
    if is_plain && !schema.is_empty() {
        schema.to_owned()
    } else {
        crate::render::quote_identifier(schema)
    }
}

#[must_use]
pub fn session_settings(
    settings: &Settings,
    server_version_num: Option<i32>,
) -> Vec<(&'static str, String)> {
    let limits = &settings.limits;
    let mut buffer = vec![
        (
            "statement_timeout",
            limits.statement_timeout.value.as_millis().to_string(),
        ),
        (
            "lock_timeout",
            limits.lock_timeout.value.as_millis().to_string(),
        ),
        (
            "idle_in_transaction_session_timeout",
            crate::config::expiry_headroom(limits.handle_expiry.value)
                .as_millis()
                .to_string(),
        ),
        ("client_encoding", "UTF8".to_owned()),
    ];
    if server_version_num.is_some_and(|version| version >= 170_000) {
        buffer.push((
            "transaction_timeout",
            limits.transaction_timeout.value.as_millis().to_string(),
        ));
    }
    buffer
}

#[must_use]
pub fn pooled_transaction_prefix(settings: &Settings, server_version_num: i32) -> Option<String> {
    if settings.connection.pooled.value != Some(true) {
        return None;
    }
    let mut statements = vec!["SET LOCAL search_path = ''".to_owned()];
    statements.extend(
        session_settings(settings, Some(server_version_num))
            .into_iter()
            .map(|(name, value)| {
                format!(
                    "SET LOCAL {name} = {}",
                    crate::render::quote_literal(&value)
                )
            }),
    );
    Some(statements.join("; "))
}

fn loopback_host(host: &str) -> bool {
    let trimmed = host.trim().trim_start_matches('[').trim_end_matches(']');
    if trimmed.eq_ignore_ascii_case("localhost") {
        return true;
    }
    trimmed
        .parse::<std::net::IpAddr>()
        .is_ok_and(|address| address.is_loopback())
}

fn target_host(target: &str) -> &str {
    let base = target.split(" via ").next().unwrap_or(target);
    if let Some(rest) = base.strip_prefix('[') {
        return rest.split(']').next().unwrap_or(base);
    }
    base.rsplit_once(':').map_or(base, |(host, _)| host)
}

impl SessionDetails {
    #[must_use]
    pub fn tls_warning(&self) -> Option<String> {
        if self.via == Via::Socket {
            return None;
        }
        let loopback = match &self.endpoint {
            Some(Endpoint::Socket { .. }) => true,
            Some(Endpoint::Tcp { host, .. }) => loopback_host(host),
            None => loopback_host(target_host(&self.target)),
        };
        if loopback {
            return None;
        }
        let plan = self.tls?;
        match (plan.driver_mode, plan.verification) {
            (tokio_postgres::config::SslMode::Disable, _) => Some(format!(
                "the connection to {} is not encrypted (sslmode=disable)",
                self.target
            )),
            (_, Verification::None) => Some(format!(
                "the connection to {} is not verified; set sslmode=verify-full with a root certificate for a remote server",
                self.target
            )),
            _ => None,
        }
    }
}

const DEPENDENT_OBJECTS_STATE: &str = "2BP01";
const CONNECTION_CLASS: &str = "08";
const ABSENT_DATABASE_STATE: &str = "3D000";

fn is_absent_database(source: &(dyn std::error::Error + Send + Sync + 'static)) -> bool {
    source
        .downcast_ref::<tokio_postgres::Error>()
        .and_then(tokio_postgres::Error::as_db_error)
        .is_some_and(|refusal| refusal.code().code() == ABSENT_DATABASE_STATE)
}

#[must_use]
pub fn names_no_database(error: &Error) -> bool {
    matches!(error, Error::ConnectFailed { source, .. } if is_absent_database(source.as_ref()))
}

fn with_dependents(db: &tokio_postgres::error::DbError) -> String {
    match db.detail() {
        Some(detail)
            if db.code().code() == DEPENDENT_OBJECTS_STATE
                || db.code().code().starts_with(CONNECTION_CLASS) =>
        {
            format!(
                "{}: {}",
                db.message(),
                detail.lines().collect::<Vec<_>>().join("; ")
            )
        }
        _ => db.message().to_owned(),
    }
}

pub fn describe_sqlstate(error: &tokio_postgres::Error) -> Error {
    match error.as_db_error() {
        Some(db) => Error::SqlFailed {
            sqlstate: Some(db.code().code().to_owned()),
            message: crate::shape::sanitize(&with_dependents(db)),
        },
        None => Error::SqlFailed {
            sqlstate: None,
            message: crate::shape::sanitize(&error.to_string()),
        },
    }
}

pub(crate) fn driver_ssl_mode(mode: SslMode) -> tokio_postgres::config::SslMode {
    match mode {
        SslMode::Disable => tokio_postgres::config::SslMode::Disable,
        SslMode::Allow | SslMode::Prefer => tokio_postgres::config::SslMode::Prefer,
        SslMode::Require | SslMode::VerifyCa | SslMode::VerifyFull => {
            tokio_postgres::config::SslMode::Require
        }
    }
}

fn tls_used_from(driver_mode: tokio_postgres::config::SslMode) -> Option<bool> {
    match driver_mode {
        tokio_postgres::config::SslMode::Disable => Some(false),
        tokio_postgres::config::SslMode::Require => Some(true),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{Environment, FlagLayer, Sources, resolve};

    fn settings_for(flag_layer: FlagLayer, env: &Environment) -> Settings {
        let directory = tempfile::tempdir().unwrap();
        let paths = crate::config::AppPaths::from_base(
            directory.path().join("c"),
            directory.path().join("d"),
        );
        resolve(
            flag_layer,
            Sources {
                env,
                paths,
                keychain: None,
            },
        )
        .unwrap()
        .0
    }

    #[test]
    fn with_no_host_the_candidates_probe_sockets_then_loopback_as_postgres() {
        let env = Environment::default().with_os_user("sharkar");
        let settings = settings_for(
            FlagLayer {
                database: Some("app".to_owned()),
                ..FlagLayer::default()
            },
            &env,
        );
        let connector = Connector::new(Arc::new(settings));
        let candidates = connector.candidates();
        let sockets = presets::discovery_socket_directories().len();
        assert_eq!(candidates.len(), sockets + 1);
        for candidate in &candidates[..sockets] {
            assert!(candidate.endpoint.is_socket());
            assert_eq!(candidate.user, "sharkar");
        }
        let last = candidates.last().unwrap();
        assert_eq!(
            last.endpoint,
            Endpoint::Tcp {
                host: "127.0.0.1".to_owned(),
                port: 5432
            }
        );
        assert_eq!(last.user, "postgres");
    }

    #[test]
    fn an_explicit_user_survives_into_the_loopback_fallback() {
        let env = Environment::default().with_os_user("sharkar");
        let settings = settings_for(
            FlagLayer {
                database: Some("app".to_owned()),
                user: Some("claude_dev".to_owned()),
                ..FlagLayer::default()
            },
            &env,
        );
        let candidates = Connector::new(Arc::new(settings)).candidates();
        assert_eq!(candidates.last().unwrap().user, "claude_dev");
    }

    #[test]
    fn a_named_host_is_the_only_candidate_and_a_slash_means_a_socket() {
        let env = Environment::default();
        let tcp = settings_for(
            FlagLayer {
                database: Some("app".to_owned()),
                host: Some("db.internal".to_owned()),
                port: Some(5433),
                ..FlagLayer::default()
            },
            &env,
        );
        let candidates = Connector::new(Arc::new(tcp)).candidates();
        assert_eq!(candidates.len(), 1);
        assert_eq!(candidates[0].endpoint.to_string(), "db.internal:5433");
        let socket = settings_for(
            FlagLayer {
                database: Some("app".to_owned()),
                host: Some("/tmp".to_owned()),
                ..FlagLayer::default()
            },
            &env,
        );
        let candidates = Connector::new(Arc::new(socket)).candidates();
        assert_eq!(candidates[0].endpoint.to_string(), "/tmp/.s.PGSQL.5432");
    }

    #[cfg(not(unix))]
    #[tokio::test]
    async fn a_socket_directory_host_is_refused_off_unix_with_the_reason() {
        let settings = settings_for(
            FlagLayer {
                database: Some("app".to_owned()),
                host: Some("/tmp".to_owned()),
                ..FlagLayer::default()
            },
            &Environment::default(),
        );
        let Err(Error::ConnectFailed {
            tried_addresses: tried,
            source,
        }) = Connector::new(Arc::new(settings)).connect().await
        else {
            panic!("a socket directory host connected off Unix");
        };
        assert_eq!(tried.len(), 1);
        assert!(
            source
                .to_string()
                .contains("Unix socket connections need macOS or Linux"),
            "{source}"
        );
    }

    #[test]
    fn the_driver_config_carries_the_timeouts_and_the_encoding_unless_pooled() {
        let env = Environment::default().with_var("OWNPG_STATEMENT_TIMEOUT", "7");
        let settings = settings_for(
            FlagLayer {
                database: Some("app".to_owned()),
                host: Some("db.internal".to_owned()),
                ..FlagLayer::default()
            },
            &env,
        );
        let connector = Connector::new(Arc::new(settings));
        let candidate = connector.candidates().remove(0);
        let config = connector.driver_config(&candidate, SslMode::Prefer);
        let options = config.get_options().unwrap();
        assert!(options.contains("statement_timeout=7000"), "{options}");
        assert!(
            options.contains("idle_in_transaction_session_timeout=65000"),
            "{options}"
        );
        assert!(options.contains("client_encoding=UTF8"), "{options}");
        assert_eq!(config.get_dbname(), Some("app"));
        assert!(config.get_application_name().unwrap().starts_with("ownpg/"));
        let pooled_env = Environment::default().with_var("OWNPG_POOLED", "true");
        let pooled = settings_for(
            FlagLayer {
                database: Some("app".to_owned()),
                host: Some("db.internal".to_owned()),
                ..FlagLayer::default()
            },
            &pooled_env,
        );
        let connector = Connector::new(Arc::new(pooled));
        let candidate = connector.candidates().remove(0);
        assert!(
            connector
                .driver_config(&candidate, SslMode::Prefer)
                .get_options()
                .is_none()
        );
        let prefix = pooled_transaction_prefix(&connector.settings, 180_000).unwrap();
        assert!(
            prefix.starts_with("SET LOCAL search_path = ''; "),
            "{prefix}"
        );
        assert!(
            prefix.contains("SET LOCAL statement_timeout = '30000'"),
            "{prefix}"
        );
        assert!(
            prefix.contains("SET LOCAL client_encoding = 'UTF8'"),
            "{prefix}"
        );
        assert!(
            prefix.contains("SET LOCAL transaction_timeout = '"),
            "{prefix}"
        );
        assert!(
            !pooled_transaction_prefix(&connector.settings, 160_000)
                .unwrap()
                .contains("transaction_timeout"),
            "transaction_timeout exists from 17 on"
        );
        let plain = settings_for(
            FlagLayer {
                database: Some("app".to_owned()),
                ..FlagLayer::default()
            },
            &env,
        );
        assert!(pooled_transaction_prefix(&plain, 180_000).is_none());
    }

    #[test]
    fn the_tls_warning_fires_for_unverified_and_unencrypted_tcp_only() {
        let plan = |via: Via, mode: tokio_postgres::config::SslMode, verification: Verification| {
            SessionDetails {
                target: "db:5432".to_owned(),
                via,
                endpoint: None,
                user: String::new(),
                tls: (via != Via::Socket).then_some(TlsPlan {
                    driver_mode: mode,
                    verification,
                    roots: tls::RootSource::NotNeeded,
                    has_client_certificate: false,
                }),
                is_tls_used: None,
                server_version: String::new(),
                server_version_num: 180_000,
                role: String::new(),
                database: String::new(),
                search_path: String::new(),
                pooled: false,
                attempts: Vec::new(),
            }
        };
        assert!(
            plan(
                Via::Socket,
                tokio_postgres::config::SslMode::Disable,
                Verification::None
            )
            .tls_warning()
            .is_none()
        );
        assert!(
            plan(
                Via::Tcp,
                tokio_postgres::config::SslMode::Disable,
                Verification::None
            )
            .tls_warning()
            .unwrap()
            .contains("not encrypted")
        );
        assert!(
            plan(
                Via::Tcp,
                tokio_postgres::config::SslMode::Require,
                Verification::None
            )
            .tls_warning()
            .unwrap()
            .contains("not verified")
        );
        assert!(
            plan(
                Via::Tcp,
                tokio_postgres::config::SslMode::Require,
                Verification::Full
            )
            .tls_warning()
            .is_none()
        );
        for target in ["127.0.0.1:5432", "[::1]:5432", "localhost:5432"] {
            let mut local = plan(
                Via::Tcp,
                tokio_postgres::config::SslMode::Require,
                Verification::None,
            );
            local.target = target.to_owned();
            assert!(local.tls_warning().is_none(), "{target}");
            local.tls = Some(TlsPlan {
                driver_mode: tokio_postgres::config::SslMode::Disable,
                verification: Verification::None,
                roots: tls::RootSource::NotNeeded,
                has_client_certificate: false,
            });
            assert!(local.tls_warning().is_none(), "{target}");
        }
        let mut socket = plan(
            Via::Socket,
            tokio_postgres::config::SslMode::Disable,
            Verification::None,
        );
        socket.endpoint = Some(Endpoint::Socket {
            directory: "/tmp".into(),
            port: 5432,
        });
        assert!(socket.tls_warning().is_none());
        let mut ssh_loopback = plan(
            Via::Ssh,
            tokio_postgres::config::SslMode::Require,
            Verification::None,
        );
        ssh_loopback.target = "127.0.0.1:5432 via bastion".to_owned();
        assert!(ssh_loopback.tls_warning().is_none());
    }
}
