//! The per-turn memory-extraction trigger (Claude Code's `[extractMemories]`
//! cadence): a review at every settled turn, under the auto-refine master
//! gate and the review cooldown the compaction trigger shares.

use std::path::{Path, PathBuf};

use pa_types::sync::MutexExt;

use super::{
    AUTO_REFINE_PER_TURN_REASON,
    CommittedRefinement,
    DeclinedRefinement,
    appended_entries_by_ids,
    create_refinement_decline_message,
    custom_message_rows,
};
use crate::refinement::executor::{AutoRefineReview, AutoRefineReviewContext};
use crate::session_engine::AgentSession;

/// The per-turn memory-extraction trigger's resolution.
#[derive(Debug, Clone)]
pub enum PerTurnReviewOutcome {
    /// The trigger did not even run the review; see [`PerTurnSkipReason`].
    Skipped(PerTurnSkipReason),
    /// The review ran and said no; the marker has advanced so unchanged
    /// prose will not fire the trigger again. The carried rationale is
    /// the reviewer model's own `rationale` field, so the daemon's
    /// `[extractMemories] review declined` log line names *why* the turn
    /// was skipped instead of just that it was.
    Declined(String),
    /// The review approved: the caller runs the refinement with this
    /// proposal (RAVO still gates it inside the run).
    Approved(AutoRefineReview),
}

/// Why a per-turn memory-extraction trigger was skipped. The daemon turns
/// these into `[extractMemories] skipping — ...` log lines (Claude Code's
/// shape).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PerTurnSkipReason {
    /// `experimental.perTurnMemory` is off (the default).
    Disabled,
    /// The master harness-refinements switch is off; both triggers skip.
    RefinementsDisabled,
    /// `autoRefine.enabled` is off, or the session cannot auto-refine (a
    /// child session); the compaction trigger skips for the same reasons.
    AutoRefineDisabled,
    /// No user message since the last extraction advanced the marker.
    NoUserProse,
    /// An automatic review (per turn or compaction) ran less than
    /// `autoRefine.cooldownMs` ago; the marker stays, so a later turn
    /// reviews this prose.
    Cooldown,
    /// The session has no artifact dir, so no local harness store.
    NoLocalStore,
    /// Another refinement holds the session's flight; the marker stays, so
    /// a later turn reviews this prose.
    RefinementInFlight,
    /// The session moved to another branch (a rewind, a tree move) or
    /// closed while the round ran: its review and rows belong to the
    /// abandoned branch, so nothing is reported.
    Cancelled,
}

impl PerTurnSkipReason {
    /// Claude Code's `[extractMemories] skipping — …` tail for an
    /// operator-friendly log line.
    #[must_use]
    pub fn log_tail(self) -> &'static str {
        match self {
            Self::Disabled => "experimental.perTurnMemory is off",
            Self::RefinementsDisabled => "harness refinements are disabled",
            Self::AutoRefineDisabled => "auto-refine is off for this session",
            Self::NoUserProse => "no user prose since last extraction",
            Self::Cooldown => "an automatic refine review ran within the cooldown",
            Self::NoLocalStore => "the session has no local harness store",
            Self::RefinementInFlight => "a refinement is in flight",
            Self::Cancelled => "the session moved to another branch or closed during the round",
        }
    }
}

/// The per-turn memory-extraction trigger's full round (review + run).
/// The payloads are boxed so a frequent skip (the default on a cold
/// cadence) does not drag a whole refinement around.
#[derive(Debug)]
pub enum PerTurnRunOutcome {
    /// The trigger did not run the review, or dropped the round (see
    /// [`PerTurnSkipReason`]).
    Skipped(PerTurnSkipReason),
    /// The review ran and said no: the reviewer's own `rationale` and
    /// the decline row appended to the engine session.
    Declined(Box<DeclinedRefinement>),
    /// The refinement ran; the commit carries the result and its rows.
    Ran(Box<CommittedRefinement>),
}

