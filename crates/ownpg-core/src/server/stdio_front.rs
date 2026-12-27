use std::borrow::Cow;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, PoisonError};
use std::time::{Duration, Instant};

use futures_util::FutureExt as _;
use futures_util::future::{BoxFuture, Shared};
use rmcp::model::{
    CacheScope, CallToolRequestParams, CallToolResponse, CancelTaskParams, CompleteRequestParams,
    CompleteResult, DiscoverResult, ErrorCode, ErrorData, GetPromptRequestParams,
    GetPromptResponse, GetSkillRequestParams, GetSkillResult, GetTaskParams, GetTaskResult,
    InitializeRequestParams, InitializeResult, ListPromptsResult, ListResourceTemplatesResult,
    ListResourcesResult, ListSkillsResult, ListToolsResult, PaginatedRequestParams,
    ProtocolVersion, ReadResourceRequestParams, ReadResourceResponse, ReadResourceResult,
    ServerConfig, SubscribeRequestParams, SubscriptionFilter, Tool, UnsubscribeRequestParams,
    UpdateTaskParams,
};
use rmcp::service::{NotificationContext, Peer, RequestContext, SubscriptionContext};
use rmcp::{RoleServer, ServerHandler};

use super::replaced_program::ProgramFile;
use super::{SUPPORTED_VERSIONS, Server, log_stream, opening, prompts, resources};
use crate::audit::Transport;
use crate::config::{Settings, Warning};
use crate::connect::ssh::Hints;
use crate::engine::Engine;
use crate::error::{Error, Result, cause_chain};
use crate::identity::Principal;
use crate::notices::{DATABASE, NoticeBoard, Problem, START, listen_to_the_process};
use crate::tools::{self, Remark, Route, ToolFailure, off_the_runtime};

const OPENING_WAIT: Duration = Duration::from_secs(4);
const TRY_AGAIN_AFTER: Duration = Duration::from_millis(100);
const RETRY_NOTE: &str = "No restart is needed for a change of a file or of the database: the next tool call tries again. A change of the flags or variables of this server needs a reconnect (/mcp in Claude Code).";
const UPGRADE_NEEDS_THE_CONNECTION: &str = "pg_upgrade with operation run works while no server runs, but only in an OwnPG that was connected before: start the old server again, send one call here, stop the server with pg_ctl -m fast, and send this call again without a reconnect. The command pg_upgrade of the plan works too.";
const STILL_STARTING: &str =
    "OwnPG is still connecting. A tool call waits for it and answers when it is ready.";

pub type ReadSettings = Arc<dyn Fn() -> Result<(Settings, Vec<Warning>)> + Send + Sync>;

pub struct StartPlan {
    pub read_settings: ReadSettings,
    pub hints: Hints,
    pub principal: Principal,
    pub data_dir: Option<PathBuf>,
    pub skill_problems: Vec<String>,
    pub program: Option<ProgramFile>,
}

impl std::fmt::Debug for StartPlan {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("StartPlan")
            .field("data_dir", &self.data_dir)
            .finish_non_exhaustive()
    }
}

#[derive(Debug)]
pub struct StartFault {
    pub error: Error,
    settings: Option<Arc<Settings>>,
    failed_at: Instant,
}

impl StartFault {
    fn new(error: Error, settings: Option<&Arc<Settings>>) -> Self {
        Self {
            error,
            settings: settings.map(Arc::clone),
            failed_at: Instant::now(),
        }
    }

    fn message(&self) -> String {
        let message = if let Error::StartFailed { message, .. } = &self.error {
            message.clone()
        } else {
            let causes = cause_chain(&self.error);
            if causes.is_empty() {
                self.error.to_string()
            } else {
                format!("{} ({})", self.error, causes.join(": "))
            }
        };
        crate::secrets::text_without_secrets(&message)
    }

    fn as_error(&self) -> Error {
        Error::StartFailed {
            id: self.error.id(),
            message: self.message(),
            remedy: format!("{} {RETRY_NOTE}", self.error.remedy()),
        }
    }

