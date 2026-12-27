pub mod http;
pub mod jobs;
pub mod metrics;
pub mod policy;
pub mod prompts;
pub mod resources;
pub mod stdio;
pub mod tasks;

mod audit_writer;
mod interrupted_work;
mod invalidation;
mod lock_notes;
mod log_stream;
mod opening;
mod replaced_program;
pub(crate) mod saved_tables;
pub mod stdio_front;
mod sweeper;

use std::borrow::Cow;
use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, OnceLock, Weak};
use std::time::{Duration, Instant};

use futures_util::FutureExt as _;
use rmcp::model::{
    CacheScope, CallToolRequestParams, CallToolResponse, CallToolResult, CancelTaskParams,
    CompleteRequestParams, CompleteResult, CreateTaskResult, DiscoverResult, ErrorCode, ErrorData,
    GetPromptRequestParams, GetPromptResponse, GetSkillRequestParams, GetSkillResult,
    GetTaskParams, GetTaskResult, InitializeRequestParams, InitializeResult, ListPromptsResult,
    ListResourceTemplatesResult, ListResourcesResult, ListSkillsResult, ListToolsResult,
    PaginatedRequestParams, ProtocolVersion, ReadResourceRequestParams, ReadResourceResponse,
    ServerConfig, SubscribeRequestParams, SubscriptionFilter, Tool, UnsubscribeRequestParams,
    UpdateTaskParams,
};
use rmcp::service::{
    NotificationContext, Peer, RequestContext, SubscriptionContext, SubscriptionSink,
};
use rmcp::task_manager::TaskExit;
use rmcp::{RoleServer, ServerHandler};
use tracing::Instrument as _;

use crate::audit::{Decision, Entry, Sink, Transport};
use crate::config::{Settings, ToolGroup};
use crate::databases::Databases;
use crate::engine::Engine;
use crate::error::{Error, Result};
use crate::identity::{Principal, PrincipalKind};
use crate::notices::{
    ACCESS_SETTINGS, AUDIT_LOG, DATABASE, NoticeBoard, Problem, RunningWork, SETTINGS,
    SETTINGS_UPDATED, SHUTDOWN, SKILL_INSTALL,
};
use crate::tool_specs::{self, Obstacle, Standing, TargetLevel};
use crate::tools::run_once::Admission;
use crate::tools::{self, Call, Context, Outcome, Remark, Reply, Route, ToolFailure};
pub use replaced_program::ProgramFile;

pub const LIST_TTL_MS: u64 = 60_000;
const MAX_TOOL_NAME_CHARS: usize = 64;
pub const SHUTDOWN_DEADLINE: Duration = Duration::from_secs(1);
pub const SHUTDOWN_HEADROOM: Duration = Duration::from_secs(2);
const SWEEPER_CHECKS: u32 = 20;
const SWEEPER_CHECK: Duration = Duration::from_millis(5);
const TASK_CANCEL_WAIT: Duration = Duration::from_secs(2);
pub const SUPPORTED_VERSIONS: &[ProtocolVersion] =
    &[ProtocolVersion::V_2025_11_25, ProtocolVersion::V_2026_07_28];
pub const WEBSITE_URL: &str = "https://github.com/devops-infinity/ownpg-releases";

static NEXT_CALL_ID: AtomicU64 = AtomicU64::new(1);

#[derive(Debug)]
pub enum Answer {
    Complete(CallToolResult),
    InputRequired(rmcp::model::InputRequiredResult),
    Failed(ToolFailure),
}

#[derive(Debug, Clone)]
pub struct RoundTrip {
    pub request_state: Option<String>,
    pub input_responses: Option<rmcp::model::InputResponses>,
    pub can_elicit: bool,
    pub progress: Option<tools::Progress>,
    pub older_peer: Option<Peer<RoleServer>>,
    pub principal: Principal,
}

pub struct Server {
    context: Context,
    routes: Vec<Route>,
    index: HashMap<&'static str, usize>,
    audit: Arc<Sink>,
    principal: Principal,
    is_superuser: bool,
    initialize_result: InitializeResult,
    sinks: std::sync::Mutex<Vec<SubscriptionSink>>,
    older_subscriptions: std::sync::Mutex<Vec<(Peer<RoleServer>, String)>>,
    parked_invalidations: std::sync::Mutex<std::collections::VecDeque<(String, Vec<String>)>>,
    sweeper: tokio::task::JoinHandle<()>,
    metrics: Option<metrics::Metrics>,
    counters: metrics::Counters,
    policy: Arc<policy::Policy>,
    run_once: Arc<tools::run_once::RunOnce>,
    tasks: tasks::TaskHub,
    self_ref: OnceLock<Weak<Server>>,
    writer: audit_writer::AuditWriter,
    locks: Arc<lock_notes::LockNotes>,
    log: Arc<log_stream::LogStream>,
    followers: std::sync::Mutex<Vec<tokio::task::JoinHandle<()>>>,
}

type AuditReceipt = tokio::task::JoinHandle<std::result::Result<(), audit_writer::Unrecorded>>;

const PARKED_INVALIDATION_CAP: usize = 64;
const HANDLE_OWNER_CAP: usize = 256;
const MAX_OLDER_SUBSCRIPTIONS: usize = 1024;
const MAX_SUBSCRIPTIONS_PER_PEER: usize = 64;
const MAX_SUBSCRIPTION_SINKS: usize = 256;
const IDLE_CHECK: Duration = Duration::from_millis(50);
const SERVER_REQUEST_ID: &str = "server";

impl Drop for Server {
    fn drop(&mut self) {
        self.sweeper.abort();
        for follower in self
            .followers
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .iter()
        {
            follower.abort();
        }
    }
}

impl std::fmt::Debug for Server {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Server")
            .field("tools", &self.routes.len())
            .field("principal", &self.principal)
            .finish_non_exhaustive()
    }
}

impl Server {
    pub async fn new(
        engine: Arc<Engine>,
        audit: Arc<Sink>,
        transport: Transport,
        principal: Principal,
    ) -> Result<Self> {
        let settings = Arc::clone(engine.settings());
        let notices =
            tools::off_the_runtime(move || Arc::new(NoticeBoard::open(&settings))).await?;
        Self::with_notices(engine, audit, transport, principal, notices).await
    }

    pub async fn with_notices(
        engine: Arc<Engine>,
        audit: Arc<Sink>,
        transport: Transport,
        principal: Principal,
        notices: Arc<NoticeBoard>,
    ) -> Result<Self> {
        let is_superuser = engine.role().await?.superuser;
        let settings = Arc::clone(engine.settings());
        let files = WatchedFiles::open(&settings, &notices).await?;
        let policy = Arc::new(files.policy);
        let loaded_tools: Vec<&'static str> = tool_specs::loaded(&settings)
            .iter()
            .map(|spec| spec.name)
            .collect();
        let available = tools::all_routes()?;
        let mut routes = Vec::new();
        for name in &loaded_tools {
            if let Some(route) = available.iter().find(|route| route.spec.name == *name) {
                routes.push(route.clone());
            }
        }
        let index = routes
            .iter()
            .enumerate()
            .map(|(index, route)| (route.spec.name, index))
            .collect();
        let gate = match &settings.http.state_key_file {
            Some(path) if transport == Transport::Http => {
                let path = path.value.clone();
                tokio::task::spawn_blocking(move || tools::confirm::Gate::from_key_file(&path))
                    .await
                    .map_err(|error| Error::ProtocolFailed {
                        detail: format!("the state key load panicked: {error}"),
                    })??
            }
            _ => tools::confirm::Gate::new(),
        };
        let databases = Arc::new(Databases::new(Arc::clone(&engine)));
        let context = Context {
            engine,
            databases: Arc::clone(&databases),
            transport,
            audit: Arc::clone(&audit),
            gate: Arc::new(gate),
            policy: Arc::clone(&policy),
            notices: Arc::clone(&notices),
            masking: Arc::new(files.masking),
            alert_rules: Arc::new(files.alert_rules),
        };
        let run_once = Arc::new(tools::run_once::RunOnce::for_settings(
            &settings,
            Arc::clone(&notices),
        ));
        let initialize_result = opening::initialize_result_for(&settings, transport, |tool| {
            loaded_tools.contains(&tool)
        });
        let metrics = match (&settings.http.otel_endpoint, transport) {
            (Some(endpoint), Transport::Http) => Some(metrics::Metrics::start(
                &endpoint.value,
                Arc::clone(&audit),
                Arc::clone(&context.engine),
                Arc::clone(&notices),
            )?),
            _ => None,
        };
        let writer = audit_writer::AuditWriter::new(
            Arc::clone(&audit),
            Arc::clone(&settings),
            transport,
            is_superuser,
            principal.kind,
            Arc::clone(&notices),
        );
        {
            let writer = writer.clone();
            tools::off_the_runtime(move || writer.start()).await?;
        }
        let converted =
            saved_tables::convert(Arc::clone(&context.engine), Arc::clone(&notices)).await;
        let locks = Arc::new(lock_notes::LockNotes::new(
            Arc::clone(&notices),
            settings.database.value.clone(),
            transport,
        ));
        if transport == Transport::Http {
            notices.serve_over_http();
        }
        let log = log_stream::LogStream::new(transport == Transport::Http);
        let log_follower = log.follow(&notices);
        let sweeper = sweeper::start(sweeper::Sweeper {
            engine: Arc::clone(&context.engine),
            databases,
            settings: Arc::clone(&settings),
            writer: writer.clone(),
            gauge: metrics.as_ref().map(metrics::Metrics::open_handles_gauge),
            notices,
            locks: Arc::clone(&locks),
        });
        let server = Self {
            context,
            routes,
            index,
            audit,
            principal,
            is_superuser,
            initialize_result,
            sinks: std::sync::Mutex::new(Vec::new()),
            older_subscriptions: std::sync::Mutex::new(Vec::new()),
            parked_invalidations: std::sync::Mutex::new(std::collections::VecDeque::new()),
            sweeper,
            metrics,
            counters: metrics::Counters::default(),
            policy,
            run_once,
            tasks: tasks::TaskHub::new(),
            self_ref: OnceLock::new(),
            writer,
            locks,
            log,
            followers: std::sync::Mutex::new(vec![log_follower]),
        };
        if !converted.is_empty() {
            server.record_conversion(converted);
        }
        Ok(server)
    }

