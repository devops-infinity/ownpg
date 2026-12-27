mod journal;

use std::collections::HashMap;
use std::path::Path;
use std::sync::{Arc, Mutex, MutexGuard};

use serde_json::{Map, Value};

use self::journal::{Journal, Owner, Stage};
use crate::error::{Error, Result};
use crate::notices::NoticeBoard;

pub const ARGUMENT: &str = "run_once_key";
const TTL_SECONDS: u64 = 86_400;
const MAX_ENTRIES: usize = 4_096;
const TARGET_CHARS: usize = 16;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Claim {
    Fresh,
    Running,
    RunningElsewhere,
    Replay(Value),
    AnsweredBefore { started_at_seconds: u64 },
    Reused,
    OutcomeUnknown { started_at_seconds: u64 },
    StoppedPartway { started_at_seconds: u64 },
    Full { wait_seconds: u64 },
}

#[derive(Debug)]
enum State {
    Running,
    Answered(Value),
    OutcomeUnknown,
    StoppedPartway,
}

type Slot = (String, String, String);

#[derive(Debug)]
struct Entry {
    fingerprint: String,
    started_at_seconds: u64,
    state: State,
}

#[derive(Debug, Default)]
pub struct RunOnce {
    claim_entries: Mutex<HashMap<Slot, Entry>>,
    journal: Option<Journal>,
}

#[must_use]
pub fn unix_seconds() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_secs())
}

fn shown_time(started_at_seconds: u64) -> String {
    i64::try_from(started_at_seconds)
        .ok()
        .and_then(|started_at_seconds| {
            time::OffsetDateTime::from_unix_timestamp(started_at_seconds).ok()
        })
        .and_then(|started_at_seconds| {
            started_at_seconds
                .format(&time::format_description::well_known::Rfc3339)
                .ok()
        })
        .unwrap_or_default()
}

pub(crate) fn target_of(settings: &crate::config::Settings) -> String {
    let connection = &settings.connection;
    let host = connection
        .host
        .as_ref()
        .or(connection.hostaddr.as_ref())
        .map_or("", |host| host.value.as_str());
    let target = format!(
        "{host}\n{}\n{}",
        connection.port.value, settings.database.value
    );
    crate::hash::sha256_hex(target.as_bytes())
        .chars()
        .take(TARGET_CHARS)
        .collect()
}

impl RunOnce {
    #[must_use]
    pub fn for_settings(settings: &crate::config::Settings, notices: Arc<NoticeBoard>) -> Self {
        Self::with_journal_in(&settings.paths.data_dir, &target_of(settings), notices)
    }

    fn with_journal_in(data_dir: &Path, target: &str, notices: Arc<NoticeBoard>) -> Self {
        Self {
            claim_entries: Mutex::default(),
            journal: Some(Journal::new(data_dir, target, notices)),
        }
    }

    fn claims(&self) -> MutexGuard<'_, HashMap<Slot, Entry>> {
        self.claim_entries
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn claim_slot(&self, slot: &Slot, canonical: &str, now: u64) -> Claim {
        let fingerprint = crate::hash::sha256_hex(canonical.as_bytes());
        let mut claims = self.claims();
        claims.retain(|_, claim| now.saturating_sub(claim.started_at_seconds) < TTL_SECONDS);
        if let Some(claim) = claims.get(slot) {
            if claim.fingerprint != fingerprint {
                return Claim::Reused;
            }
            return match &claim.state {
                State::Answered(answer) => Claim::Replay(answer.clone()),
                State::Running => Claim::Running,
                State::OutcomeUnknown => Claim::OutcomeUnknown {
                    started_at_seconds: claim.started_at_seconds,
                },
                State::StoppedPartway => Claim::StoppedPartway {
                    started_at_seconds: claim.started_at_seconds,
                },
            };
        }
        if claims.len() >= MAX_ENTRIES {
            let wait_seconds = claims
                .values()
                .map(|claim| {
                    TTL_SECONDS.saturating_sub(now.saturating_sub(claim.started_at_seconds))
                })
                .min()
                .unwrap_or(TTL_SECONDS);
            return Claim::Full { wait_seconds };
        }
        let journaled = self
            .journal
            .as_ref()
            .and_then(|journal| journal.claim(slot, canonical, now));
        if let Some(known) = journaled {
            let started_at_seconds = known.line.recorded_at_seconds;
            return match (known.line.state, known.owner) {
                _ if !known.is_same => Claim::Reused,
                (Stage::Answered, _) => Claim::AnsweredBefore { started_at_seconds },
                (Stage::Stopped, _) => Claim::StoppedPartway { started_at_seconds },
                (Stage::Running, Owner::ThisServer) => Claim::Running,
                (Stage::Running, Owner::AnotherServer) => Claim::RunningElsewhere,
                (Stage::Running, Owner::Gone) | (Stage::Unknown | Stage::Released, _) => {
                    Claim::OutcomeUnknown { started_at_seconds }
                }
            };
        }
        claims.insert(
            slot.clone(),
            Entry {
                fingerprint,
                started_at_seconds: now,
                state: State::Running,
            },
        );
        Claim::Fresh
    }

