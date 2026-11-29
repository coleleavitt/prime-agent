//! Autonomous mode: run-state accounting, limits, continuation text, gate evaluation, and the
//! per-turn continuation driver. The [`AutonomousDriver`] trait is the policy seam the session turn
//! loop consults after every settled turn.

mod driver;
mod gates;

use std::collections::HashMap;
use std::path::Path;

pub use driver::{
    AutonomousDriver,
    AutonomousFollowUp,
    AutonomousFollowUpFuture,
    AutonomousStopReason,
    ShellAutonomousDriver,
};
pub use gates::{ChildProcessResult, ShellGateRunner, should_autonomously_continue};
use serde::{Deserialize, Serialize};

pub const DEFAULT_AUTONOMOUS_CONTINUATION_PROMPT: &str = "No human input is available in autonomous mode. Continue working until the host evaluator, verifier, or configured autonomous limits stop the run. If you were asking the user a question, make a reasonable assumption and verify it. If you believe you are blocked, prove it with host-observable evidence, preserve that evidence, and keep looking for safe progress while budget remains. Do not end the session yourself; the verifier/evaluator decides completion when configured gates pass.";

pub const DEFAULT_MAX_CONTINUATIONS: u64 = 3;
pub const DEFAULT_MAX_TURNS: u64 = 12;
pub const DEFAULT_MAX_TOKENS: u64 = 80_000;
pub const DEFAULT_TIMEOUT_MS: u64 = 30 * 60 * 1000;
pub const DEFAULT_GATE_MAX_RETRIES: u64 = 3;
pub const DEFAULT_GATE_TIMEOUT_MS: u64 = 5 * 60 * 1000;
/// One keep-alive continuation per 25 minutes of continuous subagent
/// activity, strictly below the default wall-clock budget.
pub const DEFAULT_SUBAGENT_KEEP_ALIVE_MS: u64 = 25 * 60 * 1000;
/// Largest keep-alive window accepted (a Node-era clamp; still a sane cap).
pub const MAX_SUBAGENT_KEEP_ALIVE_MS: u64 = 2_147_483_647;
/// JSON-safe sentinel meaning "no cap".
pub const UNLIMITED_AUTONOMOUS_LIMIT: u64 = 9_007_199_254_740_991;

/// The durable autonomous status row's custom type (`/autonomous` output and
/// the driver's stop rows share it).
pub const AUTONOMOUS_STATUS_CUSTOM_TYPE: &str = "autonomous_status";

