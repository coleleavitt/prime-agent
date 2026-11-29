//! Auth storage backend: locked JSON file (0o600, atomic writes).

use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard, OnceLock};

use anyhow::Result;
use pa_types::sync::MutexExt;

use super::types::AuthStorageData;

mod unsaved;

use unsaved::KeptRefreshes;

/// Where [`FileAuthStorageBackend::keep_unsaved_refresh`] kept a refreshed
/// credential the document could not take.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UnsavedRefreshKept {
    /// In this process and in this recovery file (owner-only, beside the
    /// document), which every process sharing the document reads, as does
    /// the next start.
    Recoverable(PathBuf),
    /// In this process only: the recovery file could not be written either
    /// (`reason`). A file store keeps holding the provider's refresh claim,
    /// so other processes wait for the save instead of spending the dead
    /// refresh token.
    InProcess { reason: String },
    /// Nowhere: the credential serves only the request that refreshed it.
    NotKept,
}

use crate::platform::HeartbeatLock;
use crate::platform::lock_dir::LockDir as LockGuard;

/// Staleness for the sync auth lock (TS proper-lockfile default: 10s).
const STALE_AFTER: std::time::Duration = std::time::Duration::from_secs(10);

/// How long a refresh waits for one live holder of its claim (the claim's
/// heartbeat keeps a slow token fetch from being judged stale); a new holder
/// restarts the wait.
const REFRESH_CLAIM_WAIT: std::time::Duration = std::time::Duration::from_secs(60);

/// The poll interval while another process holds a refresh claim.
const REFRESH_CLAIM_RETRY: std::time::Duration = std::time::Duration::from_millis(25);

/// A provider's file beside the document (`{auth}.{kind}-{hash}`): the
/// provider id is hashed, since `mcp:<server>` ids are not portable file
/// names. Kinds: `refresh`, the file the refresh claim locks (its lock
/// directory is `{auth}.refresh-{hash}.lock`); `unsaved`, the recovery file.
fn provider_file(auth_path: &Path, kind: &str, provider_id: &str) -> PathBuf {
    use sha2::{Digest, Sha256};
    let digest = Sha256::digest(provider_id.as_bytes());
    let mut name = auth_path.as_os_str().to_os_string();
    name.push(format!(".{kind}-"));
    for byte in &digest[..8] {
        name.push(format!("{byte:02x}"));
    }
    PathBuf::from(name)
}

/// This process's kept refreshes per auth document: every store instance on
/// one file (one per session, the MCP manager's) shares them.
static KEPT: OnceLock<Mutex<HashMap<PathBuf, KeptRefreshes>>> = OnceLock::new();

pub struct FileAuthStorageBackend {
    auth_path: PathBuf,
    /// The document's stat identity as this backend last read or wrote it:
    /// detects rewrites by other processes without re-reading on every
    /// lookup.
    last_known: Mutex<Option<FileIdentity>>,
}

impl FileAuthStorageBackend {
    pub fn new(auth_path: impl Into<PathBuf>) -> Self {
        FileAuthStorageBackend {
            auth_path: auth_path.into(),
            last_known: Mutex::new(None),
        }
    }

    fn current_identity(&self) -> Option<FileIdentity> {
        fs::metadata(&self.auth_path)
            .ok()
            .and_then(|metadata| stat_identity(&metadata))
    }

    fn remember(&self, identity: Option<FileIdentity>) {
        *self
            .last_known
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = identity;
    }

    fn kept<R>(&self, f: impl FnOnce(&mut KeptRefreshes) -> R) -> R {
        let mut registry = KEPT
            .get_or_init(|| Mutex::new(HashMap::new()))
            .lock_or_recover();
        f(registry.entry(self.auth_path.clone()).or_default())
    }

    fn ensure_parent_dir(&self) -> Result<()> {
        if let Some(dir) = self.auth_path.parent()
            && !dir.exists()
        {
            fs::create_dir_all(dir)?;
            crate::platform::perms::restrict_dir(dir)?;
        }
        Ok(())
    }

