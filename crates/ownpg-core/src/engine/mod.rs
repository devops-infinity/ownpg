mod lanes;
mod session_locks;

use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::future::Future;
use std::sync::Arc;
use std::time::{Duration, Instant};

use futures_util::{SinkExt, TryStreamExt};
use serde::Serialize;
use tokio::sync::Mutex;
use tokio_postgres::SimpleQueryMessage;
use tokio_postgres::types::{ToSql, Type};

use crate::config::Settings;
use crate::connect::role::RoleProfile;
use crate::connect::ssh::Hints;
use crate::connect::{
    Connector, Session, SessionDetails, describe_sqlstate, names_no_database,
    pooled_transaction_prefix,
};
use crate::error::{Error, HandleTrouble, Result};
use crate::shape::{Caps, Collector, Column, ResultSet};
use lanes::{
    BUSY_AFTER, HandleRegistry, HeldLane, OpenHandle, SharedLane, lock, lost_handle,
    owned_by_another, unknown_cursor,
};

pub use session_locks::{
    CALLER_SESSION, LockChange, LockNews, LockOwner, SessionLock, name_locks, release_statement,
};

pub const CURSOR_CAP: usize = 8;
const SAVEPOINT_NAME: &str = "ownpg_call";
const HANDLE_UNKNOWN: &str = "unknown or expired";
const CURSORS: &str = "cursors";

pub trait CatalogParam: ToSql + Sync {
    fn pg_type(&self) -> Type;
}

macro_rules! catalog_param {
    ($($rust:ty => $pg:expr),* $(,)?) => {
        $(impl CatalogParam for $rust {
            fn pg_type(&self) -> Type {
                $pg
            }
        })*
    };
}

catalog_param! {
    String => Type::TEXT,
    &str => Type::TEXT,
    i64 => Type::INT8,
    i32 => Type::INT4,
    i16 => Type::INT2,
    u32 => Type::OID,
    bool => Type::BOOL,
    Vec<String> => Type::TEXT_ARRAY,
}

impl<T: CatalogParam> CatalogParam for Option<T>
where
    Option<T>: ToSql + Sync,
{
    fn pg_type(&self) -> Type {
        self.as_ref().map_or(Type::TEXT, CatalogParam::pg_type)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Features {
    pub server_version_num: i32,
}

pub const SUPPORTED_MAJORS: std::ops::RangeInclusive<i32> = 14..=19;

impl Features {
    #[must_use]
    pub const fn from_version(server_version_num: i32) -> Self {
        Self { server_version_num }
    }

    #[must_use]
    pub const fn major(self) -> i32 {
        self.server_version_num.div_euclid(10_000)
    }

    #[must_use]
    pub fn version_warning(self, server_version: &str) -> Option<String> {
        (!SUPPORTED_MAJORS.contains(&self.major())).then(|| {
            format!(
                "PostgreSQL {server_version} is outside the tested range {} to {}",
                SUPPORTED_MAJORS.start(),
                SUPPORTED_MAJORS.end()
            )
        })
    }

    #[must_use]
    pub const fn reports_commit_status(self) -> bool {
        self.server_version_num >= 130_000
    }

    #[must_use]
    pub const fn supports_parameter_privileges(self) -> bool {
        self.server_version_num >= 150_000
    }

    #[must_use]
    pub const fn supports_publication_filters(self) -> bool {
        self.server_version_num >= 150_000
    }

    #[must_use]
    pub const fn supports_publication_generated_columns(self) -> bool {
        self.server_version_num >= 180_000
    }

    #[must_use]
    pub const fn supports_stat_io(self) -> bool {
        self.server_version_num >= 160_000
    }

    #[must_use]
    pub const fn supports_merge(self) -> bool {
        self.server_version_num >= 150_000
    }

    #[must_use]
    pub const fn supports_merge_returning(self) -> bool {
        self.server_version_num >= 170_000
    }

    #[must_use]
    pub const fn supports_transaction_timeout(self) -> bool {
        self.server_version_num >= 170_000
    }

    #[must_use]
    pub const fn supports_stat_checkpointer(self) -> bool {
        self.server_version_num >= 170_000
    }

    #[must_use]
    pub const fn supports_returning_old_new(self) -> bool {
        self.server_version_num >= 180_000
    }

    #[must_use]
    pub const fn supports_not_enforced_constraints(self) -> bool {
        self.server_version_num >= 180_000
    }

    #[must_use]
    pub const fn supports_virtual_generated_columns(self) -> bool {
        self.server_version_num >= 180_000
    }

    #[must_use]
    pub const fn supports_nulls_not_distinct(self) -> bool {
        self.server_version_num >= 150_000
    }

    #[must_use]
    pub const fn supports_without_overlaps(self) -> bool {
        self.server_version_num >= 180_000
    }

    #[must_use]
    pub const fn supports_security_invoker(self) -> bool {
        self.server_version_num >= 150_000
    }

    #[must_use]
    pub const fn supports_maintain_privilege(self) -> bool {
        self.server_version_num >= 170_000
    }

    #[must_use]
    pub const fn supports_repack(self) -> bool {
        self.server_version_num >= 190_000
    }

    #[must_use]
    pub const fn supports_publication_of_all_sequences(self) -> bool {
        self.server_version_num >= 190_000
    }

    #[must_use]
    pub const fn supports_autovacuum_scores(self) -> bool {
        self.server_version_num >= 190_000
    }

    #[must_use]
    pub fn as_map(self) -> BTreeMap<&'static str, bool> {
        BTreeMap::from([
            ("pg_stat_io", self.supports_stat_io()),
            ("merge", self.supports_merge()),
            ("merge_returning", self.supports_merge_returning()),
            ("transaction_timeout", self.supports_transaction_timeout()),
            ("pg_stat_checkpointer", self.supports_stat_checkpointer()),
            ("returning_old_new", self.supports_returning_old_new()),
            (
                "not_enforced_constraints",
                self.supports_not_enforced_constraints(),
            ),
            (
                "virtual_generated_columns",
                self.supports_virtual_generated_columns(),
            ),
            ("nulls_not_distinct", self.supports_nulls_not_distinct()),
            ("without_overlaps", self.supports_without_overlaps()),
            ("maintain_privilege", self.supports_maintain_privilege()),
            ("repack", self.supports_repack()),
            (
                "publication_of_all_sequences",
                self.supports_publication_of_all_sequences(),
            ),
        ])
    }
}

#[derive(Debug)]
struct Cursor {
    name: String,
    sql: String,
    schema: String,
    principal: String,
    columns: Vec<Column>,
    estimate: Option<i64>,
    rows_read: u64,
    expires_at: Instant,
    pending_rows: VecDeque<Vec<Option<String>>>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, schemars::JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum HandleState {
    Open,
    Expired,
    Committed,
    RolledBack,
    Lost,
    OutcomeUnknown,
}

impl HandleState {
    #[must_use]
    pub const fn trouble(self, reason: Option<EndReason>) -> HandleTrouble {
        match (self, reason) {
            (Self::Open, _) => HandleTrouble::StillOpen,
            (Self::Committed, _) => HandleTrouble::Committed,
            (Self::OutcomeUnknown, _) => HandleTrouble::OutcomeUnknown,
            (_, Some(EndReason::TransactionTimeout)) => HandleTrouble::TimeLimit,
            (Self::Expired | Self::RolledBack | Self::Lost, _) => HandleTrouble::Ended,
        }
    }

    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Open => "open",
            Self::Expired => "expired",
            Self::Committed => "committed",
            Self::RolledBack => "rolled_back",
            Self::Lost => "lost",
            Self::OutcomeUnknown => "outcome_unknown",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, schemars::JsonSchema)]
pub struct HandleStatus {
    pub id: String,
    pub state: HandleState,
    pub principal: String,
    pub savepoints: Vec<String>,
    pub statement_count: u64,
    pub expires_in_seconds: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(description = "What to do next with a transaction that has ended.")]
    pub advice: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EndReason {
    IdleExpiry,
    TransactionTimeout,
    ConnectionLost,
    Shutdown,
}

impl EndReason {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::IdleExpiry => "idle_expiry",
            Self::TransactionTimeout => "transaction_timeout",
            Self::ConnectionLost => "connection_lost",
            Self::Shutdown => "shutdown",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EndedHandle {
    pub id: String,
    pub database: String,
    pub principal: String,
    pub state: HandleState,
    pub reason: EndReason,
}

const ENDED_HANDLE_CAP: usize = 256;

#[derive(Debug)]
struct WriteHandle {
    id: String,
    principal: String,
    session: Option<String>,
    is_opened_by_tool: bool,
    savepoints: Vec<String>,
    statement_count: u64,
    may_have_notified: bool,
    expires_at: Instant,
    lifetime: Option<Duration>,
    lifetime_ends_at: Option<Instant>,
}

impl WriteHandle {
    fn lock_owner(&self) -> LockOwner {
        LockOwner {
            principal: self.principal.clone(),
            session: self.session.clone(),
        }
    }

    fn describe(&self) -> HandleStatus {
        HandleStatus {
            id: self.id.clone(),
            state: HandleState::Open,
            principal: self.principal.clone(),
            savepoints: self.savepoints.clone(),
            statement_count: self.statement_count,
            expires_in_seconds: self
                .deadline()
                .saturating_duration_since(Instant::now())
                .as_secs(),
            advice: None,
        }
    }

    fn deadline(&self) -> Instant {
        self.lifetime_ends_at
            .map_or(self.expires_at, |end| end.min(self.expires_at))
    }

    fn outlived(&self, now: Instant) -> bool {
        self.lifetime_ends_at.is_some_and(|end| end <= now)
    }

    fn touch(&mut self, idle: Duration, call: Option<(Instant, Duration)>) {
        self.expires_at = Instant::now() + idle;
        if let (Some(lifetime), Some((started, per_call))) = (self.lifetime, call) {
            let rearmed = started + lifetime.max(per_call.saturating_add(TIMEOUT_HEADROOM));
            self.lifetime_ends_at = self.lifetime_ends_at.map(|end| end.max(rearmed));
        }
    }

    fn expiry_reason(&self, now: Instant) -> EndReason {
        if self.outlived(now) {
            tracing::info!(handle = %self.id, "the transaction handle reached transaction_timeout; rolling back");
            EndReason::TransactionTimeout
        } else {
            tracing::info!(handle = %self.id, "the transaction handle expired; rolling back");
            EndReason::IdleExpiry
        }
    }
}

pub struct SessionFactory {
    connector: Arc<Connector>,
    details: Arc<std::sync::Mutex<SessionDetails>>,
}

impl std::fmt::Debug for SessionFactory {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SessionFactory").finish_non_exhaustive()
    }
}

impl deadpool::managed::Manager for SessionFactory {
    type Type = Session;
    type Error = Error;

    async fn create(&self) -> Result<Session> {
        let session = Box::pin(self.connector.connect()).await?;
        let mut details = lock(&self.details);
        if details.server_version_num != session.details.server_version_num {
            *details = session.details.clone();
        }
        drop(details);
        Ok(session)
    }

    async fn recycle(
        &self,
        session: &mut Session,
        metrics: &deadpool::managed::Metrics,
    ) -> deadpool::managed::RecycleResult<Error> {
        if metrics.age() >= POOLED_MAX_LIFETIME || metrics.last_used() >= POOLED_MAX_IDLE {
            return Err(deadpool::managed::RecycleError::Message(
                "the pooled connection reached its age or idle limit and is replaced".into(),
            ));
        }
        if session.ready_for_reuse().await {
            Ok(())
        } else {
            Err(deadpool::managed::RecycleError::Message(
                "the pooled connection is closed or could not be reset".into(),
            ))
        }
    }
}

pub const POOLED_MAX_LIFETIME: Duration = Duration::from_secs(30 * 60);
pub const POOLED_MAX_IDLE: Duration = Duration::from_secs(10 * 60);

pub type Pool = deadpool::managed::Pool<SessionFactory>;
type PooledSession = deadpool::managed::Object<SessionFactory>;

fn pool_error(error: deadpool::managed::PoolError<Error>, waited: Duration) -> Error {
    match error {
        deadpool::managed::PoolError::Backend(error) => error,
        deadpool::managed::PoolError::Timeout(deadpool::managed::TimeoutType::Wait) => {
            Error::PoolExhausted {
                waited_seconds: waited.as_secs(),
            }
        }
        other => Error::ProtocolFailed {
            detail: format!("no pooled connection was available: {other}"),
        },
    }
}

enum Connection {
    Owned(Session),
    Pooled(PooledSession),
}

impl std::fmt::Debug for Connection {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Owned(session) => f
                .debug_tuple("Owned")
                .field(&session.details.target)
                .finish(),
            Self::Pooled(object) => f
                .debug_tuple("Pooled")
                .field(&object.details.target)
                .finish(),
        }
    }
}

impl Connection {
    fn session(&self) -> &Session {
        match self {
            Self::Owned(session) => session,
            Self::Pooled(object) => object,
        }
    }

    fn client(&self) -> &tokio_postgres::Client {
        &self.session().client
    }

    async fn is_alive(&self) -> bool {
        self.session().is_alive().await
    }
}

#[derive(Debug)]
struct Lane {
    connection: Connection,
    is_in_read_transaction: bool,
    cursors: BTreeMap<String, Cursor>,
    next_cursor: u64,
    generation: u64,
    keeps_locks: bool,
    serial: u64,
}

static LANE_SERIAL: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);

impl Lane {
    fn new(session: Session, generation: u64) -> Self {
        Self::from_connection(Connection::Owned(session), generation)
    }

    fn from_connection(connection: Connection, generation: u64) -> Self {
        Self {
            connection,
            generation,
            is_in_read_transaction: false,
            cursors: BTreeMap::new(),
            next_cursor: 0,
            keeps_locks: false,
            serial: LANE_SERIAL.fetch_add(1, std::sync::atomic::Ordering::Relaxed),
        }
    }

    fn is_idle(&self) -> bool {
        !self.is_in_read_transaction && self.cursors.is_empty()
    }

    fn forget_state(&mut self) {
        self.is_in_read_transaction = false;
        self.cursors.clear();
    }
}