    fn record_conversion(&self, relations: Vec<String>) {
        let settings = self.context.settings();
        drop(self.writer.write(Entry {
            request_id: SERVER_REQUEST_ID.to_owned(),
            call_id: None,
            tool: SERVER_REQUEST_ID.to_owned(),
            operation: Some("convert_saved_tables".to_owned()),
            mode: settings.mode.value,
            transport: self.context.transport,
            principal: self.principal.name.clone(),
            principal_kind: self.principal.kind,
            database: settings.database.value.clone(),
            schema: settings.schema.value.clone(),
            statement_class: Some("ddl".to_owned()),
            statement_hash: None,
            statement: None,
            relations,
            decision: Decision::Allowed,
            rule: None,
            handle_id: None,
            cursor_id: None,
            duration_ms: 0,
            row_count: None,
            rows_affected: None,
            truncated: false,
            outcome: None,
            superuser: self.is_superuser,
            is_change: true,
        }));
    }

    #[must_use]
    pub fn notices(&self) -> &Arc<NoticeBoard> {
        &self.context.notices
    }

    pub fn note_skill_install(&self, problems: &[String]) {
        if problems.is_empty() {
            self.notices()
                .recovered(&SKILL_INSTALL, "the agent skill is installed again");
        } else {
            self.notices().failing(
                SKILL_INSTALL
                    .report("the agent skill could not be installed at the start")
                    .because(&problems.join("; ")),
            );
        }
    }

    pub fn note_updated_settings(&self) {
        let data_dir = &self.context.settings().paths.data_dir;
        for update in crate::config::upkeep::take_untold(data_dir) {
            self.notices().happened(
                SETTINGS_UPDATED
                    .report(&update.message)
                    .at_place(&update.file),
            );
        }
    }

    pub fn note_settings(&self, warnings: &[crate::config::Warning]) {
        let without_access: Vec<&str> = warnings
            .iter()
            .filter(|warning| warning.is_about_ignored_access())
            .map(|warning| warning.message.as_str())
            .collect();
        if without_access.is_empty() {
            self.notices().recovered(
                &ACCESS_SETTINGS,
                "every variable about access has a known name and a value",
            );
        } else {
            self.notices().failing(
                ACCESS_SETTINGS
                    .report("a variable about access does not count")
                    .because(&without_access.join("; ")),
            );
        }
        let ignored: Vec<&str> = warnings
            .iter()
            .filter(|warning| warning.is_about_an_ignored_setting())
            .map(|warning| warning.message.as_str())
            .collect();
        if ignored.is_empty() {
            self.notices()
                .recovered(&SETTINGS, "every setting counts again");
        } else {
            self.notices().failing(
                SETTINGS
                    .report("a part of the settings does not count")
                    .because(&ignored.join("; ")),
            );
        }
    }

    pub fn follow_the_program(&self, program: ProgramFile) {
        let notices = Arc::downgrade(self.notices());
        let follower = tokio::spawn(sweeper::supervise("program watch", move || {
            replaced_program::watch(program.clone(), Weak::clone(&notices))
        }));
        self.followers
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push(follower);
    }

    pub async fn release_locks_of_ended_sessions(
        &self,
        has_ended: &(dyn Fn(&crate::engine::LockOwner) -> bool + Sync),
    ) {
        self.locks
            .release_for_ended_callers(&self.context.databases, has_ended, None)
            .await;
    }

    pub async fn lose_locks_of_idle_sessions(
        &self,
        went_idle: &(dyn Fn(&crate::engine::LockOwner) -> bool + Sync),
    ) {
        let cause = Some(lock_notes::SESSION_WENT_IDLE);
        self.locks
            .release_for_ended_callers(&self.context.databases, went_idle, cause)
            .await;
    }

    pub async fn wait_until_idle(&self) {
        while self.counters.in_flight() > 0 || self.tasks.running_count() > 0 {
            tokio::time::sleep(IDLE_CHECK).await;
        }
    }

    pub fn note_http_rejection(&self, reason: &'static str) {
        self.counters.record_http_rejection();
        if let Some(metrics) = &self.metrics {
            metrics.record_http_rejection(reason);
        }
    }

    pub fn bind_self(self: &Arc<Self>) {
        let _ = self.self_ref.set(Arc::downgrade(self));
    }

    #[must_use]
    pub fn counters(&self) -> &metrics::Counters {
        &self.counters
    }

    pub async fn answer(
        &self,
        name: &str,
        arguments: rmcp::model::JsonObject,
        request_id: String,
        cancel: tokio_util::sync::CancellationToken,
        round_trip: RoundTrip,
    ) -> Option<Answer> {
        let principal = round_trip.principal.clone();
        let work = self.answer_without_news(
            name,
            arguments,
            request_id.clone(),
            cancel.clone(),
            round_trip,
        );
        let answer = match std::panic::AssertUnwindSafe(work).catch_unwind().await {
            Ok(answer) => answer?,
            Err(_) => self.answer_after_a_panic(name, request_id, &principal),
        };
        if cancel.is_cancelled() {
            return Some(answer);
        }
        Some(self.with_news(answer, &principal).await)
    }

    fn answer_after_a_panic(
        &self,
        name: &str,
        request_id: String,
        principal: &Principal,
    ) -> Answer {
        let mut failure = ToolFailure::from(Error::ProtocolFailed {
            detail: format!("{name} hit an internal error of OwnPG and stopped"),
        });
        if self
            .route(name)
            .is_none_or(|route| !route.spec.is_read_only)
        {
            failure = failure.with_changes_left().with_note(
                "Look whether it took effect before you send it again, and report the error with the place in `problems`.",
            );
        }
        let outcome: Outcome = Err(failure);
        let _ = self.record_tool_call(
            name,
            &outcome,
            request_id,
            NEXT_CALL_ID.fetch_add(1, Ordering::Relaxed),
            Duration::ZERO,
            principal,
            self.context.settings(),
        );
        match outcome {
            Err(failure) => Answer::Failed(failure),
            Ok(Reply::Output(output)) => {
                Answer::Complete(output.into_call_result(self.result_text()))
            }
            Ok(Reply::InputRequired(result)) => Answer::InputRequired(result),
        }
    }

    fn shown(&self, mut problems: Vec<Problem>) -> Vec<Problem> {
        if self.context.transport == Transport::Http {
            for problem in &mut problems {
                problem.hide_local_folders();
            }
        }
        problems
    }

    async fn with_news(&self, answer: Answer, principal: &Principal) -> Answer {
        if matches!(answer, Answer::InputRequired(_)) {
            return answer;
        }
        let already_said = topics_said_in(&answer);
        let (notices, caller) = (Arc::clone(self.notices()), principal.name.clone());
        let news = tools::off_the_runtime(move || {
            if notices.has_news_for(&caller) {
                notices.take_news_for(&caller, &already_said)
            } else {
                Vec::new()
            }
        })
        .await
        .unwrap_or_default();
        let may_call = self.callable_by(principal);
        let remarks: Vec<Remark> = self
            .shown(news)
            .into_iter()
            .map(|problem| Remark::from(problem).offering_only(&may_call))
            .collect();
        if remarks.is_empty() {
            return answer;
        }
        match answer {
            Answer::Complete(mut call_result) => {
                tools::add_remarks(&mut call_result, &remarks);
                Answer::Complete(call_result)
            }
            Answer::Failed(failure) => Answer::Failed(failure.with_remarks(remarks)),
            asked => asked,
        }
    }

    async fn answer_without_news(
        &self,
        name: &str,
        arguments: rmcp::model::JsonObject,
        request_id: String,
        cancel: tokio_util::sync::CancellationToken,
        round_trip: RoundTrip,
    ) -> Option<Answer> {
        let route = self.route(name)?;
        let principal = round_trip.principal.clone();
        let started = Instant::now();
        if let Some(error) = self.admit(route, &principal, name, started).await {
            let outcome: Outcome = Err(error.into());
            let _ = self.record_tool_call(
                name,
                &outcome,
                request_id,
                NEXT_CALL_ID.fetch_add(1, Ordering::Relaxed),
                started.elapsed(),
                &principal,
                self.context.settings(),
            );
            let next_calls = outcome.as_ref().err().map(|failure| {
                tools::recovery::suggestions(
                    route.spec,
                    failure.error(),
                    &arguments,
                    &self.callable_by(&principal),
                )
            });
            return outcome.err().map(|failure| {
                Answer::Failed(failure.with_next_calls(next_calls.unwrap_or_default()))
            });
        }
        let held = match self
            .claim_key(&principal.name, route, arguments.clone())
            .await
        {
            Ok(Admission::Unkeyed) => None,
            Ok(Admission::Claimed(held)) => Some(held),
            Ok(Admission::Replay(stored)) => {
                self.record_protocol_request(
                    name,
                    request_id,
                    started.elapsed(),
                    &principal,
                    Decision::Allowed,
                    Some("answered again from its run_once_key; nothing ran".to_owned()),
                    None,
                );
                return Some(match serde_json::from_value(stored) {
                    Ok(call_result) => Answer::Complete(call_result),
                    Err(error) => Answer::Failed(ToolFailure::from(Error::ProtocolFailed {
                        detail: format!("the stored run-once answer could not be read: {error}"),
                    })),
                });
            }
            Err(error) => {
                let outcome: Outcome = Err(error.into());
                let _ = self.record_tool_call(
                    name,
                    &outcome,
                    request_id,
                    NEXT_CALL_ID.fetch_add(1, Ordering::Relaxed),
                    started.elapsed(),
                    &principal,
                    self.context.settings(),
                );
                return outcome.err().map(Answer::Failed);
            }
        };
        let next_arguments = arguments.clone();
        match self
            .run(route, arguments, request_id, cancel, round_trip)
            .await
        {
            Ok(Reply::Output(output)) => {
                let is_dry_run = output.facts.decision == Some(Decision::DryRun);
                let call_result = output.into_call_result(self.result_text());
                match (held, serde_json::to_value(&call_result)) {
                    (Some(held), _) if is_dry_run => held.release(),
                    (Some(held), Ok(stored)) => held.answer(stored),
                    _ => {}
                }
                Some(Answer::Complete(call_result))
            }
            Ok(Reply::InputRequired(result)) => {
                if let Some(held) = held {
                    held.release();
                }
                Some(Answer::InputRequired(result))
            }
            Err(failure) => {
                if let Some(held) = held {
                    if failure.changed_nothing() {
                        held.release();
                    } else if !failure.error().leaves_outcome_unknown() {
                        held.stop_partway();
                    }
                }
                tracing::info!(
                    code = failure.error().id().as_str(),
                    "tool call ended in an error result"
                );
                if !failure.next_calls().is_empty() {
                    return Some(Answer::Failed(failure));
                }
                let next_calls = tools::recovery::suggestions(
                    route.spec,
                    failure.error(),
                    &next_arguments,
                    &self.callable_by(&principal),
                );
                Some(Answer::Failed(failure.with_next_calls(next_calls)))
            }
        }
    }

