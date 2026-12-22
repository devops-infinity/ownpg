use std::io::ErrorKind;
use std::path::{Path, PathBuf};

use serde::Serialize;

use crate::config::profile::{read_capped, write_private};
use crate::config::{Environment, bool_word};
use crate::error::Result;

pub const AUTO_INSTALL_VARIABLE: &str = "OWNPG_SKILL_AUTO_INSTALL";
const SWITCH_FILE_NAME: &str = "skill-auto-install";
const REWRITE_STEP: &str =
    "run ownpg skill auto-install on or ownpg skill auto-install off to rewrite it";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum SkillSwitchSource {
    Environment,
    File,
    Default,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SkillSwitch {
    pub is_on: bool,
    pub source: SkillSwitchSource,
    pub variable_setting: Option<bool>,
    pub file: PathBuf,
    pub file_setting: Option<bool>,
    pub problems: Vec<String>,
}

#[must_use]
pub const fn switch_word(is_on: bool) -> &'static str {
    if is_on { "on" } else { "off" }
}

fn read_switch_file(file: &Path) -> std::result::Result<Option<bool>, String> {
    match std::fs::metadata(file) {
        Ok(metadata) if metadata.is_file() => {}
        Ok(_) => {
            return Err(format!(
                "{} is not a file, so it switches nothing; move it away",
                file.display()
            ));
        }
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(None),
        Err(error) => {
            return Err(format!(
                "{} could not be read ({error}), so it switches nothing; {REWRITE_STEP}",
                file.display()
            ));
        }
    }
    let text = read_capped(file)
        .map_err(|error| format!("{error}, so it switches nothing; {REWRITE_STEP}"))?;
    bool_word(&text).map(Some).ok_or_else(|| {
        format!(
            "{} holds neither on nor off, so it switches nothing; {REWRITE_STEP}",
            file.display()
        )
    })
}

impl SkillSwitch {
    #[must_use]
    pub fn read(env: &Environment, data_dir: &Path) -> Self {
        let file = data_dir.join(SWITCH_FILE_NAME);
        let mut problems = Vec::new();
        let variable_setting = env.var(AUTO_INSTALL_VARIABLE).and_then(|text| {
            let setting = bool_word(text);
            if setting.is_none() {
                problems.push(format!(
                    "{AUTO_INSTALL_VARIABLE} holds neither on nor off, so it is ignored; set it to on or off"
                ));
            }
            setting
        });
        let file_setting = read_switch_file(&file).unwrap_or_else(|problem| {
            problems.push(problem);
            None
        });
        let (is_on, source) = match (variable_setting, file_setting) {
            (Some(is_on), _) => (is_on, SkillSwitchSource::Environment),
            (None, Some(is_on)) => (is_on, SkillSwitchSource::File),
            (None, None) => (true, SkillSwitchSource::Default),
        };
        Self {
            is_on,
            source,
            variable_setting,
            file,
            file_setting,
            problems,
        }
    }

    #[must_use]
    pub const fn word(&self) -> &'static str {
        switch_word(self.is_on)
    }

    #[must_use]
    pub fn decided_by(&self) -> String {
        match self.source {
            SkillSwitchSource::Environment => {
                format!("the environment variable {AUTO_INSTALL_VARIABLE}")
            }
            SkillSwitchSource::File => format!("the switch file {}", self.file.display()),
            SkillSwitchSource::Default => {
                format!(
                    "the default, because neither {AUTO_INSTALL_VARIABLE} nor the switch file {} sets it",
                    self.file.display()
                )
            }
        }
    }

    #[must_use]
    pub fn off_step(&self) -> String {
        match self.source {
            SkillSwitchSource::Environment => format!("set {AUTO_INSTALL_VARIABLE}=off"),
            SkillSwitchSource::File | SkillSwitchSource::Default => {
                "run ownpg skill auto-install off".to_owned()
            }
        }
    }
}

