//! Daemon socket lifecycle: endpoint naming and identity live in
//! [`crate::platform`]; the bind/connect calls go through the shared transport
//! traits in `pa_types::platform`, so Unix socket files today and named pipes later
//! differ only in the implementation module.

use std::path::Path;
use std::time::Duration;

use anyhow::Result;
#[cfg(unix)]
use anyhow::anyhow;
#[cfg(unix)]
use pa_types::sync::MutexExt;

#[cfg(unix)]
pub use crate::platform::socket_dir;
pub use crate::platform::{
    SocketIdentity,
    default_daemon_socket_path,
    socket_identity,
    worker_socket_path,
};

/// Try to connect to an endpoint within `timeout`; true when a peer accepts.
/// A peer refused as another user's still counts as live, so stale-socket
/// cleanup never unlinks it.
pub async fn can_connect(path: &Path, timeout: Duration) -> bool {
    let connect = pa_types::platform::transport::connect_transport(path);
    match tokio::time::timeout(timeout, connect).await {
        Ok(Ok(stream)) => {
            drop(stream);
            true
        }
        Ok(Err(error)) => error
            .downcast_ref::<std::io::Error>()
            .is_some_and(|error| error.kind() == std::io::ErrorKind::PermissionDenied),
        Err(_) => false,
    }
}

/// Staleness after which the cleanup lock of a crashed holder is reclaimed.
/// Unix only: every taker of the cleanup lock sits behind the unix stale-file wall.
#[cfg(unix)]
const LOCK_STALE_AFTER: Duration = Duration::from_secs(5);
/// Live-lock retry cadence and cap (600 retries): ~15s total.
#[cfg(unix)]
const LOCK_RETRY_INTERVAL: Duration = Duration::from_millis(25);
#[cfg(unix)]
const LOCK_RETRIES: u32 = 600;

/// Whether a supervisor holds the lease on `socket` right now: the socket file exists and its
/// `{socket}.lock` directory was refreshed inside the staleness window (a holder refreshes every
/// second). It reads two inodes and never connects, so resolving the default socket stays cheap
/// and never touches a daemon that merely sits beside the caller.
#[cfg(unix)]
pub(crate) fn lease_is_live(socket: &Path) -> bool {
    use std::os::unix::fs::FileTypeExt;

    std::fs::symlink_metadata(socket).is_ok_and(|meta| meta.file_type().is_socket())
        && std::fs::metadata(pa_core::platform::LockDir::path_for(socket))
            .and_then(|meta| meta.modified())
            .is_ok_and(|modified| {
                modified
                    .elapsed()
                    .ok()
                    .is_none_or(|age| age < LOCK_STALE_AFTER)
            })
}

/// Acquire the cross-process cleanup lock (proper-lockfile's empty
/// `{path}.lock` directory): held for the whole probe/unlink sequence, so a
/// competing startup worker cannot bind a live listener in between.
#[cfg(unix)]
async fn acquire_cleanup_lock(path: &Path) -> Result<pa_core::platform::LockDir> {
    for attempt in 0..=LOCK_RETRIES {
        match pa_core::platform::LockDir::acquire(path, LOCK_STALE_AFTER) {
            Ok(lock) => return Ok(lock),
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {}
            Err(error) => return Err(anyhow!("Daemon socket cleanup lock: {error}")),
        }
        if attempt == LOCK_RETRIES {
            break;
        }
        tokio::time::sleep(LOCK_RETRY_INTERVAL).await;
    }
    Err(anyhow!(
        "Timed out waiting for the daemon socket cleanup lock: {}",
        path.display()
    ))
}

/// Take the supervisor-lifetime lease's lock directory with an owner record (pid,
/// token and start identity): a stale lock is reclaimed only once its owner process is
/// gone, never on age alone. A supervisor paused past the staleness window (SIGSTOP, a
/// laptop suspend) refreshes nothing yet is alive; reclaiming its lease would let the
/// successor unlink its live socket (`docs/tla-lifecycle.md` F1).
#[cfg(unix)]
async fn acquire_lease_lock(path: &Path) -> Result<pa_core::platform::LockDir> {
    for attempt in 0..=LOCK_RETRIES {
        match pa_core::platform::LockDir::acquire_owned(path, LOCK_STALE_AFTER) {
            Ok(lock) => return Ok(lock),
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {}
            Err(error) => return Err(anyhow!("Daemon socket lease lock: {error}")),
        }
        if attempt == LOCK_RETRIES {
            break;
        }
        tokio::time::sleep(LOCK_RETRY_INTERVAL).await;
    }
    Err(anyhow!(
        "Timed out waiting for the daemon socket lease: {}",
        path.display()
    ))
}

