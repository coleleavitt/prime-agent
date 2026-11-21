//! The engine's part in resume after Stop: the `resumeAfterStop` switch as
//! the session's settings read it now.
use super::AgentSessionEngine;

impl AgentSessionEngine {
    /// Whether `experimental.resumeAfterStop` is on (re-read per call, so a
    /// settings change applies to the next Stop).
    pub(crate) fn resume_after_stop_enabled(&self) -> bool {
        pa_core::settings::SettingsManager::create(self.cwd(), &self.config.agent_dir)
            .experimental()
            .resume_after_stop
    }
}