pub fn write_switch(env: &Environment, data_dir: &Path, is_on: bool) -> Result<SkillSwitch> {
    write_private(
        &data_dir.join(SWITCH_FILE_NAME),
        format!("{}\n", switch_word(is_on)).as_bytes(),
    )?;
    Ok(SkillSwitch::read(env, data_dir))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn with_variable(setting: &str) -> Environment {
        Environment::default().with_var(AUTO_INSTALL_VARIABLE, setting)
    }

    #[test]
    fn nothing_set_means_on_by_default() {
        let data_dir = tempfile::tempdir().expect("a data folder");
        let switch = SkillSwitch::read(&Environment::default(), data_dir.path());
        assert!(switch.is_on);
        assert_eq!(switch.source, SkillSwitchSource::Default);
        assert_eq!(switch.file_setting, None);
        assert!(switch.problems.is_empty());
        assert_eq!(switch.off_step(), "run ownpg skill auto-install off");
    }

    #[test]
    fn the_switch_file_is_written_and_read_back() {
        let data_dir = tempfile::tempdir().expect("a data folder");
        let folder = data_dir.path().join("ownpg");
        for is_on in [false, true] {
            let switch = write_switch(&Environment::default(), &folder, is_on).expect("the write");
            assert_eq!(switch.is_on, is_on);
            assert_eq!(switch.source, SkillSwitchSource::File);
            assert_eq!(
                std::fs::read_to_string(&switch.file).expect("the switch file"),
                format!("{}\n", switch_word(is_on))
            );
        }
        let names: Vec<_> = std::fs::read_dir(&folder)
            .expect("the data folder")
            .map(|entry| entry.expect("an entry").file_name())
            .collect();
        assert_eq!(names, [SWITCH_FILE_NAME]);
    }

    #[test]
    fn the_environment_variable_wins_over_the_switch_file_both_ways() {
        let data_dir = tempfile::tempdir().expect("a data folder");
        for (variable, in_file, is_on) in [("on", false, true), ("off", true, false)] {
            let env = with_variable(variable);
            let switch = write_switch(&env, data_dir.path(), in_file).expect("the write");
            assert_eq!(switch.is_on, is_on, "{variable}");
            assert_eq!(switch.source, SkillSwitchSource::Environment);
            assert_eq!(switch.file_setting, Some(in_file));
            assert!(switch.decided_by().contains(AUTO_INSTALL_VARIABLE));
            assert_eq!(switch.off_step(), "set OWNPG_SKILL_AUTO_INSTALL=off");
        }
    }

    #[test]
    fn a_word_neither_on_nor_off_is_reported_and_decides_nothing() {
        let data_dir = tempfile::tempdir().expect("a data folder");
        let switch =
            write_switch(&with_variable("maybe"), data_dir.path(), false).expect("the write");
        assert!(!switch.is_on);
        assert_eq!(switch.source, SkillSwitchSource::File);
        assert_eq!(switch.problems.len(), 1);
        std::fs::write(&switch.file, "maybe\n").expect("a broken switch file");
        let broken = SkillSwitch::read(&Environment::default(), data_dir.path());
        assert!(broken.is_on);
        assert_eq!(broken.source, SkillSwitchSource::Default);
        assert_eq!(broken.problems.len(), 1);
    }

    #[test]
    fn a_folder_in_place_of_the_switch_file_is_reported_and_not_replaced() {
        let data_dir = tempfile::tempdir().expect("a data folder");
        std::fs::create_dir(data_dir.path().join(SWITCH_FILE_NAME)).expect("a folder in the way");
        let switch = SkillSwitch::read(&Environment::default(), data_dir.path());
        assert!(switch.is_on);
        assert_eq!(switch.problems.len(), 1);
        let error = write_switch(&Environment::default(), data_dir.path(), false)
            .expect_err("a folder is in the way");
        assert_eq!(error.id().as_str(), "config.unwritable");
        assert!(data_dir.path().join(SWITCH_FILE_NAME).is_dir());
    }
}
