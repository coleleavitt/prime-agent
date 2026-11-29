//! The supervisor's tailnet TCP listener (TS #2517 `startTcpListener`):
//! resolve the port and bind host (fail closed), bind, and serve the
//! same JSONL protocol as the unix socket through the ordinary client
//! connection handler - the only difference is the trust mode.

use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;

use anyhow::{Context, Result};
use pa_types::daemon::DaemonErrorInfo;
use pa_types::sync::MutexExt;
use serde_json::Value;

use crate::protocol::response_failure;
use crate::supervisor::Supervisor;

/// What a connection may trust (TS #2517's transport-trust split).
#[derive(Debug, Clone)]
pub(crate) enum ClientTrust {
    /// The local unix socket: full supervisor identity in `daemon_hello`,
    /// no per-line auth (the socket file is already owner-restricted).
    Local,
    /// An untrusted TCP peer: banner-only `daemon_hello`, and every
    /// command line must carry the per-machine token (checked per line;
    /// a refused line answers with `tcp_auth_failed` and the socket
    /// closes).
    Remote { auth_token: String },
}

impl ClientTrust {
    /// The per-line auth token when the connection is untrusted.
    pub(crate) fn tcp_auth_token(&self) -> Option<&str> {
        match self {
            ClientTrust::Local => None,
            ClientTrust::Remote { auth_token } => Some(auth_token),
        }
    }
}

/// Backoff before retrying a TCP accept error (the unix loop's bound):
/// the mesh listener must not spin hot on a persistent error, and it must
/// not outlive the shutdown wake that ends it.
const TCP_ACCEPT_BACKOFF: Duration = Duration::from_secs(1);

impl Supervisor {
    /// Resolve, bind, and serve the optional tailnet TCP listener. No-op
    /// when no port resolves (CLI flag > env > settings; zero behavior
    /// change when unset). Binding failures (busy port, permissions, a
    /// missing tailnet address with no configured host) fail startup
    /// loudly instead of leaving a silently unreachable mesh daemon.
    ///
    /// # Errors
    ///
    /// Returns an error when the env-supplied port is invalid, no bind
    /// host resolves (fail closed - never a wildcard default), or the
    /// listener cannot bind (a busy port).
    pub(crate) async fn start_tcp_listener(self: &Arc<Self>) -> Result<()> {
        let env: std::collections::HashMap<String, String> = std::env::vars().collect();
        let settings = pa_core::settings::SettingsManager::create(
            std::env::current_dir().unwrap_or_default(),
            &self.options.agent_dir,
        );
        let port = crate::tcp::resolve_daemon_tcp_port(
            self.options.tcp_port,
            settings.get_daemon_port(),
            &env,
        )?;
        let Some(port) = port else {
            return Ok(());
        };
        let host = crate::tcp::resolve_daemon_tcp_listener_host_production(
            self.options.tcp_bind_host.as_deref(),
            settings.get_daemon_tcp_bind_host().as_deref(),
            &env,
        )
        .await?;
        if crate::tcp::is_wildcard_bind_host(&host.to_string()) {
            self.log_line(&format!(
                "Daemon TCP listener is binding every interface ({host}): the per-machine token and its commands travel in plaintext, so any on-path peer can capture them. Use the tailnet address unless this network is trusted."
            ));
        }
        let agent_dir = &self.options.agent_dir;
        let token = crate::tcp::load_or_create_daemon_tcp_token(agent_dir)
            .with_context(|| "the daemon TCP listener's per-machine token")?;
        let address = SocketAddr::new(host, port);
        let listener = tokio::net::TcpListener::bind(address)
            .await
            .with_context(|| format!("bind daemon TCP listener {address}"))?;
        let listener = Arc::new(listener);
        *self.tcp_listener.lock_or_recover() = Some(Arc::clone(&listener));
        self.log_line(&format!(
            "Prime Agent daemon TCP listener listening on {address} (token file: {}{})",
            token.token_path.display(),
            if token.created { " (created)" } else { "" }
        ));
        let supervisor = Arc::clone(self);
        tokio::spawn(async move {
            supervisor.serve_tcp(listener, token.token).await;
        });
        Ok(())
    }

