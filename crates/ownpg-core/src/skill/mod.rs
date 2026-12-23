use rmcp::ErrorData as McpError;
use rmcp::model::{
    ReadResourceResult, Resource, ResourceContents, Skill, SkillFrontmatter, SkillResource,
    SkillResources,
};

mod copy;
mod install;
mod switch;

pub use copy::{SKILL_BUILD_RECORD, SkillClient, SkillClientCopy, SkillCopy, inspect_clients};
pub use install::{
    SkillChange, SkillInstall, SkillInstallOptions, SkillNotice, SkillTarget, install,
    install_on_start, no_client_folder,
};
pub use switch::{
    AUTO_INSTALL_VARIABLE, SkillSwitch, SkillSwitchSource, switch_word, write_switch,
};

pub const SKILL_NAME: &str = "ownpg";
pub const SKILL_URI: &str = "skill://ownpg/SKILL.md";
pub const SKILL_FILE_NAME: &str = "SKILL.md";

const SKILL_DOCUMENT: &str = include_str!("../../skill/SKILL.md");
const SKILL_MIME_TYPE: &str = "text/markdown";
const SKILL_RESOURCE_NAME: &str = "ownpg-skill";
const SKILL_TITLE: &str = "OwnPG agent skill";
const SKILL_DESCRIPTION: &str = "How to pick an OwnPG tool by job, follow the mode and confirmation rules, page a result, recover from a failed call, and act on a problem of OwnPG itself. Read it before the first tool call.";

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
        SkillResources::Files(vec![SkillResource::new(
            SKILL_URI,
            format!(
                "sha256:{}",
                crate::hash::sha256_hex(SKILL_DOCUMENT.as_bytes())
            ),
            u64::try_from(SKILL_DOCUMENT.len()).unwrap_or(u64::MAX),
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

#[cfg(test)]
mod tests {
    use super::*;

    const SKILL_CHARACTER_LIMIT: usize = 5000;
    const SQL_FUNCTIONS: [&str; 3] = ["pg_read_file", "pg_ls_dir", "pg_advisory_lock"];

    #[test]
    fn the_listed_skill_carries_the_digest_and_the_size_of_its_text() {
        let listed = serde_json::to_value(mcp_skill()).unwrap();
        let file = &listed["resources"][0];
        let digest = file["digest"].as_str().unwrap().strip_prefix("sha256:");
        assert_eq!(
            digest.unwrap(),
            crate::hash::sha256_hex(SKILL_DOCUMENT.as_bytes())
        );
        assert_eq!(file["size"], SKILL_DOCUMENT.len());
    }

    #[test]
    fn the_skill_stays_under_its_character_limit() {
        let length = SKILL_DOCUMENT.chars().count();
        assert!(
            length < SKILL_CHARACTER_LIMIT,
            "the skill holds {length} characters"
        );
    }

    #[test]
    fn every_tool_the_skill_names_is_a_tool_the_server_can_load() {
        let mut named = 0;
        for word in SKILL_DOCUMENT.split(|character: char| {
            !character.is_ascii_lowercase() && !character.is_ascii_digit() && character != '_'
        }) {
            let name = word.strip_prefix("mcp__ownpg__").unwrap_or(word);
            if SQL_FUNCTIONS.contains(&name) {
                continue;
            }
            if name.starts_with("pg_") {
                assert!(
                    crate::tool_specs::spec(name).is_some(),
                    "{name} is not a tool"
                );
                named += 1;
            }
        }
        assert!(named > 20);
    }

    fn quoted_words() -> Vec<&'static str> {
        SKILL_DOCUMENT
            .lines()
            .flat_map(|line| line.split('`').skip(1).step_by(2))
            .collect()
    }

    #[test]
    fn every_code_the_skill_names_exists() {
        use crate::error::ErrorId;
        let known_errors = [
            ErrorId::ConfirmationRequired,
            ErrorId::CommitOutcomeUnknown,
            ErrorId::PrivilegeMissing,
            ErrorId::ObjectBusy,
            ErrorId::ScopeInsufficient,
            ErrorId::RoleRefused,
        ]
        .map(ErrorId::as_str);
        let mut problem_codes = 0;
        for word in quoted_words() {
            let is_code = word.split_once('.').is_some_and(|(area, state)| {
                [area, state].iter().all(|part| {
                    !part.is_empty()
                        && part
                            .bytes()
                            .all(|byte| byte.is_ascii_lowercase() || byte == b'_')
                })
            });
            if !is_code || known_errors.contains(&word) {
                continue;
            }
            assert!(
                crate::notices::KINDS.iter().any(|kind| kind.code == word),
                "{word} is no code"
            );
            problem_codes += 1;
        }
        assert!(problem_codes >= 5, "{problem_codes}");
    }

    #[test]
    fn every_argument_and_field_the_skill_names_exists() {
        let routes = crate::tools::all_routes().unwrap();
        let schemas: String = routes
            .iter()
            .map(|route| serde_json::to_string(&route.tool).unwrap())
            .chain([
                serde_json::to_string(&schemars::schema_for!(crate::notices::Problem)).unwrap(),
            ])
            .collect();
        for word in [
            "database",
            "schema",
            "focus",
            "table",
            "dry_run",
            "confirm",
            "new_database",
            "cursor",
            "truncated",
            "run_once_key",
            "check",
            "has_passed",
            "undo",
            "notes",
            "problems",
            "nextCalls",
            "code",
            "level",
            "effect",
            "who_can_fix",
            "remedy",
        ] {
            assert!(
                quoted_words().iter().any(|quoted| quoted.starts_with(word)),
                "the skill no longer names {word}"
            );
            assert!(
                schemas.contains(&format!("\"{word}\"")),
                "{word} is unknown"
            );
        }
        for word in [
            "agent",
            "operator",
            "tool_itself",
            "developer",
            "data_lost",
            "damaged",
        ] {
            assert!(quoted_words().contains(&word), "{word}");
            assert!(
                schemas.contains(&format!("\"{word}\"")),
                "{word} is unknown"
            );
        }
    }

    #[test]
    fn every_prompt_and_sql_function_the_skill_names_works() {
        for name in crate::server::jobs::ALL {
            assert!(quoted_words().contains(&name), "{name}");
        }
        for name in SQL_FUNCTIONS {
            assert!(quoted_words().contains(&name), "{name}");
            let sql = format!("SELECT {name}('1')");
            let classified = crate::classify::classify(&sql).unwrap();
            assert!(classified.refusals.is_empty(), "{sql}");
        }
    }

    #[test]
    fn the_skill_shows_a_call_for_each_surface() {
        assert!(SKILL_DOCUMENT.contains("`mcp__ownpg__pg_run_query`"));
        assert!(SKILL_DOCUMENT.contains("`POST /v1/tools/pg_run_query`"));
    }

    #[test]
    fn the_skill_sends_versioned_files_to_the_migration_tools() {
        assert!(markdown().contains(
            "Versioned files: `pg_migration_create`, `pg_migration_plan`, `pg_migration_apply`, `pg_migration_undo`"
        ));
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
    fn the_frontmatter_closes_once_and_grants_only_read_only_tools() {
        let mut parts = SKILL_DOCUMENT.split("---\n");
        assert_eq!(parts.next(), Some(""));
        let frontmatter = parts.next().expect("the frontmatter");
        assert!(
            parts
                .next()
                .is_some_and(|body| body.starts_with("\n# OwnPG\n"))
        );
        assert!(parts.next().is_none(), "a stray --- line is in the skill");
        let grants = frontmatter
            .lines()
            .find_map(|line| line.strip_prefix("allowed-tools: "))
            .expect("the grants");
        let mut checked = 0;
        for grant in grants.split(", ") {
            let tool = grant
                .strip_prefix("mcp__ownpg__")
                .and_then(crate::tool_specs::spec);
            assert!(
                tool.is_some_and(|tool| tool.is_read_only),
                "{grant} is not a read-only tool"
            );
            checked += 1;
        }
        assert!(checked > 0);
    }

    #[test]
    fn the_skill_never_calls_a_blind_retry_harmless() {
        assert!(!SKILL_DOCUMENT.contains("does no harm"));
        assert!(SKILL_DOCUMENT.contains("run_once_key"));
        assert!(SKILL_DOCUMENT.contains("## Server not there"));
    }
}
