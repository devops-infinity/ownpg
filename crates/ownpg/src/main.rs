mod app;
mod audit_cmd;
mod build_info;
mod cli;
mod config_cmd;
mod context;
mod doctor;
mod guide;
mod health;
mod logging;
mod man;
mod output;
mod sbom;
mod serve;
mod skill_cmd;
mod ui;
mod update;

use std::process::ExitCode;

use crate::cli::Cli;
use crate::ui::Problem;

#[cfg(target_os = "linux")]
const PROGRAM_NOT_STARTED: u8 = 127;

fn main() -> ExitCode {
    #[cfg(target_os = "linux")]
    if let Some(reason) = ownpg_core::tied_programs::become_the_program(std::env::args_os()) {
        output::tell(|page| {
            page.error(&Problem {
                what: reason,
                ..Problem::default()
            });
        });
        return ExitCode::from(PROGRAM_NOT_STARTED);
    }
    ownpg_core::tied_programs::this_program_is_a_starter();
    install_panic_hook();
    let args = match Cli::parse_args() {
        Ok(args) => args,
        Err(exit_code) => return exit_code,
    };
    match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| app::run(args))) {
        Ok(class) => ExitCode::from(class.code()),
        Err(panic) => {
            ownpg_core::notices::save_what_waits();
            std::panic::resume_unwind(panic)
        }
    }
}

fn install_panic_hook() {
    let previous = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |panic_details| {
        let place = panic_details.location().map_or_else(String::new, |place| {
            format!("{}:{}", place.file(), place.line())
        });
        ownpg_core::notices::note_internal_error(&place);
        let has_backtrace = backtrace_requested();
        tracing::error!(panic = %panic_details, "ownpg stopped unexpectedly; this is a bug");
        output::tell(|page| page.error(&panic_problem(panic_details, has_backtrace)));
        if has_backtrace {
            previous(panic_details);
        }
    }));
}

fn panic_problem(panic_details: &std::panic::PanicHookInfo<'_>, has_backtrace: bool) -> Problem {
    Problem {
        what: format!(
            "ownpg {} stopped unexpectedly; this is a bug",
            build_info::version_line()
        ),
        causes: if has_backtrace {
            Vec::new()
        } else {
            vec![panic_details.to_string()]
        },
        fix: "Report it with these lines at:".to_owned(),
        commands: vec![build_info::ISSUES_URL.to_owned()],
        ..Problem::default()
    }
}

fn backtrace_requested() -> bool {
    std::env::var("RUST_BACKTRACE").is_ok_and(|backtrace_setting| backtrace_setting != "0")
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use super::*;

    fn report_of(has_backtrace: bool, message: &'static str) -> String {
        let captured: Arc<Mutex<String>> = Arc::new(Mutex::new(String::new()));
        let captured_for_hook = Arc::clone(&captured);
        let previous = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |panic_details| {
            let mut page = ui::Page::new(None);
            page.error(&panic_problem(panic_details, has_backtrace));
            if let Ok(mut text) = captured_for_hook.lock() {
                text.push_str(&page.finish());
            }
        }));
        let caught = std::panic::catch_unwind(|| panic!("{message}"));
        std::panic::set_hook(previous);
        assert!(caught.is_err());
        captured
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .clone()
    }

    #[test]
    fn the_panic_report_carries_the_raw_line_only_without_a_backtrace() {
        let plain = report_of(false, "a deliberate test panic");
        assert!(plain.contains("stopped unexpectedly"), "{plain}");
        assert!(plain.contains("a deliberate test panic"), "{plain}");
        assert!(plain.contains(file!()), "{plain}");
        assert!(plain.contains(build_info::ISSUES_URL), "{plain}");
        let traced = report_of(true, "a second deliberate test panic");
        assert!(traced.contains("stopped unexpectedly"), "{traced}");
        assert!(!traced.contains("panicked at"), "{traced}");
    }
}
