//! The stale-worktree sweep (Claude Code's `cleanupStaleAgentWorktrees`).
//!
//! Only worktrees whose name the agent generated for a child (`agent-<8
//! hex>`, [`is_agent_name`]) are ever swept: a worktree a person named or
//! entered stays until a person removes it. Each one is removed only when
//! every check passes, in this order, and the first failing check keeps it
//! with a logged reason:
//!
//! 1. it is not the worktree the caller works in;
//! 2. git lists it as a worktree of this repository;
//! 3. its directory is older than the cutoff (default
//!    [`DEFAULT_MAX_AGE_DAYS`], Claude Code's `cleanupPeriodDays`);
//! 4. no lock of another tool or person is on it, and a prime-agent lock's
//!    owner process is gone;
//! 5. no live process works inside it (Linux; elsewhere it is kept, since
//!    that cannot be checked);
//! 6. it has no uncommitted files and no commits beyond its base.
//!
//! The removal itself is [`super::remove`] without `discard`, so the clean
//! check runs once more at the moment of removal.

use std::fmt;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use super::owner::{self, LockState, Owner};
use super::{RemoveOutcome, WorktreeChanges, WorktreeError};

/// The age past which an idle agent worktree is swept, in days.
pub const DEFAULT_MAX_AGE_DAYS: u64 = 30;
/// Turns the background sweep off (`1`).
pub const DISABLE_ENV: &str = "PRIME_AGENT_DISABLE_WORKTREE_SWEEP";
/// Overrides [`DEFAULT_MAX_AGE_DAYS`] for the background sweep.
pub const MAX_AGE_ENV: &str = "PRIME_AGENT_WORKTREE_SWEEP_DAYS";

/// Whether a worktree name is one the agent generated for a child
/// (`agent-` and eight lowercase hex digits).
#[must_use]
pub fn is_agent_name(name: &str) -> bool {
    name.strip_prefix("agent-").is_some_and(|hex| {
        hex.len() == 8
            && hex
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    })
}

/// How to sweep.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SweepOptions {
    /// A worktree whose directory changed more recently than this is kept.
    pub max_age: Duration,
    /// Decide and report, but remove nothing.
    pub dry_run: bool,
    /// The caller's own worktree, never swept.
    pub current: Option<PathBuf>,
}

impl Default for SweepOptions {
    fn default() -> Self {
        Self {
            max_age: Duration::from_secs(DEFAULT_MAX_AGE_DAYS * 24 * 60 * 60),
            dry_run: false,
            current: None,
        }
    }
}

/// Why a worktree stayed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum KeepReason {
    Current,
    NotRegistered,
    Recent,
    LockedByOther(String),
    OwnerAlive(Owner),
    InUse(Vec<u32>),
    InUseUnknown,
    HasWork(WorktreeChanges),
    Unreadable(String),
}

impl fmt::Display for KeepReason {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Current => f.write_str("it is the current session's worktree"),
            Self::NotRegistered => {
                f.write_str("git does not list it as a worktree of this repository")
            }
            Self::Recent => f.write_str("it changed within the cutoff"),
            Self::LockedByOther(reason) if reason.is_empty() => {
                f.write_str("it is locked by another tool or a person")
            }
            Self::LockedByOther(reason) => {
                write!(f, "it is locked by another tool or a person ({reason})")
            }
            Self::OwnerAlive(owner) => {
                write!(f, "the process that made it still runs (pid {})", owner.pid)
            }
            Self::InUse(pids) => write!(f, "a live process works inside it (pid {pids:?})"),
            Self::InUseUnknown => {
                f.write_str("whether a process works inside it cannot be checked here")
            }
            Self::HasWork(changes) => write!(f, "it has {}", changes.describe(None)),
            Self::Unreadable(why) => write!(f, "its state could not be read: {why}"),
        }
    }
}

/// What the sweep did with one worktree.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SweepVerdict {
    Removed {
        branch_deleted: bool,
    },
    /// A dry run's "would remove".
    WouldRemove,
    Kept(KeepReason),
}

/// One agent worktree the sweep looked at.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SweepEntry {
    pub path: PathBuf,
    pub verdict: SweepVerdict,
}