    fn standing_of(&self, principal: &Principal, spec: &tool_specs::ToolSpec) -> Standing {
        self.context
            .standing(spec, &principal.name, principal.scopes.as_deref())
    }

    fn callable_by(&self, principal: &Principal) -> impl Fn(&tool_specs::ToolSpec) -> bool + Sync {
        move |spec| self.standing_of(principal, spec) == Standing::Open
    }

    #[must_use]
    pub fn may_call(&self, principal: &Principal, tool: &str) -> bool {
        tool_specs::spec(tool)
            .is_some_and(|spec| self.standing_of(principal, spec) == Standing::Open)
    }

    #[must_use]
    pub fn why_absent(&self, tool: &str) -> Obstacle {
        tool_specs::why_absent(tool, self.context.settings())
    }

    #[must_use]
    pub fn obstacle_for(
        &self,
        principal: &Principal,
        spec: &tool_specs::ToolSpec,
    ) -> Option<Obstacle> {
        self.context
            .obstacle(spec, &principal.name, principal.scopes.as_deref())
    }

    fn where_the_guide_is(&self, principal: &Principal, tool: &str) -> String {
        let has_guide = self.may_call(principal, tool_specs::PG_GUIDE.name);
        match (has_guide, self.context.transport == Transport::Http) {
            (true, true) => format!(
                "pg_guide with the name {tool} gives the full guide, and so does GET /v1/tools/{tool}."
            ),
            (true, false) => format!("pg_guide with the name {tool} gives the full guide."),
            (false, true) => format!("GET /v1/tools/{tool} gives the full guide."),
            (false, false) => format!("The resource ownpg://tools/{tool} holds the full guide."),
        }
    }

    pub(crate) fn protocol_error(
        &self,
        error: &Error,
        tool: &str,
        principal: &Principal,
    ) -> ErrorData {
        let next_calls = tool_specs::spec(tool).map_or_else(Vec::new, |spec| {
            tools::recovery::suggestions(
                spec,
                error,
                &rmcp::model::JsonObject::new(),
                &self.callable_by(principal),
            )
            .into_iter()
            .filter(|call| call.get("tool").and_then(serde_json::Value::as_str) != Some(spec.name))
            .collect()
        });
        error_data(protocol_code(error), error, next_calls)
    }

    async fn claim_key(
        &self,
        caller: &str,
        route: &Route,
        arguments: rmcp::model::JsonObject,
    ) -> Result<Admission> {
        if !arguments.contains_key(tools::run_once::ARGUMENT) {
            return Ok(Admission::Unkeyed);
        }
        let store = Arc::clone(&self.run_once);
        let (caller, spec) = (caller.to_owned(), route.spec);
        tools::off_the_runtime(move || {
            store.claim(
                &caller,
                spec.name,
                spec.is_read_only,
                &arguments,
                tools::run_once::unix_seconds(),
            )
        })
        .await?
    }

    pub async fn answer_to_the_end(
        self: Arc<Self>,
        name: String,
        arguments: rmcp::model::JsonObject,
        request_id: String,
        cancel: tokio_util::sync::CancellationToken,
        round_trip: RoundTrip,
    ) -> Option<Answer> {
        let _cancel_when_abandoned = cancel.clone().drop_guard();
        let work = async move {
            self.answer(&name, arguments, request_id, cancel, round_trip)
                .await
        };
        tokio::spawn(work.in_current_span())
            .await
            .unwrap_or_else(|error| {
                Some(Answer::Failed(ToolFailure::from(Error::ProtocolFailed {
                    detail: format!("the call stopped before it answered: {error}"),
                })))
            })
    }

    #[must_use]
    pub fn audit(&self) -> &Arc<Sink> {
        &self.audit
    }

    pub async fn audit_admits(&self, is_read_only: bool) -> crate::error::Result<()> {
        if !self.audit.is_degraded() {
            return Ok(());
        }
        let audit = Arc::clone(&self.audit);
        tokio::task::spawn_blocking(move || audit.admit(is_read_only))
            .await
            .map_err(|error| crate::error::Error::AuditDegraded {
                policy: self.audit.on_failure().as_str().to_owned(),
                detail: format!("the audit check did not finish: {error}"),
            })?
    }

    #[must_use]
    pub fn engine(&self) -> &Arc<Engine> {
        &self.context.engine
    }

    #[must_use]
    pub fn tools(&self) -> Vec<Tool> {
        self.routes
            .iter()
            .map(|route| route.brief.clone())
            .collect()
    }

    #[must_use]
    pub fn routes(&self) -> &[Route] {
        &self.routes
    }

    #[must_use]
    pub fn result_text(&self) -> crate::config::ResultText {
        self.context.settings().result_text.value
    }

    #[must_use]
    pub fn route(&self, name: &str) -> Option<&Route> {
        self.index
            .get(name)
            .and_then(|index| self.routes.get(*index))
    }

    #[must_use]
    pub fn principal_for(&self, context: &RequestContext<RoleServer>) -> Principal {
        let carried = context
            .extensions
            .get::<::http::request::Parts>()
            .and_then(|parts| parts.extensions.get::<Principal>())
            .cloned();
        match (carried, self.context.transport) {
            (Some(principal), _) => principal,
            (None, Transport::Stdio) => self.principal.clone(),
            (None, Transport::Http) => Principal::from_token(
                "unauthenticated".to_owned(),
                PrincipalKind::Bearer,
                Vec::new(),
            ),
        }
    }

    fn require_scope(
        &self,
        principal: &Principal,
        scope: &'static str,
        request: &str,
        request_id: &str,
        started: Instant,
    ) -> std::result::Result<(), ErrorData> {
        if principal.allows(scope) {
            return Ok(());
        }
        let error = crate::error::Error::ScopeInsufficient {
            scope: scope.to_owned(),
        };
        self.record_protocol_request(
            request,
            request_id.to_owned(),
            started.elapsed(),
            principal,
            Decision::Refused,
            Some(format!("token lacks scope {scope}")),
            Some(error.id().as_str().to_owned()),
        );
        Err(error_data(protocol_code(&error), &error, Vec::new()))
    }

    fn require_plan(
        &self,
        principal: &Principal,
        plan: &str,
        request: &str,
        request_id: &str,
        started: Instant,
    ) -> std::result::Result<(), ErrorData> {
        let Some(obstacle) = self.plans_for(principal).obstacle(plan) else {
            return Ok(());
        };
        self.record_protocol_request(
            request,
            request_id.to_owned(),
            started.elapsed(),
            principal,
            Decision::Refused,
            Some(obstacle.reason.clone()),
            Some(obstacle.code.to_owned()),
        );
        Err(obstacle_data(obstacle, ErrorCode::INVALID_PARAMS))
    }

    fn require_policy(
        &self,
        principal: &Principal,
        tools: &[&str],
        request: &str,
        request_id: &str,
        started: Instant,
    ) -> std::result::Result<(), ErrorData> {
        let Err(error) = self
            .policy
            .check_request(&principal.name, tools, request, started)
        else {
            return Ok(());
        };
        let rule = match &error {
            Error::PolicyRefused { reason } | Error::BudgetSpent { reason, .. } => reason.clone(),
            other => other.to_string(),
        };
        self.record_protocol_request(
            request,
            request_id.to_owned(),
            started.elapsed(),
            principal,
            Decision::Refused,
            Some(rule),
            Some(error.id().as_str().to_owned()),
        );
        Err(error_data(protocol_code(&error), &error, Vec::new()))
    }

    fn record_protocol_request(
        &self,
        request: &str,
        request_id: String,
        duration: Duration,
        principal: &Principal,
        decision: Decision,
        rule: Option<String>,
        outcome: Option<String>,
    ) {
        let settings = self.context.settings();
        let entry_outcome = outcome.clone();
        let audit_entry = Entry {
            request_id,
            call_id: None,
            tool: request.to_owned(),
            operation: None,
            mode: settings.mode.value,
            transport: self.context.transport,
            principal: principal.name.clone(),
            principal_kind: principal.kind,
            database: settings.database.value.clone(),
            schema: settings.schema.value.clone(),
            statement_class: None,
            statement_hash: None,
            statement: None,
            relations: Vec::new(),
            decision,
            rule,
            handle_id: None,
            cursor_id: None,
            duration_ms: u64::try_from(duration.as_millis()).unwrap_or(u64::MAX),
            row_count: None,
            rows_affected: None,
            truncated: false,
            outcome,
            superuser: self.is_superuser,
            is_change: false,
        };
        drop(self.writer.write(audit_entry));
        if let Some(metrics) = &self.metrics {
            metrics.record_call(request, decision, entry_outcome.as_deref(), duration);
        }
    }

    async fn admit(
        &self,
        route: &Route,
        principal: &Principal,
        name: &str,
        started: Instant,
    ) -> Option<crate::error::Error> {
        if let Err(error) = self.policy.check(&principal.name, name, started) {
            return Some(error);
        }
        if let Some(scope) = route.spec.needed_scope()
            && !principal.allows(scope)
        {
            return Some(crate::error::Error::ScopeInsufficient {
                scope: scope.to_owned(),
            });
        }
        self.audit_admits(route.spec.is_read_only).await.err()
    }

