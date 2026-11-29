//! The harness store's on-disk document: one lenient reader and one
//! durable writer, shared by every producer of `harness_state.json` (the
//! system-prompt digest, `/refine`, `/harness`, and the kernel's
//! `rlm.harness`).
//!
//! Reading never fails: a missing, unreadable, corrupt, or non-object file
//! reads as the empty state (prompt builds run on every turn), and the
//! reason is reported beside it. Entries are read leniently, the way the
//! kernel always read them: a malformed optional field takes its default
//! instead of dropping the whole entry, and the id and kind come from the
//! entry's position in the document, not from fields inside it.
//!
//! Writing replaces the file atomically (temp file + rename) on the file a
//! symlink names, keeps the destination's permission bits (a new file is
//! created owner-only, within the umask), and first copies aside a file
//! that does not parse, so a corrupt store is never silently wiped.

use std::path::{Path, PathBuf};
use std::sync::{Arc, PoisonError, RwLock};

use serde_json::{Map, Value};

use super::pyfmt;
use crate::refinement::{
    HarnessEntry,
    HarnessRefinementEvent,
    HarnessScope,
    HarnessState,
    REFINEMENT_KINDS,
    RefinementKind,
    empty_harness_state,
};

/// Entry keys the store models; every other key on an entry is carried in
/// [`HarnessEntry::extensions`].
const MODELLED_ENTRY_KEYS: [&str; 15] = [
    "id",
    "kind",
    "title",
    "content",
    "path",
    "scope",
    "reference",
    "arguments",
    "metadata",
    "source",
    "created_at",
    "updated_at",
    "version",
    "targetsFingerprints",
    "lane",
];

/// The provenance an entry written before the kernel/refine split carries:
/// relabelling such rows would invent provenance.
pub const LEGACY_ENTRY_SOURCE: &str = "agent";

/// A state read from disk, with why the file did not parse when it did not.
#[derive(Debug, Clone, PartialEq)]
pub struct LoadedHarnessState {
    pub state: HarnessState,
    /// `None` for a missing or well-formed file.
    pub load_error: Option<String>,
}

pub(crate) fn kind_of(name: &str) -> Option<RefinementKind> {
    Some(match name {
        "prompt" => RefinementKind::Prompt,
        "memory" => RefinementKind::Memory,
        "skill" => RefinementKind::Skill,
        "subagent" => RefinementKind::Subagent,
        "factory" => RefinementKind::Factory,
        _ => return None,
    })
}

fn scope_of(value: Option<&Value>) -> Option<HarnessScope> {
    match value.and_then(Value::as_str) {
        Some("local") => Some(HarnessScope::Local),
        Some("global") => Some(HarnessScope::Global),
        _ => None,
    }
}

fn record(value: Option<&Value>) -> Map<String, Value> {
    value
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default()
}

/// Python `int(value)` for the version field, falling back to 1.
fn version_of(value: Option<&Value>) -> u64 {
    match value {
        Some(Value::Bool(flag)) => u64::from(*flag),
        Some(Value::Number(number)) => number.as_u64().unwrap_or(1),
        Some(Value::String(text)) => pyfmt::strip(text).parse::<u64>().unwrap_or(1),
        None | Some(Value::Null | Value::Array(_) | Value::Object(_)) => 1,
    }
}

fn text_or(value: Option<&Value>, fallback: &str) -> String {
    value
        .and_then(Value::as_str)
        .map_or_else(|| fallback.to_string(), str::to_string)
}

fn parse_entry(
    id: &str,
    kind: RefinementKind,
    raw: &Map<String, Value>,
    scope: HarnessScope,
) -> Option<HarnessEntry> {
    let title = raw.get("title")?.as_str()?.to_string();
    let content = raw.get("content")?.as_str()?.to_string();
    Some(HarnessEntry {
        id: id.to_string(),
        kind,
        title,
        content,
        path: text_or(raw.get("path"), "general"),
        scope: Some(scope_of(raw.get("scope")).unwrap_or(scope)),
        reference: record(raw.get("reference")),
        arguments: record(raw.get("arguments")),
        metadata: record(raw.get("metadata")),
        source: text_or(raw.get("source"), LEGACY_ENTRY_SOURCE),
        created_at: text_or(raw.get("created_at"), ""),
        updated_at: text_or(raw.get("updated_at"), ""),
        version: version_of(raw.get("version")),
        targets_fingerprints: raw
            .get("targetsFingerprints")
            .and_then(Value::as_array)
            .map(|items| {
                items
                    .iter()
                    .filter_map(|item| item.as_str().map(str::to_string))
                    .collect()
            })
            .unwrap_or_default(),
        lane: raw
            .get("lane")
            .and_then(Value::as_str)
            .map(|value| match value {
                "status" => super::super::RefinementLane::Status,
                _ => super::super::RefinementLane::Lesson,
            })
            .unwrap_or_default(),
        extensions: raw
            .iter()
            .filter(|(key, _)| !MODELLED_ENTRY_KEYS.contains(&key.as_str()))
            .map(|(key, value)| (key.clone(), value.clone()))
            .collect(),
    })
}

