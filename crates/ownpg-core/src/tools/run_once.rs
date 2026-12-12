use std::collections::HashMap;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use serde_json::{Map, Value};

const TTL: Duration = Duration::from_secs(86_400);
const MAX_ENTRIES: usize = 4_096;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Claim {
    Fresh,
    Running,
    Replay(Value),
    Reused,
}

#[derive(Debug)]
struct Entry {
    fingerprint: String,
    started: Instant,
    result: Option<Value>,
}

#[derive(Debug, Default)]
pub struct RunOnce {
    entries: Mutex<HashMap<(String, String, String), Entry>>,
}

impl RunOnce {
    pub fn begin(
        &self,
        caller: &str,
        tool: &str,
        key: &str,
        fingerprint: &str,
        now: Instant,
    ) -> Claim {
        let mut entries = self
            .entries
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        entries.retain(|_, entry| now.duration_since(entry.started) < TTL);
        let slot = (caller.to_owned(), tool.to_owned(), key.to_owned());
        if let Some(entry) = entries.get(&slot) {
            if entry.fingerprint != fingerprint {
                return Claim::Reused;
            }
            return match &entry.result {
                Some(result) => Claim::Replay(result.clone()),
                None => Claim::Running,
            };
        }
        if entries.len() >= MAX_ENTRIES {
            return Claim::Running;
        }
        entries.insert(
            slot,
            Entry {
                fingerprint: fingerprint.to_owned(),
                started: now,
                result: None,
            },
        );
        Claim::Fresh
    }

    pub fn abandon(&self, caller: &str, tool: &str, key: &str) {
        let mut entries = self
            .entries
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        entries.remove(&(caller.to_owned(), tool.to_owned(), key.to_owned()));
    }

    pub fn settle(&self, caller: &str, tool: &str, key: &str, result: Value) {
        let mut entries = self
            .entries
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(entry) = entries.get_mut(&(caller.to_owned(), tool.to_owned(), key.to_owned()))
        {
            entry.result = Some(result);
        }
    }
}

pub fn validate_key(key: &str) -> Result<(), String> {
    if !(8..=128).contains(&key.len()) {
        return Err("the run-once key must be 8 to 128 characters".to_owned());
    }
    if !key.chars().all(|character| {
        character.is_ascii_alphanumeric() || matches!(character, '.' | '_' | ':' | '-')
    }) {
        return Err(
            "the run-once key may hold only letters, digits, dot, underscore, colon, and hyphen"
                .to_owned(),
        );
    }
    Ok(())
}

#[must_use]
pub fn fingerprint(arguments: &Map<String, Value>) -> String {
    let mut copy = arguments.clone();
    copy.remove("run_once_key");
    let canonical = canonical(&Value::Object(copy));
    crate::audit::sha256_hex(canonical.as_bytes())
}

fn canonical(value: &Value) -> String {
    match value {
        Value::Object(object) => {
            let mut keys: Vec<&String> = object.keys().collect();
            keys.sort_unstable();
            let parts: Vec<String> = keys
                .into_iter()
                .map(|key| {
                    format!(
                        "{}:{}",
                        serde_json::to_string(key).unwrap_or_default(),
                        canonical(&object[key])
                    )
                })
                .collect();
            format!("{{{}}}", parts.join(","))
        }
        Value::Array(elements) => {
            let parts: Vec<String> = elements.iter().map(canonical).collect();
            format!("[{}]", parts.join(","))
        }
        other => serde_json::to_string(other).unwrap_or_default(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn args(key: &str) -> Map<String, Value> {
        json!({"run_once_key": key, "sql": "UPDATE t SET a = 1"})
            .as_object()
            .cloned()
            .expect("an object")
    }

    #[test]
    fn a_fresh_key_runs_once_then_replays_and_a_different_argument_set_is_reused() {
        let store = RunOnce::default();
        let now = Instant::now();
        let arguments = args("rehearsal-key-0001");
        let digest = fingerprint(&arguments);
        assert_eq!(
            store.begin("caller", "pg_run_write", "rehearsal-key-0001", &digest, now),
            Claim::Fresh
        );
        assert_eq!(
            store.begin("caller", "pg_run_write", "rehearsal-key-0001", &digest, now),
            Claim::Running
        );
        store.settle(
            "caller",
            "pg_run_write",
            "rehearsal-key-0001",
            json!({"isError": false}),
        );
        assert_eq!(
            store.begin("caller", "pg_run_write", "rehearsal-key-0001", &digest, now),
            Claim::Replay(json!({"isError": false}))
        );
        let mut other = arguments;
        other.insert("sql".to_owned(), json!("UPDATE t SET a = 2"));
        assert_eq!(
            store.begin(
                "caller",
                "pg_run_write",
                "rehearsal-key-0001",
                &fingerprint(&other),
                now
            ),
            Claim::Reused
        );
    }

    #[test]
    fn an_expired_key_starts_over() {
        let store = RunOnce::default();
        let now = Instant::now();
        let arguments = args("rehearsal-key-0001");
        let digest = fingerprint(&arguments);
        assert_eq!(
            store.begin("caller", "pg_run_write", "rehearsal-key-0001", &digest, now),
            Claim::Fresh
        );
        let later = now + TTL + Duration::from_secs(1);
        assert_eq!(
            store.begin(
                "caller",
                "pg_run_write",
                "rehearsal-key-0001",
                &digest,
                later
            ),
            Claim::Fresh
        );
    }

    #[test]
    fn a_key_must_be_a_short_token() {
        assert!(validate_key("rehearsal-key-0001").is_ok());
        assert!(validate_key("short").is_err());
        assert!(validate_key("has a space").is_err());
    }
}
