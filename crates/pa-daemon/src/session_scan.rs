//! The saved-session roster scan (`list_sessions`), gated by a bounded
//! first-line header read: a parseable non-`session` first record skips the
//! file, while an unparseable or blank first line leaves the fold to decide
//! (TS never invalidates on a parse failure).

use std::cmp::Reverse;
use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant, UNIX_EPOCH};

use pa_core::session::catalog_cache::{
    self,
    CatalogEntry,
    CatalogFile,
    CatalogFileKey,
    CatalogSessionRow,
    CatalogUsage,
    SessionCatalogCache,
};

use crate::session_store::{
    SESSION_LIST_HEADER_READ_MAX_BYTES,
    SessionInfo,
    parse_session_header_line,
    persist_info_sidecar,
    read_first_line_bounded_from,
    read_session_info_from,
};
use crate::session_usage::SessionUsageSummary;

/// The version of the rules that derive a [`SessionInfo`] from a session
/// file's content (the scan fold and the row build). A catalog cache serves
/// only rows recorded under this exact version: bump it on any change to
/// what a file lists as, or cached rows keep the old rules.
const SESSION_ROW_VERSION: u32 = 3;

/// The bounded header read's verdict for one roster file.
enum HeaderGate {
    /// The complete first line is a valid `session` header: the fold fills
    /// the row.
    Header,
    /// A parseable first record that is not the `session` header: TS marks
    /// the file invalid (`acc.invalid`) — skip it without the fold.
    NotAHeader,
    /// The first line does not end within the bound (an over-long header, an
    /// unreadable file): the fold decides.
    Unjudged,
}

fn bounded_header_gate(file: &mut fs::File) -> HeaderGate {
    let Some(line) = read_first_line_bounded_from(file, SESSION_LIST_HEADER_READ_MAX_BYTES) else {
        return HeaderGate::Unjudged;
    };
    let Ok(text) = std::str::from_utf8(&line) else {
        // A full read of the file would fail on the same bytes (`read_to_string`).
        return HeaderGate::NotAHeader;
    };
    if text.trim().is_empty() {
        // A blank first line judges nothing: the fold skips blank lines and
        // may find the header on a later one.
        return HeaderGate::Unjudged;
    }
    // Parse failures never invalidate the file (TS `foldSessionScanLine`):
    // a later `session` header may still produce the row, so the fold decides.
    if serde_json::from_str::<serde_json::Value>(text).is_err() {
        return HeaderGate::Unjudged;
    }
    // A parseable first record that is not the `session` header marks the
    // file invalid (TS `acc.invalid`): the gate skips it without the fold.
    if parse_session_header_line(text).is_some() {
        HeaderGate::Header
    } else {
        HeaderGate::NotAHeader
    }
}

/// One file's roster row: `None` when the file produces none. One open serves
/// the gate and the fold, pinning both to the same inode (a rename racing two
/// handles could judge one file and fold another). A fold the sidecar did not
/// cover backfills it, so the next cold process loads this row cheaply.
fn roster_session_info(path: &Path) -> Option<SessionInfo> {
    let mut file = fs::File::open(path).ok()?;
    match bounded_header_gate(&mut file) {
        HeaderGate::NotAHeader => None,
        HeaderGate::Header | HeaderGate::Unjudged => {
            let (info, sidecar_behind) = read_session_info_from(&mut file, path)?;
            if sidecar_behind {
                persist_info_sidecar(path);
            }
            Some(info)
        }
    }
}

/// One walk over the store: the folded rows, the files after the walk, and
/// the cursor that resumes after the last walked file (`None` at the end).
pub struct SessionPage {
    pub infos: Vec<SessionInfo>,
    pub remaining: usize,
    pub next_cursor: Option<String>,
}

/// The walk order's key: newest mtime first, the file name breaking ties, so
/// the initial snapshot order is total.
type WalkKey = (Reverse<u128>, String);

struct WalkSnapshot {
    session_dir: PathBuf,
    files: Arc<Vec<PathBuf>>,
    last_used: Instant,
}

fn walk_snapshots() -> &'static Mutex<HashMap<String, WalkSnapshot>> {
    static SNAPSHOTS: OnceLock<Mutex<HashMap<String, WalkSnapshot>>> = OnceLock::new();
    SNAPSHOTS.get_or_init(Default::default)
}

