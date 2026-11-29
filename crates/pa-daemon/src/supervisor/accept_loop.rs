//! The supervisor's client accept loop: transient accept errors warn and retry — an
//! exit would orphan every hosted session. The policy mirrors Codex's control-socket
//! acceptor. Deliberate divergences: recoverable streaks take the same backoff, and
//! retries are bounded by [`GIVE_UP_AFTER`] (a broken listener must release the bind).

use std::io::ErrorKind;
use std::time::Duration;

use pa_types::platform::transport::{TransportListener, bind_transport};
use pa_types::sync::MutexExt;

use super::{Arc, Ordering, Result, Supervisor, anyhow};

/// How often the accept loop checks that the daemon's socket file still exists.
const SOCKET_WATCH_INTERVAL: Duration = Duration::from_secs(1);

/// The backoff before retrying a non-recoverable accept error (Codex
/// parity: the control-socket acceptor sleeps 1s between retries).
pub(super) const BACKOFF: Duration = Duration::from_secs(1);

/// Consecutive non-recoverable accept failures the loop survives before escalating the
/// error out of `run`: a deaf supervisor holding the bind singleton is worse than a
/// dead one. Any accepted connection resets the count.
pub(super) const GIVE_UP_AFTER: u32 = 60;

/// Consecutive recoverable accept errors after which the loop takes the same backoff,
/// so a stream of them cannot spin the loop hot or flood the log.
pub(super) const RECOVERABLE_STORM_AFTER: u32 = 8;

/// The 1s pause between retries, ended early by a shutdown wake: the loop may not
/// hold the daemon exit hostage to the full backoff.
async fn retry_backoff(supervisor: &Supervisor) {
    tokio::select! {
        () = tokio::time::sleep(BACKOFF) => {}
        () = supervisor.shutdown_notify.notified() => {}
    }
}

/// Serve clients until `begin_shutdown` completes its stop pass and sets the exit flag.
///
/// Owns the bound listener: every return path drops it, so the listener
/// is closed before the caller's exit cleanup runs (the TS graceful-
/// shutdown order - daemon-supervisor.ts:7436-7491 awaits the "daemon
/// server" close step, then runs the "daemon socket" cleanup step). A
/// live listener at the socket path after this returns can only be a
/// successor's, which is what makes the cleanup's liveness probe sound.
///
/// # Errors
///
/// Returns the transport's accept error once [`GIVE_UP_AFTER`] consecutive failures
/// exhaust the give-up budget; the caller exits, releasing the socket bind.
pub(super) async fn serve(
    supervisor: &Arc<Supervisor>,
    mut listener: Box<dyn TransportListener>,
) -> Result<()> {
    let mut consecutive_failures = 0u32;
    let mut recoverable_streak = 0u32;
    // A rebind that keeps failing (the runtime directory is gone) is retried every tick but
    // logged once per streak, so an hours-long outage does not flood the daemon log.
    let mut rebind_failing = false;
    let mut socket_watch = tokio::time::interval(SOCKET_WATCH_INTERVAL);
    socket_watch.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    loop {
        let shutdown = supervisor.shutdown_notify.notified();
        if supervisor.accept_exit.load(Ordering::SeqCst) {
            break;
        }
        let stream = tokio::select! {
            accepted = listener.accept() => match accepted {
                Ok(accepted) => accepted,
                Err(error) => {
                    if supervisor.shutting_down.load(Ordering::SeqCst) {
                        continue;
                    }
                    if matches!(
                        error.kind(),
                        ErrorKind::ConnectionAborted
                            | ErrorKind::ConnectionReset
                            | ErrorKind::Interrupted
                    ) {
                        supervisor.log_line(&format!(
                            "supervisor accept error (recoverable), retrying: {error}"
                        ));
                        recoverable_streak += 1;
                        if recoverable_streak >= RECOVERABLE_STORM_AFTER {
                            retry_backoff(supervisor).await;
                            recoverable_streak = 0;
                        }
                        continue;
                    }
                    // The hard error's own backoff cools the storm
                    // streak too, like any other wait.
                    recoverable_streak = 0;
                    consecutive_failures += 1;
                    if consecutive_failures >= GIVE_UP_AFTER {
                        supervisor.log_line(&format!(
                            "supervisor accept failed {GIVE_UP_AFTER} times in a row, giving up: {error}"
                        ));
                        return Err(anyhow!("supervisor accept: {error}"));
                    }
                    supervisor.log_line(&format!(
                        "supervisor accept error {consecutive_failures}/{GIVE_UP_AFTER}, retrying: {error}"
                    ));
                    retry_backoff(supervisor).await;
                    continue;
                }
            },
            // begin_shutdown fired: loop back and fall out of the loop.
            () = shutdown => continue,
            // A socket file that something outside the product removed (a /tmp wipe)
            // leaves the daemon listening on an unlinked inode: no client can connect,
            // and the roster, the workers' registrations and every `--resume` fail until
            // the daemon is restarted. Only an ABSENT path this supervisor bound is bound
            // again; a file that is present, even a successor's, is never replaced.
            _ = socket_watch.tick() => {
                let path = &supervisor.options.socket_path;
                let bound = supervisor.bound_socket_identity.lock_or_recover().is_some();
                let vanished = cfg!(unix)
                    && bound
                    && matches!(
                        std::fs::symlink_metadata(path),
                        Err(error) if error.kind() == ErrorKind::NotFound
                    );
                if vanished {
                    if let Some(parent) = path.parent()
                        && let Err(error) = crate::paths::ensure_dir(parent)
                        && !rebind_failing
                    {
                        supervisor.log_line(&format!(
                            "daemon socket directory {} could not be recreated: {error:#}",
                            parent.display()
                        ));
                    }
                    match bind_transport(path).await {
                        Ok(rebound) => {
                            listener = rebound;
                            rebind_failing = false;
                            *supervisor.bound_socket_identity.lock_or_recover() =
                                crate::socket::socket_identity(path);
                            crate::socket::restrict_socket_path(path);
                            supervisor.log_line(&format!(
                                "daemon socket {} vanished; bound it again",
                                path.display()
                            ));
                        }
                        Err(error) => {
                            if !rebind_failing {
                                supervisor.log_line(&format!(
                                    "daemon socket {} vanished and the rebind failed (retrying every {}s): {error:#}",
                                    path.display(),
                                    SOCKET_WATCH_INTERVAL.as_secs()
                                ));
                            }
                            rebind_failing = true;
                        }
                    }
                }
                continue;
            }
        };
        consecutive_failures = 0;
        recoverable_streak = 0;
        let supervisor = Arc::clone(supervisor);
        tokio::spawn(async move {
            if let Err(error) = supervisor
                .handle_client(stream, crate::supervisor::ClientTrust::Local)
                .await
            {
                eprintln!("pa-daemon client connection error: {error:#}");
            }
        });
    }
    Ok(())
}
