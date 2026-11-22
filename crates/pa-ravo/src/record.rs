//! The gate report as a refinement result records it (`RefinementResult.ravo`
//! in the session audit row and the harness histories).
//!
//! The live report carries the authorization's whole next RAVO state: every
//! champion of the lineage with its full artifact, the opponent pool and every
//! evaluated proposal id. That state is the harness store's `ravo` key, saved
//! there on the same commit; repeating it in each history row made a row grow
//! with the length of the lineage (and the history file with its square). The
//! record keeps the state by reference instead: the champion id and the sizes
//! of the lineage, the pool and the evaluated ids. The lineage itself stays
//! readable from the rows, each certificate naming its proposal and the
//! previous champion.
//!
//! The certificate's criteria drop the dormant failure opponents (a
//! fingerprint that is not recurring passes without being judged), counted in
//! `dormantCriteria`; every criterion that was judged, failed or counted as
//! missed stays.
//!
//! Readers of the history take only `missedCriteria` and the edits from the
//! report, so rows written before this change and rows in this form read
//! alike; [`compact_ravo_report_record`] rewrites an old row's report in place.

use serde_json::{Map, Value};

use crate::authority::failure_opponent_fingerprint;
use crate::gate::RavoGateReport;

/// The authorization key that replaces `nextState` in a recorded report.
pub const RAVO_NEXT_STATE_REF_KEY: &str = "nextStateRef";

/// The certificate key counting the dormant criteria a record left out.
pub const RAVO_DORMANT_CRITERIA_KEY: &str = "dormantCriteria";

/// The report in its recorded form (see the module docs).
#[must_use]
pub fn ravo_report_record(report: &RavoGateReport) -> Value {
    let mut value = serde_json::to_value(report).unwrap_or(Value::Null);
    compact_ravo_report_record(&mut value);
    value
}

