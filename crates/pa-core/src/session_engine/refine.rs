//! Session-level /refine: message builders, history merge, and the
//! plan -> re-read -> apply -> persist flow.

use std::path::{Path, PathBuf};

use pa_types::ai::{UserContent, UserMessage};
use pa_types::session::{AgentMessage, CustomMessage, FileEntry};
use pa_types::sync::MutexExt;
use serde_json::json;

use super::AgentSession;
use crate::refinement::executor::{
    AutoRefineReview,
    AutoRefineReviewContext,
    RefineOptions as CoreRefineOptions,
    RefinementPlan,
    apply_refinement_plan,
    plan_refinement,
    review_auto_refine,
};
use crate::refinement::{
    HarnessScope,
    RefinementResult,
    format_refinement_notice_body,
    load_global_refinement_history,
    load_harness_state,
    merge_harness_states,
};
use crate::session::manager::SessionManager;

mod per_turn;
mod rewind;
mod run;

pub use per_turn::{PerTurnReviewOutcome, PerTurnRunOutcome, PerTurnSkipReason};
pub use rewind::{
    HarnessRewind,
    REWIND_ROLLBACK_PREFIX,
    RewoundRefinement,
    RewoundTurns,
    roll_back_rewound_refinements,
};
pub(crate) use run::{RefinementAdmission, RefinementFlightGuard, RefinementRuntime};
pub use run::{execute_refinement, execute_refinement_gated};

pub const REFINEMENT_AUDIT_CUSTOM_TYPE: &str = "prime-agent.refinement";
pub const REFINEMENT_OUTCOME_CUSTOM_TYPE: &str = "refinement_outcome";
/// Model-facing notice custom type (display=false).
pub const REFINEMENT_NOTICE_CUSTOM_TYPE: &str = "refinement_notice";
/// Review-declined-this-turn custom type: the per-turn memory reviewer
/// chose `should_refine=false`, so no proposal fired. The row carries the
/// rationale tail so the decliner's judgment is auditable (the
/// "decline-visibility gap" in `project_trust_loop_fix.md` — without it,
/// ~90% of turns leave no trace and the loop looks dead).
pub const REFINEMENT_DECLINE_CUSTOM_TYPE: &str = "refinement_decline";

pub const AUTO_REFINE_COMPACT_REASON: &str = "compact";
/// The per-turn memory-extraction trigger reason, carried on every proposal
/// the per-turn cadence fires. Distinct from `AUTO_REFINE_COMPACT_REASON` so
/// the harness history can tell which path admitted an entry, and so RAVO's
/// referee can read the trigger when framing its reasoning. Matches Claude
/// Code's `[extractMemories]` log prefix in intent.
pub const AUTO_REFINE_PER_TURN_REASON: &str = "per_turn";

/// Read the failure ledger off `state.extensions.failures` as raw JSON
/// (`pa-ledger` depends on `pa-core`, not the other way around, so the
/// probe plumbing cannot call the ledger crate's parser directly; it
/// reads the on-disk shape by hand). Each failure record has
/// `lastSeenAt` and `count` at the top level, which is everything the
/// probe needs.
fn run_recurrence_probe(
    state: &crate::refinement::HarnessState,
) -> Vec<crate::refinement::recurrence::RecurrenceHit> {
    let Some(failures) = state
        .extensions
        .get("failures")
        .and_then(serde_json::Value::as_object)
        .and_then(|map| map.get("failures"))
        .and_then(serde_json::Value::as_object)
    else {
        return Vec::new();
    };
    let owned: std::collections::HashMap<String, crate::refinement::recurrence::FingerprintState> =
        failures
            .iter()
            .filter_map(|(id, raw)| {
                let record = raw.as_object()?;
                let last_seen_at = record
                    .get("lastSeenAt")
                    .and_then(serde_json::Value::as_str)?;
                let count = record
                    .get("count")
                    .and_then(serde_json::Value::as_u64)
                    .unwrap_or(0);
                Some((
                    id.clone(),
                    crate::refinement::recurrence::FingerprintState {
                        last_seen_at: last_seen_at.to_string(),
                        count,
                    },
                ))
            })
            .collect();
    if owned.is_empty() {
        return Vec::new();
    }
    let observations: crate::refinement::recurrence::FingerprintObservations<'_> = owned
        .iter()
        .map(|(id, state)| (id.as_str(), state.clone()))
        .collect();
    crate::refinement::recurrence::probe_recurrence(state, &observations)
}

/// Record the probe result on the harness state's `pending_reverts`
/// extension when the recurrence-revert flag is on. The plans are
/// deterministic (grouped by the originating refinement result, sorted),
/// so persisting them here lets the next refinement boundary pick them up
/// and apply them if the `revert_apply` flag is on. Pure read-only when
/// no plans result.
fn record_recurrence_revert_plans(
    merged_state: &crate::refinement::HarnessState,
    hits: &[crate::refinement::recurrence::RecurrenceHit],
    history: &[crate::refinement::RefinementResult],
    reason: &str,
) -> Vec<crate::refinement::recurrence::RecurrenceRevertPlan> {
    let plans = crate::refinement::recurrence::plan_recurrence_reverts(hits, history);
    for plan in &plans {
        tracing::info!(
            target: "pa_core::refinement::recurrence",
            reason,
            refinement = %plan.refinement_result_id,
            hits = plan.motivating_hits.len(),
            rationale = %plan.proposal.rationale,
            "recurrence revert plan",
        );
    }
    // The `merged_state` is a read-only merge used for review context, so
    // `pending_reverts` only reaches durable state when the caller (apply
    // path) writes it. Return the plans so the caller can use them.
    let _ = merged_state;
    plans
}

/// Key on `HarnessState.extensions` that carries recurrence-revert plans
/// the probe prepared and the next apply boundary should execute. Shape:
/// `{"plans": [{"refinement_result_id": "...", "proposal": {...}}, ...]}`.
pub const PENDING_REVERTS_KEY: &str = "pending_reverts";

