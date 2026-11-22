//! Facts about a live session that features read but do not own: its
//! conversation log (Claude Code's `transcript_path`), its permission
//! mode (Claude Code's `permission_mode`) and what started the run it is
//! in ([`TurnOrigin`]). The session engine records the log when it builds
//! a session and the turn origin as it admits rows; whoever owns the mode
//! (the permissions feature, the native plan mode) records it when it
//! changes. The registry is bounded: the oldest sessions' facts are
//! dropped first.

use std::collections::{HashMap, VecDeque};
use std::path::PathBuf;
use std::sync::{Mutex, OnceLock, PoisonError};

/// The most sessions whose facts are kept.
const MAX_SESSIONS: usize = 256;

#[derive(Debug, Clone, Default)]
struct Facts {
    transcript_path: Option<PathBuf>,
    permission_mode: Option<String>,
    /// The `permissionMode` the session's agent definition declares.
    agent_permission_mode: Option<String>,
    inherited_permission_mode: Option<String>,
    /// The permissions feature asks before some commands run (an `ask`
    /// rule, or the `ask` fallback).
    permission_prompts: bool,
    /// The `hooks` blocks the session's model-visible Claude Code skills
    /// declared, as `(skill name, hooks value)`; empty when none did.
    skill_hooks: Vec<(String, serde_json::Value)>,
    turn_origin: Option<TurnOrigin>,
}

/// What put the session's current run in motion, as far as the engine
/// admitted it: a policy that holds only on unattended turns (Claude
/// Code's `/steward` fence) lifts it for [`TurnOrigin::Typed`] alone.
///
/// A run's origin only moves away from `Typed`: every row that joins a
/// running turn (a folded steer, a background notice, a queued follow-up)
/// records its own origin, and none of those is `Typed`, so whatever joins
/// a typed turn ends the attended part of it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TurnOrigin {
    /// A line the user typed into an idle session, delivered at once.
    Typed,
    /// A line the user queued behind work, or steered into a running turn.
    Queued,
    /// A scheduled task or wake-up fire (`scheduled_task_fire`).
    Scheduled,
    /// A background notice: a finished `bash()` job, a monitor batch, a
    /// moved cell's end, a feature notice, an agent's terminal notice.
    Notice,
    /// Any other row the host injected (a goal continuation, an agent
    /// message).
    Injected,
    /// A prompt a program sent (print mode, the RPC surface, an embedder).
    Program,
}

/// Background notice row types ([`TurnOrigin::Notice`]).
const NOTICE_ROW_TYPES: [&str; 7] = [
    crate::session_engine::messages::ASYNC_BASH_COMPLETION_CUSTOM_TYPE,
    crate::session_engine::messages::MONITOR_EVENT_CUSTOM_TYPE,
    crate::session_engine::messages::BACKGROUND_CELL_CUSTOM_TYPE,
    super::FEATURE_NOTICE_CUSTOM_TYPE,
    crate::session_engine::rlm_notices::RLM_CHILD_TERMINAL_NOTICE_CUSTOM_TYPE,
    crate::session_engine::rlm_notices::RLM_CHILD_FAILURE_CUSTOM_TYPE,
    "agent_watch_notice",
];

impl TurnOrigin {
    /// The origin of a host row of `custom_type` admitted as a turn or
    /// folded into one.
    #[must_use]
    pub fn of_custom_row(custom_type: &str) -> Self {
        if custom_type == crate::cron::tasks::SCHEDULED_TASK_FIRE_CUSTOM_TYPE {
            TurnOrigin::Scheduled
        } else if NOTICE_ROW_TYPES.contains(&custom_type) {
            TurnOrigin::Notice
        } else {
            TurnOrigin::Injected
        }
    }

    /// The lowercase name (`typed`, `queued`, ...).
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            TurnOrigin::Typed => "typed",
            TurnOrigin::Queued => "queued",
            TurnOrigin::Scheduled => "scheduled",
            TurnOrigin::Notice => "notice",
            TurnOrigin::Injected => "injected",
            TurnOrigin::Program => "program",
        }
    }
}

#[derive(Default)]
struct Registry {
    facts: HashMap<String, Facts>,
    /// Session ids, oldest first.
    order: VecDeque<String>,
}

fn registry() -> std::sync::MutexGuard<'static, Registry> {
    static REGISTRY: OnceLock<Mutex<Registry>> = OnceLock::new();
    REGISTRY
        .get_or_init(Mutex::default)
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
}

fn update(session_id: &str, change: impl FnOnce(&mut Facts)) {
    let mut registry = registry();
    if !registry.facts.contains_key(session_id) {
        if registry.order.len() >= MAX_SESSIONS
            && let Some(oldest) = registry.order.pop_front()
        {
            registry.facts.remove(&oldest);
        }
        registry.order.push_back(session_id.to_string());
    }
    change(registry.facts.entry(session_id.to_string()).or_default());
}

/// Record session `session_id`'s conversation log.
pub fn set_session_transcript_path(session_id: &str, path: Option<PathBuf>) {
    update(session_id, |facts| facts.transcript_path = path);
}

/// Session `session_id`'s conversation log, when it persists one.
#[must_use]
pub fn session_transcript_path(session_id: &str) -> Option<PathBuf> {
    registry()
        .facts
        .get(session_id)
        .and_then(|facts| facts.transcript_path.clone())
}