    async fn context_for(
        &self,
        route: &Route,
        arguments: &rmcp::model::JsonObject,
    ) -> crate::error::Result<Context> {
        let given = |name: &str| {
            arguments
                .get(name)
                .and_then(serde_json::Value::as_str)
                .map(str::trim)
                .unwrap_or_default()
        };
        if let Some(name) = [tools::DATABASE_ARGUMENT, tools::SCHEMA_ARGUMENT]
            .into_iter()
            .find(|name| arguments.get(*name).is_some_and(|value| !value.is_string()))
        {
            return Err(Error::ArgumentInvalid {
                argument: name.to_owned(),
                detail: "a name as text is expected".to_owned(),
            });
        }
        let target_level = route.spec.target_level;
        let database = if target_level == TargetLevel::Server {
            ""
        } else {
            given(tools::DATABASE_ARGUMENT)
        };
        let schema = if target_level == TargetLevel::Schema {
            given(tools::SCHEMA_ARGUMENT)
        } else {
            ""
        };
        let transaction = given("transaction");
        let cursor = if route.spec.name == tool_specs::PG_RUN_QUERY.name {
            given("cursor")
        } else {
            ""
        };
        let transaction = if route.spec.group == Some(ToolGroup::Transactions) {
            given("handle")
        } else {
            transaction
        };
        let mut context = self.context.clone();
        let holder = if transaction.is_empty() && cursor.is_empty() {
            None
        } else {
            context.databases.holding(transaction, cursor)
        };
        match holder {
            Some((engine, held_schema)) => {
                let handle_database = engine.settings().database.value.clone();
                if !database.is_empty() && database != handle_database {
                    return Err(Error::ArgumentInvalid {
                        argument: tools::DATABASE_ARGUMENT.to_owned(),
                        detail: format!(
                            "this handle belongs to the database `{handle_database}`; leave `database` empty, or begin a transaction in `{database}`"
                        ),
                    });
                }
                context.engine = if held_schema == engine.settings().schema.value {
                    engine
                } else {
                    Arc::new(engine.for_schema(&held_schema))
                };
            }
            None if !database.is_empty() => {
                context.engine = context.databases.open(database).await?;
            }
            None if target_level == TargetLevel::Server => {
                context.engine = context.databases.for_the_server().await;
            }
            None => {}
        }
        if schema.is_empty() || schema == context.settings().schema.value {
            return Ok(context);
        }
        let reach = context.settings().reach();
        if !reach.admits(schema) {
            return Err(Error::StatementRefused {
                file: None,
                rule: format!(
                    "object outside scoped schema: schema `{schema}` (the operator limited this server to `{}`)",
                    reach.schema
                ),
                mode: context.settings().mode.value.to_string(),
            });
        }
        if transaction.is_empty() {
            let named = schema.to_owned();
            let found = context
                .engine
                .catalog_rows(
                    "SELECT 1 FROM pg_catalog.pg_namespace WHERE nspname = $1",
                    &[&named],
                )
                .await?;
            if found.is_empty() {
                return Err(Error::ArgumentInvalid {
                    argument: tools::SCHEMA_ARGUMENT.to_owned(),
                    detail: format!(
                        "the database `{}` has no schema `{schema}`; pg_list_objects with object_types [\"schema\"] lists them",
                        context.settings().database.value
                    ),
                });
            }
        }
        context.engine = Arc::new(context.engine.for_schema(schema));
        Ok(context)
    }

    async fn run(
        &self,
        route: &Route,
        arguments: rmcp::model::JsonObject,
        request_id: String,
        cancel: tokio_util::sync::CancellationToken,
        round_trip: RoundTrip,
    ) -> Outcome {
        let name = route.spec.name;
        let started = Instant::now();
        let call_id = NEXT_CALL_ID.fetch_add(1, Ordering::Relaxed);
        let RoundTrip {
            request_state,
            input_responses,
            can_elicit,
            progress,
            older_peer,
            principal,
        } = round_trip;
        let context = match self.context_for(route, &arguments).await {
            Ok(context) => context,
            Err(error) => {
                let outcome: Outcome = Err(error.into());
                let _ = self.record_tool_call(
                    name,
                    &outcome,
                    request_id,
                    call_id,
                    started.elapsed(),
                    &principal,
                    self.context.settings(),
                );
                return outcome;
            }
        };
        let databases = Arc::clone(&context.databases);
        let settings = Arc::clone(context.settings());
        let call = Call {
            context,
            arguments,
            principal: principal.name.clone(),
            scopes: principal.scopes.clone(),
            request_state,
            input_responses,
            can_elicit,
            progress,
            cancel: cancel.clone(),
        };
        self.locks.heard_from(&principal.name);
        let own_call = call.clone();
        let planned =
            interrupted_work::plan(route.spec, &own_call.arguments, &settings.database.value);
        let work = crate::engine::CALLER_SESSION.scope(
            principal.session.clone(),
            crate::engine::CALL_ID.scope(call_id, (route.handler)(call)),
        );
        let outcome = self
            .run_noted(work, planned, call_id, &cancel, &principal.name)
            .await;
        databases.forget_call(call_id);
        if self.context.databases.is_served(&settings.database.value) {
            self.follow_the_database(&outcome).await;
        }
        let outcome = match outcome {
            Err(failure) => Err(tools::missing_privileges::with_missing_privilege(
                &own_call, failure,
            )
            .await
            .with_guide(route, &self.where_the_guide_is(&principal, name))),
            done => done,
        };
        let is_recorded = self.record_tool_call(
            name,
            &outcome,
            request_id,
            call_id,
            started.elapsed(),
            &principal,
            &settings,
        );
        if outcome.is_ok() {
            self.look_at_the_backups_after(name).await;
        }
        let outcome = self
            .add_remarks(outcome, is_recorded, call_id, &principal)
            .await;
        if route.spec.group == Some(ToolGroup::Transactions) {
            self.writer.follow_transaction(&outcome, principal.kind);
        }
        self.writer
            .record_ended(self.context.databases.take_ended_handles());
        self.refresh_handle_gauge();
        if self.context.databases.is_served(&settings.database.value) {
            self.announce(route, &outcome, older_peer).await;
        }
        outcome
    }

    async fn follow_the_database(&self, outcome: &Outcome) {
        match outcome {
            Err(failure) if tells_of_no_connection(failure.error()) => {
                let error = failure.error();
                let report = DATABASE
                    .report(&format!(
                        "the database {} cannot be reached: {error}",
                        self.context.settings().database.value
                    ))
                    .because(&crate::error::cause_chain(error).join(": "))
                    .with_remedy(&error.remedy());
                self.notices().failing(report);
            }
            Ok(_) if self.notices().is_failing(&DATABASE) => {
                let readiness = self.context.engine.readiness().await;
                if readiness != crate::engine::Readiness::Unreachable {
                    self.notices()
                        .recovered(&DATABASE, "the database can be reached again");
                }
            }
            _ => {}
        }
    }

    async fn run_noted(
        &self,
        work: impl Future<Output = Outcome>,
        mut planned: Option<interrupted_work::PlannedWork>,
        call_id: u64,
        cancel: &tokio_util::sync::CancellationToken,
        caller: &str,
    ) -> Outcome {
        let noted_after = match &planned {
            Some(work) if work.is_long => Duration::ZERO,
            _ => interrupted_work::NOTED_AFTER,
        };
        let mut work = std::pin::pin!(work);
        let mut noted_at = std::pin::pin!(tokio::time::sleep(noted_after));
        let mut running: Option<RunningWork> = None;
        let in_flight = self.counters.begin();
        let outcome = loop {
            tokio::select! {
                biased;
                outcome = &mut work => break outcome,
                () = &mut noted_at, if planned.is_some() => {
                    if let Some(work) = planned.take() {
                        let (notices, caller) = (Arc::clone(self.notices()), caller.to_owned());
                        running = tools::off_the_runtime(move || {
                            notices.started_by_call(call_id, &caller, &work.text, work.next_call)
                        })
                        .await
                        .ok();
                    }
                }
                () = cancel.cancelled() => break self.run_cancelled(work.as_mut(), call_id).await,
            }
        };
        drop(in_flight);
        let Some(running) = running else {
            return outcome;
        };
        let cut_off_by = cancel.is_cancelled().then_some(match &outcome {
            Ok(_) => "the client left or cancelled it; it had finished by then",
            Err(_) => "the client left or cancelled it before it was done",
        });
        let ended = tools::off_the_runtime(move || match cut_off_by {
            Some(cause) => running.cut_off(cause),
            None => running.done(),
        });
        if let Err(error) = ended.await {
            tracing::debug!(%error, "the end of a call could not be noted");
        }
        outcome
    }

    async fn run_cancelled(
        &self,
        mut work: std::pin::Pin<&mut impl Future<Output = Outcome>>,
        call_id: u64,
    ) -> Outcome {
        let mut request = std::pin::pin!(self.context.databases.cancel_call(call_id));
        tokio::select! {
            outcome = &mut work => outcome,
            sent = &mut request => {
                if let Err(error) = sent {
                    tracing::warn!(%error, "the cancel request could not be sent");
                }
                work.await
            }
        }
    }

    async fn add_remarks(
        &self,
        outcome: Outcome,
        is_recorded: Option<AuditReceipt>,
        call_id: u64,
        principal: &Principal,
    ) -> Outcome {
        let mut remarks = Vec::new();
        if changed_something(&outcome)
            && let Some(is_recorded) = is_recorded
            && let Ok(Err(cause)) = is_recorded.await
        {
            remarks.push(Remark::new(format!("{UNRECORDED}: {cause}")));
        }
        self.locks.catch_up(&self.context.databases).await;
        remarks.extend(self.locks.take_remarks(call_id));
        let may_call = self.callable_by(principal);
        let remarks = remarks
            .into_iter()
            .map(|remark| remark.offering_only(&may_call));
        match outcome {
            Ok(Reply::Output(mut output)) => {
                output.remarks.extend(remarks);
                Ok(Reply::Output(output))
            }
            Err(failure) => Err(failure.with_remarks(remarks)),
            asked => asked,
        }
    }

