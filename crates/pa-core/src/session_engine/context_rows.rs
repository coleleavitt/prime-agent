//! Session context and reminders as hidden conversation rows (Claude Code's
//! context attachments and per-turn reminders), so the system prompt stays
//! byte-stable for the provider's prompt cache.
//!
//! At each admitted turn the session's current context
//! ([`crate::prompts::session_context`]) is compared with what the
//! conversation already announced: with no full `session_context` row in the
//! live context (a fresh session, a resumed one from before this row
//! existed, a compaction that summarized it away) the full row follows the
//! prompt; otherwise only a `session_context_update` row with what
//! changed, or nothing. Every row carries the fingerprint of what it
//! announced, so the comparison needs no state beyond the conversation.
//!
//! Between a tool batch and the run's next model call the boundary adds the
//! date change (a run that crosses midnight) and the reminder row
//! ([`super::reminders`]); the rows join the run through the agent's
//! steering queue, the way a folded steer does.

use std::sync::Arc;

use pa_agent::types::AgentMessage;
use pa_types::session::CustomMessage;

use super::reminders::{ReminderPoint, Reminders};
use super::{SessionAgentMessage, session_message_to_loop};
use crate::prompts::session_context::{
    AMBIENT_CONTEXT_NOTE,
    CONTEXT_FINGERPRINT_VERSION,
    ContextFingerprint,
    SessionContext,
    render_date_change,
    system_reminder,
};

/// The custom type of the first-turn context row.
pub const SESSION_CONTEXT_CUSTOM_TYPE: &str = "session_context";
/// The custom type of a context delta row.
pub const SESSION_CONTEXT_UPDATE_CUSTOM_TYPE: &str = "session_context_update";

/// The rows the harness adds to a turn that an embedding with its own
/// durable file must journal (the daemon worker) as the loop settles them,
/// so a resumed session rebuilds the conversation the live one holds and
/// the requests the model saw: the session context and its updates, the
/// reminders, the installed features' context, the harness digest held for
/// the first turn, plan mode's and ultracode's rows, the rows queued for the
/// next turn (plan mode changes, boot notices, an output style change) and
/// the nested instruction files and skills a tool batch brings in.
///
/// None of them starts a turn: each follows the input rows of the turn it
/// rides (the prompt and its batched rows, or an injected row), or joins a
/// running turn after a tool batch. The worker journals a turn's input rows
/// when it accepts the turn, before these reach the loop, so this is the
/// order its file holds, on a built session or a lazily built one, for a
/// prompt, an injected row or a folded steer alike.
pub const JOURNALED_TURN_ROW_TYPES: [&str; 18] = [
    SESSION_CONTEXT_CUSTOM_TYPE,
    SESSION_CONTEXT_UPDATE_CUSTOM_TYPE,
    super::reminders::SYSTEM_REMINDER_CUSTOM_TYPE,
    super::admission::FEATURE_CONTEXT_CUSTOM_TYPE,
    super::headless::HARNESS_DIGEST_CUSTOM_TYPE,
    super::plan_mode::PLAN_MODE_CONTEXT_CUSTOM_TYPE,
    super::plan_mode::PLAN_MODE_EXITED_CUSTOM_TYPE,
    super::plan_mode::PLAN_MODE_CHANGE_CUSTOM_TYPE,
    super::ultracode::ULTRACODE_KEYWORD_CUSTOM_TYPE,
    super::ultracode::ULTRACODE_REMINDER_CUSTOM_TYPE,
    super::ultracode::ULTRACODE_EXIT_CUSTOM_TYPE,
    super::state_restore_notice::IPYTHON_STATE_RESTORED_CUSTOM_TYPE,
    super::skills_unavailable_notice::PYTHON_SKILLS_UNAVAILABLE_CUSTOM_TYPE,
    super::instruction_size_notice::INSTRUCTION_SIZE_WARNING_CUSTOM_TYPE,
    crate::prompts::model_prompts::MODEL_PROMPT_ERROR_CUSTOM_TYPE,
    super::session_commands::OUTPUT_STYLE_CHANGE_CUSTOM_TYPE,
    super::instruction_boundary::NESTED_INSTRUCTIONS_CUSTOM_TYPE,
    super::skill_boundary::DYNAMIC_SKILLS_CUSTOM_TYPE,
];

/// Whether a custom row of `custom_type` is one of
/// [`JOURNALED_TURN_ROW_TYPES`].
#[must_use]
pub fn is_journaled_turn_row_type(custom_type: &str) -> bool {
    JOURNALED_TURN_ROW_TYPES.contains(&custom_type)
}

/// Builds the session's current context. Blocking (git probes, instruction
/// file reads): called off the async runtime.
pub type SessionContextSource = Arc<dyn Fn() -> SessionContext + Send + Sync>;