/// Append each new plan to `state.extensions[PENDING_REVERTS_KEY]`
/// (initialising when absent), deduplicating by
/// `refinement_result_id`: a probe re-firing on the same recurrence does
/// not double-queue the same revert. Reverts stay queued until an apply
/// boundary consumes them in [`drain_pending_reverts`].
pub fn stage_pending_reverts(
    state: &mut crate::refinement::HarnessState,
    plans: &[crate::refinement::recurrence::RecurrenceRevertPlan],
) {
    if plans.is_empty() {
        return;
    }
    let existing = state
        .extensions
        .get(PENDING_REVERTS_KEY)
        .and_then(|value| value.get("plans"))
        .and_then(serde_json::Value::as_array)
        .cloned()
        .unwrap_or_default();
    let mut seen: std::collections::BTreeSet<String> = existing
        .iter()
        .filter_map(|entry| {
            entry
                .get("refinement_result_id")
                .and_then(serde_json::Value::as_str)
                .map(str::to_string)
        })
        .collect();
    let mut merged = existing;
    for plan in plans {
        if seen.insert(plan.refinement_result_id.clone()) {
            let entry = json!({
                "refinement_result_id": plan.refinement_result_id,
                "rationale": plan.proposal.rationale,
                "summary": plan.proposal.summary,
                "motivating_fingerprints": plan
                    .motivating_hits
                    .iter()
                    .map(|hit| hit.fingerprint_id.clone())
                    .collect::<Vec<_>>(),
            });
            merged.push(entry);
        }
    }
    state
        .extensions
        .insert(PENDING_REVERTS_KEY.to_string(), json!({ "plans": merged }));
}

/// Consume `state.extensions[PENDING_REVERTS_KEY]`, returning the ids of
/// originating refinement results to revert. Clears the extension so a
/// crash mid-apply doesn't re-run the same reverts.
pub fn drain_pending_reverts(state: &mut crate::refinement::HarnessState) -> Vec<String> {
    let Some(value) = state.extensions.remove(PENDING_REVERTS_KEY) else {
        return Vec::new();
    };
    let Some(plans) = value.get("plans").and_then(serde_json::Value::as_array) else {
        return Vec::new();
    };
    plans
        .iter()
        .filter_map(|entry| {
            entry
                .get("refinement_result_id")
                .and_then(serde_json::Value::as_str)
                .map(str::to_string)
        })
        .collect()
}

/// Apply every plan the probe staged on `state` via
/// [`crate::refinement::planner::rollback_proposal`]. The caller holds the
/// store lock and will persist `state` once this returns. Draining happens
/// up-front so a partial failure still removes processed ids; the applied
/// reverts are logged under `pa_core::refinement::recurrence`.
fn apply_staged_recurrence_reverts(
    state: &mut crate::refinement::HarnessState,
    global_harness_dir: &Path,
    factory_enabled: bool,
    package_state: Option<std::sync::Arc<crate::refinement::HarnessState>>,
) {
    let ids = drain_pending_reverts(state);
    if ids.is_empty() {
        return;
    }
    // Build the history the planner expects: local + global merged exactly
    // as the review path does.
    let history = load_global_refinement_history(global_harness_dir);
    let options = CoreRefineOptions {
        global: false,
        instructions: None,
        rollback_id: None,
        package_state,
        corrections: Vec::new(),
        agent_dir: None,
    };
    for id in &ids {
        let Some(target) = history.iter().find(|item| &item.id == id).cloned() else {
            tracing::warn!(
                target: "pa_core::refinement::recurrence",
                refinement = %id,
                "pending recurrence revert refers to a missing refinement result; dropped",
            );
            continue;
        };
        let proposal = crate::refinement::planner::rollback_proposal(&target);
        let scope = crate::refinement::infer_refinement_result_scope(&target)
            .unwrap_or(HarnessScope::Local);
        let plan = RefinementPlan {
            proposal,
            id: format!("revert_{id}"),
            rollback_of: Some(id.clone()),
            rollback_scope: Some(scope),
        };
        let result = apply_refinement_plan(state, plan, &options, None, factory_enabled);
        let applied = result
            .applied_edits
            .iter()
            .filter(|edit| edit.applied)
            .count();
        tracing::info!(
            target: "pa_core::refinement::recurrence",
            refinement = %id,
            applied,
            "applied staged recurrence revert",
        );
    }
}

/// The resolved auto-refine gates: the settings block with the product
/// defaults and clamps applied.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AutoRefineGates {
    /// The master gate for both automatic triggers (compaction and per
    /// turn).
    pub enabled: bool,
    /// The compaction trigger's own gate.
    pub compact: bool,
    /// The minimum time between two automatic reviews, shared by the
    /// compaction and per-turn triggers.
    pub cooldown_ms: u64,
}

impl Default for AutoRefineGates {
    fn default() -> Self {
        Self {
            enabled: true,
            compact: true,
            cooldown_ms: 20 * 60 * 1000,
        }
    }
}

impl AutoRefineGates {
    /// The `autoRefine` settings block over the defaults.
    #[must_use]
    pub fn from_settings(raw: Option<&crate::settings::AutoRefineSettings>) -> Self {
        let Some(raw) = raw else {
            return Self::default();
        };
        let defaults = Self::default();
        Self {
            enabled: raw.enabled.unwrap_or(defaults.enabled),
            compact: raw.compact.unwrap_or(defaults.compact),
            cooldown_ms: raw.cooldown_ms.unwrap_or(defaults.cooldown_ms),
        }
    }
}

/// The instructions a natively approved review carries into the run.
#[must_use]
pub fn auto_refine_instructions(reason: &str, review: &AutoRefineReview) -> String {
    crate::refinement::executor::native_auto_refine_instructions(reason, review)
}

/// Who triggered a refinement.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RefinementSource {
    Auto,
    User,
    SelfRefine,
}

impl RefinementSource {
    /// The TS source label (`auto`, `user`, `self`).
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            RefinementSource::Auto => "auto",
            RefinementSource::User => "user",
            RefinementSource::SelfRefine => "self",
        }
    }
}

/// One committed refinement: the result, the entries the commit appended
/// to the engine session, and the live-context rows built from them.
#[derive(Debug)]
pub struct CommittedRefinement {
    pub result: RefinementResult,
    /// The TUI outcome row, then the model-facing notice only when
    /// something besides status-note updates applied.
    pub rows: Vec<CustomMessage>,
    /// Every entry the commit appended, in order: the
    /// [`REFINEMENT_AUDIT_CUSTOM_TYPE`] audit entry, then `rows`' entries.
    /// A host whose engine session does not persist (the daemon worker
    /// owns the session file) writes these, ids and timestamps kept.
    pub entries: Vec<FileEntry>,
}

