use std::collections::HashMap;
use std::path::Path;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use serde::Deserialize;

use crate::error::{Error, Result};
use crate::tool_specs;

const MINUTE: Duration = Duration::from_secs(60);
const DAY: Duration = Duration::from_secs(86_400);

#[derive(Debug, Clone, Deserialize, Default)]
#[serde(deny_unknown_fields)]
struct PolicyFile {
    #[serde(default)]
    callers: HashMap<String, CallerRule>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct CallerRule {
    #[serde(default)]
    tools: Option<Vec<String>>,
    #[serde(default)]
    calls_per_minute: Option<u32>,
    #[serde(default)]
    calls_per_day: Option<u32>,
}

#[derive(Debug, Default)]
struct Usage {
    minute_start: Option<Instant>,
    minute_count: u32,
    day_start: Option<Instant>,
    day_count: u32,
}

#[derive(Debug, Default)]
pub struct Policy {
    rules: HashMap<String, CallerRule>,
    usage: Mutex<HashMap<String, Usage>>,
}

impl Policy {
    pub fn load(path: &Path) -> Result<Self> {
        let is_absent = std::fs::symlink_metadata(path)
            .is_err_and(|error| error.kind() == std::io::ErrorKind::NotFound);
        if is_absent {
            return Ok(Self::default());
        }
        let text = std::fs::read_to_string(path).map_err(|source| Error::ConfigUnreadable {
            path: path.to_path_buf(),
            source,
        })?;
        let file: PolicyFile =
            serde_json::from_str(&text).map_err(|error| Error::ConfigMalformed {
                path: path.to_path_buf(),
                line: None,
                detail: error.to_string(),
            })?;
        for (caller, rule) in &file.callers {
            for tool in rule.tools.iter().flatten() {
                if tool_specs::spec(tool).is_none() {
                    tracing::warn!(
                        path = %path.display(),
                        caller,
                        tool,
                        "the caller policy names a tool that does not exist; the name grants nothing, and the rest of the list counts"
                    );
                }
            }
            for (name, cap) in [
                ("callsPerMinute", rule.calls_per_minute),
                ("callsPerDay", rule.calls_per_day),
            ] {
                if cap == Some(0) {
                    return Err(Error::ConfigInvalid {
                        setting: format!("callers.{name}"),
                        value: "0".to_owned(),
                        detail: "the budget must be at least 1".to_owned(),
                    });
                }
            }
        }
        Ok(Self {
            rules: file.callers,
            usage: Mutex::new(HashMap::new()),
        })
    }

    #[must_use]
    pub fn permits(&self, caller: &str, tool: &str) -> bool {
        self.rules
            .get(caller)
            .and_then(|rule| rule.tools.as_ref())
            .is_none_or(|tools| tools.iter().any(|allowed| allowed == tool))
    }

    pub fn check(&self, caller: &str, tool: &str, now: Instant) -> Result<()> {
        if !self.permits(caller, tool) {
            return Err(Error::PolicyRefused {
                reason: format!("the caller policy for {caller} does not allow {tool}"),
            });
        }
        self.spend(caller, now)
    }

    pub fn check_request(
        &self,
        caller: &str,
        tools: &[&str],
        request: &str,
        now: Instant,
    ) -> Result<()> {
        if let Some(tool) = tools.iter().find(|tool| !self.permits(caller, tool)) {
            return Err(Error::PolicyRefused {
                reason: format!(
                    "{request} needs {tool}, which the caller policy for {caller} does not allow"
                ),
            });
        }
        self.spend(caller, now)
    }