/// What the live conversation already announced.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Announced {
    /// A full `session_context` row is in the context.
    pub full: bool,
    /// The newest row's fingerprint (full or update).
    pub latest: Option<ContextFingerprint>,
}

/// Read what the context rows in `messages` announced.
#[must_use]
pub fn announced(messages: &[AgentMessage]) -> Announced {
    let mut out = Announced::default();
    for message in messages {
        let AgentMessage::Custom(custom) = message else {
            continue;
        };
        let custom_type = custom
            .payload
            .get("customType")
            .and_then(serde_json::Value::as_str);
        let full = match custom_type {
            Some(SESSION_CONTEXT_CUSTOM_TYPE) => true,
            Some(SESSION_CONTEXT_UPDATE_CUSTOM_TYPE) => false,
            _ => continue,
        };
        out.full |= full;
        let Some(fingerprint) = custom
            .payload
            .get("details")
            .and_then(|details| details.get("fingerprint"))
            .cloned()
            .and_then(|value| serde_json::from_value::<ContextFingerprint>(value).ok())
        else {
            continue;
        };
        out.latest = Some(fingerprint);
    }
    out
}

fn context_row(custom_type: &str, text: &str, fingerprint: &ContextFingerprint) -> CustomMessage {
    let mut row = super::plan_mode::hidden_row(custom_type, text);
    row.details = Some(serde_json::json!({ "fingerprint": fingerprint }));
    row
}

/// The row that brings the model up to `current`, or `None` when the
/// conversation already says it all.
#[must_use]
pub fn context_row_for(current: &SessionContext, announced: &Announced) -> Option<CustomMessage> {
    match (&announced.latest, announced.full) {
        (Some(latest), true) if latest.version == CONTEXT_FINGERPRINT_VERSION => {
            current.render_delta(latest).map(|text| {
                context_row(
                    SESSION_CONTEXT_UPDATE_CUSTOM_TYPE,
                    &text,
                    &current.fingerprint(),
                )
            })
        }
        _ => Some(context_row(
            SESSION_CONTEXT_CUSTOM_TYPE,
            &current.render_full(),
            &current.fingerprint(),
        )),
    }
}

/// The date-change row for a run that crossed into `today`, against the
/// newest announced fingerprint.
#[must_use]
pub fn date_change_row(announced: &Announced, today: &str) -> Option<CustomMessage> {
    let latest = announced.latest.as_ref()?;
    if !announced.full || latest.date == today {
        return None;
    }
    let mut fingerprint = latest.clone();
    fingerprint.date = today.to_string();
    let text = system_reminder(&format!(
        "{}\n\n{AMBIENT_CONTEXT_NOTE}",
        render_date_change(today)
    ));
    Some(context_row(
        SESSION_CONTEXT_UPDATE_CUSTOM_TYPE,
        &text,
        &fingerprint,
    ))
}

/// One session's context rows and reminders.
pub struct SessionContextRows {
    source: SessionContextSource,
    reminders: Reminders,
    /// The cwd the source reads, when it reads a movable one.
    cwd: Option<Arc<std::sync::Mutex<std::path::PathBuf>>>,
    /// The model facts the source reads, when it reads switchable ones.
    model: Option<Arc<std::sync::Mutex<super::context_source::ModelFacts>>>,
    /// Told the custom type of every row produced (the session telemetry's
    /// adoption counters); installed once by the engine wiring.
    observer: std::sync::OnceLock<RowObserver>,
}

/// Observes the custom type of each context or reminder row produced.
pub type RowObserver = Arc<dyn Fn(&str) + Send + Sync>;

fn to_loop(row: CustomMessage) -> Option<AgentMessage> {
    session_message_to_loop(&SessionAgentMessage::Custom(row))
}

impl SessionContextRows {
    #[must_use]
    pub fn new(source: SessionContextSource, reminders: Reminders) -> Self {
        Self {
            source,
            reminders,
            cwd: None,
            model: None,
            observer: std::sync::OnceLock::new(),
        }
    }

    /// Install the row observer (first install wins).
    pub fn observe_rows(&self, observer: RowObserver) {
        let _ = self.observer.set(observer);
    }

    fn observed(&self, rows: Vec<CustomMessage>) -> Vec<CustomMessage> {
        if let Some(observer) = self.observer.get() {
            for row in &rows {
                observer(&row.custom_type);
            }
        }
        rows
    }

    /// Share the model facts the source reads, so [`Self::set_model`] can
    /// switch them.
    #[must_use]
    pub fn with_model(
        mut self,
        model: Arc<std::sync::Mutex<super::context_source::ModelFacts>>,
    ) -> Self {
        self.model = Some(model);
        self
    }

    /// The session switched models: the next turn's environment update names
    /// it (and its image input), and the token countdown follows its window.
    pub fn set_model(&self, facts: super::context_source::ModelFacts) {
        self.reminders.set_context_window(facts.context_window);
        if let Some(slot) = &self.model {
            *slot
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = facts;
        }
    }

