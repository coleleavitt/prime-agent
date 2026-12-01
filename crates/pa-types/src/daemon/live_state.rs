//! What a session is doing right now, apart from its transcript: the `live_state` session event
//! and the attach snapshot's `liveState`. A client renders "working", the running tool and a
//! pending question from it without replaying the turn's events.

use serde::{Deserialize, Serialize};

/// The session event type carrying a [`DaemonLiveState`] (`{"type": "live_state", "state": ..}`).
/// The worker emits it only when the state changed.
pub const LIVE_STATE_EVENT: &str = "live_state";

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DaemonLiveState {
    /// A turn is in flight.
    pub running: bool,
    pub compacting: bool,
    /// The most recently started tool call that has not ended.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool: Option<DaemonLiveTool>,
    /// What the session waits on the user for (a permission question, a feature's pending
    /// question), as the line a status surface shows.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub waiting_on_user: Option<String>,
    /// The session's RLM children that have not settled.
    pub running_subagents: u32,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DaemonLiveTool {
    pub tool_call_id: String,
    pub tool_name: String,
    /// Unix milliseconds.
    pub started_at: u64,
}
