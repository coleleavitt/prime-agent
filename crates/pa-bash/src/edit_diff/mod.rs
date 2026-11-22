//! Diffs of the working-tree changes a `bash()` command made (Claude Code
//! 2.1.330's bash edit diff; design: `docs/design-bash-edit-diffs.md`).
//!
//! Before a command runs, the repository's working tree is snapshotted as a
//! git tree in a private git directory ([`private_dir`]); after it is
//! reaped, it is snapshotted again ([`snapshot`]) and the two trees are
//! compared. The result is for the user's display and for `PostToolUse`
//! hooks, never for the model.

mod diff;
mod private_dir;
mod snapshot;

use std::collections::{HashMap, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Instant;

pub use diff::{ChangeStatus, EditDiff, FileChange, PriorContent, PriorFile};
use private_dir::{Failure, PrivateDir, Repository};
use serde_json::{Value, json};
use snapshot::{Snapshot, Snapshotter};

use crate::context::GuardContext;
use crate::sandbox::JobSandbox;

/// Failures after which a repository is given up for the kernel's life
/// (`CGo`).
const MAX_FAILURES: u32 = 2;

/// Why a snapshot is not available.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum SnapshotError {
    /// The repository failed [`MAX_FAILURES`] times before.
    GivenUp,
    /// This snapshot failed (it counts toward giving up).
    Failed(Failure),
}

/// The repositories' states by `(snapshot root, work tree)`.
type RepoStates = HashMap<(PathBuf, PathBuf), Arc<Mutex<RepoState>>>;

/// One repository's snapshot state.
#[derive(Debug, Default)]
struct RepoState {
    snapshotter: Option<Snapshotter>,
    failures: u32,
}

/// Every repository a kernel's commands ran in, keyed by snapshot root and
/// work tree. Snapshots of one repository are serialized by its lock.
#[derive(Debug, Default)]
pub(crate) struct Repositories {
    repos: Mutex<RepoStates>,
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

impl Repositories {
    /// Snapshot `repository`'s working tree, its private directory under
    /// `base` (created on first use). A failure removes the directory; the
    /// second one gives the repository up.
    pub(crate) fn snapshot(
        &self,
        base: &Path,
        repository: &Repository,
    ) -> Result<Snapshot, SnapshotError> {
        let state = Arc::clone(
            lock(&self.repos)
                .entry((base.to_path_buf(), repository.root.clone()))
                .or_default(),
        );
        let mut state = lock(&state);
        if state.failures >= MAX_FAILURES {
            return Err(SnapshotError::GivenUp);
        }
        let result = match state.snapshotter.as_mut() {
            Some(snapshotter) => snapshotter.snapshot(),
            None => PrivateDir::create(base, repository.clone()).and_then(|dir| {
                let snapshotter = state.snapshotter.insert(Snapshotter::new(dir));
                snapshotter.snapshot()
            }),
        };
        result.map_err(|failure| {
            state.failures += 1;
            if let Some(snapshotter) = state.snapshotter.take() {
                let _ = std::fs::remove_dir_all(&snapshotter.dir.path);
            }
            SnapshotError::Failed(failure)
        })
    }

    /// Snapshot `repository` again and diff it against `before`, under the
    /// same lock and failure count as [`Self::snapshot`].
    fn diff_since(
        &self,
        base: &Path,
        repository: &Repository,
        before: &Snapshot,
        shared: bool,
        with_priors: bool,
    ) -> Result<EditDiff, SnapshotError> {
        let state = Arc::clone(
            lock(&self.repos)
                .entry((base.to_path_buf(), repository.root.clone()))
                .or_default(),
        );
        let mut state = lock(&state);
        if state.failures >= MAX_FAILURES {
            return Err(SnapshotError::GivenUp);
        }
        let result = match state.snapshotter.as_mut() {
            Some(snapshotter) => snapshotter.snapshot().and_then(|after| {
                diff::diff(&snapshotter.dir, before, &after, shared, with_priors)
            }),
            // The directory was removed after a failure in between.
            None => Err(Failure::Io("the snapshot directory is gone".into())),
        };
        result.map_err(|failure| {
            state.failures += 1;
            if let Some(snapshotter) = state.snapshotter.take() {
                let _ = std::fs::remove_dir_all(&snapshotter.dir.path);
            }
            SnapshotError::Failed(failure)
        })
    }

