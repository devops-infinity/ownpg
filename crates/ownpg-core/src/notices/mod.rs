mod kinds;
mod outside;
mod record;
mod store;

use std::collections::{HashMap, HashSet};
use std::fs::File;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use tokio::sync::broadcast;

use crate::config::{DEFAULT_AUDIT_KEEP_DAYS, Settings};
use crate::tied_programs::StartedProgram;
use crate::tools::run_once::unix_seconds;

pub use kinds::*;
pub use outside::{
    failing_outside, happened_outside, listen_to_the_process, note_internal_error,
    note_internal_error_here, recovered_outside, save_what_waits,
};
pub use record::{Missing, NoticeCall, Problem, Report, RunningCall};
use record::{NoticeState, PROCESS_ENDED, Record};
pub(crate) use store::private_file;
pub use store::{MovedAside, file_name_of, move_aside};
use store::{Store, Stored};

const KEEP_SECONDS: u64 = DEFAULT_AUDIT_KEEP_DAYS as u64 * 86_400;
const MAX_RECORDS: usize = 200;
const COUNT_SAVED_EVERY_SECONDS: u64 = 60;
const CHANGES_CAP: usize = 64;

#[derive(Debug, Clone)]
pub struct Change {
    pub caller: Option<String>,
    pub audience: Option<Vec<String>>,
    pub problem: Problem,
}

impl Change {
    #[must_use]
    pub fn concerns(&self, caller: &str) -> bool {
        self.caller.as_deref().is_none_or(|owner| owner == caller)
            && self
                .audience
                .as_ref()
                .is_none_or(|audience| audience.iter().any(|name| name == caller))
    }
}

type Repeated = HashSet<(String, String, u64)>;

#[derive(Debug)]
pub struct NoticeBoard {
    store: Option<Store>,
    run: String,
    records: Mutex<Vec<Record>>,
    repeated: Mutex<Repeated>,
    programs: Mutex<HashMap<u64, StartedProgram>>,
    saved_at_seconds: AtomicU64,
    has_unsaved_counts: AtomicBool,
    has_unsaved_news: AtomicBool,
    hears_the_process: AtomicBool,
    is_over_http: AtomicBool,
    changes: broadcast::Sender<Change>,
    _live_file: Option<File>,
}

impl NoticeBoard {
    fn empty(store: Option<Store>, run: String, live_file: Option<File>) -> Self {
        Self {
            store,
            run,
            records: Mutex::default(),
            repeated: Mutex::default(),
            programs: Mutex::default(),
            saved_at_seconds: AtomicU64::new(0),
            has_unsaved_counts: AtomicBool::new(false),
            has_unsaved_news: AtomicBool::new(false),
            hears_the_process: AtomicBool::new(false),
            is_over_http: AtomicBool::new(false),
            changes: broadcast::channel(CHANGES_CAP).0,
            _live_file: live_file,
        }
    }

    #[must_use]
    pub fn in_memory() -> Self {
        Self::empty(None, new_run(), None)
    }

    #[must_use]
    pub fn open(settings: &Settings) -> Self {
        Self::with_store(Store::of(settings))
    }

    #[must_use]
    pub fn before_the_settings(data_dir: &Path) -> Self {
        Self::with_store(Store::before_the_settings(data_dir))
    }

    fn with_store(store: Store) -> Self {
        let run = new_run();
        let live_file = store.open_live_file(&run);
        let failure = live_file.as_ref().err().map(ToString::to_string);
        let board = Self::empty(Some(store), run, live_file.ok());
        board.refresh();
        if let Some(cause) = failure {
            board.follow_the_store(&mut board.held(), Some(&cause));
        }
        board
    }

    #[must_use]
    pub fn is_for(&self, settings: &Settings) -> bool {
        self.store
            .as_ref()
            .is_some_and(|store| store.path == Store::of(settings).path)
    }

    pub fn serve_over_http(&self) {
        self.is_over_http.store(true, Ordering::Relaxed);
    }

    fn in_its_transport(&self, mut report: Report) -> Report {
        if self.is_over_http.load(Ordering::Relaxed)
            && report.remedy == report.kind.remedy
            && let Some(remedy) = report.kind.remedy_over_http
        {
            remedy.clone_into(&mut report.remedy);
        }
        report
    }

    #[must_use]
    pub fn changes(&self) -> broadcast::Receiver<Change> {
        self.changes.subscribe()
    }

    fn held(&self) -> MutexGuard<'_, Vec<Record>> {
        self.records.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn repeated(&self) -> MutexGuard<'_, Repeated> {
        self.repeated.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn announce(&self, record: &Record) {
        let problem = record.problem();
        if problem.level == ProblemLevel::Recovered {
            tracing::info!(recovered = problem.code, "{}", problem.message);
        } else {
            tracing::warn!(
                code = problem.code,
                place = problem.place.as_deref(),
                "{}",
                problem.message
            );
        }
        let _ = self.changes.send(Change {
            caller: record.caller.clone(),
            audience: record.audience.clone(),
            problem,
        });
    }

    fn is_foreign(&self, record: &Record) -> bool {
        record.ends_with_its_process && record.run.as_deref() != Some(self.run.as_str())
    }

    fn merge(&self, store: &Store, held: &mut Vec<Record>, stored: Vec<Record>, now: u64) {
        for mut record in stored {
            let is_own = record.run.as_deref() == Some(self.run.as_str());
            if let Some(known) = held.iter_mut().find(|known| known.is_same_event(&record)) {
                if self.is_adopted_by_another(store, known, &record) {
                    known.leave_to_the_other_run();
                    held.push(record);
                } else {
                    known.follow_the_stored(record, &self.run);
                }
                continue;
            }
            if is_own {
                continue;
            }
            if let Some(run) = record.run.take() {
                if store.is_alive(&run) {
                    record.run = Some(run);
                } else if record.ends_with_its_process {
                    continue;
                } else if record.state == NoticeState::Running {
                    record.cut_off(PROCESS_ENDED, now);
                    self.announce(&record);
                } else {
                    record.close_after_its_process();
                }
            }
            held.push(record);
        }
        let is_dead = |record: &Record| {
            record
                .run
                .as_deref()
                .is_some_and(|run| run != self.run && !store.is_alive(run))
        };
        held.retain(|record| !(record.ends_with_its_process && is_dead(record)));
        for record in held.iter_mut() {
            if is_dead(record) {
                if record.state == NoticeState::Running {
                    record.cut_off(PROCESS_ENDED, now);
                    self.announce(record);
                }
                record.close_after_its_process();
                record.run = None;
            }
            if record.follow_its_program(now) {
                self.announce(record);
            }
        }
        self.fold_the_twins(held, now);
    }

