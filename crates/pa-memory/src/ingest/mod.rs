//! The mirror sources (`docs/memory-db-design.md` section 2): what another
//! program or an on-disk contract writes, copied into the database when its
//! origin's stamp (mtime in milliseconds, length) changes. Nothing here
//! writes a source, and [`MemoryDb::sync`] never touches a row whose owner is
//! `db`.
//!
//! Personal memory files (`memory/personal/*.md`) are not mirrored: the
//! tree track imports them once as database rows.

mod compartments;
mod files;
mod harness;
mod magic_context;

use std::collections::{BTreeMap, HashSet};
use std::path::{Path, PathBuf};
use std::time::UNIX_EPOCH;

use pa_core::settings::claude_code::ClaudePaths;
use rusqlite::{Connection, params};

use crate::DocStamp;
use crate::db::MemoryDb;
use crate::harness_doc::{CONTEXT_DOCUMENT_PREFIX, HARNESS_DOCUMENT_PREFIX, document_name};
use crate::record::{self, MemoryRecord, Owner, Source};

/// The harness state file's name.
const HARNESS_STATE_FILE: &str = "harness_state.json";

/// The locations one sync reads.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SourcePaths {
    /// The agent directory (harness state, sessions, auto-memory, agent memory).
    pub agent_dir: PathBuf,
    /// magic-context's database; `None` skips the source.
    pub magic_context_db: Option<PathBuf>,
    /// Claude Code's `projects` root (`<root>/<slug>/memory/*.md`); `None`
    /// skips Claude Code memory.
    pub claude_memory_root: Option<PathBuf>,
}

impl SourcePaths {
    /// The production locations of `agent_dir`: magic-context's database
    /// (see [`MAGIC_CONTEXT_DB_ENV`](magic_context)), and Claude Code's memory
    /// tree (`CLAUDE_CODE_REMOTE_MEMORY_DIR`, else the Claude config dir)
    /// with its `projects` directory. Without a home directory, Claude Code
    /// memory is skipped.
    #[must_use]
    pub fn for_agent_dir(agent_dir: &Path) -> Self {
        Self {
            agent_dir: agent_dir.to_path_buf(),
            magic_context_db: magic_context::default_db(),
            // Only the memory root is read; the cwd argument is unused here.
            claude_memory_root: ClaudePaths::resolve(agent_dir)
                .memory_root
                .map(|root| root.join("projects")),
        }
    }
}

/// What one mirror origin is: its kind and, for per-session or per-project
/// origins, the name the records take.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Kind {
    GlobalHarness,
    SessionHarness(String),
    ProjectFile(String),
    Compartments(String),
    MagicContext,
    ClaudeCode(String),
    Agent(String),
}

impl Kind {
    /// The name stored in the `origins.kind` column.
    fn name(&self) -> &'static str {
        match self {
            Self::GlobalHarness => "global-harness",
            Self::SessionHarness(_) => "session-harness",
            Self::ProjectFile(_) => "project-file",
            Self::Compartments(_) => "compartments",
            Self::MagicContext => "magic-context",
            Self::ClaudeCode(_) => "claude-code",
            Self::Agent(_) => "agent",
        }
    }
}

/// A source's stamp: a changed stamp re-reads the origin.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Stamp {
    modified_ms: i64,
    len: i64,
}

fn stamp(path: &Path) -> Option<Stamp> {
    let metadata = std::fs::metadata(path).ok()?;
    let modified_ms = metadata
        .modified()
        .ok()
        .and_then(|time| time.duration_since(UNIX_EPOCH).ok())
        .map_or(0, |since| {
            i64::try_from(since.as_millis()).unwrap_or(i64::MAX)
        });
    Some(Stamp {
        modified_ms,
        len: i64::try_from(metadata.len()).unwrap_or(i64::MAX),
    })
}

/// A magic-context database changes in its `-wal` file first.
fn mc_stamp(db: &Path) -> Option<Stamp> {
    let main = stamp(db)?;
    let wal = stamp(&PathBuf::from(format!("{}-wal", db.display())));
    Some(Stamp {
        modified_ms: main.modified_ms.max(wal.map_or(0, |wal| wal.modified_ms)),
        len: main.len ^ wal.map_or(0, |wal| wal.len),
    })
}