/// A supervisor-lifetime proper-lockfile lease on `{socket}.lock`.
/// The opened directory pins the acquired inode across stale takeovers: a
/// displaced holder never refreshes or removes the successor's lock.
#[cfg(unix)]
#[derive(Debug)]
pub struct SocketLease {
    socket_path: std::path::PathBuf,
    lock_path: std::path::PathBuf,
    lock_dir: std::fs::File,
    /// The lock's owner record (`LockDir::acquire_owned`): written again when the
    /// refresh thread takes a vanished directory back.
    owner: String,
    /// The held lock directory's inode: replaced when the refresh thread takes a vanished
    /// directory again.
    identity: std::sync::Arc<std::sync::Mutex<SocketIdentity>>,
    compromised: std::sync::Arc<std::sync::atomic::AtomicBool>,
    compromise_tx: tokio::sync::watch::Sender<bool>,
    refresh_stop: std::sync::mpsc::Sender<()>,
    refresh: Option<std::thread::JoinHandle<()>>,
}

#[cfg(unix)]
impl SocketLease {
    /// Wait up to 15s for the exclusive lease; refresh it every second
    /// while the supervisor owns its socket, matching proper-lockfile.
    ///
    /// # Errors
    ///
    /// Returns an error if the directory cannot be created or locked.
    pub async fn acquire(path: &Path) -> Result<Self> {
        if let Some(parent) = path.parent() {
            crate::paths::ensure_dir(parent)?;
        }
        let lock = acquire_lease_lock(path).await?;
        let owner = lock
            .owner()
            .ok_or_else(|| anyhow!("Daemon socket lease lock has no owner record"))?
            .to_string();
        let lock_path = lock.into_path();
        // If the open fails, ownership is unprovable; leave the artifact to
        // expire instead of risking removal of a racing successor's lock.
        let lock_dir = std::fs::File::open(&lock_path)?;
        let identity = std::sync::Arc::new(std::sync::Mutex::new(metadata_identity(
            &lock_dir.metadata()?,
        )));
        let compromised = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let (compromise_tx, _) = tokio::sync::watch::channel(false);
        let task_path = lock_path.clone();
        let mut task_dir = lock_dir.try_clone()?;
        let task_identity = std::sync::Arc::clone(&identity);
        let task_compromised = std::sync::Arc::clone(&compromised);
        let task_tx = compromise_tx.clone();
        let task_owner = owner.clone();
        let (refresh_stop, stop_rx) = std::sync::mpsc::channel();
        let refresh = std::thread::spawn(move || {
            while stop_rx.recv_timeout(Duration::from_secs(1)).is_err() {
                let mut held = task_identity.lock_or_recover();
                // A lock directory that VANISHED (a /tmp wipe) was taken by nobody: take it
                // again, and the supervisor keeps its place. A different directory at the
                // path is a successor's, never ours to refresh.
                if lock_state(&task_path, &held) == LockState::Missing
                    && let Ok(dir) = retake_lock_dir(&task_path, &task_owner)
                    && let Ok(metadata) = dir.metadata()
                {
                    *held = metadata_identity(&metadata);
                    task_dir = dir;
                }
                // Still missing after the retake failed (the runtime directory itself is
                // gone and cannot be recreated yet, e.g. a logout wiped /run/user/UID):
                // nobody can own the lock while no directory exists, so this is no
                // compromise. Keep trying every tick; a successor taking the path first
                // shows as a different directory and ends the lease below.
                if lock_state(&task_path, &held) == LockState::Missing {
                    continue;
                }
                if lock_state(&task_path, &held) != LockState::Held
                    || task_dir.set_modified(std::time::SystemTime::now()).is_err()
                    || lock_state(&task_path, &held) != LockState::Held
                {
                    task_compromised.store(true, std::sync::atomic::Ordering::Release);
                    task_tx.send_replace(true);
                    break;
                }
            }
        });
        Ok(Self {
            socket_path: path.to_path_buf(),
            lock_path,
            lock_dir,
            owner,
            identity,
            compromised,
            compromise_tx,
            refresh_stop,
            refresh: Some(refresh),
        })
    }

    /// Whether ownership of this exact lock inode was lost.
    #[must_use]
    pub fn compromised(&self) -> bool {
        self.compromised.load(std::sync::atomic::Ordering::Acquire)
            || lock_state(&self.lock_path, &self.identity.lock_or_recover()) == LockState::Replaced
    }

