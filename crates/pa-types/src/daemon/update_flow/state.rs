//! The coordinator FSM states and the legal transition table (spec §4): the single legality
//! reference shared by the coordinator driver, the status tailing of a joined coordinator, and the
//! watchdogs - a state may only move to one of its successors, and the terminal set accepts no
//! further transitions.

use serde::{Deserialize, Serialize};

/// One state of the update coordinator FSM (spec §4).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum UpdateState {
    /// Coordinator start: contending for the per-socket intent lock.
    Acquire,
    /// Another live coordinator holds the intent lock; this process relays its status.
    Join,
    /// Lock acquired; deciding between update candidate, rollback, or skip.
    Planning,
    /// Downloading and checksum-validating the release candidate.
    Downloading,
    /// Candidate extracted and validated on disk.
    Staged,
    /// `prepare_update_restart` sent; waiting for the old supervisor's ack.
    Preparing,
    /// Old supervisor acked the prepare transaction (roster durable).
    Prepared,
    /// Coordinator consumed the roster; workers are stopping gracefully.
    Stopping,
    /// All workers flushed and exited; the old supervisor is leaving.
    Stopped,
    /// Launcher symlink swap plus validation probes.
    Activating,
    /// New (or rollback) supervisor spawned; waiting for the boot hello.
    Booting,
    /// New supervisor is up; restoring sessions from the roster.
    Restoring,
    /// Boot or activation failed; the previous binary takes over (still a
    /// first-class serving end state, not an error).
    Rollback,
    /// Terminal: updated and restored.
    Complete,
    /// Terminal: no update candidate.
    Skipped,
    /// Terminal: daemon never stopped; user may retry later.
    Aborted,
    /// Terminal: supervisor down; sessions persist on disk for manual attach.
    Failed,
}

impl UpdateState {
    /// The states this one may legally move to (spec §4 transition table).
    #[must_use]
    pub fn successors(self) -> &'static [UpdateState] {
        match self {
            Self::Acquire => &[UpdateState::Join, UpdateState::Planning],
            Self::Join | Self::Complete | Self::Skipped | Self::Aborted | Self::Failed => &[],
            Self::Planning => &[
                UpdateState::Downloading,
                UpdateState::Skipped,
                UpdateState::Rollback,
            ],
            Self::Downloading => &[UpdateState::Staged, UpdateState::Aborted],
            Self::Staged => &[UpdateState::Preparing, UpdateState::Aborted],
            Self::Preparing => &[UpdateState::Prepared, UpdateState::Aborted],
            Self::Prepared => &[UpdateState::Stopping, UpdateState::Aborted],
            Self::Stopping => &[UpdateState::Stopped, UpdateState::Aborted],
            Self::Stopped => &[UpdateState::Activating, UpdateState::Rollback],
            Self::Activating => &[UpdateState::Booting, UpdateState::Rollback],
            Self::Booting => &[UpdateState::Restoring, UpdateState::Rollback],
            Self::Restoring => &[UpdateState::Complete],
            Self::Rollback => &[UpdateState::Booting, UpdateState::Failed],
        }
    }

    /// Terminal states relay a final status and never transition again.
    #[must_use]
    pub fn is_terminal(self) -> bool {
        self.successors().is_empty()
    }
}

/// Whether the coordinator FSM may move `from` to `to` (spec §4); every
/// out-of-table move is a driver bug.
#[must_use]
pub fn update_transition_allowed(from: UpdateState, to: UpdateState) -> bool {
    from.successors().contains(&to)
}
