use std::path::{Path, PathBuf};

use rmcp::ErrorData as McpError;
use rmcp::model::{
    ReadResourceResult, Resource, ResourceContents, Skill, SkillFrontmatter, SkillResource,
    SkillResources,
};

use crate::error::{Error, Result};

pub const SKILL_NAME: &str = "ownpg";
pub const SKILL_URI: &str = "skill://ownpg/SKILL.md";

const SKILL_DOCUMENT: &str = include_str!("../skill/SKILL.md");
const SKILL_MIME_TYPE: &str = "text/markdown";
const SKILL_RESOURCE_NAME: &str = "ownpg-skill";
const SKILL_TITLE: &str = "OwnPG agent skill";
const SKILL_DESCRIPTION: &str = "How to pick an OwnPG tool by job, follow the mode and confirmation rules, page a result, and recover from every ownpg error code. Read it before the first tool call.";

#[must_use]
pub fn markdown() -> &'static str {
    SKILL_DOCUMENT
}

#[must_use]
pub fn resources() -> Vec<Resource> {
    vec![
        Resource::new(SKILL_URI, SKILL_RESOURCE_NAME)
            .with_title(SKILL_TITLE)
            .with_description(SKILL_DESCRIPTION)
            .with_mime_type(SKILL_MIME_TYPE)
            .with_size(u64::try_from(SKILL_DOCUMENT.len()).unwrap_or(u64::MAX)),
    ]
}

#[must_use]
pub fn mcp_skill() -> Skill {
    Skill::new(
        SKILL_URI,
        SkillFrontmatter::new(SKILL_NAME, SKILL_DESCRIPTION),
        SkillResources::Files(vec![SkillResource::from_bytes(
            SKILL_URI,
            SKILL_DOCUMENT.as_bytes(),
        )]),
    )
}

pub fn read(uri: &str) -> Result<ReadResourceResult, McpError> {
    if uri != SKILL_URI {
        return Err(McpError::invalid_params(
            format!("no resource is served at {uri}; the only skill resource is {SKILL_URI}"),
            None,
        ));
    }
    Ok(ReadResourceResult::new(vec![
        ResourceContents::text(SKILL_DOCUMENT, SKILL_URI).with_mime_type(SKILL_MIME_TYPE),
    ]))
}

pub const SKILL_FILE_NAME: &str = "SKILL.md";
const SKILL_FOLDER_NAME: &str = SKILL_NAME;
const READABLE_SKILL_MODE: u32 = 0o644;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SkillTarget {
    Claude,
    Agents,
    Auto,
    Folder(PathBuf),
}

