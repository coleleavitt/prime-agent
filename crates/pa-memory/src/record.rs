//! One memory: the row shape of \`memories\` (\`docs/memory-db-design.md\`
//! section 3). Rows are written by the ingest (mirror rows) or by the
//! database's own tracks (\`owner = 'db'\`).

use rusqlite::Connection;

/// Where a memory lives.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Source {
    /// A global harness memory (\`<agent dir>/harness/harness_state.json\`).
    Global,
    /// A session-local harness memory.
    Session,
    /// An auto-memory file (\`<agent dir>/projects/<slug>/memory/*.md\`).
    ProjectFile,
    /// A personal memory (\`rlm.memory\`'s tree, imported or written in the database).
    Personal,
    /// An active magic-context row.
    MagicContext,
    /// A compartment the context manager folded a session's older history into.
    Compartment,
    /// A Claude Code memory file (\`<claude memory root>/<slug>/memory/*.md\`).
    ClaudeCode,
    /// A user-scope agent memory (\`<agent dir>/agent-memory/<agent>/*.md\`).
    Agent,
}

impl Source {
    /// The name stored in the \`source\` column and used by the host requests.
    #[must_use]
    pub fn as_str(self) -> &'static str {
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

    /// The inverse of [\`Source::as_str\`].
    #[must_use]
    pub fn parse(text: &str) -> Option<Self> {
        match text {
            "global" => Some(Self::Global),
            "session" => Some(Self::Session),
            "file" => Some(Self::ProjectFile),
            "personal" => Some(Self::Personal),
            "magic-context" => Some(Self::MagicContext),
            "compartment" => Some(Self::Compartment),
            "claude-code" => Some(Self::ClaudeCode),
            "agent" => Some(Self::Agent),
            _ => None,
        }
    }
}

/// Who writes a row.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Owner {
    /// The database is the only store: \`sync\` never touches the row.
    Db,
    /// Copied from \`origin\` by \`sync\`; rewritten when the origin changes.
    Mirror,
}

impl Owner {
    /// The name stored in the \`owner\` column.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Db => "db",
            Self::Mirror => "mirror",
        }
    }

    /// The inverse of [\`Owner::as_str\`].
    #[must_use]
    pub fn parse(text: &str) -> Option<Self> {
        match text {
            "db" => Some(Self::Db),
            "mirror" => Some(Self::Mirror),
            _ => None,
        }
    }
}

/// One row of \`memories\`.
#[derive(Debug, Clone, PartialEq)]
pub struct MemoryRecord {
    /// The namespaced key: \`global:<id>\`, \`session:<session>:<id>\`,
    /// \`file:<slug>/<stem>\`, \`cc:<slug>/<stem>\`, \`agent:<agent>/<stem>\`,
    /// \`personal:<relative path>\`, \`mc:<row id>\`, \`fold:<session>:<start>-<end>\`.
    pub key: String,
    pub source: Source,
    pub owner: Owner,
    /// The file or database the row was copied from (\`db\` for database rows).
    pub origin: String,
    pub memory_id: Option<String>,
    pub session_id: Option<String>,
    /// The project's \`git:<root commit>\` identity, when known.
    pub project: Option<String>,
    /// The project's auto-memory slug, when known.
    pub slug: Option<String>,
    pub title: String,
    pub content: String,
    pub path: String,
    pub category: Option<String>,
    pub updated_at: String,
    /// A supersession the source records itself, as a key.
    pub declared_superseded_by: Option<String>,
}

/// The columns of \`memories\`, in the order [\`from_row\`] reads them.
pub(crate) const COLUMNS: &str = "key, source, owner, origin, memory_id, session_id, project, slug, title, content, \
     path, category, updated_at, declared_superseded_by";

/// Reads one row selected with [\`COLUMNS\`].
pub(crate) fn from_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<MemoryRecord> {
    let source: String = row.get("source")?;
    let owner: String = row.get("owner")?;
    let invalid = |index: usize, name: &str| {
        rusqlite::Error::InvalidColumnType(index, name.to_string(), rusqlite::types::Type::Text)
    };
    Ok(MemoryRecord {
        key: row.get("key")?,
        source: Source::parse(&source).ok_or_else(|| invalid(1, "source"))?,
        owner: Owner::parse(&owner).ok_or_else(|| invalid(2, "owner"))?,
        origin: row.get("origin")?,
        memory_id: row.get("memory_id")?,
        session_id: row.get("session_id")?,
        project: row.get("project")?,
        slug: row.get("slug")?,
        title: row.get("title")?,
        content: row.get("content")?,
        path: row.get("path")?,
        category: row.get("category")?,
        updated_at: row.get("updated_at")?,
        declared_superseded_by: row.get("declared_superseded_by")?,
    })
}

/// Inserts \`record\` unless its key is already taken. A key is never
/// overwritten here: a database row or another origin's row keeps it.
/// Returns the number of rows inserted (0 or 1).
pub(crate) fn insert_ignoring(conn: &Connection, record: &MemoryRecord) -> rusqlite::Result<usize> {
    conn.execute(
        "INSERT OR IGNORE INTO memories (key, source, owner, origin, memory_id, session_id, project, \
         slug, title, content, path, category, updated_at, declared_superseded_by) \
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14)",
        rusqlite::params![
            record.key,
            record.source.as_str(),
            record.owner.as_str(),
            record.origin,
            record.memory_id,
            record.session_id,
            record.project,
            record.slug,
            record.title,
            record.content,
            record.path,
            record.category,
            record.updated_at,
            record.declared_superseded_by,
        ],
    )
}