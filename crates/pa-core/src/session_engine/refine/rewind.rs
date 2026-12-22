//! Harness refinements a conversation rewind abandons. Rewind restores the
//! files and moves the conversation; this rolls back the session-local
//! refinements the rewound turns made, the way `/refine rollback` does
//! (no model call: each recorded `before` snapshot is restored), and names
//! the ones it leaves in place: global refinements and learned skills or
//! teammates are shared by every session, so a rewind of one session never
//! undoes them.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use pa_types::session::FileEntry;
use serde::Serialize;

use super::{
    REFINEMENT_AUDIT_CUSTOM_TYPE,
    REFINEMENT_NOTICE_CUSTOM_TYPE,
    REFINEMENT_OUTCOME_CUSTOM_TYPE,
};
use crate::refinement::executor::{RefineOptions, RefinementPlan, apply_refinement_plan};
use crate::refinement::{HarnessScope, RefinementResult};

/// The id prefix of a rewind's rollback, followed by the rolled-back
/// refinement's id. The local store's refinement events carry it, so a
/// later rewind past the same turns does not roll the refinement back
/// twice.
pub const REWIND_ROLLBACK_PREFIX: &str = "rewind_";

/// The reason a global refinement stays.
const KEPT_GLOBAL: &str = "global refinements are shared by every session";
/// The reason learned skills and teammates stay.
const KEPT_EXTENSIONS: &str =
    "learned skills and teammates are shared by every session and are not rolled back";

/// What a conversation rewind abandons, and where the session's harness
/// lives.
pub struct RewoundTurns<'a> {
    /// The entries on the abandoned path (the old leaf back to the rewound
    /// prompt).
    pub abandoned: &'a [FileEntry],
    /// Every refinement audit row in the session file, on any branch
    /// ([`super::session_refinement_history`]).
    pub session_history: &'a [RefinementResult],
    /// The rewound prompt's time (Unix ms): a refinement minted at or after
    /// it came from the rewound turns, wherever its rows landed.
    pub since_ms: u64,
    /// The session's local harness store, when it has one.
    pub local_harness_dir: Option<&'a Path>,
    /// The agent directory (the global store, the factory setting).
    pub agent_dir: &'a Path,
}

/// One refinement a rewind rolled back or kept.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RewoundRefinement {
    pub id: String,
    pub summary: String,
    pub scope: HarnessScope,
    /// Rolled back: the harness edits the rollback applied.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub edits: Option<usize>,
    /// Kept: why.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

/// What a rewind did to the harness.
#[derive(Debug, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct HarnessRewind {
    pub rolled_back: Vec<RewoundRefinement>,
    pub kept: Vec<RewoundRefinement>,
    /// The rollbacks as recorded refinements, newest target first: the
    /// host records each as a [`REFINEMENT_AUDIT_CUSTOM_TYPE`] row.
    #[serde(skip)]
    pub rollbacks: Vec<RefinementResult>,
}

/// The Unix ms a `refine_<YYYYMMDDHHMMSSmmm>` id was minted at (UTC,
/// [`crate::refinement::executor::generate_refinement_id`]); `None` for any
/// other id (a kernel event's `refine_0001`, a rollback's id).
fn minted_ms(id: &str) -> Option<u64> {
    let digits = id.strip_prefix("refine_")?;
    if digits.len() != 17 || !digits.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    let field = |range: std::ops::Range<usize>| digits[range].parse::<u32>().ok();
    let date = chrono::NaiveDate::from_ymd_opt(
        i32::try_from(field(0..4)?).ok()?,
        field(4..6)?,
        field(6..8)?,
    )?;
    let time = date.and_hms_milli_opt(
        field(8..10)?,
        field(10..12)?,
        field(12..14)?,
        field(14..17)?,
    )?;
    u64::try_from(time.and_utc().timestamp_millis()).ok()
}

/// The refinement ids the abandoned entries name: the outcome and notice
/// rows' `details.refinementId` and the audit rows' own ids.
fn abandoned_ids(abandoned: &[FileEntry]) -> BTreeSet<String> {
    abandoned
        .iter()
        .filter_map(|entry| match entry {
            FileEntry::CustomMessage { payload, .. }
                if payload.custom_type == REFINEMENT_OUTCOME_CUSTOM_TYPE
                    || payload.custom_type == REFINEMENT_NOTICE_CUSTOM_TYPE =>
            {
                payload.details.as_ref()?.get("refinementId")?.as_str()
            }
            FileEntry::Custom { payload, .. }
                if payload.custom_type == REFINEMENT_AUDIT_CUSTOM_TYPE =>
            {
                payload.data.as_ref()?.get("id")?.as_str()
            }
            _ => None,
        })
        .map(str::to_string)
        .collect()
}