impl SkillTarget {
    pub fn parse(text: &str) -> Result<Self> {
        match text.trim() {
            "" | "auto" => Ok(Self::Auto),
            "claude" => Ok(Self::Claude),
            "agents" => Ok(Self::Agents),
            other => {
                let path = PathBuf::from(other);
                if path.is_absolute() {
                    Ok(Self::Folder(path))
                } else {
                    Err(Error::ArgumentInvalid {
                        argument: "to".to_owned(),
                        detail: "use claude, agents, auto, or an absolute path to a skills folder"
                            .to_owned(),
                    })
                }
            }
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SkillChange {
    Created,
    Replaced,
    Unchanged,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SkillInstall {
    pub file: PathBuf,
    pub change: SkillChange,
}

impl SkillInstall {
    #[must_use]
    pub fn describe(&self) -> String {
        let change = match self.change {
            SkillChange::Created => "created",
            SkillChange::Replaced => "replaced",
            SkillChange::Unchanged => "unchanged",
        };
        format!("{change} {}", self.file.display())
    }
}

pub fn install(
    target: SkillTarget,
    home: Option<&Path>,
    dry_run: bool,
) -> Result<Vec<SkillInstall>> {
    let mut install_results = Vec::new();
    for folder in skill_folders(&target, home)? {
        install_results.push(install_one(&folder, dry_run)?);
    }
    Ok(install_results)
}

fn home_required(home: Option<&Path>) -> Result<&Path> {
    home.filter(|path| path.is_absolute())
        .ok_or_else(|| Error::ConfigInvalid {
            setting: "HOME".to_owned(),
            value: String::new(),
            detail: "HOME is not set to an absolute path, so give --to the path of a skills folder"
                .to_owned(),
        })
}

fn skill_folders(target: &SkillTarget, home: Option<&Path>) -> Result<Vec<PathBuf>> {
    Ok(match target {
        SkillTarget::Claude => vec![home_required(home)?.join(".claude").join("skills")],
        SkillTarget::Agents => vec![home_required(home)?.join(".agents").join("skills")],
        SkillTarget::Folder(folder) => vec![folder.clone()],
        SkillTarget::Auto => {
            let home = home_required(home)?;
            let mut folders = Vec::new();
            for name in [".claude", ".agents"] {
                let root = home.join(name);
                if root.is_dir() {
                    folders.push(root.join("skills"));
                }
            }
            if folders.is_empty() {
                folders.push(home.join(".claude").join("skills"));
            }
            folders
        }
    })
}

fn unwritable(path: &Path, detail: String) -> Error {
    Error::ConfigUnwritable {
        path: path.to_path_buf(),
        source: std::io::Error::new(std::io::ErrorKind::InvalidInput, detail),
    }
}

fn create_staging(path: &Path) -> std::io::Result<std::fs::File> {
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        options.mode(0o600);
    }
    options.open(path)
}

fn install_one(skills_folder: &Path, dry_run: bool) -> Result<SkillInstall> {
    let folder = skills_folder.join(SKILL_FOLDER_NAME);
    let file = folder.join(SKILL_FILE_NAME);
    for path in [&folder, &file] {
        if std::fs::symlink_metadata(path).is_ok_and(|meta| meta.file_type().is_symlink()) {
            return Err(unwritable(
                path,
                format!(
                    "{} is a symbolic link; OwnPG writes only a real folder and file",
                    path.display()
                ),
            ));
        }
    }
    let existing = std::fs::read(&file).ok();
    if existing.as_deref() == Some(SKILL_DOCUMENT.as_bytes()) {
        return Ok(SkillInstall {
            file,
            change: SkillChange::Unchanged,
        });
    }
    let change = if existing.is_some() {
        SkillChange::Replaced
    } else {
        SkillChange::Created
    };
    if dry_run {
        return Ok(SkillInstall { file, change });
    }
    std::fs::create_dir_all(&folder).map_err(|source| Error::ConfigUnwritable {
        path: folder.clone(),
        source,
    })?;
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| elapsed.as_nanos())
        .unwrap_or(0);
    let staging = folder.join(format!(
        ".{SKILL_FILE_NAME}.{}.{stamp}.tmp",
        std::process::id()
    ));
    let mut staging_file = create_staging(&staging).map_err(|source| Error::ConfigUnwritable {
        path: staging.clone(),
        source,
    })?;
    {
        use std::io::Write as _;
        staging_file
            .write_all(SKILL_DOCUMENT.as_bytes())
            .map_err(|source| Error::ConfigUnwritable {
                path: staging.clone(),
                source,
            })?;
    }
    drop(staging_file);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(
            &staging,
            std::fs::Permissions::from_mode(READABLE_SKILL_MODE),
        )
        .map_err(|source| Error::ConfigUnwritable {
            path: staging.clone(),
            source,
        })?;
    }
    if let Err(error) = std::fs::rename(&staging, &file) {
        let _ = std::fs::remove_file(&staging);
        return Err(Error::ConfigUnwritable {
            path: file,
            source: error,
        });
    }
    Ok(SkillInstall { file, change })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_skill_names_every_tool_the_server_can_load() {
        for tool in crate::tool_specs::TOOLS {
            assert!(
                SKILL_DOCUMENT.contains(tool.name),
                "{} is missing from the skill",
                tool.name
            );
        }
    }

    #[test]
    fn the_skill_names_one_migration_path_and_documents_run_once_key() {
        let document = markdown();
        assert!(document.contains("Apply a versioned migration file with `pg_migration_apply`"));
        assert!(!document.contains("Apply a migration with the DDL tools"));
        assert!(document.contains("run_once_key"));
        assert!(!document.contains("Every write tool takes `dry_run: true`"));
    }

    #[test]
    fn the_skill_is_the_only_resource_it_serves() {
        let listed = resources();
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].uri, SKILL_URI);
        let read_back = read(SKILL_URI).expect("the skill reads");
        assert_eq!(read_back.contents.len(), 1);
        assert!(read("skill://ownpg/other.md").is_err());
    }

    #[test]
    fn the_docs_name_every_tool_and_the_skill() {
        let path = concat!(env!("CARGO_MANIFEST_DIR"), "/../../docs/tools.md");
        let docs = std::fs::read_to_string(path).expect("docs/tools.md exists");
        for tool in crate::tool_specs::TOOLS {
            assert!(
                docs.contains(tool.name),
                "{} is missing from docs/tools.md",
                tool.name
            );
        }
        assert!(
            docs.contains(SKILL_URI),
            "the skill is missing from the docs"
        );
    }

    #[test]
    fn an_install_writes_the_built_skill_and_a_second_run_changes_nothing() {
        let home = tempfile::tempdir().expect("a temporary home");
        let installed =
            install(SkillTarget::Claude, Some(home.path()), false).expect("the install");
        assert_eq!(installed.len(), 1);
        assert_eq!(
            installed.first().map(|install| install.change),
            Some(SkillChange::Created)
        );
        let file = home.path().join(".claude/skills/ownpg/SKILL.md");
        assert_eq!(
            std::fs::read_to_string(&file).expect("the installed file"),
            markdown()
        );
        let again = install(SkillTarget::Claude, Some(home.path()), false).expect("the second run");
        assert_eq!(
            again.first().map(|install| install.change),
            Some(SkillChange::Unchanged)
        );
        std::fs::write(&file, "edited").expect("the edit");
        let replaced = install(SkillTarget::Claude, Some(home.path()), false).expect("the repair");
        assert_eq!(
            replaced.first().map(|install| install.change),
            Some(SkillChange::Replaced)
        );
        assert_eq!(
            std::fs::read_to_string(&file).expect("the repaired file"),
            markdown()
        );
    }

    #[test]
    fn auto_installs_into_every_tool_folder_that_exists_and_claude_when_none_does() {
        let agents_only = tempfile::tempdir().expect("a temporary home");
        std::fs::create_dir_all(agents_only.path().join(".agents")).expect("the agents folder");
        let installed =
            install(SkillTarget::Auto, Some(agents_only.path()), false).expect("the install");
        assert_eq!(installed.len(), 1);
        assert!(
            agents_only
                .path()
                .join(".agents/skills/ownpg/SKILL.md")
                .is_file()
        );
        let empty = tempfile::tempdir().expect("a temporary home");
        let fallback = install(SkillTarget::Auto, Some(empty.path()), false).expect("the install");
        assert_eq!(fallback.len(), 1);
        assert!(empty.path().join(".claude/skills/ownpg/SKILL.md").is_file());
    }

    #[test]
    fn a_dry_run_reports_the_change_and_writes_nothing() {
        let home = tempfile::tempdir().expect("a temporary home");
        let planned = install(SkillTarget::Claude, Some(home.path()), true).expect("the dry run");
        assert_eq!(
            planned.first().map(|install| install.change),
            Some(SkillChange::Created)
        );
        assert!(!home.path().join(".claude/skills/ownpg/SKILL.md").exists());
    }

    #[test]
    fn a_target_parses_a_name_or_an_absolute_folder_and_refuses_a_relative_one() {
        assert_eq!(
            SkillTarget::parse("claude").expect("claude"),
            SkillTarget::Claude
        );
        assert_eq!(
            SkillTarget::parse("agents").expect("agents"),
            SkillTarget::Agents
        );
        assert_eq!(SkillTarget::parse("auto").expect("auto"), SkillTarget::Auto);
        assert_eq!(
            SkillTarget::parse("/tmp/skills").expect("a folder"),
            SkillTarget::Folder(PathBuf::from("/tmp/skills"))
        );
        assert!(SkillTarget::parse("relative/skills").is_err());
        assert!(install(SkillTarget::Claude, None, false).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn a_symbolic_link_in_the_way_is_refused() {
        let home = tempfile::tempdir().expect("a temporary home");
        std::fs::create_dir_all(home.path().join(".claude/skills")).expect("the skills folder");
        std::os::unix::fs::symlink("/tmp", home.path().join(".claude/skills/ownpg"))
            .expect("the link");
        assert!(install(SkillTarget::Claude, Some(home.path()), false).is_err());
    }
}
