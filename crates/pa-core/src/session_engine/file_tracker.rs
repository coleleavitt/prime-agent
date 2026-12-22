//! The files the model has read, host-side: what the changed-file and
//! re-read reminders compare against (Claude Code's `readFileState`).
//!
//! The kernel reports the files each cell opened (`fileAccess` on the
//! cell's `done` frame); the executor hands them to [`FileReadTracker::sink`],
//! which only queues them. At the next turn boundary the tracker stats and
//! hashes the queued paths (the baseline), then re-checks every tracked file:
//! one whose content changed since the model last read or wrote it is
//! reported once, with the changed lines when the old copy is small enough to
//! keep. A cell's own writes refresh the baseline silently (the model made
//! that change). Compaction clears the tracker: what the model read before it
//! is no longer in its context.

use std::collections::{HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::SystemTime;

use sha2::{Digest, Sha256};

use crate::kernel::shared::{FileAccessSink, KernelFileAccess};

/// Files larger than this are not tracked at all.
pub const MAX_TRACKED_FILE_BYTES: u64 = 1024 * 1024;
/// Files up to this size keep their content, so a change can show its lines.
pub const MAX_KEPT_CONTENT_BYTES: usize = 64 * 1024;
/// How many files the tracker follows (the least recently read drop first).
pub const MAX_TRACKED_FILES: usize = 256;
/// A changed region longer than this many lines is not shown.
const MAX_SNIPPET_LINES: usize = 40;
/// Lines of unchanged context around a changed region.
const SNIPPET_CONTEXT_LINES: usize = 2;
/// Longer snippet lines (minified code, JSON blobs) are cut to this many chars.
const MAX_SNIPPET_LINE_CHARS: usize = 300;
/// A snippet longer than this is not shown; the model re-reads the file instead.
const MAX_SNIPPET_CHARS: usize = 4_000;

#[derive(Debug, Clone)]
struct FileRecord {
    modified: Option<SystemTime>,
    len: u64,
    hash: [u8; 32],
    content: Option<String>,
}

/// One tracked file whose content changed since the model last saw it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChangedFile {
    pub path: PathBuf,
    /// The changed lines of the new content (`cat -n` numbering), when the
    /// old copy was kept and the region is short.
    pub snippet: Option<String>,
}

/// What one boundary found.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FileNotes {
    pub changed: Vec<ChangedFile>,
    /// Files a cell re-read whose content had not changed since the
    /// previous read (each reported once until the tracker clears).
    pub rereads: Vec<PathBuf>,
}

#[derive(Default)]
struct TrackerState {
    pending: Vec<KernelFileAccess>,
    records: HashMap<PathBuf, FileRecord>,
    /// Least recently touched first.
    order: VecDeque<PathBuf>,
    noted_rereads: HashSet<PathBuf>,
    /// What a boundary found but the caller did not render (the per-row
    /// caps): reported first at the next boundary, so nothing is lost.
    carried: FileNotes,
}

impl TrackerState {
    fn touch(&mut self, path: &Path, record: FileRecord) {
        self.order.retain(|known| known != path);
        self.order.push_back(path.to_path_buf());
        self.records.insert(path.to_path_buf(), record);
        while self.order.len() > MAX_TRACKED_FILES {
            if let Some(oldest) = self.order.pop_front() {
                self.records.remove(&oldest);
            }
        }
    }

    fn forget(&mut self, path: &Path) {
        self.order.retain(|known| known != path);
        self.records.remove(path);
    }
}

/// The session's read-file state.
#[derive(Default)]
pub struct FileReadTracker {
    state: Mutex<TrackerState>,
}

fn snapshot(path: &Path) -> Option<FileRecord> {
    let metadata = std::fs::metadata(path).ok()?;
    if !metadata.is_file() || metadata.len() > MAX_TRACKED_FILE_BYTES {
        return None;
    }
    let bytes = std::fs::read(path).ok()?;
    // Binary files are not reminder material.
    if bytes.iter().take(8192).any(|byte| *byte == 0) {
        return None;
    }
    let hash: [u8; 32] = Sha256::digest(&bytes).into();
    let content = (bytes.len() <= MAX_KEPT_CONTENT_BYTES)
        .then(|| String::from_utf8(bytes).ok())
        .flatten();
    Some(FileRecord {
        modified: metadata.modified().ok(),
        len: metadata.len(),
        hash,
        content,
    })
}

impl FileReadTracker {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, TrackerState> {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// The kernel executor's listener: it only queues the access (the
    /// file I/O runs at the boundary, off the async runtime).
    #[must_use]
    pub fn sink(self: &Arc<Self>) -> FileAccessSink {
        let tracker = Arc::downgrade(self);
        Arc::new(move |access: &KernelFileAccess| {
            if let Some(tracker) = tracker.upgrade() {
                tracker.queue(access.clone());
            }
        })
    }

    /// Queue one cell's file access for the next boundary.
    pub fn queue(&self, access: KernelFileAccess) {
        if !access.is_empty() {
            self.lock().pending.push(access);
        }
    }

    /// Forget everything (compaction: the model no longer holds what it read).
    pub fn clear(&self) {
        *self.lock() = TrackerState::default();
    }