/// A per-turn review that declined: the reviewer's rationale and the
/// [`REFINEMENT_DECLINE_CUSTOM_TYPE`] row appended to the engine session.
#[derive(Debug)]
pub struct DeclinedRefinement {
    pub rationale: String,
    /// The decline row, for display.
    pub rows: Vec<CustomMessage>,
    /// The decline row's entry, as appended (see
    /// [`CommittedRefinement::entries`]).
    pub entries: Vec<FileEntry>,
}

pub(crate) fn now_millis() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_millis() as u64)
        .unwrap_or_default()
}

#[must_use]
pub fn create_refinement_outcome_message(result: &RefinementResult) -> CustomMessage {
    let mut details = json!({
        "refinementId": result.id,
        "summary": result.summary,
        "scope": result.scope.unwrap_or(HarnessScope::Local),
        "edits": result.applied_edits,
    });
    if let (Some(rollback), Some(map)) = (result.rollback_of.clone(), details.as_object_mut()) {
        map.insert("rollbackOf".to_string(), json!(rollback));
    }
    CustomMessage {
        custom_type: REFINEMENT_OUTCOME_CUSTOM_TYPE.to_string(),
        content: UserContent::Text(format!("Refinement complete: {}", result.summary)),
        display: true,
        details: Some(details),
        timestamp: now_millis(),
        rest: serde_json::Map::default(),
    }
}

/// How much of the reviewer's rationale to show in a decline row's
/// display content. The full rationale is kept in `details.rationale`;
/// the display tail stays short so a per-turn cadence does not swamp
/// the chat scrollback.
pub const REFINEMENT_DECLINE_DISPLAY_CLIP: usize = 240;

/// Review-declined row. The per-turn round appends it on a decline
/// (`refine::per_turn`) so the reviewer's judgment is visible in the
/// transcript and auditable via `grep refinement_decline` on the session
/// JSONL; it never reaches the model (`convert_to_llm`).
///
/// `rationale` is the reviewer's own `rationale` field; `reason` is the
/// trigger reason ([`AUTO_REFINE_COMPACT_REASON`] or
/// [`AUTO_REFINE_PER_TURN_REASON`]).
#[must_use]
pub fn create_refinement_decline_message(rationale: &str, reason: &str) -> CustomMessage {
    let trimmed = rationale.trim();
    let tail = clip_decline_display(trimmed);
    let display_body = if tail.is_empty() {
        format!("Refinement declined ({reason})")
    } else {
        format!("Refinement declined ({reason}): {tail}")
    };
    CustomMessage {
        custom_type: REFINEMENT_DECLINE_CUSTOM_TYPE.to_string(),
        content: UserContent::Text(display_body),
        display: true,
        details: Some(json!({
            "reason": reason,
            "rationale": trimmed,
        })),
        timestamp: now_millis(),
        rest: serde_json::Map::default(),
    }
}

/// Grapheme-ish clip of the rationale for the decline row's display
/// line. Keeps the first line only (reviewers sometimes return multi-line
/// rationales) and caps the length at
/// [`REFINEMENT_DECLINE_DISPLAY_CLIP`] chars, trailing `…` on overflow.
fn clip_decline_display(rationale: &str) -> String {
    let first_line = rationale.lines().next().unwrap_or("").trim();
    if first_line.chars().count() <= REFINEMENT_DECLINE_DISPLAY_CLIP {
        return first_line.to_string();
    }
    let truncated: String = first_line
        .chars()
        .take(REFINEMENT_DECLINE_DISPLAY_CLIP)
        .collect();
    format!("{truncated}…")
}

/// Whether a committed `result` gets a model-facing notice: something
/// besides status-note updates applied (an entry, a status note's first
/// write, or an extension's change). A status note is session state the
/// model already sees in the harness digest, so a notice per rewrite is
/// noise.
#[must_use]
pub fn refinement_notice_due(result: &RefinementResult) -> bool {
    result.applied_edits.iter().any(|edit| {
        edit.applied
            && !(edit.action == crate::refinement::RefinementAction::Update
                && edit
                    .after
                    .as_ref()
                    .is_some_and(|after| after.lane.is_status()))
    }) || !crate::refinement::extension::applied_extension_changes(&result.extensions).is_empty()
}

/// Model-facing notice (display=false).
#[must_use]
pub fn create_refinement_notice_message(
    result: &RefinementResult,
    source: RefinementSource,
) -> CustomMessage {
    let mut details = json!({
        "refinementId": result.id,
        "summary": result.summary,
        "scope": result.scope.unwrap_or(HarnessScope::Local),
        "edits": result.applied_edits,
        "source": source.as_str(),
    });
    if let (Some(rollback), Some(map)) = (result.rollback_of.clone(), details.as_object_mut()) {
        map.insert("rollbackOf".to_string(), json!(rollback));
    }
    CustomMessage {
        custom_type: REFINEMENT_NOTICE_CUSTOM_TYPE.to_string(),
        content: UserContent::Text(format!(
            "[{}-refinement]\n\n{}",
            source.as_str(),
            format_refinement_notice_body(result)
        )),
        display: false,
        details: Some(details),
        timestamp: now_millis(),
        rest: serde_json::Map::default(),
    }
}

/// The entries a round just appended, in `ids` order, selected BY ID so
/// interleaved runs never select each other's rows. They were appended
/// last, so the search runs from the end.
pub(crate) fn appended_entries_by_ids(entries: &[FileEntry], ids: &[String]) -> Vec<FileEntry> {
    ids.iter()
        .filter_map(|id| {
            entries
                .iter()
                .rev()
                .find(|entry| entry.id() == Some(id.as_str()))
                .cloned()
        })
        .collect()
}

/// The live-context rows among `entries` (custom messages; the audit
/// entry is not one).
pub(crate) fn custom_message_rows(entries: &[FileEntry]) -> Vec<CustomMessage> {
    entries
        .iter()
        .filter_map(|entry| match entry {
            FileEntry::CustomMessage { payload, .. } => {
                Some(crate::session::create_custom_message(payload, entry))
            }
            _ => None,
        })
        .collect()
}

