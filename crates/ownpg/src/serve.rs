use std::io::Write;
use std::sync::Arc;

use ownpg_core::audit::Transport;
use ownpg_core::config::{Settings, Sources, resolve};
use ownpg_core::engine::Engine;
use ownpg_core::identity::Principal;
use ownpg_core::server::{Server, audit_sink, http, stdio};
use ownpg_core::skill::{self, SkillChange, SkillTarget};
use ownpg_core::{Error, ExitClass, Result};

use crate::cli::{GlobalArgs, ServeArgs};
use crate::context::{self, ProcessContext};

pub(crate) fn run(
    global: &GlobalArgs,
    args: &ServeArgs,
    process: &ProcessContext,
) -> Result<ExitClass> {
    let flag_layer = context::flag_layer(&args.connection, global, Some(args))?;
    let lookup = context::keychain_lookup;
    let (settings, warnings) = resolve(
        flag_layer,
        Sources {
            env: &process.env,
            paths: process.paths.clone(),
            keychain: Some(&lookup),
        },
    )?;
    for warning in &warnings {
        tracing::warn!(code = warning.code, "{}", warning.message);
    }
    let settings = Arc::new(settings);
    install_skill_on_start(process, &settings);
    let ssh_hints = context::ssh_hints(&process.env);
    let principal = Principal::local(process.env.os_user());
    let runtime = if args.http {
        tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()
    } else {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
    }
    .map_err(|error| Error::ProtocolFailed {
        detail: format!("the runtime could not start: {error}"),
    })?;
    let environment_token_text = process.env.var("OWNPG_BEARER_TOKENS").map(str::to_owned);
    let over_http = args.http;
    if !over_http && let Some(notice) = stdio::terminal_notice() {
        let mut stderr = std::io::stderr().lock();
        let _ = writeln!(stderr, "{notice}");
    }
    let outcome = runtime.block_on(async move {
        let engine = if over_http {
            Engine::start_pooled(Arc::clone(&settings), ssh_hints).await?
        } else {
            Engine::start(Arc::clone(&settings), ssh_hints).await?
        };
        let details = engine.details().await;
        if let Some(warning) = details.tls_warning() {
            tracing::warn!("{warning}");
        }
        if let Some(warning) = engine.role().await?.warning() {
            tracing::warn!("{warning}");
        }
        tracing::info!(
            target = %details.target,
            database = %details.database,
            schema = %settings.schema.value,
            mode = %settings.mode.value,
            "connected"
        );
        let sink = Arc::new(audit_sink(&settings)?);
        if over_http {
            let server = Arc::new(
                Server::new(
                    Arc::new(engine),
                    sink,
                    Transport::Http,
                    Principal::local(None),
                )
                .await?,
            );
            server.bind_self();
            let gatekeeper = {
                let server = Arc::clone(&server);
                let settings = Arc::clone(&settings);
                let environment_token_text = environment_token_text.clone();
                tokio::task::spawn_blocking(move || {
                    http::Gatekeeper::build(
                        server,
                        &settings,
                        environment_token_text.as_deref(),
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
            tracing::info!(
                address = %listening.local_addr,
                auth = %settings.http.auth.mode(),
                public_url = %settings.http.public_url.value,
                "OwnPG is serving Streamable HTTP"
            );
            return http::serve(
                listening,
                router,
                gatekeeper,
                http::shutdown_signal(),
                settings.http.shutdown.value,
            )
            .await;
        }
        let server =
            Arc::new(Server::new(Arc::new(engine), sink, Transport::Stdio, principal).await?);
        server.bind_self();
        stdio::serve(server, tokio::io::stdin(), tokio::io::stdout()).await
    });
    runtime.shutdown_timeout(std::time::Duration::from_millis(200));
    outcome
}

fn install_skill_on_start(process: &ProcessContext, settings: &Settings) {
    if !skill_auto_install_on(process, settings) {
        return;
    }
    match skill::install(SkillTarget::Auto, process.env.home(), false) {
        Ok(installed) => {
            for install in installed {
                if install.change != SkillChange::Unchanged {
                    tracing::info!(
                        file = %install.file.display(),
                        "the agent skill was installed; the client reads it on its next start"
                    );
                }
            }
        }
        Err(error) => {
            tracing::warn!(
                %error,
                "the agent skill was not installed; run: ownpg skill install --to auto"
            );
        }
    }
}

fn skill_auto_install_on(process: &ProcessContext, settings: &Settings) -> bool {
    let is_off = |text: &str| matches!(text.trim(), "off" | "0" | "false");
    if process
        .env
        .var("OWNPG_SKILL_AUTO_INSTALL")
        .is_some_and(is_off)
    {
        return false;
    }
    let switch = settings.paths.data_dir.join("skill-auto-install");
    match std::fs::read_to_string(switch) {
        Ok(text) => !is_off(&text),
        Err(_) => true,
    }
}