    async fn look_at_the_backups_after(&self, tool: &str) {
        if !matches!(
            tool,
            "pg_backup_run" | "pg_backup_policy_set" | "pg_dump" | "pg_basebackup"
        ) {
            return;
        }
        let (settings, notices) = (
            Arc::clone(self.context.settings()),
            Arc::clone(self.notices()),
        );
        let identity = self.context.engine.server_identity().await;
        let looked = tools::off_the_runtime(move || {
            tools::backup_lifecycle::remind_of_a_backup(&settings, identity.as_deref(), &notices);
        });
        if let Err(error) = looked.await {
            tracing::debug!(%error, "the backups could not be looked at");
        }
    }

    async fn announce(
        &self,
        route: &Route,
        outcome: &Outcome,
        older_peer: Option<Peer<RoleServer>>,
    ) {
        let Ok(Reply::Output(output)) = outcome else {
            return;
        };
        if output.facts.decision == Some(Decision::DryRun) {
            return;
        }
        let changes_objects = matches!(route.spec.group, Some(ToolGroup::Ddl | ToolGroup::Roles));
        match route.spec.group {
            _ if route.spec.name == "pg_restore" => {
                self.invalidate_resources(&[], older_peer, true).await;
            }
            _ if changes_objects => match &output.facts.handle_id {
                Some(handle) => self.park_invalidation(handle, &output.facts.relations),
                None => {
                    self.invalidate_resources(&output.facts.relations, older_peer, false)
                        .await;
                }
            },
            Some(ToolGroup::Transactions) => {
                let operation = output.facts.operation.as_deref();
                if matches!(operation, Some("commit" | "rollback"))
                    && let Some(handle) = &output.facts.handle_id
                {
                    let parked = self.take_parked_invalidation(handle);
                    if operation == Some("commit") && !parked.is_empty() {
                        self.invalidate_resources(&parked, older_peer, false).await;
                    }
                }
            }
            _ => {}
        }
    }

    fn park_invalidation(&self, handle: &str, relations: &[String]) {
        let Ok(mut parked) = self.parked_invalidations.lock() else {
            return;
        };
        match parked.iter_mut().find(|(id, _)| id == handle) {
            Some((_, parked_relations)) => parked_relations.extend(relations.iter().cloned()),
            None => {
                while parked.len() >= PARKED_INVALIDATION_CAP {
                    parked.pop_front();
                }
                parked.push_back((handle.to_owned(), relations.to_vec()));
            }
        }
    }

    fn take_parked_invalidation(&self, handle: &str) -> Vec<String> {
        let Ok(mut parked) = self.parked_invalidations.lock() else {
            return Vec::new();
        };
        parked
            .iter()
            .position(|(id, _)| id == handle)
            .and_then(|index| parked.remove(index))
            .map(|(_, relations)| relations)
            .unwrap_or_default()
    }

    fn record_tool_call(
        &self,
        tool: &str,
        outcome: &Outcome,
        request_id: String,
        call_id: u64,
        duration: Duration,
        principal: &Principal,
        settings: &Settings,
    ) -> Option<AuditReceipt> {
        let refused = outcome
            .as_ref()
            .err()
            .is_some_and(|failure| failure.decision() == Decision::Refused);
        self.counters.record_call(refused, outcome.is_err());
        let (facts, decision, rule, result, code) = match outcome {
            Ok(Reply::Output(output)) => (
                &output.facts,
                output.facts.decision.unwrap_or(Decision::Allowed),
                None,
                None,
                None,
            ),
            Ok(Reply::InputRequired(_)) => {
                tracing::debug!(
                    tool,
                    "confirmation requested; no audit line until the answer"
                );
                return None;
            }
            Err(failure) => (
                failure.facts(),
                failure
                    .facts()
                    .decision
                    .unwrap_or_else(|| failure.decision()),
                failure.rule(),
                Some(failure.audit_outcome()),
                Some(failure.error().id().as_str()),
            ),
        };
        let audit_entry = Entry {
            request_id,
            call_id: Some(call_id),
            tool: tool.to_owned(),
            operation: facts.operation.clone(),
            mode: settings.mode.value,
            transport: self.context.transport,
            principal: principal.name.clone(),
            principal_kind: principal.kind,
            database: settings.database.value.clone(),
            schema: settings.schema.value.clone(),
            statement_class: facts.statement_class.clone(),
            statement_hash: facts.statement_hash.clone(),
            statement: facts.statement.clone(),
            relations: facts.relations.clone(),
            decision,
            rule,
            handle_id: facts.handle_id.clone(),
            cursor_id: facts.cursor_id.clone(),
            duration_ms: u64::try_from(duration.as_millis()).unwrap_or(u64::MAX),
            row_count: facts.row_count,
            rows_affected: facts.rows_affected,
            truncated: facts.truncated,
            outcome: result,
            superuser: self.is_superuser,
            is_change: changed_something(outcome),
        };
        let is_recorded = self.writer.write(audit_entry);
        if let Some(metrics) = &self.metrics {
            metrics.record_call(tool, decision, code, duration);
        }
        Some(is_recorded)
    }

    fn refresh_handle_gauge(&self) {
        let Some(metrics) = &self.metrics else {
            return;
        };
        metrics.set_open_handles(self.context.databases.open_handle_count() as u64);
    }

    pub async fn shutdown(&self) {
        self.sweeper.abort();
        for _ in 0..SWEEPER_CHECKS {
            if self.sweeper.is_finished() {
                break;
            }
            tokio::time::sleep(SWEEPER_CHECK).await;
        }
        let mut troubles = Vec::new();
        let databases = Arc::clone(&self.context.databases);
        match tokio::time::timeout(SHUTDOWN_DEADLINE, databases.release_everything()).await {
            Ok(Ok(())) => {}
            Ok(Err(error)) if self.notices().is_failing(&DATABASE) => {
                tracing::debug!(%error, "the lost database has nothing to roll back");
            }
            Ok(Err(error)) => {
                troubles.push(format!(
                    "open transactions could not be rolled back: {error}"
                ));
            }
            Err(_) => troubles.push("open transactions were not rolled back in time".to_owned()),
        }
        self.writer.record_ended(databases.take_ended_handles());
        self.locks.close();
        self.writer.close();
        if tokio::time::timeout(SHUTDOWN_DEADLINE, self.writer.wait())
            .await
            .is_err()
        {
            troubles.push("the last audit lines were not written in time".to_owned());
        }
        if let Err(error) = self.audit.flush() {
            troubles.push(format!(
                "the audit log could not be flushed: {}",
                crate::audit::reason_of(&error)
            ));
        }
        if !troubles.is_empty() {
            self.notices().happened(
                SHUTDOWN
                    .report("the last stop of the server did not finish its work")
                    .because(&troubles.join("; ")),
            );
        }
        if let Some(metrics) = &self.metrics
            && tokio::time::timeout(metrics::EXPORT_TIMEOUT, metrics.shutdown())
                .await
                .is_err()
        {
            tracing::warn!("the last metrics export did not finish in time; it was dropped");
        }
    }
}

struct WatchedFiles {
    policy: policy::Policy,
    masking: crate::watched_file::WatchedFile<tools::masking::StoredRules>,
    alert_rules: crate::watched_file::WatchedFile<tools::alerts::StoredRules>,
}

impl WatchedFiles {
    async fn open(settings: &Arc<Settings>, notices: &Arc<NoticeBoard>) -> Result<Self> {
        let (settings, notices) = (Arc::clone(settings), Arc::clone(notices));
        tools::off_the_runtime(move || {
            let data_dir = &settings.paths.data_dir;
            Ok(Self {
                policy: policy::Policy::load(
                    &data_dir.join(crate::error::CALLERS_FILE),
                    Arc::clone(&notices),
                )?,
                masking: tools::masking::watch_rules(data_dir, Arc::clone(&notices))?,
                alert_rules: tools::alerts::watch_rules(data_dir, notices)?,
            })
        })
        .await?
    }
}

const UNRECORDED: &str = "this change is not in the audit log";

fn tells_of_no_connection(error: &Error) -> bool {
    crate::connect::refusal_state(error) != Some("53300")
        && matches!(
            error,
            Error::ConnectFailed { .. }
                | Error::SshFailed { .. }
                | Error::SshHostKeyUnknown { .. }
                | Error::TlsFailed { .. }
        )
}

fn topics_said_in(answer: &Answer) -> Vec<&'static str> {
    let mut topics = Vec::new();
    if says_unrecorded(answer) {
        topics.push(AUDIT_LOG.code);
    }
    if let Answer::Failed(failure) = answer
        && tells_of_no_connection(failure.error())
    {
        topics.push(DATABASE.code);
    }
    topics
}

fn says_unrecorded(answer: &Answer) -> bool {
    match answer {
        Answer::Complete(call_result) => call_result
            .structured_content
            .as_ref()
            .and_then(|fields| fields.get("notes"))
            .and_then(serde_json::Value::as_array)
            .is_some_and(|notes| {
                notes
                    .iter()
                    .filter_map(serde_json::Value::as_str)
                    .any(|note| note.starts_with(UNRECORDED))
            }),
        Answer::Failed(failure) => failure
            .remarks()
            .iter()
            .any(|remark| remark.note.starts_with(UNRECORDED)),
        Answer::InputRequired(_) => false,
    }
}

fn changed_something(outcome: &Outcome) -> bool {
    match outcome {
        Ok(Reply::Output(output)) => {
            output.facts.decision != Some(Decision::DryRun)
                && output.structured.get("changed").is_some()
        }
        Ok(Reply::InputRequired(_)) => false,
        Err(failure) => !failure.changed_nothing(),
    }
}

fn request_id_from(context: &RequestContext<RoleServer>) -> String {
    for key in [
        "traceparent",
        "trace_id",
        "traceId",
        "request_id",
        "requestId",
    ] {
        if let Some(value) = context.meta.get(key).and_then(serde_json::Value::as_str) {
            let clean: String = value
                .chars()
                .filter(|character| {
                    character.is_ascii_alphanumeric() || matches!(character, '.' | '_' | ':' | '-')
                })
                .take(128)
                .collect();
            if !clean.is_empty() {
                return clean;
            }
        }
    }
    format!("{:016x}", rand::random::<u64>())
}

