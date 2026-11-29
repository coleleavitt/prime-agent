//! Session archiving: retired sessions MOVE (never delete) to
//! `<agent-dir>/sessions-archive` under two settings rules — age and count
//! (oldest first). Protected sessions (resident workers, active scheduled jobs)
//! are counted but never archived; restore moves a session back before its
//! worker spawns, so every selector still finds it.

use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use anyhow::{Context, Result};
use pa_core::settings::SessionArchivePolicy;

use crate::lease::canonical_session_path;
use crate::session_store::session_file_name;

/// Archive directory name under the agent dir.
pub const ARCHIVE_DIR_NAME: &str = "sessions-archive";

/// The archive location for one agent dir.
pub fn archive_dir(agent_dir: &Path) -> PathBuf {
    agent_dir.join(ARCHIVE_DIR_NAME)
}

/// One sessions-dir file the policy evaluates.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SweepCandidate {
    pub path: PathBuf,
    pub session_id: String,
    pub modified: SystemTime,
    /// Resident or scheduled-work-protected: never archived, but counted
    /// toward the count cap.
    pub protected: bool,
}

/// Sessions the policy retires, oldest first (the order they archive).
pub fn plan_archive<'a>(
    candidates: &'a [SweepCandidate],
    policy: &SessionArchivePolicy,
    now: SystemTime,
) -> Vec<&'a SweepCandidate> {
    let max_age = policy
        .max_age_days
        .map(|days| Duration::from_secs(days * 24 * 60 * 60));
    let mut doomed: Vec<&SweepCandidate> = Vec::new();
    for candidate in candidates {
        if candidate.protected {
            continue;
        }
        if let (Some(max_age), Ok(age)) = (max_age, now.duration_since(candidate.modified)) {
            // The boundary is inclusive: a session is archival the moment it
            // reaches the age threshold.
            if age >= max_age {
                doomed.push(candidate);
            }
        }
    }
    if let Some(max_sessions) = policy.max_sessions
        && candidates.len() > max_sessions
    {
        // Keep the newest `max_sessions` files by mtime (ties by path
        // for determinism); everything older archives unless protected.
        let mut ranked: Vec<&SweepCandidate> = candidates.iter().collect();
        ranked.sort_by(|left, right| {
            right
                .modified
                .cmp(&left.modified)
                .then_with(|| left.path.cmp(&right.path))
        });
        doomed.extend(ranked[max_sessions..].iter().filter(|c| !c.protected));
    }
    doomed.sort_by(|left, right| {
        left.modified
            .cmp(&right.modified)
            .then_with(|| left.path.cmp(&right.path))
    });
    doomed.dedup_by_key(|candidate| candidate.path.clone());
    doomed
}

/// One sweep over the sessions directory: collect, plan, move the doomed files
/// into the archive. Idempotent; a move failure skips that file.
pub fn sweep_sessions(
    sessions_dir: &Path,
    archive_dir: &Path,
    protected: &HashSet<PathBuf>,
    policy: &SessionArchivePolicy,
    now: SystemTime,
) -> Result<Vec<String>> {
    if policy.max_age_days.is_none() && policy.max_sessions.is_none() {
        return Ok(Vec::new());
    }
    let candidates = collect_candidates(sessions_dir, protected)?;
    let doomed = plan_archive(&candidates, policy, now);
    if doomed.is_empty() {
        return Ok(Vec::new());
    }
    fs::create_dir_all(archive_dir)
        .with_context(|| format!("create archive dir {}", archive_dir.display()))?;
    let mut archived = Vec::new();
    for candidate in doomed {
        let destination = archive_dir.join(session_file_name(&candidate.session_id));
        if destination.exists() {
            // A same-id file already archived: leave the live file alone
            // rather than clobber history (this guards a corrupted archive).
            continue;
        }
        match move_file(&candidate.path, &destination) {
            Ok(()) => archived.push(candidate.session_id.clone()),
            Err(error) => {
                // A failed move leaves the session in place; the sweep retries on its next
                // pass.
                eprintln!(
                    "session archive: could not move {}: {error:#}",
                    candidate.path.display()
                );
            }
        }
    }
    Ok(archived)
}

