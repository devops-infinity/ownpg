use std::path::Path;

use ownpg_core::skill::{
    self, AUTO_INSTALL_VARIABLE, SkillChange, SkillClient, SkillInstall, SkillInstallOptions,
    SkillSwitch, SkillSwitchSource, SkillTarget, switch_word,
};
use ownpg_core::{ExitClass, Result};

use crate::cli::{
    GlobalArgs, OutputFormatOption, SkillArgs, SkillAutoInstallCommand, SkillCommand,
    SkillInstallArgs,
};
use crate::context::{self, ProcessContext};
use crate::output::{
    FORMAT_VERSION, error_json, page, problem_of, show, show_json, show_raw, tell,
};
use crate::ui::{Page, Row};

const NEW_COPY: &str = "restart the client so that it reads the new copy.";

pub(crate) fn run(global: &GlobalArgs, args: &SkillArgs) -> Result<ExitClass> {
    match &args.command {
        None => {
            show_raw(skill::markdown().as_bytes())?;
            Ok(ExitClass::Success)
        }
        Some(SkillCommand::Install(install_args)) => install(install_args),
        Some(SkillCommand::AutoInstall(command)) => {
            auto_install(*command, &context::detect(global)?)
        }
    }
}

fn install(args: &SkillInstallArgs) -> Result<ExitClass> {
    let target = SkillTarget::parse(&args.to)?;
    let home = etcetera::home_dir().ok();
    let options = SkillInstallOptions {
        is_dry_run: args.dry_run,
    };
    let outcomes = skill::install(&target, home.as_deref(), options)?;
    if args.output.format == OutputFormatOption::Json {
        show_json(&installs_json(args.dry_run, &outcomes))?;
        return Ok(outcomes
            .iter()
            .rev()
            .find_map(|outcome| outcome.as_ref().err())
            .map_or(ExitClass::Success, ownpg_core::Error::exit_class));
    }
    if outcomes.is_empty() {
        let mut page = page();
        nothing_found(&mut page, home.as_deref());
        show(page)?;
    }
    let mut class = ExitClass::Success;
    for outcome in outcomes {
        match outcome {
            Ok(installed) => {
                let mut page = page();
                describe_install(&mut page, &installed);
                show(page)?;
            }
            Err(error) => {
                tell(|page| page.error(&problem_of(&error)));
                class = error.exit_class();
            }
        }
    }
    Ok(class)
}

fn installs_json(is_dry_run: bool, outcomes: &[Result<SkillInstall>]) -> serde_json::Value {
    let installs: Vec<serde_json::Value> = outcomes
        .iter()
        .filter_map(|outcome| outcome.as_ref().ok())
        .map(|installed| {
            let (change, newer_build) = match &installed.change {
                SkillChange::Created => ("created", None),
                SkillChange::Replaced => ("replaced", None),
                SkillChange::Unchanged => ("unchanged", None),
                SkillChange::KeptNewer { build } => ("kept_newer", Some(build)),
            };
            serde_json::json!({
                "client": installed.client.map(SkillClient::name),
                "file": installed.file.display().to_string(),
                "change": change,
                "newer_build": newer_build,
                "record_problem": installed.record_problem,
            })
        })
        .collect();
    let errors: Vec<serde_json::Value> = outcomes
        .iter()
        .filter_map(|outcome| outcome.as_ref().err())
        .map(error_json)
        .collect();
    serde_json::json!({
        "format_version": FORMAT_VERSION,
        "is_dry_run": is_dry_run,
        "installs": installs,
        "errors": errors,
    })
}

fn nothing_found(page: &mut Page, home: Option<&Path>) {
    page.sentence(&skill::no_client_folder(home));
    page.sentence("Name the tool to install it anyway:");
    page.command(2, "ownpg skill install --to claude");
}

