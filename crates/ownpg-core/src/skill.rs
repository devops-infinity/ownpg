use rmcp::ErrorData as McpError;
use rmcp::model::{
    ReadResourceResult, Resource, ResourceContents, Skill, SkillFrontmatter, SkillResource,
    SkillResources,
};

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
}
