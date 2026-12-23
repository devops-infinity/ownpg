#![allow(deprecated)]

use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use rmcp::RoleServer;
use rmcp::model::{LoggingLevel, LoggingMessageNotificationParam};
use rmcp::service::Peer;
use tokio::sync::broadcast::error::RecvError;

use super::same_peer;
use crate::notices::{Change, NoticeBoard, ProblemLevel};

const LOGGER: &str = "ownpg";
const SEND_TIMEOUT: Duration = Duration::from_secs(1);

struct Listener {
    peer: Peer<RoleServer>,
    caller: String,
    least: u8,
}

pub(super) struct LogStream {
    listeners: Mutex<Vec<Listener>>,
    hides_folders: bool,
}

const fn weight(level: LoggingLevel) -> u8 {
    match level {
        LoggingLevel::Debug => 0,
        LoggingLevel::Info => 1,
        LoggingLevel::Notice => 2,
        LoggingLevel::Warning => 3,
        LoggingLevel::Error => 4,
        LoggingLevel::Critical => 5,
        LoggingLevel::Alert => 6,
        LoggingLevel::Emergency => 7,
    }
}

const fn level_of(level: ProblemLevel) -> LoggingLevel {
    match level {
        ProblemLevel::DataLost | ProblemLevel::Damaged => LoggingLevel::Critical,
        ProblemLevel::Failed => LoggingLevel::Error,
        ProblemLevel::Reduced => LoggingLevel::Warning,
        ProblemLevel::Recovered => LoggingLevel::Notice,
    }
}

impl LogStream {
    pub(super) fn new(hides_folders: bool) -> Arc<Self> {
        Arc::new(Self {
            listeners: Mutex::default(),
            hides_folders,
        })
    }

    fn listeners(&self) -> MutexGuard<'_, Vec<Listener>> {
        self.listeners
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    pub(super) fn add(&self, peer: Peer<RoleServer>, caller: &str) {
        let mut listeners = self.listeners();
        listeners.retain(|listener| !listener.peer.is_transport_closed());
        listeners.push(Listener {
            peer,
            caller: caller.to_owned(),
            least: 0,
        });
    }

    pub(super) fn set_least(&self, peer: &Peer<RoleServer>, level: LoggingLevel) {
        for listener in self.listeners().iter_mut() {
            if same_peer(&listener.peer, peer) {
                listener.least = weight(level);
            }
        }
    }

    pub(super) fn follow(self: &Arc<Self>, board: &NoticeBoard) -> tokio::task::JoinHandle<()> {
        let stream = Arc::clone(self);
        let mut changes = board.changes();
        tokio::spawn(async move {
            loop {
                match changes.recv().await {
                    Ok(change) => stream.send(change).await,
                    Err(RecvError::Lagged(_)) => {}
                    Err(RecvError::Closed) => return,
                }
            }
        })
    }

    async fn send(&self, mut change: Change) {
        let level = level_of(change.problem.level);
        let peers: Vec<Peer<RoleServer>> = {
            let mut listeners = self.listeners();
            listeners.retain(|listener| !listener.peer.is_transport_closed());
            listeners
                .iter()
                .filter(|listener| listener.least <= weight(level))
                .filter(|listener| change.concerns(&listener.caller))
                .map(|listener| listener.peer.clone())
                .collect()
        };
        if self.hides_folders {
            change.problem.hide_local_folders();
        }
        for peer in peers {
            let message =
                LoggingMessageNotificationParam::new(level, serde_json::json!(change.problem))
                    .with_logger(LOGGER);
            let sent = tokio::time::timeout(SEND_TIMEOUT, peer.notify_logging_message(message));
            if !matches!(sent.await, Ok(Ok(()))) {
                tracing::debug!(
                    "a problem was not delivered as a log message; the next answer tells it"
                );
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_lost_or_damaged_part_weighs_more_than_a_reduced_one() {
        let weights: Vec<u8> = [
            ProblemLevel::Recovered,
            ProblemLevel::Reduced,
            ProblemLevel::Failed,
            ProblemLevel::Damaged,
        ]
        .into_iter()
        .map(|level| weight(level_of(level)))
        .collect();
        assert!(weights.is_sorted(), "{weights:?}");
    }
}
