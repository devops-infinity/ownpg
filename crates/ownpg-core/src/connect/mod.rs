pub mod role;
pub mod ssh;
pub mod tls;

use std::fmt;
use std::future::Future;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::task::{Context, Poll};
use std::time::Duration;

use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio_postgres::tls::{MakeTlsConnect, TlsConnect, TlsStream};
use tokio_postgres::{CancelToken, Client};

use crate::config::presets::{self, FALLBACK_TCP_HOST, FALLBACK_TCP_USER};
use crate::config::{ChannelBinding, Origin, Settings, SslMode, SslNegotiation};
use crate::error::{Error, Result};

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

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TlsUse {
    NotApplicable,
    Plain,
    Encrypted,
}

impl TlsUse {
    fn observed(applicable: bool, used: &AtomicBool) -> Self {
        if !applicable {
            Self::NotApplicable
        } else if used.load(Ordering::Acquire) {
            Self::Encrypted
        } else {
            Self::Plain
        }
    }
}

impl<M> std::fmt::Debug for Observed<M> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Observed").finish_non_exhaustive()
    }
}

struct Observed<M> {
    inner: M,
    used: Arc<AtomicBool>,
}

impl<M> Observed<M> {
    fn new(inner: M) -> (Self, Arc<AtomicBool>) {
        let used = Arc::new(AtomicBool::new(false));
        (
            Self {
                inner,
                used: Arc::clone(&used),
            },
            used,
        )
    }
}

impl<S, M> MakeTlsConnect<S> for Observed<M>
where
    M: MakeTlsConnect<S>,
{
    type Stream = ObservedStream<M::Stream>;
    type TlsConnect = ObservedConnect<M::TlsConnect>;
    type Error = M::Error;

    fn make_tls_connect(&mut self, domain: &str) -> Result<Self::TlsConnect, Self::Error> {
        Ok(ObservedConnect {
            inner: self.inner.make_tls_connect(domain)?,
            used: Arc::clone(&self.used),
        })
    }
}

impl<C> std::fmt::Debug for ObservedConnect<C> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ObservedConnect").finish_non_exhaustive()
    }
}

struct ObservedConnect<C> {
    inner: C,
    used: Arc<AtomicBool>,
}

impl<S, C> TlsConnect<S> for ObservedConnect<C>
where
    C: TlsConnect<S>,
{
    type Stream = ObservedStream<C::Stream>;
    type Error = C::Error;
    type Future = ObservedFuture<C::Future>;

    fn connect(self, stream: S) -> Self::Future {
        ObservedFuture {
            inner: self.inner.connect(stream),
            used: self.used,
        }
    }
}

pin_project_lite::pin_project! {
    struct ObservedFuture<F> {
        #[pin]
        inner: F,
        used: Arc<AtomicBool>,
    }
}

impl<F, S, E> Future for ObservedFuture<F>
where
    F: Future<Output = Result<S, E>>,
{
    type Output = Result<ObservedStream<S>, E>;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let this = self.project();
        match this.inner.poll(cx) {
            Poll::Ready(Ok(stream)) => {
                this.used.store(true, Ordering::Release);
                Poll::Ready(Ok(ObservedStream { inner: stream }))
            }
            Poll::Ready(Err(error)) => Poll::Ready(Err(error)),
            Poll::Pending => Poll::Pending,
        }
    }
}

pin_project_lite::pin_project! {
    struct ObservedStream<S> {
        #[pin]
        inner: S,
    }
}

impl<S: AsyncRead> AsyncRead for ObservedStream<S> {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        self.project().inner.poll_read(cx, buf)
    }
}

impl<S: AsyncWrite> AsyncWrite for ObservedStream<S> {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<std::io::Result<usize>> {
        self.project().inner.poll_write(cx, buf)
    }

    fn poll_flush(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<std::io::Result<()>> {
        self.project().inner.poll_flush(cx)
    }

    fn poll_shutdown(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<std::io::Result<()>> {
        self.project().inner.poll_shutdown(cx)
    }
}

impl<S> std::fmt::Debug for ObservedStream<S> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ObservedStream").finish_non_exhaustive()
    }
}

