//! Daemon wire protocol (TS `daemon-protocol.ts`, `daemon-worker-protocol.ts`): the local JSONL
//! transport between clients (TUI/CLI), the supervisor, and per-session workers; shapes match the
//! TS
//! wire exactly, payloads owned by other subsystems ride as opaque [`Value`]s.

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::JsonMap;
use crate::session::AgentMessage;

pub const DAEMON_PROTOCOL_NAME: &str = "prime-agent.daemon";
/// Worker-side request budget for `list_agent_peers` (TS #2516
/// `AGENT_PEER_LIST_REQUEST_TIMEOUT_MS`): the supervisor's mesh refresh
/// for that command must answer well inside this window (its own budget
/// is half of it, the supervisor's `REMOTE_MESH_PEERS_REFRESH_WAIT`).
pub const AGENT_PEER_LIST_REQUEST_TIMEOUT_MS: u64 = 5_000;
/// Protocol 8 adds the attach replay contract ([`EVENT_REPLAY_CAPABILITY`]) and the live
/// session state ([`DaemonLiveState`]); a protocol-7 client still attaches as before.
pub const DAEMON_PROTOCOL_VERSION: u64 = 8;
/// The oldest client protocol the daemon serves: protocol 8 only added opt-in surfaces.
pub const DAEMON_MIN_CLIENT_PROTOCOL_VERSION: u64 = 7;
/// Revision 31: an attach with a resume cursor replays the missed session events
/// (`replayEvents`), the attach summary carries the in-progress `streamingMessage`, and the
/// snapshot's `liveState` plus the `live_state` event report what the session is doing.
pub const DAEMON_SCHEMA_REVISION: u64 = 31;
pub const DAEMON_SCHEMA_ID: &str = "protocol-8-schema-31-3c91d7a0b6e4";

/// The attach replay contract, both a client and a server capability. A server that advertises
/// it answers an attach that carries a `resumeCursor` of the current event generation with the
/// session events after that cursor (`replayEvents`, in order, each with `meta.replayed`) and no
/// transcript; any other cursor gets the full snapshot and a [`DaemonReplayGap`] reason. A client
/// that sends it on attach is subscribed to the session's events before the worker takes the
/// snapshot, so no event falls between the snapshot and the live stream; in exchange it must drop
/// every event at or below the attach cursor of the same generation (they can arrive before the
/// attach response).
pub const EVENT_REPLAY_CAPABILITY: &str = "event_replay";

/// The `fork_export` refusal for a session without a file: the client's cue to fork in place
/// instead (upstream #1389).
pub const FORK_EXPORT_NOT_PERSISTED: &str = "Session is not persisted; fork it in place";

pub type DaemonClientId = String;
pub type DaemonCommandId = String;
pub type DaemonEventId = String;
pub type DaemonEventSequence = u64;
/// Client/server capability wire strings (closed TS unions, open on the wire, so raw strings).
pub type DaemonClientCapability = String;
pub type DaemonServerCapability = String;

/// The CLI's resource exclusions (`--no-skills`, `--no-prompt-templates`,
/// `--no-context-files`) under the TS `AgentSessionRuntimeConfig` create-config
/// names. Each drops the discovered resources of its kind while explicitly
/// passed paths (`--skill`, `--prompt-template`) still load (TS
/// `DefaultResourceLoader`). Unset flags stay off the wire.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct SessionResourceExclusions {
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub no_skills: bool,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub no_prompt_templates: bool,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub no_context_files: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DaemonProtocolInfo {
    pub name: String,
    pub version: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DaemonEventCursor {
    pub generation: String,
    pub sequence: DaemonEventSequence,
}

impl DaemonEventCursor {
    /// Whether the event at this cursor is one a client holding `held` already has: the same
    /// generation, not past it. An event of another generation is never covered.
    #[must_use]
    pub fn covered_by(&self, held: &DaemonEventCursor) -> bool {
        self.generation == held.generation && self.sequence <= held.sequence
    }
}

/// Resume cursor accepted on attach. The TS wire shape is a union (`DaemonEventCursor`, or a bare
/// `eventSequence`, each with optional `activeSessionId`); this optional-field struct accepts both
/// forms and serializes each back to its original shape.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DaemonResumeCursor {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active_session_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub generation: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sequence: Option<DaemonEventSequence>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub event_sequence: Option<DaemonEventSequence>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum DaemonReplayStatus {
    Complete,
    Partial,
    Unavailable,
}

