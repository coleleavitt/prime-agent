//! RLM child lifecycle notices: the durable custom rows a parent session receives when
//! a child run ends without an explicit reply, fails, or is cancelled; this module owns
//! the wire vocabulary, the content text, and the details block.
//!
//! The content is Claude Code's background-agent completion, a `<task-notification>`
//! (`<task-type>local_agent</task-type>`, rendered by
//! [`super::messages::task_notification`]): the parent reads one shape for every
//! background completion (commands, factory runs, agents). The custom types and
//! details keys are unchanged, so the transcript, the queue and the notice dedupe
//! read them as before.

use std::fmt::Write as _;

use pa_types::ai::UserContent;
use pa_types::session::CustomMessage;
use serde_json::json;

use super::agent_messaging::sanitize_message_header_value;
use super::messages::{AGENT_RESULT_MAX_BYTES, TaskNotification, task_notification};

/// A child run that failed (TS `rlm_child_failure`).
pub const RLM_CHILD_FAILURE_CUSTOM_TYPE: &str = "rlm_child_failure";
/// A child run that ended without an explicit reply or was cancelled
/// (TS `rlm_child_terminal_notice`).
pub const RLM_CHILD_TERMINAL_NOTICE_CUSTOM_TYPE: &str = "rlm_child_terminal_notice";
/// The `<task-type>` of a child agent's notification (Claude Code's
/// `local_agent`).
pub const RLM_CHILD_TASK_TYPE: &str = "local_agent";

/// The note a completion carries: the result is the agent's final
/// message, and how to continue the child.
const NO_REPLY_NOTE: &str = "Result is the agent's final message; rlm.send_message continues it.";

/// The bound on a child's `<result>` in the parent's context: the full
/// answer stays readable through `rlm.collect`, so the notice carries only
/// enough to act on.
pub const CHILD_RESULT_MAX_BYTES: usize = 4096;

/// `result` trimmed and cut to [`CHILD_RESULT_MAX_BYTES`] on a char
/// boundary, the cut pointing at `rlm.collect` for the rest.
fn bounded_child_result(child_id: &str, result: &str) -> String {
    let result = result.trim();
    if result.len() <= CHILD_RESULT_MAX_BYTES {
        return result.to_string();
    }
    let marker = format!("\n[truncated; rlm.collect([\"{child_id}\"]) reads the full answer]");
    let mut end = CHILD_RESULT_MAX_BYTES.saturating_sub(marker.len());
    while !result.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}{marker}", result[..end].trim_end())
}

/// The parent generation and child identity are immutable through rebind.
#[must_use]
pub fn terminal_notice_key(message: &CustomMessage) -> Option<&str> {
    if message.custom_type != RLM_CHILD_FAILURE_CUSTOM_TYPE
        && message.custom_type != RLM_CHILD_TERMINAL_NOTICE_CUSTOM_TYPE
    {
        return None;
    }
    message.details.as_ref()?.get("noticeKey")?.as_str()
}

/// How a child run ended without an explicit reply (TS
/// `RlmChildTerminalNoticeDetails`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RlmChildTerminalNotice {
    /// The parent deleted a still-running child.
    Cancelled {
        child_id: String,
        session_name: String,
        reason: Option<String>,
    },
    /// A sweeping Stop ended the child's run (see [`super::rlm_stop`]):
    /// `resumable` picks the note, `unread_messages` adds Claude Code's
    /// "had not read your latest messages" line.
    Stopped {
        child_id: String,
        session_name: String,
        resumable: bool,
        unread_messages: bool,
    },
    /// The child finished its task without sending an agent message back:
    /// its final message is the result (Claude Code's completed agent).
    CompletedWithoutReply {
        child_id: String,
        session_name: String,
        /// The compact one-line preview the transcript row shows.
        last_assistant_text_preview: Option<String>,
        /// The full final answer the model reads as `<result>`; `None`
        /// falls back to the preview.
        final_answer: Option<String>,
    },
}

/// What a host knows about a child's run beyond its outcome: Claude Code's
/// `<usage>` and `<worktree>` elements.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RlmChildNoticeExtras {
    /// Claude Code's `subagent_tokens` ([`super::rlm_usage::SubagentTokens`]).
    pub subagent_tokens: Option<u64>,
    /// The child's tool calls.
    pub tool_uses: Option<u64>,
    /// The run's wall time.
    pub duration_ms: Option<u64>,
    /// The worktree the child ran in, when it was isolated in one.
    pub worktree: Option<crate::worktree::Worktree>,
}

