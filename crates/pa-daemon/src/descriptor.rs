//! Durable worker descriptors on disk (fs layer over the pa-types
//! `DaemonWorkerDescriptor` contract). A descriptor persisted under
//! `<agent-dir>/daemon-workers/<socket-key>/<workerId>.json` lets a
//! replacement supervisor adopt or relaunch the worker's session.

use std::path::{Path, PathBuf};

use anyhow::{Context, Result, anyhow};
use pa_types::daemon::{DaemonWorkerDescriptor, DaemonWorkerLifecycle, DurableDaemonCreateCommand};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

/// TS `daemon-supervisor.ts` names this file without a JSON extension
/// (`supervisor-config`) so descriptor sweeps filtered on `.json` skip it.
pub const SUPERVISOR_CONFIG_FILE_NAME: &str = "supervisor-config";

pub type WorkerLifecycle = DaemonWorkerLifecycle;
pub type WorkerDescriptor = DaemonWorkerDescriptor;

/// Extract the durable create fields from a create command payload.
pub fn durable_create_command(payload: &Value) -> DurableDaemonCreateCommand {
    let mut rest = serde_json::Map::new();
    if let Some(object) = payload.as_object() {
        for (key, value) in object {
            if key == "type" || key == "sessionPath" || key == "noSession" {
                continue;
            }
            rest.insert(key.clone(), value.clone());
        }
    }
    DurableDaemonCreateCommand {
        session_path: payload
            .get("sessionPath")
            .and_then(Value::as_str)
            .map(str::to_string),
        no_session: payload.get("noSession").and_then(Value::as_bool),
        rest,
    }
}

/// The environment the supervisor spawns a worker with (spec §8's roster `launch_env`). One
/// definition shared by the spawn path and the update roster, so the snapshot cannot drift.
/// The session-lease owner id is stamped per worker: the lease must name its own session.
pub fn worker_launch_env(
    agent_dir: &Path,
    supervisor_socket: &str,
    instance_id: &str,
    descriptor: &DaemonWorkerDescriptor,
) -> std::collections::BTreeMap<String, String> {
    let cwd = descriptor
        .create_command
        .rest
        .get("cwd")
        .and_then(Value::as_str)
        .unwrap_or("/")
        .to_string();
    let mut env = std::collections::BTreeMap::from([
        (crate::worker::WORKER_ROLE_ENV.to_string(), "1".to_string()),
        (
            crate::worker::WORKER_TOKEN_ENV.to_string(),
            descriptor.authentication_token.clone(),
        ),
        (
            crate::worker::WORKER_INSTANCE_ID_ENV.to_string(),
            instance_id.to_string(),
        ),
        (
            crate::worker::WORKER_ACTIVE_SESSION_ID_ENV.to_string(),
            descriptor.root_active_session_id.clone(),
        ),
        (
            crate::lease::SESSION_LEASE_OWNER_ID_ENV.to_string(),
            descriptor.root_active_session_id.clone(),
        ),
        (
            crate::worker::WORKER_SUPERVISOR_SOCKET_ENV.to_string(),
            supervisor_socket.to_string(),
        ),
        (
            crate::worker::WORKER_SOCKET_ENV.to_string(),
            descriptor.socket_path.clone(),
        ),
        (
            crate::worker::WORKER_RECOVERY_JOURNAL_ENV.to_string(),
            descriptor.recovery_journal_path.clone(),
        ),
        (crate::worker::WORKER_CWD_ENV.to_string(), cwd),
        (
            crate::paths::AGENT_DIR_ENV.to_string(),
            agent_dir.to_string_lossy().to_string(),
        ),
    ]);
    if let Some(orphan_journal_path) = &descriptor.orphan_process_journal_path {
        env.insert(
            pa_core::kernel::orphan_journal::ORPHAN_PROCESS_JOURNAL_ENV.to_string(),
            orphan_journal_path.clone(),
        );
    }
    if let Some(dir) = &descriptor.session_dir {
        env.insert(crate::paths::SESSION_DIR_ENV.to_string(), dir.clone());
    }
    if descriptor.telemetry_disabled == Some(true) {
        env.insert(
            crate::worker::WORKER_TELEMETRY_DISABLED_ENV.to_string(),
            "1".to_string(),
        );
    }
    env
}

/// Build the worker create payload for a durable create command.
///
/// # Panics
///
/// Panics only on an internal invariant violation (the `json!` literal
/// always is an object).
#[must_use]
pub fn create_command_payload(durable: &DurableDaemonCreateCommand) -> Value {
    let mut payload = json!({ "type": "create" });
    let object = payload.as_object_mut().expect("object literal");
    if let Some(session_path) = &durable.session_path {
        object.insert("sessionPath".into(), json!(session_path));
    }
    if let Some(no_session) = durable.no_session {
        object.insert("noSession".into(), json!(no_session));
    }
    for (key, value) in &durable.rest {
        object.insert(key.clone(), value.clone());
    }
    payload
}