impl Server {
    fn require_subscription_policy(
        &self,
        principal: &Principal,
        uris: &[String],
        request: &str,
        request_id: &str,
        started: Instant,
    ) -> std::result::Result<(), ErrorData> {
        let settings = self.context.settings();
        let mut tools: Vec<&str> = uris
            .iter()
            .filter_map(|uri| {
                resources::parse_uri(uri, &settings.database.value, &settings.schema.value).ok()
            })
            .map(|target| target.required_tool())
            .collect();
        tools.sort_unstable();
        tools.dedup();
        if tools.is_empty() {
            return Ok(());
        }
        self.require_policy(principal, &tools, request, request_id, started)
    }

    async fn require_subscribed_tables(
        &self,
        uris: &[String],
        principal: &Principal,
    ) -> std::result::Result<(), ErrorData> {
        let settings = self.context.settings();
        for uri in uris {
            let target =
                resources::parse_uri(uri, &settings.database.value, &settings.schema.value)?;
            let resources::ResourceTarget::Table(table) = target else {
                continue;
            };
            let rows = self
                .context
                .engine
                .catalog_rows(
                    "SELECT 1 FROM pg_catalog.pg_class c JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace WHERE n.nspname = $1 AND c.relname = $2 AND c.relkind = ANY (ARRAY['r','p','v','m','f']) LIMIT 1",
                    &[
                        &settings.schema.value as &dyn crate::engine::CatalogParam,
                        &table as &dyn crate::engine::CatalogParam,
                    ],
                )
                .await
                .map_err(|error| {
                    self.protocol_error(&error, resources::DESCRIBING_TOOL, principal)
                })?;
            if rows.is_empty() {
                return Err(ErrorData::resource_not_found(
                    format!("{uri} is not a table in the default schema"),
                    None,
                ));
            }
        }
        Ok(())
    }
}

impl ServerHandler for Server {
    fn get_info(&self) -> ServerConfig {
        self.initialize_result.clone()
    }

