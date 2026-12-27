pub mod allowlist;
pub mod auth;
pub mod jwks;
pub mod limit;
pub mod rest;

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::num::NonZeroU32;
use std::sync::Arc;
use std::time::Duration;

use axum::Router;
use axum::body::Body;
use axum::extract::{ConnectInfo, Request, State};
use axum::http::{HeaderValue, Method, StatusCode, header};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use rmcp::transport::streamable_http_server::session::local::LocalSessionManager;
use rmcp::transport::streamable_http_server::{StreamableHttpServerConfig, StreamableHttpService};
use secrecy::zeroize::Zeroizing;
use tokio_util::sync::CancellationToken;

use self::allowlist::WithoutAList;
use self::auth::{Authenticator, Rejection};
use self::limit::{Limiter, place_of};
use super::stdio::StopReason;
use super::{Server, resources};
use crate::config::{AuthMode, MCP_PATH, Settings};
use crate::engine::Readiness;
use crate::error::{Error, ExitClass, Result};
use crate::identity::Principal;
use crate::notices::{HTTP_ACCEPT, NoticeBoard};

pub const LIVE_PATH: &str = "/healthz/live";
pub const METRICS_PATH: &str = "/metrics";
pub const HISTORY_PATH: &str = "/metrics/history";
pub const PROMETHEUS_PATH: &str = "/metrics/prometheus";
pub const READY_PATH: &str = "/healthz/ready";
pub const PROBE_TIMEOUT: Duration = Duration::from_secs(5);

#[must_use]
pub fn with_causes(error: &dyn std::error::Error) -> String {
    let mut parts = vec![error.to_string()];
    let mut source = error.source();
    while let Some(cause) = source {
        let text = cause.to_string();
        if parts.last() != Some(&text) {
            parts.push(text);
        }
        source = cause.source();
    }
    parts.join(": ")
}

#[must_use]
pub fn probe_url(bind: SocketAddr, path: &str) -> String {
    let host = match bind.ip() {
        IpAddr::V4(ip) if ip.is_unspecified() => IpAddr::V4(Ipv4Addr::LOCALHOST),
        IpAddr::V6(ip) if ip.is_unspecified() => IpAddr::V6(Ipv6Addr::LOCALHOST),
        ip => ip,
    };
    format!("http://{}{path}", SocketAddr::new(host, bind.port()))
}

pub async fn probe(bind: SocketAddr, path: &str, timeout: Duration) -> Result<String> {
    crate::connect::tls::ensure_tls_provider();
    let url = probe_url(bind, path);
    let not_ready = |detail: String| Error::ServerNotReady {
        url: url.clone(),
        detail,
    };
    let client = reqwest::Client::builder()
        .no_proxy()
        .timeout(timeout)
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .map_err(|error| {
            not_ready(format!(
                "the probe client could not be built: {}",
                with_causes(&error)
            ))
        })?;
    let probe_response = client
        .get(&url)
        .send()
        .await
        .map_err(|error| not_ready(format!("no answer: {}", with_causes(&error))))?;
    let status = probe_response.status();
    let body = probe_response.text().await.map_err(|error| {
        not_ready(format!(
            "{status} with an unreadable body: {}",
            with_causes(&error)
        ))
    })?;
    let body = body.trim().to_owned();
    if status.is_success() {
        Ok(body)
    } else {
        Err(not_ready(format!("{status} {body}")))
    }
}
pub const METADATA_PATH: &str = "/.well-known/oauth-protected-resource";
pub const HEADER_MCP_METHOD: &str = "mcp-method";
pub const HEADER_MCP_NAME: &str = "mcp-name";
pub const HEADER_MCP_SESSION: &str = "mcp-session-id";
const HEADER_MCP_PROTOCOL_VERSION: &str = "mcp-protocol-version";
const HEADER_LAST_EVENT: &str = "last-event-id";
const READINESS_CALLS_PER_MINUTE: NonZeroU32 = NonZeroU32::MIN.saturating_add(599);
pub const FAILED_SIGN_INS_PER_MINUTE: NonZeroU32 = NonZeroU32::MIN.saturating_add(299);

pub struct Gatekeeper {
    pub server: Arc<Server>,
    pub authenticator: Authenticator,
    pub failed_sign_ins: Limiter,
    pub readiness_limiter: Limiter,
    pub anonymous: Principal,
    pub allow_older_client_sessions: bool,
    pub metadata_url: String,
    pub public_url: String,
    pub authorization_server: Option<String>,
    pub cancel: CancellationToken,
    pub trusted_proxies: Vec<IpAddr>,
    pub allowed_hosts: crate::config::Resolved<Vec<String>>,
    pub allowed_origins: crate::config::Resolved<Vec<String>>,
    pub max_connections: usize,
    pub header_timeout: Duration,
    pub body_timeout: Duration,
    pub sessions: Arc<LocalSessionManager>,
    session_owners: std::sync::Mutex<std::collections::HashMap<String, String>>,
    closed_sessions: std::sync::Mutex<std::collections::HashSet<String>>,
}

impl std::fmt::Debug for Gatekeeper {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Gatekeeper")
            .field("public_url", &self.public_url)
            .field(
                "allow_older_client_sessions",
                &self.allow_older_client_sessions,
            )
            .finish_non_exhaustive()
    }
}