    /// Exclusive create: a racing initializer must never replace saved
    /// credentials.
    fn ensure_file_exists(&self) -> Result<()> {
        let mut options = fs::OpenOptions::new();
        options.create_new(true).write(true);
        crate::platform::perms::set_private_mode(&mut options);
        match options.open(&self.auth_path) {
            Ok(mut file) => {
                // The TS initializer writes exactly "{}".
                use std::io::Write;
                let _ = file.write_all(b"{}");
            }
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(error) => return Err(error.into()),
        }
        Ok(())
    }

    /// TS `acquireLockSyncWithRetry`: 10 attempts, 20ms apart, retrying only
    /// contention (ELOCKED); other errors fail fast.
    fn acquire_lock(&self) -> Result<LockGuard> {
        let mut last_error: Option<std::io::Error> = None;
        for _ in 1..=10 {
            match LockGuard::acquire(&self.auth_path, STALE_AFTER) {
                Ok(guard) => return Ok(guard),
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                    if last_error.is_none() {
                        last_error = Some(error);
                    }
                }
                Err(error) => return Err(error.into()),
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        Err(anyhow::anyhow!(
            "Failed to acquire auth storage lock: {}",
            last_error.map_or_else(|| "busy".into(), |e| e.to_string())
        ))
    }
}

/// Same-process serialization for one auth document.
///
/// TS's synchronous auth lock runs on one thread, so same-process calls never
/// contend; the threaded Rust engine would pay the 10x20ms retry against itself.
/// The file protocol is the correctness mechanism.
fn process_lock(path: &Path) -> MutexGuard<'static, ()> {
    static LOCKS: OnceLock<Mutex<HashMap<PathBuf, &'static Mutex<()>>>> = OnceLock::new();
    let registry = LOCKS.get_or_init(|| Mutex::new(HashMap::new()));
    let lock = {
        let mut registry = registry.lock_or_recover();
        *registry
            .entry(path.to_path_buf())
            .or_insert_with(|| Box::leak(Box::new(Mutex::new(()))))
    };
    lock.lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// The stat identity a cached read is validated against: every writer renames the document in
/// place, so a matching identity means the cached content is byte-identical to a locked read now.
#[derive(Clone, Copy, PartialEq, Eq)]
struct FileIdentity {
    dev: u64,
    ino: u64,
    mtime_sec: i64,
    mtime_nsec: i64,
    len: u64,
}

#[expect(
    clippy::unnecessary_wraps,
    reason = "the fallible non-Unix twin pins the Option shape across platforms - unwrapping only this arm would split the contract"
)]
#[cfg(unix)]
fn stat_identity(metadata: &fs::Metadata) -> Option<FileIdentity> {
    use std::os::unix::fs::MetadataExt;
    Some(FileIdentity {
        dev: metadata.dev(),
        ino: metadata.ino(),
        mtime_sec: metadata.mtime(),
        mtime_nsec: metadata.mtime_nsec(),
        len: metadata.len(),
    })
}

#[cfg(windows)]
fn stat_identity(metadata: &fs::Metadata) -> Option<FileIdentity> {
    let modified = metadata.modified().ok()?;
    let since = modified.duration_since(std::time::UNIX_EPOCH).ok()?;
    Some(FileIdentity {
        dev: 0,
        ino: 0,
        mtime_sec: since.as_secs() as i64,
        mtime_nsec: i64::from(since.subsec_nanos()),
        len: metadata.len(),
    })
}

#[cfg(not(any(unix, windows)))]
fn stat_identity(_metadata: &fs::Metadata) -> Option<FileIdentity> {
    None
}

/// One validated document read held in the process-wide read-through cache.
struct CachedRead {
    identity: FileIdentity,
    content: String,
}

/// Validated content per auth document: the read-through cache for
/// [`FileAuthStorageBackend::read`]. A stat identity that no longer matches simply misses.
static READ_CACHE: OnceLock<Mutex<HashMap<PathBuf, CachedRead>>> = OnceLock::new();

