//! The refinement-history JSONL files as append-only logs that taps follow
//! with byte cursors, and the size cap on the local mirror.
//!
//! The local mirror (`local_refinement_history.jsonl`) is a copy for taps; the
//! authoritative audit of a local refinement is the session's own row. So the
//! mirror is capped: an append that finds it at [`LOCAL_REFINEMENT_HISTORY_MAX_BYTES`]
//! or more first renames it to `<name>.1` (replacing an older `.1`), the way
//! the agent log rotates. Appends take `<name>.lock` so two writers cannot
//! both rotate.
//!
//! A tap remembers its place as a byte offset in a cursor file (a bare
//! number, the format existing installs hold) and, beside it in
//! `<cursor>.head`, a fingerprint of the first line of the file that offset
//! was taken in. [`read_history_tail`] uses the fingerprint to tell a
//! rotation apart from growth: when the current file no longer starts with
//! that line, the tap finishes the rotated file from its offset and then
//! reads the new file from the start. A cursor without the fingerprint
//! (written before rotation existed) falls back on sizes: an offset past the
//! end of the current file is taken as a rotation when `.1` reaches it.
//! Only complete lines are consumed, so a line still being appended is read
//! on the next drain.

use std::fs::{File, OpenOptions};
use std::io::{self, BufRead, BufReader, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

/// The local mirror's rotation threshold (16 MiB: at most twice that on disk
/// with `.1`).
pub const LOCAL_REFINEMENT_HISTORY_MAX_BYTES: u64 = 16 * 1024 * 1024;

/// The suffix of the rotated generation.
pub const ROTATED_HISTORY_SUFFIX: &str = ".1";

/// The suffix of a cursor's first-line fingerprint sidecar.
pub const CURSOR_HEAD_SUFFIX: &str = ".head";

fn with_suffix(path: &Path, suffix: &str) -> PathBuf {
    let mut name = path.as_os_str().to_owned();
    name.push(suffix);
    PathBuf::from(name)
}

/// `<history>.1`, where a rotated history continues.
#[must_use]
pub fn rotated_history_path(history: &Path) -> PathBuf {
    with_suffix(history, ROTATED_HISTORY_SUFFIX)
}

/// `<cursor>.head`, the fingerprint of the file a cursor's offset is in.
#[must_use]
pub fn cursor_head_path(cursor: &Path) -> PathBuf {
    with_suffix(cursor, CURSOR_HEAD_SUFFIX)
}

/// Append one line (a trailing newline is added) to `history`, first
/// rotating it to `<history>.1` when it holds `max_bytes` or more.
///
/// # Errors
///
/// Error when the lock, the rename or the append fails.
pub fn append_history_line(history: &Path, line: &str, max_bytes: u64) -> io::Result<()> {
    let lock = OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(with_suffix(history, ".lock"))?;
    crate::platform::lock_exclusive(&lock)?;
    match std::fs::metadata(history) {
        Ok(metadata) if metadata.len() >= max_bytes && metadata.len() > 0 => {
            std::fs::rename(history, rotated_history_path(history))?;
        }
        Ok(_) => {}
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(error),
    }
    let mut bytes = Vec::with_capacity(line.len() + 1);
    bytes.extend_from_slice(line.as_bytes());
    bytes.push(b'\n');
    let mut file = OpenOptions::new().create(true).append(true).open(history)?;
    file.write_all(&bytes)?;
    // The lock is released when `lock` drops.
    Ok(())
}

/// FNV-1a over a file's first line: stable across builds and platforms.
fn fingerprint(line: &[u8]) -> u64 {
    line.iter().fold(0xcbf2_9ce4_8422_2325, |hash, byte| {
        (hash ^ u64::from(*byte)).wrapping_mul(0x0100_0000_01b3)
    })
}

/// An open history file: its length and the fingerprint of its first
/// complete line (none while the file has no complete line).
struct Opened {
    file: File,
    len: u64,
    head: Option<u64>,
}

fn open_history(path: &Path) -> io::Result<Option<Opened>> {
    let file = match File::open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    };
    let len = file.metadata()?.len();
    let mut first = Vec::new();
    BufReader::new(&file).read_until(b'\n', &mut first)?;
    let head = first.ends_with(b"\n").then(|| fingerprint(&first));
    Ok(Some(Opened { file, len, head }))
}

