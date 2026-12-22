use std::io;

use ownpg_core::error::cause_chain;
use ownpg_core::{Error, Result};
use serde::Serialize;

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
        Error::ConfigMalformed { .. } => with(
            "Fix the line named above. A fresh example:",
            "ownpg config init --dry-run".to_owned(),
        ),
        Error::ProfileUnknown { known_names, .. } if known_names.is_empty() => {
            with("Write a first profile:", "ownpg config init".to_owned())
        }
        Error::UpdateCheckFailed { .. } => with(
            "Check the network and the release page, then ask again:",
            "ownpg update".to_owned(),
        ),
        Error::ArgumentInvalid { argument, .. } => (
            format!("Run the command with --help to see what `{argument}` accepts."),
            None,
        ),
        _ => (error.remedy(), None),
    }
}

pub(crate) fn shell_word(text: &str) -> String {
    let is_plain = |character: char| {
        character.is_ascii_alphanumeric() || matches!(character, '/' | '.' | '_' | '-' | ':' | '@')
    };
    if !text.is_empty() && text.chars().all(is_plain) {
        text.to_owned()
    } else {
        format!("'{}'", text.replace('\'', r"'\''"))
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
    fn a_shell_word_is_quoted_only_when_it_has_to_be() {
        assert_eq!(shell_word("/home/sam/a-b.toml"), "/home/sam/a-b.toml");
        assert_eq!(shell_word("/home/sam o'neil/a"), r"'/home/sam o'\''neil/a'");
        assert_eq!(shell_word("$(id)"), "'$(id)'");
        assert_eq!(shell_word(""), "''");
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
