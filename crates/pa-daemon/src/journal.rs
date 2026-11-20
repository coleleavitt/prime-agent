//! Append-only recovery journals: the worker journal records the latest
//! busy/operation state and queue snapshots.

use std::collections::HashMap;
use std::fs::{self, File, OpenOptions};
use std::io::{BufWriter, Read, Seek, SeekFrom, Write};
#[cfg(unix)]
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::Path;

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};

pub(crate) const RECOVERY_JOURNAL_SUFFIX: &str = ".recovery.jsonl";

/// The worker's orphan-process journal file suffix (TS
/// `${workerId}.orphans.jsonl`, beside the recovery journal).
pub(crate) const ORPHAN_JOURNAL_SUFFIX: &str = ".orphans.jsonl";

/// The worker's orphan-process journal path under its descriptor dir.
#[must_use]
pub(crate) fn orphan_journal_path(descriptor_dir: &Path, worker_id: &str) -> std::path::PathBuf {
    descriptor_dir.join(format!("{worker_id}{ORPHAN_JOURNAL_SUFFIX}"))
}

pub(crate) fn validate_journal_file(path: &Path) -> Result<()> {
    match fs::symlink_metadata(path) {
        Ok(metadata) => anyhow::ensure!(
            metadata.is_file() && !metadata.file_type().is_symlink(),
            "worker journal {} is not a regular, non-symlink file",
            path.display()
        ),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(error).with_context(|| format!("inspect {}", path.display())),
    }
    Ok(())
}

/// The privacy contract a keyed (cloud) journal commit demands of its
/// parent: a real (non-symlink) directory, owner-only mode bits where the
/// platform has them, and ownership by the effective user. The checks ride
/// the platform wall (`pa_core::platform::perms`). Platforms without the
/// owner/mode probes FAIL CLOSED — inherited ACLs alone are not an
/// owner-private proof.
///
/// # Errors
///
/// Returns an error when the parent cannot be inspected or violates the
/// contract, or on platforms where privacy cannot be proven.
pub(crate) fn validate_private_journal_parent(path: &Path) -> Result<()> {
    let parent = path
        .parent()
        .context("worker journal has no parent directory")?;
    let metadata = fs::symlink_metadata(parent)?;
    anyhow::ensure!(
        metadata.is_dir() && !metadata.file_type().is_symlink(),
        "worker journal parent {} must be a real private directory",
        parent.display()
    );
    #[cfg(unix)]
    {
        if let Some(mode) = pa_core::platform::perms::file_mode(parent) {
            anyhow::ensure!(
                mode == pa_core::platform::perms::PRIVATE_DIR_MODE,
                "worker journal parent {} must have mode 0700",
                parent.display()
            );
        }
        anyhow::ensure!(
            pa_core::platform::perms::owned_by_effective_user(parent),
            "worker journal parent {} must be owned by the current user",
            parent.display()
        );
        Ok(())
    }
    #[cfg(not(unix))]
    Err(anyhow::anyhow!(
        "owner-private cloud journals need a platform-proven private parent; \
         unsupported on this platform until the ACL check is proven"
    ))
}

/// Establish the journal's parent as the PINNED VERIFIED DIRECTORY
/// HANDLE through ONE strict handle-chained walk over the ORIGINAL
/// absolute parent path — establishment and placement certification
/// unified. ZERO MUTATION until verification: every component is
/// opened no-follow (`openat` + `O_NOFOLLOW` + `O_DIRECTORY`, relative
/// to the previous directory's handle) and checked BEFORE anything is
/// created or changed, so an untrusted path is refused with no side
/// effects — no component created, no mode changed, nowhere. Per
/// component: a symlink answers `ELOOP`/`ENOTDIR` and is rejected
/// outright (a symlink's owner can retarget it at will — no sticky or
/// release exception applies); a missing component is created
/// owner-only (`mkdirat`, 0700) RELATIVE TO THE VERIFIED PARENT — a
/// parent certified non-mutable grants nobody the write rights the
/// creation race would need — and re-opened no-follow; an existing
/// component must be owned by the effective user or root and not be
/// group/other-writable unless the sticky bit pins entry ownership
/// (the POSIX `/tmp` contract). The FINAL component alone is tightened
/// to the private mode through ITS verified handle when loose — the
/// only chmod, reachable only after the whole chain passed. The
/// returned handle is the walk's final directory: the certification
/// binds by construction, and every later leaf operation resolves
/// relative to that inode.
///
/// Deployment note: the strict contract now covers the keyed worker
/// journal and the seam inbox too (they share this establishment) —
/// symlinked placements (an NFS/automount HOME, an agent-dir or
/// `WORKER_RECOVERY_JOURNAL` override resolving through a link) FAIL
/// CLOSED. Callers hand over the original absolute path and
/// canonicalize ONLY legitimate platform symlinks (a temp root
/// resolving through `/var`, for example) at the call site —
/// canonicalization is a caller-side affordance for platform paths,
/// never a way to launder an attacker-controlled path: the walk
/// rejects symlink components in whatever path it receives.
///
/// # Errors
///
/// Returns an error when the path is not a normalized absolute path, a
/// component is a symlink, foreign-owned, or attacker-mutable, the
/// created NAME cannot be made durable (the containing directory sync
/// fails), or the final tighten fails.
#[cfg(unix)]
pub(crate) fn establish_private_journal_parent(path: &Path) -> Result<File> {
    establish_private_journal_parent_inner(path, None)
}

#[cfg(unix)]
fn establish_private_journal_parent_inner(
    path: &Path,
    fail_first_mkdir_sync: Option<&std::sync::atomic::AtomicBool>,
) -> Result<File> {
    use std::path::Component;
    let parent = path.parent().context("journal has no parent directory")?;
    anyhow::ensure!(
        parent.is_absolute(),
        "journal placement {} must be an absolute path",
        parent.display()
    );
    // Syntax first, before ANY directory is opened or created: a
    // malformed path (a relative or `..`-bearing input) is refused
    // with zero mutations.
    for component in parent.components() {
        match component {
            Component::Normal(_) | Component::RootDir => {}
            Component::CurDir | Component::ParentDir | Component::Prefix(_) => {
                anyhow::bail!(
                    "journal placement {} must be a normalized absolute path",
                    parent.display()
                );
            }
        }
    }
    let owner = pa_core::platform::perms::effective_uid()
        .context("the effective-uid probe is required for a private journal parent")?;
    let mut current = pa_core::platform::private_fs::open_dir_no_follow(Path::new("/"))
        .context("open the filesystem root")?;
    for component in parent.components() {
        match component {
            Component::RootDir => {}
            Component::Normal(name) => {
                let next =
                    match pa_core::platform::private_fs::open_dir_no_follow_at(&current, name) {
                        Ok(next) => next,
                        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                            // Missing component: created owner-only, relative
                            // to the VERIFIED parent — non-mutable, so no
                            // interloper holds the write rights the creation
                            // race would need.
                            pa_core::platform::private_fs::create_dir_private_at(&current, name)
                                .with_context(|| format!("create ancestor {}", name.display()))?;
                            // The created NAME is not durable until its
                            // VERIFIED containing directory is synced — an
                            // acknowledged append must never lose an
                            // ancestor to a crash. Fail closed on the
                            // sync error.
                            if let Some(fail_first_mkdir_sync) = fail_first_mkdir_sync
                                && fail_first_mkdir_sync.swap(false, Ordering::SeqCst)
                            {
                                anyhow::bail!("injected ancestor sync failure after mkdirat");
                            }
                            current
                                .sync_all()
                                .with_context(|| format!("sync ancestor {}", name.display()))?;
                            pa_core::platform::private_fs::open_dir_no_follow_at(&current, name)
                                .with_context(|| format!("open ancestor {}", name.display()))?
                        }
                        Err(error) => {
                            return Err(error)
                                .with_context(|| format!("open ancestor {}", name.display()));
                        }
                    };
                let metadata = next.metadata()?;
                anyhow::ensure!(
                    metadata.uid() == owner || metadata.uid() == 0,
                    "journal ancestor {} must be owned by the current user or root",
                    name.display()
                );
                let mode = metadata.mode();
                anyhow::ensure!(
                    mode & 0o022 == 0 || mode & 0o1000 != 0,
                    "journal ancestor {} is writable by others; the placement is not durable",
                    name.display()
                );
                current = next;
            }
            Component::CurDir | Component::ParentDir | Component::Prefix(_) => {
                anyhow::bail!(
                    "journal placement {} must be a normalized absolute path",
                    parent.display()
                );
            }
        }
    }
    // The final component alone is tightened — through ITS verified
    // handle, reachable only after the whole chain passed.
    if current.metadata()?.mode() & 0o777 != pa_core::platform::perms::PRIVATE_DIR_MODE {
        current
            .set_permissions(std::fs::Permissions::from_mode(
                pa_core::platform::perms::PRIVATE_DIR_MODE,
            ))
            .with_context(|| format!("tighten {}", parent.display()))?;
    }
    Ok(current)
}