fn read_cache() -> &'static Mutex<HashMap<PathBuf, CachedRead>> {
    READ_CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

/// Locked read/modify/write over the auth document: `with_lock`'s `update`
/// returns `(result, next)`; `next: Some` writes it back atomically.
impl FileAuthStorageBackend {
    /// On a hit, one `stat` and the cached content; on a miss, the full
    /// locked protocol cycle, which also populates the cache.
    ///
    /// # Errors
    ///
    /// Returns the lock, read or cache-population failure.
    pub fn read(&self) -> Result<Option<String>> {
        let _process_guard = process_lock(&self.auth_path);
        let now_identity = self.current_identity();
        if let Some(identity) = now_identity {
            let cache = read_cache()
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if let Some(entry) = cache.get(&self.auth_path)
                && entry.identity == identity
            {
                self.remember(Some(identity));
                return Ok(Some(entry.content.clone()));
            }
        }
        self.ensure_parent_dir()?;
        self.ensure_file_exists()?;
        // A read can arrive before the initializer created the document,
        // so re-stat for the identity that pairs with this read.
        let now_identity = self.current_identity();
        let guard = self.acquire_lock()?;
        // TS `withLock` reads through `readFileSync` and propagates its
        // failures (auth-storage.ts:203): an unreadable document is an
        // ERROR, never an empty store — a failed read is not a logout.
        // Only a file that is genuinely absent reads as `None`.
        let content = if self.auth_path.exists() {
            Some(fs::read_to_string(&self.auth_path)?)
        } else {
            None
        };
        drop(guard);
        self.remember(now_identity);
        if let (Some(identity), Some(content)) = (now_identity, content.as_deref()) {
            read_cache()
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .insert(
                    self.auth_path.clone(),
                    CachedRead {
                        identity,
                        content: content.to_string(),
                    },
                );
        }
        Ok(content)
    }

    /// Run `update` over the document under the cross-process lock.
    ///
    /// # Errors
    ///
    /// Returns the lock, read, `update` or atomic-write failure.
    pub fn with_lock(
        &self,
        update: &mut dyn FnMut(Option<String>) -> Result<((), Option<String>)>,
    ) -> Result<()> {
        let _process_guard = process_lock(&self.auth_path);
        self.ensure_parent_dir()?;
        self.ensure_file_exists()?;
        let guard = self.acquire_lock()?;
        let identity_before_read = self.current_identity();
        // The TS read arm: `readFileSync` failures propagate
        // (auth-storage.ts:246), only a genuinely absent file reads as
        // `None`.
        let current = if self.auth_path.exists() {
            Some(fs::read_to_string(&self.auth_path)?)
        } else {
            None
        };
        let ((), next) = update(current)?;
        if let Some(next) = next {
            super::super::settings::storage::atomic_write_with(
                &self.auth_path,
                &next,
                super::super::settings::storage::AtomicWriteOptions { fsync: true },
            )?;
            self.remember(self.current_identity());
        } else {
            self.remember(identity_before_read);
        }
        drop(guard);
        Ok(())
    }

