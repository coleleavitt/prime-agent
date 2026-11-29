//! Session leases: one process may host one runtime per canonical session
//! file — a lease is `<agent-dir>/session-leases/<sha256(path)>.lock`
//! containing `owner.json`, acquired by an atomic rename; stale owners are
//! reclaimed, and a guard lock serializes lease updates.

use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use anyhow::{Result, anyhow};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

pub const SESSION_LEASES_ENABLED_ENV: &str = "PRIME_AGENT_INTERNAL_SESSION_LEASES";
pub const SESSION_LEASE_OWNER_ID_ENV: &str = "PRIME_AGENT_INTERNAL_SESSION_LEASE_OWNER_ID";

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct LeaseOwner {
    version: u32,
    token: String,
    pid: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    process_start_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    active_session_id: Option<String>,
    session_path: String,
    created_at: String,
}

/// Error matching the TS wire shape (`session_already_active`): `Display`
/// keeps the TS message byte-identical; the rendering lives in
/// [`crate::hold_refusal`].
#[derive(Debug, thiserror::Error)]
#[error("Session is already active in {owner}: {session_path}")]
pub struct SessionAlreadyActiveError {
    pub session_path: String,
    pub active_session_id: Option<String>,
    pub owner: String,
    /// The live holder's pid: what the refusal's holder classification
    /// resolves into a product flavor.
    pub holder_pid: Option<u32>,
}

impl SessionAlreadyActiveError {
    /// The typed wire info for the refusal (`session_already_active`,
    /// the TS `serializeDaemonError` shape).
    #[must_use]
    pub fn error_info(&self) -> pa_types::daemon::DaemonErrorInfo {
        pa_types::daemon::DaemonErrorInfo::SessionAlreadyActive {
            session_path: self.session_path.clone(),
            active_session_id: self.active_session_id.clone(),
        }
    }

    fn for_owner(session_path: &str, owner: Option<&LeaseOwner>) -> Self {
        SessionAlreadyActiveError {
            session_path: session_path.to_string(),
            active_session_id: owner
                .and_then(|o| o.active_session_id.clone())
                .filter(|id| !id.is_empty()),
            // An owner without a session id is still identifiable by its pid.
            owner: owner
                .and_then(|o| o.active_session_id.clone())
                .filter(|id| !id.is_empty())
                .or_else(|| owner.map(|o| format!("another process (pid {})", o.pid)))
                .unwrap_or_else(|| "another process".to_string()),
            holder_pid: owner.map(|o| o.pid),
        }
    }
}

/// The canonical spelling of a session path that may not exist yet: the
/// nearest existing ancestor is canonicalized and the missing tail rejoined,
/// so a lease taken before the file (or its directory) exists names the same
/// path the file canonicalizes to once created.
#[must_use]
pub fn canonical_session_path(path: &Path) -> PathBuf {
    let mut missing = Vec::new();
    let mut existing = path;
    loop {
        if let Ok(canonical) = existing.canonicalize() {
            return missing
                .iter()
                .rev()
                .fold(canonical, |joined, part| joined.join(part));
        }
        match (existing.parent(), existing.file_name()) {
            (Some(parent), Some(name)) => {
                missing.push(name);
                existing = parent;
            }
            _ => return path.to_path_buf(),
        }
    }
}

/// `proc:<starttime>` start identity (TS `getProcessStartId`); shared with
/// pa-core through `pa_types::platform`.
#[must_use]
pub fn get_process_start_id(pid: u32) -> Option<String> {
    pa_types::platform::process::process_start_id(pid)
}

/// True only for a process that is actually running: zombies do not count.
///
/// # Errors
///
/// Returns an error when the platform cannot answer the liveness check.
pub fn is_process_alive(pid: u32) -> anyhow::Result<bool> {
    pa_types::platform::process::is_process_alive(pid)
}