    /// Resolve when this lease loses its lock directory.
    pub async fn wait_compromised(&self) {
        let mut changes = self.compromise_tx.subscribe();
        while !self.compromised() {
            if changes.changed().await.is_err() {
                break;
            }
        }
    }

    /// # Errors
    ///
    /// Returns an error if this lease was displaced or compromised.
    pub fn assert_held(&self) -> Result<()> {
        self.assert_path_held(&self.socket_path)
    }

    fn assert_path_held(&self, path: &Path) -> Result<()> {
        if path != self.socket_path {
            return Err(anyhow!(
                "Daemon socket lease does not match {}",
                path.display()
            ));
        }
        if self.compromised() {
            return Err(anyhow!(
                "Daemon socket lease for {} was compromised",
                path.display()
            ));
        }
        Ok(())
    }

    /// Best-effort unlink of only the bound socket owned by this holder.
    /// On compromise, leave the successor's socket untouched.
    pub fn cleanup_socket_path(&self, path: &Path, expected: Option<SocketIdentity>) {
        if self.assert_path_held(path).is_err() {
            return;
        }
        let Some(expected) = expected else { return };
        if socket_identity(path) == Some(expected) && self.assert_path_held(path).is_ok() {
            let _ = std::fs::remove_file(path);
        }
    }
}

#[cfg(unix)]
impl Drop for SocketLease {
    fn drop(&mut self) {
        let _ = self.refresh_stop.send(());
        if let Some(refresh) = self.refresh.take() {
            let _ = refresh.join();
        }
        // The pinned fd prevents inode reuse while this lease is alive.
        // A successor that reclaimed a stale lock must never be released by us.
        if !self.compromised() {
            let owner_path = self.lock_path.join("owner");
            if std::fs::read_to_string(&owner_path)
                .is_ok_and(|recorded| recorded.trim() == self.owner)
            {
                let _ = std::fs::remove_file(&owner_path);
            }
            let _ = std::fs::remove_dir(&self.lock_path);
        }
        let _ = &self.lock_dir;
    }
}

#[cfg(unix)]
fn metadata_identity(metadata: &std::fs::Metadata) -> SocketIdentity {
    use std::os::unix::fs::MetadataExt;
    SocketIdentity {
        dev: metadata.dev(),
        ino: metadata.ino(),
    }
}

/// Where a lease's lock directory stands against the inode the lease pinned.
#[cfg(unix)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LockState {
    /// The pinned directory is at the path.
    Held,
    /// Nothing is at the path: removed from outside, nobody took it.
    Missing,
    /// Another directory (or an unreadable path) is there: a successor owns the lock.
    Replaced,
}

#[cfg(unix)]
fn lock_state(path: &Path, expected: &SocketIdentity) -> LockState {
    match std::fs::symlink_metadata(path) {
        Ok(metadata)
            if metadata.file_type().is_dir() && metadata_identity(&metadata) == *expected =>
        {
            LockState::Held
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => LockState::Missing,
        Ok(_) | Err(_) => LockState::Replaced,
    }
}

/// Create the vanished lock directory again with the lease's owner record, and its
/// parent when that vanished too. `create_dir` is atomic: losing the race to a
/// successor surfaces as an error.
#[cfg(unix)]
fn retake_lock_dir(path: &Path, owner: &str) -> std::io::Result<std::fs::File> {
    if let Some(parent) = path.parent() {
        let _ = crate::paths::ensure_dir(parent);
    }
    pa_core::platform::LockDir::retake_owned(path, owner)?;
    std::fs::File::open(path)
}

/// Remove a stale socket file after verifying nothing is listening.
/// Unix only: a stale socket file blocks `bind`; named pipes have no filesystem
/// residue, so preparing the path is a no-op there.
///
/// # Errors
///
/// Returns an error when the parent directory cannot be created or is an
/// owned socket directory that fails the owner check, a live listener
/// answers, the cleanup lock cannot be acquired, or the cleanup fails.
#[cfg(unix)]
pub async fn prepare_socket_path(path: &Path) -> Result<()> {
    if let Some(parent) = path.parent() {
        if parent == socket_dir() || !parent.exists() {
            prepare_owned_socket_dir(parent)?;
        } else {
            crate::paths::ensure_dir(parent)?;
        }
    }
    // lstat, not `Path::exists()`: a dangling symlink still blocks `bind`
    // while `exists()` (which follows links) denies it.
    match std::fs::symlink_metadata(path) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(anyhow!("Daemon socket path stat failed: {error}")),
        Ok(_) => {}
    }
    // Quick refusal before taking the cross-process lock: a second daemon
    // fails fast instead of queueing.
    if can_connect(path, Duration::from_millis(250)).await {
        return Err(anyhow!("Daemon socket already in use: {}", path.display()));
    }
    let _lock = acquire_cleanup_lock(path).await?;
    prepare_locked_socket_path(path, None).await
}

