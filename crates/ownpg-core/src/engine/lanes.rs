use std::collections::{BTreeMap, HashMap};
use std::sync::{Arc, PoisonError};
use std::time::{Duration, Instant};

use tokio::sync::{Mutex, OwnedMutexGuard};

use super::session_locks::{LockLane, LockOwner};
use super::{
    CURSOR_CAP, CURSORS, ClosedHandle, Connection, Cursor, EndReason, Engine, HANDLE_UNKNOWN,
    HandleState, HandleStatus, Lane, WriteHandle, finish_if_idle, is_cleaning_up, pool_error,
    sweep_expired,
};
use crate::connect::Session;
use crate::error::{Error, HandleTrouble, Result};

const LANE_CAP: usize = 8;
pub(super) const BUSY_AFTER: Duration = Duration::from_millis(50);
const CHANGE_WAIT: Duration = Duration::from_secs(10);
const REOPEN_AFTER: Duration = Duration::from_secs(5);
const LANE_MISSING: &str = "the connection of this call is missing";

pub(super) type SharedLane = Arc<Mutex<Option<Lane>>>;

pub(super) fn empty_lane() -> SharedLane {
    Arc::new(Mutex::new(None))
}

pub(super) fn first_lane(session: Session) -> SharedLane {
    Arc::new(Mutex::new(Some(Lane::new(session, 0))))
}

#[derive(Debug)]
pub(super) struct OpenHandle {
    pub(super) handle: WriteHandle,
    pub(super) shared_lane: SharedLane,
    pub(super) lane_serial: Option<u64>,
}

#[derive(Debug)]
pub(super) struct KnownCursor {
    pub(super) principal: String,
    pub(super) schema: String,
    pub(super) sql: String,
    pub(super) expires_at: Instant,
    shared_lane: SharedLane,
}

impl KnownCursor {
    fn from_cursor(cursor: &Cursor, shared_lane: &SharedLane) -> Self {
        Self {
            principal: cursor.principal.clone(),
            schema: cursor.schema.clone(),
            sql: cursor.sql.clone(),
            expires_at: cursor.expires_at,
            shared_lane: Arc::clone(shared_lane),
        }
    }
}

#[derive(Debug, Default)]
pub(super) struct HandleRegistry {
    pub(super) open: HashMap<String, OpenHandle>,
    pub(super) closed: BTreeMap<String, ClosedHandle>,
    pub(super) cursors: BTreeMap<String, KnownCursor>,
    pub(super) lock_lanes: Vec<LockLane>,
}

impl HandleRegistry {
    pub(super) fn holder_of(&self, shared_lane: &SharedLane) -> Option<&WriteHandle> {
        self.open
            .values()
            .find(|open| Arc::ptr_eq(&open.shared_lane, shared_lane))
            .map(|open| &open.handle)
    }

    pub(super) fn is_held(&self, lane_serial: u64) -> bool {
        self.open
            .values()
            .any(|open| open.lane_serial == Some(lane_serial))
    }

    pub(super) fn open_for(&mut self, id: &str, principal: &str) -> Result<&mut OpenHandle> {
        match self.open.get_mut(id) {
            Some(open) if open.handle.principal == principal => Ok(open),
            Some(_) => Err(owned_by_another(id)),
            None => Err(self.closed.get(id).map_or_else(
                || unknown_handle(id),
                |closed_handle| Error::HandleState {
                    handle: id.to_owned(),
                    state: closed_handle.in_words(),
                    trouble: closed_handle.trouble(),
                },
            )),
        }
    }

    pub(super) fn status_of(&self, id: &str, principal: &str) -> Result<HandleStatus> {
        if let Some(open) = self.open.get(id) {
            if open.handle.principal != principal {
                return Err(owned_by_another(id));
            }
            return Ok(open.handle.describe());
        }
        match self.closed.get(id) {
            Some(entry) => Ok(HandleStatus {
                id: id.to_owned(),
                state: entry.state,
                principal: String::new(),
                savepoints: Vec::new(),
                statement_count: 0,
                expires_in_seconds: 0,
                advice: Some(format!(
                    "The transaction is {}. {}",
                    entry.in_words(),
                    entry.trouble().remedy()
                )),
            }),
            None => Err(unknown_handle(id)),
        }
    }