const CLOSED_HANDLE_KEEP: Duration = Duration::from_secs(3_600);
const CLOSED_HANDLE_CAP: usize = 1_024;

#[derive(Debug, Clone)]
struct ClosedHandle {
    state: HandleState,
    reason: Option<EndReason>,
    lost_commit: Option<String>,
    closed_at: Instant,
}

impl ClosedHandle {
    fn new(state: HandleState, reason: Option<EndReason>, lost_commit: Option<String>) -> Self {
        Self {
            state,
            reason,
            lost_commit,
            closed_at: Instant::now(),
        }
    }

    const fn trouble(&self) -> HandleTrouble {
        self.state.trouble(self.reason)
    }

    fn in_words(&self) -> String {
        match (&self.lost_commit, self.trouble()) {
            (Some(operation), _) => {
                format!("of unknown outcome: the connection closed during {operation}")
            }
            (None, HandleTrouble::TimeLimit) => {
                "expired: it reached the time limit of a whole transaction".to_owned()
            }
            (None, _) => self.state.as_str().to_owned(),
        }
    }
}

tokio::task_local! {
    pub static CALL_ID: u64;
}

pub const CLEANUP_CALL: u64 = 0;

pub async fn outside_the_call<F: Future>(work: F) -> F::Output {
    CALL_ID.scope(CLEANUP_CALL, work).await
}

#[must_use]
pub fn is_cleaning_up() -> bool {
    current_call() == Some(CLEANUP_CALL)
}

pub(crate) fn current_call() -> Option<u64> {
    CALL_ID.try_with(|id| *id).ok()
}

#[derive(Default)]
struct Running {
    next_seq: u64,
    cancel_tokens: HashMap<u64, Vec<(u64, crate::connect::Canceller)>>,
    cancelled_calls: HashSet<u64>,
    is_stopping: bool,
}

impl Running {
    fn refuses(&self, call: u64) -> bool {
        call != CLEANUP_CALL && (self.is_stopping || self.cancelled_calls.contains(&call))
    }
}

struct Tracked<'a> {
    engine: &'a Engine,
    key: Option<(u64, u64)>,
}

impl Drop for Tracked<'_> {
    fn drop(&mut self) {
        let Some((call, seq)) = self.key else {
            return;
        };
        let mut running = lock(&self.engine.shared.running);
        if let Some(cancel_tokens) = running.cancel_tokens.get_mut(&call) {
            cancel_tokens.retain(|(held, _)| *held != seq);
            if cancel_tokens.is_empty() {
                running.cancel_tokens.remove(&call);
            }
        }
    }
}

struct Shared {
    connector: Arc<Connector>,
    details: Arc<std::sync::Mutex<SessionDetails>>,
    is_served: bool,
    is_absent: std::sync::atomic::AtomicBool,
    lanes: std::sync::Mutex<Vec<SharedLane>>,
    generation: std::sync::atomic::AtomicU64,
    pool: Option<Pool>,
    pinned: std::sync::Mutex<Vec<SharedLane>>,
    progress: Mutex<Option<Lane>>,
    handle_registry: std::sync::Mutex<HandleRegistry>,
    running: Arc<std::sync::Mutex<Running>>,
    ended: std::sync::Mutex<VecDeque<EndedHandle>>,
    lock_news: std::sync::Mutex<VecDeque<LockNews>>,
    role: tokio::sync::OnceCell<RoleProfile>,
    identity: std::sync::Mutex<Option<String>>,
}

pub struct Engine {
    settings: Arc<Settings>,
    shared: Arc<Shared>,
}

impl std::fmt::Debug for Engine {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Engine")
            .field("features", &self.features())
            .finish_non_exhaustive()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PoolStatus {
    pub max: usize,
    pub idle: usize,
    pub used: usize,
    pub waiting: usize,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CursorSummary {
    pub id: String,
    pub expires_in_seconds: u64,
}

impl Engine {
    pub async fn start(settings: Arc<Settings>, hints: Hints) -> Result<Self> {
        Box::pin(Self::start_with(
            settings,
            hints,
            false,
            Arc::default(),
            false,
        ))
        .await
    }

    pub async fn start_pooled(settings: Arc<Settings>, hints: Hints) -> Result<Self> {
        Box::pin(Self::start_with(
            settings,
            hints,
            true,
            Arc::default(),
            false,
        ))
        .await
    }

    pub async fn start_to_serve(
        settings: Arc<Settings>,
        hints: Hints,
        is_pooled: bool,
    ) -> Result<Self> {
        Box::pin(Self::start_with(
            settings,
            hints,
            is_pooled,
            Arc::default(),
            true,
        ))
        .await
    }

    pub async fn start_for_database(&self, database: &str) -> Result<Self> {
        let settings = Arc::new(self.settings.for_database(database)?);
        Box::pin(Self::start_with(
            settings,
            self.shared.connector.ssh_hints().clone(),
            self.shared.pool.is_some(),
            Arc::clone(&self.shared.running),
            false,
        ))
        .await
        .map_err(|error| describe_unopened(error, database, &self.settings.connection.user.value))
    }

    async fn start_with(
        settings: Arc<Settings>,
        hints: Hints,
        is_pooled: bool,
        running: Arc<std::sync::Mutex<Running>>,
        is_served: bool,
    ) -> Result<Self> {
        let connector =
            Arc::new(Connector::new(Arc::clone(&settings)).with_ssh_hints(hints.clone()));
        let role = tokio::sync::OnceCell::new();
        let (session, known, identity) = match Box::pin(connector.connect()).await {
            Ok(session) => {
                let known = session.details.clone();
                let identity = identity_from(&session.client).await;
                (Some(session), known, identity)
            }
            Err(error) if is_served && names_no_database(&error) => {
                let Some(fallback_session) =
                    Box::pin(connect_to_fallback_database(&settings, &hints)).await
                else {
                    return Err(error);
                };
                tracing::warn!(
                    database = %settings.database.value,
                    "the database does not exist yet; the server starts, and pg_database creates it"
                );
                let _ = role.set(RoleProfile::load(&fallback_session.client).await?);
                let mut known = fallback_session.details.clone();
                known.database.clone_from(&settings.database.value);
                let identity = identity_from(&fallback_session.client).await;
                (None, known, identity)
            }
            Err(error) => return Err(error),
        };
        let is_absent = session.is_none();
        let details = Arc::new(std::sync::Mutex::new(known));
        let pool = if is_pooled {
            let size = usize::try_from(settings.http.pool_size.value).unwrap_or(4);
            let pool = Pool::builder(SessionFactory {
                connector: Arc::clone(&connector),
                details: Arc::clone(&details),
            })
            .max_size(size)
            .wait_timeout(Some(settings.connection.connect_timeout.value))
            .create_timeout(Some(settings.connection.connect_timeout.value))
            .recycle_timeout(Some(Duration::from_secs(5)))
            .runtime(deadpool::Runtime::Tokio1)
            .build()
            .map_err(|error| Error::ProtocolFailed {
                detail: format!("the connection pool could not be built: {error}"),
            })?;
            if !is_absent {
                let warm = pool.get().await.map_err(|error| {
                    pool_error(error, settings.connection.connect_timeout.value)
                })?;
                drop(warm);
            }
            Some(pool)
        } else {
            None
        };
        let shared = Shared {
            connector,
            details,
            is_served,
            is_absent: std::sync::atomic::AtomicBool::new(is_absent),
            lanes: std::sync::Mutex::new(vec![
                session.map_or_else(lanes::empty_lane, lanes::first_lane),
            ]),
            generation: std::sync::atomic::AtomicU64::new(0),
            pool,
            pinned: std::sync::Mutex::new(Vec::new()),
            progress: Mutex::new(None),
            handle_registry: std::sync::Mutex::new(HandleRegistry::default()),
            running,
            ended: std::sync::Mutex::new(VecDeque::new()),
            lock_news: std::sync::Mutex::new(VecDeque::new()),
            role,
            identity: std::sync::Mutex::new(identity),
        };
        let engine = Self {
            settings,
            shared: Arc::new(shared),
        };
        if engine.settings.strict_role.value {
            engine.role().await?.enforce(true)?;
        }
        Ok(engine)
    }

    #[must_use]
    pub fn for_schema(&self, schema: &str) -> Self {
        Self {
            settings: Arc::new(self.settings.for_schema(schema)),
            shared: Arc::clone(&self.shared),
        }
    }

    #[must_use]
    pub fn is_shared_with_a_call(&self) -> bool {
        Arc::strong_count(&self.shared) > 1
    }

    #[must_use]
    pub fn pool_size(&self) -> Option<usize> {
        self.shared.pool.as_ref().map(|pool| pool.status().max_size)
    }

    #[must_use]
    pub fn pool_status(&self) -> Option<PoolStatus> {
        self.shared.pool.as_ref().map(|pool| {
            let status = pool.status();
            PoolStatus {
                max: status.max_size,
                idle: status.available,
                used: status.size.saturating_sub(status.available),
                waiting: status.waiting,
            }
        })
    }

    fn note_ended(&self, id: &str, principal: &str, state: HandleState, reason: EndReason) {
        let Ok(mut ended) = self.shared.ended.lock() else {
            tracing::warn!(handle = id, "the ended-handle queue is unavailable");
            return;
        };
        if ended.len() >= ENDED_HANDLE_CAP {
            ended.pop_front();
        }
        ended.push_back(EndedHandle {
            id: id.to_owned(),
            database: self.settings.database.value.clone(),
            principal: principal.to_owned(),
            state,
            reason,
        });
    }

    #[must_use]
    pub fn take_ended_handles(&self) -> Vec<EndedHandle> {
        self.shared
            .ended
            .lock()
            .map(|mut ended| ended.drain(..).collect())
            .unwrap_or_default()
    }

    fn note_closed(
        closed: &mut BTreeMap<String, ClosedHandle>,
        id: String,
        closed_handle: ClosedHandle,
    ) {
        let now = closed_handle.closed_at;
        closed
            .retain(|_, known| now.saturating_duration_since(known.closed_at) < CLOSED_HANDLE_KEEP);
        while closed.len() >= CLOSED_HANDLE_CAP {
            let oldest = closed
                .iter()
                .min_by_key(|(_, known)| known.closed_at)
                .map(|(id, _)| id.clone());
            let Some(oldest) = oldest else {
                break;
            };
            closed.remove(&oldest);
        }
        closed.insert(id, closed_handle);
    }

    #[must_use]
    pub fn settings(&self) -> &Arc<Settings> {
        &self.settings
    }

    #[must_use]
    pub fn features(&self) -> Features {
        Features::from_version(lock(&self.shared.details).server_version_num)
    }

    fn commit_probe(&self) -> Option<&Connector> {
        self.features()
            .reports_commit_status()
            .then_some(self.shared.connector.as_ref())
    }

    #[must_use]
    pub fn details(&self) -> SessionDetails {
        lock(&self.shared.details).clone()
    }

    fn generation(&self) -> u64 {
        self.shared
            .generation
            .load(std::sync::atomic::Ordering::Relaxed)
    }

    pub async fn role(&self) -> Result<&RoleProfile> {
        self.shared
            .role
            .get_or_try_init(|| async {
                let held = self.read_lane().await?;
                RoleProfile::load(&held.session()?.client).await
            })
            .await
    }

    pub(crate) async fn server_identity(&self) -> Option<String> {
        let asked = self.catalog_rows(IDENTITY_SQL, &[]).await;
        let mut known = lock(&self.shared.identity);
        match asked {
            Ok(rows) => *known = rows.first().and_then(|row| row.try_get(0).ok()),
            Err(error @ Error::SqlFailed { .. }) => {
                tracing::debug!(%error, "the server does not say which one it is");
                *known = None;
            }
            Err(error) => {
                tracing::debug!(%error, "the server could not be asked which one it is");
            }
        }
        known.clone()
    }

    #[must_use]
    pub(crate) fn known_identity(&self) -> Option<String> {
        lock(&self.shared.identity).clone()
    }

    #[must_use]
    pub fn is_absent(&self) -> bool {
        self.shared
            .is_absent
            .load(std::sync::atomic::Ordering::Relaxed)
    }

    async fn connect(&self) -> Result<Session> {
        let opened = Box::pin(self.shared.connector.connect()).await;
        self.note_absence(opened)
    }

    fn note_absence<T>(&self, opened: Result<T>) -> Result<T> {
        let is_absent = match &opened {
            Ok(_) => false,
            Err(error) if names_no_database(error) => true,
            Err(_) => return opened,
        };
        self.shared
            .is_absent
            .store(is_absent, std::sync::atomic::Ordering::Relaxed);
        match opened {
            Err(_) if is_absent && self.shared.is_served => Err(Error::DatabaseNotCreated {
                database: self.settings.database.value.clone(),
            }),
            opened => opened,
        }
    }

    pub async fn readiness(&self) -> Readiness {
        let Some(pool) = &self.shared.pool else {
            return self.state_of_the_first_lane().await;
        };
        let taken = pool.get().await;
        if let Err(deadpool::managed::PoolError::Timeout(deadpool::managed::TimeoutType::Wait)) =
            &taken
        {
            return match self.state_of_the_first_lane().await {
                Readiness::Ready => Readiness::Busy,
                other => other,
            };
        }
        let waited = self.settings.connection.connect_timeout.value;
        match self.note_absence(taken.map_err(|error| pool_error(error, waited))) {
            Ok(session) => {
                drop(session);
                self.state_of_the_first_lane().await;
                Readiness::Ready
            }
            Err(Error::DatabaseNotCreated { .. }) => Readiness::Absent,
            Err(_) => Readiness::Unreachable,
        }
    }

    async fn state_of_the_first_lane(&self) -> Readiness {
        if self.first_lane_answers().await {
            Readiness::Ready
        } else if self.is_absent() && self.shared.is_served {
            Readiness::Absent
        } else {
            Readiness::Unreachable
        }
    }

    pub async fn cancel_call(&self, call: u64) -> Result<()> {
        let cancellers = {
            let mut running = lock(&self.shared.running);
            running.cancelled_calls.insert(call);
            running
                .cancel_tokens
                .get(&call)
                .into_iter()
                .flatten()
                .map(|(_, token)| token.clone())
                .collect()
        };
        send_cancel(cancellers).await
    }

    pub fn forget_call(&self, call: u64) {
        lock(&self.shared.running).cancelled_calls.remove(&call);
    }

    pub async fn stop_every_call(&self) -> Result<()> {
        let cancellers = {
            let mut running = lock(&self.shared.running);
            running.is_stopping = true;
            running
                .cancel_tokens
                .iter()
                .filter(|(call, _)| **call != CLEANUP_CALL)
                .flat_map(|(_, tokens)| tokens.iter().map(|(_, token)| token.clone()))
                .collect()
        };
        send_cancel(cancellers).await
    }

    pub fn accept_calls(&self) {
        lock(&self.shared.running).is_stopping = false;
    }

    fn refuse_if_cancelled(&self) -> Result<()> {
        let is_refused =
            current_call().is_some_and(|call| lock(&self.shared.running).refuses(call));
        if is_refused {
            return Err(Error::CallCancelled);
        }
        Ok(())
    }

    async fn enter(&self, lane: &Lane) -> Result<Tracked<'_>> {
        let session = lane.connection.session();
        let tracked = self.track(session)?;
        if lane.is_idle() {
            self.clean_session(lane).await?;
        }
        session.use_schema(&self.settings.schema.value).await?;
        Ok(tracked)
    }

    async fn leave(&self, held: &HeldLane<'_>, sql: &str) {
        let Ok(lane) = held.view() else {
            return;
        };
        if may_change_the_session(sql) {
            lane.connection.session().expect_a_block();
        }
        self.clean_up_lane(lane).await;
    }

    async fn leave_write(&self, held: &mut HeldLane<'_>, owner: &LockOwner, sql: &str) {
        if let Ok(lane) = held.view() {
            lane.connection.session().expect_a_block();
        }
        self.settle_locks(held, owner, Some(sql)).await;
    }

    async fn clean_session(&self, lane: &Lane) -> Result<()> {
        let session = lane.connection.session();
        let timeout = self.timeout_plan(None).transaction_timeout;
        if lane.keeps_locks {
            return session.clean_up_and_list_locks(timeout).await.map(drop);
        }
        session.clean_up(timeout).await
    }

    async fn clean_up_lane(&self, lane: &Lane) {
        if !lane.is_idle() || self.handle_registry().is_held(lane.serial) {
            return;
        }
        if let Err(error) = self.clean_session(lane).await {
            tracing::debug!(%error, "the connection is cleaned before its next use");
        }
    }

    async fn enter_handle(&self, session: &Session) -> Result<Tracked<'_>> {
        let tracked = self.track(session)?;
        session.use_schema(&self.settings.schema.value).await?;
        Ok(tracked)
    }

