//! Model-proposed goals: the model proposes a completion condition and the
//! user approves it with one keypress.
//!
//! Claude Code 2.1.296's `ProposeGoal` tool (`wygp9s4p`, `fdbb8cx6`, gate
//! `tengu_propose_goal`, setting `modelProposedGoals`, default off) is
//! non-blocking: the proposal renders alongside the work, and approving it
//! sets the goal like `/goal` would (`tmrtnnjz:Uke`). Here `goal.propose`
//! (the goal skill's `goal.propose(condition)`) validates the condition,
//! returns at once, and asks the user through the session's confirmation
//! surface ([`crate::features::confirm`], the TUI's yes/no panel) in the
//! background; the answer reaches the model as a notice row (it wakes an
//! idle session). Off unless `experimental.modelProposedGoals` (or
//! `PRIME_AGENT_MODEL_PROPOSED_GOALS`) turns it on.

use std::sync::Arc;

use serde_json::{Value, json};

use super::goal_driver::GoalDriver;
use crate::features::{
    CONFIRMATION_TIMEOUT,
    ConfirmationAnswer,
    FeatureNotice,
    confirm,
    deliver_feature_notice,
};
use crate::goals::{GoalStatus, validate_goal_objective};
use crate::kernel::shared::{HostRequestHandlers, host_handler};
use crate::session::manager::SessionManager;

/// The host request the goal skill's `propose` sends.
pub const GOAL_PROPOSE_REQUEST: &str = "goal.propose";

/// The notices' feature name.
const NOTICE_FEATURE: &str = "goal";

/// What the user is asked (Claude Code's approval copy, `Uke`).
#[must_use]
pub fn approval_reason(condition: &str) -> String {
    format!(
        "The agent proposes this session goal: \"{condition}\". Approving sets it as the session goal, like running /goal: the agent keeps working until the condition is met."
    )
}

/// The notice the model reads once the user answered.
#[must_use]
pub fn answer_notice(
    condition: &str,
    answer: &ConfirmationAnswer,
    started: Result<(), String>,
) -> String {
    match (answer, started) {
        // A proposal offers no remembered answer, so `AllowedAlways` reads as
        // a plain approval.
        (ConfirmationAnswer::Allowed | ConfirmationAnswer::AllowedAlways, Ok(())) => format!(
            "The user approved your proposed goal; it is now the session goal: \"{condition}\". Keep working toward it until the condition is met."
        ),
        (ConfirmationAnswer::Allowed | ConfirmationAnswer::AllowedAlways, Err(error)) => format!(
            "The user approved your proposed goal \"{condition}\", but it could not be set: {error}"
        ),
        (ConfirmationAnswer::Denied | ConfirmationAnswer::Refused(_), _) => format!(
            "The user declined your proposed goal \"{condition}\". Continue without it; do not propose it again unless the user asks."
        ),
        (ConfirmationAnswer::TimedOut(_), _) => {
            format!("Your proposed goal \"{condition}\" was not answered in time; it was not set.")
        }
        (ConfirmationAnswer::Unavailable, _) => format!(
            "Your proposed goal \"{condition}\" could not be shown to the user (no interactive client); it was not set."
        ),
    }
}

/// Why a goal cannot be proposed now, when it cannot.
fn refusal(driver: &GoalDriver) -> Option<&'static str> {
    match driver.state().status {
        GoalStatus::Active => {
            Some("cannot propose a goal because this thread already has an active goal")
        }
        GoalStatus::Paused | GoalStatus::BudgetLimited => Some(
            "cannot propose a goal because a paused or budget-limited goal exists; ask the user to resume or clear it",
        ),
        GoalStatus::Idle | GoalStatus::Complete | GoalStatus::Error => None,
    }
}

/// Settle one answered proposal: an approval starts the goal (unless one
/// started meanwhile).
async fn settle(
    driver: &tokio::sync::Mutex<GoalDriver>,
    session: &tokio::sync::Mutex<SessionManager>,
    condition: &str,
    answer: &ConfirmationAnswer,
) -> Result<(), String> {
    if !matches!(
        answer,
        ConfirmationAnswer::Allowed | ConfirmationAnswer::AllowedAlways
    ) {
        return Ok(());
    }
    let mut driver = driver.lock().await;
    if let Some(refusal) = refusal(&driver) {
        return Err(refusal.to_string());
    }
    let mut session = session.lock().await;
    driver
        .start(&mut session, condition, None)
        .map(|_| ())
        .map_err(|error| format!("{error:#}"))
}

/// Register `goal.propose`; `enabled` is the session's
/// `experimental.modelProposedGoals`.
pub(crate) fn register_host_handlers(
    handlers: &mut HostRequestHandlers,
    enabled: bool,
    driver: Arc<tokio::sync::Mutex<GoalDriver>>,
    session: Arc<tokio::sync::Mutex<SessionManager>>,
    session_id: String,
) {
    handlers.register(
        GOAL_PROPOSE_REQUEST,
        host_handler(move |payload| {
            let driver = Arc::clone(&driver);
            let session = Arc::clone(&session);
            let session_id = session_id.clone();
            Box::pin(async move {
                if !enabled {
                    anyhow::bail!(
                        "goal proposals are off: the user enables them with the experimental.modelProposedGoals setting"
                    );
                }
                let Some(condition) = payload.data.get("condition").and_then(Value::as_str) else {
                    anyhow::bail!("goal.propose condition must be a string");
                };
                let condition = validate_goal_objective(condition)?;
                if let Some(refusal) = refusal(&*driver.lock().await) {
                    anyhow::bail!("{refusal}");
                }
                let proposed = condition.clone();
                tokio::spawn(async move {
                    let answer = confirm(
                        &session_id,
                        "Set the session goal",
                        &approval_reason(&proposed),
                        CONFIRMATION_TIMEOUT,
                    )
                    .await;
                    let started = settle(&driver, &session, &proposed, &answer).await;
                    let text = answer_notice(&proposed, &answer, started);
                    deliver_feature_notice(
                        &session_id,
                        &FeatureNotice {
                            feature: NOTICE_FEATURE.to_string(),
                            text,
                        },
                    );
                });
                Ok(json!({ "proposed": true, "condition": condition, "status": "awaiting_approval" }))
            })
        }),
    );
}