/// Refinement history recorded in this session's JSONL entries.
#[must_use]
pub fn session_refinement_history(entries: &[FileEntry]) -> Vec<RefinementResult> {
    entries
        .iter()
        .filter_map(|entry| match entry {
            FileEntry::Custom { payload, .. }
                if payload.custom_type == REFINEMENT_AUDIT_CUSTOM_TYPE =>
            {
                payload
                    .data
                    .as_ref()
                    .and_then(|data| serde_json::from_value::<RefinementResult>(data.clone()).ok())
            }
            _ => None,
        })
        .collect()
}

/// Merged cross-session + in-session refinement history.
#[must_use]
pub fn load_refinement_history(
    session: &SessionManager,
    global_harness_dir: &Path,
) -> Vec<RefinementResult> {
    let global = load_global_refinement_history(global_harness_dir);
    let session_entries = session.refinement_history();
    crate::refinement::merge_refinement_history(&global, &session_entries)
}

/// The session's local harness state directory: `<session artifact dir>/harness`, the store
/// the kernel's `rlm.harness` and the harness digest read (`RLM_HARNESS_STATE_DIR`). A daemon
/// worker's engine session is in memory (the worker owns the durable file), so its artifact dir
/// is the one its conversation log implies, as the engine wires it. `None` for a session with
/// neither: the session dir is shared by every session saved there, so it is never a local store.
#[must_use]
pub fn local_harness_state_dir(session: &SessionManager) -> Option<PathBuf> {
    let artifact_dir = session.get_session_artifact_dir().or_else(|| {
        crate::features::session_transcript_path(session.get_session_id())
            .as_deref()
            .and_then(super::harness_digest::session_artifact_dir_for_log)
    });
    crate::refinement::get_local_harness_state_dir(artifact_dir.as_deref())
}

/// The refusal of a local harness write in a session with no local store.
pub(crate) const NO_LOCAL_HARNESS_STORE: &str = "This session has no local harness store (no session artifact directory); use global refinement instead.";

/// Strip display-only `local:`/`global:`/`package:` prefixes from edit ids.
fn strip_display_prefixes(plan: RefinementPlan) -> RefinementPlan {
    let mut plan = plan;
    for edit in &mut plan.proposal.edits {
        if let Some(id) = &edit.id
            && let Some(stripped) = id
                .strip_prefix("local:")
                .or_else(|| id.strip_prefix("global:"))
                .or_else(|| id.strip_prefix("package:"))
        {
            edit.id = Some(stripped.to_string());
        }
    }
    plan
}

/// The transcript feeding the refinement planner: the conversation messages
/// plus the in-session refinement history (no owned copy of every entry).
pub struct RefinementTranscript<'a> {
    pub messages: &'a [AgentMessage],
    pub refinement_history: &'a [crate::refinement::RefinementResult],
}

/// `/refine` request options (session layer).
#[derive(Debug, Default, Clone)]
pub struct RefineOptions {
    pub global: bool,
    pub instructions: Option<String>,
    pub rollback_id: Option<String>,
    /// Why a feature requested this refine, for the session's gate.
    pub trigger: Option<super::turn_boundary::RefineTrigger>,
    /// A plan approved through `refine.preview` (upstream #899): applied
    /// as previewed instead of re-planning; its scope wins over `global`.
    pub pinned_plan: Option<PreviewedRefinement>,
    /// The session's read-only package overlay (upstream #2298): planning
    /// sees it below the editable entries, the apply refuses to mutate it.
    pub package_state: Option<std::sync::Arc<crate::refinement::HarnessState>>,
}

/// A planned refinement held for approval (`refine.preview`, upstream
/// #899): the proposal exactly as previewed plus the target store's state
/// at planning time, so an apply onto a store that changed since the
/// preview is rejected instead of clobbering it.
#[derive(Debug, Clone, PartialEq)]
pub struct PreviewedRefinement {
    pub plan_id: String,
    pub global: bool,
    pub instructions: Option<String>,
    pub proposal: crate::refinement::planner::RefinementProposal,
    pub baseline_state: crate::refinement::HarnessState,
}

impl PreviewedRefinement {
    /// The kernel-facing payload (`refine.preview`'s reply): snake-cased,
    /// one row per proposed edit.
    #[must_use]
    pub fn to_payload(&self) -> serde_json::Value {
        let edits: Vec<serde_json::Value> = self
            .proposal
            .edits
            .iter()
            .map(|edit| {
                json!({
                    "action": edit.action,
                    "kind": edit.kind,
                    "id": edit.id,
                    "title": edit.title,
                    "content": edit.content,
                    "reason": edit.reason,
                })
            })
            .collect();
        json!({
            "plan_id": self.plan_id,
            "summary": self.proposal.summary,
            "rationale": self.proposal.rationale,
            "expected_outcome": self.proposal.expected_outcome,
            "scope": if self.global { "global" } else { "local" },
            "edits": edits,
        })
    }
}

/// Plan a refinement without applying it (`refine.preview`): the same
/// planning pass, planning state, and history a `/refine` run uses; nothing
/// is written. The returned plan applies later through
/// [`RefineOptions::pinned_plan`].
///
/// # Errors
///
/// Returns the planning errors of [`execute_refinement`] (a local preview
/// without a session directory, a failed or unparseable planning call).
pub async fn preview_refinement(
    session: RefinementSessionDirs,
    transcript: RefinementTranscript<'_>,
    global_harness_dir: &Path,
    model: &pa_types::ai::Model,
    global: bool,
    instructions: Option<String>,
    refine_call: crate::refinement::executor::RefinerFn,
) -> anyhow::Result<PreviewedRefinement> {
    let options = RefineOptions {
        global,
        instructions: instructions.clone(),
        package_state: session.package_state.clone(),
        ..RefineOptions::default()
    };
    let inputs = refine_planning_inputs(
        &session,
        transcript.refinement_history,
        global_harness_dir,
        &options,
    )?;
    let core_options = CoreRefineOptions {
        global,
        instructions: instructions.clone(),
        rollback_id: None,
        package_state: options.package_state.clone(),
        corrections: Vec::new(),
        agent_dir: session.agent_dir.clone(),
    };
    let plan = strip_display_prefixes(
        plan_refinement(
            transcript.messages,
            &inputs.planning_state,
            &inputs.history,
            model,
            &core_options,
            refine_call,
        )
        .await?,
    );
    Ok(PreviewedRefinement {
        plan_id: plan.id,
        global,
        instructions,
        proposal: plan.proposal,
        baseline_state: inputs.baseline_state,
    })
}

