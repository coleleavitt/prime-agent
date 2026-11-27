//! The personal memory tree (`rlm.memory.*`) as rows of `memories`.
//!
//! Each file of the tree is one row: `source = 'personal'`, `owner = 'db'`,
//! `origin = 'db'`, `key = personal:<path without a trailing .md>`, `path` the
//! relative memory path, `title` the file stem and `content` the whole text.
//! The behaviour is `pa_core::memory::LocalStore`'s, op for op: the same errors
//! and codes, the same content cap (also on an append's resulting size), a
//! `str_replace` that must match exactly once, and the same list and search
//! order. Two paths whose keys coincide (`a` and `a.md`) are refused rather
//! than sharing a row.

use std::path::Path;
use std::time::UNIX_EPOCH;

use pa_core::memory::{MAX_CONTENT_BYTES, MemoryError, MemoryPath};
use rusqlite::{Connection, OptionalExtension, params};

use crate::MemoryDb;

const SOURCE: &str = "personal";
/// The kv mark that records the one-time import of `memory/personal/`.
const IMPORTED_MARK: &str = "imported.personal";

/// One file of the tree, as `rlm.memory.list` reports it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TreeEntry {
    pub path: String,
    pub size: u64,
    /// Seconds since the Unix epoch, from the row's `updated_at`.
    pub modified_unix: Option<i64>,
}

/// One matching line, as `rlm.memory.search` reports it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TreeHit {
    pub path: String,
    pub line_number: usize,
    pub line: String,
}

/// A file read from `memory/personal/` on disk, waiting for the import.
struct ImportFile {
    path: MemoryPath,
    content: String,
    updated_at: String,
}

impl MemoryDb {
    /// Read the entry at `path`.
    ///
    /// # Errors
    /// [`MemoryError::NotFound`] when no such entry exists.
    pub fn tree_read(&self, path: &MemoryPath) -> Result<String, MemoryError> {
        self.tree_op(|conn| Ok(stored_content(conn, path)?.ok_or_else(|| not_found(path))?))
    }

    /// Write `content` to `path`, replacing any existing entry.
    ///
    /// # Errors
    /// [`MemoryError::ContentTooLarge`] past the content cap.
    pub fn tree_write(&self, path: &MemoryPath, content: &str) -> Result<(), MemoryError> {
        check_content_size(content)?;
        self.tree_op(|conn| {
            let tx = conn.transaction()?;
            stored_content(&tx, path)?;
            upsert(&tx, path, content)?;
            tx.commit()?;
            Ok(())
        })?;
        self.bump();
        Ok(())
    }

    /// Append `content` to `path`, creating the entry if needed.
    ///
    /// # Errors
    /// [`MemoryError::ContentTooLarge`] when the resulting entry would
    /// exceed the content cap.
    pub fn tree_append(&self, path: &MemoryPath, content: &str) -> Result<(), MemoryError> {
        self.tree_op(|conn| {
            let tx = conn.transaction()?;
            let existing = stored_content(&tx, path)?.unwrap_or_default();
            let total = existing.len() + content.len();
            if total > MAX_CONTENT_BYTES {
                return Err(MemoryError::ContentTooLarge { size: total }.into());
            }
            let joined = existing + content;
            upsert(&tx, path, &joined)?;
            tx.commit()?;
            Ok(())
        })?;
        self.bump();
        Ok(())
    }

    /// Replace the single occurrence of `old` with `new` in `path`.
    ///
    /// # Errors
    /// [`MemoryError::NotFound`] when no such entry exists,
    /// [`MemoryError::ReplaceNotUnique`] unless `old` matches exactly once,
    /// and [`MemoryError::ContentTooLarge`] when the result is past the cap.
    pub fn tree_str_replace(
        &self,
        path: &MemoryPath,
        old: &str,
        new: &str,
    ) -> Result<(), MemoryError> {
        self.tree_op(|conn| {
            let tx = conn.transaction()?;
            let current = stored_content(&tx, path)?.ok_or_else(|| not_found(path))?;
            let occurrences = count_substring(&current, old);
            if occurrences != 1 {
                return Err(MemoryError::ReplaceNotUnique {
                    path: path.to_string(),
                    occurrences,
                }
                .into());
            }
            let updated = current.replacen(old, new, 1);
            check_content_size(&updated)?;
            upsert(&tx, path, &updated)?;
            tx.commit()?;
            Ok(())
        })?;
        self.bump();
        Ok(())
    }