/// The test-only entry of [`establish_private_journal_parent`]: the
/// FIRST created-ancestor directory sync fails deterministically when
/// the caller's OWN flag is set — a per-call injector with no
/// process-global state, so no concurrently running test can consume
/// it or be consumed by it.
///
/// # Errors
///
/// Returns the establishment's error, or the injected sync failure.
#[cfg(all(test, unix))]
pub(crate) fn establish_private_journal_parent_injecting(
    path: &Path,
    fail_first_mkdir_sync: &std::sync::atomic::AtomicBool,
) -> Result<File> {
    establish_private_journal_parent_inner(path, Some(fail_first_mkdir_sync))
}

#[cfg(unix)]
use std::sync::atomic::Ordering;

/// The path-based form of [`establish_private_journal_parent`] for callers
/// that do not pin the handle (the keyed worker journal and the seam
/// inbox keep their own append discipline): identical behavior, the
/// verified handle dropped.
///
/// # Errors
///
/// Returns an error when the parent cannot be created, opened, verified,
/// or tightened.
pub(crate) fn ensure_private_journal_parent(path: &Path) -> Result<()> {
    #[cfg(unix)]
    {
        drop(establish_private_journal_parent(path)?);
    }
    #[cfg(not(unix))]
    {
        let parent = path
            .parent()
            .context("worker journal has no parent directory")?;
        pa_core::platform::perms::create_dir_all_private(parent)?;
    }
    Ok(())
}

/// Move an existing journal file to a fresh, privately created inode when
/// its mode is not the private file mode: the bytes are copied verbatim
/// into a 0600 temp file (synced) and renamed over the path, so a
/// descriptor another user opened against the old loose mode keeps
/// reading only the pre-swap bytes while every later append lands in the
/// private inode. Files written by this version are 0600 from their first
/// write (every journal open uses the private creation mode); this closes
/// the window for journals written by older versions.
///
/// # Errors
///
/// Returns an error when the file cannot be read, copied, synced, or
/// renamed.
#[cfg(unix)]
pub(crate) fn ensure_private_journal_file(path: &Path) -> Result<()> {
    if pa_core::platform::perms::file_mode(path)
        .is_some_and(|mode| mode != pa_core::platform::perms::PRIVATE_FILE_MODE)
    {
        let bytes = fs::read(path).with_context(|| format!("read {}", path.display()))?;
        let temp = path.with_extension(format!("jsonl.private-{}", std::process::id()));
        let mut options = OpenOptions::new();
        options.create(true).write(true).truncate(true);
        pa_core::platform::perms::set_private_mode(&mut options);
        let mut file = options
            .open(&temp)
            .with_context(|| format!("create {}", temp.display()))?;
        file.write_all(&bytes)?;
        file.sync_all()?;
        pa_core::platform::rename_onto(&temp, path)
            .with_context(|| format!("persist {}", path.display()))?;
        if let Some(parent) = path.parent() {
            File::open(parent)?.sync_all()?;
        }
    }
    Ok(())
}

/// [`append_record`] relative to the pinned parent handle: the leaf is
/// opened with `O_NOFOLLOW` through `openat`, so neither a swapped
/// ancestor nor a replaced leaf can redirect the append. The parent is
/// synced after every append (the keyed append's belt): a newly created
/// leaf's directory entry is otherwise not crash-durable.
///
/// # Errors
///
/// Returns an error when the private open, the serialization, the write,
/// or the sync fails.
#[cfg(unix)]
pub(crate) fn append_record_at(parent: &File, leaf: &str, record: &Value) -> Result<()> {
    let mut file = pa_core::platform::private_fs::open_append_at(parent, leaf)
        .with_context(|| format!("open journal {leaf}"))?;
    let mut line = serde_json::to_string(record)?;
    line.push('\n');
    file.write_all(line.as_bytes())?;
    file.sync_all()?;
    // The keyed append's belt: a freshly created leaf's NAME is not
    // durable until its directory entry is synced.
    parent.sync_all()?;
    Ok(())
}

/// Off-unix arms of [`append_record_at`] / [`rewrite_records_at`]: the
/// private-journal contract has no platform ACL proof there, so the family
/// logs never open and every leaf write fails closed with the same reason.
///
/// # Errors
///
/// Always: the request outbox requires a platform-proven private parent.
#[cfg(not(unix))]
pub(crate) fn append_record_at(_parent: &File, _leaf: &str, _record: &Value) -> Result<()> {
    anyhow::bail!("the request outbox requires a platform-proven private parent")
}

/// See the off-unix [`append_record_at`].
///
/// # Errors
///
/// Always: the request outbox requires a platform-proven private parent.
#[cfg(not(unix))]
pub(crate) fn rewrite_records_at(_parent: &File, _leaf: &str, _records: &[Value]) -> Result<()> {
    anyhow::bail!("the request outbox requires a platform-proven private parent")
}

/// [`rewrite_records`] relative to the pinned parent handle: the temp is
/// created through `openat` (`O_NOFOLLOW`, owner-only) and renamed with
/// `renameat` — no path resolution anywhere in the swap.
///
/// # Errors
///
/// Returns an error when the temp write, the sync, or the rename fails.
#[cfg(unix)]
pub(crate) fn rewrite_records_at(parent: &File, leaf: &str, records: &[Value]) -> Result<()> {
    let temp = format!("{leaf}.tmp-{}", std::process::id());
    {
        let file = pa_core::platform::private_fs::create_replace_at(parent, &temp)
            .with_context(|| format!("create {temp}"))?;
        let mut writer = BufWriter::new(file);
        for record in records {
            let mut line = serde_json::to_string(record)?;
            line.push('\n');
            writer.write_all(line.as_bytes())?;
        }
        writer.flush()?;
        writer.get_ref().sync_all()?;
    }
    pa_core::platform::private_fs::rename_at(parent, &temp, leaf)
        .with_context(|| format!("persist {leaf}"))?;
    // Sync the directory entry so the replacement name survives a crash
    // before the old journal can be forgotten.
    parent.sync_all()?;
    Ok(())
}

/// [`ensure_private_journal_file`] relative to the pinned parent handle:
/// a legacy loose leaf moves to a fresh owner-only inode with the read,
/// the temp write, and the rename all resolved through the handle.
///
/// # Errors
///
/// Returns an error when the leaf cannot be inspected, read, copied,
/// synced, or renamed.
#[cfg(unix)]
pub(crate) fn migrate_private_journal_file_at(parent: &File, leaf: &str) -> Result<()> {
    let mut file = match pa_core::platform::private_fs::open_read_at(parent, leaf) {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error).with_context(|| format!("open {leaf}")),
    };
    if file.metadata()?.mode() & 0o777 == pa_core::platform::perms::PRIVATE_FILE_MODE {
        return Ok(());
    }
    let mut bytes = Vec::new();
    std::io::Read::read_to_end(&mut file, &mut bytes)?;
    let temp = format!("{leaf}.private-{}", std::process::id());
    let mut copy = pa_core::platform::private_fs::create_replace_at(parent, &temp)
        .with_context(|| format!("create {temp}"))?;
    copy.write_all(&bytes)?;
    copy.sync_all()?;
    pa_core::platform::private_fs::rename_at(parent, &temp, leaf)
        .with_context(|| format!("persist {leaf}"))?;
    parent.sync_all()?;
    Ok(())
}