fn lease_directory(agent_dir: &Path, session_path: &Path) -> PathBuf {
    let canonical = canonical_session_path(session_path);
    let key = Sha256::digest(canonical.to_string_lossy().as_bytes())
        .iter()
        .fold(String::new(), |mut key, b| {
            use std::fmt::Write;
            write!(key, "{b:02x}").expect("write to String");
            key
        });
    agent_dir.join("session-leases").join(format!("{key}.lock"))
}

fn leases_enabled() -> bool {
    matches!(
        std::env::var(SESSION_LEASES_ENABLED_ENV).as_deref(),
        Ok("1" | "true" | "yes")
    )
}

fn read_owner(directory: &Path) -> Result<Option<LeaseOwner>> {
    read_owner_file(&directory.join("owner.json"))
}

fn read_owner_file(owner_path: &Path) -> Result<Option<LeaseOwner>> {
    let content = match fs::read_to_string(owner_path) {
        Ok(content) => content,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error.into()),
    };
    let owner: LeaseOwner = serde_json::from_str(&content).map_err(|e| {
        anyhow!(
            "Corrupt session lease owner file: {} - {e}",
            owner_path.display()
        )
    })?;
    Ok(Some(owner))
}

fn owner_alive(owner: &LeaseOwner) -> bool {
    match is_process_alive(owner.pid) {
        Ok(true) => {}
        // A provably-dead owner is stale; an unverifiable one counts as
        // alive, like the TS lease (reclaiming a live owner is worse).
        Ok(false) => return false,
        Err(_) => return true,
    }
    match owner.process_start_id.as_deref() {
        None => true,
        Some(expected) => match get_process_start_id(owner.pid) {
            Some(current) => current == expected,
            // Unobservable identity counts as alive, like the TS lease.
            None => true,
        },
    }
}

fn lease_reclaimable(owner: Option<&LeaseOwner>) -> bool {
    owner.is_none_or(|owner| !owner_alive(owner))
}

/// Whether a failed candidate-onto-lease-directory rename means the lease
/// directory already exists (TS `isRenameTargetContention`): POSIX raises
/// EEXIST/ENOTEMPTY; Windows surfaces the same race as EPERM/EACCES, so
/// those count only when the target actually exists - a real permission
/// problem must still propagate.
fn is_rename_target_contention(
    directory: &Path,
    error: &std::io::Error,
    platform_windows: bool,
) -> bool {
    match error.kind() {
        std::io::ErrorKind::AlreadyExists | std::io::ErrorKind::DirectoryNotEmpty => true,
        std::io::ErrorKind::PermissionDenied => {
            platform_windows && directory.try_exists().unwrap_or(false)
        }
        _ => false,
    }
}

/// Total attempts before a transient stale-reclaim rename failure surfaces
/// (TS `reclaimStaleLease` caps at 8 with a `10ms * attempt` backoff).
const WIN32_RECLAIM_ATTEMPTS: u32 = 8;

/// Whether a failed stale-reclaim rename deserves another attempt, and
/// how long to wait first (`10ms * attempt`); `None` means the failure
/// surfaces. Only the win32 destination-busy family retries.
fn reclaim_retry_delay_ms(
    platform_windows: bool,
    error: &std::io::Error,
    attempt: u32,
) -> Option<u64> {
    if !platform_windows || attempt >= WIN32_RECLAIM_ATTEMPTS {
        return None;
    }
    let transient = error.kind() == std::io::ErrorKind::PermissionDenied
        || matches!(error.raw_os_error(), Some(32 | 33));
    transient.then(|| 10 * u64::from(attempt))
}

/// The prefix of an owner record a reclaim moved aside inside its lease directory:
/// `owner.json.reclaim-<pid>-<uuid>`, the pid being the reclaimer's.
const RECLAIM_ASIDE_PREFIX: &str = "owner.json.reclaim-";