    fn as_failure_of(&self, tool: &str) -> ToolFailure {
        let failure = ToolFailure::from(self.as_error());
        if tool == crate::tool_specs::PG_UPGRADE.name && self.is_about_the_database() {
            return failure.with_note(UPGRADE_NEEDS_THE_CONNECTION);
        }
        failure
    }

    fn is_about_the_database(&self) -> bool {
        super::tells_of_no_connection(&self.error)
    }
}

type Attempt = Shared<BoxFuture<'static, std::result::Result<Arc<Server>, Arc<StartFault>>>>;

#[derive(Default)]
struct State {
    attempt: Option<Attempt>,
    first_board: Option<Arc<NoticeBoard>>,
    boards: Vec<Arc<NoticeBoard>>,
}

impl State {
    fn every_board(&self) -> Vec<Arc<NoticeBoard>> {
        self.first_board
            .iter()
            .chain(self.boards.iter())
            .cloned()
            .collect()
    }
}

struct Starter {
    plan: StartPlan,
    state: Mutex<State>,
    log: Arc<log_stream::LogStream>,
}

pub struct StdioFront {
    starter: Arc<Starter>,
    server: OnceLock<Arc<Server>>,
    every_route: OnceLock<Vec<Route>>,
    peers: Mutex<Vec<Peer<RoleServer>>>,
    was_opened: AtomicBool,
    has_heard_a_stop_signal: AtomicBool,
    opened_at: Instant,
}

impl std::fmt::Debug for StdioFront {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("StdioFront")
            .field("is_ready", &self.server.get().is_some())
            .finish_non_exhaustive()
    }
}

impl Starter {
    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    async fn board_for(&self, settings: Option<&Arc<Settings>>) -> Arc<NoticeBoard> {
        let known = {
            let state = self.state();
            match settings {
                Some(settings) => state
                    .boards
                    .iter()
                    .find(|board| board.is_for(settings))
                    .cloned(),
                None => state.first_board.clone(),
            }
        };
        if let Some(board) = known {
            return board;
        }
        let (wanted, data_dir) = (settings.map(Arc::clone), self.plan.data_dir.clone());
        let board = off_the_runtime(move || match (wanted, data_dir) {
            (Some(settings), _) => NoticeBoard::open(&settings),
            (None, Some(data_dir)) => NoticeBoard::before_the_settings(&data_dir),
            (None, None) => NoticeBoard::in_memory(),
        })
        .await
        .unwrap_or_else(|_| NoticeBoard::in_memory());
        let board = Arc::new(board);
        listen_to_the_process(&board);
        drop(self.log.follow(&board));
        let mut state = self.state();
        if settings.is_some() {
            state.boards.push(Arc::clone(&board));
        } else {
            state.first_board = Some(Arc::clone(&board));
        }
        board
    }

    async fn start(&self) -> std::result::Result<Arc<Server>, StartFault> {
        let read_settings = Arc::clone(&self.plan.read_settings);
        let (settings, warnings) = off_the_runtime(move || read_settings())
            .await
            .and_then(|read| read)
            .map_err(|error| StartFault::new(error, None))?;
        let settings = Arc::new(settings);
        let notices = self.board_for(Some(&settings)).await;
        self.start_with(&settings, &warnings, notices)
            .await
            .map_err(|error| StartFault::new(error, Some(&settings)))
    }

    async fn start_with(
        &self,
        settings: &Arc<Settings>,
        warnings: &[Warning],
        notices: Arc<NoticeBoard>,
    ) -> Result<Arc<Server>> {
        for warning in warnings {
            tracing::info!(code = warning.code, "{}", warning.message);
        }
        let engine =
            Engine::start_to_serve(Arc::clone(settings), self.plan.hints.clone(), false).await?;
        super::log_the_connection(&engine).await?;
        let for_the_sink = Arc::clone(settings);
        let sink = off_the_runtime(move || super::audit_sink(&for_the_sink)).await??;
        let server = Arc::new(
            Server::with_notices(
                Arc::new(engine),
                Arc::new(sink),
                Transport::Stdio,
                self.plan.principal.clone(),
                notices,
            )
            .await?,
        );
        server.bind_self();
        server.note_skill_install(&self.plan.skill_problems);
        server.note_settings(warnings);
        server.note_updated_settings();
        if let Some(program) = &self.plan.program {
            server.follow_the_program(program.clone());
        }
        Ok(server)
    }

