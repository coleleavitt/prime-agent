//! Incremental sync of session files into the database, and the backfill
//! that runs it over a directory.
//!
//! A session file is append-only, so a file already indexed to byte N is
//! brought current by reading from N. The last indexed line's hash guards
//! that: a file rewritten in place (compaction, prune, repair) no longer
//! matches and is indexed again from the start.

use std::collections::HashSet;
use std::fs::File;
use std::io::{BufRead as _, BufReader, Read as _, Seek as _, SeekFrom};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use rusqlite::{Connection, OptionalExtension as _, params};

use crate::db::SessionDb;
use crate::extract::{Extracted, extract};

/// A transaction ends after this many lines or bytes, so another process's
/// write waits briefly even while a huge session is indexed.
const BATCH_LINES: u32 = 5000;
const BATCH_BYTES: u64 = 32 * 1024 * 1024;

/// What a sync of one file did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SyncKind {
    /// Size and mtime matched the recorded ones.
    Unchanged,
    /// New lines were read from where the last sync stopped.
    Appended,
    /// The file no longer matched what was indexed and was read from the start.
    Reindexed,
}

/// The result of syncing one file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SyncOutcome {
    pub kind: SyncKind,
    /// Lines added to the database.
    pub entries_added: u64,
}

/// The result of a [`SessionDb::backfill`].
#[derive(Debug, Default)]
pub struct BackfillReport {
    pub files: u64,
    pub unchanged: u64,
    pub appended: u64,
    pub reindexed: u64,
    /// Files the database held that are gone from the directory.
    pub removed: u64,
    pub entries_added: u64,
    pub errors: Vec<(PathBuf, String)>,
}

struct FileRow {
    id: i64,
    size: i64,
    mtime_ns: i64,
    indexed_bytes: i64,
    next_seq: i64,
    tail_off: i64,
    tail_hash: i64,
}

/// FNV-1a over a line's bytes (stable across Rust versions, unlike `DefaultHasher`).
fn fnv(bytes: &[u8]) -> i64 {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in bytes {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x0100_0000_01b3);
    }
    i64::from_ne_bytes(hash.to_ne_bytes())
}

fn mtime_ns(metadata: &std::fs::Metadata) -> i64 {
    metadata
        .modified()
        .ok()
        .and_then(|time| time.duration_since(UNIX_EPOCH).ok())
        .and_then(|since| i64::try_from(since.as_nanos()).ok())
        .unwrap_or(0)
}

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .ok()
        .and_then(|since| i64::try_from(since.as_millis()).ok())
        .unwrap_or(0)
}

fn to_i64(value: u64) -> i64 {
    i64::try_from(value).unwrap_or(i64::MAX)
}

fn to_u64(value: i64) -> u64 {
    u64::try_from(value).unwrap_or(0)
}

/// Whether the bytes the last sync ended on are still the file's bytes there.
fn tail_matches(file: &mut File, row: &FileRow) -> std::io::Result<bool> {
    let length = to_u64(row.indexed_bytes - row.tail_off);
    if length == 0 {
        return Ok(false);
    }
    file.seek(SeekFrom::Start(to_u64(row.tail_off)))?;
    let mut bytes = vec![0_u8; usize::try_from(length).unwrap_or(0)];
    file.read_exact(&mut bytes)?;
    Ok(fnv(&bytes) == row.tail_hash)
}

fn clear_file(conn: &Connection, file_id: i64) -> rusqlite::Result<()> {
    conn.execute(
        "DELETE FROM entries_fts WHERE rowid IN (SELECT id FROM entries WHERE file_id = ?1)",
        [file_id],
    )?;
    conn.execute("DELETE FROM entries WHERE file_id = ?1", [file_id])?;
    conn.execute(
        "UPDATE files SET indexed_bytes = 0, next_seq = 0, tail_off = 0, tail_hash = 0 WHERE id = ?1",
        [file_id],
    )?;
    Ok(())
}

impl SessionDb {
    /// Brings the database's copy of one session file current.
    ///
    /// # Errors
    ///
    /// Returns an error when the file cannot be read or the database cannot be written.
    pub fn sync_file(&self, path: &Path) -> anyhow::Result<SyncOutcome> {
        let metadata = std::fs::metadata(path)?;
        let size = to_i64(metadata.len());
        let mtime = mtime_ns(&metadata);
        let key = path.to_string_lossy().into_owned();
        self.with_conn(|conn| sync_locked(conn, path, &key, size, mtime))
    }

    /// Forgets a file (and its entries); `true` when it was indexed.
    ///
    /// # Errors
    ///
    /// Returns an error when the database cannot be written.
    pub fn remove_file(&self, path: &Path) -> anyhow::Result<bool> {
        let key = path.to_string_lossy().into_owned();
        self.with_conn(|conn| {
            let tx = conn.transaction()?;
            let id: Option<i64> = tx
                .query_row("SELECT id FROM files WHERE path = ?1", [&key], |row| {
                    row.get(0)
                })
                .optional()?;
            let Some(id) = id else {
                return Ok(false);
            };
            clear_file(&tx, id)?;
            tx.execute("DELETE FROM files WHERE id = ?1", [id])?;
            tx.commit()?;
            Ok(true)
        })
    }