    /// Delete the entry at `path`.
    ///
    /// # Errors
    /// [`MemoryError::NotFound`] when no such entry exists.
    pub fn tree_delete(&self, path: &MemoryPath) -> Result<(), MemoryError> {
        self.tree_op(|conn| {
            let tx = conn.transaction()?;
            stored_content(&tx, path)?.ok_or_else(|| not_found(path))?;
            tx.execute(
                "DELETE FROM memories WHERE key = ?1",
                params![personal_key(path)],
            )?;
            tx.commit()?;
            Ok(())
        })?;
        self.bump();
        Ok(())
    }

    /// Every entry at or below `prefix` (the path itself or anything under
    /// `prefix/`), sorted by path. No prefix lists the whole tree.
    ///
    /// # Errors
    /// Returns [`MemoryError::Io`] when the database cannot be read.
    pub fn tree_list(&self, prefix: Option<&MemoryPath>) -> Result<Vec<TreeEntry>, MemoryError> {
        let rows = self.tree_op(|conn| personal_rows(conn))?;
        let prefix = prefix.map(MemoryPath::as_str);
        Ok(rows
            .into_iter()
            .filter(|(path, _, _)| under_prefix(path, prefix))
            .map(|(path, content, updated_at)| TreeEntry {
                size: u64::try_from(content.len()).unwrap_or(u64::MAX),
                modified_unix: unix_seconds(&updated_at),
                path,
            })
            .collect())
    }

    /// Lines containing `query` across every entry, sorted by path then line
    /// number. Case-sensitive, literal, capped at `limit` hits.
    ///
    /// # Errors
    /// Returns [`MemoryError::Io`] when the database cannot be read.
    pub fn tree_search(&self, query: &str, limit: usize) -> Result<Vec<TreeHit>, MemoryError> {
        if query.is_empty() {
            return Ok(Vec::new());
        }
        let rows = self.tree_op(|conn| personal_rows(conn))?;
        let mut hits = Vec::new();
        'files: for (path, content, _) in rows {
            for (index, line) in content.lines().enumerate() {
                if hits.len() >= limit {
                    break 'files;
                }
                if line.contains(query) {
                    hits.push(TreeHit {
                        path: path.clone(),
                        line_number: index + 1,
                        line: line.to_string(),
                    });
                }
            }
        }
        Ok(hits)
    }

    /// Import every file under `personal_dir` as a row, once per database
    /// (the kv mark `imported.personal`). A file whose key already has a row
    /// is skipped; no file is read for writing or deleted.
    ///
    /// # Errors
    /// Returns an error when the directory cannot be walked or the database
    /// cannot be written.
    pub fn import_personal_files(&self, personal_dir: &Path) -> anyhow::Result<usize> {
        if self.kv_get(IMPORTED_MARK)?.is_some() {
            return Ok(0);
        }
        let mut found = Vec::new();
        if personal_dir.is_dir() {
            collect_files(personal_dir, personal_dir, &mut found)?;
        }
        let imported = self.with_conn(|conn| {
            let tx = conn.transaction()?;
            let marked = tx
                .query_row(
                    "SELECT 1 FROM kv WHERE name = ?1",
                    params![IMPORTED_MARK],
                    |_| Ok(()),
                )
                .optional()?
                .is_some();
            if marked {
                return Ok(0);
            }
            let mut inserted = 0usize;
            for file in &found {
                inserted += tx.execute(
                    "INSERT OR IGNORE INTO memories \
                     (key, source, owner, origin, title, content, path, updated_at) \
                     VALUES (?1, ?2, 'db', 'db', ?3, ?4, ?5, ?6)",
                    params![
                        personal_key(&file.path),
                        SOURCE,
                        title_of(&file.path),
                        file.content,
                        file.path.as_str(),
                        file.updated_at,
                    ],
                )?;
            }
            tx.execute(
                "INSERT OR REPLACE INTO kv (name, value) VALUES (?1, '1')",
                params![IMPORTED_MARK],
            )?;
            tx.commit()?;
            Ok(inserted)
        })?;
        if imported > 0 {
            self.bump();
        }
        Ok(imported)
    }

    /// Run one tree operation on the connection, handing a `MemoryError`
    /// back as itself and any database failure as an I/O error.
    fn tree_op<R>(
        &self,
        f: impl FnOnce(&mut Connection) -> anyhow::Result<R>,
    ) -> Result<R, MemoryError> {
        self.with_conn(f)
            .map_err(|error| match error.downcast::<MemoryError>() {
                Ok(memory) => memory,
                Err(other) => MemoryError::Io(std::io::Error::other(format!("{other:#}"))),
            })
    }
}