impl Gatekeeper {
    fn challenge(&self, rejection: &Rejection, client: IpAddr, is_rest: bool) -> Response {
        let reason = rejection.error.unwrap_or(if rejection.status == 503 {
            "key_endpoint_unavailable"
        } else {
            "missing_token"
        });
        tracing::info!(%client, status = rejection.status, reason, detail = %rejection.description, "an HTTP request was refused");
        self.server.note_http_rejection(reason);
        let mut body = serde_json::Map::new();
        if let Some(error) = rejection.error {
            body.insert("error".to_owned(), serde_json::json!(error));
        }
        body.insert(
            "error_description".to_owned(),
            serde_json::json!(rejection.description),
        );
        let status = StatusCode::from_u16(rejection.status).unwrap_or(StatusCode::UNAUTHORIZED);
        let answer = |status: StatusCode, body: serde_json::Map<String, serde_json::Value>| {
            if is_rest {
                rest::rejected(status, rejection)
            } else {
                (status, axum::Json(serde_json::Value::Object(body))).into_response()
            }
        };
        if let Some(seconds) = rejection.retry_after_seconds {
            let mut http_response = answer(StatusCode::SERVICE_UNAVAILABLE, body);
            if let Ok(value) = HeaderValue::from_str(&seconds.to_string()) {
                http_response
                    .headers_mut()
                    .insert(header::RETRY_AFTER, value);
            }
            return http_response;
        }
        let mut parts = vec![format!("resource_metadata=\"{}\"", self.metadata_url)];
        body.insert(
            "resource_metadata".to_owned(),
            serde_json::json!(self.metadata_url),
        );
        if let Some(error) = rejection.error {
            parts.push(format!("error=\"{error}\""));
            parts.push(format!(
                "error_description=\"{}\"",
                header_text(&rejection.description)
            ));
        }
        let scope = rejection
            .scope
            .clone()
            .unwrap_or_else(|| crate::tool_specs::SCOPE_READ.to_owned());
        parts.push(format!("scope=\"{scope}\""));
        let mut http_response = answer(status, body);
        let header_value = HeaderValue::from_str(&format!("Bearer {}", parts.join(", ")))
            .unwrap_or_else(|_| HeaderValue::from_static("Bearer"));
        http_response
            .headers_mut()
            .insert(header::WWW_AUTHENTICATE, header_value);
        http_response
    }

    fn session_owner(&self, session: &str) -> Option<String> {
        self.session_owners
            .lock()
            .ok()
            .and_then(|owners| owners.get(session).cloned())
    }

    async fn bind_session(&self, session: &str, owner: &str) {
        let live = self.live_sessions().await;
        if let Ok(mut owners) = self.session_owners.lock() {
            owners.retain(|id, _| live.contains(id));
            owners.insert(session.to_owned(), owner.to_owned());
        }
    }

    async fn release_locks_of_ended_sessions(&self) {
        let live_sessions = self.live_sessions().await;
        let closed_sessions = self
            .closed_sessions
            .lock()
            .map(|mut closed| std::mem::take(&mut *closed))
            .unwrap_or_default();
        self.server
            .release_locks_of_ended_sessions(&|owner| match &owner.session {
                Some(session) => closed_sessions.contains(session),
                None => !self.authenticator.still_knows(&owner.principal),
            })
            .await;
        self.server
            .lose_locks_of_idle_sessions(&|owner| {
                owner
                    .session
                    .as_ref()
                    .is_some_and(|session| !live_sessions.contains(session))
            })
            .await;
    }

    async fn live_sessions(&self) -> std::collections::HashSet<String> {
        self.sessions
            .sessions
            .read()
            .await
            .keys()
            .map(ToString::to_string)
            .collect()
    }

    fn unbind_session(&self, session: &str) {
        if let Ok(mut owners) = self.session_owners.lock() {
            owners.remove(session);
        }
        if let Ok(mut closed) = self.closed_sessions.lock() {
            closed.insert(session.to_owned());
        }
    }

    fn refused_source(
        &self,
        request: &Request<Body>,
        client: IpAddr,
        is_rest: bool,
    ) -> Option<Response> {
        let requires_token = self.authenticator.requires_token();
        let without_a_list = if is_rest && requires_token {
            WithoutAList::Anyone
        } else {
            WithoutAList::LocalOnly
        };
        let reason = allowlist::refusal(
            request.uri(),
            request.headers(),
            &self.allowed_hosts,
            &self.allowed_origins,
            without_a_list,
        )?;
        let has_host_list = self.allowed_hosts.origin != crate::config::Origin::Preset;
        let way_in = allowlist::way_in(reason, has_host_list, requires_token);
        tracing::warn!(%client, reason, "a request named a host or an origin that this server does not accept. {way_in}");
        self.server.note_http_rejection(reason);
        Some(if is_rest {
            rest::source_refused(reason, way_in)
        } else {
            let sentence = rest::refused_header(reason);
            (StatusCode::FORBIDDEN, format!("{sentence}. {way_in}")).into_response()
        })
    }

    fn metadata(&self) -> serde_json::Value {
        let mut document = serde_json::Map::new();
        document.insert("resource".to_owned(), serde_json::json!(self.public_url));
        document.insert("resource_name".to_owned(), serde_json::json!("OwnPG"));
        document.insert(
            "bearer_methods_supported".to_owned(),
            serde_json::json!(["header"]),
        );
        document.insert(
            "scopes_supported".to_owned(),
            serde_json::json!(auth::ALL_SCOPES),
        );
        if let Some(issuer) = &self.authorization_server {
            document.insert(
                "authorization_servers".to_owned(),
                serde_json::json!([issuer]),
            );
        }
        serde_json::Value::Object(document)
    }

    pub fn build(
        server: Arc<Server>,
        settings: &Settings,
        environment_token_text: Option<&str>,
        anonymous: Principal,
    ) -> Result<Self> {
        let http = &settings.http;
        if !http.is_loopback() && http.auth.mode() == AuthMode::None {
            return Err(Error::ConfigInvalid {
                setting: "bind".to_owned(),
                value: http.bind.value.to_string(),
                detail:
                    "a bind address outside the loopback interface needs --auth bearer or --auth oauth"
                        .to_owned(),
            });
        }
        let authenticator =
            Authenticator::build(settings, environment_token_text, server.notices())?;
        let authorization_server = match &http.auth {
            crate::config::AuthSettings::Oauth(oauth) => Some(oauth.issuer.value.clone()),
            _ => None,
        };
        Ok(Self {
            server,
            authenticator,
            failed_sign_ins: Limiter::new(FAILED_SIGN_INS_PER_MINUTE),
            readiness_limiter: Limiter::new(READINESS_CALLS_PER_MINUTE),
            anonymous,
            allow_older_client_sessions: http.allow_older_client_sessions.value,
            metadata_url: http.metadata_url(),
            public_url: http.public_url.value.clone(),
            authorization_server,
            cancel: CancellationToken::new(),
            trusted_proxies: http.trusted_proxies.value.clone(),
            allowed_hosts: http.allowed_hosts.clone(),
            allowed_origins: http.allowed_origins.clone(),
            max_connections: usize::try_from(http.max_connections.value).unwrap_or(usize::MAX),
            header_timeout: crate::config::http::DEFAULT_HEADER_TIMEOUT,
            body_timeout: crate::config::http::DEFAULT_BODY_TIMEOUT,
            sessions: Arc::new(LocalSessionManager::default()),
            session_owners: std::sync::Mutex::new(std::collections::HashMap::new()),
            closed_sessions: std::sync::Mutex::new(std::collections::HashSet::new()),
        })
    }
}