impl RlmChildNoticeExtras {
    /// The trailer lines: `<usage>` (its elements in Claude Code's order,
    /// each when known) and `<worktree>`.
    fn trailer(&self) -> String {
        let mut lines = String::new();
        let mut usage = String::new();
        if let Some(tokens) = self.subagent_tokens {
            let _ = write!(usage, "<subagent_tokens>{tokens}</subagent_tokens>");
        }
        if let Some(tool_uses) = self.tool_uses {
            let _ = write!(usage, "<tool_uses>{tool_uses}</tool_uses>");
        }
        if let Some(duration_ms) = self.duration_ms {
            let _ = write!(usage, "<duration_ms>{duration_ms}</duration_ms>");
        }
        if !usage.is_empty() {
            let _ = writeln!(lines, "<usage>{usage}</usage>");
        }
        if let Some(worktree) = &self.worktree {
            // A hook-made worktree has no branch: its element is left out.
            let branch = worktree
                .branch
                .as_deref()
                .map(|branch| format!("<worktreeBranch>{branch}</worktreeBranch>"))
                .unwrap_or_default();
            let _ = writeln!(
                lines,
                "<worktree><worktreePath>{}</worktreePath>{branch}</worktree>",
                worktree.path.display(),
            );
        }
        lines
    }

    /// The details keys the extras add.
    fn extend_details(&self, details: &mut serde_json::Value) {
        if let Some(tokens) = self.subagent_tokens {
            details["subagentTokens"] = json!(tokens);
        }
        if let Some(tool_uses) = self.tool_uses {
            details["toolUses"] = json!(tool_uses);
        }
        if let Some(duration_ms) = self.duration_ms {
            details["durationMs"] = json!(duration_ms);
        }
        if let Some(worktree) = &self.worktree {
            details["worktreePath"] = json!(worktree.path.display().to_string());
            if let Some(branch) = &worktree.branch {
                details["worktreeBranch"] = json!(branch);
            }
        }
    }
}

/// One child notification's text.
fn child_notification(
    child_id: &str,
    status: &str,
    summary: &str,
    note: Option<&str>,
    result: Option<&str>,
    extras: &RlmChildNoticeExtras,
) -> String {
    let trailer = extras.trailer();
    let result = result.map(|result| bounded_child_result(child_id, result));
    task_notification(&TaskNotification {
        task_id: child_id,
        task_type: RLM_CHILD_TASK_TYPE,
        status,
        summary,
        tool_use_id: None,
        output_file: None,
        note,
        result: result.as_deref(),
        trailer: Some(&trailer),
        result_max_bytes: AGENT_RESULT_MAX_BYTES,
    })
}

/// The terminal-notice row without run extras (see
/// [`create_rlm_child_terminal_notice_with`]).
#[must_use]
pub fn create_rlm_child_terminal_notice(
    notice: &RlmChildTerminalNotice,
    timestamp: u64,
) -> CustomMessage {
    create_rlm_child_terminal_notice_with(notice, &RlmChildNoticeExtras::default(), timestamp)
}