fn stamp_of(path: &Path, kind: &Kind) -> Option<Stamp> {
    match kind {
        Kind::MagicContext => mc_stamp(path),
        _ => stamp(path),
    }
}

/// One origin this sync reads: the path it names (a file, or the path a
/// document stands for), what it is, its stamp when the database holds the
/// document (the file's stamp otherwise), and whether its text is a document.
struct Wanted {
    path: PathBuf,
    kind: Kind,
    stamp: Option<Stamp>,
    document: bool,
}

/// The session id of the session harness state at `path`
/// (`<agent dir>/session-artifacts/<id>/harness/harness_state.json`).
fn session_harness_of(agent_dir: &Path, path: &Path) -> Option<String> {
    let rest = path
        .strip_prefix(agent_dir.join("session-artifacts"))
        .ok()?;
    let parts: Vec<&str> = rest
        .iter()
        .map(|part| part.to_str())
        .collect::<Option<Vec<_>>>()?;
    match parts.as_slice() {
        [id, harness, file] if *harness == "harness" && *file == HARNESS_STATE_FILE => {
            Some((*id).to_string())
        }
        _ => None,
    }
}

/// Every origin that exists now, keyed by its origin string. Harness state
/// and context state come from the documents the database holds (named
/// `harness:<path>` and `context:<session id>`); a file is an origin only
/// while the document it stands for does not exist yet.
/// Records the database document `doc` as the origin of `kind`, standing in
/// for the file at `path`.
fn hold_document(
    out: &mut BTreeMap<String, Wanted>,
    held: &mut HashSet<String>,
    doc: DocStamp,
    path: PathBuf,
    kind: Kind,
) {
    let stamp = Some(Stamp {
        modified_ms: doc.updated_ms,
        len: doc.len,
    });
    held.insert(doc.name.clone());
    out.insert(
        doc.name,
        Wanted {
            path,
            kind,
            stamp,
            document: true,
        },
    );
}

fn enumerate(db: &MemoryDb, sources: &SourcePaths) -> anyhow::Result<BTreeMap<String, Wanted>> {
    let agent_dir = &sources.agent_dir;
    let global = agent_dir.join("harness").join(HARNESS_STATE_FILE);
    let mut out = BTreeMap::new();
    let mut held: HashSet<String> = HashSet::new();
    for doc in db.doc_names(HARNESS_DOCUMENT_PREFIX)? {
        let Some(path_text) = doc.name.strip_prefix(HARNESS_DOCUMENT_PREFIX) else {
            continue;
        };
        let path = PathBuf::from(path_text);
        let kind = if path == global {
            Kind::GlobalHarness
        } else if let Some(session) = session_harness_of(agent_dir, &path) {
            Kind::SessionHarness(session)
        } else {
            continue;
        };
        hold_document(&mut out, &mut held, doc, path, kind);
    }
    for doc in db.doc_names(CONTEXT_DOCUMENT_PREFIX)? {
        let Some(session) = doc.name.strip_prefix(CONTEXT_DOCUMENT_PREFIX) else {
            continue;
        };
        let path = agent_dir
            .join("session-artifacts")
            .join(session)
            .join("context")
            .join("state.json");
        let kind = Kind::Compartments(session.to_string());
        hold_document(&mut out, &mut held, doc, path, kind);
    }
    let mut add = |path: PathBuf, kind: Kind| {
        out.insert(
            path.display().to_string(),
            Wanted {
                path,
                kind,
                stamp: None,
                document: false,
            },
        );
    };
    if global.is_file() && !held.contains(&document_name(&global)) {
        add(global, Kind::GlobalHarness);
    }
    for (session_id, dir) in files::subdirs(&agent_dir.join("session-artifacts")) {
        let file = dir.join("harness").join(HARNESS_STATE_FILE);
        if file.is_file() && !held.contains(&document_name(&file)) {
            add(file, Kind::SessionHarness(session_id.clone()));
        }
        let context = dir.join("context").join("state.json");
        if context.is_file() && !held.contains(&format!("{CONTEXT_DOCUMENT_PREFIX}{session_id}")) {
            add(context, Kind::Compartments(session_id));
        }
    }
    for (slug, dir) in files::subdirs(&agent_dir.join("projects")) {
        for file in files::markdown_files(&dir.join("memory")) {
            add(file, Kind::ProjectFile(slug.clone()));
        }
    }
    if let Some(root) = &sources.claude_memory_root {
        for (slug, dir) in files::subdirs(root) {
            for file in files::markdown_files(&dir.join("memory")) {
                add(file, Kind::ClaudeCode(slug.clone()));
            }
        }
    }
    for (agent, dir) in files::subdirs(&agent_dir.join("agent-memory")) {
        for file in files::markdown_files(&dir) {
            add(file, Kind::Agent(agent.clone()));
        }
    }
    if let Some(db) = sources.magic_context_db.as_ref().filter(|db| db.is_file()) {
        add(db.clone(), Kind::MagicContext);
    }
    Ok(out)
}

