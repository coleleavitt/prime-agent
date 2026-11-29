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

/// Take (and clear) the observer's refine signal for `session_id`.
fn take_observer_refine_signal(session_id: &str) -> bool {
    observer_refine_signals()
        .lock_or_recover()
        .remove(session_id)
}
use super::refine::{AutoRefineRound, now_millis};
use crate::refinement::RefinementResult;
use crate::refinement::executor::AutoRefineReview;

/// The boundary a pending trigger is serviced at.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CompactAutoRefineSurface {
    /// A turn boundary between runs: a trigger under the review
    /// cooldown stays pending for a later boundary.
    Checkpoint,
    /// Session disposal: a trigger under cooldown drops without a
    /// review; a fresh trigger runs its review.
    Dispose,
}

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

impl AgentSession {
    /// A successful compaction arms the compact-trigger review; sessions
    /// without the refine surface never arm — the trigger would never run.
    pub fn mark_compact_auto_refine_pending(&self) {
        if !self.auto_refine_allowed() {
            return;
        }
        self.compact_auto_refine.lock_or_recover().pending = true;
    }

    /// Whether a trigger is armed or an approving review is retained:
    /// the scheduling surfaces' cheap pre-check.
    pub fn compact_auto_refine_pending(&self) -> bool {
        let state = self.compact_auto_refine.lock_or_recover();
        state.pending || state.pending_review.is_some()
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

    /// Consume the armed trigger at one boundary. `Ok(None)` is every silent
    /// outcome; `Ok(Some(result))` ran the refinement; `Err` is a failed
    /// review or refinement run (cooldown stamped either way).
    ///
    /// # Errors
    ///
    /// Returns the error of a failed auto-refine review or refinement run.
    pub async fn consume_compact_auto_refine(
        &self,
        model: &Model,
        api_key: Option<String>,
        global_harness_dir: std::path::PathBuf,
        surface: CompactAutoRefineSurface,
    ) -> anyhow::Result<Option<RefinementResult>> {
        let cancel = self.refinement_signal();
        let gates = self.auto_refine_gates();
        // The background observer's per-turn signal arms a review here: taken once,
        // it drives one review like a compaction trigger, under the same gates and
        // cooldown. No-op (and never set) when the observer is off.
        let observer_signal = take_observer_refine_signal(&self.session_id().await);
        let (retained_review, settled_turns, branch_version) = {
            let mut state = self.compact_auto_refine.lock_or_recover();
            // Session-end backstop: a session that never compacted (so nothing
            // armed the trigger) still runs one fresh review at dispose if it did
            // real work — this closes the gap where short, non-compacting sessions
            // contribute no memory. Compaction and the observer signal arm the
            // trigger sooner; the `enabled`/`compact` gates and the cooldown below
            // apply to the backstop exactly as to any other trigger.
            let dispose_backstop = surface == CompactAutoRefineSurface::Dispose
                && state.settled_turns_since_review > 0;
            if !state.pending
                && state.pending_review.is_none()
                && !dispose_backstop
                && !observer_signal
            {
                return Ok(None);
            }
            // Gate order: the refine surface, then the `enabled` gate, then the
            // `compact` gate — a dropped trigger clears the flag and retained review.
            if !self.auto_refine_allowed() || !gates.enabled || !gates.compact {
                state.pending = false;
                state.pending_review = None;
                return Ok(None);
            }
            let under_cooldown = state
                .last_review_at
                .is_some_and(|last| now_millis().saturating_sub(last) < gates.cooldown_ms);
            if under_cooldown {
                // The pending flag stays while the cooldown runs; the
                // disposal drain drops the trigger.
                if surface == CompactAutoRefineSurface::Dispose {
                    state.pending = false;
                }
                return Ok(None);
            }
            // A round already in flight owns the review: this consumption
            // re-arms the trigger for the next boundary instead of stacking.
            if state.in_flight {
                return Ok(None);
            }
            // An approving review deferred behind an active turn runs
            // its refinement here without a new review model call.
            if let Some(review) = state.pending_review.clone() {
                state.in_flight = true;
                (
                    Some(review),
                    state.settled_turns_since_review,
                    state.branch_version,
                )
            } else {
                state.pending = false;
                state.in_flight = true;
                (None, state.settled_turns_since_review, state.branch_version)
            }
        };
        let outcome = if let Some(review) = retained_review.as_ref() {
            // The branch fence: a branch move since the retained round's start
            // dropped this review — the refinement never starts.
            if self.compact_auto_refine_branch_version_unchanged(branch_version) {
                self.run_approved_refine(review, model, api_key, global_harness_dir, cancel)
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
            state.last_review_at = Some(now_millis());
            state.settled_turns_since_review = 0;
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