    fn is_adopted_by_another(&self, store: &Store, known: &Record, stored: &Record) -> bool {
        known.state == NoticeState::Failing
            && known.run.as_deref() == Some(self.run.as_str())
            && stored
                .run
                .as_deref()
                .is_some_and(|run| run != self.run && store.is_alive(run))
    }

    fn fold_the_twins(&self, held: &mut [Record], now: u64) {
        let may_be_folded = |record: &Record| {
            record.state == NoticeState::Failing
                && record.run.as_deref().is_none_or(|run| run == self.run)
        };
        let mut topics: Vec<String> = held
            .iter()
            .filter(|record| may_be_folded(record))
            .map(|record| record.topic.clone())
            .collect();
        topics.sort_unstable();
        topics.dedup();
        for topic in topics {
            let is_twin = |record: &Record| record.topic == topic && may_be_folded(record);
            let Some(kept) = held
                .iter()
                .enumerate()
                .filter(|(_, record)| is_twin(record))
                .max_by_key(|(_, record)| (record.run.is_some(), record.changed_at_seconds))
                .map(|(index, _)| index)
            else {
                continue;
            };
            let mut missing = Missing::default();
            for (index, record) in held.iter_mut().enumerate() {
                if index != kept && is_twin(record) {
                    missing.add(record.fold(now));
                }
            }
            if let Some(record) = held.get_mut(kept) {
                record.missing.add(missing);
                record.uncounted.add(missing);
            }
        }
    }

    fn forget_the_old(held: &mut Vec<Record>, now: u64) {
        for record in held.iter_mut() {
            record.run_out(now);
        }
        held.retain(|record| {
            record.run.is_some()
                || record.waits_for_its_end()
                || now.saturating_sub(record.changed_at_seconds) < KEEP_SECONDS
        });
        if held.len() > MAX_RECORDS {
            held.sort_by_key(|record| {
                (
                    record.run.is_some() || record.is_open(),
                    record.changed_at_seconds,
                )
            });
            held.drain(..held.len().saturating_sub(MAX_RECORDS));
        }
    }

    fn save(&self, held: &mut Vec<Record>) {
        self.save_with(held, |_| ());
    }

    fn save_with<T>(
        &self,
        held: &mut Vec<Record>,
        change: impl FnOnce(&mut Vec<Record>) -> T,
    ) -> Option<T> {
        let now = unix_seconds();
        self.saved_at_seconds.store(now, Ordering::Relaxed);
        self.has_unsaved_counts.store(false, Ordering::Relaxed);
        self.has_unsaved_news.store(false, Ordering::Relaxed);
        let Some(store) = &self.store else {
            let changed = change(held);
            Self::forget_the_old(held, now);
            return Some(changed);
        };
        let read = store
            .lock()
            .and_then(|lock| store.read().map(|stored| (lock, stored)));
        let (changed, trouble) = match read {
            Ok((_lock, Stored::Newer)) => {
                let changed = change(held);
                Self::forget_the_old(held, now);
                let trouble = "a newer version of OwnPG wrote the file, so it is left alone";
                (changed, Some(trouble.to_owned()))
            }
            Ok((_lock, stored)) => {
                match stored {
                    Stored::Records(records) => self.merge(store, held, records, now),
                    Stored::Damaged | Stored::Newer => self.set_aside(store, held, now),
                }
                let changed = change(held);
                Self::forget_the_old(held, now);
                let written = store.write(held.clone());
                (changed, written.err().map(|error| cause_of(&error)))
            }
            Err(error) if error.kind() == std::io::ErrorKind::TimedOut => {
                Self::forget_the_old(held, now);
                self.has_unsaved_news.store(true, Ordering::Relaxed);
                return None;
            }
            Err(error) => {
                let changed = change(held);
                Self::forget_the_old(held, now);
                (changed, Some(cause_of(&error)))
            }
        };
        self.follow_the_store(held, trouble.as_deref());
        Some(changed)
    }

    #[must_use]
    pub fn has_unsaved_news(&self) -> bool {
        self.has_unsaved_news.load(Ordering::Relaxed)
    }

    pub fn save_again(&self) {
        self.save(&mut self.held());
    }

    #[must_use]
    pub fn forget_what_nobody_serves(&self) -> Vec<String> {
        self.store
            .as_ref()
            .map(|store| store.forget_what_nobody_serves(unix_seconds(), KEEP_SECONDS))
            .unwrap_or_default()
    }

    fn set_aside(&self, store: &Store, held: &mut Vec<Record>, now: u64) {
        let moved = move_aside(&store.path, now);
        let record = Record::new(
            PROBLEM_FILE_DAMAGED.report(&format!(
                "the file of the problem record was damaged and {}; a new one was started",
                moved.describe(&store.path)
            )),
            NoticeState::Happened,
            now,
        );
        self.announce(&record);
        held.push(record);
    }

    fn follow_the_store(&self, held: &mut Vec<Record>, trouble: Option<&str>) {
        let known = self
            .position(held, PROBLEM_FILE.code)
            .and_then(|index| held.get_mut(index));
        let now = unix_seconds();
        match (known, trouble) {
            (None, None) => {}
            (Some(known), None) => {
                known.end("the problem record is kept on the disk again", now);
                self.announce(known);
            }
            (known, Some(cause)) => {
                let report = PROBLEM_FILE
                    .report("the problem record cannot be kept on the disk")
                    .because(cause);
                if let Some(known) = known {
                    known.repeat(report, now);
                    return;
                }
                let mut record = Record::new(report, NoticeState::Failing, now);
                record.run = Some(self.run.clone());
                self.announce(&record);
                held.push(record);
            }
        }
    }