    async fn note(&self, fault: &StartFault) {
        let board = self.board_for(fault.settings.as_ref()).await;
        let kind = if fault.is_about_the_database() {
            &DATABASE
        } else {
            &START
        };
        board.failing(
            kind.report(&fault.message())
                .with_remedy(&fault.error.remedy()),
        );
        if fault.settings.is_some() {
            self.note_settings_can_be_read();
        }
    }

    fn note_settings_can_be_read(&self) {
        let first_board = self.state().first_board.clone();
        if let Some(board) = first_board {
            board.recovered(&START, "the settings can be used now");
        }
    }

    async fn attempt(self: Arc<Self>) -> std::result::Result<Arc<Server>, Arc<StartFault>> {
        match self.start().await {
            Ok(server) => {
                self.note_settings_can_be_read();
                let boards = self.state().every_board();
                for board in boards {
                    for kind in [&START, &DATABASE] {
                        board.recovered(kind, "OwnPG is connected and works");
                    }
                }
                Ok(server)
            }
            Err(fault) => {
                self.note(&fault).await;
                Err(Arc::new(fault))
            }
        }
    }

    fn begin(self: &Arc<Self>) -> Attempt {
        let running = tokio::spawn(Arc::clone(self).attempt());
        async move {
            running.await.unwrap_or_else(|_| {
                Err(Arc::new(StartFault::new(
                    Error::ProtocolFailed {
                        detail: "the start of OwnPG hit an internal error".to_owned(),
                    },
                    None,
                )))
            })
        }
        .boxed()
        .shared()
    }
}

impl StdioFront {
    #[must_use]
    pub fn new(plan: StartPlan) -> Self {
        Self {
            starter: Arc::new(Starter {
                plan,
                state: Mutex::default(),
                log: log_stream::LogStream::new(false),
            }),
            server: OnceLock::new(),
            every_route: OnceLock::new(),
            peers: Mutex::default(),
            was_opened: AtomicBool::new(false),
            has_heard_a_stop_signal: AtomicBool::new(false),
            opened_at: Instant::now(),
        }
    }

    #[must_use]
    pub fn of(server: Arc<Server>) -> Self {
        let settings = Arc::clone(server.engine().settings());
        let front = Self::new(StartPlan {
            read_settings: Arc::new(move || Ok((Settings::clone(&settings), Vec::new()))),
            hints: Hints::default(),
            principal: server.principal.clone(),
            data_dir: Some(server.engine().settings().paths.data_dir.clone()),
            skill_problems: Vec::new(),
            program: None,
        });
        drop(front.starter.log.follow(server.notices()));
        let _ = front.server.set(server);
        front
    }

    pub fn begin(&self) {
        if self.server.get().is_none() {
            drop(self.latest_attempt());
        }
    }

    #[must_use]
    pub fn was_opened(&self) -> bool {
        self.was_opened.load(Ordering::Relaxed)
    }

    #[must_use]
    pub fn has_heard_a_stop_signal(&self) -> bool {
        self.has_heard_a_stop_signal.load(Ordering::Relaxed)
    }

    pub(super) fn note_a_stop_signal(&self) {
        self.has_heard_a_stop_signal.store(true, Ordering::Relaxed);
    }

    fn latest_attempt(&self) -> Attempt {
        let mut state = self.starter.state();
        state
            .attempt
            .get_or_insert_with(|| self.starter.begin())
            .clone()
    }

    fn attempt_for_a_call(&self) -> Attempt {
        let mut state = self.starter.state();
        if let Some(attempt) = &state.attempt {
            let is_worn = matches!(
                attempt.peek(),
                Some(Err(fault)) if fault.failed_at.elapsed() >= TRY_AGAIN_AFTER
            );
            if !is_worn {
                return attempt.clone();
            }
        }
        let attempt = self.starter.begin();
        state.attempt = Some(attempt.clone());
        attempt
    }