/// The session directory facts a refinement plans with, read once so the
/// (slow) planning pass never holds the session lock.
#[derive(Debug, Clone)]
pub struct RefinementSessionDirs {
    /// `None` for a session with no artifact dir: a local refinement is refused.
    pub local_harness_dir: Option<PathBuf>,
    /// The session's read-only package overlay (upstream #2298) a preview
    /// plans against.
    pub package_state: Option<std::sync::Arc<crate::refinement::HarnessState>>,
    /// The session's agent directory, for the refiner's extension guidance.
    pub agent_dir: Option<PathBuf>,
}

impl RefinementSessionDirs {
    #[must_use]
    pub fn of(session: &SessionManager) -> Self {
        Self {
            local_harness_dir: local_harness_state_dir(session),
            package_state: None,
            agent_dir: None,
        }
    }
}

/// The planning inputs one refinement reads before its (slow) planning
/// pass: the planning state, the merged history, and the target store's
/// baseline.
struct RefinePlanningInputs {
    planning_state: crate::refinement::HarnessState,
    history: Vec<RefinementResult>,
    baseline_state: crate::refinement::HarnessState,
}

fn refine_planning_inputs(
    session: &RefinementSessionDirs,
    refinement_history: &[RefinementResult],
    global_harness_dir: &Path,
    options: &RefineOptions,
) -> anyhow::Result<RefinePlanningInputs> {
    let local_harness_dir = session.local_harness_dir.as_deref();
    let requested_scope = if options.global {
        HarnessScope::Global
    } else {
        HarnessScope::Local
    };
    // A local refinement needs the session's own store under its artifact dir
    // (a daemon worker's in-memory session has the one its conversation log
    // implies); a rollback's scope is read from its history entry below.
    if options.rollback_id.is_none()
        && requested_scope == HarnessScope::Local
        && local_harness_dir.is_none()
    {
        anyhow::bail!(NO_LOCAL_HARNESS_STORE);
    }
    // Planning state: global, or merged global+local for local refinements.
    let global_state = load_harness_state(global_harness_dir, HarnessScope::Global);
    let mut planning_state = if requested_scope == HarnessScope::Global {
        global_state
    } else {
        let local_state = local_harness_dir.map(|dir| load_harness_state(dir, HarnessScope::Local));
        merge_harness_states(&global_state, local_state.as_ref())
    };
    // Read-only package overlays plan as context below the editable entries.
    if let Some(package) = &options.package_state {
        crate::refinement::package_harness::overlay_package_harness(&mut planning_state, package);
    }
    let global = load_global_refinement_history(global_harness_dir);
    let history = crate::refinement::merge_refinement_history(&global, refinement_history);
    // Baseline captured before the (slow) LLM pass, so concurrent kernel
    // writes are rejected instead of clobbered.
    let baseline_scope = options
        .rollback_id
        .as_ref()
        .and_then(|id| history.iter().find(|item| &item.id == id))
        .and_then(crate::refinement::infer_refinement_result_scope)
        .unwrap_or(requested_scope);
    let baseline_dir = match baseline_scope {
        HarnessScope::Global => global_harness_dir,
        HarnessScope::Local => {
            local_harness_dir.ok_or_else(|| anyhow::anyhow!(NO_LOCAL_HARNESS_STORE))?
        }
    };
    let baseline_state = load_harness_state(baseline_dir, baseline_scope);
    Ok(RefinePlanningInputs {
        planning_state,
        history,
        baseline_state,
    })
}

/// The compact-trigger round's resolution: decline, deferred behind an
/// active agent turn, or ran.
pub(crate) enum AutoRefineRound {
    /// No refinement ran; the caller stamps the review cooldown.
    Declined,
    /// Approved mid-stream: the review is retained and the next serviced
    /// boundary runs it.
    Deferred(AutoRefineReview),
    /// The refinement ran.
    Ran(CommittedRefinement),
}

impl AgentSession {
    /// The session's refinement runtime: what a refinement run (planning,
    /// review, commit) needs from this session, owned so the run can leave
    /// the caller's task. `cancel` stops its planning and commit wait.
    pub(crate) fn refinement_runtime(
        &self,
        cancel: pa_agent::abort::AbortSignal,
    ) -> RefinementRuntime {
        RefinementRuntime {
            session: std::sync::Arc::clone(&self.session),
            agent: std::sync::Arc::clone(&self.agent),
            compaction_flight: std::sync::Arc::clone(&self.compaction_flight),
            refinement_flight: std::sync::Arc::clone(&self.refinement_flight),
            refinements_in_flight: std::sync::Arc::clone(&self.refinements_in_flight),
            cancel,
            agent_dir: self.agent_dir.clone(),
            auxiliary_model: self.auxiliary_model.clone(),
            usage_store: std::sync::Arc::clone(&self.usage_store),
            refinement_gate: self.refinement_gate.clone(),
            auto_refine_policy: self.auto_refine_policy.clone(),
            package_state: self
                .harness_digest
                .as_ref()
                .and_then(|context| context.package_state.clone()),
            compact_auto_refine: std::sync::Arc::clone(&self.compact_auto_refine),
            review_switches: ReviewSwitches {
                multi_vote: self.multi_vote_refine_enabled(),
                recurrence: if self.auto_refine_recurrence_revert_apply_enabled() {
                    RecurrenceStage::RevertApply
                } else if self.auto_refine_recurrence_revert_enabled() {
                    RecurrenceStage::Revert
                } else if self.auto_refine_recurrence_probe_enabled() {
                    RecurrenceStage::Probe
                } else {
                    RecurrenceStage::Off
                },
            },
        }
    }

    /// The session's refinement flight for an automatic round (compaction,
    /// observer, per turn); `None` while another refinement holds it, and
    /// the round skips instead of waiting.
    pub(crate) fn try_enter_refinement_flight(&self) -> Option<RefinementFlightGuard> {
        let run = std::sync::Arc::clone(&self.refinement_flight)
            .try_lock_owned()
            .ok()?;
        Some(RefinementFlightGuard::held(
            run,
            std::sync::Arc::clone(&self.refinements_in_flight),
        ))
    }