    pub fn refresh(&self) {
        self.take_in_the_process_news();
        self.save(&mut self.held());
        if let Some(store) = &self.store
            && let Ok(_lock) = store.lock()
        {
            store.forget_dead_runs();
        }
    }

    pub fn take_in_the_process_news(&self) {
        if !self.hears_the_process.load(Ordering::Relaxed) {
            return;
        }
        for news in outside::waiting_news() {
            match news {
                outside::News::Failing(report) => self.failing(report),
                outside::News::Happened(report) => self.happened(report),
                outside::News::Recovered(kind, message) => self.recovered(kind, &message),
            }
        }
    }

    fn position(&self, held: &[Record], topic: &str) -> Option<usize> {
        held.iter().position(|record| {
            record.topic == topic
                && matches!(record.state, NoticeState::Failing | NoticeState::Happened)
                && record.run.as_deref().is_none_or(|run| run == self.run)
        })
    }

    pub fn failing(&self, report: Report) {
        let report = self.in_its_transport(report);
        let now = unix_seconds();
        let mut held = self.held();
        if let Some(index) = self.position(&held, &report.topic)
            && let Some(known) = held.get_mut(index)
        {
            let is_news = report.is_news;
            let is_same = known.repeat(report, now);
            let is_open_again = known.state != NoticeState::Failing;
            let is_known = is_same && known.run.is_some() && !is_open_again;
            known.state = NoticeState::Failing;
            known.adopt(&self.run);
            if is_open_again || (is_news && !is_same) {
                known.tell_again(now);
                self.announce(known);
            }
            let saved_at = self.saved_at_seconds.load(Ordering::Relaxed);
            if is_known && now.saturating_sub(saved_at) < COUNT_SAVED_EVERY_SECONDS {
                self.has_unsaved_counts.store(true, Ordering::Relaxed);
                return;
            }
        } else {
            let mut record = Record::new(report, NoticeState::Failing, now);
            record.run = Some(self.run.clone());
            self.announce(&record);
            held.push(record);
        }
        self.save(&mut held);
    }

    pub fn count_missing(&self, kind: &'static ProblemKind, is_change: bool) {
        let mut held = self.held();
        if let Some(index) = self.position(&held, kind.code)
            && let Some(known) = held.get_mut(index)
        {
            known.missing.lines = known.missing.lines.saturating_add(1);
            known.missing.changes = known.missing.changes.saturating_add(u64::from(is_change));
            self.save(&mut held);
        }
    }

    #[must_use]
    pub fn take_missing_of_dead_runs(&self, kind: &'static ProblemKind) -> Missing {
        let mut held = self.held();
        self.save_with(&mut held, |held| {
            let index = self.position(held, kind.code)?;
            let known = held.get_mut(index)?;
            known.adopt(&self.run);
            Some(std::mem::take(&mut known.uncounted))
        })
        .flatten()
        .unwrap_or_default()
    }

    #[must_use]
    pub fn missing_so_far(&self, kind: &'static ProblemKind) -> Missing {
        let held = self.held();
        self.position(&held, kind.code)
            .and_then(|index| held.get(index))
            .map(|known| known.missing)
            .unwrap_or_default()
    }

    #[must_use]
    pub fn is_failing(&self, kind: &'static ProblemKind) -> bool {
        self.position(&self.held(), kind.code).is_some()
    }

    #[must_use]
    pub fn is_open_in_any_run(&self, kind: &'static ProblemKind) -> bool {
        self.held()
            .iter()
            .any(|record| record.code == kind.code && record.is_open() && !self.is_foreign(record))
    }

    pub fn recovered(&self, kind: &'static ProblemKind, message: &str) {
        self.end(kind.code, message);
    }

    pub fn end(&self, topic: &str, message: &str) {
        let mut held = self.held();
        let Some(index) = self.position(&held, topic) else {
            return;
        };
        if let Some(known) = held.get_mut(index) {
            known.end(message, unix_seconds());
            self.announce(known);
        }
        self.save(&mut held);
    }

    pub fn happened(&self, report: Report) {
        let report = self.in_its_transport(report);
        let now = unix_seconds();
        let mut held = self.held();
        if let Some(index) = self.position(&held, &report.topic)
            && let Some(known) = held.get_mut(index)
        {
            let is_news_each_time = !report.kind.is_news_only_when_it_changed();
            let is_same = known.repeat(report, now);
            if is_news_each_time || !is_same || known.is_over {
                known.tell_again(now);
                self.announce(known);
            }
        } else {
            let record = Record::new(report, NoticeState::Happened, now);
            self.announce(&record);
            held.push(record);
        }
        self.save(&mut held);
    }

    #[must_use]
    pub fn started(
        self: &Arc<Self>,
        caller: &str,
        what: &str,
        next_call: Option<NoticeCall>,
    ) -> RunningWork {
        self.note_running(&WORK, None, caller, what, next_call)
    }

    #[must_use]
    pub fn started_by_call(
        self: &Arc<Self>,
        call: u64,
        caller: &str,
        what: &str,
        next_call: Option<NoticeCall>,
    ) -> RunningWork {
        self.note_running(&WORK, Some(call), caller, what, next_call)
    }

    fn programs(&self) -> MutexGuard<'_, HashMap<u64, StartedProgram>> {
        self.programs.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn note_the_program_of(&self, call: u64) {
        let program = self.programs().get(&call).cloned();
        let mut held = self.held();
        let Some(record) = held
            .iter_mut()
            .find(|record| record.call == Some(call) && record.state == NoticeState::Running)
        else {
            return;
        };
        record.program = program;
        self.save(&mut held);
    }

    pub(crate) fn program_started(
        self: &Arc<Self>,
        call: u64,
        program: StartedProgram,
    ) -> NotedProgram {
        self.programs().insert(call, program);
        self.off_the_runtime(move |board| board.note_the_program_of(call));
        NotedProgram {
            board: Arc::clone(self),
            call,
        }
    }