/// Rewrite a recorded report (a row's `ravo` value) to the recorded form:
/// the authorization's `nextState` becomes a `nextStateRef`, and the
/// certificate's dormant criteria are counted instead of listed. Returns
/// whether anything changed; a report already in this form, or one without
/// an authorization, is left as it is.
pub fn compact_ravo_report_record(report: &mut Value) -> bool {
    let active: Vec<String> = report
        .get("failureOpponents")
        .and_then(Value::as_array)
        .map(|ids| {
            ids.iter()
                .filter_map(Value::as_str)
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default();
    let Some(authorization) = report
        .get_mut("authorization")
        .and_then(Value::as_object_mut)
    else {
        return false;
    };
    let mut changed = false;
    if let Some(next_state) = authorization.remove("nextState") {
        authorization.insert(
            RAVO_NEXT_STATE_REF_KEY.to_string(),
            next_state_reference(&next_state),
        );
        changed = true;
    }
    if let Some(certificate) = authorization
        .get_mut("certificate")
        .and_then(Value::as_object_mut)
    {
        changed |= drop_dormant_criteria(certificate, &active);
    }
    changed
}

/// The state by reference: the champion and the sizes of what the harness
/// store holds in full.
fn next_state_reference(state: &Value) -> Value {
    let length = |value: Option<&Value>| value.and_then(Value::as_array).map_or(0, Vec::len);
    let mut reference = Map::new();
    reference.insert(
        "championId".to_string(),
        state.get("championId").cloned().unwrap_or(Value::Null),
    );
    reference.insert(
        "lineageDepth".to_string(),
        Value::from(length(state.get("lineage"))),
    );
    reference.insert(
        "opponentCount".to_string(),
        Value::from(length(
            state
                .get("opponents")
                .and_then(|opponents| opponents.get("criteria")),
        )),
    );
    reference.insert(
        "evaluatedProposalCount".to_string(),
        Value::from(length(state.get("evaluatedProposalIds"))),
    );
    Value::Object(reference)
}

/// Leave out the failure opponents that were not recurring: they pass
/// unjudged and count for nothing. Returns whether any was left out.
fn drop_dormant_criteria(certificate: &mut Map<String, Value>, active: &[String]) -> bool {
    let Some(criteria) = certificate
        .get_mut("criteria")
        .and_then(Value::as_array_mut)
    else {
        return false;
    };
    let before = criteria.len();
    criteria.retain(|criterion| !is_dormant_criterion(criterion, active));
    let dropped = before - criteria.len();
    if dropped == 0 {
        return false;
    }
    let earlier = certificate
        .get(RAVO_DORMANT_CRITERIA_KEY)
        .and_then(Value::as_u64)
        .unwrap_or(0);
    certificate.insert(
        RAVO_DORMANT_CRITERIA_KEY.to_string(),
        Value::from(earlier + dropped as u64),
    );
    true
}

fn is_dormant_criterion(criterion: &Value, active: &[String]) -> bool {
    let Some(id) = criterion.get("criterionId").and_then(Value::as_str) else {
        return false;
    };
    failure_opponent_fingerprint(id).is_some()
        && !active.iter().any(|active| active == id)
        && criterion.get("status").and_then(Value::as_str) == Some("pass")
        && criterion.get("countedAsMissed").and_then(Value::as_bool) != Some(true)
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::authority::{
        AssistedRavoObservation,
        AuthorityInput,
        UnclaimedCommitPolicy,
        authorize_assisted_ravo,
        empty_assisted_ravo_state,
    };
    use crate::gate::{RAVO_DEFAULT_CONFIG, RavoDecision, RefereeCounts};
    use crate::reducer::{GateStatus, RavoChampion, RavoCriterion, RavoState};

    const ACTIVE: &str = "failure:00000000000000aa";

    fn artifact(index: usize) -> Value {
        json!({
            "summary": format!("checkpoint {index}"),
            "rationale": "x".repeat(2_000),
            "expectedOutcome": "recall",
            "edits": [{
                "action": "create",
                "kind": "memory",
                "id": format!("checkpoint-{index}"),
                "title": "Checkpoint",
                "content": "y".repeat(3_000),
            }],
        })
    }

    /// A state `depth` champions deep whose pool holds 40 dormant failure
    /// opponents and one recurring one.
    fn state(depth: usize) -> RavoState {
        let mut state = empty_assisted_ravo_state();
        for index in 0..40 {
            state
                .opponents
                .criteria
                .push(RavoCriterion::seeded(&format!("failure:{index:016x}")));
        }
        state.opponents.criteria.push(RavoCriterion::seeded(ACTIVE));
        for index in 0..depth {
            state.lineage.push(RavoChampion {
                proposal_id: format!("refine-{index:04}"),
                parent_id: index
                    .checked_sub(1)
                    .map(|parent| format!("refine-{parent:04}")),
                score: 80,
                artifact: artifact(index),
                missed_criterion_ids: Vec::new(),
                claimed_fingerprints: None,
                provisional: None,
                extra: Map::new(),
            });
            state
                .evaluated_proposal_ids
                .push(format!("refine-{index:04}"));
        }
        state.champion_id = depth.checked_sub(1).map(|last| format!("refine-{last:04}"));
        state
    }

    fn report(depth: usize) -> RavoGateReport {
        let state = state(depth);
        let artifact = artifact(depth);
        let baseline = json!({ "entries": [] });
        let failure_opponents = vec![ACTIVE.to_string()];
        let authorization = authorize_assisted_ravo(&AuthorityInput {
            proposal_id: "refine-next",
            artifact: &artifact,
            baseline: &baseline,
            fast_score: 100,
            observation: AssistedRavoObservation {
                status: GateStatus::Pass,
                score: Some(90),
                detail: Some("z".repeat(400)),
                failed_criteria: Some(Vec::new()),
                addressed_fingerprints: Vec::new(),
            },
            state: Some(&state),
            config: RAVO_DEFAULT_CONFIG,
            failure_opponents: &failure_opponents,
            referee_verdicts: &[],
            turn: Some(10),
            turn_clock: None,
            observation_window_turns: 20,
            unclaimed_commit: UnclaimedCommitPolicy::Unmeasured,
        });
        RavoGateReport {
            fast_score: 100,
            best_score: 80,
            epsilon: 1,
            screen_threshold: 50,
            deep_tolerance: 10,
            failure_opponents,
            decision: RavoDecision::Commit,
            deep_score: 90,
            missed_criteria: Vec::new(),
            missed_weight: 0,
            addressed_fingerprints: Vec::new(),
            referee_verdicts: Some(Vec::new()),
            rationale: "fine".to_string(),
            judge_error: None,
            authorization: Some(authorization),
            measurable: false,
            referee_counts: RefereeCounts::default(),
        }
    }

    fn size(value: &Value) -> usize {
        serde_json::to_string(value).unwrap().len()
    }

    /// The recorded report is the same size one champion deep and forty
    /// deep; the full report grows by every ancestor's artifact.
    #[test]
    fn a_record_does_not_grow_with_the_lineage() {
        let shallow = report(1);
        let deep = report(40);
        let full_growth = size(&serde_json::to_value(&deep).unwrap())
            - size(&serde_json::to_value(&shallow).unwrap());
        assert!(
            full_growth > 39 * 5_000,
            "the full report embeds the lineage"
        );
        let shallow_record = ravo_report_record(&shallow);
        let deep_record = ravo_report_record(&deep);
        // Only the digits of the counts and the champion id differ.
        assert!(
            size(&deep_record).abs_diff(size(&shallow_record)) <= 8,
            "{} vs {}",
            size(&deep_record),
            size(&shallow_record)
        );
        assert!(size(&deep_record) < 6_000, "{}", size(&deep_record));
        assert_eq!(
            deep_record["authorization"][RAVO_NEXT_STATE_REF_KEY],
            json!({
                "championId": "refine-0039",
                "lineageDepth": 40,
                "opponentCount": 46,
                "evaluatedProposalCount": 40
            })
        );
        assert!(deep_record["authorization"].get("nextState").is_none());
    }

    /// Dormant failure opponents are counted; the recurring one, the
    /// assisted criteria and the rest of the report stay as they were.
    #[test]
    fn a_record_counts_dormant_criteria_and_keeps_the_rest() {
        let report = report(3);
        let full = serde_json::to_value(&report).unwrap();
        let record = ravo_report_record(&report);
        let ids = |value: &Value| -> Vec<String> {
            value["authorization"]["certificate"]["criteria"]
                .as_array()
                .unwrap()
                .iter()
                .map(|criterion| criterion["criterionId"].as_str().unwrap().to_string())
                .collect()
        };
        let kept: Vec<String> = ids(&full)
            .into_iter()
            .filter(|id| failure_opponent_fingerprint(id).is_none() || id == ACTIVE)
            .collect();
        assert_eq!(ids(&record), kept);
        assert!(kept.iter().any(|id| id == ACTIVE));
        assert_eq!(
            record["authorization"]["certificate"][RAVO_DORMANT_CRITERIA_KEY],
            json!(40)
        );
        let mut rest = record.clone();
        let mut full_rest = full;
        for value in [&mut rest, &mut full_rest] {
            value.as_object_mut().unwrap().remove("authorization");
        }
        assert_eq!(rest, full_rest);
        for key in ["authorized", "proposalDigest", "baselineDigest"] {
            assert_eq!(
                record["authorization"][key],
                serde_json::to_value(&report).unwrap()["authorization"][key]
            );
        }
    }

    /// An old row's report compacts to exactly what the writer records now,
    /// and compacting again changes nothing.
    #[test]
    fn compacting_an_old_report_matches_the_writer_and_is_idempotent() {
        let report = report(5);
        let mut old = serde_json::to_value(&report).unwrap();
        assert!(compact_ravo_report_record(&mut old));
        assert_eq!(old, ravo_report_record(&report));
        assert!(!compact_ravo_report_record(&mut old));
        let mut bare = json!({ "missedCriteria": ["failure:ab"] });
        assert!(!compact_ravo_report_record(&mut bare));
        assert_eq!(bare, json!({ "missedCriteria": ["failure:ab"] }));
    }
}