    async fn enter_write(&self, lane: &Lane, sql: &str, is_in_handle: bool) -> Result<Tracked<'_>> {
        let session = lane.connection.session();
        let tracked = if is_in_handle {
            self.enter_handle(session).await?
        } else {
            self.enter(lane).await?
        };
        session.expect_other_schema();
        if may_change_the_session(sql) {
            session.expect_a_block();
        }
        Ok(tracked)
    }

    fn track(&self, session: &Session) -> Result<Tracked<'_>> {
        let Some(call) = current_call() else {
            return Ok(Tracked {
                engine: self,
                key: None,
            });
        };
        let mut running = lock(&self.shared.running);
        if running.refuses(call) {
            return Err(Error::CallCancelled);
        }
        running.next_seq = running.next_seq.saturating_add(1);
        let seq = running.next_seq;
        running
            .cancel_tokens
            .entry(call)
            .or_default()
            .push((seq, session.canceller()));
        Ok(Tracked {
            engine: self,
            key: Some((call, seq)),
        })
    }

    #[must_use]
    pub fn open_cursors(&self) -> Vec<CursorSummary> {
        let now = Instant::now();
        self.handle_registry()
            .cursors
            .iter()
            .map(|(id, cursor)| CursorSummary {
                id: id.clone(),
                expires_in_seconds: cursor.expires_at.saturating_duration_since(now).as_secs(),
            })
            .collect()
    }

    pub async fn sweep(&self) -> Result<usize> {
        let mut swept = self.settle_handles().await;
        let mut failure = None;
        for shared_lane in self.all_lanes() {
            let Some(mut held) = self.try_hold(&shared_lane) else {
                continue;
            };
            if held.is_lost() {
                self.lose_locks(&mut held);
                continue;
            }
            let lane = held.lane()?;
            let released = match sweep_expired(lane).await {
                Ok(count) => {
                    swept += count;
                    finish_if_idle(lane).await
                }
                Err(error) => Err(error),
            };
            match released {
                Ok(()) => self.clean_up_lane(lane).await,
                Err(error) => {
                    lane.connection.session().close();
                    lane.forget_state();
                    failure.get_or_insert(error);
                }
            }
        }
        self.drop_idle_lanes();
        failure.map_or(Ok(swept), Err)
    }

    pub fn sweep_interval(&self) -> Duration {
        let cursor = self.settings.limits.cursor_expiry.value;
        let handle = self.settings.limits.handle_expiry.value;
        (cursor.min(handle) / 2).clamp(Duration::from_secs(1), SWEEP_CEILING)
    }

    #[must_use]
    pub fn cursor_statement(&self, id: &str, principal: &str) -> Option<String> {
        self.handle_registry()
            .cursors
            .get(id)
            .filter(|cursor| cursor.principal == principal)
            .map(|cursor| cursor.sql.clone())
    }

    #[must_use]
    pub fn cursor_schema(&self, id: &str) -> Option<String> {
        self.handle_registry()
            .cursors
            .get(id)
            .map(|cursor| cursor.schema.clone())
    }

    #[must_use]
    pub fn holds_transaction(&self, id: &str) -> bool {
        let handle_registry = self.handle_registry();
        handle_registry.open.contains_key(id) || handle_registry.closed.contains_key(id)
    }

    pub async fn release_connections(&self) -> bool {
        self.shared
            .generation
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        if !self.is_idle() {
            return false;
        }
        *self.shared.progress.lock().await = None;
        if let Some(pool) = &self.shared.pool {
            let _ = pool.retain(|_, _| false);
        }
        self.close_sessions().await
    }

    #[must_use]
    pub fn is_idle(&self) -> bool {
        let handle_registry = self.handle_registry();
        handle_registry.open.is_empty()
            && handle_registry.cursors.is_empty()
            && handle_registry.lock_lanes.is_empty()
    }

    #[must_use]
    pub fn work_in_progress(&self) -> &'static str {
        let handle_registry = self.handle_registry();
        if !handle_registry.open.is_empty() {
            "an open transaction"
        } else if !handle_registry.cursors.is_empty() {
            "an open cursor"
        } else if !handle_registry.lock_lanes.is_empty() {
            "an advisory lock"
        } else {
            "a call"
        }
    }

    pub async fn close_cursor(&self, id: &str, principal: &str) -> Result<()> {
        let shared_lane = self.cursor_lane(id, principal)?;
        let mut held = self.wait_in_call(shared_lane).await?;
        let lane = held.lane().map_err(|_| unknown_cursor(id))?;
        check_cursor_owner(lane, id, principal)?;
        close_cursor_now(lane, id).await?;
        finish_if_idle(lane).await?;
        self.clean_up_lane(lane).await;
        Ok(())
    }

    async fn ensure_progress_lane(&self, slot: &mut Option<Lane>) -> Result<()> {
        let alive = match slot {
            Some(lane) => !lane.connection.client().is_closed(),
            None => false,
        };
        if alive {
            return Ok(());
        }
        tracing::debug!("opening the progress connection");
        let session = self.connect().await?;
        *slot = Some(Lane::new(session, self.generation()));
        Ok(())
    }

    pub async fn progress_rows(
        &self,
        sql: &str,
        params: &[&dyn CatalogParam],
    ) -> Result<Vec<tokio_postgres::Row>> {
        if self.shared.pool.is_some() {
            let mut held = self.checkout().await?;
            let _tracked = self.enter(held.view()?).await?;
            return catalog_on_lane(
                held.lane()?,
                self.transaction_prefix().as_deref(),
                sql,
                params,
            )
            .await;
        }
        let mut slot = self.shared.progress.lock().await;
        self.ensure_progress_lane(&mut slot).await?;
        let lane = slot.as_mut().ok_or_else(|| Error::ProtocolFailed {
            detail: "the progress connection is missing".to_owned(),
        })?;
        let _tracked = self.enter(lane).await?;
        catalog_on_lane(lane, self.transaction_prefix().as_deref(), sql, params).await
    }

    pub async fn drop_progress_lane(&self) {
        *self.shared.progress.lock().await = None;
    }

    fn transaction_prefix(&self) -> Option<String> {
        pooled_transaction_prefix(&self.settings, self.features().server_version_num)
    }

    fn timeout_plan(&self, per_call: Option<Duration>) -> TimeoutPlan {
        TimeoutPlan {
            per_call,
            transaction_timeout: self
                .features()
                .supports_transaction_timeout()
                .then_some(self.settings.limits.transaction_timeout.value),
            is_behind_pooler: self.settings.connection.pooled.value == Some(true),
        }
    }

    pub async fn run_read(&self, sql: &str, caps: Caps) -> Result<ResultSet> {
        Box::pin(self.read_with(sql, None, caps)).await
    }

    pub async fn run_read_paged(
        &self,
        sql: &str,
        should_keep_cursor: bool,
        caps: Caps,
        principal: &str,
    ) -> Result<ResultSet> {
        let owner = should_keep_cursor.then_some(CursorOwner {
            principal,
            schema: &self.settings.schema.value,
        });
        Box::pin(self.read_with(sql, owner, caps)).await
    }

    async fn read_with(
        &self,
        sql: &str,
        owner: Option<CursorOwner<'_>>,
        caps: Caps,
    ) -> Result<ResultSet> {
        let expiry = self.settings.limits.cursor_expiry.value;
        let mut held = self.read_lane().await?;
        let _tracked = self.enter(held.view()?).await?;
        let rows = read_on_lane(
            held.lane()?,
            self.transaction_prefix().as_deref(),
            sql,
            owner,
            caps,
            expiry,
        )
        .await;
        self.leave(&held, sql).await;
        rows
    }

    pub async fn fetch(&self, id: &str, caps: Caps, principal: &str) -> Result<ResultSet> {
        let expiry = self.settings.limits.cursor_expiry.value;
        let shared_lane = self.cursor_lane(id, principal)?;
        let mut held = self.wait_in_call(shared_lane).await?;
        let lane = held.lane().map_err(|_| unknown_cursor(id))?;
        sweep_expired(lane).await?;
        check_cursor_owner(lane, id, principal)?;
        let _tracked = self.enter(lane).await?;
        let page = fetch_on_lane(lane, id, caps, expiry).await;
        self.clean_up_lane(lane).await;
        page
    }

    pub fn catalog_rows<'a>(
        &'a self,
        sql: &'a str,
        params: &'a [&'a dyn CatalogParam],
    ) -> futures_util::future::BoxFuture<'a, Result<Vec<tokio_postgres::Row>>> {
        Box::pin(async move {
            let mut held = self.read_lane().await?;
            let _tracked = self.enter(held.view()?).await?;
            let mut repeats = 0;
            loop {
                let answered = catalog_on_lane(
                    held.lane()?,
                    self.transaction_prefix().as_deref(),
                    sql,
                    params,
                )
                .await;
                if repeats == DROPPED_DATABASE_REPEATS || !met_a_dropped_database(&answered) {
                    return answered;
                }
                repeats += 1;
            }
        })
    }

    pub async fn begin_transaction(&self, principal: &str) -> Result<HandleStatus> {
        self.begin(principal, false).await
    }

    pub async fn begin_change(&self, principal: &str) -> Result<HandleStatus> {
        self.begin(principal, true).await
    }

    async fn begin(&self, principal: &str, is_opened_by_tool: bool) -> Result<HandleStatus> {
        self.room_for_a_handle(principal, is_opened_by_tool).await?;
        let owner = LockOwner::of_the_call(principal);
        let held = self.handle_lane_to_open(&owner).await?;
        let _tracked = self.enter(held.view()?).await?;
        if let Some(refusal) = self.handle_refusal(principal, is_opened_by_tool) {
            return Err(refusal);
        }
        let handle = self.new_write_handle(owner, is_opened_by_tool);
        let handle_status = handle.describe();
        self.handle_registry().open.insert(
            handle.id.clone(),
            OpenHandle {
                handle,
                shared_lane: held.shared_lane(),
                lane_serial: held.serial(),
            },
        );
        let session = held.session()?;
        let begun = session
            .client
            .batch_execute(&begin_statement(self.transaction_prefix().as_deref()))
            .await
            .map_err(|error| describe_sqlstate(&error));
        if let Err(error) = begun {
            let _ = end_block(session).await;
            self.end_handle(
                &mut self.handle_registry(),
                &handle_status.id,
                HandleState::RolledBack,
                None,
            );
            return Err(error);
        }
        Ok(handle_status)
    }

    fn new_write_handle(&self, owner: LockOwner, is_opened_by_tool: bool) -> WriteHandle {
        let now = Instant::now();
        let lifetime = Some(self.settings.limits.transaction_timeout.value)
            .filter(|lifetime| !lifetime.is_zero());
        WriteHandle {
            id: new_handle_id(),
            principal: owner.principal,
            session: owner.session,
            is_opened_by_tool,
            savepoints: Vec::new(),
            statement_count: 0,
            may_have_notified: false,
            expires_at: now + self.settings.limits.handle_expiry.value,
            lifetime,
            lifetime_ends_at: lifetime.map(|lifetime| now + lifetime),
        }
    }

    pub async fn transaction_status(&self, id: &str, principal: &str) -> Result<HandleStatus> {
        self.settle_handles().await;
        self.handle_registry().status_of(id, principal)
    }

    #[must_use]
    pub fn open_transaction_count(&self) -> usize {
        self.handle_registry().open.len()
    }

    pub async fn commit(&self, id: &str, principal: &str) -> Result<HandleStatus> {
        let mut held = self.handle_lane(id, principal).await?;
        let owner = self.owner_of_handle(id, principal)?;
        let owner_is_a_tool = self.is_opened_by_tool(id);
        let session = held.session()?;
        let tracked = self.track(session)?;
        let sends = self.pending_notifications(id);
        let outcome = commit_block(session, self.commit_probe(), sends, id, owner_is_a_tool).await;
        drop(tracked);
        self.settle_locks(&mut held, &owner, None).await;
        self.finish_handle(held, id, principal, HandleState::Committed, outcome)
    }

    pub async fn rollback(&self, id: &str, principal: &str) -> Result<HandleStatus> {
        let mut held = self.handle_lane(id, principal).await?;
        let owner = self.owner_of_handle(id, principal)?;
        let outcome = end_block(held.session()?).await;
        self.settle_locks(&mut held, &owner, None).await;
        self.finish_handle(held, id, principal, HandleState::RolledBack, outcome)
    }

    fn owner_of_handle(&self, id: &str, principal: &str) -> Result<LockOwner> {
        self.handle_registry()
            .open_for(id, principal)
            .map(|open| open.handle.lock_owner())
    }

    fn finish_handle(
        &self,
        held: HeldLane<'_>,
        id: &str,
        principal: &str,
        state: HandleState,
        outcome: Result<()>,
    ) -> Result<HandleStatus> {
        let (settled, lost_commit) = match &outcome {
            Ok(()) => (state, None),
            Err(Error::CommitOutcomeUnknown { operation }) => {
                (HandleState::OutcomeUnknown, Some(operation.clone()))
            }
            Err(_) if held.is_lost() => (HandleState::Lost, None),
            Err(_) => (HandleState::RolledBack, None),
        };
        let described = {
            let mut handle_registry = self.handle_registry();
            let described = handle_registry
                .open_for(id, principal)
                .map(|open| open.handle.describe());
            if handle_registry.open.remove(id).is_some() {
                Self::note_closed(
                    &mut handle_registry.closed,
                    id.to_owned(),
                    ClosedHandle::new(settled, None, lost_commit),
                );
            }
            described
        };
        drop(held);
        self.drop_idle_lanes();
        outcome?;
        Ok(HandleStatus {
            state,
            expires_in_seconds: 0,
            ..described?
        })
    }

    pub async fn savepoint(&self, id: &str, principal: &str, name: &str) -> Result<HandleStatus> {
        let statement = format!("SAVEPOINT {}", crate::render::quote_identifier(name));
        self.on_handle(id, principal, &statement, |handle| {
            handle.savepoints.push(name.to_owned());
        })
        .await
    }

    pub async fn rollback_to(&self, id: &str, principal: &str, name: &str) -> Result<HandleStatus> {
        check_savepoint(
            &self.handle_registry().open_for(id, principal)?.handle,
            id,
            name,
        )?;
        let statement = format!(
            "ROLLBACK TO SAVEPOINT {}",
            crate::render::quote_identifier(name)
        );
        self.on_handle(id, principal, &statement, |handle| {
            truncate_savepoints(handle, name);
        })
        .await
    }

    async fn on_handle(
        &self,
        id: &str,
        principal: &str,
        statement: &str,
        update: impl FnOnce(&mut WriteHandle),
    ) -> Result<HandleStatus> {
        let held = self.handle_lane(id, principal).await?;
        let session = held.session()?;
        let _tracked = self.track(session)?;
        session
            .client
            .batch_execute(statement)
            .await
            .map_err(|error| describe_sqlstate(&error))?;
        let mut handle_registry = self.handle_registry();
        let handle = &mut handle_registry.open_for(id, principal)?.handle;
        update(handle);
        handle.touch(self.settings.limits.handle_expiry.value, None);
        Ok(handle.describe())
    }

    pub async fn run_write(
        &self,
        sql: &str,
        caps: Caps,
        principal: &str,
        handle: Option<&str>,
        is_outside_transaction: bool,
    ) -> Result<ResultSet> {
        self.run_write_with(sql, caps, principal, handle, is_outside_transaction, None)
            .await
    }

    pub fn run_write_with<'a>(
        &'a self,
        sql: &'a str,
        caps: Caps,
        principal: &'a str,
        handle: Option<&'a str>,
        is_outside_transaction: bool,
        timeout: Option<Duration>,
    ) -> futures_util::future::BoxFuture<'a, Result<ResultSet>> {
        Box::pin(self.run_write_reporting_pid(
            sql,
            caps,
            principal,
            handle,
            is_outside_transaction,
            timeout,
            None,
        ))
    }

    async fn run_in_handle(
        &self,
        id: &str,
        principal: &str,
        sql: &str,
        caps: Caps,
        timeout: Option<Duration>,
        backend_pid: Option<&std::sync::atomic::AtomicI32>,
    ) -> Result<ResultSet> {
        let held = self.handle_lane(id, principal).await?;
        let is_opened_by_tool = self.is_opened_by_tool(id);
        let session = held.session()?;
        let _tracked = self.enter_write(held.view()?, sql, true).await?;
        self.remember_a_notification(id, sql);
        report_backend_pid(&session.client, backend_pid).await;
        let call = timeout.map(|per_call| (Instant::now(), per_call));
        let mut statement = timed(session, self.timeout_plan(timeout), true, || {
            guarded_statement(&session.client, sql, caps)
        })
        .await;
        self.note_session_locks(session, sql, &mut statement).await;
        self.note_statement(&held, id, principal, statement.is_ok(), call);
        match statement {
            Err(error) if held.is_lost() => Err(lost_handle(id, is_opened_by_tool, Some(&error))),
            settled => settled,
        }
    }

    fn pending_notifications(&self, id: &str) -> Notifications {
        let may_have_notified = self
            .handle_registry()
            .open
            .get(id)
            .is_some_and(|open| open.handle.may_have_notified);
        if may_have_notified {
            Notifications::Possible
        } else {
            Notifications::None
        }
    }

    fn remember_a_notification(&self, id: &str, sql: &str) {
        if Notifications::of(sql) == Notifications::Possible
            && let Some(open) = self.handle_registry().open.get_mut(id)
        {
            open.handle.may_have_notified = true;
        }
    }

    fn is_opened_by_tool(&self, id: &str) -> bool {
        self.handle_registry()
            .open
            .get(id)
            .is_some_and(|open| open.handle.is_opened_by_tool)
    }

    pub async fn read_in_handle(
        &self,
        id: &str,
        principal: &str,
        sql: &str,
        caps: Caps,
    ) -> Result<ResultSet> {
        let held = self.handle_lane(id, principal).await?;
        let is_opened_by_tool = self.is_opened_by_tool(id);
        let session = held.session()?;
        let _tracked = self.enter_handle(session).await?;
        let client = &session.client;
        client
            .batch_execute(&format!(
                "SAVEPOINT {SAVEPOINT_NAME}; SET LOCAL transaction_read_only = on"
            ))
            .await
            .map_err(|error| describe_sqlstate(&error))?;
        let rows = statement_in_block(client, sql, caps).await;
        rollback_savepoint(client).await;
        self.note_statement(&held, id, principal, false, None);
        match rows {
            Err(error) if held.is_lost() => Err(lost_handle(id, is_opened_by_tool, Some(&error))),
            settled => settled,
        }
    }

    fn note_statement(
        &self,
        held: &HeldLane<'_>,
        id: &str,
        principal: &str,
        has_run: bool,
        call: Option<(Instant, Duration)>,
    ) {
        if held.is_lost() {
            self.lose_handle(id);
            return;
        }
        if let Ok(open) = self.handle_registry().open_for(id, principal) {
            open.handle.statement_count += u64::from(has_run);
            open.handle
                .touch(self.settings.limits.handle_expiry.value, call);
        }
    }

    pub async fn run_write_reporting_pid(
        &self,
        sql: &str,
        caps: Caps,
        principal: &str,
        handle: Option<&str>,
        is_outside_transaction: bool,
        timeout: Option<Duration>,
        backend_pid: Option<&std::sync::atomic::AtomicI32>,
    ) -> Result<ResultSet> {
        if let Some(id) = handle {
            if is_outside_transaction {
                return Err(Error::StatementRefused { file: None,
                    rule: "this statement cannot run inside a transaction block; commit or roll back the transaction, then send it without `transaction`".to_owned(),
                    mode: self.settings.mode.value.to_string(),
                });
            }
            return self
                .run_in_handle(id, principal, sql, caps, timeout, backend_pid)
                .await;
        }
        let owner = LockOwner::of_the_call(principal);
        let mut held = self.write_lane(&owner, sql).await?;
        let session = held.session()?;
        let _tracked = self.enter_write(held.view()?, sql, false).await?;
        report_backend_pid(&session.client, backend_pid).await;
        let outcome = autocommit(
            session,
            self.commit_probe(),
            self.transaction_prefix().as_deref(),
            self.timeout_plan(timeout),
            is_outside_transaction,
            sql,
            caps,
        )
        .await;
        self.leave_write(&mut held, &owner, sql).await;
        outcome
    }

    pub async fn copy_in(
        &self,
        sql: &str,
        payload: &[u8],
        principal: &str,
        handle: Option<&str>,
        timeout: Option<Duration>,
    ) -> Result<u64> {
        let owner = LockOwner::of_the_call(principal);
        let mut held = match handle {
            Some(id) => self.handle_lane(id, principal).await?,
            None => self.write_lane(&owner, sql).await?,
        };
        let session = held.session()?;
        let _tracked = self
            .enter_write(held.view()?, sql, handle.is_some())
            .await?;
        let call = timeout.map(|per_call| (Instant::now(), per_call));
        let prefix = self.transaction_prefix();
        let plan = self.timeout_plan(timeout);
        let copied_rows = timed(session, plan, handle.is_some(), || {
            copy_in_on(
                &session.client,
                self.commit_probe(),
                prefix.as_deref(),
                handle.is_some(),
                sql,
                payload,
            )
        })
        .await;
        match handle {
            Some(id) => self.note_statement(&held, id, principal, copied_rows.is_ok(), call),
            None => self.leave_write(&mut held, &owner, sql).await,
        }
        copied_rows
    }

    pub async fn copy_out(&self, sql: &str, byte_cap: usize) -> Result<(Vec<u8>, bool)> {
        let mut held = self.read_lane().await?;
        let _tracked = self.enter(held.view()?).await?;
        let prefix = self.transaction_prefix();
        let copied = copy_out_on_lane(held.lane()?, prefix.as_deref(), sql, byte_cap).await;
        self.leave(&held, sql).await;
        copied
    }

    pub async fn run_and_rollback(&self, sql: &str, caps: Caps) -> Result<ResultSet> {
        let held = self.unbound_lane().await?;
        let _tracked = self.enter(held.view()?).await?;
        let session = held.session()?;
        let outcome = run_then_rollback(
            &session.client,
            self.transaction_prefix().as_deref(),
            sql,
            caps,
        )
        .await;
        self.leave(&held, sql).await;
        outcome
    }

    pub async fn release_everything(&self) -> Result<()> {
        let mut failure = None;
        let released =
            futures_util::future::join_all(self.all_lanes().into_iter().map(|shared_lane| async {
                let mut held = self.wait_for(shared_lane).await;
                self.release_lane(&mut held).await
            }))
            .await;
        for outcome in released {
            if let Err(error) = outcome {
                failure.get_or_insert(error);
            }
        }
        *self.shared.progress.lock().await = None;
        if let Some(pool) = &self.shared.pool {
            pool.close();
        }
        failure.map_or(Ok(()), Err)
    }

    async fn release_lane(&self, held: &mut HeldLane<'_>) -> Result<()> {
        let shared_lane = held.shared_lane();
        let handle = self
            .handle_registry()
            .open
            .iter()
            .find(|(_, open)| Arc::ptr_eq(&open.shared_lane, &shared_lane))
            .map(|(id, _)| id.clone());
        let is_lost = held.is_lost();
        if let Some(id) = handle {
            if !is_lost {
                let _ = end_block(held.session()?).await;
            }
            self.end_handle(
                &mut self.handle_registry(),
                &id,
                HandleState::RolledBack,
                Some(EndReason::Shutdown),
            );
        }
        let Ok(lane) = held.lane() else {
            return Ok(());
        };
        if is_lost {
            lane.forget_state();
            return Ok(());
        }
        let keeps_locks = lane.keeps_locks;
        let rolled_back = rollback_all(lane).await;
        if keeps_locks {
            held.close();
        }
        rolled_back
    }
}

