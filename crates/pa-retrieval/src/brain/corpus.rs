//! The brain's corpus: every memory the memory database holds, as [`BrainDoc`]s.
//! The database (`pa-memory`) owns the sources: it syncs the origin files into
//! its rows, and the corpus only reads the rows back, again only when the
//! database's generation moved. The corpus never writes a source.

use std::fmt;
use std::path::Path;
use std::sync::Arc;

use pa_memory::{MemoryDb, MemoryRecord, SourcePaths};
use serde::Serialize;

/// Where a memory lives: the brain's own vocabulary, one variant per
/// [`pa_memory::Source`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize)]
#[serde(rename_all = "kebab-case")]
pub(crate) enum Source {
    /// A global harness memory (`<agent dir>/harness/harness_state.json`).
    Global,
    /// A session-local harness memory
    /// (`<agent dir>/session-artifacts/<id>/harness/harness_state.json`).
    Session,
    /// An auto-memory file (`<agent dir>/projects/<slug>/memory/*.md`).
    ProjectFile,
    /// A personal memory file (`rlm.memory`'s tree, `personal:` keys).
    Personal,
    /// An active magic-context row.
    MagicContext,
    /// A compartment the context manager's historian folded a session's
    /// older history into.
    Compartment,
    /// A Claude Code memory file (`~/.claude/projects/<slug>/memory/*.md`).
    ClaudeCode,
    /// A user-scope agent memory (`<agent dir>/agent-memory/<agent>/`).
    Agent,
}

impl Source {
    /// The name the host requests and the skill use.
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::Global => "global",
            Self::Session => "session",
            Self::ProjectFile => "file",
            Self::Personal => "personal",
            Self::MagicContext => "magic-context",
            Self::Compartment => "compartment",
            Self::ClaudeCode => "claude-code",
            Self::Agent => "agent",
        }
    }

    /// The ranking boost (magic-context's per-source boosts, re-weighted
    /// toward the curated harness tiers).
    pub(crate) fn boost(self) -> f64 {
        match self {
            Self::Global => 1.3,
            Self::ProjectFile | Self::Personal | Self::ClaudeCode => 1.25,
            Self::Session | Self::Agent => 1.2,
            Self::Compartment => 1.15,
            Self::MagicContext => 1.1,
        }
    }
}

impl From<pa_memory::Source> for Source {
    fn from(source: pa_memory::Source) -> Self {
        match source {
            pa_memory::Source::Global => Self::Global,
            pa_memory::Source::Session => Self::Session,
            pa_memory::Source::ProjectFile => Self::ProjectFile,
            pa_memory::Source::Personal => Self::Personal,
            pa_memory::Source::MagicContext => Self::MagicContext,
            pa_memory::Source::Compartment => Self::Compartment,
            pa_memory::Source::ClaudeCode => Self::ClaudeCode,
            pa_memory::Source::Agent => Self::Agent,
        }
    }
}

/// One memory.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct BrainDoc {
    /// The namespaced key: `global:<id>`, `session:<session>:<id>`,
    /// `file:<slug>/<name>`, `personal:<name>`, `mc:<row id>`,
    /// `fold:<session>:<start>-<end>`, `cc:<slug>/<name>`, `agent:<agent>/<name>`.
    pub(crate) key: String,
    pub(crate) source: Source,
    /// The harness entry id (global and session memories): the id flyrag
    /// learns under.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) memory_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) session_id: Option<String>,
    /// The project's `git:<root commit>` identity, when known.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) project: Option<String>,
    /// The project's auto-memory slug, when known.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) slug: Option<String>,
    pub(crate) title: String,
    pub(crate) content: String,
    pub(crate) path: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) category: Option<String>,
    pub(crate) updated_at: String,
    /// A supersession the source itself records (an entry's
    /// `metadata.supersededBy`), as a key.
    #[serde(skip)]
    pub(crate) declared_superseded_by: Option<String>,
}

