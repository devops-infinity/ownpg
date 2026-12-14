use clap::CommandFactory;
use ownpg_core::{Error, ExitClass, Result};

use crate::cli::{Cli, Command, ServeArgs, ShellOption, SkillArgs, SkillCommand};
use crate::output::{emit, report_error, stdout_error};
use crate::{audit_cmd, config_cmd, context, doctor, health, logging, serve, update};

pub(crate) fn run(args: Cli) -> ExitClass {
    let outcome = dispatch(args);
    match outcome {
        Ok(class) => class,
        Err(error) => {
            report_error(&error);
            error.exit_class()
        }
    }
}

fn dispatch(args: Cli) -> Result<ExitClass> {
    match &args.command {
        Some(Command::Man { command_words }) => return show_manual(command_words),
        Some(Command::Skill(skill_args)) => return run_skill(skill_args),
        Some(Command::Sbom) => return show_sbom(),
        Some(Command::Completions { shell }) => return show_completions(*shell),
        Some(Command::Version) => return show_version(),
        _ => {}
    }
    let process = context::detect(&args.global)?;
    let is_human_output = !matches!(args.command, None | Some(Command::Serve(_)));
    let _log_guard = logging::init(&args.global, &process.paths, is_human_output)?;
    match args.command {
        None => {
            let defaults = ServeArgs {
                connection: crate::cli::ConnectionArgs::default(),
                no_audit: false,
                audit_path: None,
                pg_bindir: None,
                output_dir: None,
                http: false,
                bind: None,
                auth: None,
            };
            serve::run(&args.global, &defaults, &process)
        }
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
            | Command::Version,
        ) => Ok(ExitClass::Success),
    }
}

fn show_version() -> Result<ExitClass> {
    let text = Cli::command()
        .version(crate::build_info::version_line())
        .render_version();
    emit(|out| out.write_all(text.as_bytes())).map_err(crate::output::stdout_error)?;
    Ok(ExitClass::Success)
}

fn show_manual(command_words: &[String]) -> Result<ExitClass> {
    let root = Cli::command();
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

    let page = if walked_steps.is_empty() {
        root
    } else {
        let titled = format!("ownpg-{}", walked_steps.join("-"));
        let leaked: &'static str = Box::leak(titled.into_boxed_str());
        current.name(leaked).version(ownpg_core::VERSION)
    };

    let mut rendered_pages = Vec::new();
    crate::man::render(&page, &mut rendered_pages).map_err(stdout_error)?;
    emit(|out| out.write_all(&rendered_pages)).map_err(stdout_error)?;
    Ok(ExitClass::Success)
}

fn show_sbom() -> Result<ExitClass> {
    crate::sbom::print().map_err(stdout_error)?;
    Ok(ExitClass::Success)
}

fn show_skill() -> Result<ExitClass> {
    emit(|out| out.write_all(ownpg_core::skill::markdown().as_bytes())).map_err(stdout_error)?;
    Ok(ExitClass::Success)
}

fn run_skill(args: &SkillArgs) -> Result<ExitClass> {
    let Some(command) = &args.command else {
        return show_skill();
    };
    match command {
        SkillCommand::Install(install) => {
            let target = ownpg_core::skill::SkillTarget::parse(&install.to)?;
            let home = etcetera::home_dir().ok();
            let installed = ownpg_core::skill::install(target, home.as_deref(), install.dry_run)?;
            emit(|out| {
                for install in &installed {
                    writeln!(out, "{}", install.describe())?;
                }
                Ok(())
            })
            .map_err(stdout_error)?;
            Ok(ExitClass::Success)
        }
    }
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
    clap_complete::generate(target, &mut Cli::command(), "ownpg", &mut script_lines);
    emit(|out| out.write_all(&script_lines)).map_err(stdout_error)?;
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
