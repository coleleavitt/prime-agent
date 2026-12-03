//! Write-through: keeps the database current as sessions append to their
//! files, off the append path.
//!
//! pa-core tells the installed observer the path after each durable write; a
//! background thread coalesces the paths and syncs each file. The JSONL
//! file stays the source of truth, so a lost or failed sync costs nothing:
//! the next one (or a backfill) reads from where the database stopped.

use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::mpsc;
use std::time::{Duration, Instant};

use crate::SessionDb;

/// Set to a non-empty value to keep the database out of the append path.
pub const DISABLE_ENV: &str = "PRIME_AGENT_DISABLE_SESSION_DB";

const DEBOUNCE: Duration = Duration::from_millis(400);
const MAX_WAIT: Duration = Duration::from_secs(2);
const MAX_BATCH: usize = 256;

/// Installs the observer for `agent_dir`'s database. Does no I/O: the thread
/// opens the database for the first path it is sent. Returns `false` when
/// switched off or an observer is already installed.
pub fn install(agent_dir: PathBuf) -> bool {
    if std::env::var_os(DISABLE_ENV).is_some_and(|value| !value.is_empty()) {
        return false;
    }
    let (sender, receiver) = mpsc::channel::<PathBuf>();
    let installed = pa_core::session::persist_observer::install(Box::new(move |path| {
        // A closed channel means the worker died; the file stays authoritative.
        let _ = sender.send(path.to_path_buf());
    }));
    if installed {
        let spawned = std::thread::Builder::new()
            .name("pa-session-db".to_owned())
            .spawn(move || run(&agent_dir, &receiver));
        if let Err(error) = spawned {
            tracing::warn!(%error, "session database writer did not start");
        }
    }
    installed
}

fn run(agent_dir: &std::path::Path, receiver: &mpsc::Receiver<PathBuf>) {
    let mut caught_up = false;
    while let Ok(first) = receiver.recv() {
        let started = Instant::now();
        let mut pending = HashSet::from([first]);
        while pending.len() < MAX_BATCH {
            let Some(left) = MAX_WAIT.checked_sub(started.elapsed()) else {
                break;
            };
            match receiver.recv_timeout(DEBOUNCE.min(left)) {
                Ok(path) => {
                    pending.insert(path);
                }
                Err(_) => break,
            }
        }
        let db = match SessionDb::open(agent_dir) {
            Ok(db) => db,
            Err(error) => {
                tracing::warn!(error = %format!("{error:#}"), "session database unavailable");
                continue;
            }
        };
        if !caught_up {
            caught_up = true;
            // Once per process, files the database has not seen (or that other
            // writers appended to) catch up too; unchanged files cost one stat.
            if let Some(dir) = pending.iter().next().and_then(|path| path.parent()) {
                match db.backfill(dir, |_, _| {}) {
                    Ok(report) if !report.errors.is_empty() => {
                        tracing::warn!(errors = report.errors.len(), "session backfill had errors");
                    }
                    Ok(_) => {}
                    Err(error) => {
                        tracing::warn!(error = %format!("{error:#}"), "session backfill failed");
                    }
                }
            }
        }
        for path in pending {
            if let Err(error) = db.sync_file(&path) {
                tracing::warn!(path = %path.display(), error = %format!("{error:#}"), "session sync failed");
            }
        }
    }
}