/// The full results of `ids` that neither the session nor the global
/// history holds, from the local-refinement mirror (and its rotated `.1`).
fn mirrored_results(global_harness_dir: &Path, ids: &BTreeSet<&str>) -> Vec<RefinementResult> {
    if ids.is_empty() {
        return Vec::new();
    }
    let current = crate::refinement::get_local_refinement_history_path(global_harness_dir);
    let rotated = crate::refinement::history_log::rotated_history_path(&current);
    [rotated, current]
        .iter()
        .filter_map(|path| std::fs::read_to_string(path).ok())
        .flat_map(|text| {
            text.lines()
                .filter(|line| ids.iter().any(|id| line.contains(id)))
                .filter_map(|line| serde_json::from_str::<RefinementResult>(line).ok())
                .filter(|result| ids.contains(result.id.as_str()))
                .collect::<Vec<_>>()
        })
        .collect()
}

fn kept(result: &RefinementResult, scope: HarnessScope, reason: &str) -> RewoundRefinement {
    RewoundRefinement {
        id: result.id.clone(),
        summary: result.summary.clone(),
        scope,
        edits: None,
        reason: Some(reason.to_string()),
    }
}

/// Roll back the session-local refinements of the rewound turns, newest
/// first, under the local store's lock, and report the ones kept. The
/// rewound turns' refinements are those named on the abandoned path, plus
/// every refinement this session (its audit rows, its local store's
/// events) minted at or after the rewound prompt, so a commit whose rows
/// landed elsewhere is found too. A refinement already rolled back, a
/// rollback itself, and one that applied nothing are left out.
///
/// # Errors
///
/// Returns the local store's lock or write failure; nothing was rolled
/// back then.
pub fn roll_back_rewound_refinements(turns: &RewoundTurns<'_>) -> anyhow::Result<HarnessRewind> {
    let global_harness_dir = crate::refinement::get_global_harness_state_dir(turns.agent_dir);
    let local_state = turns
        .local_harness_dir
        .map(|dir| crate::refinement::load_harness_state(dir, HarnessScope::Local));
    let local_events: Vec<&str> = local_state
        .iter()
        .flat_map(|state| state.refinements.iter().map(|event| event.id.as_str()))
        .collect();
    let mut rolled_back_before: BTreeSet<&str> = local_events
        .iter()
        .filter_map(|id| id.strip_prefix(REWIND_ROLLBACK_PREFIX))
        .collect();
    rolled_back_before.extend(
        turns
            .session_history
            .iter()
            .filter_map(|result| result.rollback_of.as_deref()),
    );
    let since = |id: &str| minted_ms(id).is_some_and(|minted| minted >= turns.since_ms);
    let mut wanted = abandoned_ids(turns.abandoned);
    wanted.extend(
        local_events
            .iter()
            .copied()
            .chain(
                turns
                    .session_history
                    .iter()
                    .map(|result| result.id.as_str()),
            )
            .filter(|id| since(id))
            .map(str::to_string),
    );
    wanted.retain(|id| !rolled_back_before.contains(id.as_str()));
    if wanted.is_empty() {
        return Ok(HarnessRewind::default());
    }

    let mut known: BTreeMap<&str, RefinementResult> = BTreeMap::new();
    let global_history = crate::refinement::load_global_refinement_history(&global_harness_dir);
    for result in global_history.iter().chain(turns.session_history) {
        if wanted.contains(&result.id) {
            known.insert(result.id.as_str(), result.clone());
        }
    }
    let missing: BTreeSet<&str> = wanted
        .iter()
        .map(String::as_str)
        .filter(|id| !known.contains_key(id))
        .collect();
    let mirrored = mirrored_results(&global_harness_dir, &missing);
    for result in &mirrored {
        known.insert(result.id.as_str(), result.clone());
    }

    let mut report = HarnessRewind::default();
    let mut targets = Vec::new();
    for result in known.into_values().rev() {
        if result.rollback_of.is_some() {
            continue;
        }
        let harness_edits = result
            .applied_edits
            .iter()
            .filter(|edit| edit.applied)
            .count();
        let extension_changes =
            !crate::refinement::extension::applied_extension_changes(&result.extensions).is_empty();
        let scope = crate::refinement::infer_refinement_result_scope(&result)
            .unwrap_or(HarnessScope::Local);
        match scope {
            HarnessScope::Global if harness_edits > 0 || extension_changes => {
                report.kept.push(kept(&result, scope, KEPT_GLOBAL));
                continue;
            }
            HarnessScope::Global => continue,
            HarnessScope::Local => {}
        }
        if extension_changes {
            report.kept.push(kept(&result, scope, KEPT_EXTENSIONS));
        }
        if harness_edits == 0 {
            continue;
        }
        if turns.local_harness_dir.is_none() {
            report
                .kept
                .push(kept(&result, scope, super::NO_LOCAL_HARNESS_STORE));
            continue;
        }
        targets.push(result);
    }
    let Some(local_harness_dir) = turns.local_harness_dir.filter(|_| !targets.is_empty()) else {
        return Ok(report);
    };

    let factory_enabled = crate::refinement::factory_enabled(turns.agent_dir);
    let options = RefineOptions {
        global: false,
        instructions: None,
        rollback_id: None,
        package_state: None,
        corrections: Vec::new(),
        agent_dir: None,
    };
    let (rollbacks, written) =
        crate::refinement::update_harness_state(local_harness_dir, HarnessScope::Local, |state| {
            targets
                .iter()
                .map(|target| {
                    let plan = RefinementPlan {
                        proposal: crate::refinement::planner::rollback_proposal(target),
                        id: format!("{REWIND_ROLLBACK_PREFIX}{}", target.id),
                        rollback_of: Some(target.id.clone()),
                        rollback_scope: Some(HarnessScope::Local),
                    };
                    apply_refinement_plan(state, plan, &options, None, factory_enabled)
                })
                .collect::<Vec<_>>()
        })?;
    for (target, mut rollback) in targets.iter().zip(rollbacks) {
        rollback.harness_state_path = written.to_string_lossy().to_string();
        if let Err(error) =
            crate::refinement::append_local_refinement(&global_harness_dir, &rollback)
        {
            tracing::warn!(
                target: "pa_core::refinement",
                %error,
                refinement = %target.id,
                "rewind rollback not mirrored to the local-refinement history"
            );
        }
        let applied = rollback
            .applied_edits
            .iter()
            .filter(|edit| edit.applied)
            .count();
        let failed = rollback
            .applied_edits
            .iter()
            .find_map(|edit| edit.error.clone());
        match (applied, failed) {
            (0, Some(error)) => report.kept.push(kept(
                target,
                HarnessScope::Local,
                &format!("the rollback applied nothing: {error}"),
            )),
            _ => report.rolled_back.push(RewoundRefinement {
                id: target.id.clone(),
                summary: target.summary.clone(),
                scope: HarnessScope::Local,
                edits: Some(applied),
                reason: None,
            }),
        }
        report.rollbacks.push(rollback);
    }
    Ok(report)
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use pa_types::session::{CustomEntry, CustomMessageEntry, EntryBase, FileEntry};
    use serde_json::json;

    use super::*;
    use crate::refinement::executor::RefineOptions as Options;
    use crate::refinement::planner::{RefinementEdit, RefinementProposal};
    use crate::refinement::{HarnessEntry, RefinementAction, RefinementKind};

    fn scratch(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("pa-rewind-{name}-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).expect("scratch dir");
        dir
    }

    fn memory_create(id: &str, content: &str) -> RefinementProposal {
        RefinementProposal {
            summary: format!("remember {id}"),
            rationale: "test".to_string(),
            expected_outcome: "test".to_string(),
            edits: vec![RefinementEdit {
                action: Some(RefinementAction::Create),
                kind: Some(RefinementKind::Memory),
                id: Some(id.to_string()),
                title: Some(id.to_string()),
                content: Some(content.to_string()),
                ..RefinementEdit::default()
            }],
        }
    }

    fn base() -> EntryBase {
        EntryBase {
            id: Some(uuid::Uuid::new_v4().to_string()),
            parent_id: None,
            timestamp: None,
            rest: serde_json::Map::default(),
        }
    }

    /// Apply `proposal` to the store at `dir` as refinement `id`.
    fn commit(
        dir: &Path,
        id: &str,
        scope: HarnessScope,
        proposal: RefinementProposal,
    ) -> RefinementResult {
        let options = Options {
            global: scope == HarnessScope::Global,
            instructions: None,
            rollback_id: None,
            package_state: None,
            corrections: Vec::new(),
            agent_dir: None,
        };
        let (result, _) = crate::refinement::update_harness_state(dir, scope, |state| {
            apply_refinement_plan(
                state,
                RefinementPlan {
                    proposal,
                    id: id.to_string(),
                    rollback_of: None,
                    rollback_scope: Some(scope),
                },
                &options,
                None,
                false,
            )
        })
        .expect("commit");
        assert!(
            result.applied_edits.iter().all(|edit| edit.applied),
            "{result:?}"
        );
        result
    }

    fn memories(dir: &Path, scope: HarnessScope) -> Vec<String> {
        crate::refinement::load_harness_state(dir, scope).entries[&RefinementKind::Memory]
            .values()
            .map(|entry: &HarnessEntry| entry.content.clone())
            .collect()
    }

    fn outcome_row(id: &str) -> FileEntry {
        FileEntry::CustomMessage {
            payload: CustomMessageEntry {
                custom_type: REFINEMENT_OUTCOME_CUSTOM_TYPE.to_string(),
                content: pa_types::ai::UserContent::Text("Refinement complete".to_string()),
                details: Some(json!({ "refinementId": id })),
                display: true,
                rest: serde_json::Map::default(),
            },
            base: base(),
        }
    }

    fn audit_row(result: &RefinementResult) -> FileEntry {
        FileEntry::Custom {
            payload: CustomEntry {
                custom_type: REFINEMENT_AUDIT_CUSTOM_TYPE.to_string(),
                data: Some(serde_json::to_value(result).expect("audit")),
                rest: serde_json::Map::default(),
            },
            base: base(),
        }
    }

    #[test]
    fn refinement_ids_name_their_mint_time() {
        assert_eq!(
            minted_ms("refine_20261201083921146"),
            Some(1_796_114_361_146)
        );
        assert_eq!(minted_ms("refine_0001"), None);
        assert_eq!(minted_ms("rewind_refine_20261201083921146"), None);
    }

    /// A local refinement made after the rewound prompt is rolled back (the
    /// one made before stays), and a global one made in the rewound turns is
    /// reported as kept; a second rewind past the same turns does nothing.
    #[test]
    fn a_rewind_rolls_back_the_local_refinements_after_the_prompt_and_keeps_the_global_ones() {
        let agent_dir = scratch("agent");
        let local = scratch("local");
        let global = crate::refinement::get_global_harness_state_dir(&agent_dir);
        let earlier = commit(
            &local,
            "refine_20261201080000000",
            HarnessScope::Local,
            memory_create("m-old", "before the prompt"),
        );
        let rewound = commit(
            &local,
            "refine_20261201090000000",
            HarnessScope::Local,
            memory_create("m-new", "from the rewound turn"),
        );
        let shared = commit(
            &global,
            "refine_20261201090000500",
            HarnessScope::Global,
            memory_create("g-new", "global lesson"),
        );
        // What the commit records: the global history, the local mirror.
        crate::refinement::append_global_refinement(&global, &shared).expect("global history");
        crate::refinement::append_local_refinement(&global, &rewound).expect("local mirror");
        let since_ms = minted_ms("refine_20261201085959000").expect("prompt time");
        // Only the earlier refinement's audit row is in the file (the rewound
        // one's rows landed elsewhere); the global one is named on the path.
        let session_history = vec![earlier];
        let abandoned = [outcome_row(&shared.id), audit_row(&shared)];

        let turns = RewoundTurns {
            abandoned: &abandoned,
            session_history: &session_history,
            since_ms,
            local_harness_dir: Some(&local),
            agent_dir: &agent_dir,
        };
        let report = roll_back_rewound_refinements(&turns).expect("rewind");

        assert_eq!(
            report
                .rolled_back
                .iter()
                .map(|r| r.id.as_str())
                .collect::<Vec<_>>(),
            vec![rewound.id.as_str()],
            "{report:?}"
        );
        assert_eq!(report.rolled_back[0].edits, Some(1));
        assert_eq!(
            report
                .kept
                .iter()
                .map(|k| (k.id.as_str(), k.scope))
                .collect::<Vec<_>>(),
            vec![(shared.id.as_str(), HarnessScope::Global)]
        );
        assert_eq!(
            memories(&local, HarnessScope::Local),
            vec!["before the prompt".to_string()]
        );
        assert_eq!(
            memories(&global, HarnessScope::Global),
            vec!["global lesson".to_string()]
        );
        assert_eq!(
            report.rollbacks[0].rollback_of.as_deref(),
            Some(rewound.id.as_str())
        );

        let again = roll_back_rewound_refinements(&turns).expect("second rewind");
        assert!(again.rolled_back.is_empty(), "{again:?}");
        assert_eq!(
            memories(&local, HarnessScope::Local),
            vec!["before the prompt".to_string()]
        );
        let _ = std::fs::remove_dir_all(&agent_dir);
        let _ = std::fs::remove_dir_all(&local);
    }
}