/// The terminal-notice row: a `<task-notification>` whose status is
/// `completed` (no reply; the child's last assistant text is the result)
/// or `cancelled` (the reason is the result).
#[must_use]
pub fn create_rlm_child_terminal_notice_with(
    notice: &RlmChildTerminalNotice,
    extras: &RlmChildNoticeExtras,
    timestamp: u64,
) -> CustomMessage {
    let (content, mut details) = match notice {
        RlmChildTerminalNotice::Cancelled {
            child_id,
            session_name,
            reason,
        } => {
            let name = sanitize_message_header_value(session_name);
            let summary = format!("Agent \"{name}\" was cancelled");
            let content = child_notification(
                child_id,
                "cancelled",
                &summary,
                None,
                reason.as_deref(),
                extras,
            );
            let details = json!({
                "kind": "cancelled",
                "childId": child_id,
                "sessionName": session_name,
                "reason": reason,
                "taskType": RLM_CHILD_TASK_TYPE,
                "status": "cancelled",
                "summary": summary,
            });
            (content, details)
        }
        RlmChildTerminalNotice::Stopped {
            child_id,
            session_name,
            resumable,
            unread_messages,
        } => {
            let name = sanitize_message_header_value(session_name);
            let summary = format!("Agent \"{name}\" was stopped by the user");
            let note = super::rlm_stop::stop_notice_note(*resumable, *unread_messages);
            let content =
                child_notification(child_id, "stopped", &summary, Some(&note), None, extras);
            let details = json!({
                "kind": "stopped",
                "childId": child_id,
                "sessionName": session_name,
                "resumable": resumable,
                "taskType": RLM_CHILD_TASK_TYPE,
                "status": "stopped",
                "summary": summary,
            });
            (content, details)
        }
        RlmChildTerminalNotice::CompletedWithoutReply {
            child_id,
            session_name,
            last_assistant_text_preview,
            final_answer,
        } => {
            let name = sanitize_message_header_value(session_name);
            let summary = format!("Agent \"{name}\" completed");
            let content = child_notification(
                child_id,
                "completed",
                &summary,
                Some(NO_REPLY_NOTE),
                final_answer
                    .as_deref()
                    .or(last_assistant_text_preview.as_deref()),
                extras,
            );
            let details = json!({
                "kind": "completed_without_reply",
                "childId": child_id,
                "sessionName": session_name,
                "lastAssistantTextPreview": last_assistant_text_preview,
                "taskType": RLM_CHILD_TASK_TYPE,
                "status": "completed",
                "summary": summary,
            });
            (content, details)
        }
    };
    extras.extend_details(&mut details);
    CustomMessage {
        custom_type: RLM_CHILD_TERMINAL_NOTICE_CUSTOM_TYPE.to_string(),
        content: UserContent::Text(content),
        display: true,
        details: Some(details),
        timestamp,
        rest: serde_json::Map::default(),
    }
}

/// The failure row without run extras (see
/// [`create_rlm_child_failure_message_with`]).
#[must_use]
pub fn create_rlm_child_failure_message(
    child_id: &str,
    session_name: &str,
    error: &str,
    timestamp: u64,
) -> CustomMessage {
    create_rlm_child_failure_message_with(
        child_id,
        session_name,
        error,
        &RlmChildNoticeExtras::default(),
        timestamp,
    )
}

/// The failure row: a `failed` `<task-notification>` with the error text as
/// its result.
#[must_use]
pub fn create_rlm_child_failure_message_with(
    child_id: &str,
    session_name: &str,
    error: &str,
    extras: &RlmChildNoticeExtras,
    timestamp: u64,
) -> CustomMessage {
    let name = sanitize_message_header_value(session_name);
    let summary = format!("Agent \"{name}\" failed");
    let content = child_notification(child_id, "failed", &summary, None, Some(error), extras);
    let mut details = json!({
        "childId": child_id,
        "sessionName": session_name,
        "error": error,
        "taskType": RLM_CHILD_TASK_TYPE,
        "status": "failed",
        "summary": summary,
    });
    extras.extend_details(&mut details);
    CustomMessage {
        custom_type: RLM_CHILD_FAILURE_CUSTOM_TYPE.to_string(),
        content: UserContent::Text(content),
        display: true,
        details: Some(details),
        timestamp,
        rest: serde_json::Map::default(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn short_result_passes_through_trimmed() {
        assert_eq!(bounded_child_result("c1", "  done \n"), "done");
    }

    #[test]
    fn long_result_is_cut_and_points_at_collect() {
        let long = "x".repeat(CHILD_RESULT_MAX_BYTES * 3);
        let bounded = bounded_child_result("c1", &long);
        assert!(bounded.len() <= CHILD_RESULT_MAX_BYTES);
        assert!(bounded.ends_with("rlm.collect([\"c1\"]) reads the full answer]"));
    }

    #[test]
    fn cut_lands_on_a_char_boundary() {
        let long = "é".repeat(CHILD_RESULT_MAX_BYTES);
        let bounded = bounded_child_result("c1", &long);
        assert!(bounded.len() <= CHILD_RESULT_MAX_BYTES);
        assert!(bounded.starts_with('é'));
    }
}
