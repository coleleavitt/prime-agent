//! The guest command executor: settles every claimed command.
//!
//! Inference credential posture (the offline-turn hard gate): this
//! slice wires NO credential source at all. Turn-facing commands settle
//! as an explicit failure instead of reaching for any real credential.
//! A safe guest inference credential mechanism (a guest-lifetime,
//! revocable, wallet-bound-key) is a platform prerequisite that does not
//! exist yet; until it does, live inference stays disabled here.

use pa_types::daemon::cloud::CloudCommandRequest;

use crate::cloud_guest::dispatch::{GuestDispatchOutcome, GuestSessionSnapshot};

/// The explicit refusal every turn-facing command settles with while
/// no safe guest inference credential exists (honest unsupported, not
/// a stubbed success).
pub const INFERENCE_DISABLED_MESSAGE: &str = "guest inference credential wiring is disabled in this slice: no safe delegated-credential mechanism exists yet";

/// The command executor for the resident guest.
pub struct GuestExecutor {
    cwd: String,
    model: Option<String>,
}

impl GuestExecutor {
    /// The executor from the guest environment: the workspace is the
    /// session's cwd; no credential env is read, ever.
    pub fn from_env(env: &crate::cloud_guest::CloudGuestEnv) -> Self {
        Self {
            cwd: env.workspace_dir.display().to_string(),
            model: env.model.clone(),
        }
    }

    /// Settle one claimed command.
    pub fn dispatch(request: CloudCommandRequest) -> GuestDispatchOutcome {
        match request {
            // Sequential claims mean the dispatch loop itself is the
            // single-flight surface: an abort arriving through the queue
            // finds nothing to abort and settles as a no-op completion.
            CloudCommandRequest::OpenSession { prompt: None, .. }
            | CloudCommandRequest::Abort
            | CloudCommandRequest::Release => GuestDispatchOutcome::Completed { result: None },
            CloudCommandRequest::OpenSession {
                prompt: Some(prompt),
                ..
            } if prompt.is_empty() => GuestDispatchOutcome::Completed { result: None },
            CloudCommandRequest::OpenSession { .. }
            | CloudCommandRequest::Prompt { .. }
            | CloudCommandRequest::Steer { .. }
            | CloudCommandRequest::FollowUp { .. }
            | CloudCommandRequest::SetModel { .. }
            | CloudCommandRequest::SetThinkingLevel { .. }
            | CloudCommandRequest::SetSessionName { .. }
            | CloudCommandRequest::Compact { .. }
            | CloudCommandRequest::SendMessage { .. }
            | CloudCommandRequest::CancelChild { .. }
            | CloudCommandRequest::DeleteChild { .. }
            | CloudCommandRequest::ExtensionUiResponse { .. }
            | CloudCommandRequest::FamilyRosterResult { .. }
            | CloudCommandRequest::AgentMessageResult { .. } => GuestDispatchOutcome::Failed {
                error: Some(INFERENCE_DISABLED_MESSAGE.to_string()),
            },
        }
    }

    /// The session-facing snapshot (cwd, model) for protocol snapshots.
    pub fn snapshot(&self) -> GuestSessionSnapshot {
        GuestSessionSnapshot {
            cwd: self.cwd.clone(),
            model: self.model.clone(),
        }
    }
}