/// Record session `session_id`'s permission mode in Claude Code's spelling
/// (`default`, `acceptEdits`, `plan`, `bypassPermissions`, `dontAsk`).
pub fn set_session_permission_mode(session_id: &str, mode: &str) {
    update(session_id, |facts| {
        facts.permission_mode = Some(mode.to_string());
    });
}

/// Session `session_id`'s permission mode; `default` when nothing recorded
/// one.
#[must_use]
pub fn session_permission_mode(session_id: &str) -> String {
    registry()
        .facts
        .get(session_id)
        .and_then(|facts| facts.permission_mode.clone())
        .unwrap_or_else(|| "default".to_string())
}

/// Record the `permissionMode` session `session_id`'s agent definition
/// declares (Claude Code's spelling). The permissions feature narrows the
/// session's mode to it; it never widens one.
pub fn set_session_agent_permission_mode(session_id: &str, mode: Option<String>) {
    update(session_id, |facts| facts.agent_permission_mode = mode);
}

/// The `permissionMode` session `session_id`'s agent declares, if any.
#[must_use]
pub fn session_agent_permission_mode(session_id: &str) -> Option<String> {
    registry()
        .facts
        .get(session_id)
        .and_then(|facts| facts.agent_permission_mode.clone())
}

/// Record the permission mode session `session_id` inherits from the
/// parent it was forked from (an `rlm.spawn(agent="fork")` child, Claude
/// Code's `bubble` agent): the parent's mode when it forked, in Claude
/// Code's spelling. The permissions feature starts the session in it.
pub fn set_session_inherited_permission_mode(session_id: &str, mode: Option<String>) {
    update(session_id, |facts| facts.inherited_permission_mode = mode);
}

/// The permission mode session `session_id` inherits from its parent, if
/// it is a fork.
#[must_use]
pub fn session_inherited_permission_mode(session_id: &str) -> Option<String> {
    registry()
        .facts
        .get(session_id)
        .and_then(|facts| facts.inherited_permission_mode.clone())
}

/// Record whether session `session_id`'s permissions ask before some
/// commands run (an `ask` rule or the `ask` fallback); the bash edit diff's
/// default reads it.
pub fn set_session_permission_prompts(session_id: &str, prompts: bool) {
    update(session_id, |facts| facts.permission_prompts = prompts);
}

/// Whether session `session_id`'s permissions ask before some commands
/// run; `false` when nothing recorded it (no permissions feature).
#[must_use]
pub fn session_permission_prompts(session_id: &str) -> bool {
    registry()
        .facts
        .get(session_id)
        .is_some_and(|facts| facts.permission_prompts)
}

/// Record the `hooks` blocks declared by session `session_id`'s model-visible
/// Claude Code skills, as `(skill name, hooks value)` pairs. The session engine
/// records these once it has resolved the visible skills (trust and shadowing
/// already applied); the hooks feature reads them when it builds the session's
/// hooks and bounds-checks each block.
pub fn set_session_skill_hooks(session_id: &str, hooks: Vec<(String, serde_json::Value)>) {
    update(session_id, |facts| facts.skill_hooks = hooks);
}

/// The `hooks` blocks session `session_id`'s model-visible skills declared;
/// empty when none did or the session recorded none.
#[must_use]
pub fn session_skill_hooks(session_id: &str) -> Vec<(String, serde_json::Value)> {
    registry()
        .facts
        .get(session_id)
        .map(|facts| facts.skill_hooks.clone())
        .unwrap_or_default()
}

/// Record what put session `session_id`'s current run in motion (the
/// session engine, at admission and at every fold into a running turn).
pub fn set_session_turn_origin(session_id: &str, origin: TurnOrigin) {
    update(session_id, |facts| facts.turn_origin = Some(origin));
}

/// What put session `session_id`'s current run in motion; `None` before
/// the engine admitted anything (or for a session without features).
#[must_use]
pub fn session_turn_origin(session_id: &str) -> Option<TurnOrigin> {
    registry()
        .facts
        .get(session_id)
        .and_then(|facts| facts.turn_origin)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn facts_are_recorded_per_session_and_bounded() {
        assert_eq!(session_permission_mode("facts-a"), "default");
        assert_eq!(session_transcript_path("facts-a"), None);
        set_session_transcript_path("facts-a", Some(PathBuf::from("/s/a.jsonl")));
        set_session_permission_mode("facts-a", "plan");
        assert_eq!(
            session_transcript_path("facts-a"),
            Some(PathBuf::from("/s/a.jsonl"))
        );
        assert_eq!(session_permission_mode("facts-a"), "plan");
        assert_eq!(session_permission_mode("facts-b"), "default");
        for n in 0..=MAX_SESSIONS {
            set_session_permission_mode(&format!("facts-fill-{n}"), "dontAsk");
        }
        assert_eq!(session_permission_mode("facts-a"), "default");
        assert!(registry().facts.len() <= MAX_SESSIONS);
    }

    #[test]
    fn skill_hooks_are_recorded_per_session() {
        assert!(session_skill_hooks("sh-a").is_empty());
        let hooks = vec![(
            "deploy".to_string(),
            serde_json::json!({ "PreToolUse": [] }),
        )];
        set_session_skill_hooks("sh-a", hooks.clone());
        assert_eq!(session_skill_hooks("sh-a"), hooks);
        assert!(session_skill_hooks("sh-b").is_empty());
    }
}
