use std::collections::HashMap;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde::Deserialize;

use crate::error::{Error, Result};
use crate::notices::{CALLER_POLICY, CALLER_POLICY_NAMES, NoticeBoard};
use crate::tool_specs;
use crate::watched_file::{WatchedFile, is_absent};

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

type Rules = HashMap<String, CallerRule>;

#[derive(Debug)]
pub struct Policy {
    rules: WatchedFile<Rules>,
    usage: Mutex<HashMap<String, Usage>>,
}

fn follow_the_names(rules: &Rules, notices: &NoticeBoard) {
    let mut unknown: Vec<&str> = rules
        .values()
        .flat_map(|rule| rule.tools.iter().flatten())
        .filter(|tool| tool_specs::spec(tool).is_none())
        .map(String::as_str)
        .collect();
    unknown.sort_unstable();
    unknown.dedup();
    if unknown.is_empty() {
        notices.recovered(
            &CALLER_POLICY_NAMES,
            "every tool that the caller policy names exists",
        );
    } else {
        notices.failing(
            CALLER_POLICY_NAMES
                .report("the caller policy (callers.json) names a tool that does not exist")
                .because(&unknown.join(", ")),
        );
    }
}

fn read_rules(path: &Path, notices: &NoticeBoard) -> Result<Option<Rules>> {
    if is_absent(path) {
        follow_the_names(&Rules::new(), notices);
        return Ok(None);
    }
    let text = std::fs::read_to_string(path).map_err(|source| Error::ConfigUnreadable {
        path: path.to_path_buf(),
        source,
    })?;
    let file: PolicyFile = serde_json::from_str(&text).map_err(|error| Error::ConfigMalformed {
        path: path.to_path_buf(),
        line: None,
        detail: error.to_string(),
    })?;
    for rule in file.callers.values() {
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
    follow_the_names(&file.callers, notices);
    Ok(Some(file.callers))
}

impl Policy {
    pub fn load(path: &Path, notices: Arc<NoticeBoard>) -> Result<Self> {
        let board = Arc::clone(&notices);
        Ok(Self {
            rules: WatchedFile::open(
                path.to_path_buf(),
                &CALLER_POLICY,
                "the caller policy",
                notices,
                move |path| read_rules(path, &board),
                None,
            )?,
            usage: Mutex::new(HashMap::new()),
        })
    }

    #[must_use]
    pub fn permits(&self, caller: &str, tool: &str) -> bool {
        self.rules
            .current()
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
        let rules = self.rules.current();
        let Some(rule) = rules.get(caller) else {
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

    fn load(path: &Path) -> Result<Policy> {
        Policy::load(path, Arc::new(NoticeBoard::in_memory()))
    }

    fn policy(callers: &str) -> Policy {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("callers.json");
        std::fs::write(&path, callers).unwrap();
        load(&path).unwrap()
    }

    #[test]
    fn an_edit_of_the_policy_counts_at_the_next_call_and_a_broken_one_opens_nothing() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("callers.json");
        std::fs::write(
            &path,
            r#"{"callers": {"reader": {"tools": ["pg_health"]}}}"#,
        )
        .unwrap();
        let policy = load(&path).unwrap();
        assert!(!policy.permits("reader", "pg_delete"));
        std::fs::write(
            &path,
            r#"{"callers": {"reader": {"tools": ["pg_delete"]}}}"#,
        )
        .unwrap();
        assert!(policy.permits("reader", "pg_delete"));
        assert!(!policy.permits("reader", "pg_health"));
        std::fs::write(&path, r#"{"callers": {"reader": "#).unwrap();
        assert!(!policy.permits("reader", "pg_health"));
        std::fs::remove_file(&path).unwrap();
        assert!(!policy.permits("reader", "pg_health"));
    }

    #[cfg(unix)]
    #[test]
    fn a_policy_that_cannot_be_reached_stops_the_start() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("callers.json");
        assert!(load(&path).unwrap().rules.current().is_empty());
        std::os::unix::fs::symlink(directory.path().join("gone.json"), &path).unwrap();
        let refused = load(&path).unwrap_err();
        assert_eq!(refused.id().as_str(), "config.unreadable");
        let behind_a_file = directory.path().join("file");
        std::fs::write(&behind_a_file, "x").unwrap();
        assert!(load(&behind_a_file.join("callers.json")).is_err());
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
        let policy = load(&path).unwrap();
        assert!(policy.permits("reader", "pg_health"));
        assert!(!policy.permits("reader", "pg_delete"));
        assert!(!policy.permits("nobody", "pg_health"));
    }
}