fn describe_install(page: &mut Page, installed: &SkillInstall) {
    let copy = installed.client.map(SkillClient::name).map_or_else(
        || "the ownpg skill".to_owned(),
        |client| format!("the {client} copy of the ownpg skill"),
    );
    let file = Row::path("File", &installed.file);
    let next = |words: &str| Row::new("Next", words);
    let (words, next) = match (&installed.change, installed.is_dry_run) {
        (SkillChange::Created, false) => (format!("Created {copy}."), Some(next(NEW_COPY))),
        (SkillChange::Created, true) => (format!("Would create {copy}."), None),
        (SkillChange::Replaced, false) => (format!("Replaced {copy}."), Some(next(NEW_COPY))),
        (SkillChange::Replaced, true) => (format!("Would replace {copy}."), None),
        (SkillChange::Unchanged, _) => (
            format!("Left {copy} as it is, because it is current."),
            None,
        ),
        (SkillChange::KeptNewer { build }, _) => (
            format!("Kept {copy}, because the newer ownpg build {build} wrote it."),
            Some(next(
                "use that build, or run ownpg skill install to write this one.",
            )),
        ),
    };
    let mut details = vec![file];
    details.extend(next);
    if let Some(problem) = &installed.record_problem {
        details.push(Row::new("Warning", problem));
    }
    page.change(&words, details);
}

fn auto_install(command: SkillAutoInstallCommand, process: &ProcessContext) -> Result<ExitClass> {
    let data_dir = &process.paths.data_dir;
    let is_on = match command {
        SkillAutoInstallCommand::On => true,
        SkillAutoInstallCommand::Off => false,
        SkillAutoInstallCommand::Status { output } => {
            let switch = SkillSwitch::read(&process.env, data_dir);
            return match output.format {
                OutputFormatOption::Json => show_json(&status_json(&switch)),
                OutputFormatOption::Text => {
                    let mut page = page();
                    describe_status(&mut page, &switch);
                    show(page)
                }
            }
            .map(|()| ExitClass::Success);
        }
    };
    let switch = skill::write_switch(&process.env, data_dir, is_on)?;
    let mut page = page();
    describe_switch(&mut page, &switch, is_on);
    show(page)?;
    Ok(ExitClass::Success)
}

fn describe_switch(page: &mut Page, switch: &SkillSwitch, is_on: bool) {
    let mut details = vec![Row::path("File", &switch.file)];
    if switch.is_on != is_on {
        details.push(Row::new(
            "Warning",
            &format!(
                "{AUTO_INSTALL_VARIABLE} is {} and wins over this file.",
                switch.word()
            ),
        ));
    }
    details.push(Row::new(
        "Next",
        if is_on {
            "ownpg serve writes the skill at its next start."
        } else {
            "ownpg serve leaves the skill as it is from its next start on."
        },
    ));
    page.change(
        &format!(
            "Switched the skill install at startup {}.",
            switch_word(is_on)
        ),
        details,
    );
}

fn describe_status(page: &mut Page, switch: &SkillSwitch) {
    let decided_by = match switch.source {
        SkillSwitchSource::Environment => format!("the variable {AUTO_INSTALL_VARIABLE}"),
        SkillSwitchSource::File => "the switch file".to_owned(),
        SkillSwitchSource::Default => "the default".to_owned(),
    };
    let setting = |found: Option<bool>| found.map_or("not set", switch_word);
    let mut rows = vec![
        Row::new("Install at startup", switch.word()),
        Row::new("Decided by", &decided_by),
        Row::new("Variable", setting(switch.variable_setting)),
        Row::new("Switch file", setting(switch.file_setting)),
        Row::path("File", &switch.file),
    ];
    rows.extend(
        switch
            .problems
            .iter()
            .map(|problem| Row::new("Warning", problem)),
    );
    page.record(&[("", rows)]);
}

fn status_json(switch: &SkillSwitch) -> serde_json::Value {
    serde_json::json!({
        "format_version": FORMAT_VERSION,
        "auto_install": switch.word(),
        "decided_by": switch.source,
        "variable": AUTO_INSTALL_VARIABLE,
        "variable_setting": switch.variable_setting.map(switch_word),
        "switch_file": switch.file,
        "switch_file_setting": switch.file_setting.map(switch_word),
        "problems": switch.problems,
    })
}