    fn journal_stage(&self, claimed_key: &ClaimedKey, stage: Stage) {
        if let Some(journal) = &self.journal {
            journal.settle(
                &claimed_key.slot,
                &claimed_key.canonical,
                stage,
                claimed_key.started_at_seconds,
            );
        }
    }

    fn set_state(&self, slot: &Slot, state: State) {
        if let Some(claim) = self.claims().get_mut(slot) {
            claim.state = state;
        }
    }

    pub fn claim(
        self: &Arc<Self>,
        caller: &str,
        tool: &str,
        is_read_only: bool,
        arguments: &Map<String, Value>,
        now: u64,
    ) -> Result<Admission> {
        let Some(given) = arguments.get(ARGUMENT) else {
            return Ok(Admission::Unkeyed);
        };
        let unusable = |detail: String| Error::ArgumentInvalid {
            argument: ARGUMENT.to_owned(),
            detail,
        };
        let Some(key) = given.as_str() else {
            return Err(unusable(
                "a key as text is expected; nothing ran, so repeat the call with a key such as \"job-20260801-1\", or without one"
                    .to_owned(),
            ));
        };
        if is_read_only {
            return Err(unusable(
                "only a tool that changes something takes this key, and this one only reads; leave `run_once_key` out and send the call again"
                    .to_owned(),
            ));
        }
        validate_key(key).map_err(unusable)?;
        let slot = (caller.to_owned(), tool.to_owned(), key.to_owned());
        let canonical = canonical_arguments(arguments);
        match self.claim_slot(&slot, &canonical, now) {
            Claim::Fresh => Ok(Admission::Claimed(ClaimedKey {
                store: Arc::clone(self),
                slot,
                canonical,
                started_at_seconds: now,
                is_settled: false,
            })),
            Claim::Replay(answer) => Ok(Admission::Replay(answer)),
            Claim::Running => Err(unusable(
                "a call with this key is still running; wait for it to finish".to_owned(),
            )),
            Claim::RunningElsewhere => Err(unusable(
                "the first call with this key is still running in another OwnPG server, so nothing ran now and its rows may not be there yet; wait for it to finish, then send the same call with the same key"
                    .to_owned(),
            )),
            Claim::Reused => Err(unusable(
                "this key was already used with different arguments".to_owned(),
            )),
            Claim::AnsweredBefore { started_at_seconds } => Err(Error::RunOnceAnswered {
                started_at: shown_time(started_at_seconds),
            }),
            Claim::OutcomeUnknown { started_at_seconds } => Err(Error::CommitOutcomeUnknown {
                operation: format!(
                    "the first call with this run_once_key, started at {}",
                    shown_time(started_at_seconds)
                ),
            }),
            Claim::StoppedPartway { started_at_seconds } => Err(Error::RunOnceStopped {
                started_at: shown_time(started_at_seconds),
            }),
            Claim::Full { wait_seconds } => Err(Error::RunOnceFull {
                capacity: MAX_ENTRIES,
                wait_seconds: wait_seconds.max(1),
            }),
        }
    }
}

#[derive(Debug)]
pub enum Admission {
    Unkeyed,
    Claimed(ClaimedKey),
    Replay(Value),
}

