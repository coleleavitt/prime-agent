//! One session's persisted context state: every decision a request replays
//! (tags, drops, compartments, the frozen history text), so a resumed session
//! renders the same bytes. The state is the memory database's document
//! `context:<session id>` (`docs/memory-db-design.md`). The file it used to
//! live in, `<session artifacts>/context/state.json`, is imported once and
//! left in place; it is read again only when the database cannot be opened.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use pa_memory::MemoryDb;
use serde::{Deserialize, Serialize};

const SCHEMA: u32 = 1;

fn schema() -> u32 {
    SCHEMA
}

/// One folded span of history.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Compartment {
    /// The first and last message key of the chunk this compartment opens
    /// or closes; only the first compartment of a chunk carries a start key
    /// and only its last an end key (the cut is the union).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) start_key: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) end_key: Option<String>,
    /// The tag range the historian named.
    pub(crate) start_tag: u32,
    pub(crate) end_tag: u32,
    pub(crate) title: String,
    /// 1..100: how slowly it decays.
    pub(crate) importance: i32,
    /// P1 (every anchor) .. P4 (one fragment).
    pub(crate) tiers: [String; 4],
    /// When the historian published it (ms since the epoch; 0 unknown).
    #[serde(default, skip_serializing_if = "is_zero")]
    pub(crate) created_ms: u64,
}

#[expect(
    clippy::trivially_copy_pass_by_ref,
    reason = "serde's skip_serializing_if signature"
)]
fn is_zero(value: &u64) -> bool {
    *value == 0
}

/// The decay-rendered history of the first `covers` applied compartments.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Frozen {
    pub(crate) text: String,
    pub(crate) covers: usize,
}

/// The historian's backoff.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct HistorianState {
    #[serde(default)]
    pub(crate) failures: u32,
    #[serde(default)]
    pub(crate) retry_after_ms: u64,
    #[serde(default)]
    pub(crate) runs: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) last_error: Option<String>,
}

/// The nudge's memory.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct NudgeState {
    /// The live-tail size when the last nudge fired.
    #[serde(default)]
    pub(crate) fired_at_tail: usize,
    /// The band of the last nudge (0 none, 1 gentle, 2 firm, 3 urgent).
    #[serde(default)]
    pub(crate) band: u8,
}

/// The session's state.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ContextState {
    #[serde(default = "schema")]
    pub(crate) schema: u32,
    /// The last tag handed out.
    #[serde(default)]
    pub(crate) last_tag: u32,
    /// Message key -> tag.
    #[serde(default)]
    pub(crate) tags: BTreeMap<String, u32>,
    /// Tags rendered as their placeholder.
    #[serde(default)]
    pub(crate) dropped: BTreeSet<u32>,
    /// Tags `ctx.reduce` queued for the next permitted pass.
    #[serde(default)]
    pub(crate) queued: BTreeSet<u32>,
    /// Every published compartment, oldest first.
    #[serde(default)]
    pub(crate) compartments: Vec<Compartment>,
    /// How many of `compartments` requests render (the rest wait for a
    /// permitted pass).
    #[serde(default)]
    pub(crate) applied: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) frozen: Option<Frozen>,
    /// `ctx.flush` asked the next request to apply queued work.
    #[serde(default)]
    pub(crate) flush_requested: bool,
    #[serde(default)]
    pub(crate) historian: HistorianState,
    #[serde(default)]
    pub(crate) nudge: NudgeState,
}

impl Default for ContextState {
    fn default() -> Self {
        Self {
            schema: SCHEMA,
            last_tag: 0,
            tags: BTreeMap::new(),
            dropped: BTreeSet::new(),
            queued: BTreeSet::new(),
            compartments: Vec::new(),
            applied: 0,
            frozen: None,
            flush_requested: false,
            historian: HistorianState::default(),
            nudge: NudgeState::default(),
        }
    }
}

impl ContextState {
    /// The tag of `key`, handing out the next one on first sight.
    pub(crate) fn tag_for(&mut self, key: &str) -> u32 {
        if let Some(tag) = self.tags.get(key) {
            return *tag;
        }
        self.last_tag += 1;
        self.tags.insert(key.to_string(), self.last_tag);
        self.last_tag
    }

    /// The key a tag was handed to.
    pub(crate) fn key_of(&self, tag: u32) -> Option<&str> {
        self.tags
            .iter()
            .find(|(_, candidate)| **candidate == tag)
            .map(|(key, _)| key.as_str())
    }