async fn send_cancel(cancellers: Vec<crate::connect::Canceller>) -> Result<()> {
    let sent = cancellers.iter().map(crate::connect::Canceller::cancel);
    futures_util::future::join_all(sent)
        .await
        .into_iter()
        .collect()
}

async fn end_block(session: &Session) -> Result<()> {
    let client = &session.client;
    let Err(first) = client.batch_execute("ROLLBACK").await else {
        return Ok(());
    };
    if client.is_closed() || client.batch_execute("ROLLBACK").await.is_ok() {
        return Ok(());
    }
    session.close();
    Err(describe_sqlstate(&first))
}

const IDENTITY_SQL: &str = "SELECT system_identifier::text FROM pg_catalog.pg_control_system()";

async fn identity_from(client: &tokio_postgres::Client) -> Option<String> {
    match client.query_typed(IDENTITY_SQL, &[]).await {
        Ok(rows) => rows.first()?.try_get(0).ok(),
        Err(error) => {
            tracing::debug!(%error, "the server does not say which one it is");
            None
        }
    }
}

async fn connect_to_fallback_database(settings: &Settings, hints: &Hints) -> Option<Session> {
    for database in FALLBACK_DATABASES {
        let Ok(fallback_settings) = settings.for_database(database) else {
            continue;
        };
        let opened = Connector::new(Arc::new(fallback_settings))
            .with_ssh_hints(hints.clone())
            .connect()
            .await;
        match opened {
            Ok(session) => return Some(session),
            Err(error) => tracing::debug!(%error, database, "no connection beside the database"),
        }
    }
    None
}

pub const FALLBACK_DATABASES: [&str; 2] = ["postgres", "template1"];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Readiness {
    Ready,
    Busy,
    Absent,
    Unreachable,
}

