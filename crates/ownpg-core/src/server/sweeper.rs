use std::sync::Arc;
use std::time::{Duration, Instant};

use futures_util::FutureExt as _;

use super::audit_writer::AuditWriter;
use crate::config::Settings;
use crate::databases::Databases;
use crate::engine::Engine;
use crate::tools::leftover_files::{SWEEP_AFTER_START, SWEEP_AGAIN, sweep_everything};

const START_AGAIN_AFTER: Duration = Duration::from_secs(1);

#[derive(Clone)]
pub(super) struct Sweeper {
    pub(super) engine: Arc<Engine>,
    pub(super) databases: Arc<Databases>,
    pub(super) settings: Arc<Settings>,
    pub(super) writer: AuditWriter,
    pub(super) gauge: Option<Arc<std::sync::atomic::AtomicU64>>,
}

pub(super) fn start(sweeper: Sweeper) -> tokio::task::JoinHandle<()> {
    tokio::spawn(supervise("sweeper", move || sweeper.clone().run()))
}

async fn supervise<Work, Running>(name: &'static str, work: Work)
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
            match self.engine.sweep().await {
                Ok(0) => {}
                Ok(swept) => {
                    tracing::debug!(swept, "expired cursors and handles were released");
                }
                Err(error) => {
                    tracing::warn!(%error, "part of the sweep failed; the rest of it ran");
                }
            }
            self.databases.sweep().await;
            self.writer
                .record_ended(self.databases.take_ended_handles());
            if let Some(gauge) = &self.gauge {
                let open_count = self.databases.open_handle_count();
                gauge.store(open_count as u64, std::sync::atomic::Ordering::Relaxed);
            }
            if files_at <= Instant::now() {
                files_at = Instant::now() + SWEEP_AGAIN;
                let settings = Arc::clone(&self.settings);
                let swept = tokio::task::spawn_blocking(move || sweep_everything(&settings)).await;
                if let Err(error) = swept {
                    tracing::warn!(%error, "the files of earlier runs could not be swept");
                }
            }
        }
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