pub const RATE_LIMITED_CODE: i32 = -32000;

fn missing_scope(
    server: &Server,
    request: &Request<Body>,
    principal: &Principal,
    is_rest: bool,
) -> Option<&'static str> {
    let header = |name: &str| {
        request
            .headers()
            .get(name)
            .and_then(|header| header.to_str().ok())
            .unwrap_or_default()
    };
    let of_tool = |name: &str| {
        server
            .route(name)
            .and_then(|route| route.spec.needed_scope())
    };
    let needed = if is_rest {
        rest::tool_name(request.uri().path())
            .filter(|_| *request.method() == Method::POST)
            .and_then(of_tool)
    } else {
        match header(HEADER_MCP_METHOD) {
            "tools/call" => of_tool(header(HEADER_MCP_NAME)),
            "resources/read" if resources::holds_no_data(header(HEADER_MCP_NAME)) => None,
            "resources/list"
            | "resources/read"
            | "resources/subscribe"
            | "resources/unsubscribe"
            | "subscriptions/listen"
            | "completion/complete" => Some(crate::tool_specs::SCOPE_READ),
            _ => None,
        }
    };
    needed.filter(|scope| !principal.allows(scope))
}

pub fn announce_proxy(purpose: &str) {
    for name in [
        "HTTPS_PROXY",
        "https_proxy",
        "HTTP_PROXY",
        "http_proxy",
        "ALL_PROXY",
        "all_proxy",
    ] {
        if let Ok(value) = std::env::var(name)
            && !value.trim().is_empty()
        {
            let host = value
                .rsplit_once('@')
                .map_or(value.as_str(), |(_, host)| host)
                .to_owned();
            tracing::info!(variable = name, proxy = %host, "{purpose} requests go through a proxy");
            return;
        }
    }
}

fn retry_after_seconds(wait: Duration) -> u64 {
    let whole = wait.as_secs();
    if wait.subsec_nanos() > 0 {
        whole.saturating_add(1)
    } else {
        whole.max(1)
    }
}

impl Gatekeeper {
    fn rate_limited(&self, wait: Duration, client: IpAddr, is_rest: bool) -> Response {
        tracing::info!(%client, wait_seconds = retry_after_seconds(wait), "a request was rate limited");
        self.server.note_http_rejection("rate_limited");
        too_many_requests(wait, is_rest)
    }
}

fn too_many_requests(wait: Duration, is_rest: bool) -> Response {
    let seconds = retry_after_seconds(wait);
    let mut http_response = if is_rest {
        rest::rate_limited(seconds)
    } else {
        (
            StatusCode::TOO_MANY_REQUESTS,
            axum::Json(serde_json::json!({
                "jsonrpc": "2.0",
                "id": 0,
                "error": {
                    "code": RATE_LIMITED_CODE,
                    "message": format!("rate_limited: too many attempts from this address; retry after {seconds} seconds"),
                    "data": {"retry_after_seconds": seconds},
                },
            })),
        )
            .into_response()
    };
    if let Ok(value) = HeaderValue::from_str(&seconds.to_string()) {
        http_response
            .headers_mut()
            .insert(header::RETRY_AFTER, value);
    }
    http_response
}

fn header_text(text: &str) -> String {
    text.chars()
        .map(|character| {
            if character.is_ascii_graphic() && character != '"' && character != '\\' {
                character
            } else {
                ' '
            }
        })
        .collect()
}

fn principal_key(principal: &Principal) -> String {
    format!("{:?}:{}", principal.kind, principal.name)
}

fn method_not_allowed(allow_older_client_sessions: bool) -> Response {
    let (allowed, text) = if allow_older_client_sessions {
        (
            "GET, POST, DELETE",
            "only GET, POST, and DELETE are accepted on the MCP endpoint",
        )
    } else {
        ("POST", "only POST is accepted on the MCP endpoint")
    };
    let mut http_response = (StatusCode::METHOD_NOT_ALLOWED, text).into_response();
    http_response
        .headers_mut()
        .insert(header::ALLOW, HeaderValue::from_static(allowed));
    http_response
}

fn session_not_found() -> Response {
    (
        StatusCode::NOT_FOUND,
        "the session is not known to this caller; start a new session",
    )
        .into_response()
}

#[must_use]
pub fn client_address(
    peer: SocketAddr,
    headers: &axum::http::HeaderMap,
    trusted_proxies: &[IpAddr],
) -> IpAddr {
    let is_trusted = |address: &IpAddr| {
        trusted_proxies
            .iter()
            .any(|proxy| proxy.to_canonical() == *address)
    };
    let peer = peer.ip().to_canonical();
    if !is_trusted(&peer) {
        return peer;
    }
    headers
        .get_all("x-forwarded-for")
        .iter()
        .filter_map(|header| header.to_str().ok())
        .flat_map(|header| header.split(','))
        .map(str::trim)
        .filter_map(|part| {
            part.trim_matches(['[', ']'])
                .parse::<IpAddr>()
                .ok()
                .or_else(|| part.parse::<SocketAddr>().ok().map(|address| address.ip()))
        })
        .map(|address| address.to_canonical())
        .rev()
        .find(|address| !is_trusted(address))
        .unwrap_or(peer)
}