pub(crate) fn append_record(path: &Path, record: &Value) -> Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).with_context(|| format!("create {}", parent.display()))?;
    }
    let mut options = OpenOptions::new();
    options.create(true).append(true);
    pa_core::platform::perms::set_private_mode(&mut options);
    let mut file = options
        .open(path)
        .with_context(|| format!("open journal {}", path.display()))?;
    let mut line = serde_json::to_string(record)?;
    line.push('\n');
    file.write_all(line.as_bytes())?;
    pa_core::platform::fsync(&file)?;
    Ok(())
}

/// Append several records as ONE durable write: the batch is
/// all-or-nothing; the on-disk bytes match the records appended one by one.
///
/// # Errors
///
/// Returns an error when the open, serialization, write, or sync fails;
/// the loader skips a partial write's truncated trailing lines.
pub(crate) fn append_records(path: &Path, records: &[Value]) -> Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).with_context(|| format!("create {}", parent.display()))?;
    }
    let mut options = OpenOptions::new();
    options.create(true).append(true);
    pa_core::platform::perms::set_private_mode(&mut options);
    let mut file = options
        .open(path)
        .with_context(|| format!("open journal {}", path.display()))?;
    let mut lines = Vec::new();
    for record in records {
        serde_json::to_writer(&mut lines, record)?;
        lines.push(b'\n');
    }
    file.write_all(&lines)?;
    pa_core::platform::fsync(&file)?;
    Ok(())
}

/// Both rewrite modes sync the temp file before replacing the journal.
/// They differ only in whether destination-busy rename retries.
#[derive(Debug, Clone, Copy)]
pub(crate) enum Finalize {
    /// Rename through `rename_onto` (the bounded win32 destination-busy
    /// retry), temp synced before the swap.
    RetryBusy,
    /// Bare rename, temp synced before the swap: every failure surfaces
    /// immediately.
    Synced,
}

pub(crate) fn rewrite_records(path: &Path, records: &[Value], finalize: Finalize) -> Result<()> {
    let temp = path.with_extension(format!("jsonl.tmp-{}", std::process::id()));
    {
        let mut options = OpenOptions::new();
        options.create(true).write(true).truncate(true);
        pa_core::platform::perms::set_private_mode(&mut options);
        let file = options
            .open(&temp)
            .with_context(|| format!("create {}", temp.display()))?;
        let mut writer = BufWriter::new(file);
        for record in records {
            let mut line = serde_json::to_string(record)?;
            line.push('\n');
            writer.write_all(line.as_bytes())?;
        }
        writer.flush()?;
        writer.get_ref().sync_all()?;
    }
    let rename = match finalize {
        Finalize::RetryBusy => pa_core::platform::rename_onto(&temp, path),
        Finalize::Synced => fs::rename(&temp, path),
    };
    rename.with_context(|| format!("persist {}", path.display()))?;
    // The replacement file was synced before rename. Sync the directory as
    // well so the replacement name survives a crash before the old journal
    // can be forgotten. This matters for the worker's durable inbox keys.
    #[cfg(unix)]
    if let Some(parent) = path.parent() {
        File::open(parent)?.sync_all()?;
    }
    Ok(())
}

// Complete records must decode exactly before recovery can replace their history.
// Only an unterminated final JSON fragment may end with incomplete UTF-8.
pub(crate) fn decode_journal_lines<'a>(bytes: &'a [u8], path: &Path) -> Result<Vec<&'a str>> {
    let mut lines = Vec::new();
    let mut records = bytes.split(|byte| *byte == b'\n').peekable();
    while let Some(raw) = records.next() {
        match std::str::from_utf8(raw) {
            Ok(line) => lines.push(line),
            Err(error) => {
                let incomplete_final = records.peek().is_none()
                    && !bytes.ends_with(b"\n")
                    && serde_json::from_slice::<Value>(raw).is_err_and(|error| error.is_eof());
                if !incomplete_final {
                    return Err(error)
                        .with_context(|| format!("invalid UTF-8 in journal {}", path.display()));
                }
            }
        }
    }
    Ok(lines)
}

pub(crate) struct JournalWriteOwner {
    file: File,
}

impl Drop for JournalWriteOwner {
    fn drop(&mut self) {
        // Closing one descriptor can leave the lock held by an inherited copy.
        if let Err(error) = pa_core::platform::unlock_file(&self.file) {
            // Drop has no error channel; report without panicking if stderr is unavailable.
            let _ = writeln!(
                std::io::stderr(),
                "Prime Agent: failed to release journal ownership: {error}"
            );
        }
    }
}

// Keep the sidecar inode stable: unlinking can admit a second ownership inode.
// Empty sidecars remain after retirement; directory entries/inodes can accumulate.
// Explicit unlock is attempted on guard drop; a failure leaves close as fallback.
pub(crate) fn journal_write_owner(path: &Path) -> Result<JournalWriteOwner> {
    let mut ownership_path = path.as_os_str().to_os_string();
    ownership_path.push(".writer-lock");
    let file = OpenOptions::new()
        .create(true)
        .read(true)
        .write(true)
        .truncate(false)
        .open(std::path::PathBuf::from(ownership_path))
        .with_context(|| format!("open journal ownership {}", path.display()))?;
    pa_core::platform::try_lock_exclusive(&file)
        .with_context(|| format!("acquire journal ownership {}", path.display()))?;
    Ok(JournalWriteOwner { file })
}

pub(crate) fn tail_is_torn(path: &Path) -> Result<bool> {
    let mut file = match File::open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(error) => {
            return Err(error).with_context(|| format!("open journal tail {}", path.display()));
        }
    };
    if file
        .metadata()
        .with_context(|| format!("stat journal tail {}", path.display()))?
        .len()
        == 0
    {
        return Ok(false);
    }
    file.seek(SeekFrom::End(-1))
        .with_context(|| format!("seek journal tail {}", path.display()))?;
    let mut tail = [0u8];
    file.read_exact(&mut tail)
        .with_context(|| format!("read journal tail {}", path.display()))?;
    Ok(tail[0] != b'\n')
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct WorkerRecoveryRecord {
    pub active_session_id: String,
    pub session_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_file: Option<String>,
    pub busy: bool,
    pub operation: String,
    pub recorded_at: String,
}

/// One checkpoint transaction record (the cloud-keyed delivery path's
/// durable commit unit): the queue snapshot, the optional busy verdict,
/// and the optional request-id admission riding ONE NDJSON line, sealed
/// with a digest over their canonical JSON. A torn or partial write
/// leaves one unparsable line the scan drops all-or-nothing; a
/// complete-but-corrupted line fails the digest and drops the same way.
/// One line is the whole transaction — a crash can never leave the
/// message visible without its request-id admission, or the admission
/// without the queue row that made it visible.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WorkerCheckpointTransactionRecord {
    pub version: u32,
    pub r#type: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub verdict: Option<WorkerRecoveryRecord>,
    pub snapshot: WorkerQueueSnapshotRecord,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cloud_admission: Option<CloudInboxAdmissionRecord>,
    pub digest: String,
}

/// The record-type tag of a checkpoint transaction line.
const CHECKPOINT_TRANSACTION_RECORD_TYPE: &str = "queue_checkpoint_transaction";
/// The checkpoint-transaction record version.
const CHECKPOINT_TRANSACTION_VERSION: u32 = 1;

/// The transaction digest: sha256 over the canonical JSON of the
/// carried records, so a corrupted-but-parseable line drops instead of
/// replaying half a transaction.
///
/// # Errors
///
/// Returns an error when the records cannot be canonicalized.
fn checkpoint_transaction_digest(
    verdict: Option<&WorkerRecoveryRecord>,
    snapshot: &WorkerQueueSnapshotRecord,
    cloud_admission: Option<&CloudInboxAdmissionRecord>,
) -> Result<String> {
    let payload = serde_json::json!({
        "verdict": verdict,
        "snapshot": snapshot,
        "cloudAdmission": cloud_admission,
    });
    let canonical = pa_types::daemon::cloud::canonical_json(&payload)
        .map_err(|reason| anyhow::anyhow!("canonical JSON: {reason}"))?;
    Ok(Sha256::digest(canonical.as_bytes())
        .iter()
        .fold(String::new(), |mut key, byte| {
            use std::fmt::Write;
            write!(key, "{byte:02x}").expect("write to String");
            key
        }))
}

