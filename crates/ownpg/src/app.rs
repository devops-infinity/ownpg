use ownpg_core::{Error, ExitClass, Result};

use crate::cli::{
    Cli, Command, ConnectionArgs, OutputFormatOption, ServeArgs, ShellOption, VersionArgs, command,
};
use crate::output::{
    FORMAT_VERSION, page, report_failure, show, show_json, show_raw, stdout_error,
};
use crate::ui::Row;
use crate::{
    audit_cmd, build_info, config_cmd, context, doctor, health, logging, serve, skill_cmd, update,
};

pub(crate) fn run(args: Cli) -> ExitClass {
    let doctor_command = match &args.command {
        Some(Command::Serve(serve_args)) => {
            doctor::doctor_command(&serve_args.connection, &args.global, None)
        }
        _ => doctor::doctor_command(&ConnectionArgs::default(), &args.global, None),
    };
    match dispatch(args) {
        Ok(class) => class,
        Err(error) => {
            report_failure(&error, doctor_command);
            error.exit_class()
        }
    }
}

fn trace_endpoint_of(
    command: &Option<Command>,
    process: &context::ProcessContext,
) -> Option<String> {
    let connection = match command {
        Some(Command::Serve(serve_args)) => Some(&serve_args.connection),
        Some(Command::Doctor(doctor_args)) => Some(&doctor_args.connection),
        _ => None,
    };
    ownpg_core::config::trace_endpoint(
        connection.and_then(|connection| connection.profile.as_deref()),
        &ownpg_core::config::Sources {
            env: &process.env,
            paths: process.paths.clone(),
            keychain: None,
        },
    )
}

fn serves_over_stdio(command: &Option<Command>) -> bool {
    match command {
        None => true,
        Some(Command::Serve(serve_args)) => !serve_args.http,
        Some(_) => false,
    }
}

fn dispatch(args: Cli) -> Result<ExitClass> {
    match &args.command {
        Some(Command::Man { command_words }) => return show_manual(command_words),
        Some(Command::Skill(skill_args)) => return skill_cmd::run(&args.global, skill_args),
        Some(Command::Sbom) => return show_sbom(),
        Some(Command::Completions { shell }) => return show_completions(*shell),
        Some(Command::Version(version_args)) => return show_version(version_args),
        _ => {}
    }
    let over_stdio = serves_over_stdio(&args.command);
    let process = match context::detect(&args.global) {
        Ok(process) => process,
        Err(error) if over_stdio => return serve::answer_with(error),
        Err(error) => return Err(error),
    };
    ownpg_core::config::upkeep::bring_up_to_date(&process.paths);
    let is_human_output = !matches!(args.command, None | Some(Command::Serve(_)));
    let trace_endpoint = trace_endpoint_of(&args.command, &process);
    let _log_guard = logging::init(
        &args.global,
        &process.paths,
        is_human_output,
        trace_endpoint.as_deref(),
    )?;
    match args.command {
        None => serve::run(&args.global, &ServeArgs::default(), &process),
        Some(Command::Serve(serve_args)) => serve::run(&args.global, &serve_args, &process),
        Some(Command::Doctor(doctor_args)) => doctor::run(&args.global, &doctor_args, &process),
        Some(Command::Health(health_args)) => health::run(&health_args, &process),
        Some(Command::Config(config)) => config_cmd::run(&args.global, &config, &process),
        Some(Command::Audit(crate::cli::AuditCommand::Verify { path })) => audit_cmd::verify(&path),
        Some(Command::Audit(crate::cli::AuditCommand::Export(args))) => audit_cmd::export(&args),
        Some(Command::Update(update_args)) => update::run(&update_args),
        Some(
            Command::Man { .. }
            | Command::Completions { .. }
            | Command::Skill(..)
            | Command::Sbom
            | Command::Version(..),
        ) => Ok(ExitClass::Success),
    }
}

fn show_version(args: &VersionArgs) -> Result<ExitClass> {
    let version = ownpg_core::VERSION;
    match args.output.format {
        OutputFormatOption::Json => show_json(&serde_json::json!({
            "format_version": FORMAT_VERSION,
            "version": version,
            "commit": build_info::COMMIT,
            "built": build_info::DATE,
        }))?,
        OutputFormatOption::Text => {
            let mut page = page();
            page.record(&[(
                "",
                vec![
                    Row::new("Version", version),
                    Row::new("Commit", build_info::COMMIT),
                    Row::new("Built", build_info::DATE),
                ],
            )]);
            show(page)?;
        }
    }
    Ok(ExitClass::Success)
}

fn show_manual(command_words: &[String]) -> Result<ExitClass> {
    let root = command(None);
    let mut current = root.clone();
    let mut walked_steps: Vec<String> = Vec::new();
    for step in command_words {
        let Some(found) = current
            .get_subcommands()
            .find(|subcommand| subcommand.get_name() == step)
        else {
            let known_names = current
                .get_subcommands()
                .map(|subcommand| subcommand.get_name().to_owned())
                .collect();
            return Err(Error::CommandUnknown {
                name: step.clone(),
                known_names,
            });
        };
        let next = found.clone();
        current = next;
        walked_steps.push(step.clone());
    }

    let walked_path = walked_steps.join(" ");
    let page = if walked_steps.is_empty() {
        root
    } else {
        let titled = format!("ownpg-{}", walked_steps.join("-"));
        let leaked: &'static str = Box::leak(titled.into_boxed_str());
        current.name(leaked).version(ownpg_core::VERSION)
    };

    let mut rendered_pages = Vec::new();
    crate::man::render(&page, &walked_path, &mut rendered_pages).map_err(stdout_error)?;
    show_raw(&rendered_pages)?;
    Ok(ExitClass::Success)
}

fn show_sbom() -> Result<ExitClass> {
    crate::sbom::print()?;
    Ok(ExitClass::Success)
}

fn show_completions(shell: ShellOption) -> Result<ExitClass> {
    let target = match shell {
        ShellOption::Bash => clap_complete::Shell::Bash,
        ShellOption::Elvish => clap_complete::Shell::Elvish,
        ShellOption::Fish => clap_complete::Shell::Fish,
        ShellOption::PowerShell => clap_complete::Shell::PowerShell,
        ShellOption::Zsh => clap_complete::Shell::Zsh,
    };

    let mut script_lines = Vec::new();
    clap_complete::generate(target, &mut command(None), "ownpg", &mut script_lines);
    show_raw(&script_lines)?;
    Ok(ExitClass::Success)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_manual_path_that_names_no_command_is_refused_with_the_known_names() {
        let error = show_manual(&["mna".to_owned()]).unwrap_err();
        assert_eq!(error.id().as_str(), "command.unknown");
        assert_eq!(error.exit_class(), ExitClass::Usage);
        assert!(error.remedy().contains("man"));
        assert!(error.remedy().contains("completions"));
        assert!(error.remedy().contains("serve"));
    }

    #[test]
    fn a_nested_manual_page_renders() {
        let outcome = show_manual(&["config".to_owned(), "show".to_owned()]);
        assert!(outcome.is_ok());
    }
}
