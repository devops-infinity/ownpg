use std::io::IsTerminal as _;
use std::path::PathBuf;
use std::sync::Arc;

use ownpg_core::audit::Transport;
use ownpg_core::config::{Secret, Settings, Sources, Warning, resolve};
use ownpg_core::connect::ssh::Hints;
use ownpg_core::engine::Engine;
use ownpg_core::identity::Principal;
use ownpg_core::notices::{NoticeBoard, Report, START, listen_to_the_process};
use ownpg_core::server::stdio_front::{ReadSettings, StartFault, StartPlan, StdioFront};
use ownpg_core::server::{ProgramFile, Server, audit_sink, http, log_the_connection, stdio};
use ownpg_core::skill::{self, SkillSwitch};
use ownpg_core::{Error, ErrorId, ExitClass, Result};

use crate::build_info;
use crate::cli::{ConnectionArgs, GlobalArgs, ServeArgs};
use crate::context::{self, ProcessContext};
use crate::doctor::doctor_command;
use crate::output::{report_failure, tell};
use crate::ui::Problem;

pub(crate) fn run(
    global: &GlobalArgs,
    args: &ServeArgs,
    process: &ProcessContext,
) -> Result<ExitClass> {
    if args.http {
        return serve_http(global, args, process);
    }
    let read_settings: ReadSettings = {
        let (global, args, process) = (global.clone(), args.clone(), process.clone());
        Arc::new(move || read_settings(&global, &args, &process))
    };
    let plan = StartPlan {
        read_settings,
        hints: context::ssh_hints(&process.env),
        principal: Principal::local(process.env.os_user()),
        data_dir: Some(process.paths.data_dir.clone()),
        skill_problems: install_skill_on_start(process),
        program: program_file(),
    };
    serve_stdio(plan, |fault| {
        report_failure(&fault.error, doctor_command(&args.connection, global, None));
    })
}

fn read_settings(
    global: &GlobalArgs,
    args: &ServeArgs,
    process: &ProcessContext,
) -> Result<(Settings, Vec<Warning>)> {
    let flag_layer = context::flag_layer(&args.connection, global, Some(args))?;
    let limit = context::keychain_limit(global, process);
    let lookup = |account: &str| context::keychain_lookup_within(account, limit);
    resolve(
        flag_layer,
        Sources {
            env: &process.env,
            paths: process.paths.clone(),
            keychain: Some(&lookup),
        },
    )
}

fn program_file() -> Option<ProgramFile> {
    ProgramFile::of_this_process(build_info::version_line())
}

fn runtime_failed(error: &std::io::Error) -> Error {
    Error::ProtocolFailed {
        detail: format!("the runtime could not start: {error}"),
    }
}

fn serve_stdio(plan: StartPlan, report: impl FnOnce(&StartFault)) -> Result<ExitClass> {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|error| runtime_failed(&error))?;
    if let Some(notice) = stdio::terminal_notice() {
        tell(|page| page.sentence(notice));
    }
    let front = Arc::new(StdioFront::new(plan));
    let served = runtime.block_on(async {
        front.begin();
        if std::io::stdin().is_terminal()
            && let Err(fault) = front.first_attempt().await
        {
            return Ok(Err(fault));
        }
        let class =
            stdio::serve(Arc::clone(&front), tokio::io::stdin(), tokio::io::stdout()).await?;
        if front.was_opened() || front.has_heard_a_stop_signal() {
            return Ok(Ok(class));
        }
        let last_attempt = async {
            match front.first_attempt().await {
                Ok(server) => {
                    server.shutdown().await;
                    Ok(class)
                }
                Err(fault) => Err(fault),
            }
        };
        Ok::<_, Error>(tokio::select! {
            ended = last_attempt => ended,
            reason = stdio::shutdown_signal() => Ok(stdio::exit_for(reason)),
        })
    });
    runtime.shutdown_timeout(std::time::Duration::from_millis(200));
    match served? {
        Ok(class) => Ok(class),
        Err(fault) => {
            report(&fault);
            Ok(fault.error.exit_class())
        }
    }
}

fn plan_that_answers(
    id: ErrorId,
    message: String,
    remedy: String,
    data_dir: Option<PathBuf>,
) -> StartPlan {
    StartPlan {
        read_settings: Arc::new(move || {
            Err(Error::StartFailed {
                id,
                message: message.clone(),
                remedy: remedy.clone(),
            })
        }),
        hints: Hints::default(),
        principal: Principal::local(None),
        data_dir,
        skill_problems: Vec::new(),
        program: None,
    }
}

pub(crate) fn answer_with(error: Error) -> Result<ExitClass> {
    let plan = plan_that_answers(error.id(), error.to_string(), error.remedy(), None);
    let command = doctor_command(&ConnectionArgs::default(), &GlobalArgs::default(), None);
    let mut has_failed = false;
    let class = serve_stdio(plan, |_| {
        has_failed = true;
        report_failure(&error, command);
    })?;
    Ok(if has_failed {
        error.exit_class()
    } else {
        class
    })
}

