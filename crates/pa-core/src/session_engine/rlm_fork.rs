//! `rlm.spawn(..., agent="fork")`: a child that starts from its parent's
//! conversation (Claude Code 2.1.330's fork subagent). The child's session
//! file is a copy of the parent's, one level down, with the parent's
//! pending tool calls answered and a durable [`FORK_ENTRY_TYPE`] entry
//! that carries the parent's rendered system prompt and prompt-cache
//! lifetime, so the child's first request repeats the parent's last one as
//! a prefix and reads its cache. Design: `docs/design-agent-fork.md`.

use std::path::{Path, PathBuf};

use anyhow::{Context, Result, anyhow};
use pa_types::ai::CacheRetention;
use pa_types::session::{AgentMessage, FileEntry};
use serde::{Deserialize, Serialize};

use crate::session::manager::{ForkOptions, SessionManager};

/// The reserved `agent=` value that forks the calling session.
pub const FORK_AGENT: &str = "fork";

/// The custom entry type a fork child's session file carries.
pub const FORK_ENTRY_TYPE: &str = "rlm_fork";

/// The refusal inside a fork (Claude Code's `subagent_recursive_fork` text).
pub const REFORK_REFUSAL: &str = "rlm.spawn agent=\"fork\": Fork is not available inside a forked \
                                  worker. Complete your task directly using your tools.";

/// The answer to the cell that spawned the fork (Claude Code's text for a
/// non-Agent tool that started a fork).
pub const SPAWNING_CALL_RESULT: &str = "This call started a fork, and that fork is you. The \
                                        call's other work and its result belong to the parent.";

/// The answer to any other unanswered call of the parent's last message.
pub const OTHER_CALL_RESULT: &str = "This is the parent's call, not yours. It may not have run \
                                     yet, and its result goes to the parent.";

/// What a fork child inherits from its parent, recorded in its session
/// file ([`FORK_ENTRY_TYPE`]).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ForkInheritance {
    /// The parent's rendered system prompt, used verbatim.
    pub system_prompt: String,
    /// The parent session file the conversation was copied from.
    pub parent_session_file: String,
    /// The prompt-cache lifetime the parent's last conversation request
    /// was sent with (`None`: unknown, the child's own default applies).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_retention: Option<CacheRetention>,
    /// The parent's permission mode when it forked (Claude Code's
    /// spelling): the fork runs in it, as Claude Code's `bubble` agent runs
    /// in its parent's mode. `None` in a file written before this was
    /// recorded.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub permission_mode: Option<String>,
}

/// What a fork spawn hands its host: the parent's file and what the child
/// inherits besides the conversation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RlmForkSeed {
    pub parent_session_file: PathBuf,
    pub system_prompt: String,
    pub cache_retention: Option<CacheRetention>,
    pub permission_mode: Option<String>,
}

impl RlmForkSeed {
    /// The inheritance this seed records in the child's file.
    #[must_use]
    pub fn inheritance(&self) -> ForkInheritance {
        ForkInheritance {
            system_prompt: self.system_prompt.clone(),
            parent_session_file: self.parent_session_file.display().to_string(),
            cache_retention: self.cache_retention,
            permission_mode: self.permission_mode.clone(),
        }
    }
}

/// The lifetime `session_id`'s last main-conversation request was sent
/// with, as the provider recorded it (`None`: nothing recorded).
#[must_use]
pub fn recorded_cache_retention(session_id: &str) -> Option<CacheRetention> {
    pa_ai::conversation_cache::lifetime_ms(session_id).map(|ms| match ms {
        0 => CacheRetention::None,
        ms if ms > 5 * 60 * 1_000 => CacheRetention::Long,
        _ => CacheRetention::Short,
    })
}

/// The fork's kickoff: Claude Code's worker-fork directive adapted to the
/// kernel surface, then the parent's directive.
#[must_use]
pub fn fork_directive(prompt: &str) -> String {
    format!(
        "<fork-directive>
You are a worker fork. The transcript above is the parent's history \u{2014} inherited reference, not your situation. You are NOT a continuation of that agent. Execute ONE directive, then stop.

Hard rules:
- Do NOT spawn subagents with `rlm.spawn`. Any \"delegate\" or \"fork\" guidance above is for the parent; you ARE the fork, execute directly.
- One shot: report once and stop. No follow-up questions, no proposed next steps, no waiting for the user.
- Your final message is your report; it reaches the parent on its own. Do not send it with `agent_message.send`, and do not write report files.
- The parent's goal, heartbeats and progress updates to the user are not yours.

Guidelines (your directive may override any of these):
- Stay in scope. Other forks may be handling adjacent work; if you spot something outside your directive, note it in a sentence and move on.
- Open with one line restating your task, so the parent can spot scope drift at a glance.
- Be concise \u{2014} as short as the answer allows, no shorter. Plain text, no preamble, no meta-commentary.
- If you committed changes, list the paths and commit hashes in your report.
</fork-directive>

Directive: {prompt}"
    )
}