/// The complete lines of `opened` from `from` on, and the offset after the
/// last of them.
fn complete_lines_from(opened: &mut Opened, from: u64) -> io::Result<(Vec<Vec<u8>>, u64)> {
    if from >= opened.len {
        return Ok((Vec::new(), from));
    }
    opened.file.seek(SeekFrom::Start(from))?;
    let mut tail = Vec::new();
    (&opened.file)
        .take(opened.len - from)
        .read_to_end(&mut tail)?;
    let Some(end) = tail.iter().rposition(|byte| *byte == b'\n') else {
        return Ok((Vec::new(), from));
    };
    let lines = tail[..end]
        .split(|byte| *byte == b'\n')
        .filter(|line| !line.is_empty())
        .map(<[u8]>::to_vec)
        .collect();
    Ok((lines, from + end as u64 + 1))
}

/// The lines a tap has not consumed yet, and where its cursor goes once it
/// has (see [`HistoryTail::commit`]).
#[derive(Debug)]
pub struct HistoryTail {
    lines: Vec<Vec<u8>>,
    cursor: PathBuf,
    offset: u64,
    head: Option<u64>,
    advanced: bool,
}

impl HistoryTail {
    /// The new lines, oldest first, without their newlines.
    pub fn lines(&self) -> impl Iterator<Item = &[u8]> {
        self.lines.iter().map(Vec::as_slice)
    }

    /// The byte offset the cursor moves to (in the current file).
    #[must_use]
    pub fn offset(&self) -> u64 {
        self.offset
    }

    /// Save the cursor past the lines read: the offset, then its file's
    /// fingerprint. Nothing is written when nothing moved.
    ///
    /// # Errors
    ///
    /// Error when a cursor file cannot be written.
    pub fn commit(&self) -> io::Result<()> {
        if !self.advanced {
            return Ok(());
        }
        if let Some(parent) = self.cursor.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let head_path = cursor_head_path(&self.cursor);
        match self.head {
            Some(head) => write_atomic(&head_path, &format!("{head:016x}"))?,
            None => match std::fs::remove_file(&head_path) {
                Ok(()) => {}
                Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                Err(error) => return Err(error),
            },
        }
        write_atomic(&self.cursor, &self.offset.to_string())
    }
}

fn write_atomic(path: &Path, body: &str) -> io::Result<()> {
    let tmp = with_suffix(path, ".tmp");
    std::fs::write(&tmp, body)?;
    std::fs::rename(&tmp, path)
}

/// Where a saved offset points.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Resume {
    /// Into the current file.
    Current(u64),
    /// Into the rotated file; the current file is read from its start.
    Rotated(u64),
    /// Nowhere still on disk: read `.1` and the current file whole.
    Lost,
}

/// A history file's length and first-line fingerprint.
#[derive(Debug, Clone, Copy)]
struct Shape {
    len: u64,
    head: Option<u64>,
}

impl Opened {
    fn shape(&self) -> Shape {
        Shape {
            len: self.len,
            head: self.head,
        }
    }
}

/// A cursor's saved offset and the fingerprint of the file it was taken in.
fn load_cursor(cursor: &Path) -> (u64, Option<u64>) {
    let offset = std::fs::read_to_string(cursor)
        .ok()
        .and_then(|text| text.trim().parse::<u64>().ok())
        .unwrap_or(0);
    let head = std::fs::read_to_string(cursor_head_path(cursor))
        .ok()
        .and_then(|text| u64::from_str_radix(text.trim(), 16).ok());
    (offset, head)
}

fn resume_point(
    offset: u64,
    head: Option<u64>,
    current: Option<Shape>,
    rotated: Option<Shape>,
) -> Resume {
    let current_len = current.map_or(0, |shape| shape.len);
    if offset == 0 {
        return Resume::Current(0);
    }
    match head {
        Some(head) => {
            if current.and_then(|shape| shape.head) == Some(head) && offset <= current_len {
                Resume::Current(offset)
            } else if rotated.and_then(|shape| shape.head) == Some(head) {
                Resume::Rotated(offset)
            } else {
                Resume::Lost
            }
        }
        None if offset <= current_len => Resume::Current(offset),
        None if rotated.is_some_and(|shape| shape.len >= offset) => Resume::Rotated(offset),
        None => Resume::Current(0),
    }
}