/// Why an attach could not replay from the client's cursor; the attach answers the full snapshot
/// instead.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DaemonReplayGap {
    /// The events after the cursor no longer fit the worker's replay window.
    CursorTooOld,
    /// The cursor belongs to another event generation: an earlier worker process (its sequence
    /// lived in memory), or history the session rewrote since (compaction, tree navigation,
    /// rewind, a session replacement). A cursor without a generation is never trusted.
    GenerationChanged,
    /// The cursor is ahead of the session's last event.
    CursorAhead,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DaemonReplayInfo {
    pub status: DaemonReplayStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub from_sequence: Option<DaemonEventSequence>,
    pub to_sequence: DaemonEventSequence,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub from_cursor: Option<DaemonEventCursor>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub to_cursor: Option<DaemonEventCursor>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<DaemonReplayGap>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DaemonEventMeta {
    pub id: DaemonEventId,
    pub protocol: DaemonProtocolInfo,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active_session_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sequence: Option<DaemonEventSequence>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cursor: Option<DaemonEventCursor>,
    pub emitted_at: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub replayed: Option<bool>,
}

pub mod agent_roster;
pub mod cloud;
mod command;
pub mod framing;
pub mod herdr_env;
pub mod launch_env;
mod live_state;
mod outbound;
mod plane;
pub mod update_flow;
mod worker;

pub use command::{
    CycleDirection,
    DaemonCommand,
    DaemonCommandEnvelope,
    DaemonCommandFrameType,
    DaemonCommandWire,
    DaemonSessionLifecycle,
    ForkPosition,
    PromptInput,
    StreamingBehavior,
    TranscriptPage,
};
pub use live_state::{DaemonLiveState, DaemonLiveTool, LIVE_STATE_EVENT};
pub use outbound::{
    DaemonClosingReason,
    DaemonErrorInfo,
    DaemonEventEnvelope,
    DaemonOutbound,
    DaemonPeerTransportTicket,
    DaemonResponse,
    DaemonRuntimeIdentity,
    DaemonSavedSessionInfo,
    DaemonSessionClosedReason,
    DaemonSessionSnapshot,
    KERNEL_NOT_RUNNING_MESSAGE,
    SnapshotPurpose,
    SocketIdentity,
    UPDATE_RESTART_PREPARING_MESSAGE,
};
pub use plane::{
    DaemonCommandPlane,
    command_plane,
    is_daemon_mutating_command,
    is_session_plane_daemon_command,
    is_update_drain_command,
};
pub use update_flow::{
    PreparedMarkerExpiry,
    UPDATE_ROSTER_FORMAT_VERSION,
    UPDATE_STATUS_FORMAT_VERSION,
    UpdateHeartbeatDeliveryMode,
    UpdateHeartbeatStatus,
    UpdateId,
    UpdateIntent,
    UpdatePreparedMarker,
    UpdateProcessIdentity,
    UpdateRoster,
    UpdateRosterBinary,
    UpdateRosterHeartbeat,
    UpdateRosterInFlight,
    UpdateRosterQueue,
    UpdateRosterSession,
    UpdateRosterSessionKind,
    UpdateRosterSubagent,
    UpdateRosterSubagentStatus,
    UpdateRosterWorker,
    UpdateState,
    UpdateStatus,
    UpdateStatusCounts,
    UpdateStatusFailure,
    UpdateSupervisorIdentity,
    UpdateTimeoutBudget,
    legacy_update_restart_status,
    legacy_update_restarts_dir,
    prepared_marker_expiry,
    socket_update_dir,
    update_intent_path,
    update_marker_path,
    update_prepared_dir,
    update_restarts_dir,
    update_roster_path,
    update_status_path,
    update_transition_allowed,
};
pub use worker::{
    DAEMON_UPDATE_RESTART_FORMAT_VERSION,
    DaemonPeerCommand,
    DaemonUpdateRestartManifest,
    DaemonUpdateRestartQueue,
    DaemonUpdateRestartSession,
    DaemonWorkerCommand,
    DaemonWorkerDescriptor,
    DaemonWorkerFrameHeader,
    DaemonWorkerLifecycle,
    DaemonWorkerPeerGrant,
    DaemonWorkerRosterOutbound,
    DurableDaemonCreateCommand,
    PayloadEncoding,
};

#[cfg(test)]
mod tests {
    use super::DaemonEventCursor;

    fn cursor(generation: &str, sequence: u64) -> DaemonEventCursor {
        DaemonEventCursor {
            generation: generation.to_string(),
            sequence,
        }
    }

    #[test]
    fn an_event_is_covered_only_by_a_cursor_of_its_generation_at_or_past_it() {
        let held = cursor("g.1", 10);
        assert!(cursor("g.1", 9).covered_by(&held));
        assert!(cursor("g.1", 10).covered_by(&held));
        assert!(!cursor("g.1", 11).covered_by(&held));
        // A rewrite or another worker process starts a new generation: never a duplicate.
        assert!(!cursor("g.2", 3).covered_by(&held));
    }
}
