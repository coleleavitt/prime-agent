//! Reading the database: status, full-text search, and the byte-exact export
//! the verify check compares against the source file.

use std::path::{Path, PathBuf};

use rusqlite::{OptionalExtension as _, params};

use crate::db::SessionDb;

/// Counts and sizes, for `session db status`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Status {
    pub files: u64,
    pub sessions: u64,
    pub entries: u64,
    pub searchable_entries: u64,
    /// Bytes of session files the database has read.
    pub source_bytes: u64,
    /// Bytes the database file itself takes (pages).
    pub db_bytes: u64,
}

/// One full-text match.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Hit {
    pub session_id: Option<String>,
    pub path: PathBuf,
    pub entry_id: Option<String>,
    pub ts: Option<String>,
    pub kind: String,
    pub role: Option<String>,
    /// The matching text with the hit in `[brackets]`.
    pub snippet: String,
}

/// What comparing the database's copy of a file with the file found.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Verdict {
    /// The export equals the file byte for byte.
    Identical,
    /// The database holds no copy of the file.
    NotIndexed,
    /// The copy differs: the first differing byte offset, or `None` when only the lengths differ.
    Differs {
        first_difference: Option<u64>,
        file_len: u64,
        export_len: u64,
    },
    /// The file has changed since the last sync (run a sync first).
    Stale,
}

impl SessionDb {
    /// Counts and sizes.
    ///
    /// # Errors
    ///
    /// Returns an error when the database cannot be read.
    pub fn status(&self) -> anyhow::Result<Status> {
        self.with_conn(|conn| {
            let count = |sql: &str| -> rusqlite::Result<u64> {
                conn.query_row(sql, [], |row| row.get::<_, i64>(0))
                    .map(|n| u64::try_from(n).unwrap_or(0))
            };
            Ok(Status {
                files: count("SELECT count(*) FROM files")?,
                sessions: count("SELECT count(*) FROM sessions WHERE session_id IS NOT NULL")?,
                entries: count("SELECT count(*) FROM entries")?,
                searchable_entries: count("SELECT count(*) FROM entries_fts")?,
                source_bytes: count("SELECT coalesce(sum(indexed_bytes), 0) FROM files")?,
                db_bytes: count(
                    "SELECT (SELECT page_count FROM pragma_page_count) * (SELECT page_size FROM pragma_page_size)",
                )?,
            })
        })
    }

    /// Full-text search over every session's searchable text, best match first.
    /// `query` is FTS5 syntax; a query that is not valid FTS5 is searched as a phrase.
    ///
    /// # Errors
    ///
    /// Returns an error when the database cannot be read.
    pub fn search(&self, query: &str, limit: usize) -> anyhow::Result<Vec<Hit>> {
        let limit = i64::try_from(limit).unwrap_or(i64::MAX);
        if let Ok(hits) = self.search_raw(query, limit) {
            return Ok(hits);
        }
        let phrase = format!("\"{}\"", query.replace('"', "\"\""));
        self.search_raw(&phrase, limit)
    }

    fn search_raw(&self, query: &str, limit: i64) -> anyhow::Result<Vec<Hit>> {
        self.with_conn(|conn| {
            let mut stmt = conn.prepare(
                "SELECT s.session_id, f.path, e.entry_id, e.ts, e.type, e.role,
                        snippet(entries_fts, 0, '[', ']', '...', 16)
                 FROM entries_fts
                 JOIN entries e ON e.id = entries_fts.rowid
                 JOIN files f ON f.id = e.file_id
                 LEFT JOIN sessions s ON s.file_id = f.id
                 WHERE entries_fts MATCH ?1
                 ORDER BY rank LIMIT ?2",
            )?;
            let rows = stmt.query_map(params![query, limit], |row| {
                Ok(Hit {
                    session_id: row.get(0)?,
                    path: PathBuf::from(row.get::<_, String>(1)?),
                    entry_id: row.get(2)?,
                    ts: row.get(3)?,
                    kind: row.get(4)?,
                    role: row.get(5)?,
                    snippet: row.get(6)?,
                })
            })?;
            Ok(rows.collect::<Result<Vec<_>, _>>()?)
        })
    }

    /// The indexed file of a session id (exact, else unique prefix).
    ///
    /// # Errors
    ///
    /// Returns an error when the database cannot be read.
    pub fn find_session_path(&self, selector: &str) -> anyhow::Result<Option<PathBuf>> {
        self.with_conn(|conn| {
            let exact: Option<String> = conn
                .query_row(
                    "SELECT f.path FROM sessions s JOIN files f ON f.id = s.file_id WHERE s.session_id = ?1",
                    [selector],
                    |row| row.get(0),
                )
                .optional()?;
            if let Some(path) = exact {
                return Ok(Some(PathBuf::from(path)));
            }
            let mut stmt = conn.prepare(
                "SELECT f.path FROM sessions s JOIN files f ON f.id = s.file_id
                 WHERE s.session_id LIKE ?1 || '%' ESCAPE '\\' LIMIT 2",
            )?;
            let escaped = selector.replace('\\', "\\\\").replace('%', "\\%").replace('_', "\\_");
            let paths: Vec<String> = stmt
                .query_map([escaped], |row| row.get(0))?
                .collect::<Result<_, _>>()?;
            Ok(match paths.as_slice() {
                [only] => Some(PathBuf::from(only)),
                _ => None,
            })
        })
    }

    /// Rebuilds a session file's bytes from the database; `None` when it is not indexed.
    /// Only the bytes the sync has read are rebuilt (a half-written last line is not).
    ///
    /// # Errors
    ///
    /// Returns an error when the database cannot be read.
    pub fn export(&self, path: &Path) -> anyhow::Result<Option<Vec<u8>>> {
        let key = path.to_string_lossy().into_owned();
        self.with_conn(|conn| {
            let file: Option<(i64, i64)> = conn
                .query_row(
                    "SELECT id, indexed_bytes FROM files WHERE path = ?1",
                    [&key],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )
                .optional()?;
            let Some((id, indexed)) = file else {
                return Ok(None);
            };
            let mut out = Vec::with_capacity(usize::try_from(indexed).unwrap_or(0));
            let mut stmt =
                conn.prepare("SELECT raw, nl FROM entries WHERE file_id = ?1 ORDER BY seq")?;
            let mut rows = stmt.query([id])?;
            while let Some(row) = rows.next()? {
                let raw: Vec<u8> = row.get(0)?;
                let nl: i64 = row.get(1)?;
                out.extend_from_slice(&raw);
                if nl != 0 {
                    out.push(b'\n');
                }
            }
            Ok(Some(out))
        })
    }

    /// Compares the database's copy of `path` with the file.
    ///
    /// # Errors
    ///
    /// Returns an error when the file or the database cannot be read.
    pub fn verify_file(&self, path: &Path) -> anyhow::Result<Verdict> {
        let Some(exported) = self.export(path)? else {
            return Ok(Verdict::NotIndexed);
        };
        let on_disk = std::fs::read(path)?;
        // Compare the indexed prefix: a file that grew since the sync is only stale.
        let compared = &on_disk[..on_disk.len().min(exported.len())];
        if compared == exported.as_slice() {
            return Ok(if on_disk.len() == exported.len() {
                Verdict::Identical
            } else {
                Verdict::Stale
            });
        }
        let first_difference = compared
            .iter()
            .zip(&exported)
            .position(|(a, b)| a != b)
            .map(|at| at as u64);
        Ok(Verdict::Differs {
            first_difference,
            file_len: on_disk.len() as u64,
            export_len: exported.len() as u64,
        })
    }
}
