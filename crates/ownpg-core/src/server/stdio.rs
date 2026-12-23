use std::io::IsTerminal;
use std::sync::Arc;
use std::time::{Duration, Instant};

use rmcp::ServiceExt;
use rmcp::service::QuitReason;
use tokio::io::AsyncRead;
use tokio_util::sync::CancellationToken;

use super::stdio_front::StdioFront;
use crate::error::{Error, ExitClass, Result};

pub const TERMINAL_NOTICE: &str =
    "OwnPG is waiting for an MCP client on stdin; start it from a client, or press Ctrl-C to stop";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StopReason {
    Eof,
    Terminate,
    Interrupt,
}

async fn shutdown_signal() -> StopReason {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};
        let mut terminate = match signal(SignalKind::terminate()) {
            Ok(stream) => stream,
            Err(error) => {
                tracing::warn!(%error, "SIGTERM cannot be observed");
                let () = std::future::pending().await;
                unreachable!()
            }
        };
        let mut interrupt = match signal(SignalKind::interrupt()) {
            Ok(stream) => stream,
            Err(error) => {
                tracing::warn!(%error, "SIGINT cannot be observed");
                let () = std::future::pending().await;
                unreachable!()
            }
        };
        tokio::select! {
            _ = terminate.recv() => StopReason::Terminate,
            _ = interrupt.recv() => StopReason::Interrupt,
        }
    }
    #[cfg(not(unix))]
    {
        match tokio::signal::ctrl_c().await {
            Ok(()) => StopReason::Interrupt,
            Err(error) => {
                tracing::warn!(%error, "Ctrl-C cannot be observed");
                let () = std::future::pending().await;
                unreachable!()
            }
        }
    }
}

pub async fn serve<R, W>(front: Arc<StdioFront>, stdin: R, stdout: W) -> Result<ExitClass>
where
    R: AsyncRead + Send + Unpin + 'static,
    W: tokio::io::AsyncWrite + Send + Unpin + 'static,
{
    let cancel = CancellationToken::new();
    let mut signal = std::pin::pin!(shutdown_signal());
    let running = match tokio::select! {
        result = Arc::clone(&front).serve_with_ct((stdin, stdout), cancel.clone()) => result,
        reason = &mut signal => {
            cancel.cancel();
            tear_down(front.shutdown(), LAST_TEARDOWN, shutdown_signal()).await;
            return Ok(exit_for(reason));
        }
    } {
        Ok(running) => running,
        Err(rmcp::service::ServerInitializeError::ConnectionClosed(_)) => {
            tracing::info!("stdin closed before the first request");
            tear_down(front.shutdown(), LAST_TEARDOWN, signal).await;
            return Ok(ExitClass::Success);
        }
        Err(error) => {
            front.note_a_broken_handshake(&error.to_string());
            tear_down(front.shutdown(), LAST_TEARDOWN, signal).await;
            return Err(Error::ProtocolFailed {
                detail: error.to_string(),
            });
        }
    };
    let stop = {
        let mut waiting = std::pin::pin!(running.waiting());
        tokio::select! {
            quit = &mut waiting => {
                match quit {
                    Ok(QuitReason::Closed) => StopReason::Eof,
                    Ok(QuitReason::Cancelled) => StopReason::Terminate,
                    Ok(_) | Err(_) => StopReason::Eof,
                }
            }
            reason = &mut signal => {
                tracing::info!("stopping; a second signal exits at once");
                cancel.cancel();
                let started = Instant::now();
                let second = std::pin::pin!(shutdown_signal());
                tokio::select! {
                    _ = &mut waiting => {}
                    _ = second => {
                        tracing::warn!("a second signal arrived; exiting at once");
                        return Ok(exit_for(reason));
                    }
                    () = tokio::time::sleep(super::SHUTDOWN_DEADLINE.saturating_sub(started.elapsed())) => {
                        tracing::warn!("the service loop did not stop within the deadline");
                    }
                }
                reason
            }
        }
    };
    tear_down(front.shutdown(), LAST_TEARDOWN, shutdown_signal()).await;
    Ok(exit_for(stop))
}

const LAST_TEARDOWN: Duration = super::SHUTDOWN_DEADLINE.saturating_add(super::SHUTDOWN_HEADROOM);

pub(super) async fn tear_down(
    work: impl Future<Output = ()>,
    limit: Duration,
    signal: impl Future<Output = StopReason>,
) -> bool {
    tokio::select! {
        ended = tokio::time::timeout(limit, work) => {
            if ended.is_err() {
                tracing::warn!("the audited teardown did not finish within {} seconds", limit.as_secs());
            }
            ended.is_ok()
        }
        _ = signal => {
            tracing::warn!("another signal arrived during the teardown; exiting at once");
            false
        }
    }
}

#[must_use]
pub fn exit_for(reason: StopReason) -> ExitClass {
    match reason {
        StopReason::Eof | StopReason::Terminate => ExitClass::Success,
        StopReason::Interrupt => {
            if std::io::stdin().is_terminal() {
                ExitClass::Interrupted
            } else {
                ExitClass::Success
            }
        }
    }
}

#[must_use]
pub fn terminal_notice() -> Option<&'static str> {
    std::io::stdin().is_terminal().then_some(TERMINAL_NOTICE)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test(start_paused = true)]
    async fn a_signal_ends_the_last_teardown_at_once() {
        let limit = Duration::from_secs(10);
        let started = tokio::time::Instant::now();
        let is_whole = tear_down(std::future::pending(), limit, async {
            tokio::time::sleep(Duration::from_millis(5)).await;
            StopReason::Interrupt
        })
        .await;
        assert!(!is_whole);
        assert!(started.elapsed() < Duration::from_secs(1));
        assert!(tear_down(async {}, limit, std::future::pending()).await);
        assert!(!tear_down(std::future::pending(), limit, std::future::pending()).await);
    }
}
