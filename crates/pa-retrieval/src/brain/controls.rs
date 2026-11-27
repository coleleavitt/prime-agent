//! The brain's own state, in the memory database (`memory.db`, pa-memory):
//! pins, excludes and recorded supersessions are rows of its `controls`
//! table, and the synthesized summaries (one per scope, claude.ai web's
//! `{memory, controls, updated_at}` contract with a `synthesized` marker) are
//! the JSON kv value `brain.synthesis`. The global `harness_state.json` held
//! these as extension keys until the one-time import below; after it, this
//! module never reads or writes that file.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::sync::Arc;

use pa_core::refinement::{HarnessScope, HarnessState, get_global_harness_state_dir, load_harness_state};
use pa_memory::{ControlRow, MemoryDb};
use serde::{Deserialize, Serialize};

/// The extension key of [`MemoryControls`] in the old harness file (import only).
pub(crate) const CONTROLS_KEY: &str = "memoryControls";
/// The extension key of [`MemorySynthesis`] in the old harness file (import only).
pub(crate) const SYNTHESIS_KEY: &str = "memorySynthesis";
/// The synthesis scope of the cross-project summary.
pub(crate) const GLOBAL_SCOPE: &str = "global";

/// The kv name of the synthesized summaries (JSON of [`MemorySynthesis`]).
const SYNTHESIS_NAME: &str = "brain.synthesis";
/// The kv name of the controls' last-change time (`MemoryControls::updated_at`).
const CONTROLS_UPDATED_NAME: &str = "brain.controls_updated_at";
/// The kv mark of the one-time import from the harness file.
const IMPORTED_MARK: &str = "imported.brain_state";

/// User and model controls over which memories surface.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct MemoryControls {
    /// Keys always listed first in the digest and boosted in search.
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub(crate) pinned: BTreeSet<String>,
    /// Keys never listed in the digest nor returned by search.
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub(crate) excluded: BTreeSet<String>,
    /// Recorded supersessions: old key -> replacing key.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub(crate) superseded: BTreeMap<String, String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) updated_at: Option<String>,
}

/// One scope's synthesized summary.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ScopeSummary {
    /// One-line bullets, at most [`super::synth::MAX_LINES`].
    #[serde(default)]
    pub(crate) lines: Vec<String>,
    /// Always `true`: the text came from a synthesis, not a user edit.
    #[serde(default)]
    pub(crate) synthesized: bool,
    #[serde(default)]
    pub(crate) model: String,
    /// When the summary was last synthesized (empty before the first).
    #[serde(default)]
    pub(crate) updated_at: String,
    /// How many memories the last synthesis read.
    #[serde(default)]
    pub(crate) source_count: usize,
    /// Consecutive failed automatic syntheses (reset by a success).
    #[serde(default)]
    pub(crate) failures: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) last_attempt_at: Option<String>,
}

/// Every scope's summary, by scope key (`global`, `git:<root commit>`,
/// `slug:<project slug>`).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct MemorySynthesis {
    #[serde(default)]
    pub(crate) scopes: BTreeMap<String, ScopeSummary>,
}

/// Both keys of one state.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct BrainState {
    pub(crate) controls: MemoryControls,
    pub(crate) synthesis: MemorySynthesis,
}


/// Both parts of one brain state.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct BrainState {
    pub(crate) controls: MemoryControls,
    pub(crate) synthesis: MemorySynthesis,
}

fn extension<T: for<'de> Deserialize<'de> + Default>(state: &HarnessState, key: &str) -> T {
    state
        .extensions
        .get(key)
        .and_then(|value| serde_json::from_value(value.clone()).ok())
        .unwrap_or_default()
}

/// Open the agent dir's database, importing the harness file's brain keys once.
fn open(agent_dir: &Path) -> anyhow::Result<Arc<MemoryDb>> {
    let db = MemoryDb::open(agent_dir)?;
    import_once(&db, agent_dir)?;
    Ok(db)
}

/// The one-time import: the old `memoryControls` / `memorySynthesis` keys of
/// the global harness file, written into the database. The file keeps them.
fn import_once(db: &MemoryDb, agent_dir: &Path) -> anyhow::Result<()> {
    if db.kv_get(IMPORTED_MARK)?.is_some() {
        return Ok(());
    }
    let state = load_harness_state(&get_global_harness_state_dir(agent_dir), HarnessScope::Global);
    let legacy = BrainState {
        controls: extension(&state, CONTROLS_KEY),
        synthesis: extension(&state, SYNTHESIS_KEY),
    };
    write_state(db, &BrainState::default(), &legacy)?;
    db.kv_set(IMPORTED_MARK, "1")
}

fn read_state(db: &MemoryDb) -> anyhow::Result<BrainState> {
    let mut controls = MemoryControls {
        updated_at: db.kv_get(CONTROLS_UPDATED_NAME)?,
        ..MemoryControls::default()
    };
    for row in db.controls()?.rows {
        if row.pinned {
            controls.pinned.insert(row.key.clone());
        }
        if row.excluded {
            controls.excluded.insert(row.key.clone());
        }
        if let Some(by) = row.superseded_by {
            controls.superseded.insert(row.key, by);
        }
    }
    let synthesis = match db.kv_get(SYNTHESIS_NAME)? {
        Some(text) => serde_json::from_str(&text)?,
        None => MemorySynthesis::default(),
    };
    Ok(BrainState { controls, synthesis })
}

