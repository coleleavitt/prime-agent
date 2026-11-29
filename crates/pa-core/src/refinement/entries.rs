//! Harness entry enable/disable (upstream #1118): a disabled entry stays
//! stored (and rollback-able) but is hidden from the system prompt, so a
//! retired memory or subagent spec stops steering the agent without being
//! deleted. The flag rides the entry's `enabled` key (absent = enabled),
//! the same key the kernel's `rlm.harness.set_enabled` writes.

use std::path::Path;

use super::{
    HarnessEntry,
    HarnessScope,
    REFINEMENT_KINDS,
    RefinementKind,
    load_harness_state,
    save_harness_state,
};

/// The entry key the flag lives under.
pub const HARNESS_ENTRY_ENABLED_KEY: &str = "enabled";

impl HarnessEntry {
    /// Entries are enabled unless explicitly disabled, so state written
    /// before the flag existed keeps working.
    #[must_use]
    pub fn is_enabled(&self) -> bool {
        self.extensions.get(HARNESS_ENTRY_ENABLED_KEY) != Some(&serde_json::Value::Bool(false))
    }

    /// Set the flag (recorded explicitly either way).
    pub fn set_enabled(&mut self, enabled: bool) {
        self.extensions.insert(
            HARNESS_ENTRY_ENABLED_KEY.to_string(),
            serde_json::Value::Bool(enabled),
        );
    }
}

/// One entry as `/harness` lists it (no content).
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct HarnessEntrySummary {
    pub scope: HarnessScope,
    pub kind: RefinementKind,
    pub id: String,
    pub title: String,
    pub path: String,
    pub enabled: bool,
    pub version: u64,
}

impl HarnessEntrySummary {
    /// The fully qualified `<scope>:<kind>:<id>` key `/harness` accepts.
    #[must_use]
    pub fn key(&self) -> String {
        format!(
            "{}:{}:{}",
            scope_name(self.scope),
            kind_name(self.kind),
            self.id
        )
    }
}

fn scope_name(scope: HarnessScope) -> &'static str {
    match scope {
        HarnessScope::Local => "local",
        HarnessScope::Global => "global",
    }
}

fn kind_name(kind: RefinementKind) -> &'static str {
    match kind {
        RefinementKind::Prompt => "prompt",
        RefinementKind::Memory => "memory",
        RefinementKind::Skill => "skill",
        RefinementKind::Subagent => "subagent",
        RefinementKind::Factory => "factory",
    }
}

fn parse_kind(text: &str) -> Option<RefinementKind> {
    Some(match text {
        "prompt" => RefinementKind::Prompt,
        "memory" => RefinementKind::Memory,
        "skill" => RefinementKind::Skill,
        "subagent" => RefinementKind::Subagent,
        "factory" => RefinementKind::Factory,
        _ => return None,
    })
}

fn parse_scope(text: &str) -> Option<HarnessScope> {
    match text {
        "local" => Some(HarnessScope::Local),
        "global" => Some(HarnessScope::Global),
        _ => None,
    }
}

/// Every entry of the local (when the session has one) and global stores,
/// local first, each sorted by kind then id.
#[must_use]
pub fn list_harness_entries(
    local_dir: Option<&Path>,
    global_dir: &Path,
) -> Vec<HarnessEntrySummary> {
    let mut summaries = Vec::new();
    let stores = local_dir
        .map(|dir| (HarnessScope::Local, dir))
        .into_iter()
        .chain(std::iter::once((HarnessScope::Global, global_dir)));
    for (scope, dir) in stores {
        let state = load_harness_state(dir, scope);
        for kind in REFINEMENT_KINDS.iter().filter_map(|name| parse_kind(name)) {
            for (id, entry) in state.entries.get(&kind).into_iter().flatten() {
                summaries.push(HarnessEntrySummary {
                    scope,
                    kind,
                    id: id.clone(),
                    title: entry.title.clone(),
                    path: entry.path.clone(),
                    enabled: entry.is_enabled(),
                    version: entry.version,
                });
            }
        }
    }
    summaries
}

/// Resolve a `/harness` entry reference: `<id>`, `<kind>:<id>`,
/// `<scope>:<id>`, or `<scope>:<kind>:<id>`. A bare reference that matches
/// several entries asks for the qualified key.
///
/// # Errors
///
/// No entry, or an ambiguous reference (naming the candidates).
pub fn resolve_harness_entry<'a>(
    reference: &str,
    entries: &'a [HarnessEntrySummary],
) -> Result<&'a HarnessEntrySummary, String> {
    let reference = reference.trim();
    let parts: Vec<&str> = reference.splitn(3, ':').collect();
    let (scope, kind, id) = match parts.as_slice() {
        [scope, kind, id] if parse_scope(scope).is_some() && parse_kind(kind).is_some() => {
            (parse_scope(scope), parse_kind(kind), *id)
        }
        [prefix, rest] if parse_scope(prefix).is_some() => (parse_scope(prefix), None, *rest),
        [prefix, rest] if parse_kind(prefix).is_some() => (None, parse_kind(prefix), *rest),
        _ => (None, None, reference),
    };
    let matches: Vec<&HarnessEntrySummary> = entries
        .iter()
        .filter(|entry| {
            entry.id == id
                && scope.is_none_or(|scope| entry.scope == scope)
                && kind.is_none_or(|kind| entry.kind == kind)
        })
        .collect();
    match matches.as_slice() {
        [] => Err(format!("No harness entry matches {reference}")),
        [entry] => Ok(entry),
        many => Err(format!(
            "{reference} matches several harness entries; use one of: {}",
            many.iter()
                .map(|entry| entry.key())
                .collect::<Vec<_>>()
                .join(", ")
        )),
    }
}

/// Take the cross-process lock on the store at `dir` (the one
/// `harness_state.json` lock, [`super::lock_harness_state`]). Blocking.
///
/// # Errors
///
/// One holder kept the lock past the wait, or the lock could not be made.
pub(crate) fn lock_harness_state(dir: &Path) -> anyhow::Result<crate::platform::HeartbeatLock> {
    super::lock_harness_state(dir)
}

/// Flip one entry's flag in the store at `dir` under the store's lock (the
/// same lock the kernel's harness writes take). Blocking.
///
/// # Errors
///
/// The lock stayed held, the entry is gone, or the write failed.
pub fn set_harness_entry_enabled(
    dir: &Path,
    scope: HarnessScope,
    kind: RefinementKind,
    id: &str,
    enabled: bool,
) -> anyhow::Result<HarnessEntrySummary> {
    std::fs::create_dir_all(dir)?;
    let _lock = lock_harness_state(dir)?;
    let mut state = load_harness_state(dir, scope);
    let entry = state
        .entries
        .get_mut(&kind)
        .and_then(|entries| entries.get_mut(id))
        .ok_or_else(|| {
            anyhow::anyhow!(
                "No harness entry {}:{}:{id}",
                scope_name(scope),
                kind_name(kind)
            )
        })?;
    entry.set_enabled(enabled);
    entry.updated_at = crate::session::manager::format_iso_now();
    let summary = HarnessEntrySummary {
        scope,
        kind,
        id: id.to_string(),
        title: entry.title.clone(),
        path: entry.path.clone(),
        enabled,
        version: entry.version,
    };
    save_harness_state(dir, &state)?;
    Ok(summary)
}