    /// Remove every private directory (the kernel is going away).
    pub(crate) fn clear(&self) {
        let repos = std::mem::take(&mut *lock(&self.repos));
        for state in repos.into_values() {
            if let Some(snapshotter) = lock(&state).snapshotter.take() {
                let _ = std::fs::remove_dir_all(&snapshotter.dir.path);
            }
        }
    }
}

/// Why a command that asked for a diff gets none.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SkipReason {
    /// The whole command is one git working-tree operation.
    GitOperation,
    /// The cwd is not inside a git work tree.
    NotARepo,
    /// The repository failed twice before.
    GivenUp,
    /// The OS sandbox confines the commands (the snapshot would run outside
    /// it).
    Sandbox,
    /// The command was cancelled or killed.
    Interrupted,
}

impl SkipReason {
    fn as_str(self) -> &'static str {
        match self {
            SkipReason::GitOperation => "git_operation",
            SkipReason::NotARepo => "not_a_repo",
            SkipReason::GivenUp => "given_up",
            SkipReason::Sandbox => "sandbox",
            SkipReason::Interrupted => "interrupted",
        }
    }
}

/// A command's diff, between its start and its reap.
#[derive(Debug)]
pub(crate) enum Pending {
    Skipped(SkipReason),
    /// The snapshot before the command failed.
    Unavailable {
        root: PathBuf,
        millis: u64,
    },
    Started {
        base: PathBuf,
        repository: Repository,
        before: Snapshot,
        shared: bool,
        /// Keep each changed file's prior content (`editDiffPriors`).
        with_priors: bool,
        millis: u64,
    },
}

/// Finished diffs kept for the host to take (a host that never takes one
/// must not grow the table).
const MAX_FINISHED: usize = 16;

#[derive(Debug, Default)]
struct Jobs {
    pending: HashMap<String, Pending>,
    finished: VecDeque<(String, EditDiff)>,
}

/// A kernel's command diffs: the repositories' snapshot state, the diffs of
/// running commands, and finished diffs not yet taken.
#[derive(Debug, Default)]
pub(crate) struct EditDiffs {
    repositories: Repositories,
    jobs: Mutex<Jobs>,
}

impl EditDiffs {
    /// Decide and, when it applies, take the snapshot before a command runs.
    /// `None` when the request did not ask for a diff (`editDiff: true` and
    /// an absolute `editDiffDir`, set by the host). `editDiffPriors: true`
    /// also keeps each changed file's prior content for the host's file
    /// checkpoints.
    pub(crate) fn begin(
        &self,
        request: &Value,
        command: &str,
        context: &GuardContext,
    ) -> Option<Pending> {
        if request.get("editDiff").and_then(Value::as_bool) != Some(true) {
            return None;
        }
        let base = request
            .get("editDiffDir")
            .and_then(Value::as_str)
            .map(PathBuf::from)
            .filter(|dir| dir.is_absolute())?;
        if !matches!(context.sandbox(), JobSandbox::Unconfined) {
            return Some(Pending::Skipped(SkipReason::Sandbox));
        }
        if diff::is_git_tree_operation(command) {
            return Some(Pending::Skipped(SkipReason::GitOperation));
        }
        let Some(repository) = Repository::discover(context.cwd()) else {
            return Some(Pending::Skipped(SkipReason::NotARepo));
        };
        let started = Instant::now();
        let millis = || u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
        Some(match self.repositories.snapshot(&base, &repository) {
            Ok(before) => Pending::Started {
                base,
                repository,
                before,
                shared: false,
                with_priors: request.get("editDiffPriors").and_then(Value::as_bool) == Some(true),
                millis: millis(),
            },
            Err(SnapshotError::GivenUp) => Pending::Skipped(SkipReason::GivenUp),
            Err(SnapshotError::Failed(_)) => Pending::Unavailable {
                root: repository.root,
                millis: millis(),
            },
        })
    }