    fn supported_protocol_versions(&self) -> Cow<'static, [ProtocolVersion]> {
        Cow::Borrowed(SUPPORTED_VERSIONS)
    }

    async fn initialize(
        &self,
        request: InitializeRequestParams,
        context: RequestContext<RoleServer>,
    ) -> std::result::Result<InitializeResult, ErrorData> {
        context.peer.set_peer_info(request.clone());
        let principal = self.principal_for(&context);
        self.log.add(context.peer.clone(), &principal.name);
        let mut opened = self.negotiate_initialize(&request)?;
        opened.instructions = Some(self.opening_instructions(&principal));
        Ok(opened)
    }

    async fn discover(
        &self,
        context: RequestContext<RoleServer>,
    ) -> std::result::Result<DiscoverResult, ErrorData> {
        let principal = self.principal_for(&context);
        let opened = self
            .get_info()
            .with_instructions(self.opening_instructions(&principal));
        Ok(DiscoverResult::from_server_info(
            self.supported_protocol_versions().into_owned(),
            opened,
        ))
    }

    #[allow(deprecated)]
    async fn set_level(
        &self,
        request: rmcp::model::SetLevelRequestParams,
        context: RequestContext<RoleServer>,
    ) -> std::result::Result<(), ErrorData> {
        self.log.set_least(&context.peer, request.level);
        Ok(())
    }

    async fn list_tools(
        &self,
        _request: Option<PaginatedRequestParams>,
        context: RequestContext<RoleServer>,
    ) -> std::result::Result<ListToolsResult, ErrorData> {
        let principal = self.principal_for(&context);
        let can_ask_for_more = principal.kind == PrincipalKind::TokenSubject;
        let tools = self
            .routes
            .iter()
            .filter(|route| match self.standing_of(&principal, route.spec) {
                Standing::Open => true,
                Standing::NoScope(_) => can_ask_for_more,
                Standing::NotLoaded(_) | Standing::DeniedByPolicy => false,
            })
            .map(|route| route.brief.clone())
            .collect();
        Ok(ListToolsResult::with_all_items(tools)
            .with_ttl_ms(LIST_TTL_MS)
            .with_cache_scope(CacheScope::Private))
    }

    fn get_tool(&self, name: &str) -> Option<Tool> {
        self.route(name).map(|route| route.tool.clone())
    }

    async fn call_tool(
        &self,
        request: CallToolRequestParams,
        context: RequestContext<RoleServer>,
    ) -> std::result::Result<CallToolResponse, ErrorData> {
        let name = request.name.to_string();
        let request_id = request_id_from(&context);
        let span_name: String = name.chars().take(MAX_TOOL_NAME_CHARS).collect();
        let span = tracing::info_span!("tool", tool = %span_name, request_id = %request_id);
        async move {
            let arguments = request.arguments.unwrap_or_default();
            let principal = self.principal_for(&context);
            if self.route(&name).is_none() {
                return Err(obstacle_data(
                    self.why_absent(&name),
                    ErrorCode::INVALID_PARAMS,
                ));
            }
            if tasks::is_task_tool(&name)
                && context
                    .client_capabilities()
                    .is_some_and(|capabilities| capabilities.supports_tasks())
                && let Some(server) = self.self_ref.get().and_then(Weak::upgrade)
            {
                let owner = principal.name.clone();
                let task = self.tasks.start(&owner, move |task_context| {
                    Box::pin(run_as_task(
                        server,
                        name,
                        arguments,
                        principal,
                        task_context,
                    ))
                });
                return Ok(CallToolResponse::Task(CreateTaskResult::new(task)));
            }
            let can_elicit = context
                .protocol_version()
                .is_some_and(|version| version.as_str() >= ProtocolVersion::V_2026_07_28.as_str())
                && context
                    .client_capabilities()
                    .is_some_and(|capabilities| capabilities.elicitation.is_some());
            let progress = context
                .meta
                .get_progress_token()
                .map(|token| tools::Progress {
                    peer: context.peer.clone(),
                    token,
                });
            let older_peer = context
                .protocol_version()
                .is_none_or(|version| version.as_str() < ProtocolVersion::V_2026_07_28.as_str())
                .then(|| context.peer.clone());
            let round_trip = RoundTrip {
                request_state: request.request_state,
                input_responses: request.input_responses,
                can_elicit,
                progress,
                older_peer,
                principal,
            };
            let answer = self
                .answer(&name, arguments, request_id, context.ct.clone(), round_trip)
                .await
                .ok_or_else(|| obstacle_data(self.why_absent(&name), ErrorCode::INVALID_PARAMS))?;
            let reply = match answer {
                Answer::Complete(call_result) => CallToolResponse::Complete(call_result),
                Answer::InputRequired(result) => CallToolResponse::InputRequired(result),
                Answer::Failed(failure) => CallToolResponse::Complete(failure.into_call_result()),
            };
            Ok(reply)
        }
        .instrument(span)
        .await
    }

    async fn list_resources(
        &self,
        request: Option<PaginatedRequestParams>,
        context: RequestContext<RoleServer>,
    ) -> std::result::Result<ListResourcesResult, ErrorData> {
        let started = Instant::now();
        let request_id = request_id_from(&context);
        let principal = self.principal_for(&context);
        self.require_scope(
            &principal,
            tool_specs::SCOPE_READ,
            "resources/list",
            &request_id,
            started,
        )?;
        if !self
            .policy
            .permits(&principal.name, resources::LISTING_TOOL)
        {
            return Ok(resources::list_skill_only());
        }
        self.require_policy(
            &principal,
            &[resources::LISTING_TOOL],
            "resources/list",
            &request_id,
            started,
        )?;
        let cursor = request.and_then(|request| request.cursor);
        let listed = without_a_panic(self.list_resource_items(cursor.as_deref(), &principal)).await;
        self.record_protocol_request(
            "resources/list",
            request_id,
            started.elapsed(),
            &principal,
            Decision::Allowed,
            None,
            listed.as_ref().err().map(protocol_outcome),
        );
        listed
    }

    async fn list_resource_templates(
        &self,
        _request: Option<PaginatedRequestParams>,
        context: RequestContext<RoleServer>,
    ) -> std::result::Result<ListResourceTemplatesResult, ErrorData> {
        let principal = self.principal_for(&context);
        let may_call = |tool: &str| self.may_call(&principal, tool);
        Ok(resources::list_templates(may_call))
    }

    async fn read_resource(
        &self,
        request: ReadResourceRequestParams,
        context: RequestContext<RoleServer>,
    ) -> std::result::Result<ReadResourceResponse, ErrorData> {
        let started = Instant::now();
        let request_id = request_id_from(&context);
        let span = tracing::info_span!("resource", uri = ?request.uri, request_id = %request_id);
        async move {
            let principal = self.principal_for(&context);
            let guided_route =
                resources::guided_tool(&request.uri).and_then(|tool| self.route(tool));
            let needed_scope = if resources::holds_no_data(&request.uri) {
                guided_route.and_then(|route| route.spec.needed_scope())
            } else {
                Some(tool_specs::SCOPE_READ)
            };
            if let Some(scope) = needed_scope {
                self.require_scope(&principal, scope, "resources/read", &request_id, started)?;
            }
            let settings = self.context.settings();
            let target = resources::parse_uri(
                &request.uri,
                &settings.database.value,
                &settings.schema.value,
            );
            if let Some(route) = guided_route {
                self.require_policy(
                    &principal,
                    &[route.spec.name],
                    "resources/read",
                    &request_id,
                    started,
                )?;
            }
            if let Some(prompt) = resources::named_prompt(&request.uri) {
                self.require_plan(&principal, prompt, "resources/read", &request_id, started)?;
                self.require_policy(
                    &principal,
                    prompts::required_tools(prompt),
                    "resources/read",
                    &request_id,
                    started,
                )?;
            }
            if let Ok(target) = &target {
                self.require_policy(
                    &principal,
                    &[target.required_tool()],
                    "resources/read",
                    &request_id,
                    started,
                )?;
            }
            let contents = without_a_panic(self.read_resource_item(&request.uri, &principal)).await;
            self.record_protocol_request(
                "resources/read",
                request_id,
                started.elapsed(),
                &principal,
                Decision::Allowed,
                None,
                contents.as_ref().err().map(protocol_outcome),
            );
            contents.map(ReadResourceResponse::Complete)
        }
        .instrument(span)
        .await
    }

    async fn list_skills(
        &self,
        _request: Option<PaginatedRequestParams>,
        _context: RequestContext<RoleServer>,
    ) -> std::result::Result<ListSkillsResult, ErrorData> {
        Ok(skills_listed())
    }

    async fn get_skill(
        &self,
        request: GetSkillRequestParams,
        _context: RequestContext<RoleServer>,
    ) -> std::result::Result<GetSkillResult, ErrorData> {
        skill_named(&request)
    }

    async fn get_task(
        &self,
        request: GetTaskParams,
        context: RequestContext<RoleServer>,
    ) -> std::result::Result<GetTaskResult, ErrorData> {
        let principal = self.principal_for(&context);
        self.tasks
            .get(&principal.name, &request.task_id)
            .map(GetTaskResult::new)
    }

    async fn cancel_task(
        &self,
        request: CancelTaskParams,
        context: RequestContext<RoleServer>,
    ) -> std::result::Result<(), ErrorData> {
        let principal = self.principal_for(&context);
        self.tasks.cancel(&principal.name, &request.task_id)
    }

    async fn update_task(
        &self,
        request: UpdateTaskParams,
        context: RequestContext<RoleServer>,
    ) -> std::result::Result<(), ErrorData> {
        let principal = self.principal_for(&context);
        self.tasks
            .update(&principal.name, &request.task_id, request.input_responses)
    }

    async fn list_prompts(
        &self,
        _request: Option<PaginatedRequestParams>,
        context: RequestContext<RoleServer>,
    ) -> std::result::Result<ListPromptsResult, ErrorData> {
        let principal = self.principal_for(&context);
        let may_call = |tool: &str| self.may_call(&principal, tool);
        Ok(prompts::list_prompts(may_call))
    }

    async fn get_prompt(
        &self,
        request: GetPromptRequestParams,
        context: RequestContext<RoleServer>,
    ) -> std::result::Result<GetPromptResponse, ErrorData> {
        let started = Instant::now();
        let request_id = request_id_from(&context);
        let principal = self.principal_for(&context);
        self.require_plan(
            &principal,
            &request.name,
            "prompts/get",
            &request_id,
            started,
        )?;
        self.require_policy(
            &principal,
            prompts::required_tools(&request.name),
            "prompts/get",
            &request_id,
            started,
        )?;
        self.prompt_result(&request, &principal)
            .map(GetPromptResponse::Complete)
    }

    async fn complete(
        &self,
        request: CompleteRequestParams,
        context: RequestContext<RoleServer>,
    ) -> std::result::Result<CompleteResult, ErrorData> {
        let started = Instant::now();
        let request_id = request_id_from(&context);
        let principal = self.principal_for(&context);
        self.require_scope(
            &principal,
            tool_specs::SCOPE_READ,
            "completion/complete",
            &request_id,
            started,
        )?;
        if let Some(tool) = prompts::completed_with(&request) {
            self.require_policy(
                &principal,
                &[tool],
                "completion/complete",
                &request_id,
                started,
            )?;
        }
        let completions = without_a_panic(self.completion(&request, &principal)).await;
        self.record_protocol_request(
            "completion/complete",
            request_id,
            started.elapsed(),
            &principal,
            Decision::Allowed,
            None,
            completions.as_ref().err().map(protocol_outcome),
        );
        completions
    }

    fn accepted_subscription_filter(
        &self,
        requested: &SubscriptionFilter,
    ) -> Option<SubscriptionFilter> {
        let settings = self.context.settings();
        let mut accepted = requested.clone();
        if let Some(uris) = &requested.resource_subscriptions {
            accepted.resource_subscriptions = Some(valid_subscription_uris(
                uris,
                &settings.database.value,
                &settings.schema.value,
            ));
        }
        Some(accepted)
    }

    async fn subscribe(
        &self,
        request: SubscribeRequestParams,
        context: RequestContext<RoleServer>,
    ) -> std::result::Result<(), ErrorData> {
        let started = Instant::now();
        let request_id = request_id_from(&context);
        let principal = self.principal_for(&context);
        self.require_scope(
            &principal,
            tool_specs::SCOPE_READ,
            "resources/subscribe",
            &request_id,
            started,
        )?;
        self.require_subscription_policy(
            &principal,
            std::slice::from_ref(&request.uri),
            "resources/subscribe",
            &request_id,
            started,
        )?;
        self.require_subscribed_tables(std::slice::from_ref(&request.uri), &principal)
            .await?;
        if let Ok(mut held) = self.older_subscriptions.lock() {
            held.retain(|(peer, _)| !peer.is_transport_closed());
            let peer_count = held
                .iter()
                .filter(|(peer, _)| same_peer(peer, &context.peer))
                .count();
            let known = held
                .iter()
                .any(|(peer, uri)| *uri == request.uri && same_peer(peer, &context.peer));
            if !known {
                if peer_count >= MAX_SUBSCRIPTIONS_PER_PEER || held.len() >= MAX_OLDER_SUBSCRIPTIONS
                {
                    return Err(ErrorData::invalid_request(
                        "too many subscriptions; unsubscribe first",
                        None,
                    ));
                }
                held.push((context.peer.clone(), request.uri.clone()));
            }
        }
        self.record_protocol_request(
            "resources/subscribe",
            request_id,
            started.elapsed(),
            &principal,
            Decision::Allowed,
            None,
            None,
        );
        Ok(())
    }

    async fn unsubscribe(
        &self,
        request: UnsubscribeRequestParams,
        context: RequestContext<RoleServer>,
    ) -> std::result::Result<(), ErrorData> {
        let started = Instant::now();
        let request_id = request_id_from(&context);
        let principal = self.principal_for(&context);
        self.require_scope(
            &principal,
            tool_specs::SCOPE_READ,
            "resources/unsubscribe",
            &request_id,
            started,
        )?;
        if let Ok(mut held) = self.older_subscriptions.lock() {
            held.retain(|(peer, uri)| !(*uri == request.uri && same_peer(peer, &context.peer)));
        }
        self.record_protocol_request(
            "resources/unsubscribe",
            request_id,
            started.elapsed(),
            &principal,
            Decision::Allowed,
            None,
            None,
        );
        Ok(())
    }

    async fn listen(&self, context: SubscriptionContext) -> std::result::Result<(), ErrorData> {
        let started = Instant::now();
        let request_id = request_id_from(context.request_context());
        let principal = self.principal_for(context.request_context());
        self.require_scope(
            &principal,
            tool_specs::SCOPE_READ,
            "subscriptions/listen",
            &request_id,
            started,
        )?;
        let sink = context.sink().clone();
        let subscribed_tables: Vec<String> = sink
            .accepted()
            .resource_subscriptions
            .clone()
            .unwrap_or_default();
        self.require_subscription_policy(
            &principal,
            &subscribed_tables,
            "subscriptions/listen",
            &request_id,
            started,
        )?;
        self.require_subscribed_tables(&subscribed_tables, &principal)
            .await?;
        let most_streams = most_streams_of(self.context.settings().http.max_connections.value);
        if let Ok(mut sinks) = self.sinks.lock() {
            if sinks.len() >= most_streams {
                return Err(ErrorData::invalid_request(
                    format!(
                        "this server keeps at most {most_streams} subscription streams, and all are in use; end one that is not needed, or send this request again later"
                    ),
                    None,
                ));
            }
            sinks.push(sink);
        }
        context.cancelled().await;
        if let Ok(mut sinks) = self.sinks.lock() {
            sinks.retain(|held| held.id() != context.sink().id());
        }
        Ok(())
    }

    async fn on_cancelled(
        &self,
        notification: rmcp::model::CancelledNotificationParam,
        _context: NotificationContext<RoleServer>,
    ) {
        tracing::info!(request_id = ?notification.request_id, "the client cancelled a request");
    }

    async fn on_initialized(&self, _context: NotificationContext<RoleServer>) {
        tracing::info!("client initialized");
    }
}

async fn run_as_task(
    server: Arc<Server>,
    name: String,
    arguments: rmcp::model::JsonObject,
    principal: Principal,
    task_context: rmcp::task_manager::TaskContext,
) -> std::result::Result<CallToolResult, TaskExit> {
    let failed = |detail: &'static str| TaskExit::Error(ErrorData::internal_error(detail, None));
    task_context.set_status_message(format!("{name} is running"));
    let round_trip = RoundTrip {
        request_state: None,
        input_responses: None,
        can_elicit: false,
        progress: None,
        older_peer: None,
        principal,
    };
    let request_id = format!("task-{}", task_context.task_id());
    let cancel = tokio_util::sync::CancellationToken::new();
    let mut call = std::pin::pin!(server.answer_to_the_end(
        name,
        arguments,
        request_id,
        cancel.clone(),
        round_trip,
    ));
    let answer = tokio::select! {
        answer = &mut call => answer,
        () = task_context.cancelled() => {
            cancel.cancel();
            let _ = tokio::time::timeout(TASK_CANCEL_WAIT, &mut call).await;
            return Err(TaskExit::Cancelled);
        }
    };
    let call_result = match answer {
        Some(Answer::Complete(call_result)) => call_result,
        Some(Answer::Failed(failure)) => failure.into_call_result(),
        Some(Answer::InputRequired(_)) => {
            return Err(failed("the call needs input that a task cannot collect"));
        }
        None => return Err(failed("the tool is no longer loaded")),
    };
    task_context.set_status_message("finished");
    Ok(call_result)
}

fn skills_listed() -> ListSkillsResult {
    ListSkillsResult::with_all_items(vec![crate::skill::mcp_skill()])
        .with_ttl_ms(LIST_TTL_MS)
        .with_cache_scope(CacheScope::Private)
}