/// How the journal scan classified the file's unparsable lines: a torn
/// trailing append (repairable by truncation) or mid-file corruption
/// (fail closed — history is never silently dropped).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum JournalCorruption {
    /// Every line parses (or the journal is absent).
    Clean,
    /// The unparsable lines form a contiguous run at the end of the
    /// file — the crash-torn tail of one interrupted append. The
    /// repair drops exactly that run and keeps every valid line.
    TornTail,
    /// An unparsable line sits before a valid one: not an interrupted
    /// append but real corruption. The journal fails closed.
    MidFile,
}

/// One classified journal line: a valid record (legacy or
/// transaction-carried) or unparsable.
#[expect(
    clippy::large_enum_variant,
    reason = "A scanned line is classified and consumed at once; boxing the large records would add an allocation per line"
)]
enum ScannedLine {
    /// A legacy busy/operation verdict record.
    Verdict(WorkerRecoveryRecord),
    /// A legacy queue-snapshot record.
    Snapshot(WorkerQueueSnapshotRecord),
    /// A legacy cloud inbox admission record.
    Admission(CloudInboxAdmissionRecord),
    /// One checkpoint transaction: its carried records, digest verified.
    Transaction {
        verdict: Option<WorkerRecoveryRecord>,
        snapshot: WorkerQueueSnapshotRecord,
        admission: Option<CloudInboxAdmissionRecord>,
    },
    /// A valid-JSON line of an unknown record type (a future
    /// subsystem's records): skipped, not corruption.
    UnknownType,
    /// A transaction with a version this reader cannot authenticate.
    /// Never skip it: a future transaction could own an admission key.
    UnsupportedVersion,
    /// An unparsable line: torn, glued, or corrupted.
    Malformed,
}

/// The unified ordered journal scan (the one parser every reader goes
/// through): classifies each line once, decomposes checkpoint
/// transactions into the same structures the legacy lines feed, and
/// reports the corruption verdict. The valid original line strings are
/// retained so the torn-tail repair can rewrite the file byte-for-byte
/// without them.
struct JournalScan {
    lines: Vec<ScannedLine>,
    /// The original text of every line that classified as a known valid
    /// record or an unknown type (preserved for the repair rewrite).
    valid_line_text: Vec<String>,
    corruption: JournalCorruption,
}

fn scan_worker_journal(path: &Path) -> Result<JournalScan> {
    let contents = match fs::read(path) {
        Ok(contents) => contents,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Ok(JournalScan {
                lines: Vec::new(),
                valid_line_text: Vec::new(),
                corruption: JournalCorruption::Clean,
            });
        }
        Err(error) => {
            return Err(anyhow::anyhow!(
                "read worker journal {}: {error}",
                path.display()
            ));
        }
    };
    // Byte-boundary scan: a crash-torn append can end mid multi-byte
    // UTF-8 character, which a whole-file string read would reject
    // BEFORE the tail classification could repair it. Split at the
    // record delimiter boundaries instead; the undelimited trailing
    // fragment is the interrupted append's tail candidate.
    let (complete_lines, undelimited_tail) = split_ndjson_boundaries(&contents);
    let mut lines = Vec::new();
    let mut valid_line_text = Vec::new();
    let mut malformed_seen = false;
    let mut corruption = JournalCorruption::Clean;
    for line in complete_lines {
        if line.is_empty() {
            continue;
        }
        let text = std::str::from_utf8(line).map_err(|error| {
            anyhow::anyhow!(
                "worker journal {} is corrupted mid-file: {error}",
                path.display()
            )
        })?;
        let classified = classify_journal_line(text);
        if matches!(classified, ScannedLine::UnsupportedVersion) {
            corruption = JournalCorruption::MidFile;
        }
        let is_valid = !matches!(
            classified,
            ScannedLine::Malformed | ScannedLine::UnsupportedVersion
        );
        if !is_valid {
            if malformed_seen {
                // A second unparsable line after a valid one: mid-file
                // corruption (an interrupted append tears only the LAST
                // line, never two with a valid line between them).
                corruption = JournalCorruption::MidFile;
            } else {
                malformed_seen = true;
            }
        } else if malformed_seen {
            // A valid line after an unparsable one: the unparsable line
            // was not the torn tail of an interrupted append.
            corruption = JournalCorruption::MidFile;
            malformed_seen = false;
        } else {
            valid_line_text.push(text.to_string());
        }
        lines.push(classified);
    }
    // The undelimited trailing fragment: a complete record that lost
    // only its delimiter byte is KEPT (the repair rewrite re-delimits
    // it — the record is not lost); anything else is the torn tail.
    if let Some(fragment) = undelimited_tail
        && !fragment.is_empty()
    {
        let valid = std::str::from_utf8(fragment)
            .ok()
            .filter(|text| !matches!(classify_journal_line(text), ScannedLine::Malformed));
        match valid {
            Some(text) => {
                if malformed_seen
                    || matches!(classify_journal_line(text), ScannedLine::UnsupportedVersion)
                {
                    corruption = JournalCorruption::MidFile;
                } else {
                    // A valid record on an unterminated boundary:
                    // the file needs the delimiter repair before any
                    // append can glue onto it.
                    valid_line_text.push(text.to_string());
                    lines.push(classify_journal_line(text));
                    corruption = JournalCorruption::TornTail;
                }
            }
            None => {
                if malformed_seen {
                    corruption = JournalCorruption::MidFile;
                } else {
                    malformed_seen = true;
                }
            }
        }
    }
    if corruption == JournalCorruption::Clean && malformed_seen {
        corruption = JournalCorruption::TornTail;
    }
    Ok(JournalScan {
        lines,
        valid_line_text,
        corruption,
    })
}

/// Split raw journal bytes at NDJSON record boundaries: the complete
/// (newline-terminated) line slices and the trailing fragment after the
/// last delimiter (the interrupted append's tail candidate — None when
/// the file ends on a record boundary).
pub(crate) fn split_ndjson_boundaries(contents: &[u8]) -> (Vec<&[u8]>, Option<&[u8]>) {
    let mut complete = Vec::new();
    let mut start = 0;
    for (index, byte) in contents.iter().enumerate() {
        if *byte == b'\n' {
            complete.push(&contents[start..index]);
            start = index + 1;
        }
    }
    let tail = (start < contents.len()).then_some(&contents[start..]);
    (complete, tail)
}

