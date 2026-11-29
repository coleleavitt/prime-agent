//! The live master switch and model-boundary filtering. Durable history is untouched.

use pa_types::session::AgentMessage;

/// The single live policy read for scheduling, planning, apply, and context delivery.
pub(crate) fn enabled(settings: Option<&crate::settings::SettingsManager>) -> bool {
    settings.is_none_or(|settings| settings.reopen().get_harness_refinements())
}

impl super::AgentSession {
    pub(crate) fn harness_refinements_enabled(&self) -> bool {
        enabled(self.refinement_settings.as_ref())
    }

    /// `experimental.multiVoteRefine` / `PRIME_AGENT_MULTI_VOTE_REFINE`:
    /// with it on, the compact-trigger review fans out three parallel
    /// reviewers and the majority verdict wins (Claude Code's
    /// extract-memories gate). Off by default; triples the review's
    /// side-model spend.
    pub(crate) fn multi_vote_refine_enabled(&self) -> bool {
        self.refinement_settings
            .as_ref()
            .is_some_and(|settings| settings.reopen().experimental().multi_vote_refine)
    }

    /// `experimental.autoRefineRecurrenceProbe` /
    /// `PRIME_AGENT_AUTO_REFINE_RECURRENCE_PROBE`: when on, the
    /// auto-refine review boundary scans the failure ledger for
    /// recurrences of fingerprints that accepted entries claimed to
    /// prevent. Off by default; purely reports (logs via tracing), does
    /// not auto-revert.
    pub(crate) fn auto_refine_recurrence_probe_enabled(&self) -> bool {
        self.refinement_settings.as_ref().is_some_and(|settings| {
            settings
                .reopen()
                .experimental()
                .auto_refine_recurrence_probe
        })
    }

    /// `experimental.autoRefineRecurrenceRevert` /
    /// `PRIME_AGENT_AUTO_REFINE_RECURRENCE_REVERT`: when on, each probe
    /// hit is grouped by its originating refinement result and surfaced as
    /// a rollback plan on the harness `pending_reverts` extension. Off by
    /// default. Requires the probe to be on too — a revert decision needs
    /// a hit to act on.
    pub(crate) fn auto_refine_recurrence_revert_enabled(&self) -> bool {
        if !self.auto_refine_recurrence_probe_enabled() {
            return false;
        }
        self.refinement_settings.as_ref().is_some_and(|settings| {
            settings
                .reopen()
                .experimental()
                .auto_refine_recurrence_revert
        })
    }

    /// `experimental.autoRefineRecurrenceRevertApply` /
    /// `PRIME_AGENT_AUTO_REFINE_RECURRENCE_REVERT_APPLY`: when on, each
    /// plan the previous flag surfaced is applied at the next refinement
    /// boundary via [`crate::refinement::planner::rollback_proposal`].
    /// Requires both the probe and revert flags.
    pub(crate) fn auto_refine_recurrence_revert_apply_enabled(&self) -> bool {
        if !self.auto_refine_recurrence_revert_enabled() {
            return false;
        }
        self.refinement_settings.as_ref().is_some_and(|settings| {
            settings
                .reopen()
                .experimental()
                .auto_refine_recurrence_revert_apply
        })
    }

    /// `experimental.perTurnMemory` / `PRIME_AGENT_POST_TURN_MEMORY`: when
    /// on, the refinement pipeline fires at every settled turn in addition
    /// to compaction (Claude Code's `CLAUDE_CODE_POST_TURN_MEMORY`). The
    /// skip guards in [`super::refine`] keep this cheap in practice; RAVO
    /// still gates every proposal.
    pub(crate) fn per_turn_memory_enabled(&self) -> bool {
        self.refinement_settings
            .as_ref()
            .is_some_and(|settings| settings.reopen().experimental().per_turn_memory)
    }
}

/// Remove only typed harness rows; never interpret a user's quoted text as metadata.
pub(crate) fn without_refinements(messages: Vec<AgentMessage>) -> Vec<AgentMessage> {
    messages
        .into_iter()
        .filter_map(|message| match message {
            AgentMessage::Custom(custom)
                if matches!(
                    custom.custom_type.as_str(),
                    "harness_digest" | "refinement_notice" | "refinement_outcome"
                ) =>
            {
                None
            }
            AgentMessage::CompactionSummary(mut summary) => {
                summary.harness_digest = None;
                summary.harness_state_fingerprint = None;
                Some(AgentMessage::CompactionSummary(summary))
            }
            message @ (AgentMessage::User(_)
            | AgentMessage::Assistant(_)
            | AgentMessage::ToolResult(_)
            | AgentMessage::BashExecution(_)
            | AgentMessage::Custom(_)
            | AgentMessage::BranchSummary(_)) => Some(message),
        })
        .collect()
}

/// Resolve at every provider request, including tool continuations and retries.
/// I/O runs off the async worker. Filtering precedes conversion while provenance is typed.
pub(crate) fn convert_to_llm(
    settings: crate::settings::SettingsManager,
) -> pa_agent::agent_loop::ConvertToLlmFn {
    let settings = std::sync::Arc::new(settings);
    std::sync::Arc::new(move |messages| {
        let settings = std::sync::Arc::clone(&settings);
        Box::pin(async move {
            let enabled = tokio::task::spawn_blocking(move || enabled(Some(&settings))).await?;
            let messages = if enabled {
                messages
            } else {
                messages
                    .into_iter()
                    .filter_map(|message| match message {
                        pa_agent::types::AgentMessage::Custom(custom) => {
                            let typed =
                                serde_json::from_value(serde_json::to_value(custom).ok()?).ok()?;
                            without_refinements(vec![typed])
                                .into_iter()
                                .next()
                                .and_then(|row| super::session_message_to_loop(&row))
                        }
                        message @ pa_agent::types::AgentMessage::Standard(_) => Some(message),
                    })
                    .collect()
            };
            Ok(super::messages::loop_convert_to_llm(messages))
        })
    })
}