fn describe_unopened(error: Error, database: &str, role: &str) -> Error {
    let Error::ConnectFailed { source, .. } = &error else {
        return error;
    };
    let Some(refusal) = source
        .downcast_ref::<tokio_postgres::Error>()
        .and_then(tokio_postgres::Error::as_db_error)
    else {
        return error;
    };
    match refusal.code().code() {
        "3D000" => Error::ArgumentInvalid {
            argument: "database".to_owned(),
            detail: format!("this server has no database `{database}`"),
        },
        "42501" => Error::PrivilegeMissing {
            role: role.to_owned(),
            privilege: format!("CONNECT on the database `{database}`"),
            statement: format!(
                "GRANT CONNECT ON DATABASE {} TO {}",
                crate::render::quote_identifier(database),
                crate::render::quote_identifier(role)
            ),
        },
        code => Error::SqlFailed {
            sqlstate: Some(code.to_owned()),
            message: crate::shape::sanitize(refusal.message()),
        },
    }
}

const FUNCTIONS_WITHOUT_A_TRACE: [&str; 40] = [
    "abs",
    "array_agg",
    "array_length",
    "avg",
    "ceil",
    "concat",
    "count",
    "current_setting",
    "date_trunc",
    "dense_rank",
    "floor",
    "format",
    "format_type",
    "generate_series",
    "json_agg",
    "json_build_object",
    "jsonb_agg",
    "jsonb_build_object",
    "lag",
    "lead",
    "left",
    "length",
    "lower",
    "max",
    "md5",
    "min",
    "now",
    "pg_get_expr",
    "pg_size_pretty",
    "pg_total_relation_size",
    "quote_ident",
    "rank",
    "replace",
    "round",
    "row_number",
    "string_agg",
    "sum",
    "to_char",
    "unnest",
    "upper",
];

fn may_change_the_session(sql: &str) -> bool {
    use pg_query::protobuf::Token;
    let Ok(scanned) = pg_query::scan(sql) else {
        return true;
    };
    let text = |token: &pg_query::protobuf::ScanToken| {
        let (start, end) = (
            usize::try_from(token.start).ok()?,
            usize::try_from(token.end).ok()?,
        );
        sql.get(start..end)
    };
    let does_call = |pair: &[pg_query::protobuf::ScanToken]| {
        let [name, bracket] = pair else {
            return false;
        };
        name.token() == Token::Ident
            && bracket.token() == Token::Ascii40
            && !text(name).is_some_and(|name| {
                FUNCTIONS_WITHOUT_A_TRACE
                    .iter()
                    .any(|known| name.eq_ignore_ascii_case(known))
            })
    };
    scanned.tokens.iter().any(|token| {
        matches!(
            token.token(),
            Token::Do | Token::Call | Token::Refresh | Token::Listen
        )
    }) || scanned.tokens.windows(2).any(does_call)
}

fn begin_statement(transaction_prefix: Option<&str>) -> String {
    match transaction_prefix {
        Some(transaction_prefix) => format!("BEGIN; {transaction_prefix}"),
        None => "BEGIN".to_owned(),
    }
}

async fn report_backend_pid(
    client: &tokio_postgres::Client,
    backend_pid: Option<&std::sync::atomic::AtomicI32>,
) {
    let Some(slot) = backend_pid else {
        return;
    };
    match query_backend_pid(client).await {
        Ok(pid) => slot.store(pid, std::sync::atomic::Ordering::Relaxed),
        Err(error) => tracing::debug!(%error, "the backend pid could not be read"),
    }
}

async fn query_backend_pid(client: &tokio_postgres::Client) -> Result<i32> {
    let rows = query_rows(client, "SELECT pg_catalog.pg_backend_pid()", &[]).await?;
    rows.first()
        .map(|row| row.try_get::<_, i32>(0))
        .transpose()
        .map_err(|error| describe_sqlstate(&error))?
        .ok_or_else(|| Error::ProtocolFailed {
            detail: "the backend pid could not be read".to_owned(),
        })
}

const TRANSACTION_ID_SQL: &str = "SELECT pg_catalog.pg_current_xact_id_if_assigned()::text";
const CERTAIN_TRANSACTION_ID_SQL: &str = "SELECT CASE WHEN pg_catalog.pg_is_in_recovery() THEN NULL ELSE pg_catalog.pg_current_xact_id()::text END";
const LOST_COMMIT_CHECKS: usize = 10;
const LOST_COMMIT_WAIT: Duration = Duration::from_millis(250);
const LOST_COMMIT_RECONNECT: Duration = Duration::from_secs(5);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Notifications {
    None,
    Possible,
}

