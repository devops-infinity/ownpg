use futures_util::future::BoxFuture;
use rmcp::model::JsonObject;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use super::{AuditFacts, Call, Outcome, Route, ToolOutput, route};
use crate::error::{Error, Result};
use crate::server::prompts::Plans;
use crate::tool_specs;

const DESCRIPTION: &str = "Read a full guide before a call that is new to you. name is a tool, for its whole description and every argument with its meaning and default; a plan of a whole job, such as restore_after_loss, for its steps with typed calls; or `skill` for the agent skill of OwnPG. It reads no database.";
const SKILL: &str = "skill";

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct GuideArgs {
    #[schemars(
        description = "A tool such as pg_subscription, a plan such as restore_after_loss, or skill."
    )]
    pub name: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, JsonSchema)]
pub struct Guide {
    pub name: String,
    pub text: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub arguments: Option<JsonObject>,
}

fn guide_named(call: &Call, name: &str) -> Result<Option<Guide>> {
    if name == SKILL {
        return Ok(Some(Guide {
            name: name.to_owned(),
            text: crate::skill::markdown().to_owned(),
            arguments: None,
        }));
    }
    let mut loaded = tool_specs::loaded(call.settings());
    loaded.retain(|spec| call.context.policy.permits(&call.principal, spec.name));
    if let Some(route) = super::all_routes()?
        .into_iter()
        .find(|route| route.spec.name == name && loaded.contains(&route.spec))
    {
        return Ok(Some(Guide {
            name: name.to_owned(),
            text: route.tool.description.unwrap_or_default().into_owned(),
            arguments: Some((*route.tool.input_schema).clone()),
        }));
    }
    let plans = Plans::new(&call.context, loaded.iter().map(|spec| spec.name).collect());
    Ok(plans.with_blanks(name).map(|text| Guide {
        name: name.to_owned(),
        text,
        arguments: None,
    }))
}

pub fn guide(call: Call, args: GuideArgs) -> BoxFuture<'static, Outcome> {
    Box::pin(async move {
        let name = args.name.trim();
        let name = name.rsplit('/').next().unwrap_or(name);
        let Some(guide) = guide_named(&call, name)? else {
            return Err(Error::ArgumentInvalid {
                argument: "name".to_owned(),
                detail: format!(
                    "no loaded tool and no plan is named `{name}`; the plans are {}",
                    Plans::names().join(", ")
                ),
            }
            .into());
        };
        let text = match &guide.arguments {
            Some(arguments) => format!(
                "{}\narguments: {}\n",
                guide.text,
                serde_json::Value::Object(arguments.clone())
            ),
            None => guide.text.clone(),
        };
        Ok(ToolOutput::structured(&guide, text)?
            .with_facts(AuditFacts {
                operation: Some("guide".to_owned()),
                ..AuditFacts::default()
            })
            .into())
    })
}

pub fn routes() -> Result<Vec<Route>> {
    Ok(vec![route::<GuideArgs, Guide, _>(
        &tool_specs::PG_GUIDE,
        DESCRIPTION,
        guide,
    )?])
}
