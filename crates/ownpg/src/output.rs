use std::io::{self, IsTerminal as _};
use std::sync::mpsc;
use std::time::Duration;

use ownpg_core::config::shell_word;
use ownpg_core::error::{CALLERS_FILE, cause_chain};
use ownpg_core::{Error, Result};
use serde::Serialize;

use crate::cli::GlobalArgs;
use crate::context::command_for;
use crate::ui::{self, Page, Problem, Stream};

pub(crate) const FORMAT_VERSION: u32 = 1;

pub(crate) fn stdout_error(source: io::Error) -> Error {
    Error::OutputUnwritable {
        target: "stdout".to_owned(),
        source,
    }
}

pub(crate) fn page() -> Page {
    Page::new(ui::width(Stream::Stdout))
}

pub(crate) fn show(page: Page) -> Result<()> {
    ui::print(&page.finish()).map_err(stdout_error)
}

pub(crate) fn show_raw(bytes: &[u8]) -> Result<()> {
    ui::print_raw(bytes).map_err(stdout_error)
}

pub(crate) fn show_json(document: &impl Serialize) -> Result<()> {
    let mut rendered =
        serde_json::to_vec_pretty(document).map_err(|error| Error::ProtocolFailed {
            detail: format!("the JSON output could not be written: {error}"),
        })?;
    rendered.push(b'\n');
    show_raw(&rendered)
}

pub(crate) fn tell(render: impl FnOnce(&mut Page)) {
    let mut page = Page::new(ui::width(Stream::Stderr));
    render(&mut page);
    ui::note(&page.finish());
}

const LATE: Duration = Duration::from_secs(1);

#[derive(Debug)]
pub(crate) struct Waiting {
    _until: Option<mpsc::Sender<()>>,
}

pub(crate) fn waiting_for(global: &GlobalArgs, words: String) -> Waiting {
    if global.quiet || !io::stderr().is_terminal() {
        return Waiting { _until: None };
    }
    let (until, is_done) = mpsc::channel();
    std::thread::spawn(move || {
        say_when_late(&is_done, LATE, || tell(|page| page.sentence(&words)))
    });
    Waiting {
        _until: Some(until),
    }
}

fn say_when_late(is_done: &mpsc::Receiver<()>, limit: Duration, say: impl FnOnce()) {
    if is_done.recv_timeout(limit) == Err(mpsc::RecvTimeoutError::Timeout) {
        say();
    }
}

pub(crate) fn report_error(error: &Error) {
    tell(|page| page.error(&problem_of(error)));
}

pub(crate) fn report_failure(error: &Error, doctor_command: String) {
    let mut problem = problem_of(error);
    if matches!(error, Error::ConnectFailed { .. }) {
        problem.fix.push_str(" Every check in one report:");
        problem.commands.push(doctor_command);
    }
    tell(|page| page.error(&problem));
}

pub(crate) fn error_json(error: &Error) -> serde_json::Value {
    let problem = problem_of(error);
    serde_json::json!({
        "code": problem.code,
        "message": problem.what,
        "causes": problem.causes,
        "fix": problem.fix,
        "commands": problem.commands,
    })
}

pub(crate) fn problem_of(error: &Error) -> Problem {
    let (fix, command) = advice(error);
    let (what, causes) = match error {
        Error::ServerNotReady { url, detail } => (
            format!("the server at {url} is not ready"),
            vec![detail.clone()],
        ),
        _ => (error.to_string(), cause_chain(error)),
    };
    Problem {
        what,
        causes,
        tried: match error {
            Error::ConnectFailed {
                tried_addresses, ..
            } => tried_addresses.clone(),
            _ => Vec::new(),
        },
        fix,
        commands: command.into_iter().collect(),
        code: error.id().to_string(),
        ..Problem::default()
    }
}

fn advice(error: &Error) -> (String, Option<String>) {
    let with = |words: &str, command: String| (words.to_owned(), Some(command));
    match error {
        Error::ConnectFailed { .. } => (
            "Check that PostgreSQL runs on that address and lets this role in.".to_owned(),
            None,
        ),
        Error::ConfigPermissions { path, .. } => with(
            "Let only your own user read the file:",
            format!("chmod 600 {}", shell_word(&path.display().to_string())),
        ),
        Error::ConfigMalformed { path, .. }
            if path.file_name().is_none_or(|name| name != CALLERS_FILE) =>
        {
            with(
                "Fix the line named above. A fresh example:",
                "ownpg config init --dry-run".to_owned(),
            )
        }
        Error::ProfileUnknown {
            known_names, path, ..
        } if known_names.is_empty() => {
            with("Write a first profile:", command_for(path, "config init"))
        }
        Error::ArgumentInvalid { argument, .. } => (
            format!("Run the command with --help to see what `{argument}` accepts."),
            None,
        ),
        _ => (error.remedy(), None),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_stdout_failure_carries_the_output_error_id() {
        let error = stdout_error(io::Error::from(io::ErrorKind::PermissionDenied));
        assert_eq!(error.id().as_str(), "output.unwritable");
    }

    #[test]
    fn a_damaged_callers_file_is_not_answered_with_a_profile_example() {
        let malformed = |name: &str| {
            problem_of(&Error::ConfigMalformed {
                path: name.into(),
                line: None,
                detail: "a comma is missing".to_owned(),
            })
        };
        let callers = malformed("/data/callers.json");
        assert!(callers.fix.contains("callers"), "{}", callers.fix);
        assert_eq!(callers.commands, Vec::<String>::new());
        let profiles = malformed("/config/profiles.toml");
        assert_eq!(profiles.commands, ["ownpg config init --dry-run"]);
    }

    #[test]
    fn a_first_profile_goes_into_the_file_that_was_asked_for() {
        let problem = problem_of(&Error::ProfileUnknown {
            name: "local".to_owned(),
            path: "/srv/p.toml".into(),
            known_names: Vec::new(),
        });
        assert_eq!(problem.commands, ["ownpg config init --config /srv/p.toml"]);
    }

    #[test]
    fn a_wait_is_named_only_when_it_takes_long() {
        let mut said = 0;
        let (until, is_done) = mpsc::channel();
        say_when_late(&is_done, Duration::from_millis(5), || said += 1);
        assert_eq!(said, 1);
        drop(until);
        say_when_late(&is_done, Duration::from_secs(60), || said += 1);
        assert_eq!(said, 1);
    }

    #[test]
    fn a_command_line_error_points_at_the_help_and_not_at_a_tool_schema() {
        let problem = problem_of(&Error::ArgumentInvalid {
            argument: "--no-input".to_owned(),
            detail: "not usable".to_owned(),
        });
        assert!(problem.fix.contains("--help"), "{}", problem.fix);
        assert!(!problem.fix.contains("schema"), "{}", problem.fix);
    }

    #[test]
    fn a_failed_connection_names_the_cause_and_the_addresses() {
        let problem = problem_of(&Error::ConnectFailed {
            tried_addresses: vec!["127.0.0.1:1 as app".to_owned()],
            source: "refused".into(),
        });
        assert_eq!(problem.causes, ["refused"]);
        assert_eq!(problem.tried, ["127.0.0.1:1 as app"]);
        assert_eq!(problem.code, "connect.failed");
    }
}