    fn handle_of_caller(&self, principal: Option<&str>) -> Option<&str> {
        self.open
            .values()
            .map(|open| &open.handle)
            .filter(|handle| !handle.is_opened_by_tool)
            .find(|handle| principal.is_none_or(|principal| principal == handle.principal))
            .map(|handle| handle.id.as_str())
    }

    fn has_a_running_change(&self) -> bool {
        self.open.values().any(|open| open.handle.is_opened_by_tool)
    }
}

pub(super) struct HeldLane<'a> {
    engine: &'a Engine,
    shared_lane: SharedLane,
    guard: OwnedMutexGuard<Option<Lane>>,
}

impl HeldLane<'_> {
    pub(super) fn lane(&mut self) -> Result<&mut Lane> {
        self.guard.as_mut().ok_or_else(|| Error::ProtocolFailed {
            detail: LANE_MISSING.to_owned(),
        })
    }

    pub(super) fn view(&self) -> Result<&Lane> {
        self.guard.as_ref().ok_or_else(|| Error::ProtocolFailed {
            detail: LANE_MISSING.to_owned(),
        })
    }

    pub(super) fn session(&self) -> Result<&Session> {
        self.view().map(|lane| lane.connection.session())
    }

    pub(super) fn is_lost(&self) -> bool {
        self.guard
            .as_ref()
            .is_none_or(|lane| lane.connection.client().is_closed())
    }

    pub(super) fn serial(&self) -> Option<u64> {
        self.guard.as_ref().map(|lane| lane.serial)
    }

    pub(super) fn shared_lane(&self) -> SharedLane {
        Arc::clone(&self.shared_lane)
    }

    pub(super) fn close(&mut self) {
        *self.guard = None;
    }

    pub(super) fn leave_the_pool(&mut self) {
        if let Some(lane) = self.guard.take() {
            *self.guard = Some(lane.into_owned());
        }
    }

    fn put_back(&mut self) {
        let cursors = self
            .guard
            .as_ref()
            .filter(|lane| !lane.connection.client().is_closed())
            .map(|lane| &lane.cursors);
        let has_cursors = cursors.is_some_and(|cursors| !cursors.is_empty());
        let is_pooled = self
            .guard
            .as_ref()
            .is_some_and(|lane| matches!(lane.connection, Connection::Pooled(_)));
        let is_held = {
            let mut handle_registry = self.engine.handle_registry();
            handle_registry
                .cursors
                .retain(|_, known| !Arc::ptr_eq(&known.shared_lane, &self.shared_lane));
            for (id, cursor) in cursors.into_iter().flatten() {
                handle_registry.cursors.insert(
                    id.clone(),
                    KnownCursor::from_cursor(cursor, &self.shared_lane),
                );
            }
            handle_registry.holder_of(&self.shared_lane).is_some()
        };
        if !is_pooled {
            return;
        }
        let mut pinned = lock(&self.engine.shared.pinned);
        pinned.retain(|shared_lane| !Arc::ptr_eq(shared_lane, &self.shared_lane));
        if has_cursors {
            pinned.push(Arc::clone(&self.shared_lane));
        } else if !is_held {
            *self.guard = None;
        }
    }
}

impl Drop for HeldLane<'_> {
    fn drop(&mut self) {
        self.put_back();
    }
}

pub(super) fn lock<T>(held: &std::sync::Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    held.lock().unwrap_or_else(PoisonError::into_inner)
}

pub(super) fn owned_by_another(id: &str) -> Error {
    Error::HandleState {
        handle: id.to_owned(),
        state: "owned by another principal".to_owned(),
        trouble: HandleTrouble::OfAnother,
    }
}

