//! The autonomous continuation driver: the policy seam between a session turn loop and the
//! autonomous runtime state.the engine asks the driver what follows; it never inspects autonomous
//! state itself.

use std::path::PathBuf;
use std::pin::Pin;

use super::gates::{ShellGateRunner, should_autonomously_continue};
use super::{
    AgentAutonomousStatus,
    AutonomousDecisionReason,
    AutonomousLimitReason,
    AutonomousRuntimeState,
    add_autonomous_continuation,
    add_autonomous_discarded_usage,
    add_autonomous_usage,
    autonomous_limit_reason,
    autonomous_status,
    build_autonomous_gate_failure_continuation,
    now_millis,
};

pub type AutonomousFollowUpFuture<'a> =
    Pin<Box<dyn std::future::Future<Output = AutonomousFollowUp> + Send + 'a>>;

/// How one settled assistant turn is followed up.
#[derive(Debug, Clone, PartialEq)]
pub enum AutonomousFollowUp {
    /// Autonomous mode does not apply (disabled, or the turn errored or was
    /// aborted): the session behaves like a normal run.
    Inactive,
    /// Inject this user-message text as the next turn.
    Continue { text: String },
    /// Stop the run; the reason and a final status snapshot are surfaced durably by
    /// the engine.
    Stop {
        reason: AutonomousStopReason,
        status: Box<AgentAutonomousStatus>,
    },
}

/// Why an autonomous run stopped.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AutonomousStopReason {
    /// Every configured gate command passed: the run is complete.
    GatePassed,
    /// A failing gate exhausted its retry window without a pass.
    GateRetryExhausted,
    /// A configured budget limit stopped the run.
    Limit(AutonomousLimitReason),
}

/// Per-turn policy for the autonomous continuation loop.
///
/// The engine calls [`AutonomousDriver::account_message`] for every settled
/// assistant message and [`AutonomousDriver::after_turn`] once per settled turn;
/// implementations decide entirely through these two methods.
pub trait AutonomousDriver: Send + Sync {
    /// Account one settled assistant message into the run state.
    fn account_message(
        &self,
        state: &mut AutonomousRuntimeState,
        message: &pa_types::ai::AssistantMessage,
    );

    /// Decide the follow-up for one settled turn.
    fn after_turn<'a>(
        &'a self,
        state: &'a mut AutonomousRuntimeState,
        message: &'a pa_types::ai::AssistantMessage,
    ) -> AutonomousFollowUpFuture<'a>;
}

/// The product driver: per-message usage accounting, gate evaluation through
/// a [`ShellGateRunner`], and continuation text from the run state.
#[derive(Clone)]
pub struct ShellAutonomousDriver {
    gates: ShellGateRunner,
}

impl ShellAutonomousDriver {
    pub fn new(cwd: impl Into<PathBuf>) -> Self {
        Self {
            gates: ShellGateRunner::new(cwd),
        }
    }
}

impl AutonomousDriver for ShellAutonomousDriver {
    fn account_message(
        &self,
        state: &mut AutonomousRuntimeState,
        message: &pa_types::ai::AssistantMessage,
    ) {
        if message.stop_reason != pa_types::ai::StopReason::Error {
            add_autonomous_usage(state, Some(&message.usage));
        }
        add_autonomous_discarded_usage(state, message.discarded_usage.as_deref());
    }

    fn after_turn<'a>(
        &'a self,
        state: &'a mut AutonomousRuntimeState,
        message: &'a pa_types::ai::AssistantMessage,
    ) -> AutonomousFollowUpFuture<'a> {
        Box::pin(async move {
            use pa_types::ai::StopReason;
            if !state.enabled
                || message.stop_reason == StopReason::Error
                || message.stop_reason == StopReason::Aborted
            {
                return AutonomousFollowUp::Inactive;
            }
            let decision =
                should_autonomously_continue(state, Some(message.stop_reason), &self.gates).await;
            if decision.should_continue {
                add_autonomous_continuation(state);
                let text = match decision.reason {
                    AutonomousDecisionReason::GateFailed => {
                        state.last_gate_failure.as_ref().map_or_else(
                            || super::autonomous_continuation_text(state),
                            |failure| {
                                build_autonomous_gate_failure_continuation(
                                    failure,
                                    state.gates.max_retries,
                                    now_millis(),
                                )
                            },
                        )
                    }
                    _ => super::autonomous_continuation_text(state),
                };
                return AutonomousFollowUp::Continue { text };
            }
            match decision.reason {
                AutonomousDecisionReason::NotNeeded => {
                    // Gates evaluated and passed (mode/stop-reason cases were
                    // handled above).
                    AutonomousFollowUp::Stop {
                        reason: AutonomousStopReason::GatePassed,
                        status: Box::new(autonomous_status(state)),
                    }
                }
                AutonomousDecisionReason::LimitReached => {
                    let reason = autonomous_limit_reason(state, now_millis()).map_or(
                        AutonomousStopReason::GateRetryExhausted,
                        AutonomousStopReason::Limit,
                    );
                    AutonomousFollowUp::Stop {
                        reason,
                        status: Box::new(autonomous_status(state)),
                    }
                }
                reason => {
                    unreachable!("stop decisions carry NotNeeded or LimitReached: {reason:?}")
                }
            }
        })
    }
}