    async fn settle(&self, attempt: Attempt) -> std::result::Result<Arc<Server>, Arc<StartFault>> {
        let server = attempt.await?;
        if self.server.set(Arc::clone(&server)).is_ok() {
            self.tell_that_the_tools_are_ready().await;
        }
        Ok(server)
    }

    pub async fn first_attempt(&self) -> std::result::Result<Arc<Server>, Arc<StartFault>> {
        if let Some(server) = self.server.get() {
            return Ok(Arc::clone(server));
        }
        self.settle(self.latest_attempt()).await
    }

    async fn ready(&self) -> std::result::Result<Arc<Server>, Arc<StartFault>> {
        if let Some(server) = self.server.get() {
            return Ok(Arc::clone(server));
        }
        self.settle(self.attempt_for_a_call()).await
    }

    async fn opened(&self) -> std::result::Result<Arc<Server>, Option<Arc<StartFault>>> {
        let left = OPENING_WAIT.saturating_sub(self.opened_at.elapsed());
        match tokio::time::timeout(left, self.first_attempt()).await {
            Ok(outcome) => outcome.map_err(Some),
            Err(_) => Err(None),
        }
    }

    async fn tell_that_the_tools_are_ready(&self) {
        let peers = std::mem::take(&mut *self.peers.lock().unwrap_or_else(PoisonError::into_inner));
        for peer in peers {
            if let Err(error) = peer.notify_tool_list_changed().await {
                tracing::debug!(%error, "the change of the tool list was not delivered");
            }
        }
    }

    async fn follow_the_tools_for(&self, peer: &Peer<RoleServer>) {
        if self.server.get().is_some() {
            return;
        }
        self.peers
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(peer.clone());
        if self.server.get().is_some() {
            self.tell_that_the_tools_are_ready().await;
        }
    }

    fn every_route(&self) -> &[Route] {
        self.every_route
            .get_or_init(|| tools::all_routes().unwrap_or_default())
    }

    fn routes_before_the_start(&self, settings: Option<&Settings>) -> Vec<Route> {
        self.every_route()
            .iter()
            .filter(|route| settings.is_none_or(|settings| route.spec.loads_for(settings)))
            .cloned()
            .collect()
    }

    fn boards(&self) -> Vec<Arc<NoticeBoard>> {
        self.starter.state().every_board()
    }

    fn opening_without_a_server(&self, fault: Option<&StartFault>) -> String {
        let caller = &self.starter.plan.principal.name;
        let mut problems: Vec<Problem> = Vec::new();
        for board in self.boards() {
            board.begin_session(caller);
            problems.extend(board.opening_problems(caller));
        }
        let settings = fault.and_then(|fault| fault.settings.as_deref());
        let routes = self.routes_before_the_start(settings);
        let rules = settings
            .map(|settings| {
                opening::rules_for(settings, Transport::Stdio, |tool| {
                    routes.iter().any(|route| route.spec.name == tool)
                })
            })
            .unwrap_or_else(|| {
                "OwnPG manages the databases of one PostgreSQL server. The resource skill://ownpg/SKILL.md says how to work with it."
                    .to_owned()
            });
        let state = match fault.map(StartFault::as_error) {
            None => STILL_STARTING.to_owned(),
            Some(error) => {
                problems
                    .retain(|problem| problem.code != START.code && problem.code != DATABASE.code);
                format!(
                    "{error} (code {}). Every tool answers with this until it is fixed, so tell the user now. Fix: {}",
                    error.id(),
                    error.remedy()
                )
            }
        };
        format!("{state}\n\n{}", opening::with_problems(&rules, problems))
    }

    async fn opening_instructions(&self) -> String {
        self.was_opened.store(true, Ordering::Relaxed);
        match self.opened().await {
            Ok(server) => server.opening_instructions(&self.starter.plan.principal),
            Err(fault) => self.opening_without_a_server(fault.as_deref()),
        }
    }