fn unknown_handle(id: &str) -> Error {
    Error::HandleState {
        handle: id.to_owned(),
        state: "unknown to this server".to_owned(),
        trouble: HandleTrouble::UnknownHandle,
    }
}

pub(super) fn lost_handle(id: &str, is_opened_by_tool: bool, cause: Option<&Error>) -> Error {
    Error::HandleState {
        handle: id.to_owned(),
        state: cause.map_or_else(
            || "lost: its connection to PostgreSQL ended".to_owned(),
            |cause| {
                format!("lost: its connection to PostgreSQL ended during this statement ({cause})")
            },
        ),
        trouble: if is_opened_by_tool {
            HandleTrouble::ChangeLost
        } else {
            HandleTrouble::Ended
        },
    }
}

pub(super) fn unknown_cursor(id: &str) -> Error {
    Error::HandleState {
        handle: id.to_owned(),
        state: HANDLE_UNKNOWN.to_owned(),
        trouble: HandleTrouble::CursorGone,
    }
}

fn still_open(id: &str, before: &str) -> Error {
    Error::HandleState {
        handle: id.to_owned(),
        state: format!("open; {before}"),
        trouble: HandleTrouble::StillOpen,
    }
}

fn change_running() -> Error {
    Error::HandleState {
        handle: "server".to_owned(),
        state: "busy: a change of this server is running and holds the connection this call needs"
            .to_owned(),
        trouble: HandleTrouble::ChangeRunning,
    }
}

