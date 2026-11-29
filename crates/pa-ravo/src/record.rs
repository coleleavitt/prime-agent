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