    /// Forget every compartment (the history they covered is gone, e.g.
    /// after a native compaction), and the user messages' tags: a user key
    /// counts repeats of the same text (`u:<hash>#2`), so once the earlier
    /// copies are gone a kept message would take an older copy's tag and a
    /// new one a stale low tag, out of order with its neighbours. The
    /// summary rewrote the prefix anyway, so renumbering them costs no cache.
    /// Tool outputs keep their tags (call ids never repeat), and with them
    /// their drops.
    pub(crate) fn clear_compartments(&mut self) {
        self.compartments.clear();
        self.applied = 0;
        self.frozen = None;
        self.tags.retain(|key, _| key.starts_with("t:"));
    }
}

/// The name prefix of a session's state document.
const DOC_PREFIX: &str = "context:";

/// Where a session's state is kept: its document in the memory database, or
/// its file when the database is not open.
pub(crate) struct Store {
    /// `None` when the memory database cannot be opened.
    db: Option<Arc<MemoryDb>>,
    /// The document's name, `context:<session id>`.
    doc: String,
    /// `<session artifacts>/context/state.json`.
    file: PathBuf,
}

impl Store {
    /// The store of the session `session_id`, whose artifacts are in
    /// `session_artifact_dir`.
    pub(crate) fn new(
        db: Option<Arc<MemoryDb>>,
        session_id: &str,
        session_artifact_dir: &Path,
    ) -> Self {
        Self {
            db,
            doc: format!("{DOC_PREFIX}{session_id}"),
            file: path(session_artifact_dir),
        }
    }

    /// The stored state; a missing or unreadable one is a fresh state. The
    /// document answers first; when it does not exist yet, the session's file
    /// is imported into it once.
    pub(crate) fn load(&self) -> ContextState {
        let Some(db) = &self.db else {
            return load_file(&self.file);
        };
        match db.doc_get(&self.doc) {
            Ok(Some(body)) => parse(&body),
            Ok(None) => self.import(db),
            Err(error) => {
                tracing::warn!(
                    target: "pa_context",
                    %error,
                    "context state not read from the memory database"
                );
                load_file(&self.file)
            }
        }
    }

    /// Stores the file's state as the document, unless the document appeared
    /// meanwhile (a concurrent import wins). A file that does not parse imports
    /// nothing, as a corrupt file never loaded.
    fn import(&self, db: &MemoryDb) -> ContextState {
        let imported = db.doc_update(&self.doc, |stored| {
            let body = match stored {
                Some(body) => body,
                None => match std::fs::read_to_string(&self.file) {
                    Ok(text) if serde_json::from_str::<ContextState>(&text).is_ok() => text,
                    _ => return Ok((None, None)),
                },
            };
            Ok((Some(body.clone()), Some(body)))
        });
        match imported {
            Ok(Some(body)) => parse(&body),
            Ok(None) => ContextState::default(),
            Err(error) => {
                tracing::warn!(
                    target: "pa_context",
                    %error,
                    "context state not imported into the memory database"
                );
                load_file(&self.file)
            }
        }
    }

    /// Persists `state`: the document's new body, or the file (written
    /// atomically) when the database is not open.
    pub(crate) fn save(&self, state: &ContextState) -> std::io::Result<()> {
        let Some(db) = &self.db else {
            return save_file(&self.file, state);
        };
        let body = serde_json::to_string_pretty(state).map_err(std::io::Error::other)?;
        db.doc_put(&self.doc, &body)
            .map_err(|error| std::io::Error::other(format!("{error:#}")))
    }
}

/// The memory database of `agent_dir`, or `None` when it cannot be opened:
/// the session then keeps its state in its file. The failure is logged once
/// per process.
pub(crate) fn open_db(agent_dir: &Path) -> Option<Arc<MemoryDb>> {
    static WARNED: AtomicBool = AtomicBool::new(false);
    match MemoryDb::open(agent_dir) {
        Ok(db) => Some(db),
        Err(error) => {
            if !WARNED.swap(true, Ordering::Relaxed) {
                tracing::warn!(
                    target: "pa_context",
                    %error,
                    "memory database unavailable; context state stays in its file"
                );
            }
            None
        }
    }
}

/// Where a session's state file lives (imported into the database, then left
/// in place).
pub(crate) fn path(session_artifact_dir: &Path) -> PathBuf {
    session_artifact_dir.join("context").join("state.json")
}

fn parse(body: &str) -> ContextState {
    serde_json::from_str(body).unwrap_or_default()
}

/// The state in the file at `path`; a missing or unreadable file is a fresh state.
fn load_file(path: &Path) -> ContextState {
    std::fs::read(path)
        .ok()
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
        .unwrap_or_default()
}

/// Write `state` to the file at `path` atomically.
fn save_file(path: &Path, state: &ContextState) -> std::io::Result<()> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let tmp = path.with_extension("json.tmp");
    std::fs::write(
        &tmp,
        serde_json::to_vec_pretty(state).map_err(std::io::Error::other)?,
    )?;
    std::fs::rename(tmp, path)
}