/// Reclaim the judged lease: compare-and-reclaim that never moves a lease directory a
/// live owner may hold. The caller judged the lease whose owner token is
/// `expected_token` (`None`: a directory without an owner file). Another process can
/// take the path between that judgement and the reclaim (a guard holder stalled past
/// the stale window, `docs/tla-lifecycle.md` F2), so the owner record is moved aside
/// INSIDE the lease directory (`owner.json.reclaim-<pid>-<uuid>`) and compared there:
/// the directory stays non-empty the whole time, so no acquirer's
/// `rename(candidate, lease)` can take the path while a record that was not judged is
/// out of place. A judged record is removed, then the directory with a non-recursive
/// `rmdir` (an acquirer that renamed onto the emptied directory keeps its lease); any
/// other record is linked back. Returns whether the path is now free.
fn reclaim_stale(directory: &Path, expected_token: Option<&str>) -> bool {
    let owner = directory.join("owner.json");
    let aside = directory.join(format!(
        "{RECLAIM_ASIDE_PREFIX}{}-{}",
        std::process::id(),
        uuid::Uuid::new_v4().simple()
    ));
    let platform_windows = cfg!(windows);
    let mut attempt = 1;
    loop {
        match fs::rename(&owner, &aside) {
            Ok(()) => {
                let judged = read_owner_file(&aside).is_ok_and(|owner| {
                    owner.as_ref().map(|owner| owner.token.as_str()) == expected_token
                });
                if !judged {
                    // Not the lease that was judged: its record goes back where it was.
                    restore_aside_owner(&aside, &owner);
                    return false;
                }
                let _ = fs::remove_file(&aside);
                return remove_empty_lease_dir(directory);
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return reclaim_ownerless(directory, expected_token);
            }
            Err(error) => match reclaim_retry_delay_ms(platform_windows, &error, attempt) {
                Some(delay) => {
                    std::thread::sleep(Duration::from_millis(delay));
                    attempt += 1;
                }
                None => return false,
            },
        }
    }
}

/// Put a moved-aside owner record back without overwriting one already in place.
fn restore_aside_owner(aside: &Path, owner: &Path) {
    match fs::hard_link(aside, owner) {
        Ok(()) => {
            let _ = fs::remove_file(aside);
        }
        // Never replace a record that is already back.
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
        // A filesystem without hard links: the rename is the only way back.
        Err(_) => {
            let _ = fs::rename(aside, owner);
        }
    }
}

/// `rmdir` the emptied lease directory: an acquirer that renamed its lease onto it
/// first keeps it (`ENOTEMPTY`). Whether the path is free.
fn remove_empty_lease_dir(directory: &Path) -> bool {
    match fs::remove_dir(directory) {
        Ok(()) => true,
        Err(error) => error.kind() == std::io::ErrorKind::NotFound,
    }
}

/// The reclaim of a lease path with no owner record: gone already, emptied by
/// another reclaim, hollow (a reclaim's record is aside), or ownerless.
fn reclaim_ownerless(directory: &Path, expected_token: Option<&str>) -> bool {
    let entries = match fs::read_dir(directory) {
        Ok(entries) => entries,
        Err(error) => return error.kind() == std::io::ErrorKind::NotFound,
    };
    let paths: Vec<PathBuf> = entries.flatten().map(|entry| entry.path()).collect();
    let asides: Vec<(&PathBuf, String)> = paths
        .iter()
        .filter_map(|path| {
            let name = path.file_name()?.to_string_lossy().into_owned();
            name.starts_with(RECLAIM_ASIDE_PREFIX)
                .then_some((path, name))
        })
        .collect();
    if !asides.is_empty() {
        // A hollow lease. A live reclaimer is still comparing: leave it. A dead one's
        // record goes back, so the next judgement sees the real owner.
        for (aside, name) in asides {
            if aside_reclaimer_is_dead(&name) {
                restore_aside_owner(aside, &directory.join("owner.json"));
            }
        }
        return false;
    }
    if paths.is_empty() {
        return remove_empty_lease_dir(directory);
    }
    // An ownerless directory with other content (never written by this code): it
    // cannot be a live lease, and a non-empty directory cannot be renamed onto.
    if expected_token.is_some() {
        return false;
    }
    let stale = directory.with_extension(format!(
        "lock.stale-{}-{}",
        std::process::id(),
        uuid::Uuid::new_v4().simple()
    ));
    if fs::rename(directory, &stale).is_err() {
        return false;
    }
    if read_owner(&stale).is_ok_and(|owner| owner.is_none()) {
        let _ = fs::remove_dir_all(&stale);
        return true;
    }
    let _ = fs::rename(&stale, directory);
    false
}