    /// Syncs every `*.jsonl` file directly inside `dir` and forgets indexed
    /// files of `dir` that are gone. `progress` is called after each file.
    ///
    /// # Errors
    ///
    /// Returns an error when `dir` cannot be listed or the database cannot be read;
    /// a file that fails to sync is reported in [`BackfillReport::errors`].
    pub fn backfill(
        &self,
        dir: &Path,
        mut progress: impl FnMut(&Path, &SyncOutcome),
    ) -> anyhow::Result<BackfillReport> {
        let mut report = BackfillReport::default();
        let mut listed = HashSet::new();
        let mut files: Vec<PathBuf> = std::fs::read_dir(dir)?
            .filter_map(Result::ok)
            .map(|entry| entry.path())
            .filter(|path| path.extension().is_some_and(|ext| ext == "jsonl"))
            .collect();
        files.sort();
        for path in files {
            report.files += 1;
            match self.sync_file(&path) {
                Ok(outcome) => {
                    match outcome.kind {
                        SyncKind::Unchanged => report.unchanged += 1,
                        SyncKind::Appended => report.appended += 1,
                        SyncKind::Reindexed => report.reindexed += 1,
                    }
                    report.entries_added += outcome.entries_added;
                    progress(&path, &outcome);
                }
                Err(error) => report.errors.push((path.clone(), format!("{error:#}"))),
            }
            listed.insert(path);
        }
        let indexed: Vec<String> = self.with_conn(|conn| {
            let mut stmt = conn.prepare("SELECT path FROM files")?;
            let rows = stmt.query_map([], |row| row.get::<_, String>(0))?;
            Ok(rows.filter_map(Result::ok).collect())
        })?;
        for gone in indexed {
            let gone = PathBuf::from(gone);
            if gone.parent() == Some(dir) && !listed.contains(&gone) && self.remove_file(&gone)? {
                report.removed += 1;
            }
        }
        Ok(report)
    }
}

/// Where the next line is read from, and the guard over the lines before it.
struct Cursor {
    file_id: i64,
    offset: i64,
    seq: i64,
    tail_off: i64,
    tail_hash: i64,
}

fn sync_locked(
    conn: &mut Connection,
    path: &Path,
    key: &str,
    size: i64,
    mtime: i64,
) -> anyhow::Result<SyncOutcome> {
    let row: Option<FileRow> = conn
        .query_row(
            "SELECT id, size, mtime_ns, indexed_bytes, next_seq, tail_off, tail_hash FROM files WHERE path = ?1",
            [key],
            |row| {
                Ok(FileRow {
                    id: row.get(0)?,
                    size: row.get(1)?,
                    mtime_ns: row.get(2)?,
                    indexed_bytes: row.get(3)?,
                    next_seq: row.get(4)?,
                    tail_off: row.get(5)?,
                    tail_hash: row.get(6)?,
                })
            },
        )
        .optional()?;
    if row
        .as_ref()
        .is_some_and(|row| row.size == size && row.mtime_ns == mtime)
    {
        return Ok(SyncOutcome {
            kind: SyncKind::Unchanged,
            entries_added: 0,
        });
    }
    let mut file = File::open(path)?;
    let mut kind = SyncKind::Appended;
    let mut cursor = match row {
        Some(row)
            if row.indexed_bytes > 0
                && size >= row.indexed_bytes
                && tail_matches(&mut file, &row)? =>
        {
            Cursor {
                file_id: row.id,
                offset: row.indexed_bytes,
                seq: row.next_seq,
                tail_off: row.tail_off,
                tail_hash: row.tail_hash,
            }
        }
        Some(row) => {
            if row.indexed_bytes > 0 {
                kind = SyncKind::Reindexed;
            }
            let tx = conn.transaction()?;
            clear_file(&tx, row.id)?;
            tx.commit()?;
            Cursor::at_start(row.id)
        }
        None => {
            conn.execute(
                "INSERT INTO files (path, size, mtime_ns, synced_ms) VALUES (?1, ?2, ?3, ?4)",
                params![key, size, mtime, now_ms()],
            )?;
            Cursor::at_start(conn.last_insert_rowid())
        }
    };
    conn.execute(
        "INSERT OR IGNORE INTO sessions (file_id) VALUES (?1)",
        [cursor.file_id],
    )?;
    file.seek(SeekFrom::Start(to_u64(cursor.offset)))?;
    let mut reader = BufReader::with_capacity(1 << 20, file);
    let mut added = 0_u64;
    loop {
        let tx = conn.transaction()?;
        let (lines, done) = index_batch(&tx, &mut reader, &mut cursor)?;
        added += lines;
        tx.execute(
            "UPDATE files SET size = ?2, mtime_ns = ?3, indexed_bytes = ?4, next_seq = ?5,
             tail_off = ?6, tail_hash = ?7, synced_ms = ?8 WHERE id = ?1",
            params![
                cursor.file_id,
                size,
                mtime,
                cursor.offset,
                cursor.seq,
                cursor.tail_off,
                cursor.tail_hash,
                now_ms()
            ],
        )?;
        tx.commit()?;
        if done {
            break;
        }
    }
    if added > 0 || kind == SyncKind::Reindexed {
        refresh_session_row(conn, cursor.file_id)?;
    }
    Ok(SyncOutcome {
        kind,
        entries_added: added,
    })
}

