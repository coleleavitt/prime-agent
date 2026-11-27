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
        let found = rows.collect::<rusqlite::Result<Vec<_>>>()?;
        found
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

#[cfg(test)]
mod tests {
    use harness::tests::write_harness;

    use super::*;

    fn sources(agent: &Path, claude: Option<&Path>) -> SourcePaths {
        SourcePaths {
            agent_dir: agent.to_path_buf(),
            magic_context_db: None,
            claude_memory_root: claude.map(Path::to_path_buf),
        }
    }

    fn open(dir: &Path) -> MemoryDb {
        MemoryDb::open_at(&dir.join("memory").join("memory.db")).unwrap()
    }

    #[test]
    fn every_store_becomes_namespaced_mirror_records() {
        let agent = tempfile::tempdir().unwrap();
        let a = agent.path();
        let claude = tempfile::tempdir().unwrap();
        write_harness(
            &a.join("harness"),
            &[("g1", "Global", "use rustc-rdr-main", serde_json::json!({}))],
        );
        write_harness(
            &a.join("session-artifacts/s1/harness"),
            &[(
                "l1",
                "Local",
                "aft shim lease fix",
                serde_json::json!({"supersededBy": "l2"}),
            )],
        );
        std::fs::create_dir_all(a.join("projects/-work-repo/memory")).unwrap();
        std::fs::write(
            a.join("projects/-work-repo/memory/MEMORY.md"),
            "- [x](x.md)\n",
        )
        .unwrap();
        std::fs::write(
            a.join("projects/-work-repo/memory/tooling.md"),
            "---\nname: tooling\ndescription: build with mold\nmetadata:\n  type: project\n---\n\nBody line.\n",
        )
        .unwrap();
        std::fs::create_dir_all(claude.path().join("-work-repo/memory")).unwrap();
        std::fs::write(
            claude.path().join("-work-repo/memory/linked.md"),
            "---\nname: linked\ndescription: claude side\n---\n",
        )
        .unwrap();
        std::fs::create_dir_all(a.join("agent-memory/helper")).unwrap();
        std::fs::write(a.join("agent-memory/helper/notes.md"), "helper notes\n").unwrap();
        // Personal files are imported by the tree track, never mirrored.
        std::fs::create_dir_all(a.join("memory/personal")).unwrap();
        std::fs::write(a.join("memory/personal/preferences.md"), "terse replies\n").unwrap();
        std::fs::create_dir_all(a.join("session-artifacts/s1/context")).unwrap();
        std::fs::write(
            a.join("session-artifacts/s1/context/state.json"),
            serde_json::json!({"schema": 1, "lastTag": 40, "compartments": [{
                "startKey": "u:1", "startTag": 3, "endTag": 30, "title": "Traced the lease",
                "importance": 70, "tiers": ["I traced the writer lease to the shared XDG dir.", "", "", ""]
            }]})
            .to_string(),
        )
        .unwrap();

        let db = open(a);
        let paths = sources(a, Some(claude.path()));
        assert!(db.sync(&paths).unwrap());
        let records = db.records().unwrap();
        let keys: Vec<&str> = records.iter().map(|record| record.key.as_str()).collect();
        assert_eq!(
            keys,
            [
                "agent:helper/notes",
                "cc:-work-repo/linked",
                "file:-work-repo/tooling",
                "fold:s1:3-30",
                "global:g1",
                "session:s1:l1",
            ]
        );
        assert!(records.iter().all(|record| record.owner == Owner::Mirror));
        let tooling = db.record("file:-work-repo/tooling").unwrap().unwrap();
        assert_eq!(tooling.content, "build with mold\nBody line.");
        assert_eq!(tooling.category.as_deref(), Some("project"));
        assert_eq!(
            tooling.origin,
            a.join("projects/-work-repo/memory/tooling.md")
                .display()
                .to_string()
        );
        let linked = db.record("cc:-work-repo/linked").unwrap().unwrap();
        assert_eq!(linked.source, Source::ClaudeCode);
        assert_eq!(linked.slug.as_deref(), Some("-work-repo"));
        let agent_note = db.record("agent:helper/notes").unwrap().unwrap();
        assert_eq!(agent_note.source, Source::Agent);
        assert_eq!(agent_note.slug, None);
        let local = db.record("session:s1:l1").unwrap().unwrap();
        assert_eq!(
            local.declared_superseded_by.as_deref(),
            Some("session:s1:l2")
        );
        let fold = db.record("fold:s1:3-30").unwrap().unwrap();
        assert_eq!(fold.source, Source::Compartment);
        assert_eq!(fold.title, "Traced the lease");
        assert!(fold.content.contains("shared XDG dir"));
    }