#[derive(Debug)]
pub struct ClaimedKey {
    store: Arc<RunOnce>,
    slot: Slot,
    canonical: String,
    started_at_seconds: u64,
    is_settled: bool,
}

impl ClaimedKey {
    pub fn answer(mut self, answer: Value) {
        self.is_settled = true;
        self.store.set_state(&self.slot, State::Answered(answer));
        self.store.journal_stage(&self, Stage::Answered);
    }

    pub fn release(mut self) {
        self.is_settled = true;
        self.store.claims().remove(&self.slot);
        self.store.journal_stage(&self, Stage::Released);
    }

    pub fn stop_partway(mut self) {
        self.is_settled = true;
        self.store.set_state(&self.slot, State::StoppedPartway);
        self.store.journal_stage(&self, Stage::Stopped);
    }
}

impl Drop for ClaimedKey {
    fn drop(&mut self) {
        if !self.is_settled {
            self.store.set_state(&self.slot, State::OutcomeUnknown);
            self.store.journal_stage(self, Stage::Unknown);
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

fn canonical_arguments(arguments: &Map<String, Value>) -> String {
    let mut copy = arguments.clone();
    copy.remove(ARGUMENT);
    canonical(&Value::Object(copy))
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

    fn quiet() -> Arc<NoticeBoard> {
        Arc::new(NoticeBoard::in_memory())
    }
    use serde_json::json;

    const KEY: &str = "rehearsal-key-0001";
    const NOW: u64 = 1_798_000_000;

    fn args(key: &str) -> Map<String, Value> {
        json!({"run_once_key": key, "sql": "UPDATE t SET a = 'hunter2'"})
            .as_object()
            .cloned()
            .expect("an object")
    }

    fn claim_at(
        store: &Arc<RunOnce>,
        arguments: &Map<String, Value>,
        now: u64,
    ) -> Result<Admission> {
        store.claim("caller", "pg_run_write", false, arguments, now)
    }

    fn hold(store: &Arc<RunOnce>, now: u64) -> ClaimedKey {
        match claim_at(store, &args(KEY), now) {
            Ok(Admission::Claimed(claimed_key)) => claimed_key,
            other => panic!("expected a fresh claim, got {other:?}"),
        }
    }

    fn refusal(store: &Arc<RunOnce>, arguments: &Map<String, Value>, now: u64) -> Error {
        match claim_at(store, arguments, now) {
            Err(error) => error,
            other => panic!("expected a refusal, got {other:?}"),
        }
    }

    #[test]
    fn a_fresh_key_runs_once_then_replays_and_a_different_argument_set_is_reused() {
        let store = Arc::new(RunOnce::default());
        let claimed_key = hold(&store, NOW);
        assert!(
            refusal(&store, &args(KEY), NOW)
                .to_string()
                .contains("still running")
        );
        claimed_key.answer(json!({"rows_affected": 1}));
        assert!(matches!(
            claim_at(&store, &args(KEY), NOW).unwrap(),
            Admission::Replay(answer) if answer == json!({"rows_affected": 1})
        ));
        let other = json!({"run_once_key": KEY, "sql": "DELETE FROM t"})
            .as_object()
            .cloned()
            .unwrap();
        assert!(
            refusal(&store, &other, NOW)
                .to_string()
                .contains("different arguments")
        );
        hold(&store, NOW + TTL_SECONDS).release();
    }

    #[test]
    fn a_key_survives_a_restart_and_counts_for_a_second_server() {
        let folder = tempfile::tempdir().unwrap();
        let server = || Arc::new(RunOnce::with_journal_in(folder.path(), "target", quiet()));
        let first = server();
        let second = server();
        hold(&first, NOW).answer(json!({"rows": "secret answer"}));
        for later in [&second, &server()] {
            let shown_answers = refusal(later, &args(KEY), NOW + 5);
            assert_eq!(shown_answers.id().as_str(), "run_once.answered");
            assert!(
                shown_answers.to_string().contains("2026-12-23T04:26:40Z"),
                "{shown_answers}"
            );
        }
        let changed = json!({"run_once_key": KEY, "sql": "DELETE FROM t"})
            .as_object()
            .cloned()
            .unwrap();
        assert!(
            refusal(&second, &changed, NOW)
                .to_string()
                .contains("different arguments")
        );
        let text = std::fs::read_to_string(folder.path().join("run-once/target.jsonl")).unwrap();
        for hidden in ["hunter2", "UPDATE", "secret answer"] {
            assert!(!text.contains(hidden), "{text}");
        }
        assert!(!text.contains(&crate::hash::sha256_hex(
            canonical_arguments(&args(KEY)).as_bytes()
        )));
        hold(&server(), NOW + TTL_SECONDS).release();
        hold(&second, NOW + TTL_SECONDS).release();
    }

    #[test]
    fn a_call_cut_off_by_a_restart_is_never_run_again_by_itself() {
        let folder = tempfile::tempdir().unwrap();
        let server = || Arc::new(RunOnce::with_journal_in(folder.path(), "target", quiet()));
        let first = server();
        std::mem::forget(hold(&first, NOW));
        let waiting = refusal(&server(), &args(KEY), NOW + 1);
        assert_eq!(waiting.id().as_str(), "argument.invalid");
        assert!(
            waiting.to_string().contains("still running in another"),
            "{waiting}"
        );
        first.journal.as_ref().unwrap().lose_its_process();
        let shown_answers = refusal(&server(), &args(KEY), NOW + 1);
        assert_eq!(shown_answers.id().as_str(), "commit.outcome_unknown");
        assert!(shown_answers.remedy().contains("Read the affected rows"));
    }

    #[test]
    fn a_second_server_waits_for_the_first_and_hears_of_its_end() {
        let folder = tempfile::tempdir().unwrap();
        let server = || Arc::new(RunOnce::with_journal_in(folder.path(), "target", quiet()));
        let first = server();
        let second = server();
        let running = hold(&first, NOW);
        let here = refusal(&first, &args(KEY), NOW).to_string();
        assert!(!here.contains("another OwnPG server"), "{here}");
        let there = refusal(&second, &args(KEY), NOW).to_string();
        assert!(there.contains("another OwnPG server"), "{there}");
        running.answer(json!({}));
        let done = refusal(&second, &args(KEY), NOW);
        assert_eq!(done.id().as_str(), "run_once.answered");
    }

    #[test]
    fn a_call_that_failed_after_a_part_of_its_work_says_so_and_holds_its_key() {
        let folder = tempfile::tempdir().unwrap();
        let server = || Arc::new(RunOnce::with_journal_in(folder.path(), "target", quiet()));
        let first = server();
        hold(&first, NOW).stop_partway();
        for store in [&first, &server()] {
            let refused = refusal(store, &args(KEY), NOW + 1);
            assert_eq!(refused.id().as_str(), "commit.outcome_unknown");
            assert!(
                refused.to_string().contains("a part of its work"),
                "{refused}"
            );
            assert!(
                refused.remedy().contains("new `run_once_key`"),
                "{refused:?}"
            );
        }
    }

    #[test]
    fn a_lost_signing_key_says_that_no_earlier_key_counts() {
        let folder = tempfile::tempdir().unwrap();
        let notices = quiet();
        let server = || {
            Arc::new(RunOnce::with_journal_in(
                folder.path(),
                "target",
                Arc::clone(&notices),
            ))
        };
        hold(&server(), NOW).answer(json!({}));
        std::fs::remove_file(folder.path().join("run-once/target.key")).unwrap();
        hold(&server(), NOW + 1).release();
        let told = format!("{:?}", notices.problems_for("caller"));
        assert!(told.contains("no key from before counts"), "{told}");
        assert!(!told.contains("still counts"), "{told}");
    }

    #[test]
    fn a_tool_that_only_reads_asks_to_leave_the_key_out() {
        let store = Arc::new(RunOnce::default());
        let refused = store
            .claim("caller", "pg_run_query", true, &args(KEY), NOW)
            .unwrap_err();
        assert!(refused.to_string().contains("leave `run_once_key` out"));
    }

    #[test]
    fn a_damaged_file_is_moved_aside_and_its_good_lines_stay() {
        let folder = tempfile::tempdir().unwrap();
        let server = || Arc::new(RunOnce::with_journal_in(folder.path(), "target", quiet()));
        hold(&server(), NOW).answer(json!({}));
        let path = folder.path().join("run-once/target.jsonl");
        let mut text = std::fs::read(&path).unwrap();
        text.extend_from_slice(b"{\"caller\": 5}\n\xff\xfe garbage\n{\"cal");
        std::fs::write(&path, text).unwrap();
        let shown_answers = refusal(&server(), &args(KEY), NOW + 1);
        assert_eq!(shown_answers.id().as_str(), "run_once.answered");
        let names: Vec<String> = std::fs::read_dir(folder.path().join("run-once"))
            .unwrap()
            .map(|directory_entry| {
                directory_entry
                    .unwrap()
                    .file_name()
                    .to_string_lossy()
                    .into_owned()
            })
            .collect();
        assert!(
            names.iter().any(|name| name.contains("damaged")),
            "{names:?}"
        );
        let journaled = std::fs::read_to_string(&path).unwrap();
        assert_eq!(journaled.lines().count(), 1, "{journaled}");
        std::fs::write(folder.path().join("run-once/target.key"), b"short").unwrap();
        hold(&server(), NOW + 2).release();
    }

    #[test]
    fn a_folder_that_cannot_be_written_stops_no_call() {
        let folder = tempfile::tempdir().unwrap();
        let blocked = folder.path().join("file");
        std::fs::write(&blocked, "x").unwrap();
        let store = Arc::new(RunOnce::with_journal_in(&blocked, "target", quiet()));
        hold(&store, NOW).answer(json!({"a": 1}));
        assert!(matches!(
            claim_at(&store, &args(KEY), NOW).unwrap(),
            Admission::Replay(_)
        ));
    }

    #[test]
    fn a_failure_that_changed_nothing_frees_the_key_on_the_disk_too() {
        let folder = tempfile::tempdir().unwrap();
        let server = || Arc::new(RunOnce::with_journal_in(folder.path(), "target", quiet()));
        hold(&server(), NOW).release();
        hold(&server(), NOW).release();
        drop(hold(&server(), NOW));
        let refused = refusal(&server(), &args(KEY), NOW);
        assert_eq!(refused.id().as_str(), "commit.outcome_unknown");
    }

    #[test]
    fn a_long_file_is_written_anew_with_the_keys_that_still_count() {
        let folder = tempfile::tempdir().unwrap();
        let store = Arc::new(RunOnce::with_journal_in(folder.path(), "target", quiet()));
        for _ in 0..200 {
            hold(&store, NOW).release();
        }
        let text = std::fs::read_to_string(folder.path().join("run-once/target.jsonl")).unwrap();
        assert!(text.lines().count() < 300, "{}", text.lines().count());
    }

    #[test]
    fn a_full_store_says_so_with_the_wait_until_a_key_expires() {
        let store = Arc::new(RunOnce::default());
        for index in 0..MAX_ENTRIES {
            let slot = (
                "caller".to_owned(),
                "tool".to_owned(),
                format!("key-{index:05}"),
            );
            assert_eq!(store.claim_slot(&slot, "f", NOW), Claim::Fresh);
        }
        let refused = refusal(&store, &args(KEY), NOW + 400);
        assert_eq!(refused.id().as_str(), "run_once.full");
        assert!(refused.remedy().contains("86000 seconds"), "{refused:?}");
        assert!(refused.to_string().contains("did not run"), "{refused}");
    }

    #[test]
    fn a_key_that_is_no_text_is_refused_and_never_ignored() {
        let store = Arc::new(RunOnce::default());
        for key in [json!(12_345_678), json!(null), json!(["job-20260801-1"])] {
            let arguments = json!({"run_once_key": key}).as_object().cloned().unwrap();
            let refused = refusal(&store, &arguments, NOW);
            assert_eq!(refused.id().as_str(), "argument.invalid");
            assert!(refused.to_string().contains("text"), "{refused}");
        }
    }

    #[test]
    fn a_key_must_be_a_short_token() {
        assert!(validate_key("rehearsal-key-0001").is_ok());
        assert!(validate_key("short").is_err());
        assert!(validate_key("has a space").is_err());
    }
}