/// Read the lines of `history` (and of its rotated `.1`, after a rotation)
/// past the cursor at `cursor`. A missing history is empty. The cursor moves
/// only when the result is [committed](HistoryTail::commit).
///
/// # Errors
///
/// Error when a history file exists but cannot be read.
pub fn read_history_tail(history: &Path, cursor: &Path) -> io::Result<HistoryTail> {
    let (saved_offset, saved_head) = load_cursor(cursor);
    let mut current = open_history(history)?;
    let mut rotated = open_history(&rotated_history_path(history))?;
    let current_head = current.as_ref().and_then(|opened| opened.head);
    let resume = resume_point(
        saved_offset,
        saved_head,
        current.as_ref().map(Opened::shape),
        rotated.as_ref().map(Opened::shape),
    );
    let mut lines = Vec::new();
    let current_from = match (resume, rotated.as_mut()) {
        (Resume::Current(offset), _) => offset,
        (Resume::Rotated(offset), Some(rotated)) => {
            lines.extend(complete_lines_from(rotated, offset)?.0);
            0
        }
        (Resume::Lost, Some(rotated)) => {
            lines.extend(complete_lines_from(rotated, 0)?.0);
            0
        }
        (Resume::Rotated(_) | Resume::Lost, None) => 0,
    };
    let offset = match current.as_mut() {
        Some(opened) => {
            let (current_lines, offset) = complete_lines_from(opened, current_from)?;
            lines.extend(current_lines);
            offset
        }
        None => 0,
    };
    Ok(HistoryTail {
        advanced: offset != saved_offset || current_head != saved_head,
        lines,
        cursor: cursor.to_path_buf(),
        offset,
        head: current_head,
    })
}

/// What [`rewrite_history`] did, or would do, to one file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RewriteStats {
    pub path: PathBuf,
    pub bytes_before: u64,
    pub bytes_after: u64,
    pub rows: usize,
    pub rows_rewritten: usize,
}

/// One generation's rewritten bytes and its line boundaries before and
/// after.
struct Rewritten {
    path: PathBuf,
    before: Shape,
    bytes: Vec<u8>,
    boundaries: Vec<(u64, u64)>,
    head: Option<u64>,
    stats: RewriteStats,
}

impl Rewritten {
    /// The new offset of the line boundary at or before `offset`.
    fn map(&self, offset: u64) -> u64 {
        self.boundaries
            .iter()
            .take_while(|(old, _)| *old <= offset)
            .last()
            .map_or(0, |(_, new)| *new)
    }
}

fn rewrite_file(
    path: &Path,
    rewrite: &mut impl FnMut(&mut serde_json::Value) -> bool,
) -> io::Result<Option<Rewritten>> {
    let Some(opened) = open_history(path)? else {
        return Ok(None);
    };
    let before = opened.shape();
    let body = std::fs::read(path)?;
    let mut bytes = Vec::with_capacity(body.len());
    let mut boundaries = Vec::new();
    let mut rows = 0;
    let mut rows_rewritten = 0;
    let mut rest: &[u8] = &body;
    let mut consumed = 0u64;
    while let Some(end) = rest.iter().position(|byte| *byte == b'\n') {
        let line = &rest[..end];
        rows += usize::from(!line.is_empty());
        let rewritten = serde_json::from_slice::<serde_json::Value>(line)
            .ok()
            .and_then(|mut row| rewrite(&mut row).then(|| serde_json::to_vec(&row).ok())?);
        match rewritten {
            Some(row) => {
                rows_rewritten += 1;
                bytes.extend_from_slice(&row);
            }
            None => bytes.extend_from_slice(line),
        }
        bytes.push(b'\n');
        consumed += end as u64 + 1;
        boundaries.push((consumed, bytes.len() as u64));
        rest = &rest[end + 1..];
    }
    // A line still being written is kept as it is.
    bytes.extend_from_slice(rest);
    let head = bytes
        .iter()
        .position(|byte| *byte == b'\n')
        .map(|end| fingerprint(&bytes[..=end]));
    let stats = RewriteStats {
        path: path.to_path_buf(),
        bytes_before: body.len() as u64,
        bytes_after: bytes.len() as u64,
        rows,
        rows_rewritten,
    };
    Ok(Some(Rewritten {
        path: path.to_path_buf(),
        before,
        bytes,
        boundaries,
        head,
        stats,
    }))
}