impl<S: TlsStream> TlsStream for ObservedStream<S> {
    fn channel_binding(&self) -> tokio_postgres::tls::ChannelBinding {
        self.inner.channel_binding()
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionInfo {
    pub target: String,
    pub via: Via,
    pub endpoint: Option<Endpoint>,
    pub user: String,
    pub tls: Option<TlsPlan>,
    pub tls_used: TlsUse,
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
    pub info: SessionInfo,
    tls: Arc<Tls>,
    driver: tokio::task::JoinHandle<()>,
    reopen: Option<Arc<ssh::Reopen>>,
    kept_alive: Vec<Box<dyn std::any::Any + Send + Sync>>,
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
        let connect = <tokio_postgres_rustls::MakeRustlsConnect as MakeTlsConnect<
            TunnelStream,
        >>::make_tls_connect(&mut make, reopen.target_host())
        .map_err(|error| Error::TlsFailed {
            target: self.target.clone(),
            detail: error.to_string(),
            source: None,
        })?;
        self.token
            .cancel_query_raw(stream, connect)
            .await
            .map_err(failed)
    }
}

impl fmt::Debug for Session {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Session").field("info", &self.info).finish()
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
        let mut reset = Vec::new();
        if open_block {
            tracing::warn!(target = %self.info.target, "a pooled connection came back inside an open transaction; it is rolled back before reuse");
            reset.push("ROLLBACK");
        }
        if temporary {
            reset.push("DISCARD TEMP");
        }
        if reset.is_empty() {
            return true;
        }
        matches!(
            tokio::time::timeout(
                LIVENESS_TIMEOUT,
                self.client.batch_execute(&reset.join("; "))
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
            target: self.info.target.clone(),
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
        buf: &mut tokio::io::ReadBuf<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        match self.project() {
            TunnelStreamProj::Channel { inner } => inner.poll_read(cx, buf),
            #[cfg(unix)]
            TunnelStreamProj::Unix { inner } => inner.poll_read(cx, buf),
        }
    }
}

impl AsyncWrite for TunnelStream {
    fn poll_write(
        self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buf: &[u8],
    ) -> std::task::Poll<std::io::Result<usize>> {
        match self.project() {
            TunnelStreamProj::Channel { inner } => inner.poll_write(cx, buf),
            #[cfg(unix)]
            TunnelStreamProj::Unix { inner } => inner.poll_write(cx, buf),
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
        let mut candidates: Vec<Candidate> = presets::socket_directories()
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
        session_options: bool,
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
        if session_options && settings.connection.pooled.value != Some(true) {
            options.extend(
                session_settings(settings, None)
                    .into_iter()
                    .map(|(name, value)| format!("-c {name}={value}")),
            );
        }
        if let Some(extra) = connection.options.as_ref().filter(|_| session_options) {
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
                    session.info.attempts = attempts;
                    return Ok(session);
                }
                Err(error) => {
                    attempts.push(Attempt {
                        target,
                        user: candidate.user.clone(),
                        outcome: Err(error.to_string()),
                    });
                    last_error = Some(error);
                }
            }
        }
        Err(Error::ConnectFailed {
            tried: attempts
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
        let tls_applies = !candidate.endpoint.is_socket();
        let (observed, tls_used) = Observed::new(tls.connector.clone());
        let (client, connection) = tokio::time::timeout(budget, config.connect(observed))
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
        let driver = tokio::spawn(async move {
            if let Err(error) = connection.await {
                tracing::warn!(%error, "the database connection ended");
            }
        });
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
            TlsUse::observed(tls_applies, &tls_used),
        )
        .await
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
        let (stream, route, reopen, kept_alive) = tunnel.into_parts();
        let target_name = format!("{target_host}:{target_port} via {}", route.join(" -> "));
        let mut session = self
            .connect_over(stream, &target_name, Via::Ssh, &candidate)
            .await?;
        session.reopen = Some(Arc::new(reopen));
        session.kept_alive = kept_alive;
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
        let tls_applies = via != Via::Socket;
        let (mut make, tls_used) = Observed::new(tls.connector.clone());
        let connect = <Observed<tokio_postgres_rustls::MakeRustlsConnect> as MakeTlsConnect<
            S,
        >>::make_tls_connect(&mut make, &host_name)
        .map_err(|error| Error::TlsFailed {
            target: target_name.to_owned(),
            detail: error.to_string(),
            source: None,
        })?;
        let budget = self.settings.connection.connect_timeout.value;
        let (client, connection) =
            tokio::time::timeout(budget, config.connect_raw(stream, connect))
                .await
                .map_err(|_| Error::ConnectFailed {
                    tried: vec![format!("{target_name} as {}", candidate.user)],
                    source: format!("no answer within {} seconds", budget.as_secs()).into(),
                })?
                .map_err(|error| Error::ConnectFailed {
                    tried: vec![format!("{target_name} as {}", candidate.user)],
                    source: Box::new(error),
                })?;
        let driver = tokio::spawn(async move {
            if let Err(error) = connection.await {
                tracing::warn!(%error, "the database connection ended");
            }
        });
        self.build_session(
            client,
            driver,
            &tls,
            target_name.to_owned(),
            via,
            None,
            candidate,
            TlsUse::observed(tls_applies, &tls_used),
        )
        .await
        .map_err(|error| Error::ConnectFailed {
            tried: vec![format!("{target_name} as {}", candidate.user)],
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
        tls_used: TlsUse,
    ) -> std::result::Result<Session, Box<dyn std::error::Error + Send + Sync>> {
        let pooled = self.settings.connection.pooled.value == Some(true);
        let schema = self.settings.schema.value.clone();
        let search_path = if pooled {
            String::new()
        } else {
            client
                .query_typed(
                    "SELECT pg_catalog.set_config('search_path', $1, false)",
                    &[(&schema, tokio_postgres::types::Type::TEXT)],
                )
                .await?;
            schema
        };
        let row = client
            .query_typed_one(
                "SELECT current_setting('server_version_num')::int4, current_setting('server_version'), current_user::text, current_database()::text",
                &[],
            )
            .await?;
        let server_version_num: i32 = row.try_get(0)?;
        let server_version: String = row.try_get(1)?;
        let role: String = row.try_get(2)?;
        let database: String = row.try_get(3)?;
        if !pooled && server_version_num >= 170_000 {
            let millis = self.settings.limits.transaction_timeout.value.as_millis();
            client
                .batch_execute(&format!("SET transaction_timeout = {millis}"))
                .await?;
        }
        let cancel = client.cancel_token();
        Ok(Session {
            client,
            cancel,
            info: SessionInfo {
                target,
                via,
                endpoint,
                user: candidate.user.clone(),
                tls: (via != Via::Socket).then_some(tls.plan),
                tls_used,
                server_version,
                server_version_num,
                role,
                database,
                search_path,
                pooled,
                attempts: Vec::new(),
            },
            tls: Arc::clone(tls),
            driver,
            reopen: None,
            kept_alive: Vec::new(),
        })
    }
}

#[must_use]
pub fn session_settings(
    settings: &Settings,
    server_version_num: Option<i32>,
) -> Vec<(&'static str, String)> {
    let limits = &settings.limits;
    let mut out = vec![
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
        out.push((
            "transaction_timeout",
            limits.transaction_timeout.value.as_millis().to_string(),
        ));
    }
    out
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

impl SessionInfo {
    #[must_use]
    pub fn tls_warning(&self) -> Option<String> {
        let plan = self.tls?;
        if self.tls_used == TlsUse::Plain {
            return Some(format!(
                "the connection to {} is not encrypted (sslmode={})",
                self.target,
                plan.mode.as_str()
            ));
        }
        match plan.verification {
            Verification::None if self.tls_used == TlsUse::Encrypted => Some(format!(
                "the connection to {} is not verified; set sslmode=verify-full with a root certificate for a remote server",
                self.target
            )),
            _ => None,
        }
    }
}

pub fn describe_sqlstate(error: &tokio_postgres::Error) -> Error {
    match error.as_db_error() {
        Some(db) => Error::SqlFailed {
            sqlstate: Some(db.code().code().to_owned()),
            message: db.message().to_owned(),
        },
        None => Error::SqlFailed {
            sqlstate: None,
            message: error.to_string(),
        },
    }
}

fn driver_ssl_mode(mode: SslMode) -> tokio_postgres::config::SslMode {
    match mode {
        SslMode::Disable => tokio_postgres::config::SslMode::Disable,
        SslMode::Allow | SslMode::Prefer => tokio_postgres::config::SslMode::Prefer,
        SslMode::Require | SslMode::VerifyCa | SslMode::VerifyFull => {
            tokio_postgres::config::SslMode::Require
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{Environment, FlagLayer, Sources, resolve};

    fn settings_for(flags: FlagLayer, env: &Environment) -> Settings {
        let dir = tempfile::tempdir().unwrap();
        let paths = crate::config::AppPaths::from_base(dir.path().join("c"), dir.path().join("d"));
        resolve(
            flags,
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
        let sockets = presets::socket_directories().len();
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
        let Err(Error::ConnectFailed { tried, source }) =
            Connector::new(Arc::new(settings)).connect().await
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

    fn tls_plan(
        mode: SslMode,
        driver_mode: tokio_postgres::config::SslMode,
        verification: Verification,
    ) -> TlsPlan {
        TlsPlan {
            mode,
            driver_mode,
            verification,
            roots: tls::RootSource::NotNeeded,
            client_certificate: false,
        }
    }

    #[test]
    fn observed_tls_state_distinguishes_plaintext_encryption_and_sockets() {
        let used = AtomicBool::new(false);
        assert_eq!(TlsUse::observed(false, &used), TlsUse::NotApplicable);
        assert_eq!(TlsUse::observed(true, &used), TlsUse::Plain);
        used.store(true, Ordering::Release);
        assert_eq!(TlsUse::observed(true, &used), TlsUse::Encrypted);
        assert_eq!(TlsUse::observed(false, &used), TlsUse::NotApplicable);
    }

    #[test]
    fn the_tls_warning_fires_for_unverified_and_unencrypted_tcp_only() {
        let info = |via: Via,
                    mode: SslMode,
                    driver_mode: tokio_postgres::config::SslMode,
                    verification: Verification,
                    tls_used: TlsUse| {
            SessionInfo {
                target: "db:5432".to_owned(),
                via,
                endpoint: None,
                user: String::new(),
                tls: (via != Via::Socket).then_some(tls_plan(mode, driver_mode, verification)),
                tls_used,
                server_version: String::new(),
                server_version_num: 180_000,
                role: String::new(),
                database: String::new(),
                search_path: String::new(),
                pooled: false,
                attempts: Vec::new(),
            }
        };
        let socket = info(
            Via::Socket,
            SslMode::Disable,
            tokio_postgres::config::SslMode::Disable,
            Verification::None,
            TlsUse::NotApplicable,
        );
        assert!(socket.tls_warning().is_none());

        for mode in [SslMode::Disable, SslMode::Allow, SslMode::Prefer] {
            let plaintext = info(
                Via::Tcp,
                mode,
                driver_ssl_mode(mode),
                Verification::None,
                TlsUse::Plain,
            );
            assert!(
                plaintext
                    .tls_warning()
                    .unwrap()
                    .contains(&format!("not encrypted (sslmode={})", mode.as_str())),
                "{mode} plaintext must be reported"
            );
        }

        let required = info(
            Via::Tcp,
            SslMode::Require,
            tokio_postgres::config::SslMode::Require,
            Verification::None,
            TlsUse::Encrypted,
        );
        assert!(required.tls_warning().unwrap().contains("not verified"));

        let verified = info(
            Via::Tcp,
            SslMode::VerifyFull,
            tokio_postgres::config::SslMode::Require,
            Verification::Full,
            TlsUse::Encrypted,
        );
        assert!(verified.tls_warning().is_none());
    }
}