/// Classify one journal line. A `queue_checkpoint_transaction` line is
/// verified against its digest; a digest mismatch reads as malformed
/// (a corrupted transaction replays as nothing, never as half of one).
/// The dispatch is by the line's JSON `type` tag first, so a record of
/// one type carrying another's field names can never misparse as a
/// different record (and the version-1 snapshot's bare-string lanes
/// keep their legacy tolerance, exactly like the old single-purpose
/// parser).
fn classify_journal_line(line: &str) -> ScannedLine {
    let Ok(record) = serde_json::from_str::<Value>(line) else {
        return ScannedLine::Malformed;
    };
    let Some(record_type) = record.get("type").and_then(Value::as_str) else {
        // Valid JSON without a type tag: the legacy busy/operation
        // verdict record is a bare field shape — anything else is a
        // foreign record the journal does not own.
        return match serde_json::from_value::<WorkerRecoveryRecord>(record) {
            Ok(verdict) => ScannedLine::Verdict(verdict),
            Err(_) => ScannedLine::UnknownType,
        };
    };
    match record_type {
        CHECKPOINT_TRANSACTION_RECORD_TYPE => {
            let Ok(transaction) =
                serde_json::from_value::<WorkerCheckpointTransactionRecord>(record)
            else {
                return ScannedLine::Malformed;
            };
            if transaction.version != CHECKPOINT_TRANSACTION_VERSION {
                // A future format might carry admission keys we cannot
                // verify. Fail closed instead of skipping its evidence.
                return ScannedLine::UnsupportedVersion;
            }
            if checkpoint_transaction_digest(
                transaction.verdict.as_ref(),
                &transaction.snapshot,
                transaction.cloud_admission.as_ref(),
            )
            .is_ok_and(|digest| digest == transaction.digest)
            {
                return ScannedLine::Transaction {
                    verdict: transaction.verdict,
                    snapshot: transaction.snapshot,
                    admission: transaction.cloud_admission,
                };
            }
            // A transaction of OUR version that fails its own seal
            // replays as nothing: half a transaction is never a
            // transaction.
            ScannedLine::Malformed
        }
        QUEUE_SNAPSHOT_RECORD_TYPE => {
            let version = record.get("version").and_then(Value::as_u64);
            if version != Some(1) && version != Some(u64::from(QUEUE_SNAPSHOT_VERSION)) {
                return ScannedLine::UnknownType;
            }
            let Some(active_session_id) = record.get("active_session_id").and_then(Value::as_str)
            else {
                return ScannedLine::UnknownType;
            };
            ScannedLine::Snapshot(WorkerQueueSnapshotRecord {
                version: QUEUE_SNAPSHOT_VERSION,
                r#type: QUEUE_SNAPSHOT_RECORD_TYPE.to_string(),
                active_session_id: active_session_id.to_string(),
                steering: parse_snapshot_lane(record.get("steering")),
                follow_up: parse_snapshot_lane(record.get("follow_up")),
                suspended: record
                    .get("suspended")
                    .and_then(Value::as_bool)
                    .unwrap_or(false),
                folded: record
                    .get("folded")
                    .and_then(|folded| serde_json::from_value(folded.clone()).ok())
                    .unwrap_or_default(),
                recorded_at: record
                    .get("recorded_at")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_string(),
            })
        }
        CLOUD_INBOX_RECORD_TYPE => {
            match serde_json::from_value::<CloudInboxAdmissionRecord>(record) {
                Ok(admission) if admission.version == CLOUD_INBOX_VERSION => {
                    ScannedLine::Admission(admission)
                }
                _ => ScannedLine::Malformed,
            }
        }
        // Any other type tag: a foreign record the journal does not
        // own — skipped, not corruption.
        _ => ScannedLine::UnknownType,
    }
}

/// The fold of one journal scan: the per-session busy verdicts, the
/// per-session queue snapshots, and the request-id-keyed cloud inbox
/// with its retention-window order.
struct FoldedJournal {
    latest: HashMap<String, WorkerRecoveryRecord>,
    queue_snapshots: HashMap<String, WorkerQueueSnapshotRecord>,
    cloud_inbox: HashMap<String, Value>,
    cloud_inbox_order: std::collections::VecDeque<String>,
}

/// Fold the scanned lines into the journal's in-memory structures, in
/// file order (the cloud inbox order needs it for the retention window).
fn fold_journal_scan(scan: &JournalScan) -> FoldedJournal {
    let mut latest = HashMap::new();
    let mut queue_snapshots = HashMap::new();
    let mut cloud_inbox = HashMap::new();
    let mut cloud_inbox_order = std::collections::VecDeque::new();
    for line in &scan.lines {
        match line {
            ScannedLine::Verdict(record) => {
                latest.insert(record.active_session_id.clone(), record.clone());
            }
            ScannedLine::Snapshot(record) => {
                queue_snapshots.insert(record.active_session_id.clone(), record.clone());
            }
            ScannedLine::Admission(record) => {
                cloud_inbox_order.push_back(record.request_id.clone());
                cloud_inbox.insert(record.request_id.clone(), record.receipt.clone());
            }
            ScannedLine::Transaction {
                verdict,
                snapshot,
                admission,
            } => {
                if let Some(verdict) = verdict {
                    latest.insert(verdict.active_session_id.clone(), verdict.clone());
                }
                queue_snapshots.insert(snapshot.active_session_id.clone(), snapshot.clone());
                if let Some(admission) = admission {
                    cloud_inbox_order.push_back(admission.request_id.clone());
                    cloud_inbox.insert(admission.request_id.clone(), admission.receipt.clone());
                }
            }
            ScannedLine::UnknownType | ScannedLine::UnsupportedVersion | ScannedLine::Malformed => {
            }
        }
    }
    while cloud_inbox_order.len() > CLOUD_INBOX_WINDOW {
        if let Some(oldest) = cloud_inbox_order.pop_front() {
            cloud_inbox.remove(&oldest);
        }
    }
    FoldedJournal {
        latest,
        queue_snapshots,
        cloud_inbox,
        cloud_inbox_order,
    }
}

/// One parked queue row in a worker queue snapshot: the delivery payload a
/// respawned worker needs — the message text, the labeled preview, the
/// injected custom row, the queue key, the visibility flag, and the
/// agent-message marker — so a restored queued heartbeat still delivers as
/// the `heartbeat_prompt` component (and keeps its `Heartbeat prompt:`
/// row) instead of collapsing into a plain user message, and a restored
/// queued agent message still counts as an ingestion turn (and stays
/// removable by `agent_messages_clear`/`agent_messages_pause`).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct WorkerQueueItemRecord {
    pub message: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub priority: Option<crate::worker::QueuePriority>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub preview: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub custom_message: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub queue_key: Option<String>,
    #[serde(default = "queue_visible_default")]
    pub queue_visible: bool,
    /// The item's turn-execution class ("queued"/"injected"/"direct"):
    /// the batch gathering's compatibility gate. A pre-field record
    /// restores as "queued" — the only class a fresh snapshot can batch.
    #[serde(default = "queue_policy_default")]
    pub policy: String,
    /// The original agent-message text when the row came from an
    /// `agent_message` delivery (`worker::QueuedItem::agent_message`):
    /// the marker `agent_messages_clear`/`agent_messages_pause` remove
    /// queued rows by, and the turn's ingestion-turn classification reads
    /// (`first.agent_message` before `note_model_step`). `None` for rows
    /// a client queued directly; a record written before the field
    /// existed restores as `None`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_message: Option<String>,
    /// The forced-steering batch flag: a restored forced item keeps its
    /// one-turn batch semantics. Omitted when unset, so a record written
    /// before the field existed re-serializes byte-identically (a
    /// checkpoint transaction's digest covers it).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub forced_batch: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub images: Vec<pa_agent::types::ImageContent>,
}

fn queue_visible_default() -> bool {
    true
}

fn queue_policy_default() -> String {
    "queued".to_string()
}

impl WorkerQueueItemRecord {
    /// The record's turn-execution class; an unknown value restores as
    /// the dominant "queued" class.
    pub(crate) fn policy(&self) -> crate::worker::TurnPolicy {
        match self.policy.as_str() {
            "injected" => crate::worker::TurnPolicy::Injected,
            "direct" => crate::worker::TurnPolicy::Direct,
            _ => crate::worker::TurnPolicy::Queued,
        }
    }
}

/// A worker queue snapshot record: the pending steering/follow-up lanes so
/// a respawned worker restores its queues. Version 2 lanes carry the full
/// item records; a version-1 lane is a bare message-text array.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WorkerQueueSnapshotRecord {
    pub version: u32,
    pub r#type: String,
    pub active_session_id: String,
    pub steering: Vec<WorkerQueueItemRecord>,
    pub follow_up: Vec<WorkerQueueItemRecord>,
    /// The queued-input suspension at snapshot time: a restored parked
    /// queue stays parked until an explicit resume site clears it. Omitted
    /// when unset (the transaction digest stays stable for older records).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub suspended: bool,
    /// The user steers the fold handed to the running turn that no settled run has
    /// consumed yet (`docs/tla-lifecycle.md`, `SteerFold_crash`): a relaunched worker
    /// re-queues each one its transcript does not show. Omitted when empty, so older
    /// records (and their transaction digests) stay byte-identical; an older binary
    /// ignores the field.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub folded: Vec<WorkerFoldedSteerRecord>,
    pub recorded_at: String,
}