impl Notifications {
    fn of(sql: &str) -> Self {
        let only_reads = crate::classify::classify(sql).is_ok_and(|classification| {
            classification.class == crate::classify::StatementClass::Read
                && classification.functions.is_empty()
        });
        if only_reads {
            Self::None
        } else {
            Self::Possible
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum CommitResult {
    Committed,
    NeverSent,
    RolledBack { transaction: String },
    Unknown { transaction: Option<String> },
}

impl CommitResult {
    fn unknown_error(transaction: Option<String>) -> Error {
        Error::CommitOutcomeUnknown {
            operation: transaction.map_or_else(
                || "COMMIT".to_owned(),
                |transaction| format!("COMMIT of transaction {transaction}"),
            ),
        }
    }
}

fn connection_lost(client: &tokio_postgres::Client, error: &tokio_postgres::Error) -> bool {
    match error.as_db_error() {
        Some(db) => matches!(
            db.parsed_severity(),
            Some(tokio_postgres::error::Severity::Fatal | tokio_postgres::error::Severity::Panic)
        ),
        None => client.is_closed() || error.is_closed(),
    }
}

async fn commit_checked(
    client: &tokio_postgres::Client,
    probe: Option<&Connector>,
    notifications: Notifications,
) -> Result<CommitResult> {
    let check = match (probe, notifications) {
        (None, _) => "SELECT 1",
        (Some(_), Notifications::None) => TRANSACTION_ID_SQL,
        (Some(_), Notifications::Possible) => CERTAIN_TRANSACTION_ID_SQL,
    };
    let transaction = match client.simple_query(check).await {
        Ok(messages) => messages.into_iter().find_map(|message| match message {
            SimpleQueryMessage::Row(row) => row.get(0).map(str::to_owned),
            _ => None,
        }),
        Err(error) if connection_lost(client, &error) => return Ok(CommitResult::NeverSent),
        Err(error) => return Err(describe_sqlstate(&error)),
    };
    let failure = match client.batch_execute("COMMIT").await {
        Ok(()) => return Ok(CommitResult::Committed),
        Err(error) => error,
    };
    if !connection_lost(client, &failure) {
        return Err(describe_sqlstate(&failure));
    }
    Ok(match (probe, transaction) {
        (Some(connector), Some(transaction)) => lost_commit_outcome(connector, transaction).await,
        (Some(_), None) => CommitResult::Committed,
        (None, _) => CommitResult::Unknown { transaction: None },
    })
}

async fn lost_commit_outcome(connector: &Connector, transaction: String) -> CommitResult {
    let started = Instant::now();
    let session = loop {
        match Box::pin(connector.connect()).await {
            Ok(session) => break session,
            Err(error) if started.elapsed() < LOST_COMMIT_RECONNECT => {
                tracing::debug!(%error, transaction, "the server cannot be asked about the commit yet");
                tokio::time::sleep(LOST_COMMIT_WAIT).await;
            }
            Err(error) => {
                tracing::warn!(%error, transaction, "the commit outcome could not be checked");
                return CommitResult::Unknown {
                    transaction: Some(transaction),
                };
            }
        }
    };
    for _ in 0..LOST_COMMIT_CHECKS {
        let status = session
            .client
            .query_one(
                "SELECT pg_catalog.pg_xact_status($1::text::xid8)::text",
                &[&transaction],
            )
            .await
            .map(|row| row.try_get::<_, Option<String>>(0).ok().flatten());
        match status.as_ref().map(Option::as_deref) {
            Ok(Some("committed")) => {
                tracing::warn!(
                    transaction,
                    "the connection closed during COMMIT, and the server reports the transaction committed"
                );
                return CommitResult::Committed;
            }
            Ok(Some("aborted")) => return CommitResult::RolledBack { transaction },
            Ok(_) => tokio::time::sleep(LOST_COMMIT_WAIT).await,
            Err(error) => {
                tracing::warn!(%error, transaction, "the commit outcome could not be checked");
                break;
            }
        }
    }
    CommitResult::Unknown {
        transaction: Some(transaction),
    }
}

async fn commit_block(
    session: &Session,
    probe: Option<&Connector>,
    notifications: Notifications,
    id: &str,
    is_opened_by_tool: bool,
) -> Result<()> {
    let rolled_back = |state: String| Error::HandleState {
        handle: id.to_owned(),
        state,
        trouble: if is_opened_by_tool {
            HandleTrouble::ChangeLost
        } else {
            HandleTrouble::Ended
        },
    };
    match commit_checked(&session.client, probe, notifications).await {
        Ok(CommitResult::Committed) => Ok(()),
        Ok(CommitResult::NeverSent) => Err(rolled_back(
            "rolled back: the connection closed before COMMIT was sent, so nothing was committed"
                .to_owned(),
        )),
        Ok(CommitResult::RolledBack { transaction }) => Err(rolled_back(format!(
            "rolled back: the connection closed during COMMIT and the server aborted transaction {transaction}, so nothing was committed"
        ))),
        Ok(CommitResult::Unknown { transaction }) => Err(CommitResult::unknown_error(transaction)),
        Err(error) => {
            let _ = end_block(session).await;
            if block_aborted(&error) {
                return Err(rolled_back(
                    "aborted by a failed statement; it was rolled back and nothing was committed"
                        .to_owned(),
                ));
            }
            Err(error)
        }
    }
}

fn check_savepoint(handle: &WriteHandle, id: &str, name: &str) -> Result<()> {
    if handle.savepoints.iter().any(|known| known == name) {
        return Ok(());
    }
    Err(Error::HandleState {
        handle: id.to_owned(),
        state: format!("holding no savepoint named `{name}`"),
        trouble: HandleTrouble::NoSavepoint,
    })
}

fn truncate_savepoints(handle: &mut WriteHandle, name: &str) {
    if let Some(position) = handle.savepoints.iter().rposition(|known| known == name) {
        handle.savepoints.truncate(position + 1);
    }
}

fn check_cursor_owner(lane: &Lane, id: &str, principal: &str) -> Result<()> {
    match lane.cursors.get(id) {
        Some(cursor) if cursor.principal == principal => Ok(()),
        Some(_) => Err(owned_by_another(id)),
        None => Err(unknown_cursor(id)),
    }
}

async fn catalog_on_lane(
    lane: &mut Lane,
    transaction_prefix: Option<&str>,
    sql: &str,
    params: &[&dyn CatalogParam],
) -> Result<Vec<tokio_postgres::Row>> {
    if transaction_prefix.is_none() {
        if lane.is_in_read_transaction {
            let client = lane.connection.client();
            let outcome = guarded(client, || query_rows(client, sql, params)).await;
            settle_lane(lane, &outcome).await;
            return outcome;
        }
        return query_rows(lane.connection.client(), sql, params).await;
    }
    sweep_expired(lane).await?;
    begin_read(lane, transaction_prefix).await?;
    let client = lane.connection.client();
    let outcome = guarded(client, || query_rows(client, sql, params)).await;
    settle_lane(lane, &outcome).await;
    outcome
}

const DROPPED_DATABASE_REPEATS: usize = 5;

fn met_a_dropped_database<T>(answered: &Result<T>) -> bool {
    matches!(
        answered,
        Err(Error::SqlFailed { sqlstate: Some(code), message })
            if code == "42704" && message.starts_with("database with OID")
    )
}

fn block_aborted(error: &Error) -> bool {
    matches!(error, Error::SqlFailed { sqlstate: Some(code), .. } if code == "25P02")
}

async fn settle_lane<T>(lane: &mut Lane, outcome: &Result<T>) {
    if lane.connection.client().is_closed() {
        lane.forget_state();
        return;
    }
    match outcome {
        Ok(_) => {
            if let Err(error) = finish_if_idle(lane).await {
                tracing::debug!(%error, "the read transaction could not be finished");
            }
        }
        Err(error) if block_aborted(error) => {
            let _ = rollback_all(lane).await;
        }
        Err(_) => {
            let _ = finish_if_idle(lane).await;
        }
    }
}

async fn guarded<T, F, Fut>(client: &tokio_postgres::Client, run: F) -> Result<T>
where
    F: FnOnce() -> Fut,
    Fut: Future<Output = Result<T>>,
{
    client
        .batch_execute(&format!("SAVEPOINT {SAVEPOINT_NAME}"))
        .await
        .map_err(|error| describe_sqlstate(&error))?;
    match run().await {
        Ok(value) => {
            client
                .batch_execute(&format!("RELEASE SAVEPOINT {SAVEPOINT_NAME}"))
                .await
                .map_err(|error| describe_sqlstate(&error))?;
            Ok(value)
        }
        Err(error) => {
            rollback_savepoint(client).await;
            Err(error)
        }
    }
}

async fn autocommit(
    session: &Session,
    probe: Option<&Connector>,
    transaction_prefix: Option<&str>,
    plan: TimeoutPlan,
    is_outside_transaction: bool,
    sql: &str,
    caps: Caps,
) -> Result<ResultSet> {
    let client = &session.client;
    let Some(transaction_prefix) = transaction_prefix.filter(|_| !is_outside_transaction) else {
        return timed(session, plan, false, || async {
            run_statement(client, sql, caps)
                .await
                .map_err(|error| settling_error(client, &error))
        })
        .await;
    };
    client
        .batch_execute(&format!("BEGIN; {transaction_prefix}"))
        .await
        .map_err(|error| describe_sqlstate(&error))?;
    let statement = timed(session, plan, true, || {
        statement_in_block(client, sql, caps)
    })
    .await;
    settle_transaction(client, probe, Notifications::of(sql), statement.is_ok()).await?;
    statement
}

async fn settle_transaction(
    client: &tokio_postgres::Client,
    probe: Option<&Connector>,
    notifications: Notifications,
    should_commit: bool,
) -> Result<()> {
    if !should_commit {
        if !client.is_closed()
            && let Err(error) = client.batch_execute("ROLLBACK").await
        {
            tracing::debug!(%error, "the rollback after a failed statement did not complete");
        }
        return Ok(());
    }
    match commit_checked(client, probe, notifications).await? {
        CommitResult::Committed => Ok(()),
        CommitResult::NeverSent => Err(Error::ProtocolFailed {
            detail: "the connection closed before COMMIT was sent, so the statement was rolled back and nothing was committed".to_owned(),
        }),
        CommitResult::RolledBack { transaction } => Err(Error::ProtocolFailed {
            detail: format!(
                "the connection closed during COMMIT and the server rolled back transaction {transaction}, so nothing was committed"
            ),
        }),
        CommitResult::Unknown { transaction } => Err(CommitResult::unknown_error(transaction)),
    }
}

async fn copy_in_on(
    client: &tokio_postgres::Client,
    probe: Option<&Connector>,
    transaction_prefix: Option<&str>,
    is_inside_handle: bool,
    sql: &str,
    payload: &[u8],
) -> Result<u64> {
    let wrap = transaction_prefix.filter(|_| !is_inside_handle);
    if let Some(transaction_prefix) = wrap {
        client
            .batch_execute(&format!("BEGIN; {transaction_prefix}"))
            .await
            .map_err(|error| describe_sqlstate(&error))?;
    }
    if is_inside_handle {
        client
            .batch_execute(&format!("SAVEPOINT {SAVEPOINT_NAME}"))
            .await
            .map_err(|error| describe_sqlstate(&error))?;
    }
    let commits_on_its_own = !is_inside_handle && wrap.is_none();
    let copy = async {
        let sink = client.copy_in(sql).await?;
        let mut sink = std::pin::pin!(sink);
        sink.send(bytes::Bytes::copy_from_slice(payload)).await?;
        sink.finish().await
    }
    .await
    .map_err(|error| {
        if commits_on_its_own {
            settling_error(client, &error)
        } else {
            describe_sqlstate(&error)
        }
    });
    if is_inside_handle {
        if copy.is_ok() {
            client
                .batch_execute(&format!("RELEASE SAVEPOINT {SAVEPOINT_NAME}"))
                .await
                .map_err(|error| describe_sqlstate(&error))?;
        } else {
            rollback_savepoint(client).await;
        }
    }
    if wrap.is_some() {
        settle_transaction(client, probe, Notifications::of(sql), copy.is_ok()).await?;
    }
    copy
}

async fn copy_out_on_lane(
    lane: &mut Lane,
    transaction_prefix: Option<&str>,
    sql: &str,
    byte_cap: usize,
) -> Result<(Vec<u8>, bool)> {
    sweep_expired(lane).await?;
    begin_read(lane, transaction_prefix).await?;
    let session = lane.connection.session();
    let outcome = guarded(&session.client, || async {
        let stream = session
            .client
            .copy_out(sql)
            .await
            .map_err(|error| describe_sqlstate(&error))?;
        let mut stream = std::pin::pin!(stream);
        let mut buffer = Vec::new();
        let mut is_truncated = false;
        while let Some(chunk) = stream
            .try_next()
            .await
            .map_err(|error| describe_sqlstate(&error))?
        {
            if buffer.len() + chunk.len() > byte_cap {
                let room = byte_cap.saturating_sub(buffer.len());
                buffer.extend_from_slice(chunk.get(..room).unwrap_or_default());
                is_truncated = true;
                break;
            }
            buffer.extend_from_slice(&chunk);
        }
        if is_truncated {
            let _ = session.cancel_running_statement().await;
            while stream.try_next().await.ok().flatten().is_some() {}
        }
        Ok((buffer, is_truncated))
    })
    .await;
    settle_lane(lane, &outcome).await;
    outcome
}

async fn query_rows(
    client: &tokio_postgres::Client,
    sql: &str,
    params: &[&dyn CatalogParam],
) -> Result<Vec<tokio_postgres::Row>> {
    let typed = params
        .iter()
        .map(|parameter| (*parameter as &(dyn ToSql + Sync), parameter.pg_type()));
    let stream = client
        .query_typed_raw(sql, typed)
        .await
        .map_err(|error| describe_sqlstate(&error))?;
    let mut stream = std::pin::pin!(stream);
    let mut rows = Vec::new();
    while let Some(row) = stream
        .try_next()
        .await
        .map_err(|error| describe_sqlstate(&error))?
    {
        rows.push(row);
    }
    Ok(rows)
}

#[derive(Debug, Clone, Copy)]
struct CursorOwner<'a> {
    principal: &'a str,
    schema: &'a str,
}

async fn read_on_lane(
    lane: &mut Lane,
    transaction_prefix: Option<&str>,
    sql: &str,
    owner: Option<CursorOwner<'_>>,
    caps: Caps,
    expiry: Duration,
) -> Result<ResultSet> {
    sweep_expired(lane).await?;
    if owner.is_some() && lane.cursors.len() >= CURSOR_CAP {
        return Err(Error::HandleState {
            handle: CURSORS.to_owned(),
            state: format!(
                "at the cap of {CURSOR_CAP} open cursors on this connection; fetch one to the end, close it, or let it expire"
            ),
            trouble: HandleTrouble::CursorsOpen,
        });
    }
    begin_read(lane, transaction_prefix).await?;
    let outcome = match owner {
        Some(owner) => read_through_cursor(lane, sql, owner, caps, expiry).await,
        None => guarded_statement(lane.connection.client(), sql, caps)
            .await
            .map(|mut rows| {
                rows.rows_affected = None;
                rows
            }),
    };
    settle_lane(lane, &outcome).await;
    outcome
}

async fn fetch_on_lane(
    lane: &mut Lane,
    id: &str,
    caps: Caps,
    expiry: Duration,
) -> Result<ResultSet> {
    let Some(cursor) = lane.cursors.get_mut(id) else {
        return Err(unknown_cursor(id));
    };
    let name = cursor.name.clone();
    let columns = cursor.columns.clone();
    let estimate = cursor.estimate;
    let rows_before = cursor.rows_read;
    let mut pending_rows = std::mem::take(&mut cursor.pending_rows);
    let shared = lane.cursors.len() > 1;
    let client = lane.connection.client();
    let page = if shared {
        guarded(client, || {
            page_from_cursor(client, &name, &mut pending_rows, columns, caps)
        })
        .await
    } else {
        page_from_cursor(client, &name, &mut pending_rows, columns, caps).await
    };
    let (collector, has_more) = match page {
        Ok(page) => page,
        Err(error) if shared && !lane.connection.client().is_closed() => {
            close_cursor_now(lane, id).await?;
            return Err(error);
        }
        Err(error) => {
            if let Err(cleanup) = rollback_all(lane).await {
                tracing::debug!(error = %cleanup, "the read transaction could not be rolled back after a failed fetch");
            }
            return Err(error);
        }
    };
    if has_more {
        let page = collector
            .finish(Some(id.to_owned()), estimate)
            .starting_after(rows_before);
        if let Some(cursor) = lane.cursors.get_mut(id) {
            cursor.pending_rows = pending_rows;
            cursor.rows_read = rows_before.saturating_add(page.row_count as u64);
            cursor.expires_at = Instant::now() + expiry;
        }
        Ok(page)
    } else {
        close_cursor_now(lane, id).await?;
        finish_if_idle(lane).await?;
        Ok(collector.finish(None, estimate).starting_after(rows_before))
    }
}

async fn read_through_cursor(
    lane: &mut Lane,
    sql: &str,
    owner: CursorOwner<'_>,
    caps: Caps,
    expiry: Duration,
) -> Result<ResultSet> {
    let client = &lane.connection.client();
    client
        .batch_execute(&format!("SAVEPOINT {SAVEPOINT_NAME}"))
        .await
        .map_err(|error| describe_sqlstate(&error))?;
    let prepared = client.prepare(sql).await;
    let statement = match prepared {
        Ok(statement) => statement,
        Err(error) => {
            rollback_savepoint(client).await;
            return Err(describe_sqlstate(&error));
        }
    };
    let columns: Vec<Column> = statement
        .columns()
        .iter()
        .map(|column| Column {
            name: column.name().to_owned(),
            type_name: column.type_().name().to_owned(),
        })
        .collect();
    lane.next_cursor += 1;
    let name = format!("ownpg_cursor_{}", lane.next_cursor);
    let declared = client
        .batch_execute(&format!(
            "DECLARE {name} NO SCROLL CURSOR WITHOUT HOLD FOR {sql}"
        ))
        .await;
    if let Err(error) = declared {
        rollback_savepoint(client).await;
        return Err(describe_sqlstate(&error));
    }
    let mut pending_rows = VecDeque::new();
    let page = page_from_cursor(
        lane.connection.client(),
        &name,
        &mut pending_rows,
        columns.clone(),
        caps,
    )
    .await;
    let (collector, has_more) = match page {
        Ok(page) => page,
        Err(error) => {
            rollback_savepoint(client).await;
            return Err(error);
        }
    };
    client
        .batch_execute(&format!("RELEASE SAVEPOINT {SAVEPOINT_NAME}"))
        .await
        .map_err(|error| describe_sqlstate(&error))?;
    if has_more {
        let estimate = estimate_rows(client, sql).await;
        let id = new_handle_id();
        let page = collector
            .finish(Some(id.clone()), estimate)
            .starting_after(0);
        lane.cursors.insert(
            id.clone(),
            Cursor {
                name,
                sql: sql.to_owned(),
                schema: owner.schema.to_owned(),
                principal: owner.principal.to_owned(),
                columns,
                estimate,
                rows_read: page.row_count as u64,
                expires_at: Instant::now() + expiry,
                pending_rows,
            },
        );
        Ok(page)
    } else {
        client
            .batch_execute(&format!("CLOSE {name}"))
            .await
            .map_err(|error| describe_sqlstate(&error))?;
        Ok(collector.finish(None, None))
    }
}

fn new_handle_id() -> String {
    format!("{:016x}", rand::random::<u64>())
}

async fn begin_read(lane: &mut Lane, transaction_prefix: Option<&str>) -> Result<()> {
    if lane.is_in_read_transaction {
        return Ok(());
    }
    let statement = match transaction_prefix {
        Some(transaction_prefix) => {
            format!("BEGIN ISOLATION LEVEL READ COMMITTED READ ONLY; {transaction_prefix}")
        }
        None => "BEGIN ISOLATION LEVEL READ COMMITTED READ ONLY".to_owned(),
    };
    lane.connection
        .client()
        .batch_execute(&statement)
        .await
        .map_err(|error| describe_sqlstate(&error))?;
    lane.is_in_read_transaction = true;
    Ok(())
}

async fn rollback_savepoint(client: &tokio_postgres::Client) {
    let rolled_back = client
        .batch_execute(&format!(
            "ROLLBACK TO SAVEPOINT {SAVEPOINT_NAME}; RELEASE SAVEPOINT {SAVEPOINT_NAME}"
        ))
        .await;
    if let Err(error) = rolled_back {
        tracing::debug!(%error, "the savepoint could not be rolled back");
    }
}

async fn rollback_all(lane: &mut Lane) -> Result<()> {
    lane.cursors.clear();
    lane.next_cursor = 0;
    if lane.is_in_read_transaction {
        lane.is_in_read_transaction = false;
        lane.connection
            .client()
            .batch_execute("ROLLBACK")
            .await
            .map_err(|error| describe_sqlstate(&error))?;
    }
    Ok(())
}

async fn finish_if_idle(lane: &mut Lane) -> Result<()> {
    if lane.cursors.is_empty() && lane.is_in_read_transaction {
        rollback_all(lane).await?;
    }
    Ok(())
}

async fn close_cursor_now(lane: &mut Lane, id: &str) -> Result<()> {
    if let Some(cursor) = lane.cursors.remove(id) {
        let closed = lane
            .connection
            .client()
            .batch_execute(&format!("CLOSE {}", cursor.name))
            .await;
        if let Err(error) = closed {
            tracing::debug!(%error, "the cursor was already gone");
        }
    }
    Ok(())
}

async fn sweep_expired(lane: &mut Lane) -> Result<usize> {
    let now = Instant::now();
    let expired_ids: Vec<String> = lane
        .cursors
        .iter()
        .filter(|(_, cursor)| cursor.expires_at <= now)
        .map(|(id, _)| id.clone())
        .collect();
    let expired_count = expired_ids.len();
    for id in expired_ids {
        close_cursor_now(lane, &id).await?;
    }
    Ok(expired_count)
}

async fn fetch_rows(
    client: &tokio_postgres::Client,
    cursor: &str,
    row_count: usize,
) -> Result<Vec<SimpleQueryMessage>> {
    client
        .simple_query(&format!("FETCH FORWARD {row_count} FROM {cursor}"))
        .await
        .map_err(|error| describe_sqlstate(&error))
}

pub(crate) const SIMPLE_QUERY_TYPE: &str = "unknown";

struct MessageShaper {
    caps: Caps,
    columns: Vec<Column>,
    collector: Option<Collector>,
    affected: Option<u64>,
    has_truncated_rows: bool,
}

impl MessageShaper {
    const fn new(caps: Caps) -> Self {
        Self {
            caps,
            columns: Vec::new(),
            collector: None,
            affected: None,
            has_truncated_rows: false,
        }
    }

    fn push(&mut self, message: SimpleQueryMessage) {
        match message {
            SimpleQueryMessage::RowDescription(description) => {
                self.columns = description
                    .iter()
                    .map(|column| Column {
                        name: column.name().to_owned(),
                        type_name: SIMPLE_QUERY_TYPE.to_owned(),
                    })
                    .collect();
                self.collector = Some(Collector::new(self.columns.clone()));
            }
            SimpleQueryMessage::Row(row) => {
                let cells: Vec<Option<String>> = (0..row.len())
                    .map(|index| row.get(index).map(str::to_owned))
                    .collect();
                let columns = &self.columns;
                let target = self
                    .collector
                    .get_or_insert_with(|| Collector::new(columns.clone()));
                if !target.push(self.caps, cells) {
                    self.has_truncated_rows = true;
                }
            }
            SimpleQueryMessage::CommandComplete(count) => self.affected = Some(count),
            _ => {}
        }
    }

    fn finish(self) -> ResultSet {
        let mut result_set = self
            .collector
            .unwrap_or_else(|| Collector::new(Vec::new()))
            .finish(None, None);
        if self.has_truncated_rows {
            result_set.truncated = true;
        }
        result_set.rows_affected = self.affected;
        result_set
    }
}

pub(crate) fn collect_messages(messages: Vec<SimpleQueryMessage>, caps: Caps) -> ResultSet {
    let mut shaper = MessageShaper::new(caps);
    for message in messages {
        shaper.push(message);
    }
    shaper.finish()
}

async fn collect_stream(
    stream: tokio_postgres::SimpleQueryStream,
    caps: Caps,
) -> std::result::Result<ResultSet, tokio_postgres::Error> {
    let mut stream = std::pin::pin!(stream);
    let mut shaper = MessageShaper::new(caps);
    while let Some(message) = stream.try_next().await? {
        shaper.push(message);
    }
    Ok(shaper.finish())
}

async fn guarded_statement(
    client: &tokio_postgres::Client,
    sql: &str,
    caps: Caps,
) -> Result<ResultSet> {
    guarded(client, || statement_in_block(client, sql, caps)).await
}

const TIMEOUT_HEADROOM: Duration = Duration::from_secs(5);

#[derive(Debug, Clone, Copy)]
struct TimeoutPlan {
    per_call: Option<Duration>,
    transaction_timeout: Option<Duration>,
    is_behind_pooler: bool,
}

impl TimeoutPlan {
    fn raise_statements(self, per_call: Duration, keyword: &str) -> Vec<String> {
        let mut statements = vec![format!(
            "{keyword} statement_timeout = '{}ms'",
            per_call.as_millis()
        )];
        if let Some(configured) = self
            .transaction_timeout
            .filter(|timeout| !timeout.is_zero())
        {
            let raised = configured.max(per_call.saturating_add(TIMEOUT_HEADROOM));
            statements.push(format!("{keyword} transaction_timeout = 0"));
            statements.push(format!(
                "{keyword} transaction_timeout = '{}ms'",
                raised.as_millis()
            ));
        }
        statements
    }

    fn restore_statements(self) -> Vec<String> {
        let mut statements = vec!["RESET statement_timeout".to_owned()];
        if let Some(configured) = self.transaction_timeout {
            statements.push(format!(
                "SET transaction_timeout = '{}ms'",
                configured.as_millis()
            ));
        }
        statements
    }
}

async fn timed<T, F, Fut>(
    session: &Session,
    plan: TimeoutPlan,
    is_inside_transaction: bool,
    run: F,
) -> Result<T>
where
    F: FnOnce() -> Fut,
    Fut: Future<Output = Result<T>>,
{
    let Some(per_call) = plan.per_call else {
        return run().await;
    };
    let client = &session.client;
    if plan.is_behind_pooler && !is_inside_transaction {
        return cancel_after(session, per_call, run()).await;
    }
    let keyword = if is_inside_transaction {
        "SET LOCAL"
    } else {
        "SET"
    };
    client
        .batch_execute(&plan.raise_statements(per_call, keyword).join("; "))
        .await
        .map_err(|error| describe_sqlstate(&error))?;
    let statement = run().await;
    if !is_inside_transaction && !client.is_closed() {
        let restored = client
            .batch_execute(&plan.restore_statements().join("; "))
            .await;
        if let Err(error) = restored {
            tracing::warn!(%error, "the session timeouts could not be restored");
        }
    }
    statement
}

async fn cancel_after<T, Fut>(session: &Session, limit: Duration, run: Fut) -> Result<T>
where
    Fut: Future<Output = Result<T>>,
{
    let mut run = std::pin::pin!(run);
    tokio::select! {
        result = &mut run => result,
        () = tokio::time::sleep(limit) => {
            if let Err(error) = session.cancel_running_statement().await {
                tracing::warn!(%error, "the statement passed its timeout but the cancel request failed");
            }
            run.await
        }
    }
}

async fn run_statement(
    client: &tokio_postgres::Client,
    sql: &str,
    caps: Caps,
) -> std::result::Result<ResultSet, tokio_postgres::Error> {
    collect_stream(client.simple_query_raw(sql).await?, caps).await
}

async fn statement_in_block(
    client: &tokio_postgres::Client,
    sql: &str,
    caps: Caps,
) -> Result<ResultSet> {
    run_statement(client, sql, caps)
        .await
        .map_err(|error| describe_sqlstate(&error))
}

fn settling_error(client: &tokio_postgres::Client, error: &tokio_postgres::Error) -> Error {
    if connection_lost(client, error) {
        return Error::CommitOutcomeUnknown {
            operation: "a statement that commits on its own".to_owned(),
        };
    }
    describe_sqlstate(error)
}

async fn run_then_rollback(
    client: &tokio_postgres::Client,
    transaction_prefix: Option<&str>,
    sql: &str,
    caps: Caps,
) -> Result<ResultSet> {
    client
        .batch_execute(&begin_statement(transaction_prefix))
        .await
        .map_err(|error| describe_sqlstate(&error))?;
    let statement = guarded_statement(client, sql, caps).await;
    let rolled_back = client.batch_execute("ROLLBACK").await;
    if let Err(error) = rolled_back
        && !client.is_closed()
    {
        return Err(describe_sqlstate(&error));
    }
    statement
}

async fn page_from_cursor(
    client: &tokio_postgres::Client,
    cursor: &str,
    pending_rows: &mut VecDeque<Vec<Option<String>>>,
    columns: Vec<Column>,
    caps: Caps,
) -> Result<(Collector, bool)> {
    let wanted = caps.row_cap + 1;
    let mut is_exhausted = false;
    while pending_rows.len() < wanted && !is_exhausted {
        let requested = wanted - pending_rows.len();
        let batch = fetch_rows(client, cursor, requested).await?;
        let mut received = 0usize;
        for message in batch {
            if let SimpleQueryMessage::Row(row) = message {
                received += 1;
                pending_rows.push_back(
                    (0..row.len())
                        .map(|index| row.get(index).map(str::to_owned))
                        .collect(),
                );
            }
        }
        if received < requested {
            is_exhausted = true;
        }
    }
    let mut collector = Collector::new(columns);
    while collector.rows.len() < caps.row_cap {
        let Some(row) = pending_rows.pop_front() else {
            break;
        };
        if let Some(refused) = collector.offer(caps, row) {
            pending_rows.push_front(refused);
            break;
        }
    }
    let has_more = !pending_rows.is_empty();
    Ok((collector, has_more))
}

async fn estimate_rows(client: &tokio_postgres::Client, sql: &str) -> Option<i64> {
    let messages = guarded(client, || async {
        client
            .simple_query(&format!("EXPLAIN (FORMAT JSON) {sql}"))
            .await
            .map_err(|error| describe_sqlstate(&error))
    })
    .await
    .ok()?;
    let text: String = messages
        .into_iter()
        .filter_map(|message| match message {
            SimpleQueryMessage::Row(row) => row.get(0).map(str::to_owned),
            _ => None,
        })
        .collect();
    let plan: serde_json::Value = serde_json::from_str(&text).ok()?;
    plan.pointer("/0/Plan/Plan Rows")
        .and_then(serde_json::Value::as_f64)
        .map(|rows| rows.round() as i64)
}

const SWEEP_CEILING: Duration = Duration::from_secs(4);

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_feature_map_follows_the_documented_version_gates() {
        let fourteen = Features::from_version(140_000);
        assert!(!fourteen.supports_stat_io());
        assert!(!fourteen.supports_merge());
        assert!(!fourteen.supports_merge_returning());
        assert!(!fourteen.supports_returning_old_new());
        let fifteen = Features::from_version(150_000);
        assert!(fifteen.supports_merge());
        assert!(fifteen.supports_nulls_not_distinct());
        let seventeen = Features::from_version(170_000);
        assert!(seventeen.supports_stat_io());
        assert!(seventeen.supports_merge_returning());
        assert!(seventeen.supports_transaction_timeout());
        assert!(seventeen.supports_maintain_privilege());
        assert!(!fifteen.supports_maintain_privilege());
        assert!(!seventeen.supports_returning_old_new());
        let eighteen = Features::from_version(180_006);
        assert!(eighteen.supports_returning_old_new());
        assert!(eighteen.supports_not_enforced_constraints());
        assert!(eighteen.supports_without_overlaps());
        assert!(!eighteen.supports_repack());
        assert!(Features::from_version(190_000).supports_repack());
        assert_eq!(eighteen.as_map().len(), 13);
        for tested in SUPPORTED_MAJORS {
            assert!(
                Features::from_version(tested * 10_000)
                    .version_warning("x")
                    .is_none()
            );
        }
        assert!(
            Features::from_version(200_000)
                .version_warning("20.0")
                .is_some()
        );
        assert!(Features::from_version(130_000).reports_commit_status());
        assert!(!Features::from_version(120_022).reports_commit_status());
    }

    async fn client_whose_server_hangs_up_on_the_first_query() -> tokio_postgres::Client {
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
        let (client_side, mut server_side) = tokio::io::duplex(4096);
        tokio::spawn(async move {
            let length = server_side.read_u32().await.unwrap();
            let mut startup = vec![0_u8; length as usize - 4];
            server_side.read_exact(&mut startup).await.unwrap();
            server_side
                .write_all(b"R\0\0\0\x08\0\0\0\0Z\0\0\0\x05I")
                .await
                .unwrap();
            server_side.read_u8().await.unwrap();
        });
        let (client, connection) = tokio_postgres::Config::new()
            .user("tester")
            .connect_raw(client_side, tokio_postgres::NoTls)
            .await
            .unwrap();
        tokio::spawn(async move {
            let _ = connection.await;
        });
        client
    }

    #[tokio::test]
    async fn a_write_cut_off_by_a_lost_connection_has_an_unknown_outcome() {
        let caps = Caps {
            row_cap: 1,
            byte_cap: 1_024,
            cell_cap: 1_024,
        };
        let sql = "INSERT INTO app.orders VALUES (1)";
        let client = client_whose_server_hangs_up_on_the_first_query().await;
        let lost = run_statement(&client, sql, caps).await.unwrap_err();
        assert_eq!(
            settling_error(&client, &lost).id().as_str(),
            "commit.outcome_unknown"
        );
        let client = client_whose_server_hangs_up_on_the_first_query().await;
        let copied = copy_in_on(&client, None, None, false, "COPY t FROM STDIN", b"1\n").await;
        assert_eq!(copied.unwrap_err().id().as_str(), "commit.outcome_unknown");
        let client = client_whose_server_hangs_up_on_the_first_query().await;
        let inside = statement_in_block(&client, sql, caps).await.unwrap_err();
        assert_eq!(inside.id().as_str(), "sql.failed");
    }

    async fn live_connector() -> Option<(Connector, tempfile::TempDir)> {
        let (settings, directory) = live_settings()?;
        Some((Connector::new(settings), directory))
    }

    fn live_settings() -> Option<(Arc<Settings>, tempfile::TempDir)> {
        let dsn = std::env::var("OWNPG_TEST_DSN")
            .ok()
            .filter(|text| !text.trim().is_empty())?;
        let directory = tempfile::tempdir().unwrap();
        let env = crate::config::Environment::new(
            BTreeMap::from([("OWNPG_DSN".to_owned(), dsn)]),
            None,
            None,
        );
        let (settings, _) = crate::config::resolve(
            crate::config::FlagLayer::default(),
            crate::config::Sources {
                env: &env,
                paths: crate::config::AppPaths::from_base(
                    directory.path().join("config"),
                    directory.path().join("data"),
                ),
                keychain: None,
            },
        )
        .unwrap();
        Some((Arc::new(settings), directory))
    }

    #[tokio::test]
    async fn the_features_follow_the_server_after_an_upgrade_in_place() {
        let Some((settings, _directory)) = live_settings() else {
            eprintln!("OWNPG_TEST_DSN is not set; the live database test is skipped");
            return;
        };
        let caps = Caps {
            row_cap: 1,
            byte_cap: 1_000,
            cell_cap: 1_000,
        };
        for is_pooled in [false, true] {
            let engine = if is_pooled {
                Engine::start_pooled(Arc::clone(&settings), Hints::default()).await
            } else {
                Engine::start(Arc::clone(&settings), Hints::default()).await
            }
            .unwrap();
            let server_major = engine.features().major();
            lock(&engine.shared.details).server_version_num = 90_600;
            assert_eq!(engine.features().major(), 9);
            engine.release_connections().await;
            engine.run_read("SELECT 1", caps).await.unwrap();
            assert_eq!(
                engine.features().major(),
                server_major,
                "pooled {is_pooled}"
            );
        }
    }

    #[test]
    fn only_a_statement_that_can_leave_something_is_cleaned_up_after() {
        for quiet in [
            "SELECT count(*), max(a) FROM t WHERE lower(b) = 'x'",
            "INSERT INTO t VALUES (1)",
            "SELECT 'f(1)', \"count\" FROM t",
        ] {
            assert!(!may_change_the_session(quiet), "{quiet}");
        }
        for loud in [
            "SELECT app.leave()",
            "SELECT leave (1)",
            "SELECT count(leave(a)) FROM t",
            "CALL p()",
            "DO $$ BEGIN END $$",
            "SELECT \"Leave\"(1)",
            "LISTEN jobs",
        ] {
            assert!(may_change_the_session(loud), "{loud}");
        }
    }

    async fn finished_transaction(connector: &Connector, end: &str) -> String {
        let session = connector.connect().await.unwrap();
        session.client.batch_execute("BEGIN").await.unwrap();
        let transaction: String = session
            .client
            .query_one("SELECT pg_catalog.pg_current_xact_id()::text", &[])
            .await
            .unwrap()
            .get(0);
        session.client.batch_execute(end).await.unwrap();
        transaction
    }

    #[test]
    fn only_a_read_without_a_function_can_send_no_notification() {
        for (sql, expected) in [
            ("SELECT id FROM app.t", Notifications::None),
            ("NOTIFY jobs, 'x'", Notifications::Possible),
            ("SELECT pg_notify('jobs', 'x')", Notifications::Possible),
            ("SELECT app.enqueue(1)", Notifications::Possible),
            ("CALL app.enqueue(1)", Notifications::Possible),
            (
                "DO $$ BEGIN PERFORM app.enqueue(1); END $$",
                Notifications::Possible,
            ),
            (
                "UPDATE app.t SET id = 1 WHERE false",
                Notifications::Possible,
            ),
            ("no statement", Notifications::Possible),
        ] {
            assert_eq!(Notifications::of(sql), expected, "{sql}");
        }
    }

    #[tokio::test]
    async fn a_transaction_that_only_notified_has_an_id_to_ask_the_server_about() {
        let Some((connector, _dir)) = live_connector().await else {
            return;
        };
        let session = connector.connect().await.unwrap();
        let run = async |sql: &str| session.client.batch_execute(sql).await.unwrap();
        run("BEGIN; NOTIFY ownpg_test, 'x'").await;
        let read = async |sql: &str| -> Option<String> {
            session.client.query_one(sql, &[]).await.unwrap().get(0)
        };
        assert_eq!(read(TRANSACTION_ID_SQL).await, None);
        let transaction = read(CERTAIN_TRANSACTION_ID_SQL).await.unwrap();
        run("COMMIT").await;
        assert_eq!(
            lost_commit_outcome(&connector, transaction).await,
            CommitResult::Committed
        );
    }

    #[tokio::test]
    async fn a_lost_commit_is_settled_from_the_server_transaction_status() {
        let Some((connector, _dir)) = live_connector().await else {
            return;
        };
        let committed = finished_transaction(&connector, "COMMIT").await;
        assert_eq!(
            lost_commit_outcome(&connector, committed).await,
            CommitResult::Committed
        );
        let aborted = finished_transaction(&connector, "ROLLBACK").await;
        assert_eq!(
            lost_commit_outcome(&connector, aborted.clone()).await,
            CommitResult::RolledBack {
                transaction: aborted
            }
        );
    }

    #[tokio::test]
    async fn a_commit_after_a_failed_statement_rolls_back_and_says_so() {
        let Some((connector, _dir)) = live_connector().await else {
            return;
        };
        let session = connector.connect().await.unwrap();
        session.client.batch_execute("BEGIN").await.unwrap();
        session
            .client
            .batch_execute("SELECT 1/0")
            .await
            .unwrap_err();
        let error = commit_block(&session, Some(&connector), Notifications::None, "h", false)
            .await
            .unwrap_err();
        assert!(
            error.to_string().contains("aborted by a failed statement"),
            "{error}"
        );
        let status: String = session
            .client
            .query_one(
                "SELECT pg_catalog.pg_current_xact_id_if_assigned() IS NULL",
                &[],
            )
            .await
            .map(|row| row.get::<_, bool>(0).to_string())
            .unwrap();
        assert_eq!(status, "true");
    }

    #[tokio::test]
    async fn a_lost_commit_still_in_progress_stays_unknown_and_names_the_transaction() {
        let Some((connector, _dir)) = live_connector().await else {
            return;
        };
        let open = connector.connect().await.unwrap();
        open.client.batch_execute("BEGIN").await.unwrap();
        let transaction: String = open
            .client
            .query_one("SELECT pg_catalog.pg_current_xact_id()::text", &[])
            .await
            .unwrap()
            .get(0);
        let outcome = lost_commit_outcome(&connector, transaction.clone()).await;
        assert_eq!(
            outcome,
            CommitResult::Unknown {
                transaction: Some(transaction.clone())
            }
        );
        let error = CommitResult::unknown_error(Some(transaction.clone()));
        assert_eq!(error.id(), crate::error::ErrorId::CommitOutcomeUnknown);
        assert!(error.to_string().contains(&transaction), "{error}");
        open.client.batch_execute("ROLLBACK").await.unwrap();
    }

    fn handle(idle: Duration, lifetime: Option<Duration>) -> WriteHandle {
        let now = Instant::now();
        WriteHandle {
            id: "h".to_owned(),
            principal: "p".to_owned(),
            session: None,
            is_opened_by_tool: false,
            savepoints: Vec::new(),
            statement_count: 0,
            may_have_notified: false,
            expires_at: now + idle,
            lifetime,
            lifetime_ends_at: lifetime.map(|lifetime| now + lifetime),
        }
    }

    #[test]
    fn a_handle_ends_at_the_earlier_of_its_idle_expiry_and_its_lifetime() {
        let busy = handle(Duration::from_secs(60), Some(Duration::from_secs(5)));
        assert!(busy.deadline() <= Instant::now() + Duration::from_secs(5));
        assert!(!busy.outlived(Instant::now()));
        assert!(busy.outlived(Instant::now() + Duration::from_secs(6)));
        let idle = handle(Duration::from_secs(2), Some(Duration::from_secs(300)));
        assert!(idle.deadline() <= Instant::now() + Duration::from_secs(2));
        let unbounded = handle(Duration::from_secs(60), None);
        assert!(!unbounded.outlived(Instant::now() + Duration::from_secs(3600)));
    }

    #[test]
    fn touching_a_handle_refreshes_the_idle_expiry_but_not_the_lifetime() {
        let mut touched = handle(Duration::from_secs(1), Some(Duration::from_secs(10)));
        let lifetime_end = touched.lifetime_ends_at;
        touched.touch(Duration::from_secs(60), None);
        assert_eq!(touched.lifetime_ends_at, lifetime_end);
        assert!(touched.expires_at > Instant::now() + Duration::from_secs(30));
        assert!(touched.deadline() <= Instant::now() + Duration::from_secs(10));
    }

    #[test]
    fn a_call_with_a_longer_timeout_extends_the_lifetime_as_the_server_rearms_it() {
        let mut long = handle(Duration::from_secs(60), Some(Duration::from_secs(10)));
        let started = Instant::now();
        long.touch(
            Duration::from_secs(60),
            Some((started, Duration::from_secs(120))),
        );
        assert_eq!(
            long.lifetime_ends_at,
            Some(started + Duration::from_secs(125))
        );
        let mut short = handle(Duration::from_secs(60), Some(Duration::from_secs(300)));
        let before = short.lifetime_ends_at;
        short.touch(
            Duration::from_secs(60),
            Some((started, Duration::from_secs(1))),
        );
        assert!(short.lifetime_ends_at >= before);
    }

    #[test]
    fn a_disabled_transaction_timeout_is_never_armed_by_a_per_call_timeout() {
        let plan = TimeoutPlan {
            per_call: Some(Duration::from_secs(30)),
            transaction_timeout: Some(Duration::ZERO),
            is_behind_pooler: false,
        };
        let statements = plan.raise_statements(Duration::from_secs(30), "SET LOCAL");
        assert_eq!(statements, vec!["SET LOCAL statement_timeout = '30000ms'"]);
        let armed = TimeoutPlan {
            transaction_timeout: Some(Duration::from_secs(10)),
            ..plan
        };
        let statements = armed.raise_statements(Duration::from_secs(30), "SET LOCAL");
        assert_eq!(
            statements.last().map(String::as_str),
            Some("SET LOCAL transaction_timeout = '35000ms'")
        );
    }

    #[test]
    fn handle_ids_are_sixteen_hex_characters_and_distinct() {
        let first = new_handle_id();
        let second = new_handle_id();
        assert_eq!(first.len(), 16);
        assert!(first.chars().all(|character| character.is_ascii_hexdigit()));
        assert_ne!(first, second);
    }

    #[test]
    fn a_catalog_read_is_repeated_only_for_a_database_dropped_meanwhile() {
        let failed = |code: &str, message: &str| {
            Err::<(), Error>(Error::SqlFailed {
                sqlstate: Some(code.to_owned()),
                message: message.to_owned(),
            })
        };
        assert!(met_a_dropped_database(&failed(
            "42704",
            "database with OID 19251 does not exist"
        )));
        assert!(!met_a_dropped_database(&failed(
            "42704",
            "role \"x\" does not exist"
        )));
        assert!(!met_a_dropped_database(&failed(
            "42501",
            "database with OID 1"
        )));
        assert!(!met_a_dropped_database(&Ok(())));
    }

    #[test]
    fn handle_states_have_stable_names() {
        assert_eq!(HandleState::RolledBack.as_str(), "rolled_back");
        assert_eq!(
            serde_json::to_value(HandleState::Lost).unwrap(),
            serde_json::json!("lost")
        );
    }

    #[test]
    fn every_way_a_transaction_ends_names_what_is_true_of_its_work() {
        let reasons = [
            None,
            Some(EndReason::IdleExpiry),
            Some(EndReason::TransactionTimeout),
            Some(EndReason::ConnectionLost),
            Some(EndReason::Shutdown),
        ];
        for state in [
            HandleState::Expired,
            HandleState::Committed,
            HandleState::RolledBack,
            HandleState::Lost,
            HandleState::OutcomeUnknown,
        ] {
            for reason in reasons {
                let trouble = state.trouble(reason);
                let tells_to_repeat = trouble.remedy().contains("send the statements again");
                let is_gone = matches!(trouble, HandleTrouble::Ended | HandleTrouble::TimeLimit);
                assert_eq!(
                    is_gone,
                    !matches!(state, HandleState::Committed | HandleState::OutcomeUnknown),
                    "{state:?} {reason:?}"
                );
                assert_eq!(
                    tells_to_repeat,
                    trouble == HandleTrouble::Ended,
                    "{state:?} {reason:?}"
                );
                assert_eq!(
                    trouble == HandleTrouble::TimeLimit,
                    is_gone && reason == Some(EndReason::TransactionTimeout),
                    "{state:?} {reason:?}"
                );
            }
        }
    }

    #[test]
    fn a_closed_transaction_keeps_the_commit_whose_outcome_nobody_knows() {
        let closed = ClosedHandle::new(
            HandleState::OutcomeUnknown,
            None,
            Some("COMMIT of transaction 7421".to_owned()),
        );
        assert!(closed.in_words().ends_with("transaction 7421"));
        let mut kept = BTreeMap::new();
        for index in 0..=CLOSED_HANDLE_CAP {
            Engine::note_closed(
                &mut kept,
                format!("h{index}"),
                ClosedHandle::new(HandleState::Committed, None, None),
            );
        }
        assert_eq!(kept.len(), CLOSED_HANDLE_CAP);
        assert!(!kept.contains_key("h0"));
    }

    #[test]
    fn every_state_of_a_transaction_names_the_step_that_fits_it() {
        let next_state = |state: &HandleState| match state {
            HandleState::Open => Some(HandleState::Expired),
            HandleState::Expired => Some(HandleState::Committed),
            HandleState::Committed => Some(HandleState::RolledBack),
            HandleState::RolledBack => Some(HandleState::Lost),
            HandleState::Lost => Some(HandleState::OutcomeUnknown),
            HandleState::OutcomeUnknown => None,
        };
        let next_reason = |reason: &Option<EndReason>| match reason {
            None => Some(Some(EndReason::IdleExpiry)),
            Some(EndReason::IdleExpiry) => Some(Some(EndReason::TransactionTimeout)),
            Some(EndReason::TransactionTimeout) => Some(Some(EndReason::ConnectionLost)),
            Some(EndReason::ConnectionLost) => Some(Some(EndReason::Shutdown)),
            Some(EndReason::Shutdown) => None,
        };
        let lost_commit = "COMMIT of transaction 7421";
        let mut registry = HandleRegistry::default();
        for state in std::iter::successors(Some(HandleState::Open), next_state) {
            for reason in std::iter::successors(Some(None), next_reason) {
                for has_lost_commit in [false, true] {
                    let facts = format!("{state:?} {reason:?} {has_lost_commit}");
                    let lost = has_lost_commit.then(|| lost_commit.to_owned());
                    registry
                        .closed
                        .insert("h1".to_owned(), ClosedHandle::new(state, reason, lost));
                    let step = match (state, reason) {
                        (HandleState::Open, _) => "pg_transaction `commit` or `rollback`",
                        (HandleState::Committed, _) => "send none of them again",
                        (HandleState::OutcomeUnknown, _) => {
                            "read the rows, and send only what is missing"
                        }
                        (_, Some(EndReason::TransactionTimeout)) => "in smaller transactions",
                        _ => "Open a new handle with `begin` and send the statements again",
                    };
                    let refused = registry.open_for("h1", "ana").unwrap_err();
                    assert!(refused.remedy().contains(step), "{facts}: {refused}");
                    assert_eq!(
                        refused.to_string().contains(lost_commit),
                        has_lost_commit,
                        "{facts}: {refused}"
                    );
                    let told = registry.status_of("h1", "ana").unwrap();
                    assert_eq!(told.state, state, "{facts}");
                    assert!(told.advice.unwrap().contains(step), "{facts}");
                }
            }
        }
    }

    #[test]
    fn a_transaction_is_open_to_its_caller_and_names_a_step_to_everybody_else() {
        let mut registry = HandleRegistry::default();
        let now = Instant::now();
        registry.open.insert(
            "h1".to_owned(),
            OpenHandle {
                handle: WriteHandle {
                    id: "h1".to_owned(),
                    principal: "ana".to_owned(),
                    session: None,
                    is_opened_by_tool: false,
                    savepoints: Vec::new(),
                    statement_count: 0,
                    may_have_notified: false,
                    expires_at: now + Duration::from_secs(60),
                    lifetime: None,
                    lifetime_ends_at: None,
                },
                shared_lane: Arc::new(Mutex::new(None)),
                lane_serial: None,
            },
        );
        for (id, principal, step) in [
            ("h1", "ana", None),
            ("h1", "ben", Some("Open one of your own")),
            ("h2", "ana", Some("Read the rows before you send anything")),
        ] {
            let told = registry.status_of(id, principal);
            assert_eq!(registry.open_for(id, principal).is_ok(), step.is_none());
            match step {
                Some(step) => assert!(told.unwrap_err().remedy().contains(step), "{id}"),
                None => assert!((1..=60).contains(&told.unwrap().expires_in_seconds)),
            }
        }
    }
}