fn parse_event(raw: &Map<String, Value>) -> Option<HarnessRefinementEvent> {
    let id = raw.get("id")?.as_str()?.to_string();
    let trigger = raw.get("trigger")?.as_str()?.to_string();
    let changes = match raw.get("changes")? {
        Value::String(change) => vec![change.clone()],
        Value::Array(changes) => changes.iter().map(pyfmt::str_of).collect(),
        Value::Null | Value::Bool(_) | Value::Number(_) | Value::Object(_) => return None,
    };
    let text = |key: &str| raw.get(key).map(pyfmt::str_of).unwrap_or_default();
    Some(HarnessRefinementEvent {
        id,
        trigger,
        changes,
        evidence: text("evidence"),
        outcome: text("outcome"),
        created_at: text("created_at"),
        reason: raw
            .get("reason")
            .and_then(Value::as_str)
            .map(str::to_string),
    })
}

/// Read a parsed harness document leniently (see the module docs); a
/// value that is not a JSON object reads as the empty state.
///
/// # Panics
///
/// Never: the empty state pre-populates every kind map.
#[must_use]
pub fn parse_harness_document(document: &Value, scope: HarnessScope) -> HarnessState {
    let mut state = empty_harness_state();
    let Some(document) = document.as_object() else {
        return state;
    };
    state.schema = document.get("schema").and_then(Value::as_u64).unwrap_or(1);
    if let Some(entries) = document.get("entries").and_then(Value::as_object) {
        for name in REFINEMENT_KINDS {
            let Some(kind) = kind_of(name) else { continue };
            let Some(records) = entries.get(name).and_then(Value::as_object) else {
                continue;
            };
            let bucket = state.entries.get_mut(&kind).expect("every kind is present");
            for (id, raw) in records {
                if let Some(entry) = raw
                    .as_object()
                    .and_then(|raw| parse_entry(id, kind, raw, scope))
                {
                    bucket.insert(id.clone(), entry);
                }
            }
        }
    }
    if let Some(events) = document.get("refinements").and_then(Value::as_array) {
        state.refinements = events
            .iter()
            .filter_map(Value::as_object)
            .filter_map(parse_event)
            .collect();
    }
    state.extensions = document
        .iter()
        .filter(|(key, _)| !matches!(key.as_str(), "schema" | "entries" | "refinements"))
        .map(|(key, value)| (key.clone(), value.clone()))
        .collect();
    state
}

/// The Python `_type_name` of a top-level JSON value.
fn top_level_type(value: &Value) -> &'static str {
    match value {
        Value::Array(_) => "a list",
        Value::String(text) if text.is_empty() => "an empty string",
        other => pyfmt::type_name(other),
    }
}

/// Why `raw` is not a harness document, or `None` when it is one.
fn document_error(raw: &str) -> (Value, Option<String>) {
    match serde_json::from_str::<Value>(raw) {
        Ok(value) if value.is_object() => (value, None),
        Ok(value) => {
            let error = format!(
                "top-level JSON is {}, not an object",
                top_level_type(&value)
            );
            (Value::Null, Some(error))
        }
        Err(error) => (Value::Null, Some(format!("JSONDecodeError: {error}"))),
    }
}

/// Where a harness state document is kept when it is not a file. Installed
/// process-wide with [`set_harness_document_backend`] by the host that owns
/// the store (`pa-memory` keeps the documents in its database). Every reader
/// and writer of a harness state file goes through this module's functions,
/// so an installed backend answers for all of them; the lock that guards a
/// read-modify-write is unchanged.
pub trait HarnessDocumentBackend: Send + Sync {
    /// The document's text, or `None` when there is no document at `path`.
    fn read(&self, path: &Path) -> Option<String>;