/// Rewrite the rows of `history` and of its rotated `.1` with `rewrite`
/// (a row it returns `true` for is written back re-serialized; every other
/// line stays byte for byte), and move each tap cursor in `cursors` to the
/// same row boundary in the rewritten file. With `write` false nothing is
/// written and the stats say what would change.
///
/// Holds the append lock, so appends of this build wait; run it while no
/// session is running (taps move their cursors without the lock). A file
/// that grows while it is rewritten is left alone and the call fails.
///
/// # Errors
///
/// Error when a file cannot be read or written, or a file changed meanwhile.
pub fn rewrite_history(
    history: &Path,
    cursors: &[PathBuf],
    write: bool,
    mut rewrite: impl FnMut(&mut serde_json::Value) -> bool,
) -> io::Result<Vec<RewriteStats>> {
    let lock = OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(with_suffix(history, ".lock"))?;
    crate::platform::lock_exclusive(&lock)?;
    let rotated = rewrite_file(&rotated_history_path(history), &mut rewrite)?;
    let current = rewrite_file(history, &mut rewrite)?;
    let stats = [&rotated, &current]
        .into_iter()
        .flatten()
        .map(|rewritten| rewritten.stats.clone())
        .collect();
    if !write {
        return Ok(stats);
    }
    let mut moved = Vec::new();
    for cursor in cursors {
        let (offset, head) = load_cursor(cursor);
        let resume = resume_point(
            offset,
            head,
            current.as_ref().map(|rewritten| rewritten.before),
            rotated.as_ref().map(|rewritten| rewritten.before),
        );
        let target = match resume {
            Resume::Current(offset) => current.as_ref().map(|file| (file, offset)),
            Resume::Rotated(offset) => rotated.as_ref().map(|file| (file, offset)),
            Resume::Lost => None,
        };
        if let Some((file, offset)) = target.filter(|(_, offset)| *offset > 0) {
            moved.push(HistoryTail {
                lines: Vec::new(),
                cursor: cursor.clone(),
                offset: file.map(offset),
                head: file.head,
                advanced: true,
            });
        }
    }
    for rewritten in [&rotated, &current].into_iter().flatten() {
        if rewritten.stats.rows_rewritten == 0 {
            continue;
        }
        if std::fs::metadata(&rewritten.path)?.len() != rewritten.before.len {
            return Err(io::Error::other(format!(
                "{} changed while it was rewritten; nothing was replaced",
                rewritten.path.display()
            )));
        }
    }
    for rewritten in [&rotated, &current].into_iter().flatten() {
        if rewritten.stats.rows_rewritten == 0 {
            continue;
        }
        let tmp = with_suffix(&rewritten.path, ".rewrite.tmp");
        let mut file = File::create(&tmp)?;
        file.write_all(&rewritten.bytes)?;
        file.sync_all()?;
        std::fs::rename(&tmp, &rewritten.path)?;
    }
    for cursor in &moved {
        cursor.commit()?;
    }
    Ok(stats)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn drain(history: &Path, cursor: &Path) -> Vec<String> {
        let tail = read_history_tail(history, cursor).unwrap();
        tail.commit().unwrap();
        tail.lines()
            .map(|line| String::from_utf8(line.to_vec()).unwrap())
            .collect()
    }

    fn row(index: usize) -> String {
        format!(r#"{{"id":"r{index}","pad":"{}"}}"#, "x".repeat(40))
    }

    /// Every line written reaches the tap exactly once, across rotations
    /// that happen between drains and in the middle of unread lines.
    #[test]
    fn a_tap_reads_every_line_once_across_rotations() {
        let dir = tempfile::tempdir().unwrap();
        let history = dir.path().join("h.jsonl");
        let cursor = dir.path().join("h.cursor");
        let cap = 200;
        let mut seen = Vec::new();
        let mut written = Vec::new();
        for index in 0..40 {
            let line = row(index);
            append_history_line(&history, &line, cap).unwrap();
            written.push(line);
            // Drain every third append: some rotations land between drains.
            if index % 3 == 2 {
                seen.extend(drain(&history, &cursor));
            }
        }
        seen.extend(drain(&history, &cursor));
        assert_eq!(seen, written);
        assert!(rotated_history_path(&history).exists());
        assert!(std::fs::metadata(&history).unwrap().len() < cap + 60);
        assert!(drain(&history, &cursor).is_empty());
    }

    /// A cursor written before rotation existed (a bare offset, no
    /// fingerprint) resumes in `.1` when the file rotated past it.
    #[test]
    fn a_legacy_cursor_resumes_in_the_rotated_file() {
        let dir = tempfile::tempdir().unwrap();
        let history = dir.path().join("h.jsonl");
        let cursor = dir.path().join("h.cursor");
        let old = format!("{}\n{}\n", row(0), row(1));
        std::fs::write(&history, &old).unwrap();
        std::fs::write(&cursor, (row(0).len() + 1).to_string()).unwrap();
        // The first line after the rotation is shorter than the saved offset,
        // as it is on an install whose mirror rotates at 16 MiB.
        let first = r#"{"id":"r2"}"#;
        append_history_line(&history, first, 1).unwrap();
        assert_eq!(
            std::fs::read_to_string(rotated_history_path(&history)).unwrap(),
            old
        );
        assert_eq!(drain(&history, &cursor), [row(1), first.to_string()]);
        assert_eq!(
            std::fs::read_to_string(&cursor).unwrap(),
            (first.len() + 1).to_string()
        );
        assert!(cursor_head_path(&cursor).exists());
    }

    /// A line still being written is left for the next drain.
    #[test]
    fn a_partial_line_waits_for_its_newline() {
        let dir = tempfile::tempdir().unwrap();
        let history = dir.path().join("h.jsonl");
        let cursor = dir.path().join("h.cursor");
        std::fs::write(&history, format!("{}\n{{\"id\":", row(0))).unwrap();
        assert_eq!(drain(&history, &cursor), [row(0)]);
        let mut file = OpenOptions::new().append(true).open(&history).unwrap();
        file.write_all(b"\"r1\"}\n").unwrap();
        assert_eq!(drain(&history, &cursor), [r#"{"id":"r1"}"#.to_string()]);
    }

    /// A rewrite shrinks the rows it is given and keeps each tap where it
    /// was: one cursor in the rotated file, one in the current file, one
    /// written before cursors carried a fingerprint.
    #[test]
    fn a_rewrite_keeps_every_cursor_on_its_row() {
        let dir = tempfile::tempdir().unwrap();
        let history = dir.path().join("h.jsonl");
        let wide = |index: usize| format!(r#"{{"id":"r{index}","pad":"{}"}}"#, "x".repeat(400));
        let narrow = |index: usize| format!(r#"{{"id":"r{index}","pad":""}}"#);
        let cap = 2 * (wide(0).len() as u64 + 1);
        for index in 0..4 {
            append_history_line(&history, &wide(index), cap).unwrap();
        }
        // r0 r1 rotated; r2 r3 current.
        let in_rotated = dir.path().join("a.cursor");
        let in_current = dir.path().join("b.cursor");
        let legacy = dir.path().join("c.cursor");
        std::fs::copy(&history, dir.path().join("probe.jsonl")).unwrap();
        let read_one = |cursor: &Path| {
            // Position a cursor one row into a file through a real drain.
            let tail = read_history_tail(&history, cursor).unwrap();
            tail.commit().unwrap();
        };
        // a: drained r0 before the rotation, fingerprinted in the rotated file.
        std::fs::write(&in_rotated, (wide(0).len() + 1).to_string()).unwrap();
        std::fs::write(
            cursor_head_path(&in_rotated),
            format!("{:016x}", fingerprint(format!("{}\n", wide(0)).as_bytes())),
        )
        .unwrap();
        // b: drained everything, fingerprinted in the current file.
        read_one(&in_current);
        // c: a bare offset after r2 in the current file.
        std::fs::write(&legacy, (wide(2).len() + 1).to_string()).unwrap();
        let shrink = |row: &mut serde_json::Value| {
            row["pad"] = serde_json::Value::from("");
            true
        };
        let cursors = [in_rotated.clone(), in_current.clone(), legacy.clone()];
        let dry = rewrite_history(&history, &cursors, false, shrink).unwrap();
        assert_eq!(dry.len(), 2);
        assert!(
            dry.iter()
                .all(|stats| stats.rows == 2 && stats.rows_rewritten == 2)
        );
        assert_eq!(
            std::fs::read(&history).unwrap(),
            std::fs::read(dir.path().join("probe.jsonl")).unwrap(),
            "a dry run writes nothing"
        );
        let stats = rewrite_history(&history, &cursors, true, shrink).unwrap();
        assert!(
            stats
                .iter()
                .all(|stats| stats.bytes_after < stats.bytes_before / 5)
        );
        assert_eq!(
            std::fs::read_to_string(rotated_history_path(&history)).unwrap(),
            format!("{}\n{}\n", narrow(0), narrow(1))
        );
        assert_eq!(
            drain(&history, &in_rotated),
            [narrow(1), narrow(2), narrow(3)]
        );
        assert!(drain(&history, &in_current).is_empty());
        assert_eq!(drain(&history, &legacy), [narrow(3)]);
        append_history_line(&history, &wide(4), u64::MAX).unwrap();
        for cursor in &cursors {
            assert_eq!(drain(&history, cursor), [wide(4)]);
        }
    }

    /// A missing history reads as empty and leaves no cursor behind.
    #[test]
    fn a_missing_history_is_empty() {
        let dir = tempfile::tempdir().unwrap();
        let cursor = dir.path().join("h.cursor");
        assert!(drain(&dir.path().join("h.jsonl"), &cursor).is_empty());
        assert!(!cursor.exists());
    }
}