const fn handle_cap(connection_count: usize) -> usize {
    if connection_count > 1 {
        connection_count - 1
    } else {
        1
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Purpose {
    Read,
    Write,
}

#[derive(Default)]
struct LaneSearch {
    is_any_busy: bool,
    has_a_running_change: bool,
    has_cursors: bool,
    failure: Option<Error>,
}

impl Engine {
    pub(super) fn handle_registry(&self) -> std::sync::MutexGuard<'_, HandleRegistry> {
        lock(&self.shared.handle_registry)
    }

    fn own_lanes(&self) -> Vec<SharedLane> {
        lock(&self.shared.lanes).clone()
    }

    fn is_listed(&self, shared_lane: &SharedLane) -> bool {
        lock(&self.shared.lanes)
            .iter()
            .any(|listed| Arc::ptr_eq(listed, shared_lane))
    }

    pub(super) fn all_lanes(&self) -> Vec<SharedLane> {
        let mut shared_lanes = self.own_lanes();
        shared_lanes.extend(lock(&self.shared.pinned).iter().cloned());
        let handle_registry = self.handle_registry();
        let known = handle_registry
            .open
            .values()
            .map(|open| &open.shared_lane)
            .chain(
                handle_registry
                    .cursors
                    .values()
                    .map(|cursor| &cursor.shared_lane),
            )
            .chain(
                handle_registry
                    .lock_lanes
                    .iter()
                    .map(|lane| &lane.shared_lane),
            );
        for shared_lane in known {
            if !shared_lanes
                .iter()
                .any(|listed| Arc::ptr_eq(listed, shared_lane))
            {
                shared_lanes.push(Arc::clone(shared_lane));
            }
        }
        shared_lanes
    }

    pub(super) const fn hold(
        &self,
        shared_lane: SharedLane,
        guard: OwnedMutexGuard<Option<Lane>>,
    ) -> HeldLane<'_> {
        HeldLane {
            engine: self,
            shared_lane,
            guard,
        }
    }

    pub(super) async fn wait_for(&self, shared_lane: SharedLane) -> HeldLane<'_> {
        let guard = Arc::clone(&shared_lane).lock_owned().await;
        self.hold(shared_lane, guard)
    }

    pub(super) async fn wait_in_call(&self, shared_lane: SharedLane) -> Result<HeldLane<'_>> {
        let mut locking = std::pin::pin!(Arc::clone(&shared_lane).lock_owned());
        loop {
            if let Ok(guard) = tokio::time::timeout(BUSY_AFTER, &mut locking).await {
                return Ok(self.hold(shared_lane, guard));
            }
            self.refuse_if_cancelled()?;
        }
    }

    pub(super) fn try_hold(&self, shared_lane: &SharedLane) -> Option<HeldLane<'_>> {
        let guard = Arc::clone(shared_lane).try_lock_owned().ok()?;
        Some(self.hold(Arc::clone(shared_lane), guard))
    }

    pub(super) async fn checkout(&self) -> Result<HeldLane<'_>> {
        let Some(pool) = &self.shared.pool else {
            return Err(Error::ProtocolFailed {
                detail: "no connection pool is open".to_owned(),
            });
        };
        let pinned = lock(&self.shared.pinned).clone();
        for shared_lane in &pinned {
            drop(self.try_hold(shared_lane));
        }
        let pooled = pool
            .get()
            .await
            .map_err(|error| pool_error(error, self.settings.connection.connect_timeout.value));
        let pooled = self.note_absence(pooled)?;
        let shared_lane = empty_lane();
        let mut held = self.wait_for(shared_lane).await;
        *held.guard = Some(Lane::from_connection(Connection::Pooled(pooled), 0));
        Ok(held)
    }

    fn pinned_lane(&self) -> Option<HeldLane<'_>> {
        let pinned = lock(&self.shared.pinned).clone();
        pinned
            .iter()
            .filter_map(|shared_lane| self.try_hold(shared_lane))
            .find(|held| {
                held.guard.as_ref().is_some_and(|lane| {
                    lane.cursors.len() < CURSOR_CAP && !lane.connection.client().is_closed()
                })
            })
    }

    async fn pooled_read_lane(&self) -> Result<HeldLane<'_>> {
        let is_full = self
            .pool_status()
            .is_some_and(|status| status.idle == 0 && status.used >= status.max);
        if is_full && let Some(held) = self.pinned_lane() {
            return Ok(held);
        }
        match self.checkout().await {
            Err(error @ Error::PoolExhausted { .. }) => self.pinned_lane().ok_or(error),
            checked_out => checked_out,
        }
    }

    pub(super) async fn read_lane(&self) -> Result<HeldLane<'_>> {
        if self.shared.pool.is_some() {
            return self.pooled_read_lane().await;
        }
        self.own_lane(Purpose::Read).await
    }

    pub(super) fn list_lane(&self, shared_lane: &SharedLane) -> bool {
        let mut lanes = lock(&self.shared.lanes);
        if lanes.len() >= LANE_CAP {
            return false;
        }
        lanes.push(Arc::clone(shared_lane));
        true
    }

    pub(super) async fn write_lane(&self, owner: &LockOwner, sql: &str) -> Result<HeldLane<'_>> {
        if self.shared.pool.is_some() {
            if let Some(held) = self.lock_lane_for(owner, Some(sql)).await? {
                return Ok(held);
            }
            return self.checkout().await;
        }
        self.settle_handles().await;
        if !is_cleaning_up()
            && let Some(open) = self.handle_registry().handle_of_caller(None)
        {
            return Err(still_open(
                open,
                "commit or roll it back first, or pass it as `transaction` where the tool takes one",
            ));
        }
        if let Some(held) = self.lock_lane_for(owner, Some(sql)).await? {
            return Ok(held);
        }
        self.own_lane(Purpose::Write).await
    }

    pub(super) async fn handle_lane_to_open(&self, owner: &LockOwner) -> Result<HeldLane<'_>> {
        match self.lock_lane_for(owner, None).await? {
            Some(held) => Ok(held),
            None => self.unbound_lane().await,
        }
    }

    pub(super) async fn unbound_lane(&self) -> Result<HeldLane<'_>> {
        if self.shared.pool.is_some() {
            return self.checkout().await;
        }
        self.own_lane(Purpose::Write).await
    }

    async fn own_lane(&self, purpose: Purpose) -> Result<HeldLane<'_>> {
        let started = Instant::now();
        let mut may_open_at = started;
        loop {
            self.refuse_if_cancelled()?;
            let mut search = LaneSearch::default();
            if let Some(held) = self.free_lane(purpose, &mut search).await {
                return Ok(held);
            }
            if search.failure.is_none() && may_open_at <= Instant::now() {
                may_open_at = Instant::now() + REOPEN_AFTER;
                match self.another_lane().await {
                    Ok(Some(held)) => return Ok(held),
                    Ok(None) => {}
                    Err(error) => {
                        tracing::debug!(%error, "another connection could not be opened");
                        search.failure = Some(error);
                    }
                }
            }
            if let Some(held) =
                self.a_free_lock_lane(purpose == Purpose::Read, &mut search.is_any_busy)
            {
                return Ok(held);
            }
            let is_worth_waiting = search.is_any_busy
                || (search.has_a_running_change && started.elapsed() < CHANGE_WAIT);
            if !is_worth_waiting {
                return Err(match search.failure {
                    _ if search.has_a_running_change => change_running(),
                    Some(error) => error,
                    None => cursors_everywhere(search.has_cursors),
                });
            }
            tokio::time::sleep(BUSY_AFTER).await;
        }
    }

    async fn free_lane(&self, purpose: Purpose, search: &mut LaneSearch) -> Option<HeldLane<'_>> {
        for (index, shared_lane) in self.own_lanes().into_iter().enumerate() {
            let holder = self
                .handle_registry()
                .holder_of(&shared_lane)
                .map(|handle| handle.is_opened_by_tool);
            if let Some(is_opened_by_tool) = holder {
                search.has_a_running_change |= is_opened_by_tool;
                continue;
            }
            let wait = if index == 0 {
                BUSY_AFTER
            } else {
                Duration::ZERO
            };
            let locked = tokio::time::timeout(wait, Arc::clone(&shared_lane).lock_owned()).await;
            let Ok(guard) = locked else {
                search.is_any_busy = true;
                continue;
            };
            if self.handle_registry().holder_of(&shared_lane).is_some()
                || !self.is_listed(&shared_lane)
            {
                search.is_any_busy = true;
                continue;
            }
            let mut held = self.hold(shared_lane, guard);
            match self.make_ready(&mut held, index == 0, purpose).await {
                Ok(true) => return Some(held),
                Ok(false) => search.has_cursors = true,
                Err(error) => {
                    search.failure.get_or_insert(error);
                }
            }
        }
        None
    }

    async fn another_lane(&self) -> Result<Option<HeldLane<'_>>> {
        let shared_lane = empty_lane();
        let mut held = self.wait_for(Arc::clone(&shared_lane)).await;
        {
            let mut lanes = lock(&self.shared.lanes);
            if lanes.len() >= LANE_CAP {
                return Ok(None);
            }
            lanes.push(Arc::clone(&shared_lane));
        }
        tracing::debug!("opening another connection beside the busy ones");
        match self.connect().await {
            Ok(session) => {
                *held.guard = Some(Lane::new(session, self.generation()));
                Ok(Some(held))
            }
            Err(error) => {
                lock(&self.shared.lanes).retain(|listed| !Arc::ptr_eq(listed, &shared_lane));
                Err(error)
            }
        }
    }

    async fn make_ready(
        &self,
        held: &mut HeldLane<'_>,
        is_first: bool,
        purpose: Purpose,
    ) -> Result<bool> {
        let generation = self.generation();
        let is_ready = match held.guard.as_ref() {
            Some(lane) if lane.generation != generation && lane.cursors.is_empty() => false,
            Some(lane) => {
                let is_alive = lane.connection.is_alive().await;
                if !is_alive {
                    tracing::warn!("the database connection was lost; reconnecting once");
                }
                is_alive
            }
            None => false,
        };
        if !is_ready {
            let session = self.connect().await?;
            if is_first {
                *lock(&self.shared.details) = session.details.clone();
            }
            *held.guard = Some(Lane::new(session, generation));
        }
        if purpose == Purpose::Read {
            return Ok(true);
        }
        let lane = held.lane()?;
        sweep_expired(lane).await?;
        finish_if_idle(lane).await?;
        Ok(!lane.is_in_read_transaction)
    }

    pub(super) async fn first_lane_answers(&self) -> bool {
        let Some(shared_lane) = self.own_lanes().into_iter().next() else {
            return false;
        };
        let Some(mut held) = self.try_hold(&shared_lane) else {
            return true;
        };
        let holder = self
            .handle_registry()
            .holder_of(&shared_lane)
            .map(|handle| handle.id.clone());
        if let Some(id) = holder {
            if let Ok(lane) = held.view()
                && lane.connection.is_alive().await
            {
                return true;
            }
            self.lose_handle(&id);
            self.lose_locks(&mut held);
        }
        match self.make_ready(&mut held, true, Purpose::Read).await {
            Ok(_) => true,
            Err(error) => {
                tracing::warn!(%error, "the startup connection could not be reopened");
                false
            }
        }
    }

    pub(super) fn drop_idle_lanes(&self) {
        let mut lanes = lock(&self.shared.lanes);
        if !self.handle_registry().open.is_empty() {
            return;
        }
        let mut index = 0;
        lanes.retain(|shared_lane| {
            index += 1;
            if index == 1 {
                return true;
            }
            let Ok(mut lane) = shared_lane.try_lock() else {
                return true;
            };
            if lane.as_ref().is_some_and(|lane| !lane.cursors.is_empty()) {
                return true;
            }
            tracing::debug!("closing an idle connection");
            *lane = None;
            false
        });
    }

    pub(super) async fn close_sessions(&self) -> bool {
        self.shared
            .generation
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let mut is_all_closed = true;
        for shared_lane in self.own_lanes() {
            let locked = tokio::time::timeout(BUSY_AFTER, shared_lane.lock_owned()).await;
            match locked {
                Ok(mut lane) => *lane = None,
                Err(_) => is_all_closed = false,
            }
        }
        is_all_closed
    }

    pub(super) async fn settle_handles(&self) -> usize {
        let open_handles: Vec<(String, SharedLane)> = self
            .handle_registry()
            .open
            .iter()
            .map(|(id, open)| (id.clone(), Arc::clone(&open.shared_lane)))
            .collect();
        let mut ended = 0;
        for (id, shared_lane) in open_handles {
            let Some(mut held) = self.try_hold(&shared_lane) else {
                continue;
            };
            let is_lost = held.is_lost() || !self.is_lane_of(&id, &held);
            let now = Instant::now();
            let (reason, owner) = {
                let mut handle_registry = self.handle_registry();
                let reason = handle_registry.open.get(&id).and_then(|open| {
                    if open.handle.deadline() <= now {
                        return Some(open.handle.expiry_reason(now));
                    }
                    is_lost.then_some(EndReason::ConnectionLost)
                });
                let owner = handle_registry
                    .open
                    .get(&id)
                    .map(|open| open.handle.lock_owner());
                let state = if reason == Some(EndReason::ConnectionLost) {
                    HandleState::Lost
                } else {
                    HandleState::Expired
                };
                if let Some(reason) = reason {
                    self.end_handle(&mut handle_registry, &id, state, Some(reason));
                }
                (reason, owner)
            };
            if reason.is_none() {
                continue;
            }
            ended += 1;
            if let Ok(session) = held.session()
                && let Err(error) = super::end_block(session).await
            {
                tracing::debug!(%error, "an ended transaction was rolled back by the server");
            }
            if let Some(owner) = owner {
                self.settle_locks(&mut held, &owner, None).await;
            }
        }
        ended
    }

    pub(super) fn end_handle(
        &self,
        handle_registry: &mut HandleRegistry,
        id: &str,
        state: HandleState,
        reason: Option<EndReason>,
    ) {
        let Some(open) = handle_registry.open.remove(id) else {
            return;
        };
        if let Some(reason) = reason {
            self.note_ended(id, &open.handle.principal, state, reason);
        }
        Self::note_closed(
            &mut handle_registry.closed,
            id.to_owned(),
            ClosedHandle::new(state, reason, None),
        );
    }

    fn is_lane_of(&self, id: &str, held: &HeldLane<'_>) -> bool {
        self.handle_registry()
            .open
            .get(id)
            .is_none_or(|open| open.lane_serial == held.serial())
    }

    pub(super) async fn handle_lane(&self, id: &str, principal: &str) -> Result<HeldLane<'_>> {
        self.settle_handles().await;
        let shared_lane = Arc::clone(&self.handle_registry().open_for(id, principal)?.shared_lane);
        let held = self.wait_in_call(shared_lane).await?;
        let is_opened_by_tool = self
            .handle_registry()
            .open_for(id, principal)?
            .handle
            .is_opened_by_tool;
        if held.is_lost() || !self.is_lane_of(id, &held) {
            self.lose_handle(id);
            return Err(lost_handle(id, is_opened_by_tool, None));
        }
        Ok(held)
    }

    pub(super) fn lose_handle(&self, id: &str) {
        self.end_handle(
            &mut self.handle_registry(),
            id,
            HandleState::Lost,
            Some(EndReason::ConnectionLost),
        );
    }

    pub(super) async fn room_for_a_handle(
        &self,
        principal: &str,
        is_opened_by_tool: bool,
    ) -> Result<()> {
        let started = Instant::now();
        loop {
            self.refuse_if_cancelled()?;
            self.settle_handles().await;
            let failure = self.handle_refusal(principal, is_opened_by_tool);
            let Some(failure) = failure else {
                return Ok(());
            };
            let is_worth_waiting = matches!(
                failure,
                Error::HandleState {
                    trouble: HandleTrouble::ChangeRunning,
                    ..
                }
            ) && started.elapsed() < CHANGE_WAIT;
            if !is_worth_waiting {
                return Err(failure);
            }
            tokio::time::sleep(BUSY_AFTER).await;
        }
    }

    pub(super) fn handle_refusal(&self, principal: &str, is_opened_by_tool: bool) -> Option<Error> {
        let pool_size = self.pool_size();
        let handle_registry = self.handle_registry();
        let owner_filter = pool_size.is_some().then_some(principal);
        if let Some(open) = handle_registry.handle_of_caller(owner_filter) {
            return Some(still_open(
                open,
                if is_opened_by_tool {
                    "commit or roll it back first, or pass it as `transaction` where the tool takes one"
                } else {
                    "commit or roll it back before opening another"
                },
            ));
        }
        let connection_count = pool_size.unwrap_or(LANE_CAP);
        if handle_registry.open.len() < handle_cap(connection_count) {
            return None;
        }
        if handle_registry.has_a_running_change() {
            return Some(change_running());
        }
        Some(Error::HandleState {
            handle: "pool".to_owned(),
            state: format!(
                "at its limit; {} of the {connection_count} pooled connections hold open transaction handles, and the rest stay free for other calls",
                handle_registry.open.len(),
            ),
            trouble: HandleTrouble::AtTheLimit,
        })
    }

    pub(super) fn cursor_lane(&self, id: &str, principal: &str) -> Result<SharedLane> {
        match self.handle_registry().cursors.get(id) {
            Some(known) if known.principal == principal => Ok(Arc::clone(&known.shared_lane)),
            Some(_) => Err(owned_by_another(id)),
            None => Err(unknown_cursor(id)),
        }
    }
}

fn cursors_everywhere(has_cursors: bool) -> Error {
    if !has_cursors {
        return Error::ProtocolFailed {
            detail: "no database connection is free for this call".to_owned(),
        };
    }
    Error::HandleState {
        handle: CURSORS.to_owned(),
        state: "open on every connection; close a cursor or let it expire first".to_owned(),
        trouble: HandleTrouble::CursorsOpen,
    }
}