fn snapshot_files(session_dir: &Path, cursor: Option<&str>) -> (String, Arc<Vec<PathBuf>>, usize) {
    if let Some((id, offset)) = cursor
        .and_then(|cursor| cursor.strip_prefix("snapshot:"))
        .and_then(|cursor| cursor.split_once(':'))
        .and_then(|(id, offset)| offset.parse::<usize>().ok().map(|offset| (id, offset)))
    {
        let mut snapshots = walk_snapshots()
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        snapshots.retain(|_, snapshot| snapshot.last_used.elapsed() < Duration::from_secs(300));
        if let Some(snapshot) = snapshots.get_mut(id)
            && snapshot.session_dir == session_dir
            && offset <= snapshot.files.len()
        {
            snapshot.last_used = Instant::now();
            return (id.to_string(), Arc::clone(&snapshot.files), offset);
        }
    }
    let mut files: Vec<(WalkKey, PathBuf)> = fs::read_dir(session_dir)
        .into_iter()
        .flatten()
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| path.extension().and_then(|e| e.to_str()) == Some("jsonl"))
        .filter_map(|path| {
            let modified = fs::metadata(&path).and_then(|m| m.modified()).ok()?;
            let modified_ns = modified
                .duration_since(UNIX_EPOCH)
                .map_or(0, |since| since.as_nanos());
            let name = path.file_name()?.to_string_lossy().into_owned();
            Some(((Reverse(modified_ns), name), path))
        })
        .collect();
    files.sort_unstable();
    (
        uuid::Uuid::new_v4().to_string(),
        Arc::new(files.into_iter().map(|(_, path)| path).collect()),
        0,
    )
}

fn retain_snapshot(id: String, session_dir: &Path, files: Arc<Vec<PathBuf>>) {
    let mut snapshots = walk_snapshots()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    snapshots.retain(|_, snapshot| snapshot.last_used.elapsed() < Duration::from_secs(300));
    if !snapshots.contains_key(&id)
        && snapshots.len() >= 32
        && let Some(oldest) = snapshots
            .iter()
            .min_by_key(|(_, snapshot)| snapshot.last_used)
            .map(|(id, _)| id.clone())
    {
        snapshots.remove(&oldest);
    }
    snapshots.insert(
        id,
        WalkSnapshot {
            session_dir: session_dir.to_path_buf(),
            files,
            last_used: Instant::now(),
        },
    );
}

/// List every valid session file in a directory, most recently modified first.
/// The rich-field fold runs sequentially: a measured parallel fold loses to
/// cross-core cacheline/futex costs on a loaded box (425ms vs 137ms over 1412 files).
#[must_use]
pub fn list_sessions(session_dir: &Path) -> Vec<SessionInfo> {
    list_sessions_with(session_dir, None, None, |_, _, _| true).infos
}

/// [`list_sessions`] as a page with the saved-catalog stream's per-file
/// callback. The first request snapshots the names in mtime order; continuations retain that
/// file order even when sessions change. Expired cursors restart the walk; the TUI deduplicates
/// repeated paths. At most 32 snapshots are kept, expiring after five idle minutes.
/// The fold walks only the files after `cursor`, at most `limit` of
/// them. `on_row` receives rows as each fold completes, so rows reach the
/// client DURING the scan, newest first. `false` stops the scan.
pub fn list_sessions_with(
    session_dir: &Path,
    cursor: Option<&str>,
    limit: Option<usize>,
    on_row: impl FnMut(usize, usize, &SessionInfo) -> bool,
) -> SessionPage {
    list_sessions_through(
        session_dir,
        cursor,
        limit,
        catalog_cache::installed(),
        on_row,
    )
}