    fn off_the_runtime(self: &Arc<Self>, work: impl FnOnce(&Self) + Send + 'static) {
        let board = Arc::clone(self);
        match tokio::runtime::Handle::try_current() {
            Ok(runtime) => {
                runtime.spawn_blocking(move || work(&board));
            }
            Err(_) => work(&board),
        }
    }

    #[must_use]
    pub fn holding(self: &Arc<Self>, caller: &str, what: &str) -> RunningWork {
        self.note_running(&LOCK_LOST, None, caller, what, None)
    }

    fn note_running(
        self: &Arc<Self>,
        kind: &'static ProblemKind,
        call: Option<u64>,
        caller: &str,
        what: &str,
        next_call: Option<NoticeCall>,
    ) -> RunningWork {
        let report = kind.report(what).of_caller(caller, &new_run());
        let topic = report.topic.clone();
        let mut record = Record::new(report, NoticeState::Running, unix_seconds());
        record.run = Some(self.run.clone());
        record.next_call = next_call;
        record.call = call;
        let mut held = self.held();
        record.program = call.and_then(|call| self.programs().get(&call).cloned());
        held.push(record);
        self.save(&mut held);
        RunningWork {
            board: Arc::clone(self),
            topic,
            is_done: false,
        }
    }

    fn end_work(&self, topic: &str, cut_off_by: Option<&str>) {
        let now = unix_seconds();
        let mut held = self.held();
        match cut_off_by {
            None => held.retain(|record| record.topic != topic),
            Some(cause) => {
                if let Some(record) = held.iter_mut().find(|record| record.topic == topic) {
                    record.cut_off(cause, now);
                    self.announce(record);
                }
            }
        }
        self.save(&mut held);
    }

    fn is_news(&self, repeated: &Repeated, record: &Record, caller: &str) -> bool {
        if self.is_foreign(record) {
            return false;
        }
        record.is_untold_to(caller)
            || (record.is_open()
                && record.concerns(caller)
                && repeated.contains(&repeated_key(record, caller)))
    }

    pub fn begin_session(&self, caller: &str) {
        self.take_in_the_process_news();
        let held = self.held();
        self.repeated().extend(
            held.iter()
                .filter(|record| record.is_open() && record.is_told_in_every_session())
                .map(|record| repeated_key(record, caller)),
        );
    }

    #[must_use]
    pub fn opening_problems(&self, caller: &str) -> Vec<Problem> {
        self.held()
            .iter()
            .filter(|record| !self.is_foreign(record))
            .filter(|record| record.may_be_seen_by(caller))
            .filter(|record| {
                record.is_open()
                    || (record.state == NoticeState::Interrupted && record.is_untold_to(caller))
            })
            .map(Record::problem)
            .collect()
    }

    #[must_use]
    pub fn has_news_for(&self, caller: &str) -> bool {
        self.take_in_the_process_news();
        let held = self.held();
        let repeated = self.repeated();
        held.iter()
            .any(|record| self.is_news(&repeated, record, caller))
    }

    #[must_use]
    pub fn take_news_for(&self, caller: &str, already_said: &[&str]) -> Vec<Problem> {
        let mut held = self.held();
        let mut has_told = false;
        let mut problems = Vec::new();
        {
            let mut repeated = self.repeated();
            for record in held.iter_mut() {
                if !self.is_news(&repeated, record, caller) {
                    continue;
                }
                repeated.remove(&repeated_key(record, caller));
                if !record.told.iter().any(|name| name == caller) {
                    record.told.push(caller.to_owned());
                    has_told = true;
                }
                if !already_said.contains(&record.topic.as_str()) {
                    problems.push(record.problem());
                }
            }
        }
        if has_told {
            self.save(&mut held);
        }
        problems
    }

    #[must_use]
    pub fn problems_for(&self, caller: &str) -> Vec<Problem> {
        self.take_in_the_process_news();
        shown_problems(
            self.held()
                .iter()
                .filter(|record| !self.is_foreign(record) && record.may_be_seen_by(caller)),
        )
    }

    #[must_use]
    pub fn running_calls_of(&self, caller: &str) -> Vec<RunningCall> {
        self.held()
            .iter()
            .filter(|record| {
                record.state == NoticeState::Running && record.caller.as_deref() == Some(caller)
            })
            .map(Record::running_call)
            .collect()
    }

    #[must_use]
    pub fn open_codes(&self) -> Vec<String> {
        self.take_in_the_process_news();
        let mut codes: Vec<String> = self
            .held()
            .iter()
            .filter(|record| record.is_open() && !self.is_foreign(record))
            .map(|record| format!("{} ({})", record.code, record.level.as_str()))
            .collect();
        codes.sort();
        codes.dedup();
        codes
    }
}

fn shown_problems<'a>(records: impl Iterator<Item = &'a Record>) -> Vec<Problem> {
    let mut problems: Vec<Problem> = records
        .filter(|record| record.state != NoticeState::Running && !record.is_folded)
        .map(Record::problem)
        .collect();
    problems.sort_by(|left, right| {
        right
            .is_open
            .cmp(&left.is_open)
            .then_with(|| right.last_at.cmp(&left.last_at))
    });
    problems
}

fn repeated_key(record: &Record, caller: &str) -> (String, String, u64) {
    (
        caller.to_owned(),
        record.topic.clone(),
        record.first_at_seconds,
    )
}

fn cause_of(error: &std::io::Error) -> String {
    let mut source = std::error::Error::source(error);
    let mut cause = error.to_string();
    while let Some(deeper) = source {
        cause = format!("{cause}: {deeper}");
        source = deeper.source();
    }
    cause
}

impl Drop for NoticeBoard {
    fn drop(&mut self) {
        if self.has_unsaved_counts.load(Ordering::Relaxed) || self.has_unsaved_news() {
            self.save(&mut self.held());
        }
        if let Some(store) = &self.store {
            let _ = std::fs::remove_file(store.live_path(&self.run));
        }
    }
}

fn new_run() -> String {
    format!("{:016x}", rand::random::<u64>())
}

#[derive(Debug, Default)]
pub struct StoredNotices {
    pub problems: Vec<Problem>,
    pub running_calls: Vec<RunningCall>,
}

