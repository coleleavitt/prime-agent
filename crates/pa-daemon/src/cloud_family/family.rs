//! The nuclear-family reach policy for cross-boundary cloud family
//! traffic (TS `agent-messages.ts` `familyCatalogEntry` /
//! `agentFamilyRelationship` / `assertAgentFamilyReach`): the pure edge
//! semantics the delivery seam asserts with, over the same persisted
//! parent-edge snapshots the local family catalog builds on. Family
//! membership derives from the recorded edges alone — never from names —
//! so a cloud row's family view can never cross families on a name
//! collision.

use std::path::Path;

use pa_core::session_engine::agent_messaging::AgentFamilyRelationship;
use pa_types::daemon::agent_roster::classify_summary_value;
use pa_types::daemon::cloud::{CloudFamilyRow, CloudFamilyRowStatus};
use serde_json::Value;

use crate::lease::canonical_session_path;

/// TS `AGENT_FAMILY_REACH_ERROR`: the refusal a cross-boundary send earns
/// when the target is outside the source's nuclear family.
pub const AGENT_FAMILY_REACH_ERROR: &str =
    "Agent reach is limited to parent, siblings, and children";

/// TS `familyCatalogEntry`: one roster summary's family-identity snapshot.
/// Depths are absolute (`rlmDepth`, defaulting to the parent-edge depth);
/// parent linkage rides the persisted session id / session path only when
/// the entry sits below the root; paths are canonical so an alias of the
/// same session file resolves to one parent.
#[must_use]
pub fn family_row_from_summary(summary: &Value) -> CloudFamilyRow {
    let non_empty = |key: &str| {
        summary
            .get(key)
            .and_then(Value::as_str)
            .filter(|value| !value.is_empty())
    };
    let depth = summary
        .get("rlmDepth")
        .and_then(Value::as_u64)
        .unwrap_or_else(|| {
            usize::from(non_empty("parentSessionPath").is_some())
                .try_into()
                .unwrap_or(0)
        });
    let status = match summary.get("rosterStatus").and_then(Value::as_str) {
        Some("running") => CloudFamilyRowStatus::Running,
        Some("idle") => CloudFamilyRowStatus::Idle,
        Some("inactive") => CloudFamilyRowStatus::Inactive,
        _ => row_status(classify_summary_value(summary, false)),
    };
    CloudFamilyRow {
        id: non_empty("sessionId").unwrap_or_default().to_string(),
        name: non_empty("sessionName").map(str::to_string),
        depth,
        status,
        parent_session_id: (depth > 0)
            .then(|| non_empty("parentSessionId").map(str::to_string))
            .flatten(),
        parent_session_path: (depth > 0)
            .then(|| {
                non_empty("parentSessionPath").map(|path| {
                    canonical_session_path(Path::new(path))
                        .to_string_lossy()
                        .to_string()
                })
            })
            .flatten(),
        session_path: non_empty("sessionFile").map(|path| {
            canonical_session_path(Path::new(path))
                .to_string_lossy()
                .to_string()
        }),
    }
}

/// Map the roster status formula output onto the wire row status (the
/// two vocabularies are the same three states).
fn row_status(status: pa_types::daemon::agent_roster::AgentRosterStatus) -> CloudFamilyRowStatus {
    match status {
        pa_types::daemon::agent_roster::AgentRosterStatus::Running => CloudFamilyRowStatus::Running,
        pa_types::daemon::agent_roster::AgentRosterStatus::Idle => CloudFamilyRowStatus::Idle,
        pa_types::daemon::agent_roster::AgentRosterStatus::Inactive => {
            CloudFamilyRowStatus::Inactive
        }
    }
}

/// TS `isAgentFamilyParent`: `child`'s recorded parent edge names `parent`
/// (by session id, or by matching session path).
fn is_family_parent(parent: &CloudFamilyRow, child: &CloudFamilyRow) -> bool {
    child
        .parent_session_path
        .as_deref()
        .is_some_and(|path| parent.session_path.as_deref() == Some(path))
        || child
            .parent_session_id
            .as_deref()
            .is_some_and(|id| parent.id == id)
}

/// TS `agentFamilyRelationship`: the pure nuclear-family classification.
/// `None` means unrelated (or self); the delivery seam refuses the send
/// with [`AGENT_FAMILY_REACH_ERROR`] when the target answers `None`.
#[must_use]
pub fn agent_family_relationship(
    current: &CloudFamilyRow,
    target: &CloudFamilyRow,
) -> Option<AgentFamilyRelationship> {
    if current.id == target.id {
        return None;
    }
    if is_family_parent(target, current) {
        return Some(AgentFamilyRelationship::Parent);
    }
    if is_family_parent(current, target) {
        return Some(AgentFamilyRelationship::Child);
    }
    if current.depth == target.depth && same_family_parent(current, target) {
        return Some(AgentFamilyRelationship::Sibling);
    }
    None
}

/// TS `sameAgentFamilyParent` with the `[current, target]` catalog: two
/// entries share a parent when their recorded parent edges agree — by
/// path, by persisted session id, or by the mixed-identifier pair one of
/// the two entries itself proves (one side records the shared parent by
/// id and the other by path, and the pair resolves them to one parent).
/// Two parentless root entries are each other's siblings.
fn same_family_parent(left: &CloudFamilyRow, right: &CloudFamilyRow) -> bool {
    if let (Some(left_parent), Some(right_parent)) = (
        left.parent_session_path.as_deref(),
        right.parent_session_path.as_deref(),
    ) && left_parent == right_parent
    {
        return true;
    }
    if let (Some(left_parent), Some(right_parent)) = (
        left.parent_session_id.as_deref(),
        right.parent_session_id.as_deref(),
    ) && left_parent == right_parent
    {
        return true;
    }
    let has_catalog_parent_pair = |parent_session_id: &str, parent_session_path: &str| {
        [left, right].iter().any(|entry| {
            (entry.id == parent_session_id
                && entry.session_path.as_deref() == Some(parent_session_path))
                || (entry.parent_session_id.as_deref() == Some(parent_session_id)
                    && entry.parent_session_path.as_deref() == Some(parent_session_path))
        })
    };
    if let (Some(left_parent_id), Some(right_parent_path)) = (
        left.parent_session_id.as_deref(),
        right.parent_session_path.as_deref(),
    ) && has_catalog_parent_pair(left_parent_id, right_parent_path)
    {
        return true;
    }
    if let (Some(right_parent_id), Some(left_parent_path)) = (
        right.parent_session_id.as_deref(),
        left.parent_session_path.as_deref(),
    ) && has_catalog_parent_pair(right_parent_id, left_parent_path)
    {
        return true;
    }
    left.depth == 0
        && right.depth == 0
        && left.parent_session_path.is_none()
        && right.parent_session_path.is_none()
        && left.parent_session_id.is_none()
        && right.parent_session_id.is_none()
}
