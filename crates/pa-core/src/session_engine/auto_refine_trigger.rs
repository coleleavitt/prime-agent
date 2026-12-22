//! The compact-trigger auto-refine machine: the session-side state and
//! the one consumption order the servicing surfaces share — gates first,
//! then the review, and only an approving review runs the refinement.

use std::collections::HashSet;
use std::sync::{Mutex, OnceLock};

use pa_types::ai::Model;
use pa_types::sync::MutexExt;

use super::AgentSession;

/// Session-ids for which the background observer flagged notable signal since
/// the last auto-refine boundary. The observer (`pa-observer`) is a per-turn
/// background model; when it reports something worth a look, it arms RAVO here
/// instead of on a hardcoded turn count, and RAVO's review gate makes the
/// precise "worth persisting" call. Mirrors `features::confirm`'s session-keyed
/// registry; empty (and never touched) when the observer is off.
fn observer_refine_signals() -> &'static Mutex<HashSet<String>> {
    static SIGNALS: OnceLock<Mutex<HashSet<String>>> = OnceLock::new();
    SIGNALS.get_or_init(|| Mutex::new(HashSet::new()))
}

/// Record that the background observer flagged refine-worthy signal for
/// `session_id`; the next auto-refine boundary arms one review (subject to the
/// usual gates and cooldown). Called by the observer feature.
pub fn signal_observer_refine(session_id: &str) {
    observer_refine_signals()
        .lock_or_recover()
        .insert(session_id.to_string());
}

/// Take (and clear) the observer's refine signal for `session_id`; the
/// session's end clears it the same way, so a session that never reaches
/// another boundary leaves nothing behind.
pub(crate) fn take_observer_refine_signal(session_id: &str) -> bool {
    observer_refine_signals()
        .lock_or_recover()
        .remove(session_id)
}
use super::refine::{AutoRefineRound, CommittedRefinement, now_millis};
use crate::refinement::executor::AutoRefineReview;

#[derive(Debug, Default)]
pub(crate) struct CompactAutoRefineState {
    pending: bool,
    /// The last review attempt's timestamp (millis); every attempt
    /// stamps the cooldown window.
    last_review_at: Option<u64>,
    /// Settled non-error assistant turns since the last review (the
    /// review prompt's trigger line).
    settled_turns_since_review: u32,
    /// A second consumption re-arms the trigger instead of overlapping.
    in_flight: bool,
    /// A branch move bumps it; a round started on an older version drops
    /// its result — a review against the abandoned branch never applies.
    pub(super) branch_version: u64,
    /// An approving review retained behind an active agent turn: the next
    /// serviced boundary runs its refinement without a new review call.
    pending_review: Option<AutoRefineReview>,
}

impl CompactAutoRefineState {
    /// Whether the last review of either automatic trigger (compaction or
    /// per turn) is still inside the `cooldown_ms` window.
    pub(super) fn under_cooldown(&self, cooldown_ms: u64) -> bool {
        self.last_review_at
            .is_some_and(|last| now_millis().saturating_sub(last) < cooldown_ms)
    }

    /// Record a finished review attempt: it starts the cooldown both
    /// triggers share and restarts the turns-since-review count.
    pub(super) fn stamp_review(&mut self) {
        self.last_review_at = Some(now_millis());
        self.settled_turns_since_review = 0;
    }
}

impl AgentSession {
    /// A successful compaction arms the compact-trigger review; sessions
    /// without the refine surface never arm — the trigger would never run.
    pub fn mark_compact_auto_refine_pending(&self) {
        if !self.auto_refine_allowed() {
            return;
        }
        self.compact_auto_refine.lock_or_recover().pending = true;
    }

    /// Whether a trigger is armed, an approving review is retained, or the
    /// background observer signalled this session: the scheduling
    /// surfaces' cheap pre-check, true whenever a consumption has work.
    pub async fn compact_auto_refine_pending(&self) -> bool {
        {
            let state = self.compact_auto_refine.lock_or_recover();
            if state.pending || state.pending_review.is_some() {
                return true;
            }
        }
        let session_id = self.session_id().await;
        observer_refine_signals()
            .lock_or_recover()
            .contains(&session_id)
    }

    /// The session's current branch version: a review round captures it
    /// at its start, and a branch move since makes the round's approval
    /// stale.
    pub fn compact_auto_refine_branch_version(&self) -> u64 {
        self.compact_auto_refine.lock_or_recover().branch_version
    }

    /// Whether the branch version is still the one the round captured:
    /// false means a discard fired mid-round and the result is stale.
    pub(crate) fn compact_auto_refine_branch_version_unchanged(&self, captured: u64) -> bool {
        self.compact_auto_refine.lock_or_recover().branch_version == captured
    }

    /// Drop the armed trigger, bump the branch version, and cancel in-flight
    /// refinement planning and commit waits — work started on the abandoned
    /// branch never lands on the new one.
    pub fn discard_compact_auto_refine(&self) {
        let mut state = self.compact_auto_refine.lock_or_recover();
        state.pending = false;
        state.pending_review = None;
        state.branch_version += 1;
        drop(state);
        let mut cancel = self.refinement_cancel.lock_or_recover();
        cancel.abort();
        *cancel = pa_agent::abort::AbortController::new();
    }

    pub fn note_settled_turn_since_auto_refine_review(&self) {
        self.compact_auto_refine
            .lock_or_recover()
            .settled_turns_since_review += 1;
    }