#[must_use]
pub fn stored_notices(data_dir: &Path, settings: Option<&Settings>) -> StoredNotices {
    let mut records = stored_records(&Store::before_the_settings(data_dir));
    if let Some(settings) = settings {
        records.extend(stored_records(&Store::of(settings)));
    }
    StoredNotices {
        problems: shown_problems(records.iter()),
        running_calls: records
            .iter()
            .filter(|record| record.state == NoticeState::Running)
            .map(Record::running_call)
            .collect(),
    }
}

fn stored_records(store: &Store) -> Vec<Record> {
    if !store.path.exists() {
        return Vec::new();
    }
    let now = unix_seconds();
    let unread = |cause: &str| {
        vec![Record::new(
            PROBLEM_FILE
                .report("the problem record cannot be read")
                .because(cause),
            NoticeState::Failing,
            now,
        )]
    };
    let _lock = store.lock().ok();
    let records = match store.read() {
        Ok(Stored::Records(records)) => records,
        Ok(Stored::Damaged) => {
            return unread("the file is damaged; the next start of a server moves it aside");
        }
        Ok(Stored::Newer) => return unread("a newer version of OwnPG wrote the file"),
        Err(error) => return unread(&cause_of(&error)),
    };
    let mut is_alive: HashMap<String, bool> = HashMap::new();
    let mut is_dead = |run: &str| {
        !*is_alive
            .entry(run.to_owned())
            .or_insert_with(|| store.is_alive(run))
    };
    let mut records: Vec<Record> = records
        .into_iter()
        .filter_map(|mut record| {
            if record.run.as_deref().is_some_and(&mut is_dead) {
                if record.ends_with_its_process {
                    return None;
                }
                if record.state == NoticeState::Running {
                    record.cut_off(PROCESS_ENDED, now);
                }
                record.close_after_its_process();
                record.run = None;
            }
            record.follow_its_program(now);
            Some(record)
        })
        .collect();
    NoticeBoard::forget_the_old(&mut records, now);
    records
}

#[derive(Debug)]
pub struct RunningWork {
    board: Arc<NoticeBoard>,
    topic: String,
    is_done: bool,
}

impl RunningWork {
    pub fn done(mut self) {
        self.is_done = true;
        self.board.end_work(&self.topic, None);
    }

    pub fn cut_off(mut self, cause: &str) {
        self.is_done = true;
        self.board.end_work(&self.topic, Some(cause));
    }
}

#[derive(Debug)]
pub(crate) struct NotedProgram {
    board: Arc<NoticeBoard>,
    call: u64,
}

impl Drop for NotedProgram {
    fn drop(&mut self) {
        let call = self.call;
        self.board.programs().remove(&call);
        self.board
            .off_the_runtime(move |board| board.note_the_program_of(call));
    }
}

