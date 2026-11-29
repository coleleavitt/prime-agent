//! The agent-roster vocabulary shared by the supervisor's roster store and every viewing surface
//! (TS
//! `agent-roster.ts`): the one status formula, the agent-id formula, and the wire entry shape.

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::JsonMap;

/// One status formula output. Surfaces adapt their inputs and never reimplement the
/// classification.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum AgentRosterStatus {
    Running,
    Idle,
    Inactive,
}

/// The inputs to the status formula (TS `AgentStatusInput`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AgentStatusInput {
    /// A live runtime exists for the agent.
    pub resident: bool,
    /// An admitted child run whose session has not materialized yet.
    pub queued_child: bool,
    /// Actively working: streaming or running tools/bash.
    pub busy: bool,
}

/// The one status formula (TS `classifyAgentStatus`).
#[must_use]
pub fn classify_agent_status(input: AgentStatusInput) -> AgentRosterStatus {
    if input.queued_child {
        return AgentRosterStatus::Running;
    }
    if !input.resident {
        return AgentRosterStatus::Inactive;
    }
    if input.busy {
        AgentRosterStatus::Running
    } else {
        AgentRosterStatus::Idle
    }
}

/// Classify one session summary (TS `classifySessionRosterStatus`): a resident session is busy when
/// its activity is `working` or the session reports an active turn.
#[must_use]
pub fn classify_session_roster_status(
    resident: bool,
    activity: &str,
    session_active: bool,
    queued_child: bool,
) -> AgentRosterStatus {
    classify_agent_status(AgentStatusInput {
        resident,
        queued_child,
        busy: activity == "working" || session_active,
    })
}

/// Classify a summary in its wire (JSON) form: `Value` in, status out.
pub fn classify_summary_value(summary: &Value, queued_child: bool) -> AgentRosterStatus {
    let resident = summary
        .get("activeSessionId")
        .is_some_and(|id| !id.is_null() && id.as_str() != Some(""));
    let activity = summary
        .get("activity")
        .and_then(Value::as_str)
        .unwrap_or("idle");
    let session_active = summary
        .get("isSessionActive")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    classify_session_roster_status(resident, activity, session_active, queued_child)
}

/// The roster agent id (TS `rosterAgentIdForSummary`): child ids are unique only per parent, so the
/// parent key qualifies them daemon-wide; top-level sessions key by session id. The caller passes
/// the parent path already canonicalized.
#[must_use]
pub fn roster_agent_id(
    session_id: &str,
    runtime_kind: &str,
    rlm_child_id: Option<&str>,
    parent_key: Option<&str>,
) -> String {
    if runtime_kind == "subagent"
        && let Some(child_id) = rlm_child_id
    {
        // No-session parents have no path; their live parent id disambiguates.
        return match parent_key {
            Some(key) if !key.is_empty() => format!("{key}#{child_id}"),
            _ => child_id.to_string(),
        };
    }
    session_id.to_string()
}

/// The roster agent id for a summary in its wire (JSON) form.
pub fn roster_agent_id_for_summary(summary: &Value) -> String {
    let session_id = summary
        .get("sessionId")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let runtime_kind = summary
        .get("runtimeKind")
        .and_then(Value::as_str)
        .unwrap_or("top-level");
    let child_id = summary.get("rlmChildId").and_then(Value::as_str);
    let parent_key = summary
        .get("parentSessionPath")
        .and_then(Value::as_str)
        .filter(|path| !path.is_empty())
        .or_else(|| {
            summary
                .get("parentActiveSessionId")
                .and_then(Value::as_str)
                .filter(|id| !id.is_empty())
        });
    roster_agent_id(session_id, runtime_kind, child_id, parent_key)
}

/// View-specific labels for the shared activity branch table below (TS `SessionActivityOptions`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionActivityOptions {
    /// Label for a row with an armed heartbeat (no next-run timer here).
    pub heartbeat_label: String,
    /// Fallback when no branch fires (agents view: "needs input"; sessions
    /// table: empty, its status column already says idle).
    pub idle_label: String,
}

