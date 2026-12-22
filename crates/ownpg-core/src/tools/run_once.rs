use std::collections::HashMap;
use std::sync::{Mutex, MutexGuard};
use std::time::{Duration, Instant};

use serde_json::{Map, Value};

use crate::error::{Error, Result};

pub const ARGUMENT: &str = "run_once_key";
const TTL: Duration = Duration::from_secs(86_400);
const MAX_ENTRIES: usize = 4_096;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Claim {
    Fresh,
    Running,
    Replay(Value),
    Reused,
    OutcomeUnknown,
    Full { wait: Duration },
}

#[derive(Debug)]
enum State {
    Running,
    Answered(Value),
    OutcomeUnknown,
}

type Slot = (String, String, String);

#[derive(Debug)]
struct Entry {
    fingerprint: String,
    started: Instant,
    state: State,
}

#[derive(Debug, Default)]
pub struct RunOnce {
    claim_entries: Mutex<HashMap<Slot, Entry>>,
}

fn slot(caller: &str, tool: &str, key: &str) -> Slot {
    (caller.to_owned(), tool.to_owned(), key.to_owned())
}

impl RunOnce {
    fn entries(&self) -> MutexGuard<'_, HashMap<Slot, Entry>> {
        self.claim_entries
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    pub fn begin(
        &self,
        caller: &str,
        tool: &str,
        key: &str,
        fingerprint: &str,
        now: Instant,
    ) -> Claim {
        let mut claims = self.entries();
        claims.retain(|_, claim| now.duration_since(claim.started) < TTL);
        let slot = slot(caller, tool, key);
        if let Some(claim) = claims.get(&slot) {
            if claim.fingerprint != fingerprint {
                return Claim::Reused;
            }
            return match &claim.state {
                State::Answered(answer) => Claim::Replay(answer.clone()),
                State::Running => Claim::Running,
                State::OutcomeUnknown => Claim::OutcomeUnknown,
            };
        }
        if claims.len() >= MAX_ENTRIES {
            let wait = claims
                .values()
                .map(|claim| TTL.saturating_sub(now.duration_since(claim.started)))
                .min()
                .unwrap_or(TTL);
            return Claim::Full { wait };
        }
        claims.insert(
            slot,
            Entry {
                fingerprint: fingerprint.to_owned(),
                started: now,
                state: State::Running,
            },
        );
        Claim::Fresh
    }

    pub fn abandon(&self, caller: &str, tool: &str, key: &str) {
        self.entries().remove(&slot(caller, tool, key));
    }

    pub fn settle(&self, caller: &str, tool: &str, key: &str, answer: Value) {
        self.set_state(caller, tool, key, State::Answered(answer));
    }

    pub fn hold_unknown(&self, caller: &str, tool: &str, key: &str) {
        self.set_state(caller, tool, key, State::OutcomeUnknown);
    }

    fn set_state(&self, caller: &str, tool: &str, key: &str, state: State) {
        if let Some(claim) = self.entries().get_mut(&slot(caller, tool, key)) {
            claim.state = state;
        }
    }

    pub fn claim(
        &self,
        caller: &str,
        tool: &str,
        is_read_only: bool,
        arguments: &Map<String, Value>,
        now: Instant,
    ) -> Result<Admission<'_>> {
        let Some(key) = arguments.get(ARGUMENT).and_then(Value::as_str) else {
            return Ok(Admission::Unkeyed);
        };
        let unusable = |detail: String| Error::ArgumentInvalid {
            argument: ARGUMENT.to_owned(),
            detail,
        };
        if is_read_only {
            return Err(unusable(
                "only a tool that changes the database takes this key".to_owned(),
            ));
        }
        validate_key(key).map_err(unusable)?;
        match self.begin(caller, tool, key, &fingerprint(arguments), now) {
            Claim::Fresh => Ok(Admission::Claimed(Held {
                store: self,
                caller: caller.to_owned(),
                tool: tool.to_owned(),
                key: key.to_owned(),
                is_settled: false,
            })),
            Claim::Replay(answer) => Ok(Admission::Replay(answer)),
            Claim::Running => Err(unusable(
                "a call with this key is still running; wait for it to finish".to_owned(),
            )),
            Claim::Reused => Err(unusable(
                "this key was already used with different arguments".to_owned(),
            )),
            Claim::OutcomeUnknown => Err(Error::CommitOutcomeUnknown {
                operation: "the first call with this run_once_key".to_owned(),
            }),
            Claim::Full { wait } => Err(Error::RunOnceFull {
                capacity: MAX_ENTRIES,
                wait_seconds: wait.as_secs().max(1),
            }),
        }
    }
}

