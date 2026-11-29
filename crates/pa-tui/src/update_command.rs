//! The `/update` command's runner seam: the TUI confirms, then the
//! download+install runs OUT-OF-BAND (the TUI stays mounted; the update
//! replaces only the on-disk binary, so the new build takes effect on
//! restart), and the outcome lands as a note row — a successful update
//! never tears this process down.

use std::pin::Pin;

/// One `/update` run's outcome: the new build's version line, or the
/// failure message for the error row.
pub type UpdateOutcome = std::result::Result<String, String>;

/// The boxed-future shape of [`UpdateCommands::run_update`].
pub type UpdateRunFuture = Pin<Box<dyn std::future::Future<Output = UpdateOutcome> + Send>>;

/// The update funnel the composition root owns: the same body
/// `prime-agent update` runs, so the two surfaces cannot diverge.
pub trait UpdateCommands: Send + Sync {
    /// Run the download+install and report the new build's version (or
    /// the failure message); the caller spawns this, and the run may
    /// take minutes.
    fn run_update(&self) -> UpdateRunFuture;
}

/// The handle the interactive options carry.
#[derive(Clone)]
pub struct UpdateCommandsHandle(pub std::sync::Arc<dyn UpdateCommands>);

impl std::fmt::Debug for UpdateCommandsHandle {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("UpdateCommandsHandle").finish()
    }
}