    /// Claim the refresh for `provider_id`, `None` while another holder has it.
    ///
    /// # Errors
    ///
    /// Returns the claim file's failure.
    pub fn claim_refresh(&self, provider_id: &str) -> Result<Option<HeartbeatLock>> {
        // This process already holds it for an unsaved refresh; the
        // in-process flight gate serializes the refreshes here.
        if self.kept(|kept| kept.holds_claim(provider_id)) {
            return Ok(None);
        }
        self.ensure_parent_dir()?;
        let claim = provider_file(&self.auth_path, "refresh", provider_id);
        let lock_path = LockGuard::path_for(&claim);
        let mut holder = None;
        let mut deadline = std::time::Instant::now() + REFRESH_CLAIM_WAIT;
        loop {
            match LockGuard::acquire_owned(&claim, STALE_AFTER) {
                Ok(lock) => return Ok(Some(lock.with_heartbeat(STALE_AFTER / 2))),
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                    let current = LockGuard::holder_at(&lock_path);
                    if current.is_some() && current != holder {
                        holder = current;
                        deadline = std::time::Instant::now() + REFRESH_CLAIM_WAIT;
                    } else if std::time::Instant::now() >= deadline {
                        anyhow::bail!(
                            "the OAuth refresh claim is held by another process: {}",
                            lock_path.display()
                        );
                    }
                    std::thread::sleep(REFRESH_CLAIM_RETRY);
                }
                Err(error) => return Err(error.into()),
            }
        }
    }

    /// The recovery file is written under the claim, with the document's
    /// owner-only mode and atomic rename; once it lands the claim is
    /// released, since other processes re-check it before refreshing.
    pub fn keep_unsaved_refresh(
        &self,
        provider_id: &str,
        content: &str,
        claim: Option<HeartbeatLock>,
    ) -> UnsavedRefreshKept {
        let recovery = provider_file(&self.auth_path, "unsaved", provider_id);
        let replaced = self.kept(|kept| kept.keep(provider_id, content.to_owned(), claim));
        drop(replaced);
        match super::super::settings::storage::atomic_write(&recovery, content) {
            Ok(()) => {
                let released = self.kept(|kept| kept.release_claim(provider_id));
                drop(released);
                UnsavedRefreshKept::Recoverable(recovery)
            }
            Err(error) => UnsavedRefreshKept::InProcess {
                reason: error.to_string(),
            },
        }
    }

    pub fn unsaved_refreshes(&self, provider_id: &str) -> Vec<String> {
        let recovered =
            fs::read_to_string(provider_file(&self.auth_path, "unsaved", provider_id)).ok();
        self.kept(|kept| {
            if let Some(content) = &recovered {
                kept.adopt(provider_id, content);
            }
            let mut copies: Vec<String> = kept.content(provider_id).into_iter().collect();
            copies.extend(recovered.filter(|content| !copies.contains(content)));
            copies
        })
    }

    pub fn unsaved_refreshes_due(&self) -> Vec<String> {
        self.kept(KeptRefreshes::due)
    }

    /// The recovery file is removed only under the provider's claim (a
    /// refresh writing a newer copy holds it); when another holder has it,
    /// the file stays for a later forget, superseded and so never served.
    pub fn forget_unsaved_refresh(&self, provider_id: &str, content: &str) {
        let forgotten = self.kept(|kept| kept.forget(provider_id, content));
        let recovery = provider_file(&self.auth_path, "unsaved", provider_id);
        let holds = |path: &Path| fs::read_to_string(path).ok().as_deref() == Some(content);
        if holds(&recovery) {
            let held = forgotten.as_ref().is_some_and(|kept| kept.claim.is_some());
            let claim = (!held)
                .then(|| {
                    LockGuard::acquire_owned(
                        &provider_file(&self.auth_path, "refresh", provider_id),
                        STALE_AFTER,
                    )
                    .ok()
                })
                .flatten();
            if (held || claim.is_some()) && holds(&recovery) {
                let _ = fs::remove_file(&recovery);
            }
        }
        drop(forgotten);
    }

    pub fn changed_externally(&self) -> bool {
        let Some(last) = *self
            .last_known
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
        else {
            return false;
        };
        // A removed document changed too.
        self.current_identity() != Some(last)
    }
}

/// Parse an auth document; invalid JSON or a non-object root is a load error
/// (the TS throws too).
///
/// # Errors
///
/// Returns an error when the content is not valid JSON or its root is not a JSON object.
pub fn parse_storage_data(content: Option<&str>) -> Result<AuthStorageData> {
    let content = content.filter(|content| !content.is_empty());
    let Some(content) = content else {
        return Ok(AuthStorageData::default());
    };
    let value: serde_json::Value = serde_json::from_str(content)?;
    let serde_json::Value::Object(map) = value else {
        anyhow::bail!("Invalid auth storage: expected a JSON object");
    };
    Ok(AuthStorageData(map))
}