impl AgentSession {
    /// The per-turn memory-extraction review (Claude Code's
    /// `[extractMemories]` cadence): fires at every settled turn in
    /// addition to compaction when `experimental.perTurnMemory` is on.
    ///
    /// Skip guards, in order:
    /// 1. `experimental.perTurnMemory` is off (default): decline silently.
    /// 2. The harness refinements master switch is off.
    /// 3. The auto-refine master gate is off (`autoRefine.enabled`, or a
    ///    session that cannot auto-refine).
    /// 4. "No new user prose since the last extraction": the session's
    ///    `per_turn_memory_marker` matches the current user-message count,
    ///    so nothing fresh is worth reviewing.
    /// 5. An automatic review ran within `autoRefine.cooldownMs` (the
    ///    cooldown the compaction trigger shares).
    ///
    /// A session with no local harness store skips too.
    ///
    /// A review that ran (approved, declined, or failed) stamps the shared
    /// cooldown. On an active review (`Approved` or `Declined`) the marker
    /// advances to the current user-message count before returning, so the
    /// next per-turn tick cannot double-spend the model call on unchanged
    /// prose.
    ///
    /// # Errors
    ///
    /// Returns the underlying transcript-read or review-call error. A
    /// skip is a successful [`PerTurnReviewOutcome::Skipped`], not an
    /// error.
    pub async fn review_per_turn_auto_refine(
        &self,
        model: &pa_types::ai::Model,
        api_key: Option<String>,
        global_harness_dir: &Path,
        user_message_count: u32,
        cancel: &pa_agent::abort::AbortSignal,
    ) -> anyhow::Result<PerTurnReviewOutcome> {
        if !self.per_turn_memory_enabled() {
            return Ok(PerTurnReviewOutcome::Skipped(PerTurnSkipReason::Disabled));
        }
        if !self.harness_refinements_enabled() {
            return Ok(PerTurnReviewOutcome::Skipped(
                PerTurnSkipReason::RefinementsDisabled,
            ));
        }
        let gates = self.auto_refine_gates();
        if !self.auto_refine_allowed() || !gates.enabled {
            return Ok(PerTurnReviewOutcome::Skipped(
                PerTurnSkipReason::AutoRefineDisabled,
            ));
        }
        // The marker lives on the session (in memory); a fresh session
        // starts at 0, and a daemon build sets it to the adopted
        // transcript's user count.
        if user_message_count <= *self.per_turn_memory_marker.lock_or_recover() {
            return Ok(PerTurnReviewOutcome::Skipped(
                PerTurnSkipReason::NoUserProse,
            ));
        }
        if self
            .compact_auto_refine
            .lock_or_recover()
            .under_cooldown(gates.cooldown_ms)
        {
            return Ok(PerTurnReviewOutcome::Skipped(PerTurnSkipReason::Cooldown));
        }
        // The review reads the same planning inputs the compact-trigger
        // review uses, with a different reason tag so RAVO and the history
        // can tell the paths apart.
        let reviewed = self
            .refinement_runtime(cancel.clone())
            .review(
                model,
                api_key,
                global_harness_dir,
                AutoRefineReviewContext {
                    reason: AUTO_REFINE_PER_TURN_REASON.to_string(),
                    turns_since_last_review: 0,
                },
            )
            .await;
        if !matches!(reviewed, Ok(None)) {
            self.compact_auto_refine.lock_or_recover().stamp_review();
        }
        let Some(review) = reviewed? else {
            return Ok(PerTurnReviewOutcome::Skipped(
                PerTurnSkipReason::NoLocalStore,
            ));
        };
        // Advance the marker whether the review approved or declined, so a
        // declined call doesn't fire again against identical prose.
        *self.per_turn_memory_marker.lock_or_recover() = user_message_count;
        Ok(if review.should_refine {
            PerTurnReviewOutcome::Approved(review)
        } else {
            PerTurnReviewOutcome::Declined(review.rationale)
        })
    }

    /// Set the per-turn memory marker to a specific user-message count.
    /// The daemon calls this when it adopts a session's transcript into a
    /// built engine (a resume, a worker restart, an engine rebuild), so the
    /// first settled turn without new user prose does not re-review the
    /// adopted history.
    pub fn set_per_turn_memory_marker(&self, user_message_count: u32) {
        *self.per_turn_memory_marker.lock_or_recover() = user_message_count;
    }

