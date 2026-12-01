//! Server-side fingerprint linking: when the refiner cites a recurring
//! failure's fingerprint id (`failure:<id>` or the bare id) in an edit's
//! text but leaves it out of the edit's `targetsFingerprints`, attach it.
//!
//! Only an explicit citation counts. Exception-class and shared-word matches
//! were dropped: they tied single memories to hundreds of unrelated failures
//! (one entry claimed 773), and every claimed failure was hidden from the
//! refiner as "already targeted" (`already_targeted_fingerprints`), so the
//! most frequent repeats were never shown to it.

use std::collections::BTreeSet;

use serde_json::Value;

use super::HarnessState;
use super::planner::{RefinementEdit, RefinementProposal};

/// Attach to each edit the recurring-failure fingerprints its text cites by
/// id. Returns the number attached across all edits.
pub fn attach_server_side_fingerprints(
    proposal: &mut RefinementProposal,
    state: &HarnessState,
) -> usize {
    let failure_ids = failure_ids(state);
    if failure_ids.is_empty() {
        return 0;
    }
    proposal
        .edits
        .iter_mut()
        .map(|edit| attach_matches_for_edit(edit, &failure_ids))
        .sum()
}

/// The fingerprint ids in the ledger (`state.extensions.failures.failures`;
/// parsed from JSON because `pa-ledger` depends on `pa-core`).
fn failure_ids(state: &HarnessState) -> Vec<String> {
    state
        .extensions
        .get("failures")
        .and_then(|failures| failures.get("failures"))
        .and_then(Value::as_object)
        .map(|records| {
            records
                .values()
                .filter_map(|record| record.get("fingerprint")?.get("id")?.as_str())
                .filter(|id| !id.is_empty())
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default()
}

fn edit_text(edit: &RefinementEdit) -> String {
    let mut parts: Vec<&str> = Vec::new();
    if let Some(title) = edit.title.as_deref() {
        parts.push(title);
    }
    if let Some(content) = edit.content.as_deref() {
        parts.push(content);
    }
    parts.join("\n")
}

fn attach_matches_for_edit(edit: &mut RefinementEdit, failure_ids: &[String]) -> usize {
    let text = edit_text(edit);
    if text.trim().is_empty() {
        return 0;
    }
    let lower_text = text.to_ascii_lowercase();
    // Build a set of fingerprints already on this edit, so the matcher never
    // claims a duplicate attachment.
    let existing: BTreeSet<String> = edit
        .targets_fingerprints
        .as_ref()
        .map(|list| list.iter().cloned().collect())
        .unwrap_or_default();
    let mut matched: BTreeSet<String> = BTreeSet::new();
    for id in failure_ids {
        if existing.contains(id) || matched.contains(id) {
            continue;
        }
        // The fingerprint id is a hash slice, so a verbatim match cannot be
        // a false positive.
        if lower_text.contains(&id.to_ascii_lowercase()) {
            matched.insert(id.clone());
        }
    }
    if matched.is_empty() {
        return 0;
    }
    let edit_id = edit.id.as_deref().unwrap_or("<new>");
    let edit_kind = edit
        .kind
        .map(|value| match value {
            super::RefinementKind::Prompt => "prompt",
            super::RefinementKind::Memory => "memory",
            super::RefinementKind::Skill => "skill",
            super::RefinementKind::Subagent => "subagent",
            super::RefinementKind::Factory => "factory",
        })
        .unwrap_or("unknown");
    let fingerprints_joined = matched.iter().cloned().collect::<Vec<_>>().join(",");
    let attached_count = matched.len();
    tracing::info!(
        target: "pa_core::refinement::fingerprint_matcher",
        edit_id = %edit_id,
        edit_kind = %edit_kind,
        attached = attached_count,
        fingerprints = %fingerprints_joined,
        "server-side matcher attached fingerprints to edit",
    );
    let mut list = edit.targets_fingerprints.clone().unwrap_or_default();
    let count = matched.len();
    for fp in matched {
        list.push(fp);
    }
    edit.targets_fingerprints = Some(list);
    count
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::refinement::empty_harness_state;

    const ID: &str = "a1b2c3d4e5f60718";

    fn state() -> HarnessState {
        let mut state = empty_harness_state();
        state.extensions.insert(
            "failures".to_string(),
            json!({ "failures": { ID: {
                "fingerprint": { "id": ID, "exceptionClass": "ModuleNotFoundError", "source": "ipython" },
                "excerpt": "ModuleNotFoundError: No module named paramiko while importing the ssh client helper",
                "count": 9,
            } } }),
        );
        state
    }

    fn proposal(content: &str) -> RefinementProposal {
        RefinementProposal {
            edits: vec![RefinementEdit {
                id: Some("note".to_string()),
                title: Some("A note".to_string()),
                content: Some(content.to_string()),
                ..RefinementEdit::default()
            }],
            ..RefinementProposal::default()
        }
    }

    #[test]
    fn an_edit_that_cites_the_id_is_linked() {
        let mut cited = proposal(&format!("Prevents failure:{ID}: install paramiko first."));
        assert_eq!(attach_server_side_fingerprints(&mut cited, &state()), 1);
        assert_eq!(
            cited.edits[0].targets_fingerprints,
            Some(vec![ID.to_string()])
        );
    }

    #[test]
    fn shared_words_or_the_exception_class_do_not_link() {
        let mut related = proposal(
            "ModuleNotFoundError when importing the ssh client helper: the module paramiko is missing.",
        );
        assert_eq!(attach_server_side_fingerprints(&mut related, &state()), 0);
        assert_eq!(related.edits[0].targets_fingerprints, None);
    }
}
