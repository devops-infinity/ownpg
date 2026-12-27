use std::collections::BTreeMap;
use std::sync::{Arc, PoisonError};
use std::time::{Duration, Instant};

use tokio::sync::OnceCell;

use crate::engine::{EndedHandle, Engine, LockNews, LockOwner, SessionLock};
use crate::error::{Error, HandleTrouble, Result};

pub const OTHER_DATABASE_CAP: usize = 8;
pub const OTHER_DATABASE_IDLE: Duration = Duration::from_secs(120);

type EngineCell = Arc<OnceCell<Arc<Engine>>>;

struct OtherDatabase {
    engine: EngineCell,
    last_used: Instant,
    is_swept: bool,
}

impl OtherDatabase {
    fn new() -> Self {
        Self {
            engine: Arc::default(),
            last_used: Instant::now(),
            is_swept: false,
        }
    }

    fn is_free(&self) -> bool {
        let Some(engine) = self.engine.get() else {
            return Arc::strong_count(&self.engine) == 1;
        };
        let sweeper = usize::from(self.is_swept);
        Arc::strong_count(&self.engine) == 1
            && Arc::strong_count(engine) <= 1 + sweeper
            && !engine.is_shared_with_a_call()
            && engine.is_idle()
    }
}

pub struct Databases {
    served: Arc<Engine>,
    others: std::sync::Mutex<BTreeMap<String, OtherDatabase>>,
    ended: std::sync::Mutex<Vec<EndedHandle>>,
}

impl std::fmt::Debug for Databases {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Databases")
            .field("served", &self.served.settings().database.value)
            .finish_non_exhaustive()
    }
}

impl Databases {
    #[must_use]
    pub fn new(served: Arc<Engine>) -> Self {
        Self {
            served,
            others: std::sync::Mutex::new(BTreeMap::new()),
            ended: std::sync::Mutex::new(Vec::new()),
        }
    }

    #[must_use]
    pub const fn served(&self) -> &Arc<Engine> {
        &self.served
    }

    #[must_use]
    pub fn is_served(&self, database: &str) -> bool {
        self.served.settings().database.value == database
    }

    fn others(&self) -> std::sync::MutexGuard<'_, BTreeMap<String, OtherDatabase>> {
        self.others.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub async fn open(&self, database: &str) -> Result<Arc<Engine>> {
        if self.is_served(database) {
            return Ok(Arc::clone(&self.served));
        }
        let (engine_cell, evicted) = self.cell_for(database)?;
        if let Some(evicted) = evicted {
            self.close(evicted).await;
        }
        let other_database = engine_cell
            .get_or_try_init(|| async {
                tracing::debug!(database, "opening another database of the server");
                self.served.start_for_database(database).await.map(Arc::new)
            })
            .await
            .cloned();
        drop(engine_cell);
        if other_database.is_err() {
            self.forget_unopened(database);
        }
        other_database
    }

    pub async fn for_the_server(&self) -> Arc<Engine> {
        if !self.served.is_absent() {
            return Arc::clone(&self.served);
        }
        for database in crate::engine::FALLBACK_DATABASES {
            match self.open(database).await {
                Ok(engine) => return engine,
                Err(error) => {
                    tracing::debug!(%error, database, "no connection beside the database");
                }
            }
        }
        Arc::clone(&self.served)
    }

    fn cell_for(&self, database: &str) -> Result<(EngineCell, Option<OtherDatabase>)> {
        let mut others = self.others();
        if let Some(other_database) = others.get_mut(database) {
            other_database.last_used = Instant::now();
            return Ok((Arc::clone(&other_database.engine), None));
        }
        let evicted = if others.len() >= OTHER_DATABASE_CAP {
            Some(make_room(&mut others)?)
        } else {
            None
        };
        let other_database = OtherDatabase::new();
        let engine_cell = Arc::clone(&other_database.engine);
        others.insert(database.to_owned(), other_database);
        Ok((engine_cell, evicted))
    }

    fn forget_unopened(&self, database: &str) {
        let mut others = self.others();
        let is_unopened = others.get(database).is_some_and(|other_database| {
            other_database.engine.get().is_none() && other_database.is_free()
        });
        if is_unopened {
            others.remove(database);
        }
    }

    async fn close(&self, other_database: OtherDatabase) {
        let Some(engine) = other_database.engine.get() else {
            return;
        };
        let database = &engine.settings().database.value;
        tracing::debug!(database, "closing another database of the server");
        if let Err(error) = engine.release_everything().await {
            tracing::debug!(%error, database, "open work could not be rolled back");
        }
        self.note_ended(engine.take_ended_handles());
    }

    pub async fn release(&self, database: &str) -> bool {
        let other_database = {
            let mut others = self.others();
            match others.get(database) {
                None => return true,
                Some(other_database) if !other_database.is_free() => return false,
                Some(_) => others.remove(database),
            }
        };
        if let Some(other_database) = other_database {
            self.close(other_database).await;
        }
        true
    }

    pub async fn refresh(&self, database: Option<&str>) {
        if database.is_none_or(|name| self.is_served(name)) {
            self.served.release_connections().await;
        }
        let names: Vec<String> = self
            .others()
            .keys()
            .filter(|name| database.is_none_or(|database| database == name.as_str()))
            .cloned()
            .collect();
        for name in names {
            if self.release(&name).await {
                continue;
            }
            let engine = self
                .others()
                .get(&name)
                .and_then(|other_database| other_database.engine.get().cloned());
            if let Some(engine) = engine {
                engine.release_connections().await;
            }
        }
    }

