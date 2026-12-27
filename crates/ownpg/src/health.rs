use std::net::SocketAddr;
use std::time::Duration;

use ownpg_core::config::{FlagLayer, HttpFlags, Sources, resolve_bind};
use ownpg_core::server::http::{LIVE_PATH, READY_PATH, probe};
use ownpg_core::{Error, ExitClass, Result};
use serde_json::{Value, json};

use crate::cli::{HealthArgs, OutputFormatOption};
use crate::context::ProcessContext;
use crate::output::{FORMAT_VERSION, error_json, page, report_error, show, show_json};
use crate::ui::Status;

struct Answered {
    server: SocketAddr,
    words: String,
}

pub(crate) fn run(args: &HealthArgs, process: &ProcessContext) -> Result<ExitClass> {
    let checked = check(args, process);
    let class = if checked.is_ok() {
        ExitClass::Success
    } else {
        ExitClass::Runtime
    };
    match (args.output.format, &checked) {
        (OutputFormatOption::Json, checked) => show_json(&as_json(args.live, checked))?,
        (OutputFormatOption::Text, Ok(answered)) => {
            let mut page = page();
            page.result(
                Status::Ok,
                &format!("The server at {} is {}.", answered.server, answered.words),
            );
            show(page)?;
        }
        (OutputFormatOption::Text, Err(error)) => report_error(error),
    }
    Ok(class)
}

fn as_json(is_live_only: bool, checked: &Result<Answered>) -> Value {
    let answered = checked.as_ref().ok();
    json!({
        "format_version": FORMAT_VERSION,
        "checked": if is_live_only { "live" } else { "ready" },
        "has_passed": answered.is_some(),
        "server": answered.map(|answered| answered.server.to_string()),
        "answer": answered.map(|answered| &answered.words),
        "error": checked.as_ref().err().map(error_json),
    })
}

fn check(args: &HealthArgs, process: &ProcessContext) -> Result<Answered> {
    let flag_layer = FlagLayer {
        http: HttpFlags {
            enabled: true,
            bind: args.bind.clone(),
            auth: None,
        },
        ..FlagLayer::default()
    };
    let bind = resolve_bind(
        &flag_layer,
        &Sources {
            env: &process.env,
            paths: process.paths.clone(),
            keychain: None,
        },
    )?;
    let path = if args.live { LIVE_PATH } else { READY_PATH };
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|error| Error::ProtocolFailed {
            detail: format!("the runtime could not start: {error}"),
        })?;
    let words = runtime.block_on(probe(bind, path, Duration::from_secs(args.timeout_seconds)))?;
    Ok(Answered {
        server: bind,
        words,
    })
}
