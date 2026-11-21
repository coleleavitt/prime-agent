//! Diffs of the working-tree changes a `bash()` command made (Claude Code
//! 2.1.330's bash edit diff; design: `docs/design-bash-edit-diffs.md`).
//!
//! Before a command runs, the repository's working tree is snapshotted as a
//! git tree in a private git directory ([`private_dir`]); after it is
//! reaped, it is snapshotted again ([`snapshot`]) and the two trees are
//! compared. The result is for the user's display and for `PostToolUse`
//! hooks, never for the model.

mod private_dir;
mod snapshot;

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use private_dir::{Failure, PrivateDir, Repository};
use snapshot::{Snapshot, Snapshotter};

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

#[cfg(all(test, unix))]
mod tests;