/// Seed a fork child's session in `session_dir`: copy the parent's
/// conversation at `depth` (without the parent's goal state), answer the
/// tool calls the parent's last message still waits on, record the
/// inheritance, and name the child (`name`: the copy would otherwise
/// carry the parent's name, for a host that names the child itself
/// afterwards `None`). Answers the child's session file.
///
/// # Errors
///
/// The parent file cannot be copied, or a row cannot be written.
pub fn seed_fork_session(
    seed: &RlmForkSeed,
    cwd: &Path,
    session_dir: &Path,
    depth: u64,
    name: Option<&str>,
) -> Result<PathBuf> {
    let mut manager = SessionManager::fork_from_with(
        &seed.parent_session_file,
        cwd,
        session_dir,
        ForkOptions {
            rlm_depth: Some(depth),
            drop_custom_types: &[crate::goals::GOAL_STATE_CUSTOM_TYPE],
        },
    )
    .map_err(|error| anyhow!("rlm.spawn agent=\"fork\": {error}"))?;
    let pending = unanswered_tool_calls(&manager);
    for (index, (id, name)) in pending.iter().enumerate() {
        // The newest call is the spawning cell; Claude Code answers the
        // single pending call that way, and a batch's last call is the one
        // still running.
        let text = if index + 1 == pending.len() {
            SPAWNING_CALL_RESULT
        } else {
            OTHER_CALL_RESULT
        };
        let message: AgentMessage = serde_json::from_value(serde_json::json!({
            "role": "toolResult",
            "toolCallId": id,
            "toolName": name,
            "content": [{ "type": "text", "text": text }],
            "isError": false,
            "timestamp": super::rlm_in_process::now_ms(),
        }))
        .context("build the fork's tool result")?;
        manager
            .append_message(message)
            .context("write the fork's tool result")?;
    }
    if let Some(name) = name {
        manager
            .append_session_info(name)
            .context("name the fork session")?;
    }
    manager
        .append_custom_entry(
            FORK_ENTRY_TYPE,
            Some(serde_json::to_value(seed.inheritance()).context("serialize the fork entry")?),
        )
        .context("write the fork entry")?;
    manager.flush_now().context("flush the fork session")?;
    manager
        .get_session_file()
        .map(Path::to_path_buf)
        .ok_or_else(|| anyhow!("rlm.spawn agent=\"fork\": the fork session has no file"))
}

/// The tool calls (id, name) of the branch's last assistant message that
/// no later tool result answers, in call order.
fn unanswered_tool_calls(manager: &SessionManager) -> Vec<(String, String)> {
    let branch = manager.get_branch(None);
    let Some(position) = branch.iter().rposition(|entry| {
        matches!(
            entry,
            FileEntry::Message {
                message: AgentMessage::Assistant(_),
                ..
            }
        )
    }) else {
        return Vec::new();
    };
    let FileEntry::Message {
        message: AgentMessage::Assistant(assistant),
        ..
    } = branch[position]
    else {
        return Vec::new();
    };
    let answered: Vec<&str> = branch[position + 1..]
        .iter()
        .filter_map(|entry| match entry {
            FileEntry::Message {
                message: AgentMessage::ToolResult(result),
                ..
            } => Some(result.tool_call_id.as_str()),
            _ => None,
        })
        .collect();
    assistant
        .content
        .iter()
        .filter_map(|block| match block {
            pa_types::ai::AssistantContentBlock::ToolCall(call)
                if !answered.contains(&call.id.as_str()) =>
            {
                Some((call.id.clone(), call.name.clone()))
            }
            _ => None,
        })
        .collect()
}

/// The newest fork inheritance a session file records (`None`: the
/// session is not a fork, or the file is unreadable).
#[must_use]
pub fn fork_inheritance_in_session_file(session_file: &Path) -> Option<ForkInheritance> {
    let content = std::fs::read_to_string(session_file).ok()?;
    content
        .lines()
        .rev()
        .filter(|line| line.contains(FORK_ENTRY_TYPE))
        .find_map(|line| {
            let value: serde_json::Value = serde_json::from_str(line.trim()).ok()?;
            if value.get("type").and_then(serde_json::Value::as_str) != Some("custom")
                || value.get("customType").and_then(serde_json::Value::as_str)
                    != Some(FORK_ENTRY_TYPE)
            {
                return None;
            }
            serde_json::from_value(value.get("data")?.clone()).ok()
        })
}