/// [`list_sessions_with`] over an explicit catalog cache (`None` folds every
/// file).
fn list_sessions_through(
    session_dir: &Path,
    cursor: Option<&str>,
    limit: Option<usize>,
    cache: Option<&dyn SessionCatalogCache>,
    mut on_row: impl FnMut(usize, usize, &SessionInfo) -> bool,
) -> SessionPage {
    let (snapshot_id, snapshot, start) = snapshot_files(session_dir, cursor);
    let files = &snapshot[start..];
    let walk = limit.map_or(files.len(), |limit| limit.max(1).min(files.len()));
    let mut infos = Vec::new();
    let mut walked = 0;
    let mut stopped = false;
    for (index, path) in files[..walk].iter().enumerate() {
        walked = index + 1;
        let info = match cache {
            Some(cache) => match fs::metadata(path)
                .ok()
                .and_then(|metadata| CatalogFileKey::from_metadata(&metadata))
            {
                Some(key) => cached_roster_session_info(
                    cache,
                    &CatalogFile {
                        session_dir,
                        path: path.as_path(),
                        key,
                        fold_version: SESSION_ROW_VERSION,
                    },
                ),
                None => roster_session_info(path),
            },
            None => roster_session_info(path),
        };
        if let Some(info) = info {
            // `false` stops the scan: the consumer is gone, so the remaining
            // folds serve nobody — the scan returns the rows it has.
            if !on_row(index, walk, &info) {
                stopped = true;
                break;
            }
            infos.push(info);
        }
    }
    // The snapshot is the whole directory listing, so a cache sweep evicts
    // only rows for files that are gone - safe even on a partial page. A
    // stopped scan (the consumer went away) never reports a finished scan.
    if let Some(cache) = cache
        && !stopped
    {
        cache.scan_finished(session_dir, snapshot.as_slice());
    }
    let remaining = files.len() - walked;
    let next_cursor = (remaining > 0).then(|| {
        let cursor = format!("snapshot:{snapshot_id}:{}", start + walked);
        retain_snapshot(snapshot_id, session_dir, Arc::clone(&snapshot));
        cursor
    });
    SessionPage {
        infos,
        remaining,
        next_cursor,
    }
}

/// One file's row through the catalog cache: a hit is served without the
/// fold; a miss folds and records the result when the file's key held
/// across the fold (a racing append must never be cached under the old key).
fn cached_roster_session_info(
    cache: &dyn SessionCatalogCache,
    file: &CatalogFile<'_>,
) -> Option<SessionInfo> {
    match cache.lookup(file) {
        Some(CatalogEntry::Session(row)) => return Some(info_from_row(file.path, *row)),
        Some(CatalogEntry::NotASession) => return None,
        None => {}
    }
    let info = roster_session_info(file.path);
    let unchanged = fs::metadata(file.path)
        .ok()
        .and_then(|metadata| CatalogFileKey::from_metadata(&metadata))
        == Some(file.key);
    if unchanged {
        let entry = match &info {
            Some(info) => CatalogEntry::Session(Box::new(row_from_info(info))),
            None => CatalogEntry::NotASession,
        };
        cache.record(file, entry);
    }
    info
}

fn row_from_info(info: &SessionInfo) -> CatalogSessionRow {
    CatalogSessionRow {
        id: info.id.clone(),
        cwd: info.cwd.clone(),
        name: info.name.clone(),
        state: info.state.clone(),
        model: info.model.clone(),
        thinking_level: info.thinking_level.clone(),
        git_branch: info.git_branch.clone(),
        ai_title: info.ai_title.clone(),
        pr_link: info.pr_link.clone(),
        parent_session_path: info.parent_session_path.clone(),
        rlm_depth: info.rlm_depth,
        created: info.created.clone(),
        modified: info.modified.clone(),
        message_count: info.message_count,
        first_message: info.first_message.clone(),
        all_messages_text: info.all_messages_text.clone(),
        usage: info.usage.as_ref().map(|usage| CatalogUsage {
            input_tokens: usage.input_tokens,
            output_tokens: usage.output_tokens,
            cost: usage.cost,
        }),
    }
}

fn info_from_row(path: &Path, row: CatalogSessionRow) -> SessionInfo {
    let CatalogSessionRow {
        id,
        cwd,
        name,
        state,
        model,
        thinking_level,
        git_branch,
        ai_title,
        pr_link,
        parent_session_path,
        rlm_depth,
        created,
        modified,
        message_count,
        first_message,
        all_messages_text,
        usage,
    } = row;
    SessionInfo {
        path: path.to_path_buf(),
        id,
        cwd,
        name,
        state,
        model,
        thinking_level,
        git_branch,
        ai_title,
        pr_link,
        parent_session_path,
        rlm_depth,
        created,
        modified,
        message_count,
        first_message,
        all_messages_text,
        usage: usage.map(|usage| SessionUsageSummary {
            input_tokens: usage.input_tokens,
            output_tokens: usage.output_tokens,
            cost: usage.cost,
        }),
        // Ledger-derived, never the file's: the listing arm attaches it.
        deleted_descendant_usage: None,
    }
}