impl From<MemoryRecord> for BrainDoc {
    fn from(record: MemoryRecord) -> Self {
        Self {
            key: record.key,
            source: record.source.into(),
            memory_id: record.memory_id,
            session_id: record.session_id,
            project: record.project,
            slug: record.slug,
            title: record.title,
            content: record.content,
            path: record.path,
            category: record.category,
            updated_at: record.updated_at,
            declared_superseded_by: record.declared_superseded_by,
        }
    }
}

/// What one corpus reads: the memory database (`None` when it cannot be
/// opened: the corpus is then empty) and the sources the database syncs.
pub(crate) struct BrainPaths {
    pub(crate) sources: SourcePaths,
    pub(crate) db: Option<Arc<MemoryDb>>,
}

impl BrainPaths {
    /// The production paths of `agent_dir`: its memory database and the
    /// default sources.
    pub(crate) fn for_agent_dir(agent_dir: &Path) -> Self {
        let db = match MemoryDb::open(agent_dir) {
            Ok(db) => Some(db),
            Err(error) => {
                tracing::debug!(
                    target: "pa_daemon::retrieval",
                    %error,
                    "the memory database cannot be opened; the brain is empty"
                );
                None
            }
        };
        Self {
            sources: SourcePaths::for_agent_dir(agent_dir),
            db,
        }
    }
}

impl fmt::Debug for BrainPaths {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("BrainPaths")
            .field("sources", &self.sources)
            .field("database", &self.db.is_some())
            .finish()
    }
}

/// The cached corpus: the documents of the database as they were at its
/// last generation.
#[derive(Debug, Default)]
pub(crate) struct Corpus {
    docs: Vec<BrainDoc>,
    /// The database generation the documents were loaded at.
    loaded: Option<u64>,
    generation: u64,
}

impl Corpus {
    /// Bumped whenever a refresh changed the documents.
    pub(crate) fn generation(&self) -> u64 {
        self.generation
    }

    /// Every document, in key order.
    pub(crate) fn docs(&self) -> impl Iterator<Item = &BrainDoc> {
        self.docs.iter()
    }

    /// Sync the sources into the database, then reload the documents when
    /// the database's generation moved. Returns whether the documents changed.
    pub(crate) fn refresh(&mut self, paths: &BrainPaths) -> bool {
        let Some(db) = paths.db.as_deref() else {
            return self.replace(Vec::new());
        };
        if let Err(error) = db.sync(&paths.sources) {
            tracing::debug!(
                target: "pa_daemon::retrieval",
                %error,
                "memory sources did not sync; the brain reads what the database holds"
            );
        }
        let generation = db.generation();
        if self.loaded == Some(generation) {
            return false;
        }
        match db.records() {
            Ok(records) => {
                self.loaded = Some(generation);
                self.replace(docs_of(records))
            }
            Err(error) => {
                tracing::debug!(
                    target: "pa_daemon::retrieval",
                    %error,
                    "the memory database could not be read; the brain keeps its last documents"
                );
                false
            }
        }
    }

    fn replace(&mut self, docs: Vec<BrainDoc>) -> bool {
        if self.docs == docs {
            return false;
        }
        self.docs = docs;
        self.generation += 1;
        true
    }
}

/// The documents of `records`, without the index rows: a project's or
/// personal tree's `MEMORY` index is what the prompt lists, never a memory
/// search should return.
fn docs_of(records: Vec<MemoryRecord>) -> Vec<BrainDoc> {
    records
        .into_iter()
        .filter(|record| !is_index(record))
        .map(BrainDoc::from)
        .collect()
}

/// Whether `record` is a memory index: the `MEMORY` row of the file, personal,
/// Claude Code or agent source (`file:<slug>/MEMORY`, `personal:MEMORY`,
/// `cc:<slug>/MEMORY`, `agent:<agent>/MEMORY`).
fn is_index(record: &MemoryRecord) -> bool {
    matches!(
        record.source,
        pa_memory::Source::ProjectFile
            | pa_memory::Source::Personal
            | pa_memory::Source::ClaudeCode
            | pa_memory::Source::Agent
    ) && record.key.rsplit(['/', ':']).next() == Some("MEMORY")
}