/// Validate a persisted descriptor against this supervisor socket.
///
/// # Errors
///
/// Errors on an unsupported version, another supervisor's socket, or
/// missing required fields.
pub fn validate_descriptor(
    descriptor: &WorkerDescriptor,
    supervisor_socket_path: &Path,
) -> Result<()> {
    {
        if descriptor.version != 2 {
            return Err(anyhow!(
                "unsupported worker descriptor version {}",
                descriptor.version
            ));
        }
        if normalize_path(&descriptor.supervisor_socket_path)
            != normalize_path(&supervisor_socket_path.to_string_lossy())
        {
            return Err(anyhow!(
                "worker descriptor belongs to another supervisor socket"
            ));
        }
        if descriptor.worker_id.is_empty()
            || descriptor.pid == 0
            || descriptor.socket_path.is_empty()
            || descriptor.authentication_token.is_empty()
            || descriptor.root_active_session_id.is_empty()
        {
            return Err(anyhow!("worker descriptor is missing required fields"));
        }
        Ok(())
    }
}

#[must_use]
pub fn descriptor_lifecycle_str(descriptor: &WorkerDescriptor) -> String {
    serde_json::to_value(descriptor.lifecycle)
        .ok()
        .and_then(|value| value.as_str().map(str::to_string))
        .unwrap_or_else(|| "starting".to_string())
}

fn normalize_path(value: &str) -> String {
    std::path::Path::new(value)
        .to_string_lossy()
        .trim_end_matches('/')
        .to_string()
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PersistedSupervisorConfig {
    pub version: u32,
    pub socket_path: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_session_dir: Option<String>,
}

#[must_use]
pub fn descriptor_dir(agent_dir: &Path, socket_path: &Path) -> PathBuf {
    agent_dir
        .join("daemon-workers")
        .join(crate::paths::hash_key(&socket_path.to_string_lossy(), 12))
}

/// The temp file's durability posture before the rename: the port of TS
/// `writeFileAtomicSync`'s per-call-site `fsync` option (the same
/// per-site variance the worker journal's `Finalize` enum models for its
/// own writes).
#[derive(Debug, Clone, Copy)]
pub(crate) enum TempSync {
    /// `fsync: true` — sync the temp file before the rename (the durable
    /// surfaces: worker descriptors, the identity-pending record).
    Synced,
    /// The TS default at the call sites that pass no `fsync` option: the
    /// temp data rides the rename unsynced. A crash may lose the write;
    /// the atomic rename keeps every state a reader can see parseable.
    Unsynced,
}

/// Write a file atomically with 0600 permissions (port of
/// `writeFileAtomicSync` at its `fsync: true` call sites).
///
/// # Errors
///
/// Returns an error when the parent directory cannot be created or the temp file's
/// create/write/sync/rename fails (the 0600 restriction is best effort).
pub fn write_file_atomic(path: &Path, content: &str) -> Result<()> {
    write_file_atomic_at(path, content, TempSync::Synced)
}

/// [`write_file_atomic`] without the temp-file sync — the TS
/// `writeFileAtomicSync` call sites that pass no `fsync` option.
///
/// # Errors
///
/// Returns an error when the parent directory cannot be created, or when
/// creating, writing, or flushing the temp file fails, or when the final
/// rename onto `path` fails; the 0600 restriction is best effort and
/// never fails the call.
pub(crate) fn write_file_atomic_unsynced(path: &Path, content: &str) -> Result<()> {
    write_file_atomic_at(path, content, TempSync::Unsynced)
}

fn write_file_atomic_at(path: &Path, content: &str, sync: TempSync) -> Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let temp = path.with_extension(format!("tmp-{}", std::process::id()));
    {
        let file =
            std::fs::File::create(&temp).with_context(|| format!("create {}", temp.display()))?;
        let mut writer = std::io::BufWriter::new(file);
        writer.write_all(content.as_bytes())?;
        writer.flush()?;
        if matches!(sync, TempSync::Synced) {
            writer.get_ref().sync_all()?;
        }
    }
    let _ = pa_core::platform::perms::restrict_file(&temp);
    pa_core::platform::rename_onto(&temp, path)
        .with_context(|| format!("persist {}", path.display()))?;
    Ok(())
}

/// Persist the worker descriptor atomically with a fresh `updated_at`
/// stamp.
///
/// # Errors
///
/// Returns an error when serialization or the atomic write to `path` fails.
pub fn persist_worker(path: &Path, descriptor: &WorkerDescriptor) -> Result<()> {
    persist_worker_at(path, descriptor, TempSync::Synced)
}

/// The one persist body behind both durability classes: the same fresh
/// `updated_at` stamp and atomic rename, differing only in the
/// temp-file sync — `TempSync`, the single optional-fsync source of
/// truth the write family already dispatches on.
///
/// # Errors
///
/// Returns an error when the descriptor cannot be serialized or the
/// atomic write to `path` fails.
pub(crate) fn persist_worker_at(
    path: &Path,
    descriptor: &WorkerDescriptor,
    sync: TempSync,
) -> Result<()> {
    let mut descriptor = descriptor.clone();
    descriptor.updated_at = crate::util::now_iso();
    let content = serde_json::to_string_pretty(&descriptor)?;
    write_file_atomic_at(path, &content, sync)
}

