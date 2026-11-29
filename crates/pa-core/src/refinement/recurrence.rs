//! Post-fix recurrence probe (design doc §2's yellow measurement box).
//!
//! Every accepted refinement edit can carry a list of failure-ledger
//! fingerprints it was meant to prevent recurrence of
//! ([`super::HarnessEntry::targets_fingerprints`]). The probe answers one
//! question: for each enabled entry with targets, has any targeted
//! fingerprint been observed in the ledger *after* the entry's last
//! `updated_at`?
//!
//! The probe is pure read-only: it takes a snapshot of the harness state
//! and a snapshot of the ledger and returns the recurrences it sees. The
//! caller (`auto_refine_trigger` in the next commit) then decides what to
//! do with each hit — revert the entry, flag it for a stronger fix, or
//! surface it to the operator.

use std::collections::{BTreeSet, HashMap};

use super::planner::{RefinementProposal, rollback_proposal};
use super::{HarnessEntry, HarnessState, RefinementKind, RefinementResult};

/// One entry's fingerprint recurred after the entry landed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RecurrenceHit {
    pub entry_id: String,
    pub entry_kind: RefinementKind,
    pub entry_updated_at: String,
    pub fingerprint_id: String,
    /// The ledger's recorded `last_seen_at` for the fingerprint (ISO).
    pub last_seen_at: String,
    /// The ledger's `count` for the fingerprint at probe time. Not scoped
    /// to "since the entry's `updated_at`" (the ledger does not keep
    /// per-interval counts); the caller uses it as a magnitude signal.
    pub total_count: u64,
}

/// Each `(fingerprint_id → (last_seen_at, count))`. The signature keeps the
/// probe independent of `pa-ledger` (which depends on `pa-core`, so the
/// crate graph forbids the reverse import): a caller that holds a
/// `pa_ledger::ledger::FailureLedger` builds the map with a one-liner,
/// `ledger.failures.iter().map(|(id, rec)| (id.as_str(), FingerprintState {
/// last_seen_at: rec.last_seen_at.clone(), count: rec.count })).collect()`,
/// and the probe stays cheap and stateless.
pub type FingerprintObservations<'a> = HashMap<&'a str, FingerprintState>;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FingerprintState {
    pub last_seen_at: String,
    pub count: u64,
}

/// Walk `state`'s entries and return every `(entry, fingerprint)` pair whose
/// ledger observation is strictly later than the entry's `updated_at`.
///
/// The compare is ASCII-lexicographic on ISO-8601 timestamps — correct for
/// `YYYY-MM-DDTHH:MM:SSZ`-style strings the rest of the harness uses, and
/// does not depend on a date parser.
#[must_use]
pub fn probe_recurrence(
    state: &HarnessState,
    observations: &FingerprintObservations<'_>,
) -> Vec<RecurrenceHit> {
    let mut hits = Vec::new();
    for (kind, entries) in &state.entries {
        for entry in entries.values() {
            collect_hits(*kind, entry, observations, &mut hits);
        }
    }
    hits
}

fn collect_hits(
    kind: RefinementKind,
    entry: &HarnessEntry,
    observations: &FingerprintObservations<'_>,
    out: &mut Vec<RecurrenceHit>,
) {
    for fingerprint in &entry.targets_fingerprints {
        let Some(state) = observations.get(fingerprint.as_str()) else {
            continue;
        };
        if state.last_seen_at.as_str() <= entry.updated_at.as_str() {
            continue;
        }
        out.push(RecurrenceHit {
            entry_id: entry.id.clone(),
            entry_kind: kind,
            entry_updated_at: entry.updated_at.clone(),
            fingerprint_id: fingerprint.clone(),
            last_seen_at: state.last_seen_at.clone(),
            total_count: state.count,
        });
    }
}

/// One revert the caller can apply: the rollback-shape proposal (from
/// [`rollback_proposal`]), the originating refinement result's id, and the
/// hits that motivated it (so the recorded `reason` text can cite them).
#[derive(Debug, Clone, PartialEq)]
pub struct RecurrenceRevertPlan {
    pub refinement_result_id: String,
    pub proposal: RefinementProposal,
    pub motivating_hits: Vec<RecurrenceHit>,
}

/// Plan the reverts: for each `RecurrenceHit`, find the latest
/// [`RefinementResult`] in `history` whose applied edits created or
/// updated the recurred entry, then build one rollback proposal per such
/// result (groups hits that trace to the same result so reverts stay
/// coherent). A hit whose entry is not in the history is skipped — a
/// recurrence of an entry that was never refined has nothing to revert.
#[must_use]
pub fn plan_recurrence_reverts(
    hits: &[RecurrenceHit],
    history: &[RefinementResult],
) -> Vec<RecurrenceRevertPlan> {
    // Group hits by the refinement result that produced the entry (if
    // any). An entry may appear in several results; pick the newest that
    // touched it — that is the one whose edits the rollback must undo.
    let mut by_result: HashMap<String, Vec<RecurrenceHit>> = HashMap::new();
    for hit in hits {
        let Some(result) = latest_result_for_entry(&hit.entry_id, hit.entry_kind, history) else {
            continue;
        };
        by_result
            .entry(result.id.clone())
            .or_default()
            .push(hit.clone());
    }
    // Stable output: sort by result id, then hits by (entry_id,
    // fingerprint_id), so two callers with the same inputs see the same
    // plan (downstream logging benefits too).
    let mut plans: Vec<RecurrenceRevertPlan> = by_result
        .into_iter()
        .filter_map(|(result_id, mut motivating_hits)| {
            motivating_hits.sort_by(|a, b| {
                (&a.entry_id, &a.fingerprint_id).cmp(&(&b.entry_id, &b.fingerprint_id))
            });
            let result = history.iter().find(|item| item.id == result_id)?;
            let mut proposal = rollback_proposal(result);
            proposal.rationale = recurrence_rationale(&motivating_hits, &result_id);
            Some(RecurrenceRevertPlan {
                refinement_result_id: result_id,
                proposal,
                motivating_hits,
            })
        })
        .collect();
    plans.sort_by(|a, b| a.refinement_result_id.cmp(&b.refinement_result_id));
    plans
}

fn latest_result_for_entry<'a>(
    entry_id: &str,
    kind: RefinementKind,
    history: &'a [RefinementResult],
) -> Option<&'a RefinementResult> {
    history.iter().rev().find(|result| {
        result
            .applied_edits
            .iter()
            .any(|edit| edit.applied && edit.kind == kind && edit.id == entry_id)
    })
}

fn recurrence_rationale(hits: &[RecurrenceHit], result_id: &str) -> String {
    let distinct_fingerprints: BTreeSet<&str> =
        hits.iter().map(|hit| hit.fingerprint_id.as_str()).collect();
    format!(
        "Recurrence revert: refinement {result_id} targeted {} fingerprint(s) that have reoccurred in the failure ledger ({}).",
        distinct_fingerprints.len(),
        distinct_fingerprints
            .into_iter()
            .take(5)
            .collect::<Vec<_>>()
            .join(", "),
    )
}