    /// Stores `text` as the document at `path`, replacing any earlier one.
    ///
    /// # Errors
    ///
    /// The document cannot be stored.
    fn write(&self, path: &Path, text: &str) -> anyhow::Result<()>;

    /// Whether a document exists at `path`.
    fn exists(&self, path: &Path) -> bool;
}

static HARNESS_DOCUMENT_BACKEND: RwLock<Option<Arc<dyn HarnessDocumentBackend>>> =
    RwLock::new(None);

fn installed_backend() -> Option<Arc<dyn HarnessDocumentBackend>> {
    HARNESS_DOCUMENT_BACKEND
        .read()
        .unwrap_or_else(PoisonError::into_inner)
        .clone()
}

/// Installs (`Some`) or removes (`None`) the process-wide harness document
/// backend. Without one, harness state lives in its files.
pub fn set_harness_document_backend(backend: Option<Arc<dyn HarnessDocumentBackend>>) {
    *HARNESS_DOCUMENT_BACKEND
        .write()
        .unwrap_or_else(PoisonError::into_inner) = backend;
}

/// Whether the harness state document at `path` exists: the installed
/// backend's answer, else the file's.
#[must_use]
pub fn harness_document_exists(path: &Path) -> bool {
    match installed_backend() {
        Some(backend) => backend.exists(path),
        None => path.is_file(),
    }
}

/// The raw bytes of the harness state document at `path`; `None` when there
/// is none (a missing file, or a backend without a document).
fn read_document_bytes(path: &Path) -> std::io::Result<Option<Vec<u8>>> {
    if let Some(backend) = installed_backend() {
        return Ok(backend.read(path).map(String::into_bytes));
    }
    match std::fs::read(path) {
        Ok(raw) => Ok(Some(raw)),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

/// Read the state file at `path` (see the module docs).
#[must_use]
pub fn read_harness_state_file(path: &Path, scope: HarnessScope) -> LoadedHarnessState {
    let raw = match read_document_bytes(path) {
        Ok(Some(raw)) => raw,
        Ok(None) => {
            return LoadedHarnessState {
                state: empty_harness_state(),
                load_error: None,
            };
        }
        Err(error) => {
            return LoadedHarnessState {
                state: empty_harness_state(),
                load_error: Some(format!("OSError: {error}")),
            };
        }
    };
    let (document, load_error) = match String::from_utf8(raw) {
        Ok(raw) => document_error(&raw),
        Err(error) => (Value::Null, Some(format!("UnicodeDecodeError: {error}"))),
    };
    LoadedHarnessState {
        state: parse_harness_document(&document, scope),
        load_error,
    }
}

/// The file a write replaces: the target of a symlinked state file, so an
/// alias keeps pointing at the store.
fn write_target(path: &Path) -> PathBuf {
    if let Ok(real) = std::fs::canonicalize(path) {
        return real;
    }
    match (path.parent(), path.file_name()) {
        (Some(parent), Some(name)) => std::fs::canonicalize(parent)
            .map_or_else(|_| path.to_path_buf(), |parent| parent.join(name)),
        _ => path.to_path_buf(),
    }
}

/// Copy a state file that does not parse aside, so the write that follows
/// never destroys the only copy of its entries.
fn back_up_unparsed(path: &Path) -> std::io::Result<()> {
    let raw = match std::fs::read(path) {
        Ok(raw) => raw,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error),
    };
    let parses = String::from_utf8(raw).is_ok_and(|raw| document_error(&raw).1.is_none());
    if parses {
        return Ok(());
    }
    let name = path
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_default();
    let backup = path.with_file_name(format!(
        "{name}.corrupt-{}-{}",
        pyfmt::compact_stamp_now(),
        std::process::id()
    ));
    std::fs::copy(path, backup).map(|_| ())
}

#[cfg(unix)]
fn existing_mode(path: &Path) -> Option<u32> {
    use std::os::unix::fs::PermissionsExt as _;
    std::fs::metadata(path)
        .ok()
        .map(|metadata| metadata.permissions().mode() & 0o7777)
}

fn write_temp(temp: &Path, target: &Path, content: &str) -> std::io::Result<()> {
    use std::io::Write as _;
    let mut open = std::fs::OpenOptions::new();
    open.write(true).create_new(true);
    #[cfg(unix)]
    let mode = existing_mode(target);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        // Never looser than the destination; a new file is owner-only
        // (within the umask).
        open.mode(mode.unwrap_or(0o600));
    }
    #[cfg(not(unix))]
    let _ = target;
    let mut file = open.open(temp)?;
    file.write_all(content.as_bytes())?;
    file.sync_all()?;
    #[cfg(unix)]
    if let Some(mode) = mode {
        // The umask narrowed the create; the destination's bits win.
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::set_permissions(temp, std::fs::Permissions::from_mode(mode))?;
    }
    Ok(())
}