/// A session's facts the `rlm.spawn` bridge forks from (set by the engine
/// once it is built).
pub(crate) struct ForkSource {
    pub(crate) system_prompt: String,
    pub(crate) session_id: String,
    /// The session's persistence, flushed before the copy.
    pub(crate) session: std::sync::Weak<tokio::sync::Mutex<SessionManager>>,
    /// The durable conversation file (`None`: an in-memory session).
    pub(crate) session_file: Option<PathBuf>,
    /// Whether the session is itself a fork (a fork never forks again).
    pub(crate) is_fork: bool,
}

impl ForkSource {
    /// The seed for one fork of this session.
    ///
    /// # Errors
    ///
    /// The session is a fork, has no durable file, or the flush fails.
    pub(crate) async fn seed(&self) -> Result<RlmForkSeed> {
        if self.is_fork {
            anyhow::bail!(REFORK_REFUSAL);
        }
        if let Some(session) = self.session.upgrade() {
            session
                .lock()
                .await
                .flush_now()
                .context("rlm.spawn agent=\"fork\": flush the parent's conversation")?;
        }
        let Some(file) = self.session_file.clone().filter(|file| file.is_file()) else {
            anyhow::bail!(
                "rlm.spawn agent=\"fork\": this session's conversation is not on disk, so it \
                 cannot be forked"
            );
        };
        Ok(RlmForkSeed {
            parent_session_file: file,
            system_prompt: self.system_prompt.clone(),
            cache_retention: recorded_cache_retention(&self.session_id),
            // The mode the parent's permissions feature recorded (`default`
            // when none is installed or it has not decided yet).
            permission_mode: Some(crate::features::session_permission_mode(&self.session_id)),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entries(file: &Path) -> Vec<serde_json::Value> {
        std::fs::read_to_string(file)
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect()
    }

    #[test]
    fn the_seed_answers_the_pending_cell_and_records_the_inheritance() {
        let dir = tempfile::tempdir().unwrap();
        let parent_dir = dir.path().join("parent");
        let mut parent = SessionManager::persisted(dir.path(), &parent_dir);
        parent.new_session(&crate::session::manager::NewSessionOptions::default());
        let message =
            |value: serde_json::Value| -> AgentMessage { serde_json::from_value(value).unwrap() };
        parent
            .append_message(message(serde_json::json!({
                "role": "user", "content": "find it", "timestamp": 1
            })))
            .unwrap();
        parent
            .append_custom_entry(
                crate::goals::GOAL_STATE_CUSTOM_TYPE,
                Some(serde_json::json!({ "goal": "parent's" })),
            )
            .unwrap();
        parent
            .append_message(message(serde_json::json!({
                "role": "assistant",
                "content": [{ "type": "toolCall", "id": "call-1", "name": "python_repl",
                              "arguments": { "code": "await rlm.spawn('x', name='f', agent='fork')" } }],
                "api": "anthropic-messages", "provider": "p", "model": "m",
                "usage": { "input": 0, "output": 0, "cacheRead": 0, "cacheWrite": 0, "totalTokens": 0,
                           "cost": { "input": 0, "output": 0, "cacheRead": 0, "cacheWrite": 0, "total": 0 } },
                "stopReason": "toolUse", "timestamp": 2
            })))
            .unwrap();
        parent.flush_now().unwrap();
        let seed = RlmForkSeed {
            parent_session_file: parent.get_session_file().unwrap().to_path_buf(),
            system_prompt: "the parent's prompt".into(),
            cache_retention: Some(CacheRetention::Long),
            permission_mode: Some("acceptEdits".into()),
        };
        let child_dir = dir.path().join("child");
        let file = seed_fork_session(&seed, dir.path(), &child_dir, 1, None).unwrap();
        let rows = entries(&file);
        assert_eq!(rows[0]["rlmDepth"], 1);
        assert_eq!(
            rows[0]["parentSession"],
            seed.parent_session_file.display().to_string()
        );
        assert!(
            rows.iter()
                .all(|row| row["customType"] != crate::goals::GOAL_STATE_CUSTOM_TYPE),
            "the parent's goal is not copied: {rows:#?}"
        );
        let tail: Vec<&serde_json::Value> = rows.iter().rev().take(2).collect();
        assert_eq!(
            (
                &tail[1]["message"]["role"],
                &tail[1]["message"]["toolCallId"],
                &tail[1]["message"]["content"][0]["text"],
                &tail[0]["customType"],
            ),
            (
                &serde_json::json!("toolResult"),
                &serde_json::json!("call-1"),
                &serde_json::json!(SPAWNING_CALL_RESULT),
                &serde_json::json!(FORK_ENTRY_TYPE),
            )
        );
        assert_eq!(
            fork_inheritance_in_session_file(&file),
            Some(seed.inheritance())
        );
        assert_eq!(
            fork_inheritance_in_session_file(&seed.parent_session_file),
            None
        );
    }
}