/// Whether the reclaimer that left `name` (`owner.json.reclaim-<pid>-<uuid>`) is
/// provably dead: an unparsable or unverifiable one counts as alive.
fn aside_reclaimer_is_dead(name: &str) -> bool {
    name.strip_prefix(RECLAIM_ASIDE_PREFIX)
        .and_then(|rest| rest.split('-').next())
        .and_then(|pid| pid.parse::<u32>().ok())
        .is_some_and(|pid| is_process_alive(pid).is_ok_and(|alive| !alive))
}

/// The guard directory this holder created, pinned by an open descriptor (unix): the
/// inode cannot be reused while it is open, so a holder whose guard was stolen while
/// it stalled past the stale window removes only its own guard, never the thief's
/// (`docs/tla-lifecycle.md` F2; [`crate::socket::SocketLease`] pins its lock the same way).
struct HeldGuard {
    path: PathBuf,
    #[cfg(unix)]
    pinned: Option<(fs::File, (u64, u64))>,
}

impl HeldGuard {
    fn pin(path: PathBuf) -> Self {
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            let pinned = fs::File::open(&path).ok().and_then(|dir| {
                let metadata = dir.metadata().ok()?;
                Some((dir, (metadata.dev(), metadata.ino())))
            });
            Self { path, pinned }
        }
        #[cfg(not(unix))]
        Self { path }
    }

    fn release(self) {
        #[cfg(unix)]
        if let Some((_dir, identity)) = &self.pinned {
            use std::os::unix::fs::MetadataExt;
            let current = fs::symlink_metadata(&self.path)
                .ok()
                .map(|metadata| (metadata.dev(), metadata.ino()));
            if current != Some(*identity) {
                return;
            }
        }
        let _ = fs::remove_dir_all(&self.path);
    }
}

/// A guard older than this is stale and gets reclaimed (TS `stale: 5000`).
const STALE_GUARD_AFTER: Duration = Duration::from_secs(5);

/// Attempts before a fast guard acquisition surfaces its failure: the TS
/// `withLeaseGuard` budget of 100 retries at ~12ms.
const FAST_GUARD_ATTEMPTS: u32 = 100;

/// Wait past the stale window, covering the retry cadence between a
/// stale reclaim and the next acquisition attempt.
const THROUGH_STALE_SLACK: Duration = Duration::from_millis(500);

/// How long `release` drains an append already inside its write before the
/// lease directory is removed anyway: appends are file writes at most, so
/// this bounds a wedged device, not a normal turn.
const APPEND_DRAIN_AFTER: Duration = Duration::from_secs(10);

/// How long a guard acquisition waits for a foreign holder.
#[derive(Clone, Copy)]
enum GuardWait {
    /// The fast budget: the release path holds the guard only for
    /// sub-millisecond bookkeeping; a longer-busy guard fails fast.
    Fast,
    /// Outlast the stale window: a holder killed mid-mutation can never
    /// release its guard, so the acquisition survives until the reclaim.
    ThroughStale,
}