#[derive(Debug)]
pub enum Admission<'a> {
    Unkeyed,
    Claimed(Held<'a>),
    Replay(Value),
}

#[derive(Debug)]
pub struct Held<'a> {
    store: &'a RunOnce,
    caller: String,
    tool: String,
    key: String,
    is_settled: bool,
}

impl Held<'_> {
    pub fn answer(mut self, answer: Value) {
        self.is_settled = true;
        self.store
            .settle(&self.caller, &self.tool, &self.key, answer);
    }

    pub fn release(mut self) {
        self.is_settled = true;
        self.store.abandon(&self.caller, &self.tool, &self.key);
    }

    pub fn fail(self, error: &Error) {
        if !error.leaves_outcome_unknown() {
            self.release();
        }
    }
}

impl Drop for Held<'_> {
    fn drop(&mut self) {
        if !self.is_settled {
            self.store.hold_unknown(&self.caller, &self.tool, &self.key);
        }
    }
}

pub fn validate_key(key: &str) -> std::result::Result<(), String> {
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
    copy.remove(ARGUMENT);
    let canonical = canonical(&Value::Object(copy));
    crate::hash::sha256_hex(canonical.as_bytes())
}

fn canonical(node: &Value) -> String {
    match node {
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

    fn claimed(store: &RunOnce, key: &str) -> Result<()> {
        match store.claim("caller", "pg_run_write", false, &args(key), Instant::now())? {
            Admission::Claimed(held) => {
                held.release();
                Ok(())
            }
            other => panic!("expected a fresh claim, got {other:?}"),
        }
    }

    fn hold(store: &RunOnce) -> Held<'_> {
        match store.claim(
            "caller",
            "pg_run_write",
            false,
            &args("rehearsal-key-0001"),
            Instant::now(),
        ) {
            Ok(Admission::Claimed(held)) => held,
            other => panic!("expected a fresh claim, got {other:?}"),
        }
    }

    #[test]
    fn an_unknown_outcome_keeps_the_key_and_tells_the_caller_to_read_the_rows() {
        let store = RunOnce::default();
        hold(&store).fail(&Error::CommitOutcomeUnknown {
            operation: "COMMIT".to_owned(),
        });
        let refused = claimed(&store, "rehearsal-key-0001").unwrap_err();
        assert_eq!(refused.id().as_str(), "commit.outcome_unknown");
        assert!(refused.remedy().contains("Read the affected rows"));
    }

    #[test]
    fn a_failure_that_changed_nothing_frees_the_key() {
        let store = RunOnce::default();
        hold(&store).fail(&Error::SqlFailed {
            sqlstate: Some("23505".to_owned()),
            message: "duplicate key".to_owned(),
        });
        claimed(&store, "rehearsal-key-0001").unwrap();
    }

    #[test]
    fn a_call_that_vanishes_before_it_answers_leaves_the_key_held() {
        let store = RunOnce::default();
        drop(hold(&store));
        let refused = claimed(&store, "rehearsal-key-0001").unwrap_err();
        assert_eq!(refused.id().as_str(), "commit.outcome_unknown");
    }

    #[test]
    fn a_full_store_says_so_with_the_wait_until_a_key_expires() {
        let store = RunOnce::default();
        let now = Instant::now();
        for index in 0..MAX_ENTRIES {
            assert_eq!(
                store.begin(
                    "caller",
                    "pg_run_write",
                    &format!("key-{index:05}"),
                    "f",
                    now
                ),
                Claim::Fresh
            );
        }
        let later = now + Duration::from_secs(400);
        let refused = store
            .claim(
                "caller",
                "pg_run_write",
                false,
                &args("rehearsal-key-0001"),
                later,
            )
            .unwrap_err();
        assert_eq!(refused.id().as_str(), "run_once.full");
        assert!(refused.remedy().contains("86000 seconds"), "{refused:?}");
        assert!(refused.to_string().contains("did not run"), "{refused}");
    }

    #[test]
    fn a_key_must_be_a_short_token() {
        assert!(validate_key("rehearsal-key-0001").is_ok());
        assert!(validate_key("short").is_err());
        assert!(validate_key("has a space").is_err());
    }
}