/// One folded user steer in a queue snapshot: the queue item as it was taken, the
/// session entry it was folded after, and the user row text it was admitted as.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct WorkerFoldedSteerRecord {
    pub item: WorkerQueueItemRecord,
    /// The last session entry when the fold took the steer: its row can only follow.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub after_entry_id: Option<String>,
    /// The user row's text after skill and template expansion (`None` until the
    /// session admitted it; the queued text is the row text then).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub admitted_text: Option<String>,
}

/// One session's latest queue snapshot as read back for a restore: the
/// steering and follow-up lanes, and whether queued input was suspended
/// when they were recorded (a parked queue revives still parked).
pub type QueueSnapshotLanes = (Vec<WorkerQueueItemRecord>, Vec<WorkerQueueItemRecord>, bool);

/// One request-id-keyed cloud inbox admission: the receipt the receiver
/// answered when a cross-boundary agent message became visible in this
/// session's inbox, durably recorded in the SAME flush as the queue
/// snapshot that made it visible (a crash can never split "visible" from
/// "admitted", so an idempotent replay answers this receipt instead of
/// enqueueing a second visible message). The family exchange keys
/// deliveries by the guest request id; the dedupe window matches the
/// request outbox's record cap so every replayable request finds its
/// admission.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CloudInboxAdmissionRecord {
    pub version: u32,
    pub r#type: String,
    pub request_id: String,
    pub receipt: Value,
    pub recorded_at: String,
}

/// The record-type tag of a cloud inbox admission line.
const CLOUD_INBOX_RECORD_TYPE: &str = "cloud_inbox_admission";
/// The cloud-inbox record version.
const CLOUD_INBOX_VERSION: u32 = 1;
/// The newest cloud inbox admissions retained across compaction, aligned
/// with the family request outbox's record cap (`DEFAULT_OUTBOX_RECORDS`)
/// so the largest replay span always finds its receiver admission.
const CLOUD_INBOX_WINDOW: usize = 50_000;

/// Port of `WorkerRecoveryJournal`: latest busy/operation per active session,
/// plus the latest queue snapshot per session, plus the request-id-keyed
/// cloud inbox admissions (the cross-boundary receiver dedupe).
pub struct WorkerRecoveryJournal {
    // Fences competing writers (a rival open or settle) for this journal's lifetime.
    _write_owner: JournalWriteOwner,
    path: std::path::PathBuf,
    latest: HashMap<String, WorkerRecoveryRecord>,
    queue_snapshots: HashMap<String, WorkerQueueSnapshotRecord>,
    /// The folded steers the next queue snapshot of a session carries
    /// ([`Self::stage_folded_steers`]); not loaded from the file: a relaunched
    /// worker re-queues the file's folded records and stages its own.
    staged_folded: HashMap<String, Vec<WorkerFoldedSteerRecord>>,
    cloud_inbox: HashMap<String, Value>,
    cloud_inbox_order: std::collections::VecDeque<String>,
    // A failed keyed append might have written complete but UNSYNCED bytes.
    // Never append or compact past them; only a fresh open after a successful
    // sync may replay the file and resolve the pending transaction.
    quarantined: bool,
    // Keep the actual append descriptor alive while this worker is parked.
    pending_sync_fd: Option<File>,
    #[cfg(test)]
    fail_next_cloud_sync: bool,
    #[cfg(test)]
    pub(crate) before_failed_cloud_sync: Option<Box<dyn FnOnce() + Send>>,
}

impl WorkerRecoveryJournal {
    /// Open the worker journal at `path` (creating the parent directory
    /// privately as needed) and load the latest busy records and queue
    /// snapshots.
    ///
    /// # Errors
    ///
    /// Returns an error when the parent directory cannot be created, write
    /// ownership cannot be acquired (another writer holds the journal), or
    /// the queue-snapshot pass cannot read an existing journal.
    pub fn open(path: &Path) -> Result<Self> {
        Self::open_with_sync(path, File::sync_all)
    }