/// The identity-pending side record: written beside the descriptor when a moved identity's
/// persist failed on both attempts, carrying the moved-to identity AND the move's moment,
/// so a restart never serves the superseded session (applied only while fresher than `updated_at`).
pub(crate) fn identity_pending_path(descriptor_path: &Path) -> PathBuf {
    descriptor_path.with_extension("identity-pending")
}

/// Record the moved-to identity durably (the follow's fallback when the descriptor write
/// failed: the boot applies it to the resident before any routing or relaunch).
///
/// # Errors
///
/// Returns an error when the atomic write of the side record fails.
pub(crate) fn write_identity_pending(
    descriptor_path: &Path,
    session_id: &str,
    session_file: &str,
    moved_at: &str,
) -> Result<()> {
    let record = serde_json::json!({
        "sessionId": session_id,
        "sessionFile": session_file,
        "movedAt": moved_at,
    });
    write_file_atomic(
        &identity_pending_path(descriptor_path),
        &serde_json::to_string(&record)?,
    )
}

/// The moved-to identity a failed follow left beside the descriptor,
/// with the move's timestamp (`None` when no follow is pending).
#[must_use]
pub(crate) fn read_identity_pending(descriptor_path: &Path) -> Option<(String, String, String)> {
    let content = std::fs::read_to_string(identity_pending_path(descriptor_path)).ok()?;
    let record: serde_json::Value = serde_json::from_str(&content).ok()?;
    let session_id = record.get("sessionId").and_then(Value::as_str)?;
    let session_file = record.get("sessionFile").and_then(Value::as_str)?;
    let moved_at = record.get("movedAt").and_then(Value::as_str)?;
    Some((
        session_id.to_string(),
        session_file.to_string(),
        moved_at.to_string(),
    ))
}

/// Remove the side record (the repair landed: the descriptor itself now
/// carries the moved-to identity).
///
/// # Errors
///
/// Returns an error when the removal fails (a stale record could roll a
/// later boot back onto this move).
pub(crate) fn clear_identity_pending(descriptor_path: &Path) -> Result<()> {
    match std::fs::remove_file(identity_pending_path(descriptor_path)) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(anyhow!("remove the identity-pending record: {error}")),
    }
}

#[must_use]
pub fn load_descriptors(
    dir: &Path,
    supervisor_socket_path: &Path,
) -> Vec<(PathBuf, WorkerDescriptor)> {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut loaded = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        if path.file_name().and_then(|n| n.to_str()) == Some(SUPERVISOR_CONFIG_FILE_NAME) {
            continue;
        }
        if path.extension().and_then(|e| e.to_str()) != Some("json") {
            continue;
        }
        let Ok(content) = std::fs::read_to_string(&path) else {
            continue;
        };
        let Ok(mut descriptor) = serde_json::from_str::<WorkerDescriptor>(&content) else {
            continue;
        };
        if validate_descriptor(&descriptor, supervisor_socket_path).is_err() {
            continue;
        }
        backfill_orphan_journal_path(dir, &mut descriptor);
        loaded.push((path, descriptor));
    }
    loaded
}

/// Wire the orphan-process journal path on a pre-upgrade descriptor (TS
/// `??=` at boot load): the path is derived, never chosen, so a missing
/// field heals itself on the first load that uses the descriptor.
pub fn backfill_orphan_journal_path(dir: &Path, descriptor: &mut WorkerDescriptor) {
    if descriptor.orphan_process_journal_path.is_none() {
        descriptor.orphan_process_journal_path = Some(
            crate::journal::orphan_journal_path(dir, &descriptor.worker_id)
                .to_string_lossy()
                .to_string(),
        );
    }
}

/// Read persisted supervisor config when it belongs to this socket.
#[must_use]
pub fn load_supervisor_config(
    path: &Path,
    socket_path: &Path,
) -> Option<PersistedSupervisorConfig> {
    let content = std::fs::read_to_string(path).ok()?;
    let config: PersistedSupervisorConfig = serde_json::from_str(&content).ok()?;
    if config.version != 1
        || normalize_path(&config.socket_path) != normalize_path(&socket_path.to_string_lossy())
    {
        return None;
    }
    Some(config)
}

/// Persist the supervisor config atomically (TS `persistSupervisorConfig`
/// — `writeFileAtomicSync` passes no `fsync` option at this call site,
/// so the unsynced rename is the daemon's own posture for this write: a
/// crash losing it only costs the mirror this boot rewrote anyway).
///
/// # Errors
///
/// Returns an error when the config cannot be serialized or written.
pub fn persist_supervisor_config(path: &Path, config: &PersistedSupervisorConfig) -> Result<()> {
    write_file_atomic_unsynced(path, &serde_json::to_string_pretty(config)?)
}

use std::io::Write as _;