    /// Consume the armed trigger at a turn boundary between runs.
    /// `Ok(None)` is every silent outcome; `Ok(Some(result))` ran the
    /// refinement; `Err` is a failed review or refinement run (cooldown
    /// stamped either way). A trigger under the review cooldown stays
    /// pending for a later boundary.
    ///
    /// # Errors
    ///
    /// Returns the error of a failed auto-refine review or refinement run.
    pub async fn consume_compact_auto_refine(
        &self,
        model: &Model,
        api_key: Option<String>,
        global_harness_dir: std::path::PathBuf,
    ) -> anyhow::Result<Option<CommittedRefinement>> {
        let cancel = self.refinement_signal();
        let gates = self.auto_refine_gates();
        // The background observer's per-turn signal arms a review here: taken once,
        // it drives one review like a compaction trigger, under the same gates and
        // cooldown. No-op (and never set) when the observer is off.
        let observer_signal = take_observer_refine_signal(&self.session_id().await);
        let (retained_review, settled_turns, branch_version, flight) = {
            let mut state = self.compact_auto_refine.lock_or_recover();
            if !state.pending && state.pending_review.is_none() && !observer_signal {
                return Ok(None);
            }
            // Gate order: the refine surface, then the `enabled` gate, then the
            // `compact` gate — a dropped trigger clears the flag and retained review.
            if !self.auto_refine_allowed() || !gates.enabled || !gates.compact {
                state.pending = false;
                state.pending_review = None;
                return Ok(None);
            }
            // Under the cooldown, or behind a round already in flight, the
            // trigger (a taken observer signal included) stays armed for a
            // later boundary instead of stacking.
            if state.under_cooldown(gates.cooldown_ms) || state.in_flight {
                state.pending |= observer_signal;
                return Ok(None);
            }
            // Another refinement (a `/refine`, a per-turn round) holds the
            // session's flight: the trigger, an observer signal included,
            // stays armed for a later boundary.
            let Some(flight) = self.try_enter_refinement_flight() else {
                state.pending |= observer_signal;
                tracing::debug!(target: "pa_core::refine", "compaction auto-refine skipped: a refinement is in flight");
                return Ok(None);
            };
            // An approving review deferred behind an active turn runs
            // its refinement here without a new review model call.
            if let Some(review) = state.pending_review.clone() {
                state.in_flight = true;
                (
                    Some(review),
                    state.settled_turns_since_review,
                    state.branch_version,
                    flight,
                )
            } else {
                state.pending = false;
                state.in_flight = true;
                (
                    None,
                    state.settled_turns_since_review,
                    state.branch_version,
                    flight,
                )
            }
        };
        let outcome = if let Some(review) = retained_review.as_ref() {
            // The branch fence: a branch move since the retained round's start
            // dropped this review — the refinement never starts.
            if self.compact_auto_refine_branch_version_unchanged(branch_version) {
                self.run_approved_refine(flight, review, model, api_key, global_harness_dir, cancel)
                    .await
                    .map(AutoRefineRound::Ran)
            } else {
                Ok(AutoRefineRound::Declined)
            }
        } else {
            // The post-review active-agent gate: running the refinement mid-stream
            // stalls the admitted turn and swaps its context, so the approval is retained.
            match self
                .review_compact_auto_refine(
                    model,
                    api_key.clone(),
                    &global_harness_dir,
                    settled_turns,
                    branch_version,
                )
                .await
            {
                Ok(None) => Ok(AutoRefineRound::Declined),
                Ok(Some(review)) => {
                    if self.agent().state().await.is_streaming {
                        Ok(AutoRefineRound::Deferred(review))
                    } else if !self.compact_auto_refine_branch_version_unchanged(branch_version) {
                        // The streaming await above is a branch-move window: a
                        // round resolved against a bumped version never applies.
                        Ok(AutoRefineRound::Declined)
                    } else {
                        self.run_approved_refine(
                            flight,
                            &review,
                            model,
                            api_key,
                            global_harness_dir,
                            cancel,
                        )
                        .await
                        .map(AutoRefineRound::Ran)
                    }
                }
                Err(error) => Err(error),
            }
        };
        let outcome = {
            let mut state = self.compact_auto_refine.lock_or_recover();
            // The in-flight guard always releases, fresh or stale
            // alike.
            state.in_flight = false;
            // A version bump while the model call was in flight: its completion
            // does NOT stamp the moved-to branch's cooldown or reset its counter.
            if state.branch_version != branch_version {
                return Ok(None);
            }
            // A deferred round is not consumed: the review stays for the next
            // boundary, and neither the stamp nor the counter reset runs.
            if let Ok(AutoRefineRound::Deferred(review)) = &outcome {
                state.pending_review = Some(review.clone());
                return Ok(None);
            }
            // Every fresh attempt — decline, success, and failure
            // alike — stamps the cooldown and resets the counter.
            state.stamp_review();
            // A retained review's terminal outcomes consume it; a
            // failed retained run keeps it for a post-cooldown retry.
            if retained_review.is_some()
                && let Ok(AutoRefineRound::Ran(_)) = &outcome
            {
                state.pending_review = None;
            }
            outcome
        };
        match outcome {
            Ok(AutoRefineRound::Ran(result)) => Ok(Some(result)),
            // The declined round is silent; a deferred round is consumed above
            // (the arm exists for match exhaustiveness).
            Ok(AutoRefineRound::Declined | AutoRefineRound::Deferred(_)) => Ok(None),
            Err(error) => Err(error),
        }
    }
}
