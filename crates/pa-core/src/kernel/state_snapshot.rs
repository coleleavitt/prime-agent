//! Locations and result shapes for the kernel's persisted user namespace, revived on session
//! resume. Snapshotting is best-effort and per-variable: a single unpicklable object is skipped and
//! reported, never aborting the whole snapshot.

use std::path::{Path, PathBuf};

/// Default ceiling on a snapshot payload. Over-cap variables are skipped + reported.
pub const DEFAULT_SNAPSHOT_MAX_BYTES: u64 = 256 * 1024 * 1024;
/// Default ceiling for one serialized variable.
pub const DEFAULT_SNAPSHOT_MAX_VARIABLE_BYTES: u64 = 16 * 1024 * 1024;

const KERNEL_STATE_BASENAME: &str = "kernel-state";

/// One name that could not be serialized, with a short reason.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SnapshotSkip {
    pub name: String,
    pub reason: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SnapshotResult {
    /// Top-level names successfully serialized into the payload.
    pub saved: Vec<String>,
    /// Names that could not be serialized, with a short reason.
    pub skipped: Vec<SnapshotSkip>,
    /// Oversized live variables removed by an explicit compaction snapshot.
    pub pruned: Option<Vec<String>>,
    /// Names the runtime's time budget ran out before: each kept the previous snapshot's value
    /// or was not persisted, as its reason says. Empty for a complete snapshot.
    pub stale: Vec<SnapshotSkip>,
    /// Payload size on disk, in bytes.
    pub bytes: u64,
    pub path: PathBuf,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RestoreResult {
    /// Names successfully revived into the kernel namespace.
    pub restored: Vec<String>,
    /// Names present in the snapshot that failed to revive, with a short reason.
    pub failed: Vec<SnapshotSkip>,
    /// The restored snapshot's own stale names (see [`SnapshotResult::stale`]).
    pub stale: Vec<SnapshotSkip>,
    /// Names the restored snapshot did not save (see [`SnapshotResult::skipped`]), from its
    /// manifest: they were live when it was taken and are missing from the restored namespace.
    pub skipped: Vec<SnapshotSkip>,
    /// A capture after the restored snapshot did not finish: whatever changed since that
    /// snapshot was committed is missing from the restored namespace.
    pub capture_incomplete: bool,
    pub path: PathBuf,
}

/// Absolute path to the dill payload within a session's artifact directory.
pub fn snapshot_path_in(artifact_dir: impl AsRef<Path>) -> PathBuf {
    artifact_dir
        .as_ref()
        .join(format!("{KERNEL_STATE_BASENAME}.dill"))
}

/// Absolute path to the JSON manifest within a session's artifact directory.
pub fn manifest_path_in(artifact_dir: impl AsRef<Path>) -> PathBuf {
    artifact_dir
        .as_ref()
        .join(format!("{KERNEL_STATE_BASENAME}.json"))
}

/// The host's record of a capture that did not finish, beside the manifest it postdates:
/// `kernel-state.json` -> `kernel-state.incomplete.json`.
pub(crate) fn incomplete_marker_path(manifest_path: &Path) -> PathBuf {
    manifest_path.with_extension("incomplete.json")
}

/// Whether `file_name` is a temp file the runtime's snapshot writer stages beside `payload` or
/// `manifest` (`kernel-state.dill.<random>.tmp`, `kernel-state.json.<random>.tmp`): a commit
/// renames it away, so one left on disk is from a writer that was killed mid-snapshot.
pub(crate) fn is_snapshot_temp(file_name: &str, payload: &Path, manifest: &Path) -> bool {
    [payload, manifest].iter().any(|target| {
        target
            .file_name()
            .and_then(std::ffi::OsStr::to_str)
            .and_then(|base| file_name.strip_prefix(base))
            .and_then(|rest| rest.strip_prefix('.'))
            .and_then(|rest| rest.strip_suffix(".tmp"))
            .is_some_and(|random| !random.is_empty())
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn snapshot_temps_match_only_the_writers_staging_names() {
        let payload = snapshot_path_in("/s");
        let manifest = manifest_path_in("/s");
        for name in [
            "kernel-state.dill.i322lxvg.tmp",
            "kernel-state.json.ab_12.tmp",
        ] {
            assert!(is_snapshot_temp(name, &payload, &manifest), "{name}");
        }
        for name in [
            "kernel-state.dill",
            "kernel-state.json",
            "kernel-state.incomplete.json",
            "kernel-state.dill.tmp",
            "kernel-state.dillx.tmp",
            "other.dill.abc.tmp",
            "kernel-state.dill.abc.tmp.bak",
        ] {
            assert!(!is_snapshot_temp(name, &payload, &manifest), "{name}");
        }
    }
}