/// Serialize lease-directory mutations with a guard directory lock: a
/// bare `<lease>.guard` directory (it must stay empty — TS reclaims a
/// foreign guard by rmdir); only the `STALE_GUARD_AFTER` mtime window
/// reclaims one left by a dead holder.
fn with_lease_guard<T>(
    directory: &Path,
    wait: GuardWait,
    action: impl FnOnce() -> Result<T>,
) -> Result<T> {
    let guard = PathBuf::from(format!("{}.guard", directory.display()));
    let deadline = match wait {
        GuardWait::Fast => None,
        GuardWait::ThroughStale => {
            Some(std::time::Instant::now() + STALE_GUARD_AFTER + THROUGH_STALE_SLACK)
        }
    };
    let mut acquired = false;
    let mut attempt = 0u32;
    loop {
        match fs::create_dir(&guard) {
            Ok(()) => {
                acquired = true;
                break;
            }
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
                // Every contention consumes the budget, stale or not: a
                // reclaim that keeps failing must burn out instead of
                // spinning past the deadline.
                attempt += 1;
                let exhausted = match deadline {
                    Some(deadline) => std::time::Instant::now() >= deadline,
                    None => attempt >= FAST_GUARD_ATTEMPTS,
                };
                if exhausted {
                    break;
                }
                // Stale guard: a holder that died without cleanup. The
                // bare guard carries no holder identity, so the lease's
                // owner is the stand-in: steal only when the owner is
                // provably dead (a live owner may hold the guard mid-release).
                if crate::paths::mtime_age(&guard).is_some_and(|age| age > STALE_GUARD_AFTER)
                    && match read_owner(directory) {
                        Ok(Some(owner)) => !owner_alive(&owner),
                        Ok(None) => true,
                        Err(_) => false,
                    }
                    && fs::remove_dir_all(&guard).is_ok()
                {
                    continue;
                }
                std::thread::sleep(Duration::from_millis(10 + u64::from(attempt % 5)));
            }
            Err(error) => return Err(error.into()),
        }
    }
    if !acquired {
        return Err(anyhow!(
            "Could not coordinate session lease: {}",
            directory.display()
        ));
    }
    let held = HeldGuard::pin(guard);
    let result = action();
    held.release();
    result
}

/// A held session lease; release removes the directory when still owned.
#[derive(Debug)]
pub struct SessionLease {
    pub session_path: PathBuf,
    /// The path form the holder opened the file by: the process's window
    /// and scan caches key the file by it, so the release flushes both
    /// under it (`session_path` is the canonical identity; a symlinked
    /// sessions dir or macOS `/var` makes the two differ).
    opened_path: PathBuf,
    directory: PathBuf,
    token: String,
    released: std::sync::atomic::AtomicBool,
    /// Appends between `append`'s released-check and its write: `release`
    /// drains this before removing the lease directory, so no row lands
    /// behind a successor's acquire.
    append_in_flight: std::sync::atomic::AtomicUsize,
}

impl SessionLease {
    /// Write both sidecars while the lease is still held: the window
    /// snapshot (current by construction) and the info sidecar, whose scan
    /// state this folds current — rows appended since the last read (the
    /// close's own final rows) fold here instead of at the next open.
    /// Best-effort like the window flush: only the lease holder writes,
    /// and a failed write costs the next open its warm resume, nothing
    /// more. `release` runs this before the reclaim; the orphan exit,
    /// which keeps its lease through process death, runs it alone.
    pub(crate) fn write_sidecars(&self) {
        let _ = pa_core::session::window::flush_cache(&self.opened_path);
        let _ = crate::session_store::read_session_info(&self.opened_path);
        crate::session_store::persist_info_sidecar(&self.opened_path);
    }

    pub fn release(&self) {
        if self
            .released
            .swap(true, std::sync::atomic::Ordering::SeqCst)
        {
            return;
        }
        // Fence against a concurrent append: one already past its
        // released-check must land before the lease directory is removed,
        // or its row reaches the file after a successor acquires and the
        // window cache certifies a generation the new owner never saw.
        // New appends are refused from the swap above; this only drains
        // writes already in flight.
        let drain_deadline = Instant::now() + APPEND_DRAIN_AFTER;
        while self
            .append_in_flight
            .load(std::sync::atomic::Ordering::SeqCst)
            > 0
            && Instant::now() < drain_deadline
        {
            std::thread::yield_now();
        }
        self.write_sidecars();
        let _ = with_lease_guard(&self.directory, GuardWait::Fast, || {
            if let Ok(Some(owner)) = read_owner(&self.directory)
                && owner.token == self.token
            {
                reclaim_stale(&self.directory, Some(&self.token));
            }
            Ok(())
        });
    }
}

