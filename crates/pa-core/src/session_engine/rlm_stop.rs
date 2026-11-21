//! Resume background agents after Stop (Claude Code 2.1.330's
//! `tengu_tender_feather`): the stop markers a sweeping Stop leaves on an
//! RLM child, the checks that decide whether the parent's model may resume
//! a swept child by sending it a message, and every text the parent and
//! the resumed child read. Pure functions; the hosts own the I/O.
//!
//! The switch is `experimental.resumeAfterStop`
//! ([`crate::settings::experimental::RESUME_AFTER_STOP_ENV`]); with it off a
//! Stop ends children for good and nothing here refuses anything.

use serde::{Deserialize, Serialize};

/// What a Stop left on one child (Claude Code's `stoppedByUser`,
/// `sweptByStop`, `userStopCount`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct StopMarker {
    /// A Stop ended the child's run.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub stopped_by_user: bool,
    /// The Stop left the child resumable: the switch was on and the child
    /// was not already stopped by the user. Cleared by a later explicit
    /// cancel, which makes the stop final.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub swept_by_stop: bool,
    /// How many Stops reached the child: a resume admitted before a second
    /// Stop sees the count move and refuses.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub user_stop_count: u32,
}

#[expect(
    clippy::trivially_copy_pass_by_ref,
    reason = "serde's skip predicate takes the field by reference"
)]
fn is_zero(count: &u32) -> bool {
    *count == 0
}

impl StopMarker {
    /// Apply one sweeping Stop (Claude Code's `Zmt`): `leave_resumable` is
    /// the switch; a child already stopped by the user stays final.
    pub fn sweep(&mut self, leave_resumable: bool) {
        self.swept_by_stop = leave_resumable && !self.stopped_by_user;
        self.stopped_by_user = true;
        self.user_stop_count = self.user_stop_count.saturating_add(1);
    }

    /// The user cancelled the child explicitly after the sweep: the stop
    /// is final (Claude Code's `closed` set).
    pub fn close(&mut self) {
        self.swept_by_stop = false;
    }

    /// The child was resumed: the markers clear, the count stays.
    pub fn resume(&mut self) {
        self.stopped_by_user = false;
        self.swept_by_stop = false;
    }
}

/// What one sweeping Stop did to a session's children.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct StopSweep {
    /// How many running children it ended.
    pub swept: usize,
    /// Whether it left them resumable (the switch).
    pub resumable: bool,
    /// One stop notice per ended child, for the parent's next turn.
    pub notices: Vec<pa_types::session::CustomMessage>,
}

/// Why a resume was refused (Claude Code's refusal codes, plus prime-agent's
/// `not_resumable` for its `CTn` text).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ResumeRefusal {
    /// The sender is not the user-facing session's own model.
    NotMain,
    /// The sender's turn was stopped, or a newer user prompt waits.
    NotLive,
    /// The sender's turn does not answer a prompt the user typed after the Stop.
    NotTyped,
    /// The check could not read the sender's turn.
    CheckFailed,
    /// The stop is final: not swept, or cancelled again after the sweep.
    NotResumable,
    /// A second Stop reached the child between the check and the delivery.
    ChangedInSetUp,
}

impl ResumeRefusal {
    /// The telemetry outcome and log code.
    #[must_use]
    pub fn code(self) -> &'static str {
        match self {
            ResumeRefusal::NotMain => "not_main",
            ResumeRefusal::NotLive => "not_live",
            ResumeRefusal::NotTyped => "not_typed",
            ResumeRefusal::CheckFailed => "check_failed",
            ResumeRefusal::NotResumable => "not_resumable",
            ResumeRefusal::ChangedInSetUp => "changed_in_set_up",
        }
    }

    /// The refusal the sender's model reads (Claude Code's `io` and `CTn`
    /// texts, naming `rlm.send_message`).
    #[must_use]
    pub fn text(self, agent: &str) -> String {
        match self {
            ResumeRefusal::NotMain => format!(
                "Agent {agent} ended when the user pressed Stop, and was not resumed. Only the \
                 main conversation's own message can resume it. Its work stays undone unless the \
                 sender does it or the main conversation resumes the agent."
            ),
            ResumeRefusal::NotLive => format!(
                "Agent {agent} was not resumed: this turn was stopped, or a newer message from \
                 the user is waiting. It can be resumed in the turn that answers that message."
            ),
            ResumeRefusal::NotTyped => format!(
                "Agent {agent} ended when the user pressed Stop, and was not resumed. It can be \
                 resumed only in answer to a message that the user types after the Stop."
            ),
            ResumeRefusal::CheckFailed => format!(
                "Agent {agent} ended when the user pressed Stop, and was not resumed: the check \
                 of whether this turn may resume it failed. Its work stays stopped until the \
                 user asks for it."
            ),
            ResumeRefusal::NotResumable | ResumeRefusal::ChangedInSetUp => format!(
                "Agent {agent} was stopped and won't be resumed. Treat its work as cancelled; \
                 only launch a new agent if the user explicitly asks."
            ),
        }
    }
}

/// The sending session's turn, as the resume check reads it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[expect(
    clippy::struct_excessive_bools,
    reason = "four independent facts the check reads, one per refusal it can give"
)]
pub struct ResumeSender {
    /// The sender is the user-facing session (RLM depth 0) and the request
    /// came from its own kernel.
    pub is_main: bool,
    /// The sender's turn is running and was not stopped.
    pub turn_live: bool,
    /// A prompt the user typed is queued behind the sender's turn.
    pub user_prompt_waiting: bool,
    /// The sender's turn answers a prompt the user typed after the last Stop.
    pub answers_typed_prompt: bool,
}