/// User-facing configuration (`/autonomous` options).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct AgentAutonomousConfig {
    pub enabled: Option<bool>,
    pub max_continuations: Option<u64>,
    pub max_turns: Option<u64>,
    pub max_tokens: Option<u64>,
    pub timeout_ms: Option<u64>,
    pub continuation_prompt: Option<String>,
    pub gates: Option<AgentAutonomousGateConfig>,
    /// `0` disables the subagent keep-alive valve.
    pub subagent_keep_alive_ms: Option<u64>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct AgentAutonomousGateConfig {
    pub commands: Option<Vec<String>>,
    pub max_retries: Option<u64>,
    pub timeout_ms: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AgentAutonomousGateFailure {
    pub command: String,
    pub attempt: u64,
    pub exit_text: String,
    pub output: String,
}

/// Hard limits after normalization.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AutonomousLimits {
    pub max_continuations: u64,
    pub max_turns: u64,
    pub max_tokens: u64,
    pub timeout_ms: u64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AgentAutonomousStatus {
    pub enabled: bool,
    pub continuations_used: u64,
    pub turns_used: u64,
    pub tokens_used: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub started_at: Option<u64>,
    pub limits: AutonomousLimits,
    pub gates: NormalizedGateConfig,
    pub gate_attempts: HashMap<String, u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_gate_failure: Option<AgentAutonomousGateFailure>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub subagent_keep_alive_ms: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct NormalizedGateConfig {
    pub commands: Vec<String>,
    pub max_retries: u64,
    pub timeout_ms: u64,
}

/// The mutable runtime state for one autonomous run.
#[derive(Debug, Clone, PartialEq)]
pub struct AutonomousRuntimeState {
    pub enabled: bool,
    pub continuations_used: u64,
    pub turns_used: u64,
    pub tokens_used: u64,
    pub started_at: Option<u64>,
    pub limits: AutonomousLimits,
    pub continuation_prompt: String,
    pub gates: NormalizedGateConfig,
    pub gate_attempts: HashMap<String, u64>,
    pub last_gate_failure: Option<AgentAutonomousGateFailure>,
    pub last_gate_failure_snapshot: Option<GitWorktreeSnapshot>,
    pub subagent_keep_alive_ms: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AutonomousLimitReason {
    MaxContinuations,
    MaxTurns,
    MaxTokens,
    TimeoutMs,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AutonomousGateResult {
    Passed,
    Failed,
    RetryExhausted,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AutonomousDecisionReason {
    MissingTerminalEvidence,
    GateFailed,
    NotNeeded,
    LimitReached,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AutonomousDecision {
    pub should_continue: bool,
    pub reason: AutonomousDecisionReason,
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct GitWorktreeSnapshot {
    pub status: String,
    pub diff: String,
    pub untracked_hash: String,
}

#[must_use]
pub fn is_unlimited_autonomous_limit(value: u64) -> bool {
    value >= UNLIMITED_AUTONOMOUS_LIMIT
}

fn normalize_limit(value: Option<u64>, default: u64) -> u64 {
    value.filter(|value| *value > 0).unwrap_or(default)
}

fn normalize_subagent_keep_alive_ms(value: Option<u64>) -> u64 {
    if value == Some(0) {
        return 0;
    }
    normalize_limit(value, DEFAULT_SUBAGENT_KEEP_ALIVE_MS).min(MAX_SUBAGENT_KEEP_ALIVE_MS)
}

/// The `autonomous` setting's limits (`maxContinuations`, `maxTurns`,
/// `maxTokens`, `timeoutMs`: a positive number or `"unlimited"`), as the
/// `default_limits` a session's runtime state starts from. Flags given to
/// `--autonomous` or `/autonomous on` still win; an unset or invalid value
/// falls through to the built-in default.
#[must_use]
#[expect(
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    reason = "the number is finite and clamped to [1, UNLIMITED_AUTONOMOUS_LIMIT] before the cast"
)]
pub fn settings_default_limits(cwd: &Path, agent_dir: &Path) -> AgentAutonomousConfig {
    use crate::settings::AutonomousLimitSetting;
    let manager = crate::settings::SettingsManager::create(cwd, agent_dir);
    let Some(settings) = manager.settings().autonomous.as_ref() else {
        return AgentAutonomousConfig::default();
    };
    let limit = |value: &Option<AutonomousLimitSetting>| match value.as_ref()? {
        AutonomousLimitSetting::Number(number) if number.is_finite() && *number >= 1.0 => {
            Some(number.min(UNLIMITED_AUTONOMOUS_LIMIT as f64) as u64)
        }
        AutonomousLimitSetting::Unlimited(text)
            if text.trim().eq_ignore_ascii_case("unlimited") =>
        {
            Some(UNLIMITED_AUTONOMOUS_LIMIT)
        }
        AutonomousLimitSetting::Number(_) | AutonomousLimitSetting::Unlimited(_) => None,
    };
    AgentAutonomousConfig {
        max_continuations: limit(&settings.max_continuations),
        max_turns: limit(&settings.max_turns),
        max_tokens: limit(&settings.max_tokens),
        timeout_ms: limit(&settings.timeout_ms),
        ..AgentAutonomousConfig::default()
    }
}

pub fn create_autonomous_runtime_state(
    config: Option<&AgentAutonomousConfig>,
    default_limits: Option<&AgentAutonomousConfig>,
) -> AutonomousRuntimeState {
    let defaults = AgentAutonomousConfig::default();
    let defaults = default_limits.unwrap_or(&defaults);
    let enabled = config.is_some_and(|config| config.enabled == Some(true));
    let Some(config) = config else {
        return AutonomousRuntimeState {
            enabled: false,
            continuations_used: 0,
            turns_used: 0,
            tokens_used: 0,
            started_at: None,
            limits: AutonomousLimits {
                max_continuations: normalize_limit(
                    defaults.max_continuations,
                    DEFAULT_MAX_CONTINUATIONS,
                ),
                max_turns: normalize_limit(defaults.max_turns, DEFAULT_MAX_TURNS),
                max_tokens: normalize_limit(defaults.max_tokens, DEFAULT_MAX_TOKENS),
                timeout_ms: normalize_limit(defaults.timeout_ms, DEFAULT_TIMEOUT_MS),
            },
            continuation_prompt: DEFAULT_AUTONOMOUS_CONTINUATION_PROMPT.to_string(),
            gates: NormalizedGateConfig {
                commands: Vec::new(),
                max_retries: DEFAULT_GATE_MAX_RETRIES,
                timeout_ms: DEFAULT_GATE_TIMEOUT_MS,
            },
            gate_attempts: HashMap::new(),
            last_gate_failure: None,
            last_gate_failure_snapshot: None,
            subagent_keep_alive_ms: normalize_subagent_keep_alive_ms(None),
        };
    };
    AutonomousRuntimeState {
        enabled,
        continuations_used: 0,
        turns_used: 0,
        tokens_used: 0,
        started_at: enabled.then(now_millis),
        limits: AutonomousLimits {
            max_continuations: normalize_limit(
                config.max_continuations,
                normalize_limit(defaults.max_continuations, DEFAULT_MAX_CONTINUATIONS),
            ),
            max_turns: normalize_limit(
                config.max_turns,
                normalize_limit(defaults.max_turns, DEFAULT_MAX_TURNS),
            ),
            max_tokens: normalize_limit(
                config.max_tokens,
                normalize_limit(defaults.max_tokens, DEFAULT_MAX_TOKENS),
            ),
            timeout_ms: normalize_limit(
                config.timeout_ms,
                normalize_limit(defaults.timeout_ms, DEFAULT_TIMEOUT_MS),
            ),
        },
        continuation_prompt: config
            .continuation_prompt
            .as_deref()
            .map(str::trim)
            .filter(|text| !text.is_empty())
            .unwrap_or(DEFAULT_AUTONOMOUS_CONTINUATION_PROMPT)
            .to_string(),
        gates: NormalizedGateConfig {
            commands: config
                .gates
                .as_ref()
                .and_then(|gates| gates.commands.clone())
                .unwrap_or_default(),
            max_retries: normalize_limit(
                config.gates.as_ref().and_then(|gates| gates.max_retries),
                DEFAULT_GATE_MAX_RETRIES,
            ),
            timeout_ms: normalize_limit(
                config.gates.as_ref().and_then(|gates| gates.timeout_ms),
                DEFAULT_GATE_TIMEOUT_MS,
            ),
        },
        gate_attempts: HashMap::new(),
        last_gate_failure: None,
        last_gate_failure_snapshot: None,
        subagent_keep_alive_ms: normalize_subagent_keep_alive_ms(config.subagent_keep_alive_ms),
    }
}

/// Enable/disable the run; enabling resets all counters and failure state.
pub fn set_autonomous_enabled(state: &mut AutonomousRuntimeState, enabled: bool) {
    state.enabled = enabled;
    state.gate_attempts.clear();
    state.last_gate_failure = None;
    state.last_gate_failure_snapshot = None;
    if enabled {
        state.continuations_used = 0;
        state.turns_used = 0;
        state.tokens_used = 0;
        state.started_at = Some(now_millis());
    } else {
        state.started_at = None;
    }
}

/// Apply only the fields present in `config`; the rest keep their values.
pub fn set_autonomous_limits(state: &mut AutonomousRuntimeState, config: &AgentAutonomousConfig) {
    state.limits.max_continuations =
        normalize_limit(config.max_continuations, state.limits.max_continuations);
    state.limits.max_turns = normalize_limit(config.max_turns, state.limits.max_turns);
    state.limits.max_tokens = normalize_limit(config.max_tokens, state.limits.max_tokens);
    state.limits.timeout_ms = normalize_limit(config.timeout_ms, state.limits.timeout_ms);
    if let Some(prompt) = config.continuation_prompt.as_deref().map(str::trim)
        && !prompt.is_empty()
    {
        state.continuation_prompt = prompt.to_string();
    }
    if let Some(gates) = &config.gates {
        if let Some(commands) = &gates.commands {
            state.gates.commands.clone_from(commands);
        }
        state.gates.max_retries = normalize_limit(gates.max_retries, state.gates.max_retries);
        state.gates.timeout_ms = normalize_limit(gates.timeout_ms, state.gates.timeout_ms);
    }
    if config.subagent_keep_alive_ms.is_some() {
        state.subagent_keep_alive_ms =
            normalize_subagent_keep_alive_ms(config.subagent_keep_alive_ms);
    }
}

#[must_use]
pub fn autonomous_status(state: &AutonomousRuntimeState) -> AgentAutonomousStatus {
    AgentAutonomousStatus {
        enabled: state.enabled,
        continuations_used: state.continuations_used,
        turns_used: state.turns_used,
        tokens_used: state.tokens_used,
        started_at: state.started_at,
        limits: state.limits,
        gates: state.gates.clone(),
        gate_attempts: state.gate_attempts.clone(),
        last_gate_failure: state.last_gate_failure.clone(),
        subagent_keep_alive_ms: Some(state.subagent_keep_alive_ms),
    }
}

/// Account one settled assistant message (per-message usage accounting).
pub fn add_autonomous_usage(
    state: &mut AutonomousRuntimeState,
    usage: Option<&pa_types::ai::Usage>,
) {
    if !state.enabled {
        return;
    }
    state.turns_used += 1;
    state.tokens_used += autonomous_token_delta(usage);
}

/// Spend of discarded empty-turn attempts (upstream #1896): the tokens
/// count, but no turn is consumed.
pub fn add_autonomous_discarded_usage(
    state: &mut AutonomousRuntimeState,
    usage: Option<&[pa_types::ai::Usage]>,
) {
    if !state.enabled {
        return;
    }
    for attempt in usage.unwrap_or_default() {
        state.tokens_used += autonomous_token_delta(Some(attempt));
    }
}

pub fn add_autonomous_continuation(state: &mut AutonomousRuntimeState) {
    if !state.enabled {
        return;
    }
    state.continuations_used += 1;
}

/// Cache-read tokens are repeated context served from the provider cache;
/// count input + output + cache-write only.
#[must_use]
pub fn autonomous_token_delta(usage: Option<&pa_types::ai::Usage>) -> u64 {
    match usage {
        Some(usage) => usage.input + usage.output + usage.cache_write,
        None => 0,
    }
}

/// The disabled status snapshot (TS `emptyAutonomousStatus`): what
/// `wait_for_headless_completion` answers when no run is (or was) enabled.
#[must_use]
pub fn disabled_autonomous_status() -> AgentAutonomousStatus {
    let state = create_autonomous_runtime_state(None, None);
    autonomous_status(&state)
}

/// Limit check against a completed run's status snapshot: the same counters the runtime state
/// carries.
#[must_use]
pub fn autonomous_limit_reason_of_status(
    status: &AgentAutonomousStatus,
    now: u64,
) -> Option<AutonomousLimitReason> {
    if status.continuations_used >= status.limits.max_continuations {
        return Some(AutonomousLimitReason::MaxContinuations);
    }
    if status.turns_used >= status.limits.max_turns {
        return Some(AutonomousLimitReason::MaxTurns);
    }
    if status.tokens_used >= status.limits.max_tokens {
        return Some(AutonomousLimitReason::MaxTokens);
    }
    if let Some(started_at) = status.started_at
        && now.saturating_sub(started_at) >= status.limits.timeout_ms
    {
        return Some(AutonomousLimitReason::TimeoutMs);
    }
    None
}

/// Limit check against the current counters.
#[must_use]
pub fn autonomous_limit_reason(
    state: &AutonomousRuntimeState,
    now: u64,
) -> Option<AutonomousLimitReason> {
    if state.continuations_used >= state.limits.max_continuations {
        return Some(AutonomousLimitReason::MaxContinuations);
    }
    if state.turns_used >= state.limits.max_turns {
        return Some(AutonomousLimitReason::MaxTurns);
    }
    if state.tokens_used >= state.limits.max_tokens {
        return Some(AutonomousLimitReason::MaxTokens);
    }
    if let Some(started_at) = state.started_at
        && now.saturating_sub(started_at) >= state.limits.timeout_ms
    {
        return Some(AutonomousLimitReason::TimeoutMs);
    }
    None
}

#[must_use]
pub fn build_autonomous_gate_failure_continuation(
    failure: &AgentAutonomousGateFailure,
    max_retries: u64,
    timestamp: u64,
) -> String {
    format!(
        "[autonomous-continuation: gate-failed]\n\nAutonomous quality gate failed (attempt {}/{}): `{}` {}.\n{}\n\nContinue working. Fix the failure, then produce terminal evidence. Timestamp: {}.",
        failure.attempt,
        max_retries,
        failure.command,
        failure.exit_text,
        if failure.output.is_empty() {
            String::new()
        } else {
            format!("\nOutput:\n{}\n", failure.output)
        },
        crate::session::manager::format_iso(timestamp as i64),
    )
}

#[must_use]
pub fn autonomous_continuation_text(state: &AutonomousRuntimeState) -> String {
    format!("[autonomous-continuation]\n\n{}", state.continuation_prompt)
}

/// The continuation row an in-run continuation hook returns to the agent loop; the loop emits and
/// persists it through its own message events.
#[must_use]
pub fn autonomous_continuation_loop_row(
    text: &str,
    timestamp: u64,
) -> pa_agent::types::AgentMessage {
    pa_agent::types::AgentMessage::Standard(pa_agent::types::Message::User(
        pa_agent::types::UserMessage {
            content: pa_agent::types::UserContent::Parts(vec![pa_agent::types::UserPart::Text(
                pa_agent::types::TextContent {
                    text: text.to_string(),
                    text_signature: None,
                },
            )]),
            timestamp: timestamp as i64,
        },
    ))
}

/// Keep-alive message delivered while subagents are still active.
#[must_use]
pub fn create_autonomous_subagent_keep_alive_text(state: &AutonomousRuntimeState) -> String {
    let minutes = (state.subagent_keep_alive_ms / 60_000).max(1);
    let plural = if minutes == 1 { "" } else { "s" };
    format!(
        "[autonomous-continuation: subagent-keep-alive]\n\nSubagents have been running for at least {minutes} minute{plural} without a reply or exit being delivered. Check their status (for example agent_observe, rlm.list_subagents, or process inspection) and cancel or unblock any that are hung; then continue working."
    )
}

/// Highest recorded gate attempt (across the failure record and per-command
/// counts): the terminal-gate headline a headless client prints.
#[must_use]
pub fn latest_autonomous_gate_attempt(status: &AgentAutonomousStatus) -> u64 {
    let from_failure = status
        .last_gate_failure
        .as_ref()
        .map_or(0, |failure| failure.attempt);
    let from_attempts = status.gate_attempts.values().copied().max().unwrap_or(0);
    from_failure.max(from_attempts)
}

/// Human description of an autonomous limit (`<limit> reached (used/cap)`).
#[must_use]
pub fn describe_autonomous_limit(
    status: &AgentAutonomousStatus,
    reason: AutonomousLimitReason,
    now: u64,
) -> String {
    match reason {
        AutonomousLimitReason::MaxContinuations => format!(
            "maxContinuations reached ({}/{})",
            status.continuations_used, status.limits.max_continuations
        ),
        AutonomousLimitReason::MaxTurns => format!(
            "maxTurns reached ({}/{})",
            status.turns_used, status.limits.max_turns
        ),
        AutonomousLimitReason::MaxTokens => format!(
            "maxTokens reached ({}/{})",
            status.tokens_used, status.limits.max_tokens
        ),
        AutonomousLimitReason::TimeoutMs => {
            let elapsed = status
                .started_at
                .map_or(0, |started_at| now.saturating_sub(started_at));
            format!("timeoutMs reached ({elapsed}/{})", status.limits.timeout_ms)
        }
    }
}

#[must_use]
pub fn now_millis() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_millis() as u64)
        .unwrap_or_default()
}