    /// Serve accepted mesh peers until the shutdown gates fire. The
    /// connection count is capped (`DAEMON_TCP_MAX_CONNECTIONS`): an
    /// over-cap peer is refused immediately, so idle remote sockets
    /// cannot exhaust file descriptors. Each accepted socket runs the
    /// ordinary connection handler in the untrusted mode; when the stop
    /// pass (or the update exit) sets the accept-loop exit flag, the
    /// listener is taken out of the supervisor and dropped here, so the
    /// port is released with the daemon instead of surviving teardown
    /// into a successor's bind (TS #2517's fence review round).
    async fn serve_tcp(self: Arc<Self>, listener: Arc<tokio::net::TcpListener>, token: String) {
        let permits = Arc::new(tokio::sync::Semaphore::new(
            crate::tcp::DAEMON_TCP_MAX_CONNECTIONS,
        ));
        loop {
            let shutdown = self.shutdown_notify.notified();
            if self.accept_exit.load(Ordering::SeqCst) {
                break;
            }
            let accepted = tokio::select! {
                accepted = listener.accept() => accepted,
                // begin_shutdown / exit_for_update publish accept_exit and
                // notify: the wake ends the accept block immediately, and
                // the loop-top flag check falls the loop out (a spurious
                // wake with the flag down loops back).
                () = shutdown => continue,
            };
            if self.accept_exit.load(Ordering::SeqCst) {
                break;
            }
            let Ok((stream, _)) = accepted else {
                // The unix loop's error policy: a recoverable error retries
                // immediately (the next accept re-arms), a hard one cools
                // behind a bounded backoff, and the shutdown wake ends it.
                tokio::select! {
                    () = tokio::time::sleep(TCP_ACCEPT_BACKOFF) => {}
                    () = self.shutdown_notify.notified() => {}
                }
                continue;
            };
            // Over-cap connections are refused without a task: the mesh's
            // short-lived connections must not starve under an idle-peer
            // flood.
            let Ok(permit) = Arc::clone(&permits).try_acquire_owned() else {
                self.log_line("Refused TCP connection: connection cap reached");
                drop(stream);
                continue;
            };
            let supervisor = Arc::clone(&self);
            let reporter = Arc::clone(&self);
            let token = token.clone();
            tokio::spawn(async move {
                let _permit = permit;
                if let Err(error) = supervisor
                    .handle_client(Box::new(stream), ClientTrust::Remote { auth_token: token })
                    .await
                    && !reporter.shutting_down.load(Ordering::SeqCst)
                {
                    eprintln!("pa-daemon TCP client connection error: {error:#}");
                }
            });
        }
        // Release the port: take the listener out of the supervisor (the
        // accept loop holds the last Arc) and drop it.
        drop(listener);
        let held = self.tcp_listener.lock_or_recover().take();
        drop(held);
    }
}

/// Authorization for one untrusted TCP line (TS #2517
/// `authorizeDaemonTcpLine`): a missing or wrong token answers with a
/// correlatable `tcp_auth_failed` failure naming the refused command, and
/// the socket closes. Failures are logged and never propagate to the
/// listener.
pub(crate) fn tcp_refusal_lines(
    supervisor: &Supervisor,
    verdict: &crate::tcp::DaemonTcpAuthVerdict,
) -> Value {
    let command_name = verdict.command.as_deref().unwrap_or("tcp_auth");
    supervisor.log_line(&format!(
        "Refused TCP {} command ({})",
        command_name, verdict.reason
    ));
    crate::protocol::response_line(&response_failure(
        Some(&verdict.id),
        command_name,
        "TCP authentication failed",
        Some(DaemonErrorInfo::TcpAuthFailed),
    ))
}