pub(crate) fn answer_a_wrong_command_line(mistake: &Problem) {
    let Ok(process) = context::detect(&GlobalArgs::default()) else {
        return;
    };
    let plan = plan_that_answers(
        ErrorId::ArgumentInvalid,
        format!("its command line is wrong: {}", mistake.what),
        "Correct the arguments of this server in the settings of the MCP client, as `ownpg serve --help` lists them; a flag can be gone after an update.".to_owned(),
        Some(process.paths.data_dir),
    );
    if let Err(error) = serve_stdio(plan, |_| {}) {
        report_failure(&error, String::new());
    }
}

fn start_report(error: &Error) -> Report {
    START
        .report(&format!("the HTTP server did not start: {error}"))
        .because(&ownpg_core::error::cause_chain(error).join(": "))
        .with_remedy(&error.remedy())
}

fn serve_http(
    global: &GlobalArgs,
    args: &ServeArgs,
    process: &ProcessContext,
) -> Result<ExitClass> {
    let (settings, warnings) = read_settings(global, args, process).inspect_err(|error| {
        NoticeBoard::before_the_settings(&process.paths.data_dir).failing(start_report(error));
    })?;
    for warning in &warnings {
        tracing::warn!(code = warning.code, "{}", warning.message);
    }
    let settings = Arc::new(settings);
    let skill_problems = install_skill_on_start(process);
    let ssh_hints = context::ssh_hints(&process.env);
    let environment_token_text = process
        .env
        .var("OWNPG_BEARER_TOKENS")
        .map(|text| Secret::new(text.to_owned()));
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .map_err(|error| runtime_failed(&error))?;
    let notices = Arc::new(NoticeBoard::open(&settings));
    listen_to_the_process(&notices);
    let board = Arc::clone(&notices);
    let outcome = runtime.block_on(async move {
        let start = async {
            let engine = Engine::start_to_serve(Arc::clone(&settings), ssh_hints, true).await?;
            log_the_connection(&engine).await?;
            let sink = Arc::new(audit_sink(&settings)?);
            let server = Arc::new(
                Server::with_notices(
                    Arc::new(engine),
                    sink,
                    Transport::Http,
                    Principal::local(None),
                    notices,
                )
                .await?,
            );
            server.bind_self();
            server.note_skill_install(&skill_problems);
            server.note_settings(&warnings);
            server.note_updated_settings();
            if let Some(program) = program_file() {
                server.follow_the_program(program);
            }
            let gatekeeper = {
                let server = Arc::clone(&server);
                let settings = Arc::clone(&settings);
                tokio::task::spawn_blocking(move || {
                    http::Gatekeeper::build(
                        server,
                        &settings,
                        environment_token_text.as_ref().map(Secret::expose),
                        Principal::local(None),
                    )
                })
                .await
                .map_err(|error| Error::ProtocolFailed {
                    detail: format!("the HTTP gatekeeper build panicked: {error}"),
                })?
                .map(Arc::new)?
            };
            let router = http::router(Arc::clone(&gatekeeper), &settings);
            let listening = http::Listening::bind(settings.http.bind.value).await?;
            Ok::<_, Error>((listening, router, gatekeeper))
        };
        let mut signal = Box::pin(stdio::shutdown_signal());
        let started = tokio::select! {
            started = start => started,
            reason = &mut signal => {
                tracing::info!("stopped by a signal before the HTTP server was ready");
                return Ok(stdio::exit_for(reason));
            }
        };
        let (listening, router, gatekeeper) = match started {
            Ok(started) => started,
            Err(error) => {
                board.failing(start_report(&error));
                return Err(error);
            }
        };
        board.recovered(&START, "the HTTP server started");
        drop(board);
        tracing::info!(
            address = %listening.local_addr,
            auth = %settings.http.auth.mode(),
            public_url = %settings.http.public_url.value,
            "OwnPG is serving Streamable HTTP"
        );
        http::serve(
            listening,
            router,
            gatekeeper,
            signal,
            settings.http.shutdown.value,
        )
        .await
    });
    runtime.shutdown_timeout(std::time::Duration::from_millis(200));
    outcome
}

fn install_skill_on_start(process: &ProcessContext) -> Vec<String> {
    let mut problems = Vec::new();
    let switch = SkillSwitch::read(&process.env, &process.paths.data_dir);
    for notice in skill::install_on_start(process.env.home(), &switch) {
        if notice.is_warning {
            tracing::warn!("{}", notice.text);
            problems.push(notice.text);
        } else {
            tracing::info!("{}", notice.text);
        }
    }
    problems
}