    /// Start one refinement in the background and return its completion
    /// handle; awaiting it is optional for hosts that deliver the outcome
    /// through their event stream. It waits for a refinement already in
    /// flight. Planning never reserves a user turn; the committed rows
    /// append at a full-run idle boundary. Session disposal or branch
    /// navigation cancels it.
    pub fn start_refinement(
        &self,
        options: RefineOptions,
        source: RefinementSource,
        model: pa_types::ai::Model,
        api_key: Option<String>,
        global_harness_dir: PathBuf,
    ) -> tokio::task::JoinHandle<anyhow::Result<CommittedRefinement>> {
        let runtime = self.refinement_runtime(self.refinement_signal());
        tokio::spawn(runtime.run(
            RefinementAdmission::Wait,
            options,
            source,
            model,
            api_key,
            global_harness_dir,
        ))
    }

    /// The compact-trigger review: an LLM call over the conversation, the
    /// merged harness state, and the refinement history. `Ok(None)` is the
    /// decline; `Ok(Some(review))` a fresh approval. Session disposal or a
    /// branch move cancels it.
    ///
    /// # Errors
    ///
    /// Returns an error when the conversation history cannot be read or
    /// when the review request fails; a decline is `Ok(None)`.
    pub async fn review_compact_auto_refine(
        &self,
        model: &pa_types::ai::Model,
        api_key: Option<String>,
        global_harness_dir: &Path,
        turns_since_last_review: u32,
        branch_version: u64,
    ) -> anyhow::Result<Option<AutoRefineReview>> {
        if !self.harness_refinements_enabled() {
            return Ok(None);
        }
        let cancel = self.refinement_signal();
        pa_agent::abort::race_with_abort(
            self.refinement_runtime(cancel.clone()).review_compact(
                model,
                api_key,
                global_harness_dir,
                turns_since_last_review,
                branch_version,
            ),
            &cancel,
        )
        .await?
    }

    /// Review a compacted conversation and plan its refinement in the
    /// background. The returned task follows the same disposal and
    /// full-run commit boundary as [`Self::start_refinement`]; a decline,
    /// a round skipped because another refinement is in flight, and an
    /// approval a branch move since this call made stale settle as
    /// `Ok(None)`.
    pub fn start_auto_refine_after_compaction(
        &self,
        model: pa_types::ai::Model,
        api_key: Option<String>,
        global_harness_dir: PathBuf,
        turns_since_last_review: u32,
    ) -> tokio::task::JoinHandle<anyhow::Result<Option<CommittedRefinement>>> {
        let enabled = self.harness_refinements_enabled();
        let branch_version = self.compact_auto_refine_branch_version();
        let flight = self.try_enter_refinement_flight();
        let runtime = self.refinement_runtime(self.refinement_signal());
        tokio::spawn(async move {
            if !enabled {
                return Ok(None);
            }
            let Some(flight) = flight else {
                tracing::debug!(target: "pa_core::refine", "compaction auto-refine skipped: a refinement is in flight");
                return Ok(None);
            };
            let cancel = runtime.cancel.clone();
            let Some(review) = pa_agent::abort::race_with_abort(
                runtime.review_compact(
                    &model,
                    api_key.clone(),
                    &global_harness_dir,
                    turns_since_last_review,
                    branch_version,
                ),
                &cancel,
            )
            .await??
            else {
                return Ok(None);
            };
            runtime
                .run_approved(
                    flight,
                    &review,
                    AUTO_REFINE_COMPACT_REASON,
                    model,
                    api_key,
                    global_harness_dir,
                )
                .await
                .map(Some)
        })
    }

    /// The approved review's refinement run under the held `flight`; the
    /// result consumes the review. `cancel` stops it (a branch move since
    /// the review started).
    pub(crate) async fn run_approved_refine(
        &self,
        flight: RefinementFlightGuard,
        review: &AutoRefineReview,
        model: &pa_types::ai::Model,
        api_key: Option<String>,
        global_harness_dir: std::path::PathBuf,
        cancel: pa_agent::abort::AbortSignal,
    ) -> anyhow::Result<CommittedRefinement> {
        self.refinement_runtime(cancel)
            .run_approved(
                flight,
                review,
                AUTO_REFINE_COMPACT_REASON,
                model.clone(),
                api_key,
                global_harness_dir,
            )
            .await
    }
}

/// The experimental switches an automatic-refine review reads, resolved
/// when its runtime is built.
#[derive(Debug, Clone, Copy)]
pub(crate) struct ReviewSwitches {
    multi_vote: bool,
    recurrence: RecurrenceStage,
}

/// How far the recurrence probe goes; each stage includes the ones before.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum RecurrenceStage {
    Off,
    /// Log each hit.
    Probe,
    /// Group the hits into rollback plans.
    Revert,
    /// Stage the plans for the next refinement to apply.
    RevertApply,
}

impl RefinementRuntime {
    /// The session's automatic-refine policy (the native one unless a
    /// feature installed its own).
    fn auto_refine_policy(&self) -> &dyn crate::refinement::executor::AutoRefinePolicy {
        self.auto_refine_policy
            .as_deref()
            .unwrap_or(&crate::refinement::executor::NativeAutoRefinePolicy)
    }

    /// The compact-trigger review; `Ok(None)` is a decline, or an approval
    /// that a branch move made stale while the review's model call was in
    /// flight (the approval belongs to the abandoned conversation).
    pub(crate) async fn review_compact(
        &self,
        model: &pa_types::ai::Model,
        api_key: Option<String>,
        global_harness_dir: &Path,
        turns_since_last_review: u32,
        branch_version: u64,
    ) -> anyhow::Result<Option<AutoRefineReview>> {
        let Some(review) = self
            .review(
                model,
                api_key,
                global_harness_dir,
                AutoRefineReviewContext {
                    reason: AUTO_REFINE_COMPACT_REASON.to_string(),
                    turns_since_last_review,
                },
            )
            .await?
        else {
            return Ok(None);
        };
        if !review.should_refine {
            return Ok(None);
        }
        let current = self.compact_auto_refine.lock_or_recover().branch_version;
        if current != branch_version {
            return Ok(None);
        }
        Ok(Some(review))
    }