impl Drop for RunningWork {
    fn drop(&mut self) {
        if !self.is_done {
            let cause = if std::thread::panicking() {
                "OwnPG had an internal error in it"
            } else {
                "the client left before it was done"
            };
            self.board.end_work(&self.topic, Some(cause));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::kinds::Lifetime;
    use super::*;
    use crate::config::{AppPaths, Environment, FlagLayer, Sources, resolve};

    fn settings(folder: &Path) -> Settings {
        let env = Environment::default()
            .with_var("OWNPG_DATABASE", "app")
            .with_var("OWNPG_HOST", "127.0.0.1")
            .with_var("OWNPG_USER", "tester");
        resolve(
            FlagLayer::default(),
            Sources {
                env: &env,
                paths: AppPaths::from_base(folder.join("config"), folder.join("data")),
                keychain: None,
            },
        )
        .unwrap()
        .0
    }

    fn stored(settings: &Settings) -> StoredNotices {
        stored_notices(&settings.paths.data_dir, Some(settings))
    }

    fn messages(problems: &[Problem]) -> Vec<&str> {
        problems
            .iter()
            .map(|problem| problem.message.as_str())
            .collect()
    }

    fn kill(board: &NoticeBoard) {
        let store = board.store.as_ref().unwrap();
        std::fs::remove_file(store.live_path(&board.run)).unwrap();
    }

    #[test]
    fn a_misspelt_variable_about_access_is_told_in_every_session() {
        let board = NoticeBoard::in_memory();
        board.failing(ACCESS_SETTINGS.report("a variable about access does not count"));
        for _ in 0..2 {
            board.begin_session("ana");
            let told = board.take_news_for("ana", &[]);
            assert_eq!(told.len(), 1, "{told:?}");
            assert_eq!(told[0].level, ProblemLevel::Failed);
            assert!(board.take_news_for("ana", &[]).is_empty());
        }
    }

    #[test]
    fn a_failure_is_told_once_per_caller_and_its_end_only_to_those_who_heard_of_it() {
        let notices = NoticeBoard::in_memory();
        let due = |cause: &str| BACKUP.report("a backup is due").because(cause);
        notices.failing(due("it is 30 hours old"));
        notices.failing(due("it is 31 hours old"));
        assert!(notices.has_news_for("ana"));
        let told = notices.take_news_for("ana", &[]);
        assert_eq!(told.len(), 1);
        assert_eq!(told[0].message, "a backup is due: it is 31 hours old");
        assert_eq!((told[0].count, told[0].is_open), (2, true));
        let line = told[0].line();
        assert!(line.contains("(reduced: backup.due, since "), "{line}");
        assert!(line.contains(", 2 times). Effect: "), "{line}");
        assert!(line.contains(" Fix (agent): "), "{line}");
        assert!(notices.take_news_for("ana", &[]).is_empty());
        notices.recovered(&BACKUP, "the backup is fresh");
        let ended = notices.take_news_for("ana", &[]);
        assert_eq!(messages(&ended), ["the backup is fresh"]);
        assert_eq!(ended[0].level, ProblemLevel::Recovered);
        assert_eq!(ended[0].count, 2);
        assert!(notices.take_news_for("ana", &[]).is_empty());
        assert!(!notices.has_news_for("ben"), "ben never heard of it");
        assert_eq!(notices.problems_for("ben").len(), 1);
    }

    #[test]
    fn lost_and_damaged_parts_are_told_again_in_each_session_until_they_are_solved() {
        let notices = NoticeBoard::in_memory();
        notices.failing(FILE_SWEEP.report("a file stays"));
        notices.happened(BACKUP_POLICY.report("the policy was damaged"));
        assert_eq!(notices.take_news_for("ana", &[]).len(), 2);
        assert!(!notices.has_news_for("ana"));
        notices.begin_session("ana");
        assert_eq!(
            messages(&notices.take_news_for("ana", &[])),
            ["the policy was damaged"]
        );
        assert!(!notices.has_news_for("ana"), "once in a session");
        assert_eq!(notices.opening_problems("ana").len(), 2);
        notices.recovered(&BACKUP_POLICY, "a policy is stored");
        notices.begin_session("ana");
        assert_eq!(
            messages(&notices.take_news_for("ana", &[])),
            ["a policy is stored"]
        );
        assert_eq!(notices.opening_problems("ana").len(), 1);
    }

    #[test]
    fn work_of_a_killed_process_is_told_to_its_caller_after_the_next_start() {
        let folder = tempfile::tempdir().unwrap();
        let settings = settings(folder.path());
        let first = Arc::new(NoticeBoard::open(&settings));
        let next_call = NoticeCall::new(
            "pg_dump",
            &serde_json::json!({"file": "a"}),
            "runs it again",
        );
        std::mem::forget(first.started("ana", "pg_dump (file a)", Some(next_call)));
        first.started("ana", "pg_vacuum", None).done();
        first.failing(
            AUDIT_LOG
                .report("the audit log cannot be written")
                .because("no space"),
        );
        first.failing(
            AUDIT_LOG
                .report("the audit log cannot be written")
                .because("no space"),
        );
        first.count_missing(&AUDIT_LOG, false);
        first.count_missing(&AUDIT_LOG, true);

        let beside = NoticeBoard::open(&settings);
        assert_eq!(beside.running_calls_of("ana").len(), 1);
        assert_eq!(stored(&settings).running_calls.len(), 1);
        assert_eq!(
            beside.take_news_for("ana", &[]).len(),
            1,
            "only the audit log"
        );
        drop(beside);

        kill(&first);
        let second = NoticeBoard::open(&settings);
        assert!(
            !messages(&second.problems_for("ben"))
                .iter()
                .any(|message| message.contains("pg_dump"))
        );
        let told = second.take_news_for("ana", &[]);
        assert_eq!(told.len(), 1, "{told:?}");
        assert_eq!(told[0].code, "work.interrupted");
        assert!(told[0].message.contains(PROCESS_ENDED), "{told:?}");
        assert_eq!(told[0].next_call.as_ref().unwrap().tool, "pg_dump");
        let missing = second.take_missing_of_dead_runs(&AUDIT_LOG);
        assert_eq!((missing.lines, missing.changes), (2, 1));
        second.recovered(&AUDIT_LOG, "the audit log is written again");
        assert!(second.take_missing_of_dead_runs(&AUDIT_LOG).is_nothing());
        assert_eq!(
            messages(&second.take_news_for("ana", &[])),
            ["the audit log is written again"]
        );
        drop(second);
        let third = NoticeBoard::open(&settings);
        assert!(
            !third.has_news_for("ana"),
            "a restart does not say it twice"
        );
        assert_eq!(stored(&settings).problems.len(), 2);
    }

    #[test]
    fn a_damaged_file_is_set_aside_and_a_newer_one_is_left_alone() {
        let folder = tempfile::tempdir().unwrap();
        let settings = settings(folder.path());
        let path = Store::of(&settings).path;
        crate::config::profile::create_private_directory(path.parent().unwrap()).unwrap();
        std::fs::write(&path, "{ not json").unwrap();
        assert_eq!(stored(&settings).problems[0].code, "problems.unwritten");
        let notices = NoticeBoard::open(&settings);
        let told = notices.take_news_for("ana", &[]);
        assert_eq!(told[0].level, ProblemLevel::Damaged);
        assert!(told[0].message.contains("is kept as"), "{told:?}");
        assert!(path.exists());
        drop(notices);
        let newer = r#"{"v": 2, "records": "of another form"}"#;
        std::fs::write(&path, newer).unwrap();
        let notices = NoticeBoard::open(&settings);
        notices.failing(BACKUP.report("a backup is due"));
        let told = notices.take_news_for("ana", &[]);
        assert_eq!(told.len(), 2, "the work goes on in memory: {told:?}");
        assert!(told[0].message.contains("a newer version"), "{told:?}");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), newer);
    }

    #[cfg(unix)]
    #[test]
    fn the_file_is_for_its_owner_and_holds_no_password() {
        use std::os::unix::fs::PermissionsExt as _;
        let folder = tempfile::tempdir().unwrap();
        let settings = settings(folder.path());
        let notices = NoticeBoard::open(&settings);
        notices.failing(
            METRICS_EXPORT
                .report("no metrics")
                .because("postgres://ana:hunter2@db/app did not answer")
                .with_remedy("look at postgres://ana:hunter2@db/app"),
        );
        let path = &notices.store.as_ref().unwrap().path;
        assert!(!std::fs::read_to_string(path).unwrap().contains("hunter2"));
        let mode = std::fs::metadata(path).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
    }

    #[test]
    fn a_disk_that_takes_nothing_is_a_problem_of_its_own_and_costs_only_the_memory() {
        let folder = tempfile::tempdir().unwrap();
        let settings = settings(folder.path());
        std::fs::write(folder.path().join("data"), "a file in the way").unwrap();
        let notices = Arc::new(NoticeBoard::open(&settings));
        notices
            .started("ana", "pg_dump", None)
            .cut_off("the client left");
        let told = notices.take_news_for("ana", &[]);
        let codes: Vec<&str> = told.iter().map(|problem| problem.code.as_str()).collect();
        assert_eq!(codes, ["problems.unwritten", "work.interrupted"]);
        std::fs::remove_file(folder.path().join("data")).unwrap();
        notices.refresh();
        assert_eq!(
            messages(&notices.take_news_for("ana", &[])),
            ["the problem record is kept on the disk again"]
        );
    }

