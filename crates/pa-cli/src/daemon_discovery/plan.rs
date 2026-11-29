//! Pure action planners for the discovery commands: no side effects,
//! unit-tested in isolation from the executors.

use std::collections::HashMap;

use super::{DaemonInfo, DaemonStatus};

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ReapActionKind {
    RemoveFile,
    Kill,
    Shutdown,
    Skip,
}

#[derive(Debug, Clone)]
pub(crate) struct ReapAction {
    pub kind: ReapActionKind,
    pub daemon: DaemonInfo,
    pub reason: Option<String>,
}

/// What `doctor --fix` may do with each discovered daemon (pure). Only
/// clearly-safe targets are touched: orphaned socket files, and
/// reachable idle daemons on non-default sockets. The default daemon,
/// and any daemon with live sessions, are never touched.
pub(crate) fn plan_reap(daemons: &[DaemonInfo], force: bool) -> Vec<ReapAction> {
    let mut pid_counts: HashMap<u32, usize> = HashMap::new();
    for daemon in daemons {
        if let Some(pid) = daemon.pid {
            *pid_counts.entry(pid).or_default() += 1;
        }
    }
    daemons
        .iter()
        .map(|daemon| {
            // An orphan socket file has no owning process, so removing it is safe even
            // on the default path (a stale daemon.sock left by a crash).
            if daemon.status == DaemonStatus::OrphanFile {
                return ReapAction {
                    kind: ReapActionKind::RemoveFile,
                    daemon: daemon.clone(),
                    reason: None,
                };
            }
            if daemon.is_default {
                return ReapAction {
                    kind: ReapActionKind::Skip,
                    daemon: daemon.clone(),
                    reason: Some("default background service".to_string()),
                };
            }
            if daemon.status == DaemonStatus::Unreachable {
                if !force || daemon.pid.is_none() {
                    return ReapAction {
                        kind: ReapActionKind::Skip,
                        daemon: daemon.clone(),
                        reason: Some(
                            r#"unreachable; use "prime-agent shutdown --force" to stop it"#
                                .to_string(),
                        ),
                    };
                }
                let pid = daemon.pid.unwrap();
                if pid_counts.get(&pid).copied().unwrap_or(0) > 1 {
                    return ReapAction {
                        kind: ReapActionKind::Skip,
                        daemon: daemon.clone(),
                        reason: Some(format!(
                            "unreachable; pid {pid} also backs another daemon, not killing"
                        )),
                    };
                }
                return ReapAction {
                    kind: ReapActionKind::Kill,
                    daemon: daemon.clone(),
                    reason: None,
                };
            }
            if daemon.session_count != Some(0) {
                let count = match daemon.session_count {
                    Some(count) => count.to_string(),
                    None => "unknown".to_string(),
                };
                return ReapAction {
                    kind: ReapActionKind::Skip,
                    daemon: daemon.clone(),
                    reason: Some(format!("has {count} session(s)")),
                };
            }
            ReapAction {
                kind: ReapActionKind::Shutdown,
                daemon: daemon.clone(),
                reason: None,
            }
        })
        .collect()
}

/// What `shutdown` does with each discovered daemon (pure): orphan files go,
/// unreachable ones only with `force`, reachable ones are asked to stop.
pub(crate) fn plan_shutdown_all(daemons: &[DaemonInfo], force: bool) -> Vec<ReapAction> {
    daemons
        .iter()
        .map(|daemon| {
            if daemon.status == DaemonStatus::OrphanFile {
                return ReapAction {
                    kind: ReapActionKind::RemoveFile,
                    daemon: daemon.clone(),
                    reason: None,
                };
            }
            if daemon.status == DaemonStatus::Unreachable {
                if daemon.pid.is_none() {
                    return if force || !daemon.has_tracked_workers.unwrap_or(false) {
                        ReapAction {
                            kind: ReapActionKind::RemoveFile,
                            daemon: daemon.clone(),
                            reason: None,
                        }
                    } else {
                        ReapAction {
                            kind: ReapActionKind::Skip,
                            daemon: daemon.clone(),
                            reason: Some(
                                "has unreachable workers; use --force to kill".to_string(),
                            ),
                        }
                    };
                }
                return if force {
                    ReapAction {
                        kind: ReapActionKind::Kill,
                        daemon: daemon.clone(),
                        reason: None,
                    }
                } else {
                    ReapAction {
                        kind: ReapActionKind::Skip,
                        daemon: daemon.clone(),
                        reason: Some("unreachable; use --force to kill".to_string()),
                    }
                };
            }
            ReapAction {
                kind: ReapActionKind::Shutdown,
                daemon: daemon.clone(),
                reason: None,
            }
        })
        .collect()
}

/// The confirmation decision for `shutdown`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ShutdownConfirmationPlan {
    None,
    Prompt,
    JsonError,
    TtyError,
}

pub(crate) fn plan_shutdown_confirmation(
    daemon_count: usize,
    json: bool,
    force: bool,
    stdin_is_tty: bool,
) -> ShutdownConfirmationPlan {
    if daemon_count == 0 || force {
        return ShutdownConfirmationPlan::None;
    }
    if json {
        return ShutdownConfirmationPlan::JsonError;
    }
    if stdin_is_tty {
        ShutdownConfirmationPlan::Prompt
    } else {
        ShutdownConfirmationPlan::TtyError
    }
}
