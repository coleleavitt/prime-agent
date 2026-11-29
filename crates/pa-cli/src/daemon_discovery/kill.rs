//! Process-kill primitives: every signal is identity-gated by the process start
//! id so a recycled pid can never be mistaken for the process discovery saw.

use std::path::Path;

use pa_core::platform::process::{Signal, kill_pid};
use pa_types::platform::process::{is_process_alive, process_start_id};

use super::{DaemonStateRoot, DiscoveredDaemonProcess, evaluate_shutdown_quiet_period};

/// How long the residual sweep may run before it declares the listener
/// set stuck.
const SHUTDOWN_CONVERGENCE_TIMEOUT_MS: u128 = 10_000;

/// Verified force-kill, hardened: SIGTERM, a 1s grace, then SIGKILL, then a
/// poll loop (25ms slices, 1s deadline) reporting the kill only once the
/// process is confirmed gone (zombies count as dead — [`is_process_alive`]).
/// Deliberate TS divergence (TS fires SIGKILL and returns without verifying):
/// a stop path must not claim a stop a D-state process never performed.
pub(super) fn force_kill_daemon(pid: u32) -> bool {
    kill_daemon(pid);
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(1);
    while std::time::Instant::now() < deadline {
        if !is_alive(pid) {
            return true;
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    let _ = kill_pid(pid as i32, Signal::Kill);
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(1);
    loop {
        if !is_alive(pid) {
            return true;
        }
        if std::time::Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(std::time::Duration::from_millis(25));
    }
}

pub(super) fn kill_daemon(pid: u32) {
    if pid > 0 {
        let _ = kill_pid(pid as i32, Signal::Term);
    }
}

pub(super) fn is_alive(pid: u32) -> bool {
    is_process_alive(pid).unwrap_or(false)
}

/// Remove a socket file if present; false when the unlink fails.
pub(super) fn remove_socket_file(socket_path: &Path) -> bool {
    match std::fs::remove_file(socket_path) {
        Ok(()) => true,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => true,
        Err(_) => false,
    }
}

/// Stop every worker tracked for one supervisor socket and clean up its records.
/// Returns the failure reasons. Workers are read from the given agent dir.
pub(super) fn force_stop_tracked_workers(
    supervisor_socket_path: &Path,
    agent_dir: &Path,
    assert: &dyn Fn() -> anyhow::Result<()>,
) -> anyhow::Result<Vec<String>> {
    let mut failures = Vec::new();
    for worker in super::find_all_tracked_workers(agent_dir) {
        if worker.supervisor_socket_path != supervisor_socket_path {
            continue;
        }
        // The stop window must still be ours at every worker stop (TS
        // `forceStopTrackedWorkers` threads `assertAdmission` through the
        // same loop).
        assert()?;
        if !stop_tracked_process(worker.pid, worker.process_start_id.as_deref()) {
            failures.push(format!("could not safely stop worker (pid {})", worker.pid));
            continue;
        }
        let _ = remove_socket_file(&worker.worker_socket_path);
        let _ = std::fs::remove_file(&worker.descriptor_path);
        let _ = std::fs::remove_file(&worker.recovery_journal_path);
    }
    Ok(failures)
}

/// Identity-gated stop: SIGTERM the worker (it exits keeping its resume entry),
/// then SIGKILL if it hangs. The start-id gate defeats pid reuse.
pub(super) fn stop_tracked_process(pid: u32, expected_start_id: Option<&str>) -> bool {
    if !is_alive(pid) {
        return true;
    }
    if let Some(expected) = expected_start_id
        && process_start_id(pid).as_deref() != Some(expected)
    {
        return false;
    }
    let _ = kill_pid(pid as i32, Signal::Term);
    let deadline = std::time::Instant::now() + std::time::Duration::from_millis(500);
    while is_alive(pid) && std::time::Instant::now() < deadline {
        std::thread::sleep(std::time::Duration::from_millis(25));
    }
    if !is_alive(pid) {
        return true;
    }
    if let Some(expected) = expected_start_id
        && process_start_id(pid).as_deref() != Some(expected)
    {
        return false;
    }
    let _ = kill_pid(pid as i32, Signal::Kill);
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(1);
    while is_alive(pid) && std::time::Instant::now() < deadline {
        std::thread::sleep(std::time::Duration::from_millis(25));
    }
    !is_alive(pid)
}

/// The `--force` residual sweep: kill whatever product listeners remain in
/// the invocation's state root until the set quiets down or proves stuck;
/// report the survivors as failures. The sweep re-scans with the same root,
/// so daemons in any other root — or on the never-touch list — are never
/// candidates, and worker sockets never appear in the census (a supervisor's
/// workers stop through their tracked descriptors; deliberate TS divergence:
/// TS's sweep killed worker listeners too).
pub(super) fn terminate_verified_residuals(
    root: &DaemonStateRoot,
    stopped: &mut Vec<(String, String)>,
    failed: &mut Vec<(String, String)>,
    handled_pids: &std::collections::HashSet<u32>,
    assert: &dyn Fn() -> anyhow::Result<()>,
) -> anyhow::Result<()> {
    let started = std::time::Instant::now();
    let mut previous_signature: Option<String> = None;
    let mut quiet_since: Option<u128> = None;
    loop {
        let listeners = super::scan_listening_daemons(root);
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |elapsed| elapsed.as_millis());
        if listeners.is_empty() {
            previous_signature = None;
            quiet_since = quiet_since.or(Some(now));
            if evaluate_shutdown_quiet_period(now, quiet_since) {
                return Ok(());
            }
            std::thread::sleep(std::time::Duration::from_millis(100));
            continue;
        }
        quiet_since = None;
        let signature = listener_signature(&listeners);
        if started.elapsed().as_millis() >= SHUTDOWN_CONVERGENCE_TIMEOUT_MS {
            record_residuals(&listeners, failed, "kept respawning during shutdown");
            return Ok(());
        }
        if previous_signature.as_deref() == Some(signature.as_str()) {
            record_residuals(&listeners, failed, "remained after shutdown");
            return Ok(());
        }
        previous_signature = Some(signature);
        let mut seen_pids: std::collections::HashSet<u32> = std::collections::HashSet::new();
        for listener in &listeners {
            if !seen_pids.insert(listener.pid) {
                continue;
            }
            // The stop window must still be ours at every residual kill
            // (TS `terminateVerifiedResiduals` threads `assertAdmission`
            // into the listener termination).
            assert()?;
            let already_reported = handled_pids.contains(&listener.pid);
            if terminate_verified_listener(listener) && !already_reported {
                stopped.push((
                    listener.socket_path.display().to_string(),
                    format!("stopped residual daemon process (pid {})", listener.pid),
                ));
            }
        }
    }
}

pub(super) fn record_residuals(
    listeners: &[DiscoveredDaemonProcess],
    failed: &mut Vec<(String, String)>,
    reason: &str,
) {
    for listener in listeners {
        let identity = process_start_id(listener.pid).map_or_else(
            || format!("pid {}, process identity unavailable", listener.pid),
            |start_id| format!("pid {}, start {start_id}", listener.pid),
        );
        failed.push((
            listener.socket_path.display().to_string(),
            format!("daemon {reason} ({identity})"),
        ));
    }
}

/// Kill one verified listener: the start-id gate must still name the
/// same process before and after the signal.
pub(super) fn terminate_verified_listener(listener: &DiscoveredDaemonProcess) -> bool {
    let Some(start_id) = process_start_id(listener.pid) else {
        return false;
    };
    if process_start_id(listener.pid).as_deref() != Some(start_id.as_str()) {
        return false;
    }
    let _ = kill_pid(listener.pid as i32, Signal::Term);
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(1);
    while process_start_id(listener.pid).as_deref() == Some(start_id.as_str())
        && std::time::Instant::now() < deadline
    {
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    if process_start_id(listener.pid).as_deref() == Some(start_id.as_str()) {
        let _ = kill_pid(listener.pid as i32, Signal::Kill);
        // Verified death (the same hardening as `force_kill_daemon`): a single
        // post-SIGKILL check races a slow teardown, so poll the identity.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(1);
        while process_start_id(listener.pid).as_deref() == Some(start_id.as_str())
            && std::time::Instant::now() < deadline
        {
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
    }
    process_start_id(listener.pid).as_deref() != Some(start_id.as_str())
}

pub(super) fn listener_signature(listeners: &[DiscoveredDaemonProcess]) -> String {
    let mut parts: Vec<String> = listeners
        .iter()
        .map(|listener| {
            format!(
                "{}:{}:{}",
                listener.pid,
                process_start_id(listener.pid).unwrap_or_else(|| "unknown".to_string()),
                listener.socket_path.display()
            )
        })
        .collect();
    parts.sort();
    parts.join("\n")
}
