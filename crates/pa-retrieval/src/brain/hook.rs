//! The brain's harness prompt hook: pinned memories render first, excluded
//! and superseded ones are withheld (announced by count, so the model knows
//! `brain.search` reaches them), and the synthesized summaries of this
//! project and of all projects render as sections. With no controls, no
//! supersession and no summary the adjustment is empty and the digest is
//! byte-identical to the native one.

use std::collections::BTreeSet;
use std::path::PathBuf;
use std::sync::Arc;

use pa_core::refinement::prompt_hook::{
    HarnessPromptAdjustment,
    HarnessPromptHook,
    HarnessPromptSection,
    WithheldHarnessEntries,
};
use pa_core::refinement::{HarnessScope, HarnessState, RefinementKind};

use super::controls::{BrainState, CachedState, GLOBAL_SCOPE};
use super::project::Project;
use super::supersede::{self, Item};

/// The lead sort key of a pinned entry (lower renders first).
const PINNED_RANK: i64 = -1_000;

/// One session's hook.
pub(crate) struct BrainPromptHook {
    pub(crate) agent_dir: PathBuf,
    pub(crate) session_id: String,
    pub(crate) project: Project,
    pub(crate) state: Arc<CachedState>,
}

impl HarnessPromptHook for BrainPromptHook {
    fn adjust(&self, state: &HarnessState) -> HarnessPromptAdjustment {
        adjustment(
            state,
            &self.state.get(&self.agent_dir),
            &self.session_id,
            &self.project,
        )
    }
}

fn adjustment(
    state: &HarnessState,
    brain: &BrainState,
    session_id: &str,
    project: &Project,
) -> HarnessPromptAdjustment {
    let mut out = HarnessPromptAdjustment::default();
    let memories = &state.entries[&RefinementKind::Memory];
    let keyed: Vec<(&String, String, Option<String>)> = memories
        .iter()
        .map(|(merged_id, entry)| {
            let key_of = |id: &str| match entry.scope {
                Some(HarnessScope::Local) => format!("session:{session_id}:{id}"),
                _ => format!("global:{id}"),
            };
            let declared = entry
                .metadata
                .get("supersededBy")
                .and_then(serde_json::Value::as_str)
                .map(|by| {
                    if by.contains(':') {
                        by.to_string()
                    } else {
                        key_of(by)
                    }
                });
            (merged_id, key_of(&entry.id), declared)
        })
        .collect();

    let mut excluded = BTreeSet::new();
    for (merged_id, key, _) in &keyed {
        if brain.controls.pinned.contains(key) {
            out.entry_rank.insert((*merged_id).clone(), PINNED_RANK);
        }
        if brain.controls.excluded.contains(key) {
            excluded.insert((RefinementKind::Memory, (*merged_id).clone()));
        }
    }

    let items: Vec<Item<'_>> = keyed
        .iter()
        .map(|(merged_id, key, declared)| {
            let entry = &memories[*merged_id];
            Item {
                key,
                name: &entry.id,
                content: &entry.content,
                updated_at: &entry.updated_at,
                declared: declared.as_deref(),
            }
        })
        .collect();
    let superseded = supersede::superseded(&items, &brain.controls.superseded);
    let withheld_superseded: BTreeSet<(RefinementKind, String)> = keyed
        .iter()
        .filter(|(merged_id, key, _)| {
            superseded.contains_key(key)
                && !brain.controls.pinned.contains(key)
                && !excluded.contains(&(RefinementKind::Memory, (*merged_id).clone()))
        })
        .map(|(merged_id, _, _)| (RefinementKind::Memory, (*merged_id).clone()))
        .collect();

    if !excluded.is_empty() {
        out.withheld.push(WithheldHarnessEntries {
            label: "excluded".to_string(),
            note: "excluded with brain.exclude; brain.include restores them".to_string(),
            entries: excluded,
        });
    }
    if !withheld_superseded.is_empty() {
        out.withheld.push(WithheldHarnessEntries {
            label: "superseded".to_string(),
            note: "replaced by newer memories; brain.search(include_superseded=True) finds them"
                .to_string(),
            entries: withheld_superseded,
        });
    }

    let project_key = project.summary_key();
    for (scope, heading) in [
        (
            project_key.as_str(),
            "Synthesized memory, this project (brain.search and brain.get for detail):",
        ),
        (
            GLOBAL_SCOPE,
            "Synthesized memory, all projects (brain.search for detail):",
        ),
    ] {
        if let Some(summary) = brain
            .synthesis
            .scopes
            .get(scope)
            .filter(|summary| !summary.lines.is_empty())
        {
            out.sections.push(HarnessPromptSection {
                heading: heading.to_string(),
                lines: summary.lines.clone(),
            });
        }
    }
    out
}
