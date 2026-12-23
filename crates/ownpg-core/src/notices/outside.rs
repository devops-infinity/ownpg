use std::panic::Location;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use super::store::Store;
use super::{INTERNAL, NoticeBoard, ProblemKind, Report};

const WAITING_CAP: usize = 64;

#[derive(Debug)]
pub(super) enum News {
    Failing(Report),
    Happened(Report),
    Recovered(&'static ProblemKind, String),
}

struct Outside {
    waiting: Vec<News>,
    store: Option<Store>,
}

static OUTSIDE: Mutex<Outside> = Mutex::new(Outside {
    waiting: Vec::new(),
    store: None,
});

fn outside() -> MutexGuard<'static, Outside> {
    OUTSIDE.lock().unwrap_or_else(PoisonError::into_inner)
}

fn wait(news: News) {
    let mut outside = outside();
    if outside.waiting.len() < WAITING_CAP {
        outside.waiting.push(news);
    }
}

pub(super) fn waiting_news() -> Vec<News> {
    std::mem::take(&mut outside().waiting)
}

pub fn failing_outside(report: Report) {
    wait(News::Failing(report));
}

pub fn happened_outside(report: Report) {
    wait(News::Happened(report));
}

pub fn recovered_outside(kind: &'static ProblemKind, message: &str) {
    wait(News::Recovered(kind, message.to_owned()));
}

pub fn note_internal_error(place: &str) {
    wait(News::Happened(
        INTERNAL
            .report("OwnPG had an internal error, and this is a bug")
            .at_place(place),
    ));
}

#[track_caller]
pub fn note_internal_error_here() {
    let place = Location::caller();
    note_internal_error(&format!("{}:{}", place.file(), place.line()));
}

pub fn listen_to_the_process(board: &Arc<NoticeBoard>) {
    board
        .hears_the_process
        .store(true, std::sync::atomic::Ordering::Relaxed);
    outside().store.clone_from(&board.store);
    board.take_in_the_process_news();
}

pub fn save_what_waits() {
    let (has_news, store) = {
        let outside = outside();
        (!outside.waiting.is_empty(), outside.store.clone())
    };
    if let Some(store) = store.filter(|_| has_news) {
        NoticeBoard::with_store(store).take_in_the_process_news();
    }
}