/// Write `state` to the state file at `path` (see the module docs).
///
/// # Errors
///
/// The directory cannot be created, an unparsed file cannot be backed up,
/// or the temp write or the rename fails (the previous file is then
/// untouched and no temp file is left behind).
pub(crate) fn write_harness_state_file(
    path: &Path,
    state: &HarnessState,
) -> anyhow::Result<PathBuf> {
    let content = format!("{}\n", serde_json::to_string_pretty(state)?);
    if let Some(backend) = installed_backend() {
        backend.write(path, &content)?;
        return Ok(path.to_path_buf());
    }
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    back_up_unparsed(path)?;
    let target = write_target(path);
    let name = target
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_default();
    let temp = target.with_file_name(format!(
        "{name}.{}.{}.tmp",
        std::process::id(),
        uuid::Uuid::new_v4().simple()
    ));
    let written = write_temp(&temp, &target, &content)
        .and_then(|()| crate::platform::rename_onto(&temp, &target));
    if written.is_err() {
        let _ = std::fs::remove_file(&temp);
    }
    written?;
    // The harness state is durable (upstream #3380's durability class): the
    // synced temp file's rename survives a crash only once its directory is
    // synced too.
    crate::platform::fs::sync_directory(target.parent().unwrap_or_else(|| Path::new(".")))?;
    Ok(path.to_path_buf())
}

/// The raw text of the harness state document at `path`, through the same
/// seam as [`read_harness_state_file`]: `None` when there is no document.
/// For a producer that keeps keys the typed state does not model.
///
/// # Errors
///
/// The file exists but cannot be read (no backend installed).
pub fn read_harness_document_text(path: &Path) -> std::io::Result<Option<String>> {
    if let Some(backend) = installed_backend() {
        return Ok(backend.read(path));
    }
    match std::fs::read_to_string(path) {
        Ok(text) => Ok(Some(text)),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

/// Replaces the harness state document at `path` with `text`, through the
/// same seam as [`write_harness_state_file`]. Without a backend the file is
/// replaced by a temp file renamed over the file a symlink names, keeping its
/// mode (owner-only for a new file); no backup is taken.
///
/// # Errors
///
/// The directory cannot be created, or the temp write or the rename fails.
pub fn write_harness_document_text(path: &Path, text: &str) -> std::io::Result<()> {
    if let Some(backend) = installed_backend() {
        return backend.write(path, text).map_err(std::io::Error::other);
    }
    write_harness_document_file(path, text)
}

/// Replaces the file at `path` with `text`, never through an installed
/// backend: the write [`write_harness_document_text`] makes without one, and
/// what a backend falls back to when its database cannot be written.
///
/// # Errors
///
/// The directory cannot be created, or the temp write or the rename fails.
pub fn write_harness_document_file(path: &Path, text: &str) -> std::io::Result<()> {
    use std::io::Write as _;
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let target = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    let mode = crate::platform::file_mode(&target);
    let name = target
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_default();
    let temp = target.with_file_name(format!(
        "{name}.{}.{}.tmp",
        std::process::id(),
        uuid::Uuid::new_v4().simple()
    ));
    let written = (|| {
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create_new(true);
        crate::platform::set_private_mode(&mut options);
        let mut file = options.open(&temp)?;
        file.write_all(text.as_bytes())?;
        file.sync_all()?;
        drop(file);
        crate::platform::rename_onto(&temp, &target)
    })();
    if written.is_err() {
        let _ = std::fs::remove_file(&temp);
    }
    written?;
    match mode {
        Some(mode) => set_file_mode(&target, mode),
        None => crate::platform::restrict_file(&target),
    }
}

#[cfg(unix)]
fn set_file_mode(path: &Path, mode: u32) -> std::io::Result<()> {
    use std::os::unix::fs::PermissionsExt as _;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode & 0o777))
}

/// No mode bits to carry over off unix: only confirm the file landed.
#[cfg(not(unix))]
fn set_file_mode(path: &Path, _mode: u32) -> std::io::Result<()> {
    std::fs::metadata(path).map(|_| ())
}
