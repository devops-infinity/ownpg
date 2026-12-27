use std::io::IsTerminal;
use std::sync::Arc;
#[cfg(unix)]
use std::sync::OnceLock;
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

#[cfg(any(target_os = "linux", test))]
fn mask_ignores_a_hangup(process_status: &str) -> bool {
    process_status
        .lines()
        .find_map(|line| line.strip_prefix("SigIgn:"))
        .and_then(|mask| u64::from_str_radix(mask.trim(), 16).ok())
        .is_some_and(|mask| mask & 1 == 1)
}

#[cfg(target_os = "linux")]
fn does_this_process_ignore_a_hangup() -> bool {
    std::fs::read_to_string("/proc/self/status")
        .is_ok_and(|process_status| mask_ignores_a_hangup(&process_status))
}

#[cfg(all(unix, not(target_os = "linux")))]
fn does_this_process_ignore_a_hangup() -> bool {
    use std::process::{Command, Stdio};
    Command::new("/bin/sh")
        .args(["-c", "kill -HUP $$; exit 0"])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|status| status.success())
}

#[cfg(unix)]
fn was_started_to_outlive_its_terminal() -> bool {
    static IS_IGNORED: OnceLock<bool> = OnceLock::new();
    *IS_IGNORED.get_or_init(does_this_process_ignore_a_hangup)
}

#[cfg(unix)]
async fn heard(kind: tokio::signal::unix::SignalKind, name: &'static str) {
    match tokio::signal::unix::signal(kind) {
        Ok(mut signals) => {
            if signals.recv().await.is_some() {
                return;
            }
        }
        Err(error) => tracing::warn!(%error, "{name} cannot be observed"),
    }
    std::future::pending::<()>().await;
}

#[cfg(unix)]
pub async fn shutdown_signal() -> StopReason {
    use tokio::signal::unix::SignalKind;
    let hangup = async {
        if was_started_to_outlive_its_terminal() {
            std::future::pending::<()>().await;
        }
        heard(SignalKind::hangup(), "SIGHUP").await;
    };
    tokio::select! {
        biased;
        () = hangup => StopReason::Terminate,
        () = heard(SignalKind::terminate(), "SIGTERM") => StopReason::Terminate,
        () = heard(SignalKind::interrupt(), "SIGINT") => StopReason::Interrupt,
    }
}

#[cfg(not(unix))]
pub async fn shutdown_signal() -> StopReason {
    macro_rules! heard {
        ($event:ident) => {
            async {
                match tokio::signal::windows::$event() {
                    Ok(mut events) => {
                        if events.recv().await.is_some() {
                            return;
                        }
                    }
                    Err(error) => {
                        tracing::warn!(%error, "{} cannot be observed", stringify!($event));
                    }
                }
                std::future::pending::<()>().await;
            }
        };
    }
    tokio::select! {
        () = heard!(ctrl_c) => StopReason::Interrupt,
        () = heard!(ctrl_break) => StopReason::Terminate,
        () = heard!(ctrl_close) => StopReason::Terminate,
        () = heard!(ctrl_shutdown) => StopReason::Terminate,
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
            front.note_a_stop_signal();
            tear_down(front.shutdown(), LAST_TEARDOWN, shutdown_signal()).await;
            return Ok(exit_for(reason));
        }
    } {
        Ok(running) => running,
        Err(rmcp::service::ServerInitializeError::ConnectionClosed(_)) => {
            tracing::info!("stdin closed before the first request");
            if !tear_down(front.shutdown(), LAST_TEARDOWN, signal).await {
                front.note_a_stop_signal();
            }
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

    #[test]
    fn a_hangup_that_was_ignored_at_the_start_is_read_from_the_mask() {
        let status =
            |mask: &str| format!("Name:\townpg\nSigBlk:\t0000000000000001\nSigIgn:\t{mask}\n");
        assert!(mask_ignores_a_hangup(&status("0000000000001001")));
        assert!(!mask_ignores_a_hangup(&status("0000000000001000")));
        assert!(!mask_ignores_a_hangup(&status("not a mask")));
        assert!(!mask_ignores_a_hangup(""));
    }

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