    fn open_with_sync(
        path: &Path,
        sync: impl FnOnce(&File) -> std::io::Result<()>,
    ) -> Result<Self> {
        if let Some(parent) = path.parent() {
            pa_core::platform::perms::create_dir_all_private(parent)?;
        }
        validate_journal_file(path)?;
        // Write ownership before any replay: a rival writer must not rewrite
        // (repair, migrate, compact) a journal another worker still appends to.
        let write_owner = journal_write_owner(path)?;
        // A failed append may have left complete bytes in the OS page cache.
        // Sync the journal before trusting ANY bytes on reopen, including a
        // process restart that cannot retain the previous process's fd.
        // A sync failure keeps the worker unopened and unable to reply.
        match File::open(path) {
            Ok(file) => {
                sync(&file).with_context(|| format!("sync {} before replay", path.display()))?;
                validate_journal_file(path)?;
                #[cfg(unix)]
                {
                    File::open(path.parent().context("worker journal has no parent")?)?
                        .sync_all()?;
                    let opened = file.metadata()?;
                    let current = fs::symlink_metadata(path)?;
                    anyhow::ensure!(
                        (opened.dev(), opened.ino()) == (current.dev(), current.ino()),
                        "worker journal {} was replaced during replay sync",
                        path.display()
                    );
                }
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => {
                return Err(error)
                    .with_context(|| format!("open {} before replay", path.display()));
            }
        }
        // The file itself is private from its first write (the creation
        // mode); a journal written by an older version at the umask-default
        // mode moves to a fresh private inode HERE, cutting any descriptor
        // another user opened against the old loose mode.
        #[cfg(unix)]
        ensure_private_journal_file(path)?;
        let scan = scan_worker_journal(path)?;
        let folded = fold_journal_scan(&scan);
        if !folded.cloud_inbox.is_empty() {
            ensure_private_journal_parent(path)?;
            validate_private_journal_parent(path)?;
        }
        // The torn tail of an interrupted append is repaired BEFORE any
        // subsequent append can glue a valid record onto the unparsable
        // fragment (which would strand that record forever): the file is
        // rewritten with exactly its valid lines, byte-for-byte. Mid-file
        // corruption fails closed — the history is never silently
        // dropped.
        match scan.corruption {
            JournalCorruption::Clean => {}
            JournalCorruption::TornTail => {
                repair_journal_tail(path, &scan)?;
            }
            JournalCorruption::MidFile => {
                return Err(anyhow::anyhow!(
                    "worker journal {} is corrupted mid-file; refusing to rewrite history",
                    path.display()
                ));
            }
        }
        Ok(WorkerRecoveryJournal {
            _write_owner: write_owner,
            path: path.to_path_buf(),
            latest: folded.latest,
            queue_snapshots: folded.queue_snapshots,
            staged_folded: HashMap::new(),
            cloud_inbox: folded.cloud_inbox,
            cloud_inbox_order: folded.cloud_inbox_order,
            quarantined: false,
            pending_sync_fd: None,
            #[cfg(test)]
            fail_next_cloud_sync: false,
            #[cfg(test)]
            before_failed_cloud_sync: None,
        })
    }

    /// The receipt recorded when the cloud inbox admitted `request_id`
    /// (the idempotent duplicate answer), when one exists.
    #[must_use]
    pub fn cloud_inbox_receipt(&self, request_id: &str) -> Option<&Value> {
        self.cloud_inbox.get(request_id)
    }

    #[must_use]
    pub(crate) fn is_quarantined(&self) -> bool {
        self.quarantined || self.pending_sync_fd.is_some()
    }

    #[cfg(all(test, unix))]
    pub(crate) fn fail_next_cloud_sync(&mut self) {
        self.fail_next_cloud_sync = true;
    }

    fn require_writable(&self) -> Result<()> {
        anyhow::ensure!(
            !self.quarantined,
            "worker journal quarantined after unresolved cloud append"
        );
        Ok(())
    }

    fn append_cloud_transaction(
        &mut self,
        transaction: &WorkerCheckpointTransactionRecord,
    ) -> Result<()> {
        let result = (|| {
            ensure_private_journal_parent(&self.path)?;
            validate_private_journal_parent(&self.path)?;
            validate_journal_file(&self.path)?;
            let mut options = OpenOptions::new();
            options.create(true).append(true);
            pa_core::platform::perms::set_private_mode(&mut options);
            let mut file = options.open(&self.path)?;
            validate_journal_file(&self.path)?;
            #[cfg(unix)]
            {
                let opened = file.metadata()?;
                let current = fs::symlink_metadata(&self.path)?;
                anyhow::ensure!(
                    (opened.dev(), opened.ino()) == (current.dev(), current.ino()),
                    "worker journal {} was replaced before keyed append",
                    self.path.display()
                );
            }
            // Save the descriptor even if write_all or sync fails. Until a
            // fresh process reopens this journal, the same inode must stay
            // reachable; no replacement is allowed while quarantined.
            let mut line = serde_json::to_vec(transaction)?;
            line.push(b'\n');
            if let Err(error) = file.write_all(&line) {
                self.pending_sync_fd = Some(file);
                return Err(error.into());
            }
            #[cfg(test)]
            if std::mem::take(&mut self.fail_next_cloud_sync) {
                if let Some(before_failure) = self.before_failed_cloud_sync.take() {
                    before_failure();
                }
                self.pending_sync_fd = Some(file);
                anyhow::bail!("injected cloud journal fsync failure after complete write");
            }
            if let Err(error) = file.sync_all() {
                self.pending_sync_fd = Some(file);
                return Err(error.into());
            }
            // Even a pre-existing journal path might not have had its
            // directory entry synced before this first keyed admission.
            #[cfg(unix)]
            if let Err(error) =
                File::open(self.path.parent().context("worker journal has no parent")?)?.sync_all()
            {
                self.pending_sync_fd = Some(file);
                return Err(error.into());
            }
            Ok(())
        })();
        if result.is_err() {
            self.quarantined = true;
        }
        result
    }

    /// Read the latest worker record per active session straight from a
    /// journal file.
    ///
    /// # Errors
    ///
    /// Returns an error when an existing journal cannot be read or is
    /// corrupted mid-file; a missing journal reads as an empty set.
    pub fn read_latest(path: &Path) -> Result<Vec<WorkerRecoveryRecord>> {
        let scan = scan_worker_journal(path)?;
        if scan.corruption == JournalCorruption::MidFile {
            return Err(anyhow::anyhow!(
                "worker journal {} is corrupted mid-file",
                path.display()
            ));
        }
        Ok(fold_journal_scan(&scan).latest.into_values().collect())
    }

    /// Does the journal prove live work at the worker's last exit? A
    /// restart must not mass-revive historical sessions: a latest `busy`
    /// record marks in-flight work; an unreadable journal proves nothing.
    #[must_use]
    pub fn read_interrupted(path: &Path) -> bool {
        Self::read_latest(path).is_ok_and(|records| records.iter().any(|record| record.busy))
    }

    /// The newest `busy` record's `recorded_at`, when the journal proves
    /// live work: the timestamp the boot-revival gate ages the evidence against.
    #[must_use]
    pub fn latest_busy_recorded_at(path: &Path) -> Option<String> {
        Self::read_latest(path)
            .ok()?
            .iter()
            .filter(|record| record.busy)
            .map(|record| record.recorded_at.clone())
            .max()
    }

    /// Settle every busy session to idle with `operation` (the give-up
    /// belt): stale busy evidence must not outlive the give-up that
    /// superseded it, or every boot re-storms the slot.
    ///
    /// # Errors
    ///
    /// Returns an error when the journal cannot be opened or a settle record cannot be appended.
    pub fn settle_busy_records(path: &Path, operation: &str) -> Result<()> {
        let mut journal = Self::open(path)?;
        let busy: Vec<WorkerRecoveryRecord> = journal
            .get_latest()
            .into_iter()
            .filter(|record| record.busy)
            .collect();
        for record in busy {
            journal.record(
                &record.active_session_id,
                &record.session_id,
                record.session_file.as_deref(),
                false,
                operation,
            )?;
        }
        Ok(())
    }

    /// Record the latest busy/operation state for an active session; an
    /// unchanged record is skipped.
    ///
    /// # Errors
    ///
    /// Returns an error when the record cannot be serialized or appended,
    /// or the all-idle compaction fails.
    pub fn record(
        &mut self,
        active_session_id: &str,
        session_id: &str,
        session_file: Option<&str>,
        busy: bool,
        operation: &str,
    ) -> Result<()> {
        self.require_writable()?;
        if let Some(previous) = self.latest.get(active_session_id)
            && previous.busy == busy
            && previous.operation == operation
            && previous.session_file.as_deref() == session_file
        {
            return Ok(());
        }
        let record = WorkerRecoveryRecord {
            active_session_id: active_session_id.to_string(),
            session_id: session_id.to_string(),
            session_file: session_file.map(str::to_string),
            busy,
            operation: operation.to_string(),
            recorded_at: crate::util::now_iso(),
        };
        append_record(&self.path, &serde_json::to_value(&record)?)?;
        self.latest.insert(active_session_id.to_string(), record);
        // TS parity: the all-idle check runs AFTER the insert (TS checks
        // after `set`); checking before it, a single-session journal never
        // compacted.
        if self.latest.values().all(|entry| !entry.busy) {
            self.compact()?;
        }
        Ok(())
    }

    #[must_use]
    pub fn get_latest(&self) -> Vec<WorkerRecoveryRecord> {
        self.latest.values().cloned().collect()
    }

    /// Set the folded steers every later queue snapshot of `active_session_id`
    /// carries, until staged again: the writer stages them with the lanes it records.
    pub(crate) fn stage_folded_steers(
        &mut self,
        active_session_id: &str,
        folded: Vec<WorkerFoldedSteerRecord>,
    ) {
        if folded.is_empty() {
            self.staged_folded.remove(active_session_id);
        } else {
            self.staged_folded
                .insert(active_session_id.to_string(), folded);
        }
    }

    fn staged_folded(&self, active_session_id: &str) -> Vec<WorkerFoldedSteerRecord> {
        self.staged_folded
            .get(active_session_id)
            .cloned()
            .unwrap_or_default()
    }

    /// The folded steers of `active_session_id`'s latest persisted queue snapshot.
    #[must_use]
    pub fn latest_folded_steers(&self, active_session_id: &str) -> Vec<WorkerFoldedSteerRecord> {
        self.queue_snapshots
            .get(active_session_id)
            .map(|record| record.folded.clone())
            .unwrap_or_default()
    }

    /// Persist the pending queue lanes; latest record wins per session.
    ///
    /// # Errors
    ///
    /// Returns an error when the snapshot record cannot be serialized or appended.
    pub fn record_queue_snapshot(
        &mut self,
        active_session_id: &str,
        steering: &[WorkerQueueItemRecord],
        follow_up: &[WorkerQueueItemRecord],
        suspended: bool,
    ) -> Result<()> {
        self.require_writable()?;
        let record = WorkerQueueSnapshotRecord {
            version: QUEUE_SNAPSHOT_VERSION,
            r#type: QUEUE_SNAPSHOT_RECORD_TYPE.to_string(),
            active_session_id: active_session_id.to_string(),
            steering: steering.to_vec(),
            follow_up: follow_up.to_vec(),
            suspended,
            folded: self.staged_folded(active_session_id),
            recorded_at: crate::util::now_iso(),
        };
        append_record(&self.path, &serde_json::to_value(&record)?)?;
        self.queue_snapshots
            .insert(active_session_id.to_string(), record);
        Ok(())
    }

    /// Record the queue snapshot and the busy/operation verdict in ONE
    /// durable append: the verdict never publishes over a snapshot that
    /// did not persist.
    ///
    /// # Errors
    ///
    /// Returns an error when either record cannot be serialized, the
    /// batched append fails, or the all-idle compaction fails.
    #[expect(
        clippy::too_many_arguments,
        reason = "one checkpoint transaction carries each of its records as its own argument, appended in one batch"
    )]
    pub fn record_queue_checkpoint(
        &mut self,
        active_session_id: &str,
        session_id: &str,
        session_file: Option<&str>,
        busy: bool,
        operation: &str,
        steering: &[WorkerQueueItemRecord],
        follow_up: &[WorkerQueueItemRecord],
        suspended: bool,
        cloud_admission: Option<(&str, &Value)>,
    ) -> Result<()> {
        self.require_writable()?;
        let snapshot = WorkerQueueSnapshotRecord {
            version: QUEUE_SNAPSHOT_VERSION,
            r#type: QUEUE_SNAPSHOT_RECORD_TYPE.to_string(),
            active_session_id: active_session_id.to_string(),
            steering: steering.to_vec(),
            follow_up: follow_up.to_vec(),
            suspended,
            folded: self.staged_folded(active_session_id),
            recorded_at: crate::util::now_iso(),
        };
        let verdict_unchanged = self.latest.get(active_session_id).is_some_and(|previous| {
            previous.busy == busy
                && previous.operation == operation
                && previous.session_file.as_deref() == session_file
        });
        let record = if verdict_unchanged {
            None
        } else {
            Some(WorkerRecoveryRecord {
                active_session_id: active_session_id.to_string(),
                session_id: session_id.to_string(),
                session_file: session_file.map(str::to_string),
                busy,
                operation: operation.to_string(),
                recorded_at: crate::util::now_iso(),
            })
        };
        let admission = cloud_admission.map(|(request_id, receipt)| CloudInboxAdmissionRecord {
            version: CLOUD_INBOX_VERSION,
            r#type: CLOUD_INBOX_RECORD_TYPE.to_string(),
            request_id: request_id.to_string(),
            receipt: receipt.clone(),
            recorded_at: crate::util::now_iso(),
        });
        // The cloud admission rides ONE digest-sealed transaction line with
        // the queue snapshot and the busy verdict (the commit unit the
        // scan replays all-or-nothing): a crash can never leave the
        // message visible without its request-id admission (a duplicate
        // would re-deliver) or the admission without visibility (the
        // receipt would claim a message that never landed). The unkeyed
        // local path keeps its two-line batch (its pre-existing
        // verdict-ordering tolerance is unchanged).
        if admission.is_some() {
            let transaction = WorkerCheckpointTransactionRecord {
                version: CHECKPOINT_TRANSACTION_VERSION,
                r#type: CHECKPOINT_TRANSACTION_RECORD_TYPE.to_string(),
                verdict: record.clone(),
                snapshot: snapshot.clone(),
                cloud_admission: admission.clone(),
                digest: checkpoint_transaction_digest(
                    record.as_ref(),
                    &snapshot,
                    admission.as_ref(),
                )?,
            };
            self.append_cloud_transaction(&transaction)?;
        } else {
            let mut batch = Vec::with_capacity(2);
            batch.push(serde_json::to_value(&snapshot)?);
            if let Some(record) = &record {
                batch.push(serde_json::to_value(record)?);
            }
            append_records(&self.path, &batch)?;
        }
        if let Some(admission) = admission {
            self.cloud_inbox_order
                .push_back(admission.request_id.clone());
            self.cloud_inbox
                .insert(admission.request_id, admission.receipt);
            while self.cloud_inbox_order.len() > CLOUD_INBOX_WINDOW {
                if let Some(oldest) = self.cloud_inbox_order.pop_front() {
                    self.cloud_inbox.remove(&oldest);
                }
            }
        }
        self.queue_snapshots
            .insert(active_session_id.to_string(), snapshot);
        if let Some(record) = record {
            self.latest.insert(active_session_id.to_string(), record);
            // TS parity (same post-insert check as `record`): the
            // compaction fires on the all-idle map including the verdict.
            if self.latest.values().all(|entry| !entry.busy) {
                self.compact()?;
            }
        }
        Ok(())
    }

    /// The latest persisted queue rows for `active_session_id`.
    #[must_use]
    pub fn latest_queue_snapshot(&self, active_session_id: &str) -> Option<QueueSnapshotLanes> {
        self.queue_snapshots.get(active_session_id).map(|record| {
            (
                record.steering.clone(),
                record.follow_up.clone(),
                record.suspended,
            )
        })
    }

    /// Read the latest queue snapshot for a session straight from a journal
    /// file (worker restore on a fresh process).
    ///
    /// # Errors
    ///
    /// Returns an error when the journal exists but cannot be read (a
    /// missing journal answers `Ok(None)`).
    pub fn read_queue_snapshot(
        path: &Path,
        active_session_id: &str,
    ) -> Result<Option<QueueSnapshotLanes>> {
        let scan = scan_worker_journal(path)?;
        if scan.corruption == JournalCorruption::MidFile {
            return Err(anyhow::anyhow!(
                "worker journal {} is corrupted mid-file",
                path.display()
            ));
        }
        Ok(fold_journal_scan(&scan)
            .queue_snapshots
            .remove(active_session_id)
            .map(|record| (record.steering, record.follow_up, record.suspended)))
    }

    fn compact(&self) -> Result<()> {
        let mut records: Vec<Value> = self
            .latest
            .values()
            .map(serde_json::to_value)
            .collect::<std::result::Result<_, _>>()?;
        let snapshots: Vec<Value> = self
            .queue_snapshots
            .values()
            .map(serde_json::to_value)
            .collect::<std::result::Result<_, _>>()?;
        records.extend(snapshots);
        // The cloud inbox admissions survive compaction (their newest
        // window): a settled journal must never strand a delivered cloud
        // message's dedupe key, or a replayed request would re-deliver a
        // visible message.
        for request_id in &self.cloud_inbox_order {
            if let Some(receipt) = self.cloud_inbox.get(request_id) {
                let admission = CloudInboxAdmissionRecord {
                    version: CLOUD_INBOX_VERSION,
                    r#type: CLOUD_INBOX_RECORD_TYPE.to_string(),
                    request_id: request_id.clone(),
                    receipt: receipt.clone(),
                    recorded_at: crate::util::now_iso(),
                };
                records.push(serde_json::to_value(&admission)?);
            }
        }
        // The compacted replacement must be durable BEFORE it replaces
        // the journal: the file now carries the cloud inbox dedupe keys,
        // so an unsynced rename must never substitute for a synced
        // journal (a crash would lose the keys the appends made
        // durable). TS's bare compact is knowingly deviated from here —
        // the Rust journal's durable-key contract is the reason.
        rewrite_records(&self.path, &records, Finalize::Synced)
    }
}

