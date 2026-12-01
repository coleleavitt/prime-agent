//! The routines ticker: once a minute, when a routine is due
//! ([`pa_core::routines`]), start `prime-agent routines run-due` as its own
//! process, so a long routine never holds the daemon. The runner's lock
//! keeps two passes from running the same routine.

use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;

use pa_core::routines::{RoutineBook, now_ms};

use crate::supervisor::Supervisor;

const TICK: Duration = Duration::from_secs(60);

/// This binary's path; a binary replaced under the running daemon reads
/// back with a ` (deleted)` suffix, and the new one sits at the same path.
fn executable() -> Option<std::path::PathBuf> {
    let exe = std::env::current_exe().ok()?;
    let text = exe.to_string_lossy();
    Some(match text.strip_suffix(" (deleted)") {
        Some(path) => std::path::PathBuf::from(path),
        None => exe,
    })
}

/// Start the ticker for `supervisor`'s agent directory.
pub(crate) fn spawn(supervisor: Arc<Supervisor>) {
    tokio::spawn(async move {
        let mut tick = tokio::time::interval(TICK);
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            tick.tick().await;
            if supervisor.shutting_down.load(Ordering::SeqCst) {
                break;
            }
            let agent_dir = supervisor.options.agent_dir.clone();
            let due = tokio::task::spawn_blocking(move || {
                RoutineBook::load(&agent_dir).any_due(now_ms())
            })
            .await
            .unwrap_or(false);
            if !due {
                continue;
            }
            let Some(exe) = executable() else {
                continue;
            };
            match tokio::process::Command::new(&exe)
                .arg("routines")
                .arg("run-due")
                .stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .spawn()
            {
                Ok(mut child) => {
                    supervisor.log_line("routines: a routine is due; started `routines run-due`");
                    tokio::spawn(async move {
                        let _ = child.wait().await;
                    });
                }
                Err(error) => {
                    supervisor.log_line(&format!("routines: could not start run-due: {error}"));
                }
            }
        }
    });
}
