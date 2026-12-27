use std::collections::HashMap;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use crate::audit::Transport;
use crate::databases::Databases;
use crate::engine::{LockChange, LockNews, LockOwner, name_locks};
use crate::notices::{LOCK_LEFT, NoticeBoard, NoticeCall, Report, RunningWork};
use crate::tools::{Remark, held_locks, off_the_runtime};

const RELEASED_BY_THE_SERVER: &str = "its connection closed, and PostgreSQL released it";
pub(super) const SESSION_WENT_IDLE: &str = "its MCP session sent no request for 5 minutes and was closed, and PostgreSQL released the lock with it";
const GONE_AFTER: Duration = Duration::from_secs(900);
const STOPPED: &str = "the server stopped, and PostgreSQL released it";

type Holding = (String, LockOwner);

struct HeldLocks {
    running: RunningWork,
    what: String,
    release: NoticeCall,
    since: String,
    taken_at: Instant,
    gone_topic: Option<String>,
}

#[derive(Default)]
struct Noted {
    held: HashMap<Holding, HeldLocks>,
    remarks: HashMap<u64, Vec<Remark>>,
    last_calls: HashMap<String, Instant>,
}

fn gone_caller_report(owner: &LockOwner, database: &str, held: &HeldLocks) -> Report {
    LOCK_LEFT
        .report(&format!(
            "{} of the database {database}, held by the caller {} since {}, is left: this caller sent no call for {} minutes",
            held.what,
            owner.principal,
            held.since,
            GONE_AFTER.as_secs().div_euclid(60)
        ))
        .with_remedy(&format!(
            "the caller sends {} with {}; without this caller, the operator removes its token or restarts the server",
            held.release.tool,
            serde_json::Value::Object(held.release.arguments.clone())
        ))
        .offering(held.release.clone())
        .of_caller(&owner.principal, database)
}

pub(super) struct LockNotes {
    turn: tokio::sync::Mutex<()>,
    noted: Mutex<Noted>,
    notices: Arc<NoticeBoard>,
    served_database: String,
    transport: Transport,
}

impl LockNotes {
    pub(super) fn new(
        notices: Arc<NoticeBoard>,
        served_database: String,
        transport: Transport,
    ) -> Self {
        Self {
            turn: tokio::sync::Mutex::default(),
            noted: Mutex::default(),
            notices,
            served_database,
            transport,
        }
    }

    pub(super) fn heard_from(&self, caller: &str) {
        if self.transport != Transport::Http {
            return;
        }
        let returned: Vec<String> = {
            let mut noted = self.noted();
            noted.last_calls.insert(caller.to_owned(), Instant::now());
            noted
                .held
                .iter_mut()
                .filter(|((_, owner), _)| owner.principal == caller)
                .filter_map(|(_, held)| held.gone_topic.take())
                .collect()
        };
        for topic in returned {
            self.notices
                .end(&topic, "the caller that holds a lock is back");
        }
    }

    pub(super) fn look_for_gone_callers(&self) {
        self.look_for_callers_gone_since(GONE_AFTER);
    }

    fn look_for_callers_gone_since(&self, quiet_time: Duration) {
        if self.transport != Transport::Http {
            return;
        }
        let reports: Vec<Report> = {
            let mut noted = self.noted();
            let Noted {
                held, last_calls, ..
            } = &mut *noted;
            last_calls.retain(|caller, _| held.keys().any(|(_, owner)| owner.principal == *caller));
            held.iter_mut()
                .filter(|((_, owner), held)| {
                    last_calls
                        .get(&owner.principal)
                        .map_or(held.taken_at, |last_call| held.taken_at.max(*last_call))
                        .elapsed()
                        >= quiet_time
                })
                .map(|((database, owner), held)| {
                    let report = gone_caller_report(owner, database, held);
                    held.gone_topic = Some(report.topic().to_owned());
                    report
                })
                .collect()
        };
        for report in reports {
            self.notices.failing(report);
        }
    }

    fn noted(&self) -> MutexGuard<'_, Noted> {
        self.noted.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub(super) async fn catch_up(self: &Arc<Self>, databases: &Databases) {
        let _turn = self.turn.lock().await;
        self.note(databases.take_lock_news(), None).await;
    }

    pub(super) async fn release_for_ended_callers(
        self: &Arc<Self>,
        databases: &Databases,
        has_ended: &(dyn Fn(&LockOwner) -> bool + Sync),
        lost_because: Option<&'static str>,
    ) {
        let _turn = self.turn.lock().await;
        self.note(databases.take_lock_news(), None).await;
        databases.release_locks_of_ended_sessions(has_ended).await;
        let (ended, others): (Vec<LockNews>, Vec<LockNews>) = databases
            .take_lock_news()
            .into_iter()
            .partition(|news| has_ended(&news.owner));
        self.note(others, None).await;
        self.note(ended, lost_because).await;
    }

    async fn note(self: &Arc<Self>, news: Vec<LockNews>, lost_because: Option<&'static str>) {
        if news.is_empty() {
            return;
        }
        let noted = Arc::clone(self);
        if let Err(error) = off_the_runtime(move || noted.follow_with(news, lost_because)).await {
            tracing::debug!(%error, "the held locks could not be noted");
        }
    }