fn skill_named(request: &GetSkillRequestParams) -> std::result::Result<GetSkillResult, ErrorData> {
    if request.uri != crate::skill::SKILL_URI {
        return Err(ErrorData::invalid_params(
            format!(
                "no skill is served at {}; the only skill is {}",
                request.uri,
                crate::skill::SKILL_URI
            ),
            None,
        ));
    }
    Ok(GetSkillResult::new(crate::skill::mcp_skill())
        .with_ttl_ms(LIST_TTL_MS)
        .with_cache_scope(CacheScope::Private))
}

pub async fn log_the_connection(engine: &Engine) -> Result<()> {
    let details = engine.details();
    if let Some(warning) = details.tls_warning() {
        tracing::warn!("{warning}");
    }
    if let Some(warning) = engine.role().await?.warning() {
        tracing::warn!("{warning}");
    }
    let settings = engine.settings();
    tracing::info!(
        target = %details.target,
        database = %details.database,
        schema = %settings.schema.value,
        mode = %settings.mode.value,
        "connected"
    );
    Ok(())
}

async fn without_a_panic<T>(
    work: impl Future<Output = std::result::Result<T, ErrorData>>,
) -> std::result::Result<T, ErrorData> {
    std::panic::AssertUnwindSafe(work)
        .catch_unwind()
        .await
        .unwrap_or_else(|_| {
            Err(ErrorData::internal_error(
                "OwnPG had an internal error and stopped this request; pg_doctor names the place under problems",
                None,
            ))
        })
}

fn most_streams_of(max_connections: u32) -> usize {
    usize::try_from(max_connections.div_euclid(2))
        .unwrap_or(MAX_SUBSCRIPTION_SINKS)
        .clamp(1, MAX_SUBSCRIPTION_SINKS)
}

const fn protocol_code(error: &Error) -> ErrorCode {
    match error {
        Error::ArgumentInvalid { .. } => ErrorCode::INVALID_PARAMS,
        Error::ScopeInsufficient { .. }
        | Error::PolicyRefused { .. }
        | Error::BudgetSpent { .. } => ErrorCode::INVALID_REQUEST,
        _ => ErrorCode::INTERNAL_ERROR,
    }
}

fn error_data(code: ErrorCode, error: &Error, next_calls: Vec<serde_json::Value>) -> ErrorData {
    let (message, remedy) = (tools::shown_message(error), error.remedy());
    let mut facts = serde_json::Map::new();
    facts.insert("code".to_owned(), serde_json::json!(error.id().as_str()));
    facts.insert("remedy".to_owned(), serde_json::json!(remedy));
    if let Error::BudgetSpent { wait_seconds, .. } = error {
        facts.insert("afterSecs".to_owned(), serde_json::json!(wait_seconds));
    }
    if !next_calls.is_empty() {
        facts.insert("nextCalls".to_owned(), serde_json::Value::Array(next_calls));
    }
    ErrorData::new(
        code,
        format!("{}. {remedy}", message.trim_end_matches('.')),
        Some(serde_json::Value::Object(facts)),
    )
}

fn obstacle_data(obstacle: Obstacle, when_absent: ErrorCode) -> ErrorData {
    let code = match obstacle.standing {
        Standing::DeniedByPolicy | Standing::NoScope(_) => ErrorCode::INVALID_REQUEST,
        Standing::Open | Standing::NotLoaded(_) => when_absent,
    };
    ErrorData::new(
        code,
        crate::shape::sanitize(&obstacle.sentence()),
        Some(serde_json::json!({ "code": obstacle.code, "remedy": obstacle.remedy })),
    )
}

fn protocol_outcome(error: &ErrorData) -> String {
    format!("jsonrpc.{}", error.code.0)
}

fn same_peer(left: &Peer<RoleServer>, right: &Peer<RoleServer>) -> bool {
    match (left.peer_info(), right.peer_info()) {
        (Some(left), Some(right)) => Arc::ptr_eq(&left, &right),
        _ => false,
    }
}

fn valid_subscription_uris(uris: &[String], database: &str, schema: &str) -> Vec<String> {
    uris.iter()
        .filter(|uri| resources::parse_uri(uri, database, schema).is_ok())
        .cloned()
        .collect()
}

async fn notify_older_peer(peer: &Peer<RoleServer>, uri: &str) {
    if let Err(error) = peer
        .notify_resource_updated(rmcp::model::ResourceUpdatedNotificationParam::new(
            uri.to_owned(),
        ))
        .await
    {
        tracing::debug!(%error, uri, "a resource update was not delivered");
    }
}

pub fn audit_sink(settings: &crate::config::Settings) -> Result<Sink> {
    Sink::open(
        &settings.audit,
        &settings.paths.data_dir,
        settings
            .profile
            .as_ref()
            .map(|profile| profile.value.as_str()),
    )
}

pub fn audit_probe(settings: &crate::config::Settings) -> Result<Option<std::path::PathBuf>> {
    Sink::probe(
        &settings.audit,
        &settings.paths.data_dir,
        settings
            .profile
            .as_ref()
            .map(|profile| profile.value.as_str()),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_refusal_outside_a_tool_call_carries_its_code_its_cause_and_its_remedy() {
        let away = Error::ConnectFailed {
            tried_addresses: vec!["127.0.0.1:5432 as app".to_owned()],
            source: "connection refused".into(),
        };
        let told = error_data(protocol_code(&away), &away, Vec::new());
        assert_eq!(told.code, ErrorCode::INTERNAL_ERROR);
        assert!(told.message.contains("connection refused"), "{told:?}");
        let facts = told.data.unwrap();
        assert_eq!(facts["code"], "connect.failed");
        assert!(
            facts["remedy"]
                .as_str()
                .unwrap()
                .contains("Start PostgreSQL")
        );
        let spent = Error::BudgetSpent {
            reason: "ana has used its 2 calls for this minute".to_owned(),
            wait_seconds: 17,
        };
        let told = error_data(protocol_code(&spent), &spent, Vec::new());
        assert_eq!(told.code, ErrorCode::INVALID_REQUEST);
        assert!(told.message.contains("Wait 17 seconds"), "{told:?}");
        assert_eq!(told.data.unwrap()["afterSecs"], 17);
    }

    #[test]
    fn subscription_streams_leave_room_for_other_connections() {
        for (connections, streams) in [(1, 1), (2, 1), (10, 5), (256, 128), (10_000, 256)] {
            assert_eq!(most_streams_of(connections), streams, "{connections}");
        }
    }

    #[test]
    fn an_invalid_subscription_uri_is_dropped_from_the_accepted_filter() {
        let uris = vec![
            "postgres://app/public/users".to_owned(),
            "postgres://other/public/users".to_owned(),
            "postgres://app/other/users".to_owned(),
            "not-a-uri".to_owned(),
        ];
        assert_eq!(
            valid_subscription_uris(&uris, "app", "public"),
            vec!["postgres://app/public/users".to_owned()]
        );
    }

    async fn server_with_a_panic_in(tool: &str, folder: &std::path::Path) -> Option<Server> {
        let dsn = std::env::var("OWNPG_TEST_DSN")
            .ok()
            .filter(|dsn| !dsn.trim().is_empty())?;
        let env = crate::config::Environment::default().with_var("OWNPG_DSN", &dsn);
        let flags = crate::config::FlagLayer {
            mode: Some(crate::config::Mode::ReadOnly),
            ..crate::config::FlagLayer::default()
        };
        let sources = crate::config::Sources {
            env: &env,
            paths: crate::config::AppPaths::from_base(folder.join("config"), folder.join("data")),
            keychain: None,
        };
        let settings = Arc::new(crate::config::resolve(flags, sources).unwrap().0);
        let engine = Engine::start(settings, crate::connect::ssh::Hints::default())
            .await
            .unwrap();
        let mut server = Server::new(
            Arc::new(engine),
            Arc::new(Sink::disabled()),
            Transport::Stdio,
            Principal::local(Some("ana")),
        )
        .await
        .unwrap();
        let route = server
            .routes
            .iter_mut()
            .find(|route| route.spec.name == tool)
            .unwrap();
        route.handler = Arc::new(|_| Box::pin(async { panic!("a deliberate test panic") }));
        Some(server)
    }

    #[tokio::test]
    async fn a_panic_in_a_tool_is_answered_and_kept_with_its_place_and_without_its_message() {
        let folder = tempfile::tempdir().unwrap();
        let Some(server) = server_with_a_panic_in("pg_count", folder.path()).await else {
            return;
        };
        crate::notices::listen_to_the_process(server.notices());
        let previous = std::panic::take_hook();
        std::panic::set_hook(Box::new(|details| {
            let place = details.location().unwrap();
            crate::notices::note_internal_error(&format!("{}:{}", place.file(), place.line()));
        }));
        let round_trip = RoundTrip {
            request_state: None,
            input_responses: None,
            can_elicit: false,
            progress: None,
            older_peer: None,
            principal: Principal::local(Some("ana")),
        };
        let answer = server
            .answer(
                "pg_count",
                rmcp::model::JsonObject::new(),
                "test".to_owned(),
                tokio_util::sync::CancellationToken::new(),
                round_trip,
            )
            .await;
        std::panic::set_hook(previous);
        let Some(Answer::Failed(failure)) = answer else {
            panic!("the call is answered with a failure");
        };
        let shown = failure.into_call_result().structured_content.unwrap();
        assert_eq!(shown["code"], "protocol.failed", "{shown}");
        assert_eq!(shown["problems"][0]["code"], "internal.error", "{shown}");
        assert!(
            shown["problems"][0]["place"]
                .as_str()
                .unwrap()
                .contains("server/mod.rs:"),
            "{shown}"
        );
        assert!(!shown.to_string().contains("deliberate"), "{shown}");
        assert_eq!(server.counters().snapshot()["inFlight"], 0);
        server.shutdown().await;
    }

    #[tokio::test]
    async fn a_panic_in_another_request_ends_in_an_answer_too() {
        let previous = std::panic::take_hook();
        std::panic::set_hook(Box::new(|_| {}));
        let answer: std::result::Result<(), ErrorData> =
            without_a_panic(async { panic!("a deliberate test panic") }).await;
        std::panic::set_hook(previous);
        assert!(answer.unwrap_err().message.contains("pg_doctor"));
    }
}
