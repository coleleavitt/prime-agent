//! The note/toast/error-row rendering family, the tray rebuild, the
//! goal-tray glue.
use super::{
    AgentView,
    ChatEntry,
    SessionUi,
    StatusKind,
    Value,
    format_goal_status,
    terminal_columns,
};

impl SessionUi {
    /// One `goal_update` session event: store the state, announce as a status
    /// row when the dedupe rules say so, and sync the tray goal label.
    pub(super) fn apply_goal_update(&mut self, goal: Value, view: &mut AgentView) {
        let Ok(goal) = serde_json::from_value::<pa_types::goal::GoalState>(goal) else {
            return;
        };
        let announce = self.goal_view.apply_update(goal.clone());
        if announce {
            self.announce_goal_status(view);
        }
        // An open goal panel rides the live state, never a stale
        // snapshot of the objective it was opened to show.
        if let Some(panel) = view.goal_panel.as_mut() {
            panel.goal = goal;
        }
        self.sync_goal_tray(view);
    }

    /// The goal status row: a consecutive announcement rewrites the previous
    /// status row in place while it is still the transcript's last entry.
    fn announce_goal_status(&mut self, view: &mut AgentView) {
        let columns = terminal_columns();
        let text = format_goal_status(&self.goal_view.goal, columns);
        let updated_in_place = match self.goal_view.last_status_index {
            Some(index) if index + 1 == view.chat_len() => {
                view.update_status_row(index, &text, StatusKind::Info)
            }
            _ => false,
        };
        if !updated_in_place {
            view.push_entry(ChatEntry::Status {
                text,
                kind: StatusKind::Info,
            });
            self.goal_view.last_status_index = Some(view.chat_len() - 1);
        }
        self.dirty = true;
    }

    /// The goal's dock row follows the current goal state; the tray's TS cluster is deliberately
    /// not ported (the operator's 2026-09-24 directive).
    pub(crate) fn sync_goal_tray(&mut self, view: &mut AgentView) {
        let previous = view.chrome.activity.clone();
        self.update_subagent_summary(view);
        if previous != view.chrome.activity {
            self.dirty = true;
        }
    }

    /// Re-apply the refreshed context usage to the chrome state.
    pub(crate) fn rebuild_tray(&mut self, view: &mut AgentView) {
        view.chrome.context = self.context;
        view.chrome.context_queued = self.context_queued;
        self.sync_chat_name(view);
        self.dirty = true;
    }

    pub(crate) fn note(&mut self, text: &str, view: &mut AgentView) {
        self.note_as(text, StatusKind::Info, view);
    }

    /// Show an ephemeral action toast (a sanctioned divergence from TS — see `toast`): the
    /// confirmation never lands in the transcript, and the frame repaints so the overlay appears at
    /// once.
    pub(crate) fn toast(&mut self, text: &str, view: &mut AgentView) {
        view.toasts.push(text);
        self.dirty = true;
    }

    /// A plain appended dim row (`/name` and `/rlm-max-depth` report rows): unlike `note` it never
    /// rewrites the previous status in place, so back-to-back rows stack.
    pub(crate) fn plain_row(&mut self, text: &str, view: &mut AgentView) {
        view.push_entry(ChatEntry::Status {
            text: text.to_string(),
            kind: StatusKind::Info,
        });
        self.last_status_index = None;
        self.dirty = true;
    }

    /// [`Self::note`] with a tone: the same back-to-back in-place rewrite.
    pub(crate) fn note_as(&mut self, text: &str, kind: StatusKind, view: &mut AgentView) {
        // TS `showStatus`: a status emitted back-to-back (nothing else reached the chat since the
        // previous one) rewrites the previous status row in place.
        let updated_in_place = match self.last_status_index {
            Some(index) if index + 1 == view.chat_len() => {
                view.update_status_row(index, text, kind.clone())
            }
            _ => false,
        };
        if !updated_in_place {
            view.push_entry(ChatEntry::Status {
                text: text.to_string(),
                kind,
            });
            self.last_status_index = Some(view.chat_len() - 1);
        }
        self.dirty = true;
    }

    /// The once-per-installation telemetry disclosure (TS
    /// agent-session-services): the interactive session renders it as an
    /// info row — the alt screen hides any pre-TUI stderr print, so the
    /// row is the only shape the user actually sees — and the shown
    /// marker persists the moment the row renders (TS
    /// `setTelemetryNoticeShown`).
    pub(crate) fn maybe_show_telemetry_notice(&mut self, view: &mut AgentView) {
        let Some(settings) = self.client_settings.clone() else {
            return;
        };
        if !settings.telemetry_notice_due() {
            return;
        }
        view.push_entry(ChatEntry::Status {
            // The same disclosure text the print-mode notice carries
            // (pa-cli `telemetry_notice`), plus the interactive switch.
            text: "Prime Agent sends pseudonymous usage and performance metrics without prompts, responses, tool content, file paths, or repository data. Disable this with /telemetry off, telemetry.enabled=false, PRIME_AGENT_TELEMETRY=0, DO_NOT_TRACK=1, or offline mode."
                .to_string(),
            kind: StatusKind::Info,
        });
        let _ = settings.set_telemetry_notice_shown();
        self.dirty = true;
    }

    /// The TS `showError` row: `⚠ Error: <message>` in the error color.
    pub(crate) fn error_row(&mut self, message: &str, view: &mut AgentView) {
        view.push_entry(ChatEntry::Status {
            text: format!("\u{26a0} Error: {message}"),
            kind: StatusKind::Error,
        });
        self.dirty = true;
    }
}