impl Drop for SessionLease {
    fn drop(&mut self) {
        self.release();
    }
}

/// Counts an admitted mutation through errors and unwinding. This participates
/// in the existing bounded release drain; it does not extend its deadline.
struct OwnedMutationFlight<'a>(&'a std::sync::atomic::AtomicUsize);

impl Drop for OwnedMutationFlight<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
    }
}

impl SessionLease {
    pub(crate) fn acquire_target(&self, path: &Path) -> Result<std::sync::Arc<Self>> {
        let agent_dir = self
            .directory
            .parent()
            .and_then(Path::parent)
            .expect("lease directory has agent root");
        acquire_runtime_session_lease(path, agent_dir).map(std::sync::Arc::new)
    }

    /// Hold the existing append admission fence across proof, mutation and sync.
    /// Release retains its existing ten-second drain policy: a wedged IO call
    /// or suspended process beyond that bound is not absolute handoff safety.
    pub(crate) fn with_owned_mutation<T>(
        &self,
        path: &Path,
        action: impl FnOnce() -> Result<T>,
    ) -> Result<T> {
        self.append_in_flight
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let _flight = OwnedMutationFlight(&self.append_in_flight);
        anyhow::ensure!(
            !self.released.load(std::sync::atomic::Ordering::SeqCst)
                && canonical_session_path(path) == self.session_path,
            "session lease does not own append target"
        );
        action()
    }

    pub(crate) fn append(&self, path: &Path, bytes: &[u8]) -> Result<()> {
        self.with_owned_mutation(path, || {
            pa_core::session::window::append_cached(
                path,
                bytes,
                pa_core::session::window::AppendOwnership::SessionLeaseHeld,
            )?;
            Ok(())
        })
    }
}

/// The live owner of a session file's runtime lease, when one exists: the
/// process identity another supervisor — or a surviving worker of any
/// daemon sharing this agent dir — would collide with.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LiveLeaseOwner {
    pub pid: u32,
    /// The owner's recorded active session id: the holder identity the
    /// session-hold refusal names.
    pub active_session_id: Option<String>,
}

/// Whether a live process holds the session file's runtime lease: read
/// the shared `session-leases` record (never acquiring, never reclaiming);
/// a dead, missing, or unreadable owner answers `None`.
#[must_use]
pub fn live_lease_owner(agent_dir: &Path, session_path: &Path) -> Option<LiveLeaseOwner> {
    let directory = lease_directory(agent_dir, session_path);
    let owner = read_owner(&directory).ok()??;
    if !owner_alive(&owner) {
        return None;
    }
    Some(LiveLeaseOwner {
        pid: owner.pid,
        active_session_id: owner.active_session_id.filter(|id| !id.is_empty()),
    })
}

/// Acquire the lease for one session file. Returns `None` when leases are
/// disabled (default) or `session_path` is empty.
///
/// # Errors
///
/// Returns an error when the runtime acquire fails (another live owner,
/// a busy guard past its budget, or unwritable lease files).
pub fn acquire_session_lease(
    session_path: Option<&Path>,
    agent_dir: &Path,
) -> Result<Option<SessionLease>> {
    let Some(session_path) = session_path.filter(|p| !p.as_os_str().is_empty()) else {
        return Ok(None);
    };
    if !leases_enabled() {
        return Ok(None);
    }
    acquire_runtime_session_lease(session_path, agent_dir).map(Some)
}