/// Sweep the agent worktrees of the repository at `repo_root` (its
/// `.prime/worktrees/`). Blocking: runs git. Every decision is logged.
#[must_use]
pub fn sweep(repo_root: &Path, options: &SweepOptions, now: SystemTime) -> Vec<SweepEntry> {
    let dir = super::worktrees_dir(repo_root);
    let Ok(entries) = std::fs::read_dir(&dir) else {
        return Vec::new();
    };
    let mut names: Vec<String> = entries
        .flatten()
        .filter(|entry| entry.file_type().is_ok_and(|kind| kind.is_dir()))
        .filter_map(|entry| entry.file_name().to_str().map(str::to_string))
        .filter(|name| is_agent_name(name))
        .collect();
    names.sort();
    let current = options
        .current
        .as_deref()
        .and_then(|path| std::fs::canonicalize(path).ok());
    let mut report = Vec::with_capacity(names.len());
    for name in names {
        let path = dir.join(&name);
        let verdict = match decide(repo_root, &name, &path, current.as_deref(), options, now) {
            Err(reason) => SweepVerdict::Kept(reason),
            Ok(_) if options.dry_run => SweepVerdict::WouldRemove,
            Ok(worktree) => match super::remove(&worktree, false, None) {
                Ok(RemoveOutcome::Removed { branch_deleted }) => {
                    SweepVerdict::Removed { branch_deleted }
                }
                Ok(RemoveOutcome::Kept(changes)) => {
                    SweepVerdict::Kept(KeepReason::HasWork(changes))
                }
                Err(error) => SweepVerdict::Kept(KeepReason::Unreadable(error.to_string())),
            },
        };
        match &verdict {
            SweepVerdict::Removed { branch_deleted } => tracing::info!(
                path = %path.display(),
                branch_deleted,
                "worktree sweep: removed a stale agent worktree"
            ),
            SweepVerdict::WouldRemove => {
                tracing::info!(path = %path.display(), "worktree sweep: would remove (dry run)");
            }
            SweepVerdict::Kept(reason) => {
                tracing::info!(path = %path.display(), "worktree sweep: kept, {reason}");
            }
        }
        report.push(SweepEntry { path, verdict });
    }
    let removed = report
        .iter()
        .filter(|entry| matches!(entry.verdict, SweepVerdict::Removed { .. }))
        .count();
    if removed > 0 {
        tracing::info!(repo = %repo_root.display(), removed, "worktree sweep: removed stale agent worktrees");
    }
    report
}

/// The checks before a removal; the worktree to remove when all pass.
fn decide(
    repo_root: &Path,
    name: &str,
    path: &Path,
    current: Option<&Path>,
    options: &SweepOptions,
    now: SystemTime,
) -> Result<super::Worktree, KeepReason> {
    let canonical =
        std::fs::canonicalize(path).map_err(|error| KeepReason::Unreadable(error.to_string()))?;
    if current.is_some_and(|current| current.starts_with(&canonical)) {
        return Err(KeepReason::Current);
    }
    if !super::is_registered(repo_root, &canonical) {
        return Err(KeepReason::NotRegistered);
    }
    let modified = std::fs::metadata(&canonical)
        .and_then(|meta| meta.modified())
        .map_err(|error| KeepReason::Unreadable(error.to_string()))?;
    if now.duration_since(modified).unwrap_or_default() < options.max_age {
        return Err(KeepReason::Recent);
    }
    let lock = owner::lock_state(repo_root, &canonical)
        .map_err(|error| KeepReason::Unreadable(error.to_string()))?;
    match lock {
        LockState::Foreign(reason) => return Err(KeepReason::LockedByOther(reason)),
        LockState::Ours(owner) if owner.is_alive() => return Err(KeepReason::OwnerAlive(owner)),
        // No lock, or ours with its owner gone.
        LockState::Ours(_) | LockState::Unlocked => {}
    }
    match owner::processes_inside(&canonical) {
        None => return Err(KeepReason::InUseUnknown),
        Some(pids) if !pids.is_empty() => return Err(KeepReason::InUse(pids)),
        Some(_) => {}
    }
    let worktree = super::reuse(repo_root, name.to_string(), canonical)
        .map_err(|error: WorktreeError| KeepReason::Unreadable(error.to_string()))?;
    match super::changes(&worktree.path, worktree.base_commit.as_deref()) {
        Ok(found) if found.is_clean() => Ok(worktree),
        Ok(found) => Err(KeepReason::HasWork(found)),
        Err(error) => Err(KeepReason::Unreadable(error.to_string())),
    }
}

/// Sweep `repo_root` on a background thread, with the cutoff from
/// [`MAX_AGE_ENV`] (else [`DEFAULT_MAX_AGE_DAYS`]); nothing when
/// [`DISABLE_ENV`] is set or in a test process (tests call [`sweep`]).
pub fn sweep_in_background(repo_root: PathBuf, current: Option<PathBuf>) {
    if std::env::var_os(DISABLE_ENV).is_some_and(|value| value != "0")
        || pa_types::platform::test_isolation::is_test_process()
    {
        return;
    }
    let days = std::env::var(MAX_AGE_ENV)
        .ok()
        .and_then(|value| value.trim().parse::<u64>().ok())
        .unwrap_or(DEFAULT_MAX_AGE_DAYS);
    let options = SweepOptions {
        max_age: Duration::from_secs(days.saturating_mul(24 * 60 * 60)),
        dry_run: false,
        current,
    };
    let spawned = std::thread::Builder::new()
        .name("worktree-sweep".to_string())
        .spawn(move || {
            let _ = sweep(&repo_root, &options, SystemTime::now());
        });
    if let Err(error) = spawned {
        tracing::warn!(%error, "worktree sweep: could not start");
    }
}

#[cfg(test)]
#[path = "sweep_tests.rs"]
mod tests;