pub async fn guard(
    State(gatekeeper): State<Arc<Gatekeeper>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    mut request: Request<Body>,
    next: Next,
) -> Response {
    let is_rest = request.uri().path().starts_with(rest::REST_PREFIX)
        || matches!(
            request.uri().path(),
            METRICS_PATH | PROMETHEUS_PATH | HISTORY_PATH
        );
    let allowed = is_rest
        || if gatekeeper.allow_older_client_sessions {
            matches!(
                *request.method(),
                Method::POST | Method::GET | Method::DELETE
            )
        } else {
            *request.method() == Method::POST
        };
    if !allowed {
        tracing::debug!(method = %request.method(), "a request used a method the MCP endpoint does not accept");
        gatekeeper.server.note_http_rejection("method_not_allowed");
        return method_not_allowed(gatekeeper.allow_older_client_sessions);
    }
    let client = client_address(peer, request.headers(), &gatekeeper.trusted_proxies);
    if let Some(refused) = gatekeeper.refused_source(&request, client, is_rest) {
        return refused;
    }
    if !is_rest {
        let uri = request.uri().clone();
        allowlist::admit_local(
            &uri,
            request.headers_mut(),
            &gatekeeper.allowed_hosts,
            &gatekeeper.allowed_origins,
        );
    }
    let authorization = request
        .headers()
        .get(header::AUTHORIZATION)
        .and_then(|header| header.to_str().ok())
        .map(|header| Zeroizing::new(header.to_owned()));
    let principal = match gatekeeper
        .authenticator
        .authenticate(
            authorization.as_ref().map(|header| header.as_str()),
            &gatekeeper.anonymous,
        )
        .await
    {
        Ok(found) => found,
        Err(rejection) => {
            if let Err(wait) = gatekeeper.failed_sign_ins.check(&place_of(client)) {
                return gatekeeper.rate_limited(wait, client, is_rest);
            }
            return gatekeeper.challenge(&rejection, client, is_rest);
        }
    };
    if let Some(scope) = missing_scope(&gatekeeper.server, &request, &principal, is_rest) {
        return gatekeeper.challenge(&Rejection::insufficient(scope), client, is_rest);
    }
    let owner = principal_key(&principal);
    let session = request
        .headers()
        .get(HEADER_MCP_SESSION)
        .and_then(|header| header.to_str().ok())
        .map(str::to_owned);
    if gatekeeper.allow_older_client_sessions
        && !is_rest
        && let Some(id) = &session
        && gatekeeper.session_owner(id).as_deref() != Some(owner.as_str())
    {
        tracing::info!(%client, principal = %principal.name, "a request named a session that belongs to another caller or does not exist");
        gatekeeper.server.note_http_rejection("session_not_found");
        return session_not_found();
    }
    let is_closing = *request.method() == Method::DELETE;
    let mut principal = principal;
    if gatekeeper.allow_older_client_sessions && !is_rest {
        principal.session.clone_from(&session);
    }
    request.extensions_mut().insert(principal);
    let mut http_response = next.run(request).await;
    if gatekeeper.allow_older_client_sessions && !is_rest {
        match &session {
            None => {
                if let Some(created) = http_response
                    .headers()
                    .get(HEADER_MCP_SESSION)
                    .and_then(|header| header.to_str().ok())
                {
                    gatekeeper.bind_session(created, &owner).await;
                }
            }
            Some(id) if is_closing && http_response.status().is_success() => {
                gatekeeper.unbind_session(id);
                gatekeeper
                    .server
                    .release_locks_of_ended_sessions(&|owner| {
                        owner.session.as_deref() == Some(id.as_str())
                    })
                    .await;
            }
            Some(_) => {}
        }
    }
    http_response.headers_mut().insert(
        header::HeaderName::from_static("x-accel-buffering"),
        HeaderValue::from_static("no"),
    );
    http_response
}

async fn live() -> Response {
    (StatusCode::OK, "live").into_response()
}

async fn metrics_snapshot(
    State(gatekeeper): State<Arc<Gatekeeper>>,
) -> axum::Json<serde_json::Value> {
    axum::Json(gatekeeper.server.counters().snapshot())
}

async fn metrics_history(
    State(gatekeeper): State<Arc<Gatekeeper>>,
) -> axum::Json<serde_json::Value> {
    axum::Json(gatekeeper.server.counters().history())
}

async fn metrics_prometheus(State(gatekeeper): State<Arc<Gatekeeper>>) -> Response {
    (
        [(
            header::CONTENT_TYPE,
            HeaderValue::from_static("text/plain; version=0.0.4; charset=utf-8"),
        )],
        gatekeeper.server.counters().prometheus(),
    )
        .into_response()
}

async fn ready(
    State(gatekeeper): State<Arc<Gatekeeper>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: axum::http::HeaderMap,
) -> Response {
    let client = client_address(peer, &headers, &gatekeeper.trusted_proxies);
    if let Err(wait) = gatekeeper.readiness_limiter.check(&place_of(client)) {
        return gatekeeper.rate_limited(wait, client, true);
    }
    let readiness_text = match gatekeeper.server.engine().readiness().await {
        Readiness::Ready => "ready",
        Readiness::Busy => "ready: every pooled connection is busy, and new calls wait their turn",
        Readiness::Absent => {
            "ready: the database does not exist yet, and pg_database with operation create makes it"
        }
        Readiness::Unreachable => {
            return (
                StatusCode::SERVICE_UNAVAILABLE,
                "not ready: PostgreSQL is not reachable",
            )
                .into_response();
        }
    };
    if gatekeeper.server.audit().on_failure() == crate::config::AuditFailure::RefuseAll
        && let Err(error) = gatekeeper.server.audit_admits(true).await
    {
        tracing::warn!(%error, "the audit log is not ready");
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            "not ready: the audit log cannot be written",
        )
            .into_response();
    }
    if let Err(detail) = gatekeeper.authenticator.ready().await {
        tracing::warn!(%detail, "the key endpoint is not ready");
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            "not ready: the key endpoint is not reachable",
        )
            .into_response();
    }
    let notices = Arc::clone(gatekeeper.server.notices());
    let open_codes = crate::tools::off_the_runtime(move || notices.open_codes())
        .await
        .unwrap_or_default();
    let text = readiness_line(
        readiness_text,
        &open_codes,
        gatekeeper.authenticator.requires_token(),
    );
    (StatusCode::OK, text).into_response()
}

fn readiness_line(state: &str, open_codes: &[String], requires_token: bool) -> String {
    if open_codes.is_empty() {
        state.to_owned()
    } else if requires_token {
        format!("{state}; there are open problems, and pg_doctor lists them")
    } else {
        format!(
            "{state}; open problems: {}; pg_doctor says more",
            open_codes.join(", ")
        )
    }
}

async fn metadata(State(gatekeeper): State<Arc<Gatekeeper>>) -> Response {
    let mut http_response = axum::Json(gatekeeper.metadata()).into_response();
    http_response.headers_mut().insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static("public, max-age=300"),
    );
    http_response
}