    fn spend(&self, caller: &str, now: Instant) -> Result<()> {
        let Some(rule) = self.rules.get(caller) else {
            return Ok(());
        };
        let mut usage = self
            .usage
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let usage_entry = usage.entry(caller.to_owned()).or_default();
        window(
            &mut usage_entry.minute_start,
            &mut usage_entry.minute_count,
            now,
            MINUTE,
        );
        window(
            &mut usage_entry.day_start,
            &mut usage_entry.day_count,
            now,
            DAY,
        );
        if let Some(cap) = rule.calls_per_minute
            && usage_entry.minute_count >= cap
        {
            return Err(Error::PolicyRefused {
                reason: format!("{caller} has used its {cap} calls for this minute"),
            });
        }
        if let Some(cap) = rule.calls_per_day
            && usage_entry.day_count >= cap
        {
            return Err(Error::PolicyRefused {
                reason: format!("{caller} has used its {cap} calls for this day"),
            });
        }
        usage_entry.minute_count += 1;
        usage_entry.day_count += 1;
        Ok(())
    }
}

fn window(start: &mut Option<Instant>, call_count: &mut u32, now: Instant, length: Duration) {
    if start.is_none_or(|start| now.duration_since(start) >= length) {
        *start = Some(now);
        *call_count = 0;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn policy(callers: &str) -> Policy {
        let file: PolicyFile = serde_json::from_str(callers).expect("valid policy");
        Policy {
            rules: file.callers,
            usage: Mutex::new(HashMap::new()),
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_policy_that_cannot_be_reached_stops_the_start() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("callers.json");
        assert!(Policy::load(&path).unwrap().rules.is_empty());
        std::os::unix::fs::symlink(directory.path().join("gone.json"), &path).unwrap();
        let refused = Policy::load(&path).unwrap_err();
        assert_eq!(refused.id().as_str(), "config.unreadable");
        let behind_a_file = directory.path().join("file");
        std::fs::write(&behind_a_file, "x").unwrap();
        assert!(Policy::load(&behind_a_file.join("callers.json")).is_err());
    }

    #[test]
    fn a_rule_limits_the_tools_a_caller_may_use() {
        let policy = policy(r#"{"callers": {"reader": {"tools": ["pg_health", "pg_run_query"]}}}"#);
        assert!(policy.permits("reader", "pg_health"));
        assert!(!policy.permits("reader", "pg_delete"));
        assert!(policy.permits("other", "pg_delete"));
    }

    #[test]
    fn a_rule_also_holds_for_a_request_that_is_not_a_tool_call() {
        let policy =
            policy(r#"{"callers": {"reader": {"tools": ["pg_describe"], "callsPerMinute": 2}}}"#);
        let now = Instant::now();
        let ask = |tools: &[&str]| policy.check_request("reader", tools, "resources/read", now);
        let refused = ask(&["pg_describe", "pg_list_objects"]).unwrap_err();
        assert!(
            refused
                .to_string()
                .contains("resources/read needs pg_list_objects"),
            "{refused}"
        );
        assert!(ask(&["pg_describe"]).is_ok());
        assert!(policy.check("reader", "pg_describe", now).is_ok());
        assert!(ask(&["pg_describe"]).is_err(), "one budget holds for both");
        assert!(
            policy
                .check_request("other", &["pg_list_objects"], "resources/read", now)
                .is_ok()
        );
    }

    #[test]
    fn the_minute_budget_refuses_and_then_resets() {
        let policy = policy(r#"{"callers": {"reader": {"callsPerMinute": 2}}}"#);
        let start = Instant::now();
        assert!(policy.check("reader", "pg_health", start).is_ok());
        assert!(policy.check("reader", "pg_health", start).is_ok());
        assert!(policy.check("reader", "pg_health", start).is_err());
        let later = start + MINUTE + Duration::from_secs(1);
        assert!(policy.check("reader", "pg_health", later).is_ok());
    }

    #[test]
    fn the_day_budget_refuses_a_caller_past_its_cap() {
        let policy = policy(r#"{"callers": {"reader": {"callsPerDay": 1}}}"#);
        let start = Instant::now();
        assert!(policy.check("reader", "pg_health", start).is_ok());
        assert!(policy.check("reader", "pg_health", start).is_err());
    }

    #[test]
    fn a_name_of_no_tool_grants_nothing_and_the_rest_of_the_list_counts() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("callers.json");
        std::fs::write(
            &path,
            r#"{"callers": {"reader": {"tools": ["pg_nope", "pg_health"]}, "nobody": {"tools": ["pg_nope"]}}}"#,
        )
        .unwrap();
        let policy = Policy::load(&path).unwrap();
        assert!(policy.permits("reader", "pg_health"));
        assert!(!policy.permits("reader", "pg_delete"));
        assert!(!policy.permits("nobody", "pg_health"));
    }
}