    async fn answer_without_a_server(&self, name: &str, fault: &StartFault) -> CallToolResponse {
        let caller = self.starter.plan.principal.name.clone();
        let (boards, wants_all) = (self.boards(), name == crate::tool_specs::PG_DOCTOR.name);
        let problems = off_the_runtime(move || {
            let mut problems: Vec<Problem> = Vec::new();
            for board in boards {
                let news = board.take_news_for(&caller, &[]);
                if wants_all {
                    problems.extend(board.problems_for(&caller));
                    continue;
                }
                let mut open = board.problems_for(&caller);
                open.retain(|problem| {
                    problem.is_open
                        && (problem.code == START.code || problem.code == DATABASE.code)
                        && !news.contains(problem)
                });
                problems.extend(news);
                problems.extend(open);
            }
            problems
        })
        .await
        .unwrap_or_default();
        let failure = fault
            .as_failure_of(name)
            .with_remarks(problems.into_iter().map(|problem| {
                if problem.is_open && (problem.code == START.code || problem.code == DATABASE.code)
                {
                    Remark::beside_its_error(problem)
                } else {
                    Remark::from(problem)
                }
            }));
        CallToolResponse::Complete(failure.into_call_result())
    }

    async fn with_news_of_the_start(
        &self,
        mut answer: CallToolResponse,
        server: &Server,
    ) -> CallToolResponse {
        let mut boards = self.boards();
        boards.retain(|board| !Arc::ptr_eq(board, server.notices()));
        let CallToolResponse::Complete(call_result) = &mut answer else {
            return answer;
        };
        if boards.is_empty() {
            return answer;
        }
        let caller = self.starter.plan.principal.name.clone();
        let news = off_the_runtime(move || {
            boards
                .iter()
                .flat_map(|board| board.take_news_for(&caller, &[]))
                .collect::<Vec<Problem>>()
        })
        .await
        .unwrap_or_default();
        let remarks: Vec<Remark> = news.into_iter().map(Remark::from).collect();
        tools::add_remarks(call_result, &remarks);
        answer
    }

    async fn served(&self) -> std::result::Result<Arc<Server>, ErrorData> {
        self.ready().await.map_err(|fault| {
            super::error_data(ErrorCode::INTERNAL_ERROR, &fault.as_error(), Vec::new())
        })
    }

    pub(super) fn note_a_broken_handshake(&self, cause: &str) {
        for board in self.boards() {
            board.happened(
                START
                    .report("a client broke off while the session was opened")
                    .because(cause)
                    .with_effect("that session had no tools")
                    .with_remedy("start OwnPG from an MCP client; its log names what it sent"),
            );
        }
    }

    pub async fn shutdown(&self) {
        let last = self.starter.state().attempt.clone();
        let server = match (self.server.get(), last) {
            (Some(server), _) => Some(Arc::clone(server)),
            (None, Some(attempt)) => attempt.peek().and_then(|outcome| outcome.clone().ok()),
            (None, None) => None,
        };
        if let Some(server) = server {
            server.shutdown().await;
        }
    }
}

impl ServerHandler for StdioFront {
    fn get_info(&self) -> ServerConfig {
        self.server.get().map_or_else(
            || opening::server_info(Transport::Stdio),
            |server| server.get_info(),
        )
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
        let instructions = self.opening_instructions().await;
        self.follow_the_tools_for(&context.peer).await;
        let mut opened = self.negotiate_initialize(&request)?;
        opened.instructions = Some(instructions);
        Ok(opened)
    }

    async fn discover(
        &self,
        _context: RequestContext<RoleServer>,
    ) -> std::result::Result<DiscoverResult, ErrorData> {
        let instructions = self.opening_instructions().await;
        Ok(DiscoverResult::from_server_info(
            self.supported_protocol_versions().into_owned(),
            self.get_info().with_instructions(instructions),
        ))
    }

    #[allow(deprecated)]
    async fn set_level(
        &self,
        request: rmcp::model::SetLevelRequestParams,
        context: RequestContext<RoleServer>,
    ) -> std::result::Result<(), ErrorData> {
        self.starter.log.set_least(&context.peer, request.level);
        Ok(())
    }