/// The text of a harness or context origin: its document's, or its file's.
/// `None` when the document is gone or the file cannot be read.
fn origin_text(db: &MemoryDb, wanted: &Wanted, origin: &str) -> anyhow::Result<Option<String>> {
    if wanted.document {
        db.doc_get(origin)
    } else {
        Ok(std::fs::read_to_string(&wanted.path).ok())
    }
}

/// The records of one origin, as the database will store them.
fn load(
    db: &MemoryDb,
    sources: &SourcePaths,
    wanted: &Wanted,
    origin: &str,
) -> anyhow::Result<Vec<MemoryRecord>> {
    let path = wanted.path.as_path();
    let records = match &wanted.kind {
        Kind::GlobalHarness => {
            let text = origin_text(db, wanted, origin)?.unwrap_or_default();
            harness::global_records(&text, origin)
        }
        Kind::SessionHarness(session_id) => {
            let text = origin_text(db, wanted, origin)?.unwrap_or_default();
            harness::session_records(&sources.agent_dir, &text, session_id, origin)
        }
        Kind::Compartments(session_id) => {
            let text = origin_text(db, wanted, origin)?.unwrap_or_default();
            compartments::records(&sources.agent_dir, path, session_id, origin, &text)
        }
        Kind::ProjectFile(slug) => files::file_record(
            path,
            origin,
            Source::ProjectFile,
            format!("file:{slug}/{}", files::stem_of(path)),
            Some(slug.clone()),
        )
        .into_iter()
        .collect(),
        Kind::ClaudeCode(slug) => files::file_record(
            path,
            origin,
            Source::ClaudeCode,
            format!("cc:{slug}/{}", files::stem_of(path)),
            Some(slug.clone()),
        )
        .into_iter()
        .collect(),
        Kind::Agent(agent) => files::file_record(
            path,
            origin,
            Source::Agent,
            format!("agent:{agent}/{}", files::stem_of(path)),
            None,
        )
        .into_iter()
        .collect(),
        Kind::MagicContext => magic_context::records(path, origin).unwrap_or_else(|error| {
            tracing::debug!(
                target: "pa_memory::ingest",
                %error,
                "magic-context source unreadable; skipped"
            );
            Vec::new()
        }),
    };
    Ok(records)
}

