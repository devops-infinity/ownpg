use std::sync::Arc;
use std::time::{Duration, Instant};

use futures_util::FutureExt as _;

use super::audit_writer::AuditWriter;
use super::lock_notes::LockNotes;
use crate::config::Settings;
use crate::databases::Databases;
use crate::engine::Engine;
use crate::notices::{FILE_SWEEP, NoticeBoard, SESSION_SWEEP};
use crate::tools::backup_lifecycle::remind_of_a_backup;
use crate::tools::leftover_files::{SWEEP_AFTER_START, SWEEP_AGAIN, sweep_everything};

const START_AGAIN_AFTER: Duration = Duration::from_secs(1);

#[derive(Clone)]
pub(super) struct Sweeper {
    pub(super) engine: Arc<Engine>,
    pub(super) databases: Arc<Databases>,
    pub(super) settings: Arc<Settings>,
    pub(super) writer: AuditWriter,
    pub(super) gauge: Option<Arc<std::sync::atomic::AtomicU64>>,
    pub(super) notices: Arc<NoticeBoard>,
    pub(super) locks: Arc<LockNotes>,
}

pub(super) fn start(sweeper: Sweeper) -> tokio::task::JoinHandle<()> {
    tokio::spawn(supervise("sweeper", move || sweeper.clone().run()))
}

pub(super) async fn supervise<Work, Running>(name: &'static str, work: Work)
where
    Work: Fn() -> Running,
    Running: Future<Output = ()>,
{
    loop {
        let ended = std::panic::AssertUnwindSafe(work()).catch_unwind().await;
        if ended.is_ok() {
            return;
        }
        tracing::error!("the {name} stopped with a panic; it starts again");
        tokio::time::sleep(START_AGAIN_AFTER).await;
    }
}

impl Sweeper {
    async fn run(self) {
        let mut tick = tokio::time::interval(self.engine.sweep_interval());
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        tick.tick().await;
        let mut files_at = Instant::now() + SWEEP_AFTER_START;
        loop {
            tick.tick().await;
            let mut failures = Vec::new();
            match self.engine.sweep().await {
                Ok(swept) if swept > 0 => {
                    tracing::debug!(swept, "expired cursors and handles were released");
                }
                Ok(_) => {}
                Err(error) => failures.push(error.to_string()),
            }
            failures.extend(self.databases.sweep().await);
            if failures.is_empty() {
                self.notices.recovered(
                    &SESSION_SWEEP,
                    "expired cursors and transactions are released again",
                );
            } else {
                self.notices.failing(
                    SESSION_SWEEP
                        .report(
                            "part of the expired cursors and transactions could not be released",
                        )
                        .because(&failures.join("; ")),
                );
            }
            self.notices.take_in_the_process_news();
            self.save_the_unsaved_news().await;
            self.locks.catch_up(&self.databases).await;
            self.locks.look_for_gone_callers();
            self.writer
                .record_ended(self.databases.take_ended_handles());
            if let Some(gauge) = &self.gauge {
                let open_count = self.databases.open_handle_count();
                gauge.store(open_count as u64, std::sync::atomic::Ordering::Relaxed);
            }
            if files_at <= Instant::now() {
                files_at = Instant::now() + SWEEP_AGAIN;
                let sweeper = self.clone();
                let identity = self.engine.server_identity().await;
                let swept = tokio::task::spawn_blocking(move || {
                    sweeper.sweep_files(identity.as_deref());
                })
                .await;
                if let Err(error) = swept {
                    self.notices.failing(
                        FILE_SWEEP
                            .report("the files of earlier runs could not be removed")
                            .because(&error.to_string()),
                    );
                }
            }
        }
    }
}

impl Sweeper {
    async fn save_the_unsaved_news(&self) {
        if !self.notices.has_unsaved_news() {
            return;
        }
        let notices = Arc::clone(&self.notices);
        if let Err(error) = tokio::task::spawn_blocking(move || notices.save_again()).await {
            tracing::debug!(%error, "the problem record could not be saved again");
        }
    }

    fn sweep_files(&self, identity: Option<&str>) {
        let mut left = sweep_everything(&self.settings, identity);
        left.extend(self.notices.forget_what_nobody_serves());
        if left.is_empty() {
            self.notices
                .recovered(&FILE_SWEEP, "the files of earlier runs are removed again");
        } else {
            self.notices.failing(
                FILE_SWEEP
                    .report("files of earlier runs could not be removed")
                    .because(&left.join("; ")),
            );
        }
        self.writer.tend();
        remind_of_a_backup(&self.settings, identity, &self.notices);
        self.notices.refresh();
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicU32, Ordering};

    use super::*;

    #[tokio::test(start_paused = true)]
    async fn work_that_panics_starts_again_and_stops_with_its_supervisor() {
        static RUNS: AtomicU32 = AtomicU32::new(0);
        let running = tokio::spawn(supervise("test", || async {
            if RUNS.fetch_add(1, Ordering::Relaxed) < 2 {
                panic!("a deliberate test panic");
            }
            std::future::pending::<()>().await;
        }));
        tokio::time::sleep(START_AGAIN_AFTER * 5).await;
        assert_eq!(RUNS.load(Ordering::Relaxed), 3);
        assert!(!running.is_finished());
        running.abort();
        assert!(running.await.unwrap_err().is_cancelled());
    }
}