pub fn router(gatekeeper: Arc<Gatekeeper>, settings: &Settings) -> Router {
    let server = Arc::clone(&gatekeeper.server);
    let http = &settings.http;
    let config = StreamableHttpServerConfig::default()
        .with_legacy_session_mode(http.allow_older_client_sessions.value)
        .with_json_response(true)
        .with_cancellation_token(gatekeeper.cancel.clone())
        .with_allowed_hosts(http.allowed_hosts.value.clone())
        .with_allowed_origins(http.allowed_origins.value.clone())
        .with_max_request_body_bytes(http.body_cap.value);
    let mcp = StreamableHttpService::new(
        move || Ok(Arc::clone(&server)),
        Arc::clone(&gatekeeper.sessions),
        config,
    );
    let (body_cap, body_timeout) = (http.body_cap.value, gatekeeper.body_timeout);
    let mut app = Router::new()
        .route_service(MCP_PATH, mcp)
        .route(rest::TOOLS_PATH, get(rest::list_tools))
        .route(rest::TOOL_PATH, get(rest::get_tool).post(rest::call_tool))
        .route(rest::OPENAPI_PATH, get(rest::openapi))
        .route(rest::CAPABILITIES_PATH, get(rest::capabilities))
        .route(rest::SKILL_PATH, get(rest::skill))
        .route(rest::PROMPT_PATH, get(rest::prompt))
        .route(METRICS_PATH, get(metrics_snapshot))
        .route(HISTORY_PATH, get(metrics_history))
        .route(PROMETHEUS_PATH, get(metrics_prometheus))
        .route_layer(middleware::from_fn_with_state(
            Arc::clone(&gatekeeper),
            guard,
        ));
    app = app.layer(cors_layer(
        &http.allowed_origins,
        http.allow_older_client_sessions.value,
    ));
    let app = app
        .route(LIVE_PATH, get(live))
        .route(READY_PATH, get(ready))
        .route(METADATA_PATH, get(metadata))
        .route(&format!("{METADATA_PATH}{MCP_PATH}"), get(metadata));
    with_body_limits(app, body_cap, body_timeout).with_state(gatekeeper)
}

const SLOWEST_BODY_BYTES_PER_SECOND: usize = 64 * 1024;

fn body_deadline(cap_bytes: usize, longest_pause: Duration) -> Duration {
    let seconds = cap_bytes.div_euclid(SLOWEST_BODY_BYTES_PER_SECOND);
    longest_pause.saturating_add(Duration::from_secs(
        u64::try_from(seconds).unwrap_or(u64::MAX),
    ))
}

fn with_body_limits<S: Clone + Send + Sync + 'static>(
    app: Router<S>,
    cap_bytes: usize,
    longest_pause: Duration,
) -> Router<S> {
    app.layer(axum::extract::DefaultBodyLimit::max(cap_bytes))
        .layer(tower_http::timeout::RequestBodyTimeoutLayer::new(
            longest_pause,
        ))
        .layer(tower_http::timeout::RequestBodyDeadlineLayer::new(
            body_deadline(cap_bytes, longest_pause),
        ))
}

fn cors_layer(
    origins: &crate::config::Resolved<Vec<String>>,
    allows_sessions: bool,
) -> tower_http::cors::CorsLayer {
    let listed_origins: Vec<HeaderValue> = origins
        .value
        .iter()
        .filter_map(|origin| origin.parse().ok())
        .collect();
    let does_admit_local = origins.origin == crate::config::Origin::Preset;
    let is_allowed = move |origin: &HeaderValue, _: &axum::http::request::Parts| {
        listed_origins.contains(origin) || (does_admit_local && allowlist::is_local_origin(origin))
    };
    let mut methods = vec![Method::GET, Method::POST];
    if allows_sessions {
        methods.push(Method::DELETE);
    }
    let session = header::HeaderName::from_static(HEADER_MCP_SESSION);
    tower_http::cors::CorsLayer::new()
        .allow_methods(methods)
        .allow_headers([
            header::ACCEPT,
            header::AUTHORIZATION,
            header::CONTENT_TYPE,
            header::HeaderName::from_static(HEADER_MCP_PROTOCOL_VERSION),
            header::HeaderName::from_static(HEADER_MCP_METHOD),
            header::HeaderName::from_static(HEADER_MCP_NAME),
            header::HeaderName::from_static(HEADER_LAST_EVENT),
            session.clone(),
        ])
        .expose_headers([session, header::WWW_AUTHENTICATE, header::RETRY_AFTER])
        .allow_origin(tower_http::cors::AllowOrigin::predicate(is_allowed))
        .max_age(Duration::from_secs(600))
}

#[derive(Debug)]
pub struct Listening {
    pub local_addr: SocketAddr,
    listener: tokio::net::TcpListener,
}

impl Listening {
    pub async fn bind(address: SocketAddr) -> Result<Self> {
        let listener = tokio::net::TcpListener::bind(address)
            .await
            .map_err(|error| Error::ConfigInvalid {
                setting: "bind".to_owned(),
                value: address.to_string(),
                detail: why_not_bound(&error),
            })?;
        let local_addr = listener
            .local_addr()
            .map_err(|error| Error::ProtocolFailed {
                detail: format!("the bound address could not be read: {error}"),
            })?;
        Ok(Self {
            local_addr,
            listener,
        })
    }
}

fn why_not_bound(error: &std::io::Error) -> String {
    use std::io::ErrorKind;
    match error.kind() {
        ErrorKind::AddrInUse => {
            "another program listens there already, perhaps a second OwnPG; stop that program, or choose another address".to_owned()
        }
        ErrorKind::AddrNotAvailable => {
            "this machine has no such address; choose one of its own, such as 127.0.0.1".to_owned()
        }
        ErrorKind::PermissionDenied => {
            "this user may not listen there; choose a port from 1024 up".to_owned()
        }
        _ => format!("this machine cannot listen there: {error}"),
    }
}

type ConnectionBuilder = hyper_util::server::conn::auto::Builder<hyper_util::rt::TokioExecutor>;

fn http1_connections(header_timeout: Duration) -> ConnectionBuilder {
    let mut builder = ConnectionBuilder::new(hyper_util::rt::TokioExecutor::new()).http1_only();
    builder
        .http1()
        .timer(hyper_util::rt::TokioTimer::new())
        .header_read_timeout(header_timeout)
        .keep_alive(true);
    builder
}