    #[test]
    fn a_start_that_failed_is_history_once_its_process_is_gone() {
        let folder = tempfile::tempdir().unwrap();
        let data_dir = folder.path().join("data");
        let first = NoticeBoard::before_the_settings(&data_dir);
        first.failing(START.report("the settings are wrong"));
        first.failing(START.report("the settings are wrong"));
        assert!(stored_notices(&data_dir, None).problems[0].is_open);
        drop(first);
        let left = &stored_notices(&data_dir, None).problems[0];
        assert_eq!(left.count, 2, "the last count is written at the end");
        assert_eq!(
            (left.code.as_str(), left.is_open),
            ("server.start_failed", false)
        );
    }

    #[test]
    fn a_replaced_program_concerns_only_the_process_that_runs_it() {
        let folder = tempfile::tempdir().unwrap();
        let settings = settings(folder.path());
        let old = NoticeBoard::open(&settings);
        old.failing(PROGRAM.report("another version is installed"));
        let new = NoticeBoard::open(&settings);
        assert!(!new.has_news_for("ana"));
        assert!(new.problems_for("ana").is_empty());
        assert!(old.has_news_for("ana"));
        assert_eq!(stored(&settings).problems.len(), 1);
        drop(old);
        assert!(stored(&settings).problems.is_empty());
    }

    #[test]
    fn news_from_outside_reach_the_board_that_listens_with_its_place() {
        let board = Arc::new(NoticeBoard::in_memory());
        listen_to_the_process(&board);
        note_internal_error("src/a.rs:7");
        note_internal_error("src/a.rs:7");
        failing_outside(TRACE_EXPORT.report("no traces"));
        let told = board
            .has_news_for("ana")
            .then(|| board.take_news_for("ana", &[]))
            .unwrap();
        assert_eq!(told.len(), 2, "{told:?}");
        assert_eq!(told[0].place.as_deref(), Some("src/a.rs:7"));
        assert_eq!(told[0].count, 2);
        assert_eq!(told[0].who_can_fix, WhoCanFix::Developer);
        assert_eq!(told[0].version, crate::VERSION);
        recovered_outside(&TRACE_EXPORT, "traces again");
        assert!(board.has_news_for("ana"));
    }

    #[test]
    fn each_new_event_is_news_also_for_a_caller_who_heard_of_the_first_one() {
        let folder = tempfile::tempdir().unwrap();
        let settings = settings(folder.path());
        let first = NoticeBoard::open(&settings);
        let beside = NoticeBoard::open(&settings);
        for kind in [&AUDIT_FILE_GONE, &SHUTDOWN, &INTERNAL] {
            for count in 1..=3 {
                first.happened(kind.report("it happened"));
                let told = first.take_news_for("ana", &[]);
                assert_eq!(told.len(), 1, "{}: {told:?}", kind.code);
                assert_eq!(told[0].count, count);
                assert!(!first.has_news_for("ana"));
                beside.refresh();
                assert!(!beside.has_news_for("ana"), "{}: told once", kind.code);
                assert_eq!(beside.take_news_for("ben", &[]).len(), 1);
            }
        }
    }

    #[test]
    fn a_lasting_state_is_news_only_when_it_changed_or_came_back() {
        let board = NoticeBoard::in_memory();
        let warn = |cause: &str| board.happened(LOGIN_WARNING.report("a warning").because(cause));
        warn("the password ends in 6 days");
        assert_eq!(board.take_news_for("ana", &[]).len(), 1);
        warn("the password ends in 6 days");
        assert!(!board.has_news_for("ana"));
        warn("the password ends in 5 days");
        assert_eq!(board.take_news_for("ana", &[]).len(), 1);
        let later = unix_seconds() + 25 * 3_600;
        NoticeBoard::forget_the_old(&mut board.held(), later);
        assert!(!board.has_news_for("ben"), "it is over");
        warn("the password ends in 5 days");
        assert_eq!(board.take_news_for("ana", &[]).len(), 1, "it is back");
    }

    #[test]
    fn a_record_that_met_a_busy_file_is_written_at_the_next_try() {
        let folder = tempfile::tempdir().unwrap();
        let settings = settings(folder.path());
        let board = Arc::new(NoticeBoard::open(&settings));
        let held_file = Store::of(&settings).lock().unwrap();
        std::mem::forget(board.started("ana", "pg_dump (file a)", None));
        assert!(board.has_unsaved_news());
        drop(held_file);
        assert!(stored(&settings).running_calls.is_empty());
        board.save_again();
        assert!(!board.has_unsaved_news());
        assert_eq!(stored(&settings).running_calls.len(), 1);
    }

    #[test]
    fn a_remedy_names_the_step_that_works_over_the_transport_of_the_server() {
        let over_stdio = NoticeBoard::in_memory();
        let over_http = NoticeBoard::in_memory();
        over_http.serve_over_http();
        for kind in KINDS {
            over_stdio.failing(kind.report("x"));
            over_http.failing(kind.report("x"));
            let remedy = |board: &NoticeBoard| board.problems_for("ana").remove(0).remedy;
            assert_eq!(remedy(&over_stdio), kind.remedy, "{}", kind.code);
            let expected = kind.remedy_over_http.unwrap_or(kind.remedy);
            assert_eq!(remedy(&over_http), expected, "{}", kind.code);
            let names_only_a_reconnect =
                expected.contains("reconnect") && !expected.contains("ownpg serve --http");
            assert!(!names_only_a_reconnect, "{}: {expected}", kind.code);
            over_stdio.held().clear();
            over_http.held().clear();
        }
        over_http.failing(SETTINGS.report("x").with_remedy("a remedy of its own"));
        assert_eq!(
            over_http.problems_for("ana")[0].remedy,
            "a remedy of its own"
        );
    }

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    enum Raised {
        Fails,
        Happens,
        Runs,
    }

    fn raised(kind: &'static ProblemKind) -> Raised {
        let events = [
            &AUDIT_FILE_GONE,
            &BACKUP_POLICY,
            &INTERNAL,
            &LOGIN_WARNING,
            &PROBLEM_FILE_DAMAGED,
            &RUN_ONCE_DAMAGED,
            &SETTINGS_UPDATED,
            &SHUTDOWN,
        ];
        if [&WORK, &LOCK_LOST].contains(&kind) {
            Raised::Runs
        } else if events.contains(&kind) {
            Raised::Happens
        } else {
            Raised::Fails
        }
    }