impl MemoryDb {
    /// Copies every mirror origin whose stamp changed into the database,
    /// and removes the origins that vanished with their rows. Each origin is
    /// one transaction. Returns whether any row changed; the generation moves
    /// only then.
    ///
    /// # Errors
    ///
    /// Returns an error when the database cannot be written.
    pub fn sync(&self, sources: &SourcePaths) -> anyhow::Result<bool> {
        let wanted = enumerate(self, sources)?;
        let known = self.with_conn(|conn| origins(conn))?;
        let mut changed = false;
        let vanished: Vec<String> = known
            .keys()
            .filter(|origin| !wanted.contains_key(origin.as_str()))
            .cloned()
            .collect();
        for origin in vanished {
            changed |= self.with_conn(|conn| remove_origin(conn, &origin))?;
        }
        for (origin, entry) in &wanted {
            let Some(current) = entry.stamp.or_else(|| stamp_of(&entry.path, &entry.kind)) else {
                continue;
            };
            if known.get(origin) == Some(&current) {
                continue;
            }
            let records = load(self, sources, entry, origin)?;
            changed |=
                self.with_conn(|conn| replace_origin(conn, origin, &entry.kind, current, records))?;
        }
        if changed {
            self.bump();
        }
        Ok(changed)
    }
}

fn origins(conn: &Connection) -> anyhow::Result<BTreeMap<String, Stamp>> {
    let mut statement = conn.prepare("SELECT path, modified_ms, len FROM origins")?;
    let rows = statement.query_map([], |row| {
        Ok((
            row.get::<_, String>("path")?,
            Stamp {
                modified_ms: row.get("modified_ms")?,
                len: row.get("len")?,
            },
        ))
    })?;
    let found = rows.collect::<rusqlite::Result<BTreeMap<_, _>>>()?;
    Ok(found)
}

/// Drops an origin's rows and stamp. Returns whether rows were removed.
fn remove_origin(conn: &mut Connection, origin: &str) -> anyhow::Result<bool> {
    let tx = conn.transaction()?;
    let removed = tx.execute(
        "DELETE FROM memories WHERE origin = ?1 AND owner = ?2",
        params![origin, Owner::Mirror.as_str()],
    )?;
    tx.execute("DELETE FROM origins WHERE path = ?1", params![origin])?;
    tx.commit()?;
    Ok(removed > 0)
}

/// Replaces an origin's rows with `records` and stores its stamp. Keys held
/// by database rows or by another origin are skipped, never overwritten.
/// The rows are rewritten only when they differ, so an origin that was
/// re-read to the same memories changes nothing. Returns whether rows changed.
fn replace_origin(
    conn: &mut Connection,
    origin: &str,
    kind: &Kind,
    stamp: Stamp,
    records: Vec<MemoryRecord>,
) -> anyhow::Result<bool> {
    let tx = conn.transaction()?;
    let current = {
        let mut statement = tx.prepare(&format!(
            "SELECT {} FROM memories WHERE origin = ?1 AND owner = ?2 ORDER BY key",
            record::COLUMNS
        ))?;
        let rows =
            statement.query_map(params![origin, Owner::Mirror.as_str()], record::from_row)?;
        rows.collect::<rusqlite::Result<Vec<_>>>()?
    };
    let mut next: Vec<MemoryRecord> = Vec::new();
    {
        let mut taken = tx.prepare(
            "SELECT 1 FROM memories WHERE key = ?1 AND NOT (origin = ?2 AND owner = ?3)",
        )?;
        let mut seen = HashSet::new();
        for record in records {
            if !seen.insert(record.key.clone()) {
                continue;
            }
            if taken.exists(params![record.key, origin, Owner::Mirror.as_str()])? {
                tracing::debug!(
                    target: "pa_memory::ingest",
                    key = %record.key,
                    origin,
                    "key held by another row; skipped"
                );
                continue;
            }
            next.push(record);
        }
    }
    next.sort_by(|a, b| a.key.cmp(&b.key));
    let unchanged = current == next;
    if !unchanged {
        tx.execute(
            "DELETE FROM memories WHERE origin = ?1 AND owner = ?2",
            params![origin, Owner::Mirror.as_str()],
        )?;
        for record in &next {
            record::insert_ignoring(&tx, record)?;
        }
    }
    tx.execute(
        "INSERT INTO origins (path, kind, modified_ms, len) VALUES (?1, ?2, ?3, ?4) \
         ON CONFLICT(path) DO UPDATE SET kind = ?2, modified_ms = ?3, len = ?4",
        params![origin, kind.name(), stamp.modified_ms, stamp.len],
    )?;
    tx.commit()?;
    Ok(!unchanged)
}