const QUEUE_SNAPSHOT_RECORD_TYPE: &str = "queue_snapshot";
/// The current queue-snapshot record version: the lanes carry the full
/// item records.
const QUEUE_SNAPSHOT_VERSION: u32 = 2;

/// The torn-tail repair: rewrite the journal with exactly its valid
/// lines (the original bytes, in order), durably (temp file, fsync,
/// rename), so the next append writes onto a clean record boundary.
///
/// # Errors
/// Returns an error when the rewrite cannot be written or renamed.
fn repair_journal_tail(path: &Path, scan: &JournalScan) -> Result<()> {
    let mut records: Vec<Value> = Vec::with_capacity(scan.valid_line_text.len());
    for line in &scan.valid_line_text {
        // The valid lines are byte-for-byte JSON; re-parse each so the
        // rewrite path stays the one serialization.
        records.push(
            serde_json::from_str::<Value>(line)
                .map_err(|error| anyhow::anyhow!("repair parse: {error}"))?,
        );
    }
    rewrite_records(path, &records, Finalize::Synced)
}

/// One snapshot lane: a version-2 entry is the full item record; a
/// version-1 entry is the bare message text and restores as a plain row.
fn parse_snapshot_lane(value: Option<&Value>) -> Vec<WorkerQueueItemRecord> {
    value
        .and_then(Value::as_array)
        .map(|entries| {
            entries
                .iter()
                .filter_map(|entry| match entry {
                    Value::String(message) => Some(WorkerQueueItemRecord {
                        message: message.clone(),
                        priority: None,
                        preview: None,
                        custom_message: None,
                        queue_key: None,
                        queue_visible: true,
                        policy: queue_policy_default(),
                        agent_message: None,
                        forced_batch: false,
                        images: Vec::new(),
                    }),
                    Value::Object(_) => serde_json::from_value(entry.clone()).ok(),
                    _ => None,
                })
                .collect()
        })
        .unwrap_or_default()
}

#[cfg(test)]
mod tests;