    fn after_a_kill(settings: &Settings, kind: &'static ProblemKind) -> NoticeBoard {
        let first = Arc::new(NoticeBoard::open(settings));
        match raised(kind) {
            Raised::Fails => first.failing(kind.report("it fails")),
            Raised::Happens => first.happened(kind.report("it happened")),
            Raised::Runs => std::mem::forget(first.note_running(kind, None, "ana", "it", None)),
        }
        assert_eq!(first.is_failing(kind), raised(kind) != Raised::Runs);
        let _ = first.take_news_for("ana", &[]);
        kill(&first);
        NoticeBoard::open(settings)
    }

    fn kinds_of_the_server() -> impl Iterator<Item = &'static ProblemKind> {
        KINDS.into_iter().filter(|kind| *kind != &PROBLEM_FILE)
    }

    fn lasts_until_solved(kind: &'static ProblemKind) -> bool {
        raised(kind) == Raised::Fails && kind.lifetime == Lifetime::UntilSolved && kind != &START
    }

    #[test]
    fn a_killed_process_leaves_each_problem_in_a_state_that_is_true_without_it() {
        for kind in kinds_of_the_server() {
            let folder = tempfile::tempdir().unwrap();
            let board = after_a_kill(&settings(folder.path()), kind);
            let left: Vec<(bool, ProblemLevel)> = board
                .problems_for("ana")
                .iter()
                .map(|problem| (problem.is_open, problem.level))
                .collect();
            let stays_open = lasts_until_solved(kind)
                || (raised(kind) == Raised::Happens && kind.level.is_told_in_every_session());
            if kind.lifetime == Lifetime::WithItsProcess {
                assert!(left.is_empty(), "{}: {left:?}", kind.code);
            } else {
                assert_eq!(left, [(stays_open, kind.level)], "{}", kind.code);
            }
        }
    }

    #[test]
    fn a_problem_that_lasts_is_looked_at_again_by_a_later_start_or_call() {
        let looked_at_again = [
            &ACCESS_SETTINGS,
            &ALERT_RULES,
            &AUDIT_LOG,
            &AUDIT_UPKEEP,
            &BACKUP,
            &BACKUP_EMPTY,
            &BACKUP_FOLDER,
            &CALLER_POLICY,
            &CALLER_POLICY_NAMES,
            &DATABASE,
            &FILE_SWEEP,
            &MASKING_RULES,
            &SESSION_SWEEP,
            &SETTINGS,
            &SKILL_INSTALL,
        ];
        for kind in kinds_of_the_server().filter(|kind| lasts_until_solved(kind)) {
            assert!(
                looked_at_again.contains(&kind),
                "{} stays open for ever when its part is switched off; give it the lifetime of its process, or let each start look at it",
                kind.code
            );
            let folder = tempfile::tempdir().unwrap();
            let board = after_a_kill(&settings(folder.path()), kind);
            board.recovered(kind, "it works again");
            assert!(board.opening_problems("ana").is_empty(), "{}", kind.code);
            let told = board.take_news_for("ana", &[]);
            assert_eq!(told[0].level, ProblemLevel::Recovered, "{}", kind.code);
        }
    }

    #[test]
    fn age_ends_no_open_problem_and_turns_no_loss_into_a_recovery() {
        const HOUR: u64 = 3_600;
        for kind in kinds_of_the_server().filter(|kind| kind.lifetime != Lifetime::WithItsProcess) {
            let folder = tempfile::tempdir().unwrap();
            let board = after_a_kill(&settings(folder.path()), kind);
            let mut records = board.held().clone();
            NoticeBoard::forget_the_old(&mut records, unix_seconds() + 25 * HOUR);
            assert_eq!(records.len(), 1, "{}", kind.code);
            assert_eq!(records[0].level, kind.level, "{}", kind.code);
            assert_ne!(records[0].state, NoticeState::Recovered, "{}", kind.code);
            if kind.lifetime == Lifetime::Hours(24) {
                assert!(!records[0].is_open(), "{} is over", kind.code);
                assert!(!records[0].is_untold_to("ben"), "{} is over", kind.code);
            }
            NoticeBoard::forget_the_old(&mut records, unix_seconds() + 8 * 24 * HOUR);
            let is_waiting = lasts_until_solved(kind) || kind == &BACKUP_POLICY;
            assert_eq!(records.len(), usize::from(is_waiting), "{}", kind.code);
            assert!(records.iter().all(Record::is_open), "{}", kind.code);
        }
    }

    #[test]
    fn an_open_problem_of_a_code_that_no_version_reports_any_more_goes_by_age() {
        let mut record = Record::new(BACKUP.report("x"), NoticeState::Failing, 1);
        record.code = "gone.kind".to_owned();
        let mut records = vec![record];
        NoticeBoard::forget_the_old(&mut records, unix_seconds());
        assert!(records.is_empty());
    }

    #[test]
    fn every_kind_has_a_code_of_its_own_and_says_what_it_means_and_who_can_fix_it() {
        let mut codes: Vec<&str> = KINDS.iter().map(|kind| kind.code).collect();
        codes.sort_unstable();
        codes.dedup();
        assert_eq!(codes.len(), KINDS.len());
        for kind in KINDS {
            assert!(kind.code.split_once('.').is_some(), "{}", kind.code);
            assert!(!kind.effect.is_empty(), "{}", kind.code);
            assert!(!kind.remedy.is_empty(), "{}", kind.code);
            let is_good_news = kind.level == ProblemLevel::Recovered;
            assert_eq!(is_good_news, kind == &SETTINGS_UPDATED, "{}", kind.code);
        }
        let path = concat!(env!("CARGO_MANIFEST_DIR"), "/../../docs/troubleshooting.md");
        let docs = std::fs::read_to_string(path).unwrap();
        for kind in KINDS {
            assert!(docs.contains(&format!("`{}`", kind.code)), "{}", kind.code);
        }
    }
}
