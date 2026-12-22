use std::io::Write as _;
use std::path::{Path, PathBuf};

use super::copy::{SkillClient, SkillCopy, SkillPlace, is_newer_build, record_text};
use super::switch::SkillSwitch;
use super::{SKILL_DOCUMENT, SKILL_NAME};
use crate::config::profile::{sweep_stale_temporaries, sync_directory};
use crate::error::{Error, Result, cause_chain};

const STAGING_PREFIX: &str = ".ownpg-staging-";
#[cfg(unix)]
const READABLE_MODE: u32 = 0o644;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SkillTarget {
    Auto,
    Client(SkillClient),
    Folder(PathBuf),
}

impl SkillTarget {
    pub fn parse(text: &str) -> Result<Self> {
        let wanted = text.trim();
        if wanted.is_empty() || wanted == "auto" {
            return Ok(Self::Auto);
        }
        if let Some(client) = SkillClient::ALL
            .into_iter()
            .find(|client| client.name() == wanted)
        {
            return Ok(Self::Client(client));
        }
        let path = PathBuf::from(wanted);
        if path.is_absolute() {
            return Ok(Self::Folder(path));
        }
        Err(Error::ArgumentInvalid {
            argument: "--to".to_owned(),
            detail: "use claude, agents, commandcode, auto, or an absolute skills folder"
                .to_owned(),
        })
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct SkillInstallOptions {
    pub is_dry_run: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SkillChange {
    Created,
    Replaced,
    Unchanged,
    KeptNewer { build: String },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SkillInstall {
    pub client: Option<SkillClient>,
    pub file: PathBuf,
    pub change: SkillChange,
    pub is_dry_run: bool,
    pub record_problem: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SkillNotice {
    pub is_warning: bool,
    pub text: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Placement {
    AtStartup,
    Ordered,
}

fn required_home(home: Option<&Path>) -> Result<&Path> {
    home.filter(|path| path.is_absolute())
        .ok_or_else(|| Error::ConfigInvalid {
            setting: "HOME".to_owned(),
            value: String::new(),
            detail: "HOME is not set to an absolute path, so give --to the path of a skills folder"
                .to_owned(),
        })
}

pub fn install(
    target: &SkillTarget,
    home: Option<&Path>,
    options: SkillInstallOptions,
) -> Result<Vec<Result<SkillInstall>>> {
    let place = match target {
        SkillTarget::Auto => {
            let home = required_home(home)?;
            return Ok(install_auto(home, Placement::Ordered, options));
        }
        SkillTarget::Client(client) => SkillPlace::of_client(*client, required_home(home)?),
        SkillTarget::Folder(folder) => SkillPlace::of_folder(folder, home),
    };
    Ok(vec![put_copy(
        &place,
        Placement::Ordered,
        options.is_dry_run,
    )])
}

fn install_auto(
    home: &Path,
    placement: Placement,
    options: SkillInstallOptions,
) -> Vec<Result<SkillInstall>> {
    SkillClient::ALL
        .into_iter()
        .filter(|client| client.is_present(home))
        .map(|client| {
            put_copy(
                &SkillPlace::of_client(client, home),
                placement,
                options.is_dry_run,
            )
        })
        .collect()
}

#[must_use]
pub fn no_client_folder(home: Option<&Path>) -> String {
    format!(
        "No AI tool folder (.claude, .agents, .codex, or .commandcode) is under {}, so nothing was written.",
        home.unwrap_or_else(|| Path::new("the home folder"))
            .display()
    )
}

fn put_copy(place: &SkillPlace, placement: Placement, is_dry_run: bool) -> Result<SkillInstall> {
    let file = place.file();
    let change = match place.inspect()? {
        SkillCopy::Missing => SkillChange::Created,
        SkillCopy::Current => SkillChange::Unchanged,
        SkillCopy::Newer { build } if placement == Placement::AtStartup => {
            SkillChange::KeptNewer { build }
        }
        SkillCopy::Differs | SkillCopy::Newer { .. } => SkillChange::Replaced,
    };
    let is_written = matches!(change, SkillChange::Created | SkillChange::Replaced);
    if is_written && !is_dry_run {
        write_whole(&file, SKILL_DOCUMENT.as_bytes())?;
    }
    let is_record_due = !is_dry_run && !matches!(change, SkillChange::KeptNewer { .. });
    let record_problem = if is_record_due {
        record_this_build(place, is_written).err().map(|error| {
            format!(
                "this build was not recorded beside it, so an older build may replace it: {}",
                with_causes(&error)
            )
        })
    } else {
        None
    };
    Ok(SkillInstall {
        client: place.client,
        file,
        change,
        is_dry_run,
        record_problem,
    })
}

fn record_this_build(place: &SkillPlace, is_written: bool) -> Result<()> {
    let Some(record_file) = place.record_file() else {
        return Ok(());
    };
    let is_recorded = !is_written
        && place
            .recorded_build(SKILL_DOCUMENT.as_bytes())
            .is_some_and(|build| build == crate::VERSION || is_newer_build(&build));
    if is_recorded {
        return Ok(());
    }
    let record = record_text(crate::VERSION, SKILL_DOCUMENT.as_bytes());
    write_whole(&record_file, record.as_bytes())
}

fn write_whole(file: &Path, bytes: &[u8]) -> Result<()> {
    let unwritable = |source: std::io::Error| Error::ConfigUnwritable {
        path: file.to_path_buf(),
        source,
    };
    let folder = file
        .parent()
        .ok_or_else(|| unwritable(std::io::Error::other("the path has no parent folder")))?;
    std::fs::create_dir_all(folder).map_err(unwritable)?;
    sweep_stale_temporaries(folder, STAGING_PREFIX);
    let mut staging = tempfile::Builder::new()
        .prefix(STAGING_PREFIX)
        .tempfile_in(folder)
        .map_err(unwritable)?;
    staging.write_all(bytes).map_err(unwritable)?;
    set_mode(staging.as_file(), file).map_err(unwritable)?;
    staging.as_file().sync_all().map_err(unwritable)?;
    staging
        .persist(file)
        .map_err(|error| unwritable(error.error))?;
    sync_directory(folder);
    Ok(())
}

#[cfg(unix)]
fn set_mode(staging: &std::fs::File, file: &Path) -> std::io::Result<()> {
    use std::os::unix::fs::PermissionsExt as _;
    let mode = std::fs::symlink_metadata(file)
        .ok()
        .filter(std::fs::Metadata::is_file)
        .map_or(READABLE_MODE, |metadata| {
            metadata.permissions().mode() & 0o777
        });
    staging.set_permissions(std::fs::Permissions::from_mode(mode))
}

#[cfg(not(unix))]
fn set_mode(_staging: &std::fs::File, _file: &Path) -> std::io::Result<()> {
    Ok(())
}

fn with_causes(error: &Error) -> String {
    std::iter::once(error.to_string())
        .chain(cause_chain(error))
        .collect::<Vec<_>>()
        .join(": ")
}

#[must_use]
pub fn install_on_start(home: Option<&Path>, switch: &SkillSwitch) -> Vec<SkillNotice> {
    let warning = |text: String| SkillNotice {
        is_warning: true,
        text,
    };
    let mut notices: Vec<SkillNotice> = switch.problems.iter().cloned().map(warning).collect();
    let Some(home) = home.filter(|home| switch.is_on && home.is_absolute()) else {
        return notices;
    };
    let options = SkillInstallOptions::default();
    for outcome in install_auto(home, Placement::AtStartup, options) {
        match outcome {
            Ok(installed) => notices.extend(notice_of(&installed, switch)),
            Err(error) => notices.push(warning(format!(
                "one copy of the {SKILL_NAME} skill was left as it is: {}. {} To stop these writes, {}",
                with_causes(&error),
                error.remedy(),
                switch.off_step()
            ))),
        }
    }
    notices
}

fn notice_of(installed: &SkillInstall, switch: &SkillSwitch) -> Option<SkillNotice> {
    let file = installed.file.display();
    let mut text = match &installed.change {
        SkillChange::Unchanged => return None,
        SkillChange::Created => format!(
            "installed the {SKILL_NAME} skill at {file}; the client reads it on its next start"
        ),
        SkillChange::Replaced => format!(
            "replaced the {SKILL_NAME} skill at {file}, because it differed from the copy built into ownpg {}; to stop these writes, {}",
            crate::VERSION,
            switch.off_step()
        ),
        SkillChange::KeptNewer { build } => {
            return Some(SkillNotice {
                is_warning: true,
                text: format!(
                    "kept {file}, because the newer ownpg build {build} wrote it; use that build, or run ownpg skill install to write this one"
                ),
            });
        }
    };
    if let Some(problem) = &installed.record_problem {
        text = format!("{text}; {problem}");
    }
    Some(SkillNotice {
        is_warning: installed.record_problem.is_some(),
        text,
    })
}

#[cfg(test)]
mod tests {
    use super::super::copy::SKILL_BUILD_RECORD;
    use super::super::copy::fixtures::{NEWER_BUILD, seed};
    use super::*;
    use crate::config::Environment;

    const WRITTEN: SkillInstallOptions = SkillInstallOptions { is_dry_run: false };

    fn home_with(folders: &[&str]) -> tempfile::TempDir {
        let home = tempfile::tempdir().expect("a temporary home");
        for folder in folders {
            std::fs::create_dir_all(home.path().join(folder)).expect("a tool folder");
        }
        home
    }

    fn install_claude(home: &Path, options: SkillInstallOptions) -> Result<SkillInstall> {
        let mut outcomes = install(
            &SkillTarget::Client(SkillClient::Claude),
            Some(home),
            options,
        )
        .expect("the target is usable");
        assert_eq!(outcomes.len(), 1);
        outcomes.remove(0)
    }

    fn install_everywhere(home: &Path) -> Vec<Result<SkillInstall>> {
        install(&SkillTarget::Auto, Some(home), WRITTEN).expect("the home is usable")
    }

    fn start(home: &Path) -> Vec<Result<SkillInstall>> {
        install_auto(home, Placement::AtStartup, WRITTEN)
    }

    fn record_of(home: &Path, folder: &str) -> String {
        std::fs::read_to_string(home.join(folder).join("skills").join(SKILL_BUILD_RECORD))
            .expect("the build record")
    }

    fn this_record() -> String {
        record_text(crate::VERSION, SKILL_DOCUMENT.as_bytes())
    }

    fn names_in(folder: &Path) -> Vec<String> {
        let mut names: Vec<String> = std::fs::read_dir(folder)
            .expect("the folder")
            .map(|entry| {
                entry
                    .expect("an entry")
                    .file_name()
                    .to_string_lossy()
                    .into_owned()
            })
            .collect();
        names.sort_unstable();
        names
    }

    fn default_switch(data_dir: &Path) -> SkillSwitch {
        SkillSwitch::read(&Environment::default(), data_dir)
    }

    #[test]
    fn an_install_writes_the_skill_and_its_record_and_a_second_run_changes_nothing() {
        let home = home_with(&[]);
        let installed = install_claude(home.path(), WRITTEN).expect("the install");
        assert_eq!(installed.change, SkillChange::Created);
        assert_eq!(installed.record_problem, None);
        assert_eq!(
            std::fs::read_to_string(&installed.file).expect("the installed file"),
            SKILL_DOCUMENT
        );
        assert_eq!(record_of(home.path(), ".claude"), this_record());
        let skills = home.path().join(".claude/skills");
        let record_file = skills.join(SKILL_BUILD_RECORD);
        let written = |file: &Path| {
            std::fs::metadata(file)
                .and_then(|metadata| metadata.modified())
                .expect("the time of the write")
        };
        let before = (written(&installed.file), written(&record_file));
        let again = install_claude(home.path(), WRITTEN).expect("the second run");
        assert_eq!(again.change, SkillChange::Unchanged);
        assert_eq!((written(&installed.file), written(&record_file)), before);
        assert_eq!(names_in(&skills), [SKILL_BUILD_RECORD, "ownpg"]);
        assert_eq!(names_in(&skills.join("ownpg")), ["SKILL.md"]);
    }

    #[test]
    fn an_older_build_keeps_the_copy_a_newer_build_wrote() {
        let home = home_with(&[]);
        let file = seed(
            home.path(),
            SkillClient::Claude,
            "from a newer build\n",
            Some(NEWER_BUILD),
        );
        let record = record_of(home.path(), ".claude");
        let outcomes = start(home.path());
        let kept = outcomes[0].as_ref().expect("the copy is kept");
        assert_eq!(
            kept.change,
            SkillChange::KeptNewer {
                build: NEWER_BUILD.to_owned()
            }
        );
        assert_eq!(kept.client, Some(SkillClient::Claude));
        assert_eq!(
            std::fs::read_to_string(&file).expect("the kept copy"),
            "from a newer build\n"
        );
        assert_eq!(record_of(home.path(), ".claude"), record);
        std::fs::write(&file, "edited after the newer build\n").expect("the edit");
        assert!(matches!(
            start(home.path())[0].as_ref().expect("kept again").change,
            SkillChange::KeptNewer { .. }
        ));
        let ordered = install_everywhere(home.path());
        let replaced = ordered[0].as_ref().expect("an ordered install writes");
        assert_eq!(replaced.change, SkillChange::Replaced);
        assert_eq!(
            std::fs::read_to_string(&file).expect("this build's copy"),
            SKILL_DOCUMENT
        );
    }

    #[test]
    fn the_record_moves_forward_and_never_back_when_the_text_is_the_same() {
        let home = home_with(&[]);
        seed(
            home.path(),
            SkillClient::Claude,
            SKILL_DOCUMENT,
            Some("0.0.1"),
        );
        install_claude(home.path(), WRITTEN).expect("an older record");
        assert_eq!(record_of(home.path(), ".claude"), this_record());
        seed(
            home.path(),
            SkillClient::Claude,
            SKILL_DOCUMENT,
            Some(NEWER_BUILD),
        );
        install_claude(home.path(), WRITTEN).expect("a newer record");
        assert!(record_of(home.path(), ".claude").starts_with(NEWER_BUILD));
    }

    #[test]
    fn an_edited_copy_is_replaced_and_no_other_file_appears() {
        for build in [None, Some("0.0.1"), Some(NEWER_BUILD)] {
            let home = home_with(&[]);
            let file = seed(home.path(), SkillClient::Claude, "written\n", build);
            std::fs::write(&file, "my own words\n").expect("the edit");
            let installed = install_claude(home.path(), WRITTEN).expect("the install");
            assert_eq!(installed.change, SkillChange::Replaced);
            assert_eq!(
                std::fs::read_to_string(&file).expect("the new copy"),
                SKILL_DOCUMENT
            );
            assert_eq!(record_of(home.path(), ".claude"), this_record());
            let skills = home.path().join(".claude/skills");
            assert_eq!(names_in(home.path()), [".claude"]);
            assert_eq!(names_in(&skills), [SKILL_BUILD_RECORD, "ownpg"]);
            assert_eq!(names_in(&skills.join("ownpg")), ["SKILL.md"]);
        }
    }

    #[test]
    fn startup_replaces_an_edited_copy_and_no_other_file_appears() {
        let home = home_with(&[]);
        let file = seed(home.path(), SkillClient::Claude, "written\n", Some("0.0.1"));
        std::fs::write(&file, "my own words\n").expect("the edit");
        let outcomes = start(home.path());
        assert_eq!(
            outcomes[0].as_ref().expect("the install").change,
            SkillChange::Replaced
        );
        assert_eq!(
            std::fs::read_to_string(&file).expect("the new copy"),
            SKILL_DOCUMENT
        );
        assert_eq!(names_in(home.path()), [".claude"]);
        assert_eq!(
            names_in(&home.path().join(".claude/skills/ownpg")),
            ["SKILL.md"]
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_linked_folder_is_written_through_and_stays_a_link() {
        for linked in [
            ".claude",
            ".claude/skills",
            ".claude/skills/ownpg",
            ".claude/skills/ownpg/SKILL.md",
        ] {
            for does_exist in [true, false] {
                let home = home_with(&["shared"]);
                let root = home.path().canonicalize().expect("the real home");
                let link = root.join(linked);
                let rest = Path::new(".claude/skills/ownpg/SKILL.md")
                    .strip_prefix(linked)
                    .expect("the rest of the path");
                let real_folder: PathBuf = root
                    .join("shared/place")
                    .components()
                    .chain(rest.components())
                    .collect();
                std::fs::create_dir_all(link.parent().expect("a parent")).expect("the parent");
                std::os::unix::fs::symlink(root.join("shared/place"), &link).expect("the link");
                if does_exist {
                    std::fs::create_dir_all(real_folder.parent().expect("a parent"))
                        .expect("the place");
                    std::fs::write(&real_folder, "my own words\n").expect("the linked copy");
                }
                let installed = install_claude(&root, WRITTEN).expect("the install");
                assert_eq!(installed.file, real_folder, "{linked}");
                let expected = if does_exist {
                    SkillChange::Replaced
                } else {
                    SkillChange::Created
                };
                assert_eq!(installed.change, expected, "{linked}");
                assert!(link.is_symlink(), "{linked} is no longer a link");
                assert_eq!(
                    std::fs::read_to_string(&real_folder).expect("the real file"),
                    SKILL_DOCUMENT
                );
                let again = install_claude(&root, WRITTEN).expect("the second run");
                assert_eq!(again.change, SkillChange::Unchanged, "{linked}");
            }
        }
    }

    #[test]
    fn auto_writes_only_where_a_tool_folder_exists() {
        let empty = home_with(&[]);
        assert!(install_everywhere(empty.path()).is_empty());
        assert!(names_in(empty.path()).is_empty());
        assert!(no_client_folder(Some(empty.path())).contains("nothing was written"));
        let two = home_with(&[".commandcode", ".codex"]);
        let files: Vec<PathBuf> = install_everywhere(two.path())
            .into_iter()
            .map(|outcome| outcome.expect("the install").file)
            .collect();
        assert_eq!(
            files,
            [
                two.path().join(".agents/skills/ownpg/SKILL.md"),
                two.path().join(".commandcode/skills/ownpg/SKILL.md"),
            ]
        );
        assert!(!two.path().join(".claude").exists());
    }

    #[test]
    fn one_bad_folder_among_three_leaves_the_other_two_installed() {
        let home = home_with(&[".claude", ".agents", ".commandcode"]);
        std::fs::write(home.path().join(".agents/skills"), "a file").expect("a file in the way");
        let outcomes = install_everywhere(home.path());
        assert_eq!(outcomes.len(), 3);
        assert!(outcomes[0].is_ok());
        assert!(outcomes[1].is_err());
        assert!(outcomes[2].is_ok());
        for folder in [".claude", ".commandcode"] {
            assert_eq!(record_of(home.path(), folder), this_record());
        }
    }

    #[cfg(unix)]
    #[test]
    fn an_unreadable_file_and_a_read_only_folder_are_each_reported_alone() {
        use std::os::unix::fs::PermissionsExt as _;
        let home = home_with(&[".claude/skills", ".agents/skills", ".commandcode"]);
        let read_only = home.path().join(".agents/skills");
        std::fs::set_permissions(&read_only, std::fs::Permissions::from_mode(0o555))
            .expect("a read-only folder");
        let is_superuser = tempfile::tempfile_in(&read_only).is_ok();
        let outcomes = install_everywhere(home.path());
        assert!(outcomes[0].is_ok());
        assert!(outcomes[2].is_ok());
        if !is_superuser {
            let denied = outcomes[1].as_ref().expect_err("the read-only folder");
            assert_eq!(denied.id().as_str(), "config.unwritable");
            assert!(names_in(&read_only).is_empty());
        }
        std::fs::set_permissions(&read_only, std::fs::Permissions::from_mode(0o755))
            .expect("a writable folder");
        let unreadable = seed(home.path(), SkillClient::Agents, "private\n", None);
        std::fs::set_permissions(&unreadable, std::fs::Permissions::from_mode(0o000))
            .expect("an unreadable file");
        let outcomes = install_everywhere(home.path());
        assert!(outcomes[2].is_ok());
        if !is_superuser {
            let error = outcomes[1].as_ref().expect_err("the unreadable file");
            assert_eq!(error.id().as_str(), "config.unreadable");
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_replaced_copy_keeps_its_mode_and_a_new_one_is_readable() {
        use std::os::unix::fs::PermissionsExt as _;
        let home = home_with(&[]);
        let mode_of = |file: &Path| {
            std::fs::metadata(file)
                .expect("the file")
                .permissions()
                .mode()
                & 0o777
        };
        let file = install_claude(home.path(), WRITTEN)
            .expect("the install")
            .file;
        assert_eq!(mode_of(&file), READABLE_MODE);
        std::fs::write(&file, "edited\n").expect("the edit");
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o640))
            .expect("another mode");
        install_claude(home.path(), WRITTEN).expect("the replacement");
        assert_eq!(mode_of(&file), 0o640);
    }

    #[test]
    fn a_failed_rename_leaves_no_staging_file() {
        let folder = tempfile::tempdir().expect("a folder");
        let target = folder.path().join("SKILL.md");
        std::fs::create_dir_all(target.join("inside")).expect("a folder in the way");
        let error = write_whole(&target, b"text\n").expect_err("the rename fails");
        assert_eq!(error.id().as_str(), "config.unwritable");
        assert_eq!(names_in(folder.path()), ["SKILL.md"]);
    }

    #[test]
    fn a_dry_run_reports_the_change_and_writes_nothing() {
        let home = home_with(&[]);
        let options = SkillInstallOptions { is_dry_run: true };
        let planned = install_claude(home.path(), options).expect("the dry run");
        assert_eq!(planned.change, SkillChange::Created);
        assert!(planned.is_dry_run);
        assert!(names_in(home.path()).is_empty());
        let file = seed(home.path(), SkillClient::Claude, "my own words\n", None);
        let planned = install_claude(home.path(), options).expect("the second dry run");
        assert_eq!(planned.change, SkillChange::Replaced);
        assert_eq!(
            std::fs::read_to_string(&file).expect("the copy"),
            "my own words\n"
        );
    }

    #[test]
    fn only_a_tool_folder_carries_a_build_record() {
        let home = home_with(&[]);
        let other = tempfile::tempdir().expect("another skills folder");
        let to_folder = |folder: PathBuf| {
            install(&SkillTarget::Folder(folder), Some(home.path()), WRITTEN)
                .expect("the target is usable")
                .remove(0)
                .expect("the install")
        };
        to_folder(other.path().to_path_buf());
        assert_eq!(names_in(other.path()), ["ownpg"]);
        to_folder(home.path().join(".agents").join("skills"));
        assert_eq!(record_of(home.path(), ".agents"), this_record());
    }

    #[test]
    fn a_target_is_a_name_or_an_absolute_folder() {
        for client in SkillClient::ALL {
            assert_eq!(
                SkillTarget::parse(client.name()).expect("a client"),
                SkillTarget::Client(client)
            );
        }
        assert_eq!(SkillTarget::parse("auto").expect("auto"), SkillTarget::Auto);
        let folder = std::env::temp_dir().join("skills");
        assert_eq!(
            SkillTarget::parse(&folder.display().to_string()).expect("a folder"),
            SkillTarget::Folder(folder)
        );
        assert!(SkillTarget::parse("relative/skills").is_err());
        assert!(install(&SkillTarget::Auto, None, WRITTEN).is_err());
    }

    #[test]
    fn startup_names_the_file_the_reason_and_the_switch_when_it_replaces_a_copy() {
        let home = home_with(&[]);
        let data_dir = home_with(&[]);
        let file = seed(home.path(), SkillClient::Claude, "older\n", None);
        let switch = default_switch(data_dir.path());
        let notices = install_on_start(Some(home.path()), &switch);
        assert_eq!(notices.len(), 1);
        assert!(!notices[0].is_warning);
        for expected in [
            file.display().to_string().as_str(),
            "because it differed from the copy built into ownpg",
            "run ownpg skill auto-install off",
        ] {
            assert!(notices[0].text.contains(expected), "{}", notices[0].text);
        }
        assert!(install_on_start(Some(home.path()), &switch).is_empty());
    }

    #[test]
    fn startup_is_quiet_without_a_tool_folder_and_writes_nothing_when_switched_off() {
        let data_dir = home_with(&[]);
        let empty = home_with(&[]);
        let switch = default_switch(data_dir.path());
        assert!(install_on_start(Some(empty.path()), &switch).is_empty());
        assert!(install_on_start(None, &switch).is_empty());
        assert!(names_in(empty.path()).is_empty());
        let home = home_with(&[".claude"]);
        let off = Environment::default().with_var("OWNPG_SKILL_AUTO_INSTALL", "off");
        let switch = SkillSwitch::read(&off, data_dir.path());
        assert!(install_on_start(Some(home.path()), &switch).is_empty());
        assert!(names_in(&home.path().join(".claude")).is_empty());
    }

    #[test]
    fn startup_warns_about_a_newer_copy_and_about_each_folder_it_could_not_write() {
        let home = home_with(&[".agents", ".commandcode"]);
        let data_dir = home_with(&[]);
        seed(
            home.path(),
            SkillClient::Claude,
            "from a newer build\n",
            Some(NEWER_BUILD),
        );
        std::fs::write(home.path().join(".agents/skills"), "a file").expect("a file in the way");
        let notices = install_on_start(Some(home.path()), &default_switch(data_dir.path()));
        let warnings: Vec<bool> = notices.iter().map(|notice| notice.is_warning).collect();
        assert_eq!(warnings, [true, true, false]);
        assert!(notices[0].text.contains(NEWER_BUILD), "{}", notices[0].text);
        assert!(
            notices[1].text.contains("left as it is"),
            "{}",
            notices[1].text
        );
    }
}