/// Prepare under the supervisor-lifetime lease. Unlike the short-lived
/// cleanup lock, this lease remains held through bind and the accept loop.
///
/// # Errors
///
/// Returns an error if the lease is compromised, the path is non-socket, or
/// a live listener or replaced inode prevents stale cleanup.
#[cfg(unix)]
pub async fn prepare_socket_path_with_lease(path: &Path, lease: &SocketLease) -> Result<()> {
    lease.assert_path_held(path)?;
    if let Some(parent) = path.parent() {
        crate::paths::ensure_dir(parent)?;
    }
    prepare_locked_socket_path(path, Some(lease)).await
}

/// Create a socket directory prime-agent owns (the default one, or one it
/// creates for a custom socket) and refuse it unless it is a real directory
/// owned by the current user: another user who pre-created or symlinked it
/// could swap the socket. Then restrict it to the owner.
#[cfg(unix)]
fn prepare_owned_socket_dir(dir: &Path) -> Result<()> {
    use std::os::unix::fs::MetadataExt;
    std::fs::create_dir_all(dir)?;
    let metadata = std::fs::symlink_metadata(dir)?;
    if !metadata.is_dir() {
        return Err(anyhow!(
            "Daemon socket directory is a symlink or not a directory: {}",
            dir.display()
        ));
    }
    let uid = pa_core::platform::process::current_user_id();
    if metadata.uid() != uid {
        return Err(anyhow!(
            "Daemon socket directory {} is owned by uid {}, not the current user (uid {uid}); remove it or set TMPDIR",
            dir.display(),
            metadata.uid()
        ));
    }
    pa_core::platform::perms::restrict_dir(dir)?;
    Ok(())
}

/// Probe + grace wait + unlink for a probed-stale socket file; the caller owns the cleanup lock.
#[cfg(unix)]
async fn prepare_locked_socket_path(path: &Path, lease: Option<&SocketLease>) -> Result<()> {
    use std::os::unix::fs::FileTypeExt;
    if let Some(lease) = lease {
        lease.assert_path_held(path)?;
    }
    let metadata = match std::fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(anyhow!("Daemon socket path stat failed: {error}")),
    };
    if !metadata.file_type().is_socket() {
        return Err(anyhow!(
            "Daemon socket path exists and is not a socket: {}",
            path.display()
        ));
    }
    let stale_identity = SocketIdentity {
        dev: std::os::unix::fs::MetadataExt::dev(&metadata),
        ino: std::os::unix::fs::MetadataExt::ino(&metadata),
    };
    if can_connect(path, Duration::from_millis(250)).await {
        return Err(anyhow!("Daemon socket already in use: {}", path.display()));
    }
    let deadline = tokio::time::Instant::now() + Duration::from_secs(1);
    while tokio::time::Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(25)).await;
        if !path.exists() {
            return Ok(());
        }
        match socket_identity(path) {
            None => return Ok(()),
            Some(current) if current == stale_identity => {}
            Some(_) => {
                return Err(anyhow!(
                    "Daemon socket changed ownership while waiting for cleanup: {}",
                    path.display()
                ));
            }
        }
        if can_connect(path, Duration::from_millis(250)).await {
            return Err(anyhow!("Daemon socket already in use: {}", path.display()));
        }
    }
    if let Some(lease) = lease {
        lease.assert_path_held(path)?;
    }
    unlink_stale_socket_with_lease(path, stale_identity, lease).await
}

#[cfg(unix)]
async fn unlink_stale_socket_with_lease(
    path: &Path,
    expected: SocketIdentity,
    lease: Option<&SocketLease>,
) -> Result<()> {
    if can_connect(path, Duration::from_millis(250)).await {
        return Err(anyhow!("Daemon socket already in use: {}", path.display()));
    }
    match socket_identity(path) {
        None => Ok(()),
        Some(current) if current == expected => {
            if let Some(lease) = lease {
                lease.assert_path_held(path)?;
            }
            std::fs::remove_file(path)?;
            Ok(())
        }
        Some(_) => Err(anyhow!(
            "Daemon socket changed ownership while waiting for cleanup: {}",
            path.display()
        )),
    }
}