    /// Share the cwd the source reads, so [`Self::set_cwd`] can move it.
    #[must_use]
    pub fn with_cwd(mut self, cwd: Arc<std::sync::Mutex<std::path::PathBuf>>) -> Self {
        self.cwd = Some(cwd);
        self
    }

    /// The session moved (`/cwd`): the next turn's environment update and
    /// instruction files follow.
    pub fn set_cwd(&self, cwd: &std::path::Path) {
        if let Some(slot) = &self.cwd {
            *slot
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = cwd.to_path_buf();
        }
    }

    #[must_use]
    pub fn reminders(&self) -> &Reminders {
        &self.reminders
    }

    /// The session context as the source reads it now (`/context`'s
    /// category breakdown measures its parts). Blocking.
    #[must_use]
    pub fn current_context(&self) -> SessionContext {
        (self.source)()
    }

    /// The full context a fresh conversation's first turn carries (the
    /// `session_context` row's text). Blocking.
    #[must_use]
    pub fn full_context_text(&self) -> String {
        (self.source)().render_full()
    }

    /// The rows an admitted turn carries after its input rows: the context
    /// row (full or delta) and the reminder row, each when due. Blocking.
    #[must_use]
    pub fn turn_start_rows(&self, messages: &[AgentMessage]) -> Vec<CustomMessage> {
        let mut rows = Vec::new();
        let current = (self.source)();
        rows.extend(context_row_for(&current, &announced(messages)));
        rows.extend(
            self.reminders
                .row(messages, ReminderPoint::TurnStart)
                .map(|row| row.custom_message()),
        );
        rows
    }

    /// The rows the run's next model call carries after a tool batch: the
    /// full context when the conversation lost it (a mid-run compaction), a
    /// date change, and the reminder row. Blocking.
    #[must_use]
    pub fn boundary_rows(&self, messages: &[AgentMessage]) -> Vec<CustomMessage> {
        let mut rows = Vec::new();
        let announced = announced(messages);
        if announced.full {
            rows.extend(date_change_row(
                &announced,
                &crate::prompts::session_context::today_utc(),
            ));
        } else {
            rows.extend(context_row_for(&(self.source)(), &announced));
        }
        rows.extend(
            self.reminders
                .row(messages, ReminderPoint::Boundary)
                .map(|row| row.custom_message()),
        );
        rows
    }

    /// [`Self::turn_start_rows`] off the async runtime, in loop form.
    pub async fn turn_start_messages(
        self: &Arc<Self>,
        messages: Vec<AgentMessage>,
    ) -> Vec<AgentMessage> {
        let this = Arc::clone(self);
        tokio::task::spawn_blocking(move || {
            let rows = this.turn_start_rows(&messages);
            this.observed(rows)
        })
        .await
        .unwrap_or_default()
        .into_iter()
        .filter_map(to_loop)
        .collect()
    }

    /// [`Self::boundary_rows`] off the async runtime, in loop form.
    pub async fn boundary_messages(
        self: &Arc<Self>,
        messages: Vec<AgentMessage>,
    ) -> Vec<AgentMessage> {
        let this = Arc::clone(self);
        tokio::task::spawn_blocking(move || {
            let rows = this.boundary_rows(&messages);
            this.observed(rows)
        })
        .await
        .unwrap_or_default()
        .into_iter()
        .filter_map(to_loop)
        .collect()
    }
}

/// The run boundary: after a tool batch the run goes on, so the due rows
/// join its next model call through the steering queue. A turn without tool
/// calls ends the run here, and a row would keep it going: nothing is added.
pub(super) async fn after_turn(
    rows: &Arc<SessionContextRows>,
    agent: &pa_agent::agent::Agent,
    turn: &pa_agent::types::ShouldStopAfterTurnContext,
) {
    if turn.tool_results.is_empty() {
        return;
    }
    let batch = rows.boundary_messages(turn.context.messages.clone()).await;
    if !batch.is_empty() {
        agent.steer(batch);
    }
}

#[cfg(test)]
mod tests {
    use super::{
        SESSION_CONTEXT_CUSTOM_TYPE,
        SessionAgentMessage,
        announced,
        session_message_to_loop,
    };

    #[test]
    fn full_row_with_bad_fingerprint_still_counts_as_full() {
        let mut row =
            crate::session_engine::plan_mode::hidden_row(SESSION_CONTEXT_CUSTOM_TYPE, "ctx");
        row.details = Some(serde_json::json!({ "fingerprint": "not a fingerprint" }));
        let message =
            session_message_to_loop(&SessionAgentMessage::Custom(row)).expect("row converts");
        let out = announced(&[message]);
        assert!(out.full);
        assert!(out.latest.is_none());
    }
}