impl Cursor {
    fn at_start(file_id: i64) -> Self {
        Self {
            file_id,
            offset: 0,
            seq: 0,
            tail_off: 0,
            tail_hash: 0,
        }
    }
}

/// Indexes up to one batch of lines inside `tx`; returns the lines added and
/// whether the file is exhausted (end of file, or a line still being written).
fn index_batch(
    tx: &rusqlite::Transaction<'_>,
    reader: &mut BufReader<File>,
    cursor: &mut Cursor,
) -> anyhow::Result<(u64, bool)> {
    let mut insert_entry = tx.prepare_cached(
        "INSERT INTO entries (file_id, seq, offset, len, nl, entry_id, parent_id, type, subtype, role, ts, raw)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)",
    )?;
    let mut insert_text =
        tx.prepare_cached("INSERT INTO entries_fts (rowid, text) VALUES (?1, ?2)")?;
    let mut buf = Vec::new();
    let mut lines = 0_u32;
    let mut bytes = 0_u64;
    let mut done = false;
    while lines < BATCH_LINES && bytes < BATCH_BYTES {
        buf.clear();
        let read = reader.read_until(b'\n', &mut buf)?;
        if read == 0 {
            done = true;
            break;
        }
        let terminated = buf.last() == Some(&b'\n');
        let content = if terminated {
            &buf[..read - 1]
        } else {
            &buf[..]
        };
        let extracted = extract(content);
        if !terminated && extracted.is_none() {
            // A line still being written: leave it for the next sync.
            done = true;
            break;
        }
        let extracted = extracted.unwrap_or_else(|| Extracted {
            kind: if content.is_empty() {
                "blank"
            } else {
                "invalid"
            }
            .to_owned(),
            ..Extracted::default()
        });
        insert_entry.execute(params![
            cursor.file_id,
            cursor.seq,
            cursor.offset,
            to_i64(read as u64),
            i64::from(terminated),
            extracted.entry_id,
            extracted.parent_id,
            extracted.kind,
            extracted.subtype,
            extracted.role,
            extracted.ts,
            content,
        ])?;
        if let Some(text) = &extracted.text {
            insert_text.execute(params![tx.last_insert_rowid(), text])?;
        }
        if let (Some(header), 0) = (&extracted.header, cursor.seq) {
            tx.execute(
                "UPDATE sessions SET session_id = ?2, cwd = ?3, created = ?4, git_branch = ?5,
                 rlm_depth = ?6, parent_session = ?7 WHERE file_id = ?1",
                params![
                    cursor.file_id,
                    header.session_id,
                    header.cwd,
                    header.created,
                    header.git_branch,
                    header.rlm_depth,
                    header.parent_session
                ],
            )?;
        }
        cursor.tail_off = cursor.offset;
        cursor.tail_hash = fnv(&buf);
        cursor.offset += to_i64(read as u64);
        cursor.seq += 1;
        lines += 1;
        bytes += read as u64;
    }
    Ok((u64::from(lines), done))
}

/// Recomputes the `sessions` row's derived columns from the file's entries.
fn refresh_session_row(conn: &Connection, file_id: i64) -> rusqlite::Result<()> {
    conn.execute(
        "UPDATE sessions SET
           message_count = (SELECT count(*) FROM entries
                            WHERE file_id = ?1 AND type = 'message' AND role IN ('user', 'assistant')),
           modified = coalesce((SELECT max(ts) FROM entries WHERE file_id = ?1), created),
           name = (SELECT json_extract(CAST(raw AS TEXT), '$.name') FROM entries
                   WHERE file_id = ?1 AND type = 'session_info' ORDER BY seq DESC LIMIT 1),
           first_message = (SELECT substr(text, 1, 200) FROM entries_fts WHERE rowid =
                   (SELECT id FROM entries WHERE file_id = ?1 AND type = 'message' AND role = 'user'
                    ORDER BY seq LIMIT 1))
         WHERE file_id = ?1",
        [file_id],
    )?;
    Ok(())
}