/// Write what changed between `before` and `after`: the control rows whose
/// flags differ (a row with no flag left is deleted), the controls' change
/// time, and the synthesis when it differs.
fn write_state(db: &MemoryDb, before: &BrainState, after: &BrainState) -> anyhow::Result<()> {
    if before.controls != after.controls {
        let now = pa_ledger::now_iso();
        let keys: BTreeSet<&str> = [&before.controls, &after.controls]
            .into_iter()
            .flat_map(|controls| {
                controls
                    .pinned
                    .iter()
                    .chain(controls.excluded.iter())
                    .chain(controls.superseded.keys())
                    .map(String::as_str)
            })
            .collect();
        for key in keys {
            let flags = |controls: &MemoryControls| {
                (
                    controls.pinned.contains(key),
                    controls.excluded.contains(key),
                    controls.superseded.get(key).cloned(),
                )
            };
            let next = flags(&after.controls);
            if flags(&before.controls) != next {
                db.set_control(&ControlRow {
                    key: key.to_string(),
                    pinned: next.0,
                    excluded: next.1,
                    superseded_by: next.2,
                    updated_at: now.clone(),
                })?;
            }
        }
        if before.controls.updated_at != after.controls.updated_at {
            if let Some(at) = &after.controls.updated_at {
                db.kv_set(CONTROLS_UPDATED_NAME, at)?;
            }
        }
    }
    if before.synthesis != after.synthesis {
        db.kv_set(SYNTHESIS_NAME, &serde_json::to_string(&after.synthesis)?)?;
    }
    Ok(())
}

/// The brain state of `agent_dir`'s memory database. A database that cannot
/// be opened reads as an empty state.
pub(crate) fn read(agent_dir: &Path) -> BrainState {
    match open(agent_dir).and_then(|db| read_state(&db)) {
        Ok(state) => state,
        Err(error) => {
            tracing::debug!(
                target: "pa_daemon::retrieval",
                %error,
                "the brain state cannot be read; treating it as empty"
            );
            BrainState::default()
        }
    }
}

/// Read-modify-write of the brain state: `change` edits a copy, and only the
/// rows and kv values it changed are written.
pub(crate) fn update<R>(
    agent_dir: &Path,
    change: impl FnOnce(&mut BrainState) -> R,
) -> anyhow::Result<R> {
    let db = open(agent_dir)?;
    let before = read_state(&db)?;
    let mut after = before.clone();
    let result = change(&mut after);
    write_state(&db, &before, &after)?;
    Ok(result)
}

/// The brain state for the digest's render path. The state lives in the
/// database and is read per call (the tables are small).
#[derive(Debug, Default)]
pub(crate) struct CachedState;

impl CachedState {
    /// The state of `agent_dir`.
    pub(crate) fn get(&self, agent_dir: &Path) -> BrainState {
        read(agent_dir)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn controls_and_summaries_round_trip_through_the_database() {
        let agent = tempfile::tempdir().unwrap();
        crate::brain::corpus::tests::write_harness(
            &agent.path().join("harness"),
            &[("g1", "t", "c", serde_json::json!({}))],
        );
        update(agent.path(), |brain| {
            brain.controls.pinned.insert("global:g1".to_string());
            brain.synthesis.scopes.insert(
                GLOBAL_SCOPE.to_string(),
                ScopeSummary {
                    lines: vec!["one".to_string()],
                    synthesized: true,
                    ..ScopeSummary::default()
                },
            );
        })
        .unwrap();
        let state = read(agent.path());
        assert!(state.controls.pinned.contains("global:g1"));
        assert_eq!(state.synthesis.scopes[GLOBAL_SCOPE].lines, ["one"]);

        update(agent.path(), |brain| *brain = BrainState::default()).unwrap();
        let state = read(agent.path());
        assert!(state.controls.pinned.is_empty());
        assert!(state.synthesis.scopes.is_empty());
    }

    #[test]
    fn the_harness_file_is_imported_once_and_never_written() {
        let agent = tempfile::tempdir().unwrap();
        let dir = agent.path().join("harness");
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("harness_state.json");
        std::fs::write(
            &file,
            serde_json::json!({
                "schema": 1,
                "entries": {"prompt": {}, "memory": {}, "skill": {}, "subagent": {}, "factory": {}},
                "refinements": [],
                "memoryControls": {"pinned": ["global:old"], "excluded": ["mc:2"]},
                "memorySynthesis": {"scopes": {"global": {"lines": ["legacy"], "synthesized": true}}}
            })
            .to_string(),
        )
        .unwrap();
        let before = std::fs::read(&file).unwrap();

        let state = read(agent.path());
        assert!(state.controls.pinned.contains("global:old"));
        assert!(state.controls.excluded.contains("mc:2"));
        assert_eq!(state.synthesis.scopes[GLOBAL_SCOPE].lines, ["legacy"]);

        // The database is now the store: a later change to the file is ignored.
        std::fs::write(&file, before.clone()).unwrap();
        update(agent.path(), |brain| {
            brain.controls.pinned.remove("global:old");
        })
        .unwrap();
        assert!(!read(agent.path()).controls.pinned.contains("global:old"));
        assert_eq!(std::fs::read(&file).unwrap(), before, "the file is never written");
    }

    #[test]
    fn the_cache_reflects_a_write() {
        let agent = tempfile::tempdir().unwrap();
        let cache = CachedState::default();
        assert_eq!(cache.get(agent.path()), BrainState::default());
        update(agent.path(), |brain| {
            brain.controls.excluded.insert("mc:1".to_string());
        })
        .unwrap();
        assert!(cache.get(agent.path()).controls.excluded.contains("mc:1"));
    }
}