    pub async fn cancel_call(&self, call: u64) -> Result<()> {
        self.served.cancel_call(call).await
    }

    pub fn forget_call(&self, call: u64) {
        self.served.forget_call(call);
    }

    #[must_use]
    pub fn holding(&self, transaction: &str, cursor: &str) -> Option<(Arc<Engine>, String)> {
        let others = self.others();
        std::iter::once(&self.served)
            .chain(
                others
                    .values()
                    .filter_map(|other_database| other_database.engine.get()),
            )
            .find_map(|engine| {
                if !transaction.is_empty() && engine.holds_transaction(transaction) {
                    return Some((Arc::clone(engine), engine.settings().schema.value.clone()));
                }
                if cursor.is_empty() {
                    return None;
                }
                Some((Arc::clone(engine), engine.cursor_schema(cursor)?))
            })
    }

    pub async fn sweep(&self) -> Vec<String> {
        let mut failures = Vec::new();
        let names: Vec<String> = self.others().keys().cloned().collect();
        for name in names {
            let Some(engine) = self.start_sweep(&name) else {
                continue;
            };
            if let Err(error) = engine.sweep().await {
                failures.push(format!("{name}: {error}"));
            }
            let mut others = self.others();
            drop(engine);
            if let Some(other_database) = others.get_mut(&name) {
                other_database.is_swept = false;
            }
        }
        for other_database in self.take_idle() {
            self.close(other_database).await;
        }
        failures
    }

    fn start_sweep(&self, name: &str) -> Option<Arc<Engine>> {
        let mut others = self.others();
        let other_database = others.get_mut(name)?;
        let engine = Arc::clone(other_database.engine.get()?);
        other_database.is_swept = true;
        Some(engine)
    }

    fn take_idle(&self) -> Vec<OtherDatabase> {
        let mut others = self.others();
        let mut idle_names = Vec::new();
        for (name, other_database) in others.iter_mut() {
            if !other_database.is_free() {
                other_database.last_used = Instant::now();
            } else if other_database.last_used.elapsed() >= OTHER_DATABASE_IDLE {
                idle_names.push(name.clone());
            }
        }
        idle_names
            .iter()
            .filter_map(|name| others.remove(name))
            .collect()
    }

    fn open_engines(&self) -> Vec<Arc<Engine>> {
        let others = self.others();
        std::iter::once(&self.served)
            .chain(
                others
                    .values()
                    .filter_map(|other_database| other_database.engine.get()),
            )
            .cloned()
            .collect()
    }

    #[must_use]
    pub fn take_lock_news(&self) -> Vec<LockNews> {
        self.open_engines()
            .iter()
            .flat_map(|engine| engine.take_lock_news())
            .collect()
    }

    #[must_use]
    pub fn session_locks_of(&self, owner: &LockOwner) -> Vec<(String, Vec<SessionLock>)> {
        self.open_engines()
            .iter()
            .map(|engine| {
                (
                    engine.settings().database.value.clone(),
                    engine.session_locks_of(owner),
                )
            })
            .filter(|(_, locks)| !locks.is_empty())
            .collect()
    }

    pub async fn release_locks_of_ended_sessions(
        &self,
        has_ended: &(dyn Fn(&LockOwner) -> bool + Sync),
    ) {
        for engine in self.open_engines() {
            engine.release_locks_of_ended_sessions(has_ended).await;
        }
    }

    #[must_use]
    pub fn open_handle_count(&self) -> usize {
        self.open_engines()
            .iter()
            .map(|engine| engine.open_cursors().len() + engine.open_transaction_count())
            .sum()
    }

    fn note_ended(&self, handles: Vec<EndedHandle>) {
        self.ended
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .extend(handles);
    }

    #[must_use]
    pub fn take_ended_handles(&self) -> Vec<EndedHandle> {
        let mut handles = self.served.take_ended_handles();
        let other_database = self.others();
        for engine in other_database
            .values()
            .filter_map(|other_database| other_database.engine.get())
        {
            handles.extend(engine.take_ended_handles());
        }
        drop(other_database);
        handles.append(&mut self.ended.lock().unwrap_or_else(PoisonError::into_inner));
        handles
    }

    pub async fn release_everything(&self) -> Result<()> {
        let mut failure = self.served.stop_every_call().await.err();
        let others = std::mem::take(&mut *self.others());
        futures_util::future::join_all(
            others
                .into_values()
                .map(|other_database| self.close(other_database)),
        )
        .await;
        if let Err(error) = self.served.release_everything().await {
            failure = Some(error);
        }
        self.served.accept_calls();
        failure.map_or(Ok(()), Err)
    }
}

fn make_room(others: &mut BTreeMap<String, OtherDatabase>) -> Result<OtherDatabase> {
    let oldest_free = others
        .iter()
        .filter(|(_, other_database)| other_database.is_free())
        .min_by_key(|(_, other_database)| other_database.last_used)
        .map(|(name, _)| name.clone());
    if let Some(other_database) = oldest_free.and_then(|name| others.remove(&name)) {
        return Ok(other_database);
    }
    let names: Vec<String> = others
        .iter()
        .map(|(name, other_database)| {
            let work = other_database
                .engine
                .get()
                .map_or("a call", |engine| engine.work_in_progress());
            format!("{name}: {work}")
        })
        .collect();
    Err(Error::HandleState {
        handle: "databases".to_owned(),
        state: format!(
            "at the limit of {OTHER_DATABASE_CAP} databases open beside the served one, and each is in use ({}); finish one of them first",
            names.join(", ")
        ),
        trouble: HandleTrouble::InUse,
    })
}