/// The row key of a personal entry: `personal:` plus the path without a
/// trailing `.md`.
fn personal_key(path: &MemoryPath) -> String {
    let text = path.as_str();
    format!("personal:{}", text.strip_suffix(".md").unwrap_or(text))
}

/// The file stem of the path's last segment.
fn title_of(path: &MemoryPath) -> String {
    let text = path.as_str();
    let name = text.rsplit('/').next().unwrap_or(text);
    Path::new(name)
        .file_stem()
        .and_then(|stem| stem.to_str())
        .unwrap_or(name)
        .to_string()
}

fn not_found(path: &MemoryPath) -> MemoryError {
    MemoryError::NotFound {
        path: path.to_string(),
    }
}

fn check_content_size(content: &str) -> Result<(), MemoryError> {
    if content.len() > MAX_CONTENT_BYTES {
        return Err(MemoryError::ContentTooLarge {
            size: content.len(),
        });
    }
    Ok(())
}

/// The content stored under `path`'s key. A key held by a different path
/// (`a` and `a.md` share one) is refused, not shared.
fn stored_content(conn: &Connection, path: &MemoryPath) -> anyhow::Result<Option<String>> {
    let row: Option<(String, String)> = conn
        .query_row(
            "SELECT path, content FROM memories WHERE key = ?1",
            params![personal_key(path)],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()?;
    match row {
        None => Ok(None),
        Some((stored, content)) if stored == path.as_str() => Ok(Some(content)),
        Some((stored, _)) => Err(MemoryError::Io(std::io::Error::other(format!(
            "memory path {path} shares its row with {stored}; rename one of the two"
        )))
        .into()),
    }
}

/// Insert or update the personal row for `path` (owner `db`).
fn upsert(conn: &Connection, path: &MemoryPath, content: &str) -> anyhow::Result<()> {
    conn.execute(
        "INSERT INTO memories (key, source, owner, origin, title, content, path, updated_at) \
         VALUES (?1, ?2, 'db', 'db', ?3, ?4, ?5, ?6) \
         ON CONFLICT(key) DO UPDATE SET title = excluded.title, content = excluded.content, \
         path = excluded.path, updated_at = excluded.updated_at",
        params![
            personal_key(path),
            SOURCE,
            title_of(path),
            content,
            path.as_str(),
            pa_ledger::iso_from_millis(pa_ledger::now_millis()),
        ],
    )?;
    Ok(())
}

/// Every personal row as (path, content, updated_at), sorted by path.
fn personal_rows(conn: &Connection) -> anyhow::Result<Vec<(String, String, String)>> {
    let mut statement = conn.prepare(
        "SELECT path, content, updated_at FROM memories WHERE source = ?1 ORDER BY path",
    )?;
    let rows = statement
        .query_map(params![SOURCE], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
            ))
        })?
        .collect::<Result<Vec<_>, _>>()?;
    Ok(rows)
}