    /// One automatic-refine review over the session's transcript, the
    /// merged harness state, and the refinement history, preceded by the
    /// opt-in recurrence probe. `None` without a review for a session with
    /// no local harness store.
    async fn review(
        &self,
        model: &pa_types::ai::Model,
        api_key: Option<String>,
        global_harness_dir: &Path,
        review_context: AutoRefineReviewContext,
    ) -> anyhow::Result<Option<AutoRefineReview>> {
        // The review reads the same planning inputs the run plans
        // against, extracted under this lock from the retained rows.
        let (parts, local_harness_dir, merged_state, history) = {
            let session = self.session.lock().await;
            let Some(local_harness_dir) = local_harness_state_dir(&session) else {
                return Ok(None);
            };
            let local_state = load_harness_state(&local_harness_dir, HarnessScope::Local);
            let global_state = load_harness_state(global_harness_dir, HarnessScope::Global);
            (
                session.refine_transcript_parts(),
                local_harness_dir,
                merge_harness_states(&global_state, Some(&local_state)),
                load_global_refinement_history(global_harness_dir),
            )
        };
        // Refinement deliberately reviews historical messages; await the
        // transcript parts after releasing the session mutex.
        let crate::session::manager::RefineTranscriptParts {
            messages,
            refinement_history: session_history,
        } = parts.await?;
        let history = crate::refinement::merge_refinement_history(&history, &session_history);
        if self.review_switches.recurrence >= RecurrenceStage::Probe {
            self.probe_recurrences(
                &merged_state,
                &history,
                &review_context.reason,
                &local_harness_dir,
            );
        }
        // Resolve the merged request headers once, then build a fresh
        // refiner call per reviewer synchronously: the `Fn` bound on
        // `make_reviewer` forbids an async per-call build.
        let (resolved_key, resolved_headers) = self.request_auth(model, api_key).await?;
        let session_id = self.session.lock().await.get_session_id().to_string();
        let votes = self
            .review_switches
            .multi_vote
            .then(crate::refinement::multi_vote::MultiVoteConfig::default);
        self.billed_auto_refine_review(
            AutoRefineReviewInputs {
                messages: &messages,
                merged_state: &merged_state,
                history: &history,
                model,
                review_context: &review_context,
            },
            || {
                default_refiner_call(
                    resolved_key.clone(),
                    resolved_headers.clone(),
                    session_id.clone(),
                )
            },
            votes,
        )
        .await
        .map(Some)
    }

    /// Post-fix recurrence probe (opt-in): scan the failure ledger for any
    /// fingerprint an accepted entry claimed to prevent and log each hit.
    /// With the revert switch, the hits group into rollback plans; with the
    /// apply switch too, the plans stage on the local harness state's
    /// `pending_reverts` extension, which the next refinement applies under
    /// its store lock. The review that follows is unchanged.
    fn probe_recurrences(
        &self,
        merged_state: &crate::refinement::HarnessState,
        history: &[RefinementResult],
        reason: &str,
        local_harness_dir: &Path,
    ) {
        let hits = run_recurrence_probe(merged_state);
        for hit in &hits {
            tracing::info!(
                target: "pa_core::refinement::recurrence",
                entry_id = %hit.entry_id,
                entry_kind = ?hit.entry_kind,
                fingerprint_id = %hit.fingerprint_id,
                last_seen_at = %hit.last_seen_at,
                total_count = hit.total_count,
                "recurrence after refinement",
            );
        }
        if self.review_switches.recurrence < RecurrenceStage::Revert || hits.is_empty() {
            return;
        }
        let plans = record_recurrence_revert_plans(merged_state, &hits, history, reason);
        if self.review_switches.recurrence < RecurrenceStage::RevertApply {
            return;
        }
        tracing::info!(
            target: "pa_core::refinement::recurrence",
            reason,
            plans = plans.len(),
            "recurrence revert apply flag is on; plans surface at next refinement boundary",
        );
        if let Err(err) = crate::refinement::update_harness_state(
            local_harness_dir,
            HarnessScope::Local,
            |local_state| stage_pending_reverts(local_state, &plans),
        ) {
            tracing::warn!(
                target: "pa_core::refinement::recurrence",
                %err,
                "could not stage pending_reverts to local harness state",
            );
        }
    }

    /// Run the review on reviewers from `make_reviewer`: one, or `votes`
    /// in parallel. Each reviewer's call bills at reply time as its own
    /// `refine_review` `model_usage` row, a failed review's calls included.
    async fn billed_auto_refine_review<F>(
        &self,
        inputs: AutoRefineReviewInputs<'_>,
        make_reviewer: F,
        votes: Option<crate::refinement::multi_vote::MultiVoteConfig>,
    ) -> anyhow::Result<AutoRefineReview>
    where
        F: Fn() -> crate::refinement::executor::RefinerFn + Send + Sync,
    {
        let billed_reviewer = || self.recorded(make_reviewer(), "refine_review");
        let AutoRefineReviewInputs {
            messages,
            merged_state,
            history,
            model,
            review_context,
        } = inputs;
        match votes {
            Some(config) => {
                crate::refinement::multi_vote::review_auto_refine_voting(
                    messages,
                    merged_state,
                    history,
                    model,
                    review_context,
                    self.auto_refine_policy(),
                    billed_reviewer,
                    config,
                )
                .await
            }
            None => {
                review_auto_refine(
                    messages,
                    merged_state,
                    history,
                    model,
                    review_context,
                    self.auto_refine_policy(),
                    billed_reviewer(),
                )
                .await
            }
        }
    }

    /// The approved review's refinement run under the session's policy,
    /// inside the automatic round's held `flight`.
    pub(crate) async fn run_approved(
        self,
        flight: RefinementFlightGuard,
        review: &AutoRefineReview,
        reason: &str,
        model: pa_types::ai::Model,
        api_key: Option<String>,
        global_harness_dir: PathBuf,
    ) -> anyhow::Result<CommittedRefinement> {
        let run = self.auto_refine_policy().approved_refine(reason, review);
        let options = RefineOptions {
            global: run.global,
            instructions: Some(run.instructions),
            ..RefineOptions::default()
        };
        self.run(
            RefinementAdmission::Held(flight),
            options,
            RefinementSource::Auto,
            model,
            api_key,
            global_harness_dir,
        )
        .await
    }
}

/// What one automatic-refine review reads.
pub(crate) struct AutoRefineReviewInputs<'a> {
    pub(crate) messages: &'a [AgentMessage],
    pub(crate) merged_state: &'a crate::refinement::HarnessState,
    pub(crate) history: &'a [RefinementResult],
    pub(crate) model: &'a pa_types::ai::Model,
    pub(crate) review_context: &'a AutoRefineReviewContext,
}