    /// The per-turn equivalent of [`Self::start_auto_refine_after_compaction`],
    /// awaited: run the review, and on approval execute the refinement, both
    /// inside the session's refinement flight (a round finding another
    /// refinement in flight skips). The outcome carries the skip reason (if
    /// any), the decline row, or the committed refinement; the daemon
    /// writes and broadcasts their rows.
    ///
    /// The round takes the session's refinement cancel signal and branch
    /// version once, before the review: the review races that signal and
    /// the run takes the same one, so a branch move (which aborts it and
    /// bumps the version) during either drops the round as
    /// [`PerTurnSkipReason::Cancelled`] with no rows.
    ///
    /// # Errors
    ///
    /// Returns the underlying review-call or refinement-run error. A skip
    /// or decline is NOT an error.
    pub async fn auto_refine_per_turn(
        &self,
        model: &pa_types::ai::Model,
        api_key: Option<String>,
        global_harness_dir: PathBuf,
        user_message_count: u32,
    ) -> anyhow::Result<PerTurnRunOutcome> {
        let Some(flight) = self.try_enter_refinement_flight() else {
            tracing::debug!(target: "pa_core::refine", "per-turn auto-refine skipped: a refinement is in flight");
            return Ok(PerTurnRunOutcome::Skipped(
                PerTurnSkipReason::RefinementInFlight,
            ));
        };
        let cancel = self.refinement_signal();
        let branch_version = self.compact_auto_refine_branch_version();
        let Ok(reviewed) = pa_agent::abort::race_with_abort(
            self.review_per_turn_auto_refine(
                model,
                api_key.clone(),
                &global_harness_dir,
                user_message_count,
                &cancel,
            ),
            &cancel,
        )
        .await
        else {
            return Ok(PerTurnRunOutcome::Skipped(PerTurnSkipReason::Cancelled));
        };
        let review = match reviewed? {
            PerTurnReviewOutcome::Skipped(reason) => return Ok(PerTurnRunOutcome::Skipped(reason)),
            PerTurnReviewOutcome::Declined(rationale) => {
                let decline =
                    create_refinement_decline_message(&rationale, AUTO_REFINE_PER_TURN_REASON);
                let mut session = self.session.lock().await;
                // A branch move bumps the version before its rebuild takes
                // this lock, so a row appended past this check is wiped by
                // the rebuild, never carried onto the new branch.
                if !self.compact_auto_refine_branch_version_unchanged(branch_version) {
                    return Ok(PerTurnRunOutcome::Skipped(PerTurnSkipReason::Cancelled));
                }
                let (id, write_error) = session.append_custom_message_retained(
                    &decline.custom_type,
                    decline.content,
                    decline.display,
                    decline.details,
                );
                if let Some(error) = write_error {
                    tracing::warn!(target: "pa_core::refine", %error, "refinement decline row was not persisted");
                }
                let entries = appended_entries_by_ids(session.retained_entries(), &[id]);
                return Ok(PerTurnRunOutcome::Declined(Box::new(DeclinedRefinement {
                    rationale,
                    rows: custom_message_rows(&entries),
                    entries,
                })));
            }
            PerTurnReviewOutcome::Approved(review) => review,
        };
        if !self.compact_auto_refine_branch_version_unchanged(branch_version) {
            return Ok(PerTurnRunOutcome::Skipped(PerTurnSkipReason::Cancelled));
        }
        let committed = match self
            .refinement_runtime(cancel.clone())
            .run_approved(
                flight,
                &review,
                AUTO_REFINE_PER_TURN_REASON,
                model.clone(),
                api_key,
                global_harness_dir,
            )
            .await
        {
            Ok(committed) => committed,
            Err(_) if cancel.is_aborted() => {
                return Ok(PerTurnRunOutcome::Skipped(PerTurnSkipReason::Cancelled));
            }
            Err(error) => return Err(error),
        };
        // A commit past its point of no return finishes even when the
        // branch moves; the rebuild then wiped its rows from the engine,
        // and the host must not write them either.
        if !self.compact_auto_refine_branch_version_unchanged(branch_version) {
            return Ok(PerTurnRunOutcome::Skipped(PerTurnSkipReason::Cancelled));
        }
        Ok(PerTurnRunOutcome::Ran(Box::new(committed)))
    }
}

#[cfg(test)]
mod tests {
    use pa_types::sync::MutexExt;

    use super::{PerTurnRunOutcome, PerTurnSkipReason};
    use crate::session::manager::SessionManager;
    use crate::session_engine::AgentSession;
    use crate::session_engine::refine::AutoRefineGates;