const FULL_AFTER: Duration = Duration::from_secs(2);

async fn free_place(
    places: &Arc<tokio::sync::Semaphore>,
    max_connections: usize,
    notices: &NoticeBoard,
) -> Option<tokio::sync::OwnedSemaphorePermit> {
    let mut waiting = std::pin::pin!(Arc::clone(places).acquire_owned());
    if let Ok(place) = tokio::time::timeout(FULL_AFTER, &mut waiting).await {
        return place.ok();
    }
    notices.failing(
        HTTP_ACCEPT
            .report(&format!(
                "all {max_connections} connections that this server keeps at once are in use"
            ))
            .with_effect("a new client and `ownpg health` wait until another connection ends")
            .with_remedy("raise OWNPG_MAX_CONNECTIONS, or end clients that keep a connection open"),
    );
    let place = waiting.await.ok();
    notices.recovered(&HTTP_ACCEPT, "a new connection finds a free place again");
    place
}

pub async fn serve(
    listening: Listening,
    router: Router,
    gatekeeper: Arc<Gatekeeper>,
    shutdown: impl std::future::Future<Output = StopReason> + Send + 'static,
    deadline: Duration,
) -> Result<ExitClass> {
    let stop = CancellationToken::new();
    let graceful = hyper_util::server::graceful::GracefulShutdown::new();
    let permits = Arc::new(tokio::sync::Semaphore::new(gatekeeper.max_connections));
    let builder = Arc::new(http1_connections(gatekeeper.header_timeout));
    let notices = Arc::clone(gatekeeper.server.notices());
    let limiter_sweeper = {
        let gatekeeper = Arc::clone(&gatekeeper);
        let stop = stop.clone();
        tokio::spawn(super::sweeper::supervise("session watch", move || {
            let (gatekeeper, stop) = (Arc::clone(&gatekeeper), stop.clone());
            async move {
                let mut tick = tokio::time::interval(Duration::from_secs(60));
                loop {
                    tokio::select! {
                        _ = tick.tick() => {
                            gatekeeper.failed_sign_ins.forget_idle();
                            gatekeeper.readiness_limiter.forget_idle();
                            gatekeeper.release_locks_of_ended_sessions().await;
                        },
                        () = stop.cancelled() => break,
                    }
                }
            }
        }))
    };
    tracing::info!(address = %listening.local_addr, "listening for Streamable HTTP");
    let mut shutdown = std::pin::pin!(shutdown);
    let listener = listening.listener;
    let mut has_failed_to_accept = false;
    let reason = loop {
        let permit = tokio::select! {
            permit = free_place(&permits, gatekeeper.max_connections, &notices) => match permit {
                Some(permit) => permit,
                None => break StopReason::Terminate,
            },
            reason = &mut shutdown => break reason,
        };
        let accepted = tokio::select! {
            accepted = listener.accept() => accepted,
            reason = &mut shutdown => break reason,
        };
        let (socket, peer) = match accepted {
            Ok(accepted) => {
                if std::mem::take(&mut has_failed_to_accept) {
                    notices.recovered(&HTTP_ACCEPT, "new connections are accepted again");
                }
                accepted
            }
            Err(error) => {
                has_failed_to_accept = true;
                notices.failing(
                    HTTP_ACCEPT
                        .report("a new connection could not be accepted")
                        .because(&error.to_string()),
                );
                tokio::time::sleep(Duration::from_millis(50)).await;
                continue;
            }
        };
        let app = router.clone();
        let service = tower::util::ServiceExt::map_request(
            app,
            move |mut request: axum::http::Request<hyper::body::Incoming>| {
                request.extensions_mut().insert(ConnectInfo(peer));
                request.map(Body::new)
            },
        );
        let hyper_service = hyper_util::service::TowerToHyperService::new(service);
        let io = hyper_util::rt::TokioIo::new(socket);
        let connection = builder.serve_connection(io, hyper_service);
        let watched = graceful.watch(connection.into_owned());
        tokio::spawn(async move {
            let _permit = permit;
            if let Err(error) = watched.await {
                tracing::debug!(%error, "a connection ended with an error");
            }
        });
    };
    tracing::info!(
        "stopping; waiting up to {} seconds for the calls and tasks that still run (a second signal stops the wait and ends within 2 seconds, a third exits at once)",
        deadline.as_secs()
    );
    stop.cancel();
    limiter_sweeper.abort();
    drop(listener);
    notices.recovered(&HTTP_ACCEPT, "the server stopped, so no connection waits");
    let running = {
        let server = Arc::clone(&gatekeeper.server);
        async move {
            graceful.shutdown().await;
            server.wait_until_idle().await;
        }
    };
    let has_second_signal =
        wait_for_running_calls(running, deadline, super::stdio::shutdown_signal()).await;
    gatekeeper.cancel.cancel();
    let teardown = if has_second_signal {
        Duration::from_secs(2)
    } else {
        Duration::from_secs(10)
    };
    super::stdio::tear_down(
        gatekeeper.server.shutdown(),
        teardown,
        super::stdio::shutdown_signal(),
    )
    .await;
    Ok(super::stdio::exit_for(reason))
}