/// Acquire mandatory runtime ownership before opening or writing a
/// session: the runtime acquire the daemon's workers use. The CLI print-mode
/// guard shares it, so a resume either atomically owns the file or answers
/// the refusal.
///
/// # Errors
///
/// Returns an error when another live owner holds the lease, the guard
/// stays busy past its budget, or the lease files cannot be created.
pub fn acquire_runtime_session_lease(
    session_path: &Path,
    agent_dir: &Path,
) -> Result<SessionLease> {
    let canonical = canonical_session_path(session_path);
    let root = agent_dir.join("session-leases");
    fs::create_dir_all(&root)?;
    let directory = lease_directory(agent_dir, &canonical);

    // The open path outlasts the stale window (see `GuardWait::ThroughStale`).
    with_lease_guard(&directory, GuardWait::ThroughStale, || {
        for _ in 0..3 {
            let token = uuid::Uuid::new_v4().to_string();
            let candidate = directory.with_extension(format!(
                "lock.candidate-{}-{}",
                std::process::id(),
                uuid::Uuid::new_v4().simple()
            ));
            fs::create_dir_all(&candidate)?;
            let owner = LeaseOwner {
                version: 1,
                token: token.clone(),
                pid: std::process::id(),
                process_start_id: get_process_start_id(std::process::id()),
                active_session_id: std::env::var(SESSION_LEASE_OWNER_ID_ENV).ok(),
                session_path: canonical.to_string_lossy().to_string(),
                created_at: crate::util::now_iso(),
            };
            let owner_path = candidate.join("owner.json");
            fs::write(&owner_path, serde_json::to_string_pretty(&owner)? + "\n")?;
            match fs::rename(&candidate, &directory) {
                Ok(()) => {
                    return Ok(SessionLease {
                        session_path: canonical.clone(),
                        opened_path: session_path.to_path_buf(),
                        directory: directory.clone(),
                        token,
                        released: std::sync::atomic::AtomicBool::new(false),
                        append_in_flight: std::sync::atomic::AtomicUsize::new(0),
                    });
                }
                Err(error) => {
                    let _ = fs::remove_dir_all(&candidate);
                    if error.kind() == std::io::ErrorKind::NotFound {
                        continue;
                    }
                    if is_rename_target_contention(&directory, &error, cfg!(windows)) {
                        let existing = read_owner(&directory)?;
                        if !lease_reclaimable(existing.as_ref()) {
                            return Err(SessionAlreadyActiveError::for_owner(
                                &canonical.to_string_lossy(),
                                existing.as_ref(),
                            )
                            .into());
                        }
                        reclaim_stale(
                            &directory,
                            existing.as_ref().map(|owner| owner.token.as_str()),
                        );
                        continue;
                    }
                    return Err(error.into());
                }
            }
        }
        let existing = read_owner(&directory)?;
        if !lease_reclaimable(existing.as_ref()) {
            return Err(SessionAlreadyActiveError::for_owner(
                &canonical.to_string_lossy(),
                existing.as_ref(),
            )
            .into());
        }
        Err(anyhow!(
            "Could not acquire session lease: {}",
            canonical.display()
        ))
    })
}

pub(crate) fn reclaim_dead_owner_leases(agent_dir: &Path) -> usize {
    let root = agent_dir.join("session-leases");
    let Ok(entries) = fs::read_dir(&root) else {
        return 0;
    };
    let mut removed = 0;
    for entry in entries.flatten() {
        let path = entry.path();
        if !entry.file_type().is_ok_and(|file_type| file_type.is_dir()) {
            continue;
        }
        let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
            continue;
        };
        if std::path::Path::new(name)
            .extension()
            .is_some_and(|extension| extension.eq_ignore_ascii_case("lock"))
        {
            let reclaimed = with_lease_guard(&path, GuardWait::Fast, || {
                let existing = read_owner(&path)?;
                Ok(lease_reclaimable(existing.as_ref())
                    && reclaim_stale(&path, existing.as_ref().map(|owner| owner.token.as_str())))
            });
            if reclaimed.unwrap_or(false) {
                removed += 1;
            }
        } else if name.contains(".lock.stale-") && fs::remove_dir_all(&path).is_ok() {
            removed += 1;
        }
    }
    removed
}
