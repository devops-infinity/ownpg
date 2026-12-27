use futures_util::future::BoxFuture;
use rmcp::model::JsonObject;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use super::{AuditFacts, Call, Outcome, Route, ToolOutput, route};
use crate::error::{Error, Result};
use crate::server::prompts::{Plan, Plans};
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

const NAME: &str = "name";

fn guide_named(call: &Call, name: &str) -> Result<Guide> {
    let with_text = |text: String| Guide {
        name: name.to_owned(),
        text,
        arguments: None,
    };
    if name == SKILL {
        return Ok(with_text(crate::skill::markdown().to_owned()));
    }
    let scopes = call.scopes.as_deref();
    if let Some(spec) = tool_specs::spec(name) {
        if let Some(obstacle) = call.context.obstacle(spec, &call.principal, scopes) {
            return Err(obstacle.into_error(NAME));
        }
        if let Some(route) = super::all_routes()?
            .into_iter()
            .find(|route| route.spec.name == name)
        {
            return Ok(Guide {
                arguments: Some((*route.tool.input_schema).clone()),
                ..with_text(route.tool.description.unwrap_or_default().into_owned())
            });
        }
    }
    let plans = Plans::new(&call.context, &call.principal, scopes);
    match plans.with_blanks(name) {
        Plan::Ready(text) => Ok(with_text(text)),
        Plan::Blocked(obstacle) => Err(obstacle.into_error(NAME)),
        Plan::Unknown => Err(Error::ArgumentInvalid {
            argument: NAME.to_owned(),
            detail: unknown_name(name, &plans.ready_names()),
        }),
    }
}

fn unknown_name(name: &str, ready_plans: &[String]) -> String {
    let plans = if ready_plans.is_empty() {
        "no plan can be used with the tools of this caller".to_owned()
    } else {
        format!("the plans are {}", ready_plans.join(", "))
    };
    format!("no tool and no plan is named `{name}`; {plans}")
}

pub fn guide(call: Call, args: GuideArgs) -> BoxFuture<'static, Outcome> {
    Box::pin(async move {
        let name = args.name.trim();
        let name = name.rsplit('/').next().unwrap_or(name);
        let guide = guide_named(&call, name)?;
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