async fn wait_for_running_calls(
    running: impl Future<Output = ()>,
    deadline: Duration,
    second_signal: impl Future<Output = StopReason>,
) -> bool {
    let mut has_second_signal = false;
    let drained = tokio::select! {
        drained = tokio::time::timeout(deadline, running) => drained.is_ok(),
        _ = second_signal => {
            has_second_signal = true;
            false
        }
    };
    if has_second_signal {
        tracing::warn!("a second signal arrived; releasing handles and flushing the audit log now");
    } else if !drained {
        tracing::warn!(
            "the running calls did not finish within {} ms; closing them",
            deadline.as_millis()
        );
    }
    has_second_signal
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_wildcard_bind_is_probed_on_loopback_of_the_same_family() {
        let parse = |text: &str| text.parse::<SocketAddr>().unwrap();
        assert_eq!(
            probe_url(parse("0.0.0.0:8765"), READY_PATH),
            "http://127.0.0.1:8765/healthz/ready"
        );
        assert_eq!(
            probe_url(parse("[::]:8765"), LIVE_PATH),
            "http://[::1]:8765/healthz/live"
        );
        assert_eq!(
            probe_url(parse("10.0.0.5:9000"), READY_PATH),
            "http://10.0.0.5:9000/healthz/ready"
        );
    }

    async fn health_stub(status: StatusCode, body: &'static str) -> SocketAddr {
        let app = Router::new().route(READY_PATH, get(move || async move { (status, body) }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        address
    }

    #[tokio::test]
    async fn the_probe_passes_on_200_and_names_the_reason_on_503() {
        let ready = health_stub(StatusCode::OK, "ready").await;
        assert_eq!(
            probe(ready, READY_PATH, PROBE_TIMEOUT).await.unwrap(),
            "ready"
        );
        let waiting = health_stub(
            StatusCode::SERVICE_UNAVAILABLE,
            "not ready: PostgreSQL is not reachable",
        )
        .await;
        let error = probe(waiting, READY_PATH, PROBE_TIMEOUT).await.unwrap_err();
        assert_eq!(error.id(), crate::error::ErrorId::ServerNotReady);
        assert_eq!(error.exit_class(), ExitClass::Runtime);
        assert!(
            error.to_string().contains("PostgreSQL is not reachable"),
            "{error}"
        );
    }

    #[tokio::test]
    async fn the_probe_fails_when_nothing_listens() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        drop(listener);
        let error = probe(address, READY_PATH, PROBE_TIMEOUT).await.unwrap_err();
        assert_eq!(error.id(), crate::error::ErrorId::ServerNotReady);
        assert!(error.to_string().contains("no answer"), "{error}");
        assert!(
            error.to_string().contains("refused"),
            "a refused connection is told apart from a timeout: {error}"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_client_that_speaks_http_2_is_closed_at_once() {
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
        let (mut client, socket) = tokio::io::duplex(1024);
        let app = tower::util::ServiceExt::map_request(
            Router::new().route(LIVE_PATH, get(live)),
            |request: axum::http::Request<hyper::body::Incoming>| request.map(Body::new),
        );
        let served = tokio::spawn(async move {
            http1_connections(Duration::from_secs(15))
                .serve_connection(
                    hyper_util::rt::TokioIo::new(socket),
                    hyper_util::service::TowerToHyperService::new(app),
                )
                .into_owned()
                .await
        });
        client
            .write_all(b"PRI * HTTP/2.0\r\n\r\nSM\r\n\r\n\0\0\0\x04\0\0\0\0\0")
            .await
            .unwrap();
        let mut answer = Vec::new();
        tokio::time::timeout(Duration::from_secs(1), client.read_to_end(&mut answer))
            .await
            .expect("the connection is closed and holds no place")
            .unwrap();
        assert!(served.await.unwrap().is_err());
    }

    #[tokio::test]
    async fn a_taken_address_is_told_as_the_setting_of_the_operator() {
        let first = Listening::bind("127.0.0.1:0".parse().unwrap())
            .await
            .unwrap();
        let error = Listening::bind(first.local_addr).await.unwrap_err();
        assert_eq!(error.id(), crate::error::ErrorId::ConfigInvalid);
        assert_eq!(error.exit_class(), ExitClass::Usage);
        assert!(
            error.to_string().contains("another program listens there"),
            "{error}"
        );
        let remedy = error.remedy();
        assert!(
            remedy.contains("--bind") && remedy.contains("OWNPG_BIND"),
            "{remedy}"
        );
    }

    #[test]
    fn each_reason_an_address_cannot_be_used_has_its_own_words() {
        use std::io::{Error as IoError, ErrorKind};
        let told = |kind: ErrorKind| why_not_bound(&IoError::from(kind));
        assert!(told(ErrorKind::AddrInUse).contains("another program"));
        assert!(told(ErrorKind::AddrNotAvailable).contains("no such address"));
        assert!(told(ErrorKind::PermissionDenied).contains("1024"));
        assert!(told(ErrorKind::OutOfMemory).contains("cannot listen there: "));
    }

    #[tokio::test(start_paused = true)]
    async fn a_full_listener_is_a_problem_until_a_place_is_free() {
        let notices = NoticeBoard::in_memory();
        let places = Arc::new(tokio::sync::Semaphore::new(1));
        let taken = free_place(&places, 1, &notices).await.unwrap();
        assert!(!notices.is_failing(&HTTP_ACCEPT));
        let mut waiting = std::pin::pin!(free_place(&places, 1, &notices));
        let still = tokio::time::timeout(FULL_AFTER * 2, &mut waiting).await;
        assert!(still.is_err());
        let told = notices.problems_for("ana").remove(0);
        assert!(told.remedy.contains("OWNPG_MAX_CONNECTIONS"), "{told:?}");
        assert!(told.is_open, "{told:?}");
        drop(taken);
        assert!(waiting.await.is_some());
        assert!(!notices.is_failing(&HTTP_ACCEPT));
    }

    #[tokio::test(start_paused = true)]
    async fn the_stop_waits_for_running_work_until_the_deadline_or_a_second_signal() {
        let deadline = Duration::from_secs(300);
        let never = std::future::pending::<StopReason>;
        let started = tokio::time::Instant::now();
        let work = tokio::time::sleep(Duration::from_secs(20));
        assert!(!wait_for_running_calls(work, deadline, never()).await);
        assert_eq!(started.elapsed().as_secs(), 20, "the work ended first");
        assert!(!wait_for_running_calls(std::future::pending(), deadline, never()).await);
        assert_eq!(started.elapsed().as_secs(), 320);
        let second = async { StopReason::Interrupt };
        assert!(wait_for_running_calls(std::future::pending(), deadline, second).await);
    }

    #[tokio::test(start_paused = true)]
    async fn a_body_that_trickles_ends_at_the_deadline_of_the_whole_body() {
        use tower::util::ServiceExt as _;
        let idle = Duration::from_secs(30);
        assert_eq!(body_deadline(1024 * 1024, idle), Duration::from_secs(46));
        assert!(body_deadline(1024 * 1024 * 1024, idle) > Duration::from_secs(10_000));
        let app = || {
            let routes = Router::new().route(
                "/",
                axum::routing::post(
                    |body: axum::body::Bytes| async move { body.len().to_string() },
                ),
            );
            with_body_limits(routes, 1024 * 1024, idle)
        };
        let slow_body = |chunks: u32, pause: Duration| {
            let sent = futures_util::stream::unfold(0, move |sent| async move {
                if sent == chunks {
                    return None;
                }
                tokio::time::sleep(pause).await;
                Some((Ok::<_, std::io::Error>("x"), sent + 1))
            });
            axum::http::Request::post("/")
                .body(Body::from_stream(sent))
                .unwrap()
        };
        let quick = slow_body(3, Duration::from_secs(1));
        assert_eq!(app().oneshot(quick).await.unwrap().status(), 200);
        let started = tokio::time::Instant::now();
        let trickled = slow_body(1_000, Duration::from_secs(29));
        assert!(!app().oneshot(trickled).await.unwrap().status().is_success());
        assert!(started.elapsed() < Duration::from_secs(60));
    }

    #[tokio::test]
    async fn an_admitted_page_may_send_the_headers_that_mcp_needs() {
        use tower::util::ServiceExt as _;
        let origins = crate::config::Resolved::preset(Vec::new());
        let ask = |allows_sessions: bool, origin: &'static str| {
            let app = Router::new()
                .route(MCP_PATH, axum::routing::post(|| async { "ok" }))
                .layer(cors_layer(&origins, allows_sessions));
            let preflight = axum::http::Request::options(MCP_PATH)
                .header("Origin", origin)
                .header("Access-Control-Request-Method", "POST")
                .header(
                    "Access-Control-Request-Headers",
                    "mcp-protocol-version,mcp-method,mcp-name",
                )
                .body(Body::empty())
                .unwrap();
            async move { app.oneshot(preflight).await.unwrap() }
        };
        let text = |answer: &Response, name: &str| {
            answer
                .headers()
                .get(name)
                .and_then(|header| header.to_str().ok())
                .unwrap_or_default()
                .to_ascii_lowercase()
        };
        let admitted = ask(false, "http://localhost:5173").await;
        assert_eq!(
            text(&admitted, "access-control-allow-origin"),
            "http://localhost:5173"
        );
        for name in [
            HEADER_MCP_PROTOCOL_VERSION,
            HEADER_MCP_METHOD,
            HEADER_MCP_NAME,
            HEADER_MCP_SESSION,
        ] {
            assert!(
                text(&admitted, "access-control-allow-headers").contains(name),
                "{name}"
            );
        }
        assert!(!text(&admitted, "access-control-allow-methods").contains("delete"));
        let with_sessions = ask(true, "http://localhost:5173").await;
        assert!(text(&with_sessions, "access-control-allow-methods").contains("delete"));
        let stranger = ask(true, "https://evil.example").await;
        assert_eq!(text(&stranger, "access-control-allow-origin"), "");
    }

    #[test]
    fn a_server_with_tokens_names_no_problem_codes_to_a_stranger() {
        let codes = ["caller_policy.unreadable (damaged)".to_owned()];
        assert_eq!(readiness_line("ready", &[], true), "ready");
        let closed = readiness_line("ready", &codes, true);
        assert!(closed.contains("open problems"), "{closed}");
        assert!(!closed.contains("caller_policy"), "{closed}");
        assert!(readiness_line("ready", &codes, false).contains("caller_policy.unreadable"));
    }

    #[tokio::test]
    async fn a_rate_limited_response_carries_a_schema_valid_id() {
        use http_body_util::BodyExt;
        let http_response = too_many_requests(Duration::from_secs(1), false);
        let body = http_response
            .into_body()
            .collect()
            .await
            .unwrap()
            .to_bytes();
        let body_json: serde_json::Value = serde_json::from_slice(&body).unwrap();
        let id = &body_json["id"];
        assert!(
            id.is_string() || id.is_i64() || id.is_u64(),
            "the 2026-07-28 wire schema requires id to be a string or an integer, never null: {id}"
        );
    }

    #[test]
    fn the_retry_delay_rounds_up_to_whole_seconds() {
        assert_eq!(retry_after_seconds(Duration::from_millis(1)), 1);
        assert_eq!(retry_after_seconds(Duration::from_millis(1_900)), 2);
        assert_eq!(retry_after_seconds(Duration::from_secs(3)), 3);
        assert_eq!(retry_after_seconds(Duration::ZERO), 1);
    }

    fn headers(forwarded_headers: &[&str]) -> axum::http::HeaderMap {
        let mut headers = axum::http::HeaderMap::new();
        for header_name in forwarded_headers {
            headers.append(
                "x-forwarded-for",
                HeaderValue::from_str(header_name).unwrap(),
            );
        }
        headers
    }

    #[test]
    fn forwarded_addresses_are_read_only_from_trusted_proxies() {
        let proxy: IpAddr = "10.0.0.1".parse().unwrap();
        let stranger: SocketAddr = "198.51.100.7:4000".parse().unwrap();
        let via_proxy: SocketAddr = "10.0.0.1:4000".parse().unwrap();
        let forwarded = headers(&["203.0.113.9, 10.0.0.1"]);
        assert_eq!(
            client_address(stranger, &forwarded, &[proxy]),
            stranger.ip(),
            "a peer that is not a proxy cannot name another client"
        );
        assert_eq!(
            client_address(via_proxy, &forwarded, &[proxy]),
            "203.0.113.9".parse::<IpAddr>().unwrap()
        );
        assert_eq!(
            client_address(via_proxy, &headers(&["[2001:db8::5]:443"]), &[proxy]),
            "2001:db8::5".parse::<IpAddr>().unwrap()
        );
        assert_eq!(
            client_address(via_proxy, &headers(&["garbage", "10.0.0.1"]), &[proxy]),
            via_proxy.ip(),
            "a header naming only proxies or junk falls back to the peer"
        );
        assert_eq!(
            client_address(via_proxy, &headers(&["1.1.1.1", "9.9.9.9"]), &[proxy]),
            "9.9.9.9".parse::<IpAddr>().unwrap(),
            "the rightmost non-proxy entry is the client"
        );
        assert_eq!(client_address(via_proxy, &forwarded, &[]), via_proxy.ip());
        let on_both_families: SocketAddr = "[::ffff:10.0.0.1]:4000".parse().unwrap();
        assert_eq!(
            client_address(on_both_families, &forwarded, &[proxy]),
            "203.0.113.9".parse::<IpAddr>().unwrap(),
            "a proxy is known by its IPv4 address on a bind for both families"
        );
        assert_eq!(client_address(on_both_families, &forwarded, &[]), proxy);
    }
}