/// Rename with a copy+delete fallback (rename fails across filesystems).
fn move_file(source: &Path, destination: &Path) -> Result<()> {
    if let Ok(()) = fs::rename(source, destination) {
        Ok(())
    } else {
        fs::copy(source, destination)
            .with_context(|| format!("copy {} -> {}", source.display(), destination.display()))?;
        fs::remove_file(source).with_context(|| format!("remove {}", source.display()))?;
        Ok(())
    }
}

/// One candidate per valid session file directly under the sessions dir
/// (the archive layout never nests; subdirectories are not sessions).
fn collect_candidates(
    sessions_dir: &Path,
    protected: &HashSet<PathBuf>,
) -> Result<Vec<SweepCandidate>> {
    let Ok(read) = fs::read_dir(sessions_dir) else {
        return Ok(Vec::new());
    };
    let mut candidates = Vec::new();
    for entry in read.flatten() {
        let path = entry.path();
        if path.extension().and_then(|e| e.to_str()) != Some("jsonl") {
            continue;
        }
        let Some(modified) = fs::metadata(&path).and_then(|m| m.modified()).ok() else {
            continue;
        };
        // A session file is a valid first-line `session` header with an id.
        let Some(header) = crate::session_store::read_session_header(&path) else {
            continue;
        };
        candidates.push(SweepCandidate {
            protected: protected.contains(&canonical_session_path(&path)),
            session_id: header.id,
            path,
            modified,
        });
    }
    Ok(candidates)
}

// Supervisor sweep seam

/// Sweep cadence: a boot sweep, then a periodic re-sweep.
const SWEEP_INTERVAL: Duration = Duration::from_mins(5);
/// The periodic loop sleeps in chunks so a shutdown exits promptly.
const SWEEP_SLEEP_CHUNK: Duration = Duration::from_secs(5);

/// The daemon's archive-sweep loop: one sweep at boot, then every
/// [`SWEEP_INTERVAL`]. Failures log and retry (never take the daemon down).
pub(crate) async fn archive_sweep_loop(supervisor: &std::sync::Arc<crate::supervisor::Supervisor>) {
    loop {
        match run_archive_sweep(supervisor).await {
            Ok(()) => {}
            Err(error) => {
                supervisor.log_line(&format!("session archive sweep failed: {error:#}"));
            }
        }
        let mut remaining = SWEEP_INTERVAL;
        while remaining > Duration::ZERO {
            if supervisor.is_shutting_down() {
                return;
            }
            let chunk = remaining.min(SWEEP_SLEEP_CHUNK);
            tokio::time::sleep(chunk).await;
            remaining -= chunk;
        }
    }
}

/// The canonical session paths no housekeeping sweep may touch: every resident worker's
/// session, and every active scheduled job's target (a wake target must never move).
pub(crate) async fn protected_session_paths(
    supervisor: &std::sync::Arc<crate::supervisor::Supervisor>,
) -> HashSet<PathBuf> {
    let mut protected = HashSet::new();
    for resident in supervisor.registry.list().await {
        let descriptor = resident.descriptor.lock().await;
        if let Some(session_file) = &descriptor.session_file {
            protected.insert(canonical_session_path(Path::new(session_file)));
        }
    }
    for job in crate::update_roster::scan_scheduled_jobs(&supervisor.options.agent_dir) {
        if job.status == pa_core::cron::JobStatus::Active && !job.session_file.is_empty() {
            protected.insert(canonical_session_path(Path::new(&job.session_file)));
        }
    }
    protected
}

/// One sweep: resolve the policy from the current settings, collect the
/// protected paths, and move the retired sessions into the archive.
pub(crate) async fn run_archive_sweep(
    supervisor: &std::sync::Arc<crate::supervisor::Supervisor>,
) -> Result<()> {
    let agent_dir = supervisor.options.agent_dir.clone();
    let settings = pa_core::settings::SettingsManager::create(
        std::env::current_dir().unwrap_or_default(),
        &agent_dir,
    );
    let policy = settings.get_session_archive_policy();
    let sessions_dir = crate::paths::sessions_dir(&agent_dir)?;
    let protected = protected_session_paths(supervisor).await;
    let archived = sweep_sessions(
        &sessions_dir,
        &archive_dir(&agent_dir),
        &protected,
        &policy,
        SystemTime::now(),
    )?;
    if !archived.is_empty() {
        supervisor.log_line(&format!(
            "archived {} session(s) into {}",
            archived.len(),
            archive_dir(&agent_dir).display()
        ));
        supervisor.note_sessions_archived(archived.len());
    }
    Ok(())
}
