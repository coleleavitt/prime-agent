//! The cross-process runtime-ready memo: a tiny on-disk map of probe verdicts
//! keyed by the same identity composite as the in-process memo
//! ([`super::venv::runtime_probe_key`]). Only the two interpreter probes are skipped
//! on a hit; every I/O error is fail-open. A caller-owned `PRIME_AGENT_KERNEL_PYTHON`
//! override never reads or writes this memo (the d14 ruling).

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

/// The on-disk schema. Bumped when the memo key format changes; every entry
/// written under an older schema then reads as a miss and re-probes.
pub(crate) const DISK_MEMO_SCHEMA: u64 = 1;
pub(crate) const DISK_MEMO_FILE: &str = ".runtime-probe-memo.json";

/// Same bound and same clear-at-cap rule as the in-process memo: one rule, two layers. A map (not a
/// single entry) because keys churn with the runtime identity.
const DISK_MEMO_CAP: usize = 16;

#[derive(Serialize, Deserialize)]
struct DiskMemo {
    schema: u64,
    keys: Vec<String>,
}

pub(crate) fn disk_memo_path(venv: &Path) -> PathBuf {
    venv.join(DISK_MEMO_FILE)
}

/// A hit requires a regular file at the memo path: a symlink or a directory reads as a miss
/// (fail-open).
pub(crate) fn disk_memo_hit(path: &Path, key: &str) -> bool {
    let Ok(meta) = std::fs::symlink_metadata(path) else {
        return false;
    };
    if !meta.is_file() {
        return false;
    }
    let Ok(raw) = std::fs::read(path) else {
        return false;
    };
    let Ok(memo) = serde_json::from_slice::<DiskMemo>(&raw) else {
        return false;
    };
    memo.schema == DISK_MEMO_SCHEMA && memo.keys.iter().any(|k| k == key)
}

/// Publish a successful probe verdict. The temp file is written inside the venv dir
/// and renamed over the memo path (replacing a symlink at the destination instead of
/// following it), so the map is never observed half-written. Fail-open: an unwritable
/// venv skips persistence.
pub(crate) fn disk_memo_write(path: &Path, key: &str) {
    let mut keys = read_keys(path);
    keys.retain(|k| k != key);
    if keys.len() >= DISK_MEMO_CAP {
        keys.clear();
    }
    keys.push(key.to_string());
    write_map(path, &keys);
}

/// Ensure the memo at `path` serves no hits: delete first, then fall back to an
/// atomic empty-map overwrite, so a delete failure after a failed kernel start
/// cannot resurrect the stale verdict on the retry. `false` means both failed: a
/// read-only venv admits no rebuild-based heal.
pub(crate) fn disk_memo_invalidate(path: &Path) -> bool {
    match std::fs::remove_file(path) {
        Ok(()) => true,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => true,
        Err(_) => {
            let tmp = tmp_path(path);
            let empty = DiskMemo {
                schema: DISK_MEMO_SCHEMA,
                keys: Vec::new(),
            };
            let Ok(body) = serde_json::to_vec(&empty) else {
                return false;
            };
            if std::fs::write(&tmp, &body).is_ok() && std::fs::rename(&tmp, path).is_ok() {
                true
            } else {
                let _ = std::fs::remove_file(&tmp);
                false
            }
        }
    }
}

fn read_keys(path: &Path) -> Vec<String> {
    let Ok(meta) = std::fs::symlink_metadata(path) else {
        return Vec::new();
    };
    if !meta.is_file() {
        return Vec::new();
    }
    let Ok(raw) = std::fs::read(path) else {
        return Vec::new();
    };
    match serde_json::from_slice::<DiskMemo>(&raw) {
        Ok(memo) if memo.schema == DISK_MEMO_SCHEMA => memo.keys,
        _ => Vec::new(),
    }
}

fn write_map(path: &Path, keys: &[String]) {
    let map = DiskMemo {
        schema: DISK_MEMO_SCHEMA,
        keys: keys.to_vec(),
    };
    let Ok(body) = serde_json::to_vec(&map) else {
        return;
    };
    let tmp = tmp_path(path);
    if std::fs::write(&tmp, &body).is_err() {
        return;
    }
    if std::fs::rename(&tmp, path).is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
}

fn tmp_path(path: &Path) -> PathBuf {
    let mut name = path.file_name().map_or_else(
        || DISK_MEMO_FILE.to_string(),
        |name| name.to_string_lossy().into_owned(),
    );
    name.push_str(".tmp.");
    name.push_str(std::process::id().to_string().as_str());
    path.with_file_name(name)
}