/// The one activity branch table: what a session is doing right now, read from the wire summary's
/// runtime flags. The agents view status label and the CLI sessions table activity column both
/// derive from it. The TS action branch rides with the agents-view port (roster rows carry an empty
/// action snapshot); `statusLabel` and `lastHeardFromAt` stay with the caller.
pub fn session_activity_detail(summary: &Value, options: &SessionActivityOptions) -> String {
    let str_field = |name: &str| summary.get(name).and_then(Value::as_str);
    let active = |name: &str| summary.get(name).and_then(Value::as_bool) == Some(true);
    // A non-ready worker cannot report fresh runtime flags; its state is the row's story. A
    // ledger-marked row keeps the mark out of the activity (its surface shows it as the status).
    if let Some(worker_state) = str_field("workerState")
        && str_field("statusLabel").is_none()
        && worker_state != "ready"
    {
        return worker_state.to_string();
    }
    if summary
        .get("isCompacting")
        .and_then(Value::as_bool)
        .unwrap_or(false)
    {
        return "compacting".to_string();
    }
    if summary
        .get("isStreaming")
        .and_then(Value::as_bool)
        .unwrap_or(false)
    {
        return if active("isRunningTools") {
            "running tools"
        } else {
            "thinking"
        }
        .to_string();
    }
    // Tool/bash activity classifies the session as running; the label must
    // agree with that classification instead of claiming it needs input.
    if active("isRunningTools") {
        return "running tools".to_string();
    }
    if active("isBashRunning") {
        return "running bash".to_string();
    }
    // The session's own turn ended, but its subagents still work: the
    // worker reports `activity: "working"` for it, and the label says why.
    if active("hasRunningSubagents") {
        return "subagents running".to_string();
    }
    // A subagent whose turn ended to wait for its own background job: the
    // job's end wakes it (a top-level session's long-lived job, a dev server,
    // is not a wait).
    if str_field("runtimeKind") == Some("subagent") && active("hasRunningBackgroundJobs") {
        return "waiting on a background job".to_string();
    }
    if str_field("lifecycle") == Some("archived") {
        return "archived".to_string();
    }
    if summary
        .get("hasActiveHeartbeat")
        .and_then(Value::as_bool)
        .unwrap_or(false)
    {
        return options.heartbeat_label.clone();
    }
    if str_field("runtimeKind") == Some("subagent") && active("repliedSinceTask") {
        return "replied".to_string();
    }
    if str_field("activity") == Some("working") {
        return "working".to_string();
    }
    if str_field("taskState") == Some("error") {
        return "error".to_string();
    }
    if str_field("taskState") == Some("completed") {
        return "completed".to_string();
    }
    options.idle_label.clone()
}

/// One roster entry: the slim session summary with the supervisor's classification;
/// `statusLabel`/`lastHeardFromAt` only for exceptional states (viewers key on their
/// presence).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AgentRosterEntry {
    pub agent_id: String,
    /// `true` marks an admitted child run whose session has not materialized yet.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub queued_child: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub seeded_cwd: Option<bool>,
    /// The slim session summary (without `streamingMessage`/ `sessionActions`/`diagnostics`).
    pub summary: Value,
    pub status: AgentRosterStatus,
    /// `queued` / `recovering` / `failed` (TS `statusLabel`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status_label: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_heard_from_at: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub worker_id: Option<String>,
    #[serde(flatten)]
    pub rest: JsonMap,
}

/// The slim summary a worker reports for the roster (TS `workerRosterEntryFromSummary`).
#[must_use]
pub fn slim_roster_summary(summary: Value) -> Value {
    let mut summary = summary;
    if let Value::Object(map) = &mut summary {
        map.remove("streamingMessage");
        map.remove("sessionActions");
        map.remove("diagnostics");
    }
    summary
}