    #[test]
    fn unchanged_origins_write_nothing_and_a_rewrite_with_the_same_memories_keeps_the_generation() {
        let agent = tempfile::tempdir().unwrap();
        let a = agent.path();
        std::fs::create_dir_all(a.join("projects/-work-repo/memory")).unwrap();
        let tooling = a.join("projects/-work-repo/memory/tooling.md");
        std::fs::write(&tooling, "---\nname: tooling\n---\nbody\n").unwrap();
        std::fs::create_dir_all(a.join("session-artifacts/s1/context")).unwrap();
        let state_path = a.join("session-artifacts/s1/context/state.json");
        std::fs::write(
            &state_path,
            serde_json::json!({"schema": 1, "lastTag": 40, "compartments": [{
                "startTag": 3, "endTag": 30, "title": "Traced", "tiers": ["folded"]
            }]})
            .to_string(),
        )
        .unwrap();

        let db = open(a);
        let paths = sources(a, None);
        assert!(db.sync(&paths).unwrap());
        let generation = db.generation();
        assert!(!db.sync(&paths).unwrap(), "unchanged sources write nothing");
        assert_eq!(db.generation(), generation);

        // A context state rewritten with new tags but the same compartments.
        let mut state: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&state_path).unwrap()).unwrap();
        state["lastTag"] = serde_json::json!(41);
        std::fs::write(&state_path, format!("{state}\n")).unwrap();
        assert!(!db.sync(&paths).unwrap(), "same memories, same rows");
        assert_eq!(db.generation(), generation);

        std::fs::remove_file(&tooling).unwrap();
        assert!(db.sync(&paths).unwrap());
        assert!(db.generation() > generation);
        assert!(db.record("file:-work-repo/tooling").unwrap().is_none());
        assert!(db.record("fold:s1:3-30").unwrap().is_some());
    }

    /// A harness or context document is the source; its file is only a
    /// fallback for a path with no document, so the file here is ignored.
    #[test]
    fn a_document_is_the_source_and_its_file_only_a_fallback() {
        let agent = tempfile::tempdir().unwrap();
        let a = agent.path();
        write_harness(
            &a.join("harness"),
            &[("g1", "From file", "file body", serde_json::json!({}))],
        );
        let global = a.join("harness").join("harness_state.json");
        let db = open(a);
        let body = serde_json::json!({
            "schema": 1,
            "entries": {"memory": {"g2": {
                "id": "g2", "kind": "memory", "title": "From document", "content": "doc body",
                "path": "memories/g2.md", "reference": {}, "arguments": {}, "metadata": {},
                "source": "test", "created_at": "", "updated_at": "", "version": 1
            }}},
            "refinements": []
        })
        .to_string();
        db.doc_put(&format!("harness:{}", global.display()), &body)
            .unwrap();
        db.doc_put(
            "context:s1",
            &serde_json::json!({"schema": 1, "compartments": [{
                "startTag": 3, "endTag": 30, "title": "From document", "tiers": ["folded in the document"]
            }]})
            .to_string(),
        )
        .unwrap();
        std::fs::create_dir_all(a.join("session-artifacts/s1/context")).unwrap();
        std::fs::write(
            a.join("session-artifacts/s1/context/state.json"),
            "{\"compartments\": []}",
        )
        .unwrap();

        assert!(db.sync(&sources(a, None)).unwrap());
        let keys: Vec<String> = db
            .records()
            .unwrap()
            .into_iter()
            .map(|record| record.key)
            .collect();
        assert_eq!(keys, ["fold:s1:3-30", "global:g2"]);
        let memory = db.record("global:g2").unwrap().unwrap();
        assert_eq!(memory.origin, format!("harness:{}", global.display()));
        assert_eq!(memory.content, "doc body");
        assert!(db.record("global:g1").unwrap().is_none());
        assert_eq!(
            db.record("fold:s1:3-30").unwrap().unwrap().content,
            "folded in the document"
        );
    }

    #[test]
    fn database_rows_survive_syncs_and_keep_their_keys() {
        let agent = tempfile::tempdir().unwrap();
        let a = agent.path();
        std::fs::create_dir_all(a.join("projects/-work-repo/memory")).unwrap();
        std::fs::write(
            a.join("projects/-work-repo/memory/tooling.md"),
            "---\nname: tooling\n---\nmirror body\n",
        )
        .unwrap();
        let db = open(a);
        let owned = |key: &str, content: &str| MemoryRecord {
            key: key.to_string(),
            source: Source::Personal,
            owner: Owner::Db,
            origin: "db".to_string(),
            memory_id: None,
            session_id: None,
            project: None,
            slug: None,
            title: "mine".to_string(),
            content: content.to_string(),
            path: "memory/notes.md".to_string(),
            category: None,
            updated_at: "2026-11-27T00:00:00.000Z".to_string(),
            declared_superseded_by: None,
        };
        db.with_conn(|conn| {
            record::insert_ignoring(conn, &owned("file:-work-repo/tooling", "db body"))?;
            Ok(())
        })
        .unwrap();

        let paths = sources(a, None);
        db.sync(&paths).unwrap();
        let kept = db.record("file:-work-repo/tooling").unwrap().unwrap();
        assert_eq!(kept.owner, Owner::Db);
        assert_eq!(kept.content, "db body");

        db.with_conn(|conn| {
            record::insert_ignoring(conn, &owned("personal:notes", "keep me"))?;
            Ok(())
        })
        .unwrap();
        std::fs::remove_dir_all(a.join("projects")).unwrap();
        db.sync(&paths).unwrap();
        assert_eq!(
            db.record("personal:notes").unwrap().unwrap().content,
            "keep me"
        );
        assert_eq!(
            db.record("file:-work-repo/tooling").unwrap().unwrap().owner,
            Owner::Db
        );
    }
}