    async fn list_tools(
        &self,
        request: Option<PaginatedRequestParams>,
        context: RequestContext<RoleServer>,
    ) -> std::result::Result<ListToolsResult, ErrorData> {
        match self.opened().await {
            Ok(server) => server.list_tools(request, context).await,
            Err(fault) => {
                let settings = fault.as_deref().and_then(|fault| fault.settings.as_deref());
                let listed = self
                    .routes_before_the_start(settings)
                    .into_iter()
                    .map(|route| route.brief)
                    .collect();
                Ok(ListToolsResult::with_all_items(listed)
                    .with_ttl_ms(0)
                    .with_cache_scope(CacheScope::Private))
            }
        }
    }

    fn get_tool(&self, name: &str) -> Option<Tool> {
        match self.server.get() {
            Some(server) => server.get_tool(name),
            None => self
                .every_route()
                .iter()
                .find(|route| route.spec.name == name)
                .map(|route| route.tool.clone()),
        }
    }

    async fn call_tool(
        &self,
        request: CallToolRequestParams,
        context: RequestContext<RoleServer>,
    ) -> std::result::Result<CallToolResponse, ErrorData> {
        match self.ready().await {
            Ok(_) if context.ct.is_cancelled() => Err(ErrorData::internal_error(
                "the call was cancelled before OwnPG was ready, so nothing ran",
                None,
            )),
            Ok(server) => {
                let answer = server.call_tool(request, context).await?;
                Ok(self.with_news_of_the_start(answer, &server).await)
            }
            Err(fault) => Ok(self.answer_without_a_server(&request.name, &fault).await),
        }
    }

    async fn list_resources(
        &self,
        request: Option<PaginatedRequestParams>,
        context: RequestContext<RoleServer>,
    ) -> std::result::Result<ListResourcesResult, ErrorData> {
        match self.opened().await {
            Ok(server) => server.list_resources(request, context).await,
            Err(_) => Ok(resources::list_skill_only()),
        }
    }

    async fn list_resource_templates(
        &self,
        request: Option<PaginatedRequestParams>,
        context: RequestContext<RoleServer>,
    ) -> std::result::Result<ListResourceTemplatesResult, ErrorData> {
        match self.opened().await {
            Ok(server) => server.list_resource_templates(request, context).await,
            Err(_) => Ok(resources::list_templates(|_| true)),
        }
    }

    async fn read_resource(
        &self,
        request: ReadResourceRequestParams,
        context: RequestContext<RoleServer>,
    ) -> std::result::Result<ReadResourceResponse, ErrorData> {
        if self.server.get().is_none() {
            let without_a_server: Option<ReadResourceResult> =
                if request.uri == crate::skill::SKILL_URI {
                    Some(crate::skill::read(&request.uri)?)
                } else {
                    resources::guided_tool(&request.uri)
                        .and_then(|name| {
                            self.every_route()
                                .iter()
                                .find(|route| route.spec.name == name)
                        })
                        .map(|route| resources::guide_of(route, &request.uri))
                        .transpose()?
                };
            if let Some(contents) = without_a_server {
                return Ok(ReadResourceResponse::Complete(contents));
            }
        }
        self.served().await?.read_resource(request, context).await
    }

    async fn list_skills(
        &self,
        _request: Option<PaginatedRequestParams>,
        _context: RequestContext<RoleServer>,
    ) -> std::result::Result<ListSkillsResult, ErrorData> {
        Ok(super::skills_listed())
    }

    async fn get_skill(
        &self,
        request: GetSkillRequestParams,
        _context: RequestContext<RoleServer>,
    ) -> std::result::Result<GetSkillResult, ErrorData> {
        super::skill_named(&request)
    }

    async fn get_task(
        &self,
        request: GetTaskParams,
        context: RequestContext<RoleServer>,
    ) -> std::result::Result<GetTaskResult, ErrorData> {
        self.served().await?.get_task(request, context).await
    }

    async fn cancel_task(
        &self,
        request: CancelTaskParams,
        context: RequestContext<RoleServer>,
    ) -> std::result::Result<(), ErrorData> {
        self.served().await?.cancel_task(request, context).await
    }