/// Windows arm of [`prepare_socket_path`]: named-pipe endpoints have no
/// filesystem residue (the first listener creates the pipe), so preparing
/// the path is a no-op.
///
/// # Errors
///
/// Does not error: there is no path to prepare for a named pipe.
// The signature stays async for the shared unix callers (the await is
// the unix arm's own; the pipe arm has no path to prepare).
#[cfg(not(unix))]
#[cfg_attr(
    not(unix),
    expect(
        clippy::unused_async,
        reason = "the signature stays async for the shared unix callers; the pipe arm has no path to prepare"
    )
)]
pub async fn prepare_socket_path(_path: &Path) -> Result<()> {
    Ok(())
}

/// Remove the socket file when it still belongs to this supervisor
/// incarnation (no-op for named pipes). The remove runs best-effort under
/// the cleanup lock: contention means another daemon owns the socket path.
pub fn cleanup_socket_path(path: &Path, expected_identity: Option<SocketIdentity>) {
    if !path.exists() {
        return;
    }
    #[cfg(unix)]
    let Ok(_cleanup_lock) = pa_core::platform::LockDir::acquire(path, LOCK_STALE_AFTER) else {
        return;
    };
    if let Some(expected) = expected_identity {
        match socket_identity(path) {
            Some(current) if current == expected => {}
            _ => return,
        }
    }
    let _ = std::fs::remove_file(path);
}

/// The exit cleanup after the owner's own listener is closed (the TS
/// graceful-shutdown sequence closes before cleanup). A successor's live
/// listener must survive even when a poisoned bind-time identity capture
/// names the successor's inode. A nonblocking connect can distinguish a
/// definitely closed listener (`ECONNREFUSED`) from a saturated backlog
/// (`EAGAIN` on Linux); unknown outcomes preserve the socket path. Only
/// after definite refusal may the existing cleanup lock and identity gate
/// unlink the stale, still-ours socket. TS cleanup checks identity alone,
/// so the poisoned-capture case remains a disclosed TS difference.
///
/// A caller without a captured identity never unlinks: `None` skips
/// `cleanup_socket_path`'s inode gate, so a replacement that binds the
/// path between this probe and that remove would lose its live file to
/// an identity-less unlink. The worker's exit paths wait for the serve
/// handshake's confirmation - which always follows the identity capture -
/// so a registration-refusal exit inside the bind->capture window still
/// reads its own captured identity; `None` reaches here only from exits
/// before the bind (no listener, no file) or from platforms without a
/// file identity (named pipes), and the cleanup stays a no-op.
#[cfg(unix)]
pub fn cleanup_socket_path_after_close(path: &Path, expected_identity: Option<SocketIdentity>) {
    if expected_identity.is_none()
        || !path.exists()
        || !pa_types::platform::transport::unix_listener_definitely_closed(path)
    {
        return;
    }
    cleanup_socket_path(path, expected_identity);
}

#[cfg(not(unix))]
pub fn cleanup_socket_path_after_close(_path: &Path, _expected_identity: Option<SocketIdentity>) {}

/// Restrict the bound socket file to its owner (Unix mode 0o600; Windows
/// named pipes use ACLs on the pipe object instead).
pub fn restrict_socket_path(path: &Path) {
    let _ = pa_core::platform::perms::restrict_file(path);
}

/// The bind-capture gap seam (the `PA_DAEMON_EVENT_LOG` seam family): a
/// replacement landing between the bind and the bind-time identity capture
/// poisons the captured identity - the exact residual the
/// close-listener exit cleanup exists to survive. Production leaves the
/// gap unset, so the bind and the capture stay back-to-back; the
/// poisoned-capture oracle sets the gap so the replacement provably lands
/// in the window instead of racing microseconds.
pub const BIND_CAPTURE_GAP_ENV: &str = "PA_DAEMON_BIND_CAPTURE_GAP_MS";

/// Sleep the bounded bind-capture fault-injection gap in debug builds only.
/// Production binaries never pause startup between bind and identity capture.
pub async fn bind_capture_gap() {
    #[cfg(debug_assertions)]
    if let Ok(raw) = std::env::var(BIND_CAPTURE_GAP_ENV)
        && let Ok(ms @ 1..=2_000) = raw.parse::<u64>()
    {
        tokio::time::sleep(Duration::from_millis(ms)).await;
    }
}
