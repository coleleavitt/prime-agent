//! Cross-process bootstrap lock for the kernel venv: a `link(2)`-published
//! lock file whose owner is a live process (pid plus process start
//! identity); stale locks are renamed aside, verified, then reclaimed.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::Duration;

use super::venv::{
    BOOTSTRAP_LOCK_NAME,
    BOOTSTRAP_LOCK_RETRY_MS,
    BOOTSTRAP_LOCK_STALE_WITHOUT_PID_MS,
};

// A lock without a start identity (pid-only, or the legacy directory lock)
// cannot tell its original owner from an unrelated process that later got
// the same pid, so it is never evicted while that pid lives: the caller's
// wait is bounded instead.
const BOOTSTRAP_LOCK_WAIT: Duration = Duration::from_secs(120);

/// The recorded owner still holds the lock (TS `isProcessIdentityAlive`): its
/// pid is live and, when the lock recorded a start identity, the pid still
/// names that process. A pid alone cannot tell a live owner from an
/// unrelated process the OS gave the same pid after the owner died. Fails
/// safe toward alive when no identity was recorded or the current one
/// cannot be read.
pub(crate) fn is_owner_alive(owner: &LockOwner) -> bool {
    if !crate::platform::process::pid_exists(owner.pid) {
        return false;
    }
    match (
        owner.start_id.as_deref(),
        pa_types::platform::process::process_start_id(owner.pid),
    ) {
        (Some(recorded), Some(current)) => recorded == current,
        (None, _) | (_, None) => true,
    }
}

/// The owner a lock file records: the pid on the first line and, optionally,
/// the process start identity on the second (TS `parseOwner`).
/// Newline-delimited because the macOS/BSD identity (`ps` lstart) contains
/// spaces; a pid-only lock written before identities existed still reads.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct LockOwner {
    pub(crate) pid: u32,
    start_id: Option<String>,
}

pub(crate) fn parse_owner(raw: &str) -> Option<LockOwner> {
    let mut lines = raw.lines();
    let pid = strict_pid(lines.next())?;
    let start_id = lines
        .next()
        .map(str::trim)
        .filter(|start_id| !start_id.is_empty())
        .map(str::to_string);
    Some(LockOwner { pid, start_id })
}

/// This process's lock content: its pid and, when the platform exposes one
/// that fits the line format, its start identity.
pub(crate) fn owner_content() -> String {
    let pid = std::process::id();
    match pa_types::platform::process::process_start_id(pid)
        .filter(|start_id| !start_id.is_empty() && !start_id.contains(['\r', '\n']))
    {
        Some(start_id) => format!("{pid}\n{start_id}\n"),
        None => format!("{pid}\n"),
    }
}

/// A `link(2)`-published lock file: born with owner content, EEXIST the only
/// collision signal.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum DirLockAttempt {
    Acquired,
    Held,
    Reclaimed,
}

fn strict_pid(raw: Option<&str>) -> Option<u32> {
    let trimmed = raw?.trim();
    if trimmed.is_empty() || !trimmed.chars().all(|c| c.is_ascii_digit()) {
        return None;
    }
    let parsed: u32 = trimmed.parse().ok()?;
    (parsed > 0).then_some(parsed)
}

fn try_acquire_dir_lock(lock_path: &Path) -> anyhow::Result<DirLockAttempt> {
    std::fs::create_dir_all(lock_path.parent().unwrap_or(Path::new("/")))?;
    let token = format!("{}-{}", std::process::id(), uuid::Uuid::new_v4());
    let temp_path = lock_path.with_file_name(format!(
        "{}.candidate-{}",
        lock_path.file_name().unwrap_or_default().to_string_lossy(),
        token
    ));
    {
        let mut options = std::fs::OpenOptions::new();
        options.create(true).write(true).truncate(true);
        crate::platform::perms::set_private_mode(&mut options);
        let mut file = options.open(&temp_path)?;
        file.write_all(owner_content().as_bytes())?;
    }
    // The primary signal: link() publishing the candidate under the lock path.
    if std::fs::hard_link(&temp_path, lock_path).is_ok() {
        let _ = std::fs::remove_file(&temp_path);
        return Ok(DirLockAttempt::Acquired);
    }
    // Judge the incumbent: dead owner (or no owner readable) means stale.
    let judge = match std::fs::read_to_string(lock_path) {
        Ok(raw) => parse_owner(&raw),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            let _ = std::fs::remove_file(&temp_path);
            return Ok(DirLockAttempt::Reclaimed);
        }
        Err(error) if error.kind() == std::io::ErrorKind::IsADirectory => {
            // Legacy directory lock from the old protocol.
            let pid_file = lock_path.join("pid");
            match std::fs::read_to_string(pid_file) {
                Ok(raw) => parse_owner(&raw),
                Err(_) => None,
            }
        }
        Err(_) => None,
    };
    let stale = match judge {
        None => lock_missing_pid_is_stale(lock_path),
        Some(owner) => !is_owner_alive(&owner),
    };
    let result = if stale {
        let aside_path = lock_path.with_file_name(format!(
            "{}.stale-{}",
            lock_path.file_name().unwrap_or_default().to_string_lossy(),
            token
        ));
        match std::fs::rename(lock_path, &aside_path) {
            Ok(()) => {
                // A legacy directory lock moves aside whole.
                let removed = if aside_path.is_dir() {
                    std::fs::remove_dir_all(&aside_path)
                } else {
                    std::fs::remove_file(&aside_path)
                };
                if removed.is_ok() {
                    DirLockAttempt::Reclaimed
                } else {
                    DirLockAttempt::Held
                }
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => DirLockAttempt::Reclaimed,
            Err(_) => DirLockAttempt::Held,
        }
    } else {
        DirLockAttempt::Held
    };
    let _ = std::fs::remove_file(&temp_path);
    Ok(result)
}

