use std::sync::Arc;

use tokio_postgres::SimpleQueryMessage;

use super::lanes::{HeldLane, SharedLane, empty_lane, lock};
use super::{
    BUSY_AFTER, CLEANUP_CALL, CURSORS, Connection, Engine, Lane, current_call, finish_if_idle,
    guarded, may_change_the_session, sweep_expired,
};
use crate::classify::SESSION_LOCK_FUNCTIONS;
use crate::connect::{Session, describe_sqlstate};
use crate::error::{Error, HandleTrouble, Result};
use crate::shape::ResultSet;

pub(crate) const HELD_LOCKS_SQL: &str = "SELECT l.classid::int8, l.objid::int8, l.objsubid::int4, l.mode = 'ShareLock' \
     FROM pg_catalog.pg_locks l WHERE l.locktype = 'advisory' AND l.granted AND l.pid = pg_catalog.pg_backend_pid() \
     ORDER BY 1, 2, 3, 4";

const LISTED_LOCKS: usize = 5;

tokio::task_local! {
    pub static CALLER_SESSION: Option<String>;
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct LockOwner {
    pub principal: String,
    pub session: Option<String>,
}

impl LockOwner {
    #[must_use]
    pub fn of_the_call(principal: &str) -> Self {
        Self {
            principal: principal.to_owned(),
            session: CALLER_SESSION.try_with(Clone::clone).ok().flatten(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionLock {
    key: LockKey,
    is_shared: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LockKey {
    One(i64),
    Two(i32, i32),
}

fn low_bits(number: i64) -> i32 {
    let bytes = number.to_be_bytes();
    let [_, _, _, _, a, b, c, d] = bytes;
    i32::from_be_bytes([a, b, c, d])
}

impl LockKey {
    fn from_catalog(class: i64, object: i64, kind: i64) -> Self {
        if kind == 2 {
            Self::Two(low_bits(class), low_bits(object))
        } else {
            Self::One((class << 32) | object)
        }
    }

    fn arguments(self) -> String {
        match self {
            Self::One(key) => key.to_string(),
            Self::Two(first, second) => format!("{first}, {second}"),
        }
    }

    fn numbers(self) -> Vec<i64> {
        match self {
            Self::One(key) => vec![key],
            Self::Two(first, second) => vec![i64::from(first), i64::from(second)],
        }
    }
}

impl SessionLock {
    #[cfg(test)]
    pub(crate) const fn of_key(key: i64) -> Self {
        Self {
            key: LockKey::One(key),
            is_shared: false,
        }
    }

    #[must_use]
    pub fn name(&self) -> String {
        let arguments = self.key.arguments();
        let shown = match self.key {
            LockKey::One(_) => arguments,
            LockKey::Two(..) => format!("({arguments})"),
        };
        if self.is_shared {
            format!("{shown} (shared)")
        } else {
            shown
        }
    }

    #[must_use]
    pub fn release_statement(&self) -> String {
        let function = if self.is_shared {
            "pg_advisory_unlock_shared"
        } else {
            "pg_advisory_unlock"
        };
        format!("SELECT {function}({})", self.key.arguments())
    }
}

#[must_use]
pub fn name_locks(locks: &[SessionLock]) -> String {
    let names: Vec<String> = locks
        .iter()
        .take(LISTED_LOCKS)
        .map(SessionLock::name)
        .collect();
    let more = locks.len().saturating_sub(LISTED_LOCKS);
    let listed = if more > 0 {
        format!("{} and {more} more", names.join(", "))
    } else {
        names.join(", ")
    };
    if locks.len() == 1 {
        format!("the advisory lock {listed}")
    } else {
        format!("the advisory locks {listed}")
    }
}

#[must_use]
pub fn release_statement(locks: &[SessionLock]) -> String {
    match locks {
        [only] => only.release_statement(),
        _ => "SELECT pg_advisory_unlock_all()".to_owned(),
    }
}

pub(crate) fn locks_from(messages: &[SimpleQueryMessage]) -> Vec<SessionLock> {
    messages
        .iter()
        .filter_map(|message| match message {
            SimpleQueryMessage::Row(row) if row.len() == 4 => {
                let number =
                    |index: usize| row.get(index).and_then(|text| text.parse::<i64>().ok());
                Some(SessionLock {
                    key: LockKey::from_catalog(number(0)?, number(1)?, number(2)?),
                    is_shared: row.get(3) == Some("t"),
                })
            }
            _ => None,
        })
        .collect()
}

#[derive(Debug)]
pub(super) struct LockLane {
    pub(super) owner: LockOwner,
    pub(super) shared_lane: SharedLane,
    pub(super) locks: Vec<SessionLock>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LockChange {
    Held,
    Released,
    Lost,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LockNews {
    pub call: Option<u64>,
    pub database: String,
    pub owner: LockOwner,
    pub change: LockChange,
    pub remaining: Vec<SessionLock>,
}

const LOCK_NEWS_CAP: usize = 256;

fn names_a_session_lock(sql: &str) -> bool {
    let lower = sql.to_ascii_lowercase();
    SESSION_LOCK_FUNCTIONS
        .iter()
        .any(|name| lower.contains(name))
}

fn numbers_in(sql: &str) -> Vec<i64> {
    let mut numbers = Vec::new();
    let mut digits = String::new();
    for character in sql.chars().chain([' ']) {
        if character.is_ascii_digit() || (character == '-' && digits.is_empty()) {
            digits.push(character);
            continue;
        }
        if let Ok(number) = digits.parse::<i64>() {
            numbers.push(number);
        }
        digits.clear();
        if character == '-' {
            digits.push(character);
        }
    }
    numbers
}

async fn note_locks_of_a_transaction(session: &Session, answer: &mut ResultSet) {
    let listed = guarded(&session.client, || async {
        session
            .client
            .simple_query(HELD_LOCKS_SQL)
            .await
            .map(|messages| locks_from(&messages))
            .map_err(|error| describe_sqlstate(&error))
    })
    .await;
    let locks = match listed {
        Ok(locks) => locks,
        Err(error) => {
            answer.notes.push(format!(
                "which advisory locks this transaction holds could not be read ({error}); pg_locks shows them"
            ));
            return;
        }
    };
    if !locks.is_empty() {
        answer.notes.push(format!(
            "this transaction holds {}; what pg_advisory_lock took stays with this caller after a commit and a rollback, and pg_run_write with `{}` gives it back",
            name_locks(&locks),
            release_statement(&locks)
        ));
    }
}

impl Engine {
    pub(super) async fn note_session_locks(
        &self,
        session: &Session,
        sql: &str,
        answer: &mut Result<ResultSet>,
    ) {
        if let Ok(answer) = answer
            && names_a_session_lock(sql)
        {
            note_locks_of_a_transaction(session, answer).await;
        }
    }

    fn lock_lanes_of(&self, owner: &LockOwner) -> Vec<(SharedLane, bool, Vec<SessionLock>)> {
        let handle_registry = self.handle_registry();
        handle_registry
            .lock_lanes
            .iter()
            .filter(|lane| lane.owner == *owner)
            .map(|lane| {
                (
                    Arc::clone(&lane.shared_lane),
                    handle_registry.holder_of(&lane.shared_lane).is_some(),
                    lane.locks.clone(),
                )
            })
            .collect()
    }

    pub(super) fn has_lock_lane(&self, shared_lane: &SharedLane) -> bool {
        self.handle_registry()
            .lock_lanes
            .iter()
            .any(|lane| Arc::ptr_eq(&lane.shared_lane, shared_lane))
    }

    #[must_use]
    pub fn session_locks_of(&self, owner: &LockOwner) -> Vec<SessionLock> {
        self.handle_registry()
            .lock_lanes
            .iter()
            .filter(|lane| lane.owner == *owner)
            .flat_map(|lane| lane.locks.iter().cloned())
            .collect()
    }

    pub(super) async fn lock_lane_for(
        &self,
        owner: &LockOwner,
        sql: Option<&str>,
    ) -> Result<Option<HeldLane<'_>>> {
        let lanes = self.lock_lanes_of(owner);
        if lanes.is_empty() {
            return Ok(None);
        }
        let names_a_lock = sql.is_some_and(names_a_session_lock);
        let numbers = sql.map(numbers_in).unwrap_or_default();
        let holds_a_named_key = |locks: &[SessionLock]| {
            locks.iter().any(|held| {
                held.key
                    .numbers()
                    .iter()
                    .all(|number| numbers.contains(number))
            })
        };
        let free: Vec<&(SharedLane, bool, Vec<SessionLock>)> = lanes
            .iter()
            .filter(|(_, is_in_handle, _)| !is_in_handle)
            .collect();
        let Some((shared_lane, ..)) = free
            .iter()
            .find(|(_, _, locks)| holds_a_named_key(locks))
            .or_else(|| free.first())
        else {
            if names_a_lock {
                return Err(self.lock_lane_in_a_handle(&lanes));
            }
            return Ok(None);
        };
        let must_wait = names_a_lock || sql.is_none_or(may_change_the_session);
        self.hold_lock_lane(shared_lane, must_wait).await
    }

    fn lock_lane_in_a_handle(&self, lanes: &[(SharedLane, bool, Vec<SessionLock>)]) -> Error {
        let handle_registry = self.handle_registry();
        let handle = lanes
            .iter()
            .find_map(|(shared_lane, ..)| handle_registry.holder_of(shared_lane))
            .map(|handle| handle.id.clone())
            .unwrap_or_default();
        Error::HandleState {
            handle,
            state: "open; it works on the connection that holds the locks of this caller, so pass it as `transaction`, or commit or roll it back first"
                .to_owned(),
            trouble: HandleTrouble::StillOpen,
        }
    }

    async fn hold_lock_lane(
        &self,
        shared_lane: &SharedLane,
        must_wait: bool,
    ) -> Result<Option<HeldLane<'_>>> {
        let mut held = loop {
            self.refuse_if_cancelled()?;
            if let Some(held) = self.try_hold(shared_lane) {
                break held;
            }
            if !must_wait {
                return Ok(None);
            }
            tokio::time::sleep(BUSY_AFTER).await;
        };
        if held.is_lost() {
            self.lose_locks(&mut held);
            return Ok(None);
        }
        let is_taken = self.handle_registry().holder_of(shared_lane).is_some();
        if is_taken || !self.has_lock_lane(shared_lane) {
            return Ok(None);
        }
        let lane = held.lane()?;
        sweep_expired(lane).await?;
        finish_if_idle(lane).await?;
        if lane.is_in_read_transaction {
            return Err(Error::HandleState {
                handle: CURSORS.to_owned(),
                state: "open on the connection that holds the locks of this caller".to_owned(),
                trouble: HandleTrouble::CursorsOpen,
            });
        }
        Ok(Some(held))
    }

    pub(super) fn a_free_lock_lane(
        &self,
        is_for_a_read: bool,
        is_any_busy: &mut bool,
    ) -> Option<HeldLane<'_>> {
        if self.shared.pool.is_some() {
            return None;
        }
        let shared_lanes: Vec<SharedLane> = {
            let handle_registry = self.handle_registry();
            handle_registry
                .lock_lanes
                .iter()
                .filter(|lane| handle_registry.holder_of(&lane.shared_lane).is_none())
                .map(|lane| Arc::clone(&lane.shared_lane))
                .collect()
        };
        for shared_lane in &shared_lanes {
            match self.try_hold(shared_lane) {
                Some(held) if held.is_lost() => {}
                Some(held)
                    if !is_for_a_read
                        && held.view().is_ok_and(|lane| lane.is_in_read_transaction) =>
                {
                    *is_any_busy = true;
                }
                Some(held) => return Some(held),
                None => *is_any_busy = true,
            }
        }
        None
    }

    fn note_locks(&self, owner: &LockOwner, change: LockChange) {
        let remaining = self.session_locks_of(owner);
        let mut news = lock(&self.shared.lock_news);
        if news.len() >= LOCK_NEWS_CAP {
            news.pop_front();
        }
        news.push_back(LockNews {
            call: current_call().filter(|call| *call != CLEANUP_CALL),
            database: self.settings.database.value.clone(),
            owner: owner.clone(),
            change,
            remaining,
        });
    }

    #[must_use]
    pub fn take_lock_news(&self) -> Vec<LockNews> {
        lock(&self.shared.lock_news).drain(..).collect()
    }

    pub(super) async fn settle_locks(
        &self,
        held: &mut HeldLane<'_>,
        owner: &LockOwner,
        sql: Option<&str>,
    ) {
        if held.is_lost() {
            self.lose_locks(held);
            return;
        }
        let Ok(lane) = held.lane() else {
            return;
        };
        if !lane.is_idle() {
            return;
        }
        let session = lane.connection.session();
        let timeout = self.timeout_plan(None).transaction_timeout;
        let mut listed = session.clean_up_and_list_locks(timeout).await;
        if listed.is_err() && !session.client.is_closed() {
            listed = session.clean_up_and_list_locks(timeout).await;
        }
        match listed {
            Ok(None) => {}
            Ok(Some(locks)) => self.follow_locks(held, owner, locks, sql),
            Err(error) => {
                tracing::debug!(%error, "the connection is cleaned before its next use");
            }
        }
    }

    fn follow_locks(
        &self,
        held: &mut HeldLane<'_>,
        owner: &LockOwner,
        locks: Vec<SessionLock>,
        sql: Option<&str>,
    ) {
        let shared_lane = held.shared_lane();
        let known = {
            let mut handle_registry = self.handle_registry();
            let index = handle_registry
                .lock_lanes
                .iter()
                .position(|lane| Arc::ptr_eq(&lane.shared_lane, &shared_lane));
            match index {
                Some(index) if locks.is_empty() => {
                    Some(handle_registry.lock_lanes.remove(index).locks)
                }
                Some(index) => handle_registry
                    .lock_lanes
                    .get_mut(index)
                    .map(|lane| std::mem::replace(&mut lane.locks, locks.clone())),
                None => None,
            }
        };
        match known {
            None if locks.is_empty() => {}
            None => self.set_lane_apart(held, owner, locks),
            Some(_) if locks.is_empty() => {
                self.give_lane_back(held);
                self.note_locks(owner, LockChange::Released);
            }
            Some(before) if before != locks || sql.is_some_and(names_a_session_lock) => {
                self.note_locks(owner, LockChange::Held);
            }
            Some(_) => {}
        }
    }

    fn set_lane_apart(&self, held: &mut HeldLane<'_>, owner: &LockOwner, locks: Vec<SessionLock>) {
        let shared_lane = held.shared_lane();
        held.leave_the_pool();
        let Ok(lane) = held.lane() else {
            return;
        };
        lane.keeps_locks = true;
        {
            let mut lanes = lock(&self.shared.lanes);
            let index = lanes
                .iter()
                .position(|listed| Arc::ptr_eq(listed, &shared_lane));
            if let Some(index) = index {
                lanes.remove(index);
                if index == 0 {
                    lanes.insert(0, empty_lane());
                }
            }
        }
        self.handle_registry().lock_lanes.push(LockLane {
            owner: owner.clone(),
            shared_lane,
            locks,
        });
        self.note_locks(owner, LockChange::Held);
    }

    fn give_lane_back(&self, held: &mut HeldLane<'_>) {
        if self.shared.pool.is_some() || !self.list_lane(&held.shared_lane()) {
            held.close();
            return;
        }
        if let Ok(lane) = held.lane() {
            lane.keeps_locks = false;
            lane.connection.session().expect_a_block();
        }
    }

    pub(super) fn lose_locks(&self, held: &mut HeldLane<'_>) {
        if self.drop_lock_lane(held, LockChange::Lost) {
            held.close();
        }
    }

    fn drop_lock_lane(&self, held: &HeldLane<'_>, change: LockChange) -> bool {
        let shared_lane = held.shared_lane();
        let dropped = {
            let mut handle_registry = self.handle_registry();
            handle_registry
                .lock_lanes
                .iter()
                .position(|lane| Arc::ptr_eq(&lane.shared_lane, &shared_lane))
                .map(|index| handle_registry.lock_lanes.remove(index))
        };
        let Some(lane) = dropped else {
            return false;
        };
        self.note_locks(&lane.owner, change);
        true
    }

    pub async fn release_locks_of_ended_sessions(
        &self,
        has_ended: &(dyn Fn(&LockOwner) -> bool + Sync),
    ) {
        let ended: Vec<SharedLane> = {
            let handle_registry = self.handle_registry();
            handle_registry
                .lock_lanes
                .iter()
                .filter(|lane| {
                    has_ended(&lane.owner) && handle_registry.holder_of(&lane.shared_lane).is_none()
                })
                .map(|lane| Arc::clone(&lane.shared_lane))
                .collect()
        };
        for shared_lane in ended {
            if let Some(mut held) = self.try_hold(&shared_lane)
                && self.drop_lock_lane(&held, LockChange::Released)
            {
                held.close();
            }
        }
    }
}

impl Lane {
    pub(super) fn into_owned(self) -> Self {
        let connection = match self.connection {
            Connection::Pooled(pooled) => {
                Connection::Owned(deadpool::managed::Object::take(pooled))
            }
            owned @ Connection::Owned(_) => owned,
        };
        Self { connection, ..self }
    }
}

impl Session {
    pub(super) async fn clean_up_and_list_locks(
        &self,
        transaction_timeout: Option<std::time::Duration>,
    ) -> Result<Option<Vec<SessionLock>>> {
        let Some(statements) = self.clean_up_statements(transaction_timeout) else {
            return Ok(None);
        };
        let answered = self
            .client
            .simple_query(&format!("{statements}; {HELD_LOCKS_SQL}"))
            .await;
        let locks = answered
            .map(|messages| locks_from(&messages))
            .map_err(|error| {
                self.expect_a_block();
                describe_sqlstate(&error)
            })?;
        if !locks.is_empty()
            && let Err(error) = self
                .client
                .batch_execute("SET idle_session_timeout = 0")
                .await
        {
            tracing::debug!(%error, "the idle limit of the server counts for the connection of a lock");
        }
        Ok(Some(locks))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_lock_is_named_and_released_by_the_key_that_took_it() {
        let lock = |class: i64, object: i64, kind: i64, is_shared: bool| SessionLock {
            key: LockKey::from_catalog(class, object, kind),
            is_shared,
        };
        let minus_one = lock(4_294_967_295, 4_294_967_295, 1, false);
        for (held, name, statement) in [
            (lock(0, 42, 1, false), "42", "SELECT pg_advisory_unlock(42)"),
            (minus_one, "-1", "SELECT pg_advisory_unlock(-1)"),
            (
                lock(1, 4_294_967_295, 2, true),
                "(1, -1) (shared)",
                "SELECT pg_advisory_unlock_shared(1, -1)",
            ),
        ] {
            assert_eq!(held.name(), name);
            assert_eq!(held.release_statement(), statement);
        }
        let several: Vec<SessionLock> = (1..=7).map(|key| lock(0, key, 1, false)).collect();
        assert_eq!(
            name_locks(&several),
            "the advisory locks 1, 2, 3, 4, 5 and 2 more"
        );
        assert_eq!(
            release_statement(&several),
            "SELECT pg_advisory_unlock_all()"
        );
    }

    #[test]
    fn the_numbers_of_a_statement_find_the_lane_of_a_key() {
        assert_eq!(numbers_in("SELECT pg_advisory_unlock(-7, 12)"), [-7, 12]);
        assert_eq!(numbers_in("SELECT f(1)-2, 'x3'"), [1, -2, 3]);
        assert!(names_a_session_lock("select PG_Advisory_Unlock_All()"));
        assert!(!names_a_session_lock("select pg_advisory_xact_lock(1)"));
    }

    #[tokio::test]
    async fn the_owner_of_a_lock_is_the_caller_with_its_session() {
        assert_eq!(LockOwner::of_the_call("ana").session, None);
        let owner = CALLER_SESSION
            .scope(Some("s1".to_owned()), async {
                LockOwner::of_the_call("ana")
            })
            .await;
        assert_ne!(owner, LockOwner::of_the_call("ana"));
    }
}
