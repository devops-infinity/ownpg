use std::io::{ErrorKind, Read as _};
use std::path::{Component, Path, PathBuf};

use super::{SKILL_DOCUMENT, SKILL_FILE_NAME, SKILL_NAME};
use crate::error::{Error, Result};
use crate::hash::sha256_hex;
use crate::tool_specs::version_triple;

pub const SKILL_BUILD_RECORD: &str = ".ownpg-skill-build";
const RECORD_CAP_BYTES: u64 = 256;
const COPY_CAP_BYTES: u64 = 1_048_576;
const LINK_CAP: usize = 40;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SkillClient {
    Claude,
    Agents,
    CommandCode,
}

impl SkillClient {
    pub const ALL: [Self; 3] = [Self::Claude, Self::Agents, Self::CommandCode];

    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::Claude => "claude",
            Self::Agents => "agents",
            Self::CommandCode => "commandcode",
        }
    }

    const fn folder(self) -> &'static str {
        match self {
            Self::Claude => ".claude",
            Self::Agents => ".agents",
            Self::CommandCode => ".commandcode",
        }
    }

    const fn signs(self) -> &'static [&'static str] {
        match self {
            Self::Claude => &[".claude"],
            Self::Agents => &[".agents", ".codex"],
            Self::CommandCode => &[".commandcode"],
        }
    }

    #[must_use]
    pub fn is_present(self, home: &Path) -> bool {
        self.signs().iter().any(|sign| home.join(sign).is_dir())
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SkillCopy {
    Missing,
    Current,
    Differs,
    Newer { build: String },
}

#[derive(Debug, Clone)]
pub(super) struct SkillPlace {
    pub(super) client: Option<SkillClient>,
    client_folder: Option<PathBuf>,
    skills_folder: PathBuf,
    is_recorded: bool,
}

impl SkillPlace {
    pub(super) fn of_client(client: SkillClient, home: &Path) -> Self {
        let client_folder = home.join(client.folder());
        Self {
            client: Some(client),
            skills_folder: client_folder.join("skills"),
            client_folder: Some(client_folder),
            is_recorded: true,
        }
    }

    pub(super) fn of_folder(folder: &Path, home: Option<&Path>) -> Self {
        let client_place = home.and_then(|home| {
            SkillClient::ALL
                .into_iter()
                .map(|client| Self::of_client(client, home))
                .find(|place| place.skills_folder == folder)
        });
        client_place.unwrap_or_else(|| Self {
            client: None,
            client_folder: None,
            skills_folder: folder.to_path_buf(),
            is_recorded: false,
        })
    }

    pub(super) fn file(&self) -> PathBuf {
        let file = self.skills_folder.join(SKILL_NAME).join(SKILL_FILE_NAME);
        let has_link = self
            .client_folder
            .iter()
            .cloned()
            .chain([
                self.skills_folder.clone(),
                self.skills_folder.join(SKILL_NAME),
                file.clone(),
            ])
            .any(|path| path.is_symlink());
        if has_link {
            behind_links(&file, LINK_CAP).unwrap_or(file)
        } else {
            file
        }
    }

    pub(super) fn record_file(&self) -> Option<PathBuf> {
        self.is_recorded
            .then(|| self.skills_folder.join(SKILL_BUILD_RECORD))
    }

    fn build_record(&self) -> Option<(String, String)> {
        let file = self.record_file()?;
        if !std::fs::symlink_metadata(&file).is_ok_and(|metadata| metadata.is_file()) {
            return None;
        }
        let build_record = String::from_utf8(read_capped(&file, RECORD_CAP_BYTES).ok()??).ok()?;
        let (build, digest) = build_record.strip_suffix('\n')?.split_once("\nsha256:")?;
        let is_whole = version_triple(build).is_some() && !digest.contains('\n');
        is_whole.then(|| (build.to_owned(), digest.to_owned()))
    }

    pub(super) fn recorded_build(&self, skill_bytes: &[u8]) -> Option<String> {
        self.build_record()
            .filter(|(_, digest)| *digest == sha256_hex(skill_bytes))
            .map(|(build, _)| build)
    }

    pub(super) fn inspect(&self) -> Result<SkillCopy> {
        let file = self.file();
        let unreadable = |source: std::io::Error| Error::ConfigUnreadable {
            path: file.clone(),
            source,
        };
        match std::fs::metadata(&file) {
            Ok(metadata) if metadata.is_file() => {}
            Ok(_) => {
                return Err(unreadable(std::io::Error::new(
                    ErrorKind::InvalidInput,
                    "it is not a regular file",
                )));
            }
            Err(error) if error.kind() == ErrorKind::NotFound => return Ok(SkillCopy::Missing),
            Err(error) => return Err(unreadable(error)),
        }
        let present = read_capped(&file, COPY_CAP_BYTES).map_err(unreadable)?;
        if present.as_deref() == Some(SKILL_DOCUMENT.as_bytes()) {
            return Ok(SkillCopy::Current);
        }
        Ok(match self.build_record() {
            Some((build, _)) if is_newer_build(&build) => SkillCopy::Newer { build },
            _ => SkillCopy::Differs,
        })
    }
}

fn behind_links(path: &Path, links_left: usize) -> Option<PathBuf> {
    let mut real_path = PathBuf::new();
    for part in path.components() {
        if part == Component::ParentDir {
            real_path.pop();
            continue;
        }
        let folder = real_path.clone();
        real_path.push(part);
        if real_path.is_symlink() {
            let target = std::fs::read_link(&real_path).ok()?;
            real_path = behind_links(&folder.join(target), links_left.checked_sub(1)?)?;
        }
    }
    Some(real_path)
}

pub(super) fn record_text(build: &str, content: &[u8]) -> String {
    format!("{build}\nsha256:{}\n", sha256_hex(content))
}

pub(super) fn is_newer_build(build: &str) -> bool {
    matches!(
        (version_triple(build), version_triple(crate::VERSION)),
        (Some(theirs), Some(ours)) if theirs > ours
    )
}

fn read_capped(file: &Path, cap_bytes: u64) -> std::io::Result<Option<Vec<u8>>> {
    let mut content = Vec::new();
    std::fs::File::open(file)?
        .take(cap_bytes.saturating_add(1))
        .read_to_end(&mut content)?;
    let is_within_cap = u64::try_from(content.len()).is_ok_and(|length| length <= cap_bytes);
    Ok(is_within_cap.then_some(content))
}

#[derive(Debug)]
pub struct SkillClientCopy {
    pub client: SkillClient,
    pub file: PathBuf,
    pub is_client_present: bool,
    pub copy: Result<SkillCopy>,
}

#[must_use]
pub fn inspect_clients(home: &Path) -> Vec<SkillClientCopy> {
    SkillClient::ALL
        .into_iter()
        .map(|client| {
            let place = SkillPlace::of_client(client, home);
            SkillClientCopy {
                client,
                file: place.file(),
                is_client_present: client.is_present(home),
                copy: place.inspect(),
            }
        })
        .collect()
}

#[cfg(test)]
pub(super) mod fixtures {
    use super::*;

    pub(in crate::skill) const NEWER_BUILD: &str = "9999.0.0";

    pub(in crate::skill) fn seed(
        home: &Path,
        client: SkillClient,
        content: &str,
        build: Option<&str>,
    ) -> PathBuf {
        let place = SkillPlace::of_client(client, home);
        let file = place.file();
        std::fs::create_dir_all(file.parent().expect("the skill folder"))
            .expect("the skill folder is created");
        std::fs::write(&file, content).expect("the copy is written");
        if let Some(build) = build {
            std::fs::write(
                place.record_file().expect("a client folder has a record"),
                record_text(build, content.as_bytes()),
            )
            .expect("the record is written");
        }
        file
    }
}

#[cfg(test)]
mod tests {
    use super::fixtures::{NEWER_BUILD, seed};
    use super::*;

    fn inspect(home: &Path) -> Result<SkillCopy> {
        SkillPlace::of_client(SkillClient::Claude, home).inspect()
    }

    #[test]
    fn the_record_holds_the_version_and_the_digest_of_the_text() {
        assert_eq!(
            record_text("1.2.3", b"abc"),
            "1.2.3\nsha256:ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad\n"
        );
    }

    #[test]
    fn every_client_has_its_own_skills_folder() {
        let home = tempfile::tempdir().expect("a temporary home");
        let files: Vec<PathBuf> = SkillClient::ALL
            .into_iter()
            .map(|client| SkillPlace::of_client(client, home.path()).file())
            .collect();
        assert_eq!(
            files,
            [
                home.path().join(".claude/skills/ownpg/SKILL.md"),
                home.path().join(".agents/skills/ownpg/SKILL.md"),
                home.path().join(".commandcode/skills/ownpg/SKILL.md"),
            ]
        );
    }

    #[test]
    fn each_copy_state_is_told_apart() {
        let home = tempfile::tempdir().expect("a temporary home");
        assert_eq!(inspect(home.path()).expect("missing"), SkillCopy::Missing);
        seed(home.path(), SkillClient::Claude, SKILL_DOCUMENT, None);
        assert_eq!(inspect(home.path()).expect("current"), SkillCopy::Current);
        seed(home.path(), SkillClient::Claude, "edited\n", None);
        assert_eq!(inspect(home.path()).expect("differs"), SkillCopy::Differs);
        seed(
            home.path(),
            SkillClient::Claude,
            "from an older build\n",
            Some("0.0.1"),
        );
        assert_eq!(inspect(home.path()).expect("older"), SkillCopy::Differs);
        let file = seed(
            home.path(),
            SkillClient::Claude,
            "from a newer build\n",
            Some(NEWER_BUILD),
        );
        assert_eq!(
            inspect(home.path()).expect("newer"),
            SkillCopy::Newer {
                build: NEWER_BUILD.to_owned()
            }
        );
        std::fs::write(&file, "edited after the newer build\n").expect("the edit");
        assert_eq!(
            inspect(home.path()).expect("edited"),
            SkillCopy::Newer {
                build: NEWER_BUILD.to_owned()
            }
        );
    }

    #[test]
    fn a_folder_in_place_of_the_skill_file_is_an_error() {
        let home = tempfile::tempdir().expect("a temporary home");
        std::fs::create_dir_all(home.path().join(".claude/skills/ownpg/SKILL.md"))
            .expect("a folder in the way");
        let error = inspect(home.path()).expect_err("not a file");
        assert_eq!(error.id().as_str(), "config.unreadable");
    }

    #[test]
    fn a_record_over_its_cap_is_no_record() {
        let home = tempfile::tempdir().expect("a temporary home");
        seed(home.path(), SkillClient::Claude, "newer\n", None);
        let padding = "\n".repeat(300);
        std::fs::write(
            home.path().join(".claude/skills").join(SKILL_BUILD_RECORD),
            format!("{}{padding}", record_text(NEWER_BUILD, b"newer\n")),
        )
        .expect("the record");
        assert_eq!(inspect(home.path()).expect("differs"), SkillCopy::Differs);
    }

    #[test]
    fn only_a_higher_release_is_a_newer_build() {
        assert!(is_newer_build(NEWER_BUILD));
        assert!(is_newer_build("9999.0.0-rc.1"));
        for build in [crate::VERSION, "0.0.1", "", "next", "1.x"] {
            assert!(!is_newer_build(build), "{build}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_link_anywhere_between_the_home_and_the_skill_file_leads_to_the_real_place() {
        for linked in [
            ".claude",
            ".claude/skills",
            ".claude/skills/ownpg",
            ".claude/skills/ownpg/SKILL.md",
        ] {
            let home = tempfile::tempdir().expect("a temporary home");
            let root = home.path().canonicalize().expect("the real home");
            let link = root.join(linked);
            std::fs::create_dir_all(link.parent().expect("a parent")).expect("the parent");
            std::os::unix::fs::symlink(root.join("real"), &link).expect("the link");
            let rest = Path::new(".claude/skills/ownpg/SKILL.md")
                .strip_prefix(linked)
                .expect("the rest of the path");
            let expected: PathBuf = root
                .join("real")
                .components()
                .chain(rest.components())
                .collect();
            let place = SkillPlace::of_client(SkillClient::Claude, &root);
            assert_eq!(place.file(), expected, "{linked}");
            assert_eq!(
                inspect(&root).expect("a link"),
                SkillCopy::Missing,
                "{linked}"
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn links_that_point_at_each_other_end_in_an_error() {
        let home = tempfile::tempdir().expect("a temporary home");
        let skills = home.path().join(".claude/skills");
        std::fs::create_dir_all(&skills).expect("the skills folder");
        std::os::unix::fs::symlink("other", skills.join("ownpg")).expect("one link");
        std::os::unix::fs::symlink("ownpg", skills.join("other")).expect("its partner");
        assert!(inspect(home.path()).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn a_linked_record_is_no_record() {
        let home = tempfile::tempdir().expect("a temporary home");
        seed(home.path(), SkillClient::Claude, "newer\n", None);
        let elsewhere = home.path().join("elsewhere");
        std::fs::write(&elsewhere, record_text(NEWER_BUILD, b"newer\n")).expect("the target");
        std::os::unix::fs::symlink(
            &elsewhere,
            home.path().join(".claude/skills").join(SKILL_BUILD_RECORD),
        )
        .expect("the link");
        assert_eq!(inspect(home.path()).expect("differs"), SkillCopy::Differs);
    }

    #[test]
    fn the_report_covers_every_client_and_says_which_tool_is_here() {
        let home = tempfile::tempdir().expect("a temporary home");
        std::fs::create_dir(home.path().join(".codex")).expect("the codex folder");
        let copies = inspect_clients(home.path());
        assert_eq!(copies.len(), SkillClient::ALL.len());
        for copy in &copies {
            assert_eq!(copy.is_client_present, copy.client == SkillClient::Agents);
            assert!(matches!(copy.copy, Ok(SkillCopy::Missing)), "{copy:?}");
        }
    }
}