    /// A session whose settings turn the per-turn trigger on, with the
    /// given auto-refine gates.
    async fn per_turn_session(
        root: &std::path::Path,
        allowed: bool,
        gates: AutoRefineGates,
    ) -> AgentSession {
        let agent_dir = root.join("agent");
        std::fs::create_dir_all(&agent_dir).expect("agent dir");
        std::fs::write(
            agent_dir.join("settings.json"),
            r#"{"experimental": {"perTurnMemory": true}}"#,
        )
        .expect("settings");
        let manager = SessionManager::in_memory_in_session_dir(root, &root.join("sessions"));
        let agent = std::sync::Arc::new(pa_agent::agent::Agent::new(
            pa_agent::agent::AgentOptions::default(),
        ));
        let mut session = AgentSession::new(agent, manager, Vec::new())
            .await
            .expect("session");
        session.refinement_settings =
            Some(crate::settings::SettingsManager::create(root, &agent_dir));
        session.set_auto_refine(allowed, gates);
        session
    }

    async fn run_per_turn(session: &AgentSession, root: &std::path::Path) -> PerTurnRunOutcome {
        let model = pa_ai::models_generated::get_models("anthropic")[0].clone();
        session
            .auto_refine_per_turn(&model, None, root.join("harness"), 1)
            .await
            .expect("a skip is no error")
    }

    /// `autoRefine.enabled: false` (or a session that may not auto-refine)
    /// stops the per-turn trigger as it stops the compaction trigger.
    #[tokio::test]
    async fn the_per_turn_trigger_honours_the_auto_refine_master_gate() {
        let root = tempfile::tempdir().expect("tempdir");
        let off = AutoRefineGates {
            enabled: false,
            ..AutoRefineGates::default()
        };
        for (allowed, gates) in [(true, off), (false, AutoRefineGates::default())] {
            let session = per_turn_session(root.path(), allowed, gates).await;
            let outcome = run_per_turn(&session, root.path()).await;
            assert!(
                matches!(
                    outcome,
                    PerTurnRunOutcome::Skipped(PerTurnSkipReason::AutoRefineDisabled)
                ),
                "allowed={allowed} gates={gates:?}: {outcome:?}"
            );
        }
    }

    /// A branch move while the review runs (here, while it waits for the
    /// session) cancels the round: no decline or commit rows, and the
    /// marker stays where it was.
    #[tokio::test]
    async fn a_round_whose_branch_moved_during_the_review_lands_no_rows() {
        let root = tempfile::tempdir().expect("tempdir");
        let session = per_turn_session(root.path(), true, AutoRefineGates::default()).await;
        let model = pa_ai::models_generated::get_models("anthropic")[0].clone();
        let held = session.session.lock().await;
        let entries_before = held.retained_entries().len();
        let round = session.auto_refine_per_turn(&model, None, root.path().join("harness"), 1);
        tokio::pin!(round);
        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(100), &mut round)
                .await
                .is_err(),
            "the review waits for the session"
        );
        session.discard_compact_auto_refine();
        let outcome = tokio::time::timeout(std::time::Duration::from_secs(5), &mut round)
            .await
            .expect("the cancelled review returns while the session is still held")
            .expect("a cancelled round is no error");
        assert!(
            matches!(
                outcome,
                PerTurnRunOutcome::Skipped(PerTurnSkipReason::Cancelled)
            ),
            "{outcome:?}"
        );
        assert_eq!(held.retained_entries().len(), entries_before);
        drop(held);
        assert_eq!(*session.per_turn_memory_marker.lock_or_recover(), 0);
    }

    /// A review by either trigger inside `autoRefine.cooldownMs` holds the
    /// per-turn trigger back, and the marker stays for a later turn.
    #[tokio::test]
    async fn the_per_turn_trigger_waits_out_the_shared_cooldown() {
        let root = tempfile::tempdir().expect("tempdir");
        let session = per_turn_session(root.path(), true, AutoRefineGates::default()).await;
        session.compact_auto_refine.lock_or_recover().stamp_review();
        let outcome = run_per_turn(&session, root.path()).await;
        assert!(
            matches!(
                outcome,
                PerTurnRunOutcome::Skipped(PerTurnSkipReason::Cooldown)
            ),
            "{outcome:?}"
        );
        assert_eq!(*session.per_turn_memory_marker.lock_or_recover(), 0);

        let no_cooldown = per_turn_session(
            root.path(),
            true,
            AutoRefineGates {
                cooldown_ms: 0,
                ..AutoRefineGates::default()
            },
        )
        .await;
        no_cooldown
            .compact_auto_refine
            .lock_or_recover()
            .stamp_review();
        let outcome = run_per_turn(&no_cooldown, root.path()).await;
        assert!(
            matches!(
                outcome,
                PerTurnRunOutcome::Skipped(PerTurnSkipReason::NoLocalStore)
            ),
            "past the cooldown the round reaches its review: {outcome:?}"
        );
    }
}