/// Whether `path` is `prefix` itself or sits under `prefix/`.
fn under_prefix(path: &str, prefix: Option<&str>) -> bool {
    match prefix {
        None => true,
        Some(prefix) => path
            .strip_prefix(prefix)
            .is_some_and(|rest| rest.is_empty() || rest.starts_with('/')),
    }
}

fn count_substring(haystack: &str, needle: &str) -> usize {
    if needle.is_empty() {
        return 0;
    }
    let mut count = 0;
    let mut cursor = 0;
    while let Some(offset) = haystack[cursor..].find(needle) {
        count += 1;
        cursor += offset + needle.len();
    }
    count
}

/// Parse the fixed-shape stamp `iso_from_millis` writes into Unix seconds.
fn unix_seconds(stamp: &str) -> Option<i64> {
    // YYYY-MM-DDTHH:MM:SS.mmmZ
    let field = |range: std::ops::Range<usize>| stamp.get(range)?.parse::<i64>().ok();
    let (year, month, day) = (field(0..4)?, field(5..7)?, field(8..10)?);
    let (hour, minute, second) = (field(11..13)?, field(14..16)?, field(17..19)?);
    // Howard Hinnant's days-from-civil, the inverse of the ledger's civil-from-days.
    let year = if month <= 2 { year - 1 } else { year };
    let era = year.div_euclid(400);
    let year_of_era = year - era * 400;
    let shifted_month = if month > 2 { month - 3 } else { month + 9 };
    let day_of_year = (153 * shifted_month + 2) / 5 + day - 1;
    let day_of_era = year_of_era * 365 + year_of_era / 4 - year_of_era / 100 + day_of_year;
    let days = era * 146_097 + day_of_era - 719_468;
    Some(days * 86_400 + hour * 3_600 + minute * 60 + second)
}

fn collect_files(dir: &Path, root: &Path, out: &mut Vec<ImportFile>) -> anyhow::Result<()> {
    for entry in std::fs::read_dir(dir)? {
        let entry = entry?;
        let file = entry.path();
        let file_type = entry.file_type()?;
        if file_type.is_dir() {
            collect_files(&file, root, out)?;
            continue;
        }
        if !file_type.is_file() {
            continue;
        }
        let Some(relative) = relative_posix(root, &file) else {
            tracing::warn!(target: "pa_memory", file = %file.display(), "personal memory file skipped: not a relative path");
            continue;
        };
        let path = match MemoryPath::parse(&relative) {
            Ok(path) => path,
            Err(error) => {
                tracing::warn!(target: "pa_memory", %relative, %error, "personal memory file skipped: not a memory path");
                continue;
            }
        };
        let content = match std::fs::read_to_string(&file) {
            Ok(content) => content,
            Err(error) => {
                tracing::warn!(target: "pa_memory", %relative, %error, "personal memory file skipped: not readable UTF-8");
                continue;
            }
        };
        let modified_ms = entry
            .metadata()?
            .modified()
            .ok()
            .and_then(|time| time.duration_since(UNIX_EPOCH).ok())
            .map_or_else(pa_ledger::now_millis, |elapsed| {
                u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX)
            });
        out.push(ImportFile {
            path,
            content,
            updated_at: pa_ledger::iso_from_millis(modified_ms),
        });
    }
    Ok(())
}