    /// Record the queued accesses, then re-check the tracked files. Blocking
    /// file I/O: run it off the async runtime.
    pub fn boundary(&self) -> FileNotes {
        let pending = std::mem::take(&mut self.lock().pending);
        let mut notes = std::mem::take(&mut self.lock().carried);
        for access in pending {
            self.record_access(&access, &mut notes);
        }
        let tracked: Vec<(PathBuf, FileRecord)> = {
            let state = self.lock();
            state
                .order
                .iter()
                .rev()
                .filter_map(|path| Some((path.clone(), state.records.get(path)?.clone())))
                .collect()
        };
        for (path, record) in tracked {
            match std::fs::metadata(&path) {
                Ok(metadata)
                    if metadata.len() == record.len
                        && metadata.modified().ok() == record.modified =>
                {
                    continue;
                }
                Ok(_) => {}
                Err(_) => {
                    self.lock().forget(&path);
                    continue;
                }
            }
            let Some(current) = snapshot(&path) else {
                self.lock().forget(&path);
                continue;
            };
            if current.hash != record.hash {
                let snippet = match (&record.content, &current.content) {
                    (Some(old), Some(new)) => change_snippet(old, new),
                    _ => None,
                };
                notes.changed.push(ChangedFile {
                    path: path.clone(),
                    snippet,
                });
                // A changed file's next unchanged re-read is news again.
                self.lock().noted_rereads.remove(&path);
            }
            let mut state = self.lock();
            if let Some(slot) = state.records.get_mut(&path) {
                *slot = current;
            }
        }
        notes.changed = dedupe_changed(notes.changed);
        notes
    }

    /// Hand back what a boundary found but was not rendered (the rest past a
    /// row's caps). The next boundary reports it first. Its records were
    /// already refreshed, so a deferred change would otherwise be lost.
    pub fn defer(&self, rest: FileNotes) {
        if rest.changed.is_empty() && rest.rereads.is_empty() {
            return;
        }
        let mut state = self.lock();
        state.carried.changed.extend(rest.changed);
        state.carried.rereads.extend(rest.rereads);
    }

    fn record_access(&self, access: &KernelFileAccess, notes: &mut FileNotes) {
        for path in &access.writes {
            match snapshot(path) {
                Some(record) => self.lock().touch(path, record),
                None => self.lock().forget(path),
            }
        }
        for path in &access.reads {
            if access.writes.contains(path) {
                continue;
            }
            let Some(record) = snapshot(path) else {
                continue;
            };
            let mut state = self.lock();
            let unchanged = state
                .records
                .get(path)
                .is_some_and(|known| known.hash == record.hash);
            if unchanged && state.noted_rereads.insert(path.clone()) {
                notes.rereads.push(path.clone());
            }
            state.touch(path, record);
        }
    }
}

/// Keep one entry per path, the last one (the freshest snippet).
fn dedupe_changed(changed: Vec<ChangedFile>) -> Vec<ChangedFile> {
    let mut seen = HashSet::new();
    let mut kept: Vec<ChangedFile> = changed
        .into_iter()
        .rev()
        .filter(|file| seen.insert(file.path.clone()))
        .collect();
    kept.reverse();
    kept
}

/// The lines of `new` around its change from `old`, numbered like `cat -n`;
/// `None` when the region is too long to be worth showing.
#[must_use]
pub fn change_snippet(old: &str, new: &str) -> Option<String> {
    let old_lines: Vec<&str> = old.lines().collect();
    let new_lines: Vec<&str> = new.lines().collect();
    let prefix = old_lines
        .iter()
        .zip(&new_lines)
        .take_while(|(left, right)| left == right)
        .count();
    let max_suffix = old_lines.len().min(new_lines.len()) - prefix;
    let suffix = old_lines
        .iter()
        .rev()
        .zip(new_lines.iter().rev())
        .take(max_suffix)
        .take_while(|(left, right)| left == right)
        .count();
    let changed_end = new_lines.len() - suffix;
    if changed_end.saturating_sub(prefix) > MAX_SNIPPET_LINES {
        return None;
    }
    let start = prefix.saturating_sub(SNIPPET_CONTEXT_LINES);
    let end = (changed_end + SNIPPET_CONTEXT_LINES).min(new_lines.len());
    if start >= end {
        return Some("(the file is now empty)".to_string());
    }
    let snippet = new_lines[start..end]
        .iter()
        .enumerate()
        .map(|(offset, line)| {
            let number = start + offset + 1;
            if line.chars().count() > MAX_SNIPPET_LINE_CHARS {
                let cut: String = line.chars().take(MAX_SNIPPET_LINE_CHARS).collect();
                format!("{number:>6}\t{cut}…")
            } else {
                format!("{number:>6}\t{line}")
            }
        })
        .collect::<Vec<_>>()
        .join("\n");
    (snippet.chars().count() <= MAX_SNIPPET_CHARS).then_some(snippet)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn long_snippet_line_is_truncated() {
        let old = "a\nb\nc\n";
        let new = format!("a\n{}\nc\n", "x".repeat(10_000));
        let snippet = change_snippet(old, &new).expect("snippet");
        assert!(snippet.chars().count() < 400);
        assert!(snippet.contains('…'));
    }

    #[test]
    fn oversized_snippet_is_dropped() {
        let old = (0..30)
            .map(|i| format!("line {i}"))
            .collect::<Vec<_>>()
            .join("\n");
        let new = (0..30)
            .map(|i| format!("{i}{}", "y".repeat(250)))
            .collect::<Vec<_>>()
            .join("\n");
        assert!(change_snippet(&old, &new).is_none());
    }

    #[test]
    fn small_change_still_shows() {
        let snippet = change_snippet("a\nb\nc\n", "a\nB\nc\n").expect("snippet");
        assert!(snippet.contains("\tB"));
    }
}