/// The default model seam over pa-ai completion.
pub fn default_refiner_call(
    api_key: Option<String>,
    headers: Option<std::collections::BTreeMap<String, String>>,
    session_id: String,
) -> crate::refinement::executor::RefinerFn {
    Box::new(move |model, system_prompt, prompt| {
        Box::pin(async move {
            let context = pa_types::ai::Context {
                system_prompt: Some(system_prompt.to_string()),
                messages: vec![pa_types::ai::Message::User(UserMessage {
                    content: UserContent::Text(prompt),
                    timestamp: 0,
                    rest: serde_json::Map::default(),
                })],
                tools: None,
            };
            let mut stream_options =
                pa_ai::types::SimpleStreamOptions::from_base(pa_ai::types::StreamOptions {
                    api_key,
                    headers: headers.map(|headers| headers.into_iter().collect()),
                    session_id: Some(session_id),
                    // Each review or refine prompt opens with a changing trigger line and is
                    // sent about once, so a cache write buys no read (2026-12-03 audit: 321M
                    // tokens written, 8M read): send it uncached, with no write surcharge.
                    cache_retention: Some(pa_types::ai::CacheRetention::None),
                    // One-off prompts ride SSE: they keep the conversation id (cache key,
                    // opencode routing) but never take or replace the session's Codex
                    // WebSocket and its continuation.
                    transport: Some(pa_ai::types::Transport::Sse),
                    ..Default::default()
                });
            stream_options.reasoning = pa_types::ai::minimum_reasoning(&model);
            Ok(pa_ai::complete_simple(&model, &context, Some(stream_options)).await?)
        })
    })
}

#[cfg(test)]
mod tests {
    use super::{
        NO_LOCAL_HARNESS_STORE,
        PerTurnRunOutcome,
        PerTurnSkipReason,
        RefineOptions,
        RefinementSessionDirs,
        RefinementSource,
        local_harness_state_dir,
        refine_planning_inputs,
    };
    use crate::session::manager::{NewSessionOptions, SessionManager};

    /// A daemon worker's engine session is in memory; its local harness store
    /// is the artifact dir its conversation log implies, and before a log is
    /// recorded it has none (never the shared session dir).
    #[test]
    fn in_memory_session_stores_under_its_transcript_artifacts() {
        let root = tempfile::tempdir().expect("tempdir");
        let sessions = root.path().join("sessions");
        let mut session = SessionManager::in_memory_in_session_dir(root.path(), &sessions);
        session.new_session(&NewSessionOptions {
            id: Some("refine-dir-test".to_string()),
            ..Default::default()
        });
        assert_eq!(local_harness_state_dir(&session), None);

        crate::features::set_session_transcript_path(
            "refine-dir-test",
            Some(sessions.join("refine-dir-test.jsonl")),
        );
        assert_eq!(
            local_harness_state_dir(&session),
            Some(
                root.path()
                    .join("session-artifacts")
                    .join("refine-dir-test")
                    .join("harness")
            )
        );
    }

    /// A local refinement in a session with no local store is refused; a
    /// global one still plans.
    #[test]
    fn local_refinement_without_a_store_is_refused() {
        let root = tempfile::tempdir().expect("tempdir");
        let dirs = RefinementSessionDirs {
            local_harness_dir: None,
            package_state: None,
            agent_dir: None,
        };
        let global_dir = root.path().join("harness");
        let Err(error) = refine_planning_inputs(&dirs, &[], &global_dir, &RefineOptions::default())
        else {
            panic!("a local refinement without a local store must be refused");
        };
        assert_eq!(error.to_string(), NO_LOCAL_HARNESS_STORE);
        let global = RefineOptions {
            global: true,
            ..RefineOptions::default()
        };
        assert!(refine_planning_inputs(&dirs, &[], &global_dir, &global).is_ok());
    }

    /// One refinement at a time per session: an automatic round finding
    /// the flight held skips without a review, and a `/refine` waits for
    /// the flight and then runs.
    #[tokio::test]
    async fn an_automatic_round_skips_and_a_refine_waits_while_one_is_in_flight() {
        let root = tempfile::tempdir().expect("tempdir");
        let manager =
            SessionManager::in_memory_in_session_dir(root.path(), &root.path().join("sessions"));
        let agent = std::sync::Arc::new(pa_agent::agent::Agent::new(
            pa_agent::agent::AgentOptions::default(),
        ));
        let session = crate::session_engine::AgentSession::new(agent, manager, Vec::new())
            .await
            .expect("session");
        let model = pa_ai::models_generated::get_models("anthropic")[0].clone();
        let global_dir = root.path().join("harness");
        let in_flight = || {
            session
                .refinements_in_flight
                .load(std::sync::atomic::Ordering::Acquire)
        };

        let held = session
            .try_enter_refinement_flight()
            .expect("the flight is free");
        assert_eq!(in_flight(), 1);
        assert!(session.try_enter_refinement_flight().is_none());
        let outcome = session
            .auto_refine_per_turn(&model, None, global_dir.clone(), 1)
            .await
            .expect("a skip is no error");
        assert!(
            matches!(
                outcome,
                PerTurnRunOutcome::Skipped(PerTurnSkipReason::RefinementInFlight)
            ),
            "{outcome:?}"
        );

        let waiting = session.start_refinement(
            RefineOptions::default(),
            RefinementSource::SelfRefine,
            model.clone(),
            None,
            global_dir.clone(),
        );
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        assert!(!waiting.is_finished(), "the refine waits for the flight");
        drop(held);
        let Err(error) = waiting.await.expect("the refine task") else {
            panic!("a local refine in a session without a local store is refused");
        };
        assert_eq!(error.to_string(), NO_LOCAL_HARNESS_STORE);
        assert_eq!(in_flight(), 0);

        let outcome = session
            .auto_refine_per_turn(&model, None, global_dir, 1)
            .await
            .expect("a skip is no error");
        assert!(
            matches!(
                outcome,
                PerTurnRunOutcome::Skipped(PerTurnSkipReason::Disabled)
            ),
            "the free flight lets the round reach its own gates: {outcome:?}"
        );
    }
}