    /// Keep `pending` for job `id` until its reap. Two diffed commands in
    /// one repository at once are both marked shared.
    pub(crate) fn register(&self, id: &str, mut pending: Pending) {
        let mut jobs = lock(&self.jobs);
        if let Pending::Started {
            repository, shared, ..
        } = &mut pending
        {
            for other in jobs.pending.values_mut() {
                if let Pending::Started {
                    repository: other_repository,
                    shared: other_shared,
                    ..
                } = other
                    && other_repository.root == repository.root
                {
                    *other_shared = true;
                    *shared = true;
                }
            }
        }
        jobs.pending.insert(id.to_string(), pending);
    }

    /// The command was cancelled or killed: no diff. The reply summary, when
    /// the command had asked for one.
    pub(crate) fn cancel(&self, id: &str) -> Option<Value> {
        lock(&self.jobs)
            .pending
            .remove(id)
            .map(|_| skipped(SkipReason::Interrupted))
    }

    /// Job `id` was reaped: snapshot again, diff, keep the diff for
    /// [`Self::take`], and answer the reply summary (`None` when the
    /// command asked for no diff, or another request already finished it).
    pub(crate) fn finish(&self, id: &str) -> Option<Value> {
        let pending = lock(&self.jobs).pending.remove(id)?;
        let (diff, millis) = match pending {
            Pending::Skipped(reason) => return Some(skipped(reason)),
            Pending::Unavailable { root, millis } => (EditDiff::unavailable(root, false), millis),
            Pending::Started {
                base,
                repository,
                before,
                shared,
                with_priors,
                millis,
            } => {
                let started = Instant::now();
                let diff = match self.repositories.diff_since(
                    &base,
                    &repository,
                    &before,
                    shared,
                    with_priors,
                ) {
                    Ok(diff) => diff,
                    Err(SnapshotError::GivenUp) => return Some(skipped(SkipReason::GivenUp)),
                    Err(SnapshotError::Failed(_)) => EditDiff::unavailable(repository.root, shared),
                };
                let total = millis.saturating_add(
                    u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX),
                );
                (diff, total)
            }
        };
        let summary = summary(&diff, millis);
        let mut jobs = lock(&self.jobs);
        jobs.finished.push_back((id.to_string(), diff));
        while jobs.finished.len() > MAX_FINISHED {
            jobs.finished.pop_front();
        }
        Some(summary)
    }

    /// The finished diff of job `id`, once.
    pub(crate) fn take(&self, id: &str) -> Option<EditDiff> {
        let mut jobs = lock(&self.jobs);
        let position = jobs.finished.iter().position(|(job, _)| job == id)?;
        jobs.finished.remove(position).map(|(_, diff)| diff)
    }

    /// Forget every pending and finished diff and remove the private
    /// directories (the kernel is going away).
    pub(crate) fn clear(&self) {
        *lock(&self.jobs) = Jobs::default();
        self.repositories.clear();
    }
}

fn skipped(reason: SkipReason) -> Value {
    json!({"skipped": true, "skipReason": reason.as_str()})
}

/// The reply's `editDiff`: what `PostToolUse` hooks and the host's
/// telemetry read (the bytes stay in the table for the host to take).
fn summary(diff: &EditDiff, millis: u64) -> Value {
    let mut summary = json!({
        "changedFiles": diff.changed_files,
        "files": diff.files.len(),
        "moreFiles": diff.more_files,
        "snapshotMs": millis,
    });
    if diff.unavailable {
        summary["unavailable"] = true.into();
    }
    if diff.shared {
        summary["shared"] = true.into();
    }
    summary
}

#[cfg(all(test, unix))]
mod tests;
