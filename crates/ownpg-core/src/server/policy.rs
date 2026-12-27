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
    for (caller, rule) in &file.callers {
        for (name, cap) in [
            ("callsPerMinute", rule.calls_per_minute),
            ("callsPerDay", rule.calls_per_day),
        ] {
            if cap == Some(0) {
                return Err(Error::ConfigMalformed {
                    path: path.to_path_buf(),
                    line: None,
                    detail: format!(
                        "`{name}` of the caller `{caller}` is 0, and a budget is at least 1; to close every tool for a caller, give it an empty `tools` list"
                    ),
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
        let spent_minute = rule
            .calls_per_minute
            .filter(|cap| usage_entry.minute_count >= *cap)
            .map(|cap| {
                let wait_seconds = seconds_left(usage_entry.minute_start, now, MINUTE);
                (wait_seconds, cap, "this minute")
            });
        let spent_day = rule
            .calls_per_day
            .filter(|cap| usage_entry.day_count >= *cap)
            .map(|cap| {
                let wait_seconds = seconds_left(usage_entry.day_start, now, DAY);
                (wait_seconds, cap, "24 hours")
            });
        let last_to_reopen = spent_minute
            .into_iter()
            .chain(spent_day)
            .max_by_key(|(wait_seconds, ..)| *wait_seconds);
        if let Some((wait_seconds, cap, period)) = last_to_reopen {
            return Err(Error::BudgetSpent {
                reason: format!("{caller} has used its {cap} calls for {period}"),
                wait_seconds,
            });
        }
        usage_entry.minute_count += 1;
        usage_entry.day_count += 1;
        Ok(())
    }
}

fn seconds_left(start: Option<Instant>, now: Instant, length: Duration) -> u64 {
    start
        .map_or(length, |start| {
            (start + length).saturating_duration_since(now)
        })
        .as_secs()
        .saturating_add(1)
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
    fn a_budget_of_zero_names_the_file_the_caller_and_what_to_write() {
        for name in ["callsPerMinute", "callsPerDay"] {
            let directory = tempfile::tempdir().unwrap();
            let path = directory.path().join("callers.json");
            let text = format!(r#"{{"callers": {{"reader": {{"{name}": 0}}}}}}"#);
            std::fs::write(&path, text).unwrap();
            let refused = load(&path).unwrap_err();
            assert_eq!(refused.id().as_str(), "config.malformed");
            let message = refused.to_string();
            for part in ["callers.json", name, "`reader`"] {
                assert!(message.contains(part), "{message}");
            }
            assert!(refused.remedy().contains("Correct the file"), "{refused}");
        }
        let closed = policy(r#"{"callers": {"reader": {"tools": []}}}"#);
        assert!(!closed.permits("reader", "pg_health"));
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

    #[test]
    fn every_spent_budget_names_a_wait_after_which_the_same_call_goes_through() {
        let now = Instant::now() + DAY * 2;
        let ago = |seconds: u64| Some(now - Duration::from_secs(seconds));
        for (has_minute_cap, has_day_cap) in
            [(false, false), (false, true), (true, false), (true, true)]
        {
            let rule = serde_json::json!({
                "tools": ["pg_health"],
                "callsPerMinute": has_minute_cap.then_some(2),
                "callsPerDay": has_day_cap.then_some(2),
            });
            let policy = policy(&serde_json::json!({"callers": {"reader": &rule}}).to_string());
            for (minute_count, day_count) in [(0, 0), (0, 2), (2, 0), (2, 2)] {
                for minute_age in [0, 50, 60] {
                    for day_age in [0, 86_390, 86_400] {
                        let facts = format!(
                            "{rule}: {minute_count} {day_count}, {minute_age} s {day_age} s"
                        );
                        let usage = Usage {
                            minute_start: ago(minute_age),
                            minute_count,
                            day_start: ago(day_age),
                            day_count,
                        };
                        policy
                            .usage
                            .lock()
                            .unwrap()
                            .insert("reader".to_owned(), usage);
                        let closed = policy.check("reader", "pg_delete", now).unwrap_err();
                        assert_eq!(closed.id().as_str(), "policy.refused", "{facts}");
                        assert!(closed.remedy().contains("Ask the operator"), "{facts}");
                        let minute_wait = (has_minute_cap && minute_count == 2 && minute_age < 60)
                            .then(|| 61 - minute_age);
                        let day_wait = (has_day_cap && day_count == 2 && day_age < 86_400)
                            .then(|| 86_401 - day_age);
                        let answer = policy.check("reader", "pg_health", now);
                        let Some(wait) = minute_wait.max(day_wait) else {
                            assert!(answer.is_ok(), "{facts}");
                            continue;
                        };
                        let refused = answer.unwrap_err();
                        assert_eq!(refused.id().as_str(), "policy.budget_spent", "{facts}");
                        assert_eq!(
                            refused.remedy(),
                            format!("Wait {wait} seconds, then send the same call again."),
                            "{facts}"
                        );
                        let period = if day_wait >= minute_wait {
                            "2 calls for 24 hours"
                        } else {
                            "2 calls for this minute"
                        };
                        assert!(refused.to_string().contains(period), "{facts}: {refused}");
                        let after = |seconds: u64| {
                            let then = now + Duration::from_secs(seconds);
                            policy.check("reader", "pg_health", then)
                        };
                        assert!(after(wait - 2).is_err(), "{facts}");
                        assert!(after(wait).is_ok(), "{facts}");
                    }
                }
            }
        }
    }
}