    async fn update_task(
        &self,
        request: UpdateTaskParams,
        context: RequestContext<RoleServer>,
    ) -> std::result::Result<(), ErrorData> {
        self.served().await?.update_task(request, context).await
    }

    async fn list_prompts(
        &self,
        request: Option<PaginatedRequestParams>,
        context: RequestContext<RoleServer>,
    ) -> std::result::Result<ListPromptsResult, ErrorData> {
        match self.opened().await {
            Ok(server) => server.list_prompts(request, context).await,
            Err(fault) => {
                let settings = fault.as_deref().and_then(|fault| fault.settings.as_deref());
                let routes = self.routes_before_the_start(settings);
                Ok(prompts::list_prompts(|tool| {
                    routes.iter().any(|route| route.spec.name == tool)
                }))
            }
        }
    }

    async fn get_prompt(
        &self,
        request: GetPromptRequestParams,
        context: RequestContext<RoleServer>,
    ) -> std::result::Result<GetPromptResponse, ErrorData> {
        self.served().await?.get_prompt(request, context).await
    }

    async fn complete(
        &self,
        request: CompleteRequestParams,
        context: RequestContext<RoleServer>,
    ) -> std::result::Result<CompleteResult, ErrorData> {
        self.served().await?.complete(request, context).await
    }

    fn accepted_subscription_filter(
        &self,
        requested: &SubscriptionFilter,
    ) -> Option<SubscriptionFilter> {
        match self.server.get() {
            Some(server) => server.accepted_subscription_filter(requested),
            None => Some(requested.clone()),
        }
    }

    #[allow(deprecated)]
    async fn subscribe(
        &self,
        request: SubscribeRequestParams,
        context: RequestContext<RoleServer>,
    ) -> std::result::Result<(), ErrorData> {
        self.served().await?.subscribe(request, context).await
    }

    #[allow(deprecated)]
    async fn unsubscribe(
        &self,
        request: UnsubscribeRequestParams,
        context: RequestContext<RoleServer>,
    ) -> std::result::Result<(), ErrorData> {
        self.served().await?.unsubscribe(request, context).await
    }

    async fn listen(&self, context: SubscriptionContext) -> std::result::Result<(), ErrorData> {
        self.served().await?.listen(context).await
    }

    async fn on_cancelled(
        &self,
        notification: rmcp::model::CancelledNotificationParam,
        _context: NotificationContext<RoleServer>,
    ) {
        tracing::info!(request_id = ?notification.request_id, "the client cancelled a request");
    }

    async fn on_initialized(&self, context: NotificationContext<RoleServer>) {
        self.starter
            .log
            .add(context.peer, &self.starter.plan.principal.name);
        tracing::info!("client initialized");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_upgrade_without_a_server_names_the_way_to_run_it() {
        let fault = StartFault::new(
            Error::ConnectFailed {
                tried_addresses: vec!["127.0.0.1:5432 as boss".to_owned()],
                source: "refused".into(),
            },
            None,
        );
        let upgrade = fault.as_failure_of("pg_upgrade").remedy();
        assert!(upgrade.contains("without a reconnect"), "{upgrade}");
        let other = fault.as_failure_of("pg_count").remedy();
        assert!(!other.contains("pg_upgrade"), "{other}");
    }

    #[test]
    fn a_password_in_a_wrong_command_line_reaches_no_client() {
        let typed = "its command line is wrong: unexpected argument 'postgresql://app:hunter2@db/app' found";
        for error in [
            Error::StartFailed {
                id: crate::error::ErrorId::ArgumentInvalid,
                message: typed.to_owned(),
                remedy: "Correct the arguments.".to_owned(),
            },
            Error::ProtocolFailed {
                detail: typed.to_owned(),
            },
        ] {
            let fault = StartFault::new(error, None);
            for shown in [
                fault.message(),
                fault.as_error().to_string(),
                fault
                    .as_failure_of("pg_count")
                    .into_call_result()
                    .structured_content
                    .unwrap()
                    .to_string(),
            ] {
                assert!(!shown.contains("hunter2"), "{shown}");
                assert!(shown.contains("unexpected argument"), "{shown}");
            }
        }
    }
}