fn lock_missing_pid_is_stale(lock_path: &Path) -> bool {
    let Ok(meta) = std::fs::metadata(lock_path) else {
        return false;
    };
    let Ok(modified) = meta.modified() else {
        return false;
    };
    std::time::SystemTime::now()
        .duration_since(modified)
        .is_ok_and(|age| age.as_millis() as u64 > BOOTSTRAP_LOCK_STALE_WITHOUT_PID_MS)
}

/// The lock file beside `venv`: `<venv name>.bootstrap.lock`.
fn bootstrap_lock_path(venv: &Path) -> PathBuf {
    venv.with_file_name(format!(
        "{}{}",
        venv.file_name().unwrap_or_default().to_string_lossy(),
        BOOTSTRAP_LOCK_NAME
    ))
}

/// Whether the bootstrap lock could not be created because the venv's directory
/// denies writes to this user (`EACCES`/`EROFS` on the lock candidate).
pub(crate) fn lock_creation_denied(error: &anyhow::Error) -> bool {
    error
        .root_cause()
        .downcast_ref::<std::io::Error>()
        .is_some_and(|io_error| {
            matches!(
                io_error.kind(),
                std::io::ErrorKind::PermissionDenied | std::io::ErrorKind::ReadOnlyFilesystem
            )
        })
}

/// A held bootstrap lock; dropping it releases the lock.
pub(crate) struct BootstrapLock(PathBuf);

impl Drop for BootstrapLock {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

/// Serialize concurrent bootstraps across processes on the same venv.
pub(crate) async fn acquire_bootstrap_lock(venv: &Path) -> anyhow::Result<BootstrapLock> {
    let lock_path = bootstrap_lock_path(venv);
    std::fs::create_dir_all(lock_path.parent().unwrap_or(Path::new("/")))?;
    let deadline = tokio::time::Instant::now() + BOOTSTRAP_LOCK_WAIT;
    loop {
        match try_acquire_dir_lock(&lock_path)? {
            DirLockAttempt::Acquired => return Ok(BootstrapLock(lock_path)),
            DirLockAttempt::Held | DirLockAttempt::Reclaimed => {
                if tokio::time::Instant::now() >= deadline {
                    anyhow::bail!(
                        "Timed out after {} seconds waiting for the Python kernel bootstrap lock at {}. \
                         Another Prime Agent process may still be setting up this runtime. \
                         Retry after it finishes. If setup was interrupted, verify that no process \
                         is setting up this runtime before removing this lock and retrying.",
                        BOOTSTRAP_LOCK_WAIT.as_secs(),
                        lock_path.display()
                    );
                }
                tokio::time::sleep_until(deadline.min(
                    tokio::time::Instant::now() + Duration::from_millis(BOOTSTRAP_LOCK_RETRY_MS),
                ))
                .await;
            }
        }
    }
}

/// Take the bootstrap lock of `venv` only if nobody holds it (a stale lock
/// is reclaimed and retried once): `None` when a live owner holds it.
pub(crate) fn try_bootstrap_lock(venv: &Path) -> Option<BootstrapLock> {
    let lock_path = bootstrap_lock_path(venv);
    for _ in 0..2 {
        match try_acquire_dir_lock(&lock_path).ok()? {
            DirLockAttempt::Acquired => return Some(BootstrapLock(lock_path)),
            DirLockAttempt::Held => return None,
            DirLockAttempt::Reclaimed => {}
        }
    }
    None
}