    fn follow_with(&self, all_news: Vec<LockNews>, lost_because: Option<&'static str>) {
        for news in all_news {
            let lost_because = lost_because
                .or_else(|| (news.change == LockChange::Lost).then_some(RELEASED_BY_THE_SERVER));
            let key = (news.database.clone(), news.owner.clone());
            let before = self.noted().held.remove(&key);
            if let Some(before) = before {
                if let Some(topic) = &before.gone_topic {
                    self.notices
                        .end(topic, "a lock whose caller was gone is released");
                }
                match lost_because {
                    Some(cause) => before.running.cut_off(cause),
                    None => before.running.done(),
                }
            }
            if news.remaining.is_empty() {
                continue;
            }
            let what = name_locks(&news.remaining);
            let running = self.notices.holding(
                &news.owner.principal,
                &format!("{what} of the database {}", news.database),
            );
            let (remark, release) =
                held_locks::remark(&news.database, &self.served_database, &news.remaining);
            let mut noted = self.noted();
            noted.held.insert(
                key,
                HeldLocks {
                    running,
                    what,
                    release,
                    since: crate::audit::now_rfc3339(),
                    taken_at: Instant::now(),
                    gone_topic: None,
                },
            );
            if let Some(call) = news.call {
                noted.remarks.entry(call).or_default().push(remark);
            }
        }
    }

    pub(super) fn take_remarks(&self, call: u64) -> Vec<Remark> {
        self.noted().remarks.remove(&call).unwrap_or_default()
    }

    pub(super) fn close(&self) {
        let held = std::mem::take(&mut self.noted().held);
        for held in held.into_values() {
            held.running.cut_off(STOPPED);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::SessionLock;

    fn notes(transport: Transport) -> (LockNotes, Arc<NoticeBoard>) {
        let notices = Arc::new(NoticeBoard::in_memory());
        let notes = LockNotes::new(Arc::clone(&notices), "app".to_owned(), transport);
        notes.follow_with(
            vec![news(LockChange::Held, vec![SessionLock::of_key(42)])],
            None,
        );
        (notes, notices)
    }

    fn news(change: LockChange, remaining: Vec<SessionLock>) -> LockNews {
        LockNews {
            call: None,
            database: "app".to_owned(),
            owner: LockOwner {
                principal: "ana".to_owned(),
                session: None,
            },
            change,
            remaining,
        }
    }

    #[test]
    fn a_lock_of_a_caller_who_went_silent_is_a_problem_until_he_is_back_or_it_is_free() {
        let (notes, notices) = notes(Transport::Http);
        notes.look_for_gone_callers();
        assert!(notices.problems_for("ana").is_empty(), "too early");
        notes.look_for_callers_gone_since(Duration::ZERO);
        let left = notices.problems_for("ana").remove(0);
        assert_eq!(
            (left.code.as_str(), left.is_open),
            ("lock.caller_gone", true)
        );
        assert!(
            left.message
                .contains("the advisory lock 42 of the database app"),
            "{left:?}"
        );
        assert!(left.remedy.contains("pg_advisory_unlock(42)"), "{left:?}");
        assert!(
            notices.problems_for("ben").is_empty(),
            "no data of another caller"
        );
        assert_eq!(notices.open_codes(), ["lock.caller_gone (reduced)"]);
        notes.heard_from("ana");
        assert!(notices.open_codes().is_empty());
        notes.look_for_callers_gone_since(Duration::ZERO);
        assert_eq!(notices.open_codes().len(), 1);
        notes.follow_with(vec![news(LockChange::Released, Vec::new())], None);
        assert!(notices.open_codes().is_empty());
    }

    #[test]
    fn a_lock_that_goes_with_an_idle_session_is_told_as_lost_and_a_released_one_is_not() {
        let codes = |cause: Option<&'static str>| -> Vec<(String, String)> {
            let (notes, notices) = notes(Transport::Http);
            notes.follow_with(vec![news(LockChange::Released, Vec::new())], cause);
            notices
                .take_news_for("ana", &[])
                .into_iter()
                .map(|problem| (problem.code, problem.message))
                .collect()
        };
        let lost = codes(Some(SESSION_WENT_IDLE));
        assert_eq!(lost.len(), 1, "{lost:?}");
        assert_eq!(lost[0].0, "lock.lost");
        assert!(lost[0].1.contains("5 minutes"), "{lost:?}");
        assert!(lost[0].1.contains("the advisory lock 42"), "{lost:?}");
        assert!(codes(None).is_empty(), "the caller released it himself");
    }

    #[test]
    fn the_idle_time_in_the_text_is_the_one_of_the_sessions() {
        use rmcp::transport::streamable_http_server::session::local::SessionConfig;
        assert_eq!(SessionConfig::DEFAULT_KEEP_ALIVE, Duration::from_secs(300));
    }

    #[test]
    fn a_lock_over_stdio_never_counts_as_left() {
        let (notes, notices) = notes(Transport::Stdio);
        notes.look_for_callers_gone_since(Duration::ZERO);
        assert!(notices.open_codes().is_empty());
    }
}