/// Whether the sender may resume a child carrying `marker` (Claude Code's
/// `Do` + `ao`). prime-agent applies the typed check always: cron fires,
/// `/loop` wakes and other agents' notices start turns nobody typed.
///
/// # Errors
///
/// The refusal the sender's model reads.
pub fn check_resume(marker: &StopMarker, sender: &ResumeSender) -> Result<(), ResumeRefusal> {
    if !marker.swept_by_stop {
        return Err(ResumeRefusal::NotResumable);
    }
    if !sender.is_main {
        return Err(ResumeRefusal::NotMain);
    }
    if !sender.turn_live || sender.user_prompt_waiting {
        return Err(ResumeRefusal::NotLive);
    }
    if !sender.answers_typed_prompt {
        return Err(ResumeRefusal::NotTyped);
    }
    Ok(())
}

/// Claude Code's `vt`: every stop notice starts with it.
const STOPPED: &str = "It is no longer running and no result will follow.";

/// The note of one child's stop notice (Claude Code's `Na` when the
/// child is resumable, else `Kr`; `Ma` appended when it had unread
/// messages).
#[must_use]
pub fn stop_notice_note(resumable: bool, unread_messages: bool) -> String {
    let mut note = if resumable {
        format!(
            "{STOPPED} The stop came before this turn began. If its work is still needed, send \
             it a message with rlm.send_message to resume it from its saved transcript."
        )
    } else {
        format!("{STOPPED} Do not start it again unless the user asks.")
    };
    if unread_messages {
        note.push_str(
            " It had not read your latest messages. If you resume it, repeat what still applies.",
        );
    }
    note
}

/// What a resumed child reads before the message that resumed it (Claude
/// Code's `Fo`).
pub const RESUMED_AFTER_STOP_NOTE: &str = "The user pressed Stop, which ended every background \
    agent, you among them. You have now been resumed, so a line above that tells you to stop and \
    wait no longer holds. A tool call that was running then may have run in part or in full, so \
    check before you repeat it. Background commands and agents that you started may have ended, \
    and their reports may be lost.";

/// The resumed child's message: the note as a system reminder ahead of the
/// delivered prompt.
#[must_use]
pub fn resumed_prompt(prompt: &str) -> String {
    format!("<system-reminder>\n{RESUMED_AFTER_STOP_NOTE}\n</system-reminder>\n\n{prompt}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_sweep_leaves_a_child_resumable_only_once_and_only_with_the_switch() {
        let mut marker = StopMarker::default();
        marker.sweep(/*leave_resumable*/ true);
        assert_eq!(
            marker,
            StopMarker {
                stopped_by_user: true,
                swept_by_stop: true,
                user_stop_count: 1,
            }
        );
        // A second Stop of a child already stopped by the user is final.
        marker.sweep(/*leave_resumable*/ true);
        assert_eq!(
            marker,
            StopMarker {
                stopped_by_user: true,
                swept_by_stop: false,
                user_stop_count: 2,
            }
        );
        let mut off = StopMarker::default();
        off.sweep(/*leave_resumable*/ false);
        assert_eq!(
            off,
            StopMarker {
                stopped_by_user: true,
                swept_by_stop: false,
                user_stop_count: 1,
            }
        );
    }

    #[test]
    fn the_resume_check_refuses_in_claude_codes_order() {
        let swept = StopMarker {
            stopped_by_user: true,
            swept_by_stop: true,
            user_stop_count: 1,
        };
        let mut closed = swept;
        closed.close();
        let live = ResumeSender {
            is_main: true,
            turn_live: true,
            user_prompt_waiting: false,
            answers_typed_prompt: true,
        };
        let cases = [
            (swept, live, Ok(())),
            (closed, live, Err(ResumeRefusal::NotResumable)),
            (
                swept,
                ResumeSender {
                    is_main: false,
                    turn_live: false,
                    ..live
                },
                Err(ResumeRefusal::NotMain),
            ),
            (
                swept,
                ResumeSender {
                    user_prompt_waiting: true,
                    ..live
                },
                Err(ResumeRefusal::NotLive),
            ),
            (
                swept,
                ResumeSender {
                    turn_live: false,
                    ..live
                },
                Err(ResumeRefusal::NotLive),
            ),
            (
                swept,
                ResumeSender {
                    answers_typed_prompt: false,
                    ..live
                },
                Err(ResumeRefusal::NotTyped),
            ),
        ];
        for (marker, sender, expected) in cases {
            assert_eq!(
                check_resume(&marker, &sender),
                expected,
                "{marker:?} {sender:?}"
            );
        }
    }

    #[test]
    fn the_stop_note_follows_resumability_and_unread_messages() {
        assert_eq!(
            stop_notice_note(/*resumable*/ false, /*unread_messages*/ false),
            "It is no longer running and no result will follow. Do not start it again unless \
             the user asks."
        );
        assert_eq!(
            stop_notice_note(/*resumable*/ true, /*unread_messages*/ true),
            "It is no longer running and no result will follow. The stop came before this turn \
             began. If its work is still needed, send it a message with rlm.send_message to \
             resume it from its saved transcript. It had not read your latest messages. If you \
             resume it, repeat what still applies."
        );
    }
}