fn relative_posix(root: &Path, file: &Path) -> Option<String> {
    let mut out = String::new();
    for component in file.strip_prefix(root).ok()?.components() {
        match component {
            std::path::Component::Normal(name) => {
                if !out.is_empty() {
                    out.push('/');
                }
                out.push_str(name.to_str()?);
            }
            _ => return None,
        }
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn path(raw: &str) -> MemoryPath {
        MemoryPath::parse(raw).unwrap()
    }

    fn db() -> (tempfile::TempDir, MemoryDb) {
        let dir = tempfile::tempdir().expect("tempdir");
        let db = MemoryDb::open_at(&dir.path().join("memory.db")).expect("open");
        (dir, db)
    }

    #[test]
    fn write_then_read_round_trips() {
        let (_dir, db) = db();
        db.tree_write(&path("notes/hello.md"), "hi\n").unwrap();
        assert_eq!(db.tree_read(&path("notes/hello.md")).unwrap(), "hi\n");
    }

    #[test]
    fn append_concatenates_and_creates() {
        let (_dir, db) = db();
        db.tree_append(&path("log.txt"), "one\n").unwrap();
        db.tree_append(&path("log.txt"), "two\n").unwrap();
        assert_eq!(db.tree_read(&path("log.txt")).unwrap(), "one\ntwo\n");
    }

    #[test]
    fn str_replace_requires_unique_match() {
        let (_dir, db) = db();
        let file = path("n.md");
        db.tree_write(&file, "cat dog cat").unwrap();
        assert!(matches!(
            db.tree_str_replace(&file, "cat", "fox"),
            Err(MemoryError::ReplaceNotUnique { occurrences: 2, .. })
        ));
        db.tree_write(&file, "cat dog").unwrap();
        db.tree_str_replace(&file, "cat", "fox").unwrap();
        assert_eq!(db.tree_read(&file).unwrap(), "fox dog");
    }

    #[test]
    fn read_and_delete_of_missing_entry_are_not_found() {
        let (_dir, db) = db();
        let file = path("absent.md");
        assert_eq!(db.tree_read(&file).unwrap_err().code(), "not_found");
        assert_eq!(db.tree_delete(&file).unwrap_err().code(), "not_found");
        assert_eq!(
            db.tree_str_replace(&file, "a", "b").unwrap_err().code(),
            "not_found"
        );
    }

    #[test]
    fn delete_removes_the_entry() {
        let (_dir, db) = db();
        let file = path("deep/nested/file.md");
        db.tree_write(&file, "hi").unwrap();
        db.tree_delete(&file).unwrap();
        assert_eq!(db.tree_read(&file).unwrap_err().code(), "not_found");
        assert!(db.tree_list(None).unwrap().is_empty());
    }

    #[test]
    fn content_cap_refuses_write_and_append() {
        let (_dir, db) = db();
        let file = path("big.md");
        let huge = "x".repeat(MAX_CONTENT_BYTES + 1);
        assert_eq!(
            db.tree_write(&file, &huge).unwrap_err().code(),
            "content_too_large"
        );
        db.tree_write(&file, &"x".repeat(MAX_CONTENT_BYTES - 1))
            .unwrap();
        assert_eq!(
            db.tree_append(&file, "xx").unwrap_err().code(),
            "content_too_large"
        );
    }

    #[test]
    fn list_returns_sorted_entries_under_prefix() {
        let (_dir, db) = db();
        db.tree_write(&path("a/x.md"), "x").unwrap();
        db.tree_write(&path("a/y.md"), "y").unwrap();
        db.tree_write(&path("ab.md"), "ab").unwrap();
        db.tree_write(&path("b/z.md"), "z").unwrap();
        let all: Vec<String> = db
            .tree_list(None)
            .unwrap()
            .into_iter()
            .map(|entry| entry.path)
            .collect();
        assert_eq!(all, vec!["a/x.md", "a/y.md", "ab.md", "b/z.md"]);
        let under_a: Vec<String> = db
            .tree_list(Some(&path("a")))
            .unwrap()
            .into_iter()
            .map(|entry| entry.path)
            .collect();
        assert_eq!(under_a, vec!["a/x.md", "a/y.md"]);
    }

    #[test]
    fn list_reports_size_and_modified_seconds() {
        let (_dir, db) = db();
        db.tree_write(&path("one.md"), "hello").unwrap();
        let entries = db.tree_list(None).unwrap();
        assert_eq!(entries[0].size, 5);
        let now = i64::try_from(pa_ledger::now_millis() / 1000).unwrap();
        let modified = entries[0].modified_unix.expect("modified");
        assert!((now - modified).abs() < 60);
    }

    #[test]
    fn search_finds_lines_across_entries() {
        let (_dir, db) = db();
        db.tree_write(&path("one.md"), "line one\nmatch here\n")
            .unwrap();
        db.tree_write(&path("two.md"), "no hit\nalso a match\n")
            .unwrap();
        let hits = db.tree_search("match", 10).unwrap();
        assert_eq!(hits.len(), 2);
        assert_eq!(hits[0].path, "one.md");
        assert_eq!(hits[0].line_number, 2);
        assert_eq!(db.tree_search("match", 1).unwrap().len(), 1);
        assert!(db.tree_search("", 10).unwrap().is_empty());
    }

    #[test]
    fn row_key_title_and_owner_follow_the_contract() {
        let (_dir, db) = db();
        db.tree_write(&path("notes/python/pandas.md"), "x").unwrap();
        let record = db
            .records()
            .unwrap()
            .into_iter()
            .find(|record| record.key == "personal:notes/python/pandas")
            .expect("row");
        assert_eq!(record.title, "pandas");
        assert_eq!(record.path, "notes/python/pandas.md");
        assert_eq!(record.content, "x");
        assert_eq!(record.origin, "db");
    }

    #[test]
    fn a_path_and_its_md_twin_are_refused_not_shared() {
        let (_dir, db) = db();
        db.tree_write(&path("a.md"), "first").unwrap();
        assert_eq!(
            db.tree_write(&path("a"), "second").unwrap_err().code(),
            "io_error"
        );
        assert_eq!(db.tree_read(&path("a.md")).unwrap(), "first");
    }

    #[test]
    fn import_runs_once_and_never_touches_the_files() {
        let (dir, db) = db();
        let personal = dir.path().join("personal");
        std::fs::create_dir_all(personal.join("a")).unwrap();
        std::fs::write(personal.join("a").join("x.md"), "from file").unwrap();
        std::fs::write(personal.join("y.txt"), "plain").unwrap();
        assert_eq!(db.import_personal_files(&personal).unwrap(), 2);
        assert_eq!(db.tree_read(&path("a/x.md")).unwrap(), "from file");
        assert_eq!(db.tree_read(&path("y.txt")).unwrap(), "plain");
        assert_eq!(
            std::fs::read_to_string(personal.join("a").join("x.md")).unwrap(),
            "from file"
        );
        std::fs::write(personal.join("late.md"), "late").unwrap();
        assert_eq!(db.import_personal_files(&personal).unwrap(), 0);
        assert_eq!(
            db.tree_read(&path("late.md")).unwrap_err().code(),
            "not_found"
        );
    }

    #[test]
    fn import_keeps_rows_already_in_the_database() {
        let (dir, db) = db();
        let personal = dir.path().join("personal");
        std::fs::create_dir_all(&personal).unwrap();
        std::fs::write(personal.join("x.md"), "from file").unwrap();
        db.tree_write(&path("x.md"), "from db").unwrap();
        assert_eq!(db.import_personal_files(&personal).unwrap(), 0);
        assert_eq!(db.tree_read(&path("x.md")).unwrap(), "from db");
    }

    #[test]
    fn unix_seconds_parses_the_ledger_stamp() {
        let stamp = pa_ledger::iso_from_millis(1_700_000_000_123);
        assert_eq!(unix_seconds(&stamp), Some(1_700_000_000));
        assert_eq!(unix_seconds(&pa_ledger::iso_from_millis(0)), Some(0));
        assert_eq!(unix_seconds("not a stamp"), None);
    }
}
