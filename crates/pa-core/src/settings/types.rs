//! Settings types. All fields optional; JSON values of the wrong type load
//! as `None` (the TS access-time typechecks), never a load error.

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum MermaidRenderingMode {
    Off,
    Final,
    Streaming,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum UpdateChannel {
    Stable,
    Nightly,
}

/// Thinking levels in wire form ("off" | "minimal" | "low" | "medium" | "high" | "xhigh" | "max").
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ThinkingLevelSetting {
    Off,
    Minimal,
    Low,
    Medium,
    High,
    Xhigh,
    Max,
}

impl ThinkingLevelSetting {
    /// The reverse of [`ThinkingLevelSetting::model_level`]: a live switch (daemon
    /// `set_thinking_level`) persists a model-vocabulary level as the settings default.
    #[must_use]
    pub fn from_model_level(level: pa_types::ai::ModelThinkingLevel) -> ThinkingLevelSetting {
        match level {
            pa_types::ai::ModelThinkingLevel::Off => ThinkingLevelSetting::Off,
            pa_types::ai::ModelThinkingLevel::Minimal => ThinkingLevelSetting::Minimal,
            pa_types::ai::ModelThinkingLevel::Low => ThinkingLevelSetting::Low,
            pa_types::ai::ModelThinkingLevel::Medium => ThinkingLevelSetting::Medium,
            pa_types::ai::ModelThinkingLevel::High => ThinkingLevelSetting::High,
            pa_types::ai::ModelThinkingLevel::Xhigh => ThinkingLevelSetting::Xhigh,
            pa_types::ai::ModelThinkingLevel::Max => ThinkingLevelSetting::Max,
        }
    }

    /// The same level in the shared model vocabulary: the settings default
    /// feeds session thinking-level resolution.
    #[must_use]
    pub fn model_level(self) -> pa_types::ai::ModelThinkingLevel {
        match self {
            ThinkingLevelSetting::Off => pa_types::ai::ModelThinkingLevel::Off,
            ThinkingLevelSetting::Minimal => pa_types::ai::ModelThinkingLevel::Minimal,
            ThinkingLevelSetting::Low => pa_types::ai::ModelThinkingLevel::Low,
            ThinkingLevelSetting::Medium => pa_types::ai::ModelThinkingLevel::Medium,
            ThinkingLevelSetting::High => pa_types::ai::ModelThinkingLevel::High,
            ThinkingLevelSetting::Xhigh => pa_types::ai::ModelThinkingLevel::Xhigh,
            ThinkingLevelSetting::Max => pa_types::ai::ModelThinkingLevel::Max,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum QueueModeSetting {
    All,
    #[serde(alias = "oneAtATime")]
    OneAtATime,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum TransportSetting {
    Auto,
    Sse,
    WebSocket,
    #[serde(rename = "websocket-cached")]
    WebSocketCached,
}

fn deserialize_threshold_percent<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<f64>, D::Error> {
    let value = serde_json::Value::deserialize(deserializer)?;
    Ok(value
        .as_f64()
        .filter(|percent| pa_types::compaction::is_valid_threshold_percent(*percent)))
}

/// `number | "unlimited"` autonomous limit.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum AutonomousLimitSetting {
    Number(f64),
    Unlimited(String),
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CompactionSettings {
    pub enabled: Option<bool>,
    /// Percentage ceiling for automatic compaction; invalid values behave as unset.
    #[serde(default, deserialize_with = "deserialize_threshold_percent")]
    pub threshold_percent: Option<f64>,
    pub reserve_tokens: Option<u64>,
    pub keep_recent_tokens: Option<u64>,
    /// Optional hard cap on context tokens before auto-compaction fires
    /// (`compaction.maxContextTokens`; no default).
    pub max_context_tokens: Option<u64>,
    pub agent_callable: Option<bool>,
    /// `compaction.cachePrefix`: the summary request continues the live
    /// conversation so its prefix is a prompt-cache read (Claude Code's
    /// `tengu_compact_cache_prefix`). Opt-in (off unless set to `true`)
    /// pending validation against a live provider's prompt cache.
    pub cache_prefix: Option<bool>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BranchSummarySettings {
    pub reserve_tokens: Option<u64>,
    pub skip_prompt: Option<bool>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AutoRefineSettings {
    pub enabled: Option<bool>,
    pub turn_interval: Option<u64>,
    pub compact: Option<bool>,
    pub cooldown_ms: Option<u64>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProviderWaitSettings {
    pub enabled: Option<bool>,
    pub base_delay_ms: Option<u64>,
    pub max_delay_ms: Option<u64>,
    pub max_attempts: Option<u64>,
    pub max_wait_ms: Option<u64>,
    /// Park sessions for provider-reported resets beyond the bounded wait (default true).
    pub pause_until_reset: Option<bool>,
    /// Maximum single park duration (default 24h, clamped to 7d).
    pub max_pause_ms: Option<u64>,
    /// Maximum parks per quota episode (default 8).
    pub max_parks: Option<u64>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProviderRetrySettings {
    pub timeout_ms: Option<u64>,
    pub max_retry_delay_ms: Option<u64>,
    /// Connection-outage retry budget (`retry.provider.connectionWaitMs`):
    /// how long connection-level failures keep retrying past `maxRetries`.
    pub connection_wait_ms: Option<u64>,
    pub wait_for_usage: Option<ProviderWaitSettings>,
}

/// Provider-failover settings (`retry.failover`): when another configured
/// provider serves the same model, a provider that exhausts its quick
/// retries hands the turn to the next one instead of failing it.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RetryFailoverSettings {
    pub enabled: Option<bool>,
    /// Retries per provider before switching (default 5).
    pub max_retries: Option<u64>,
    /// First backoff delay, doubling each retry (default 1000ms).
    pub base_delay_ms: Option<u64>,
    /// Backoff ceiling per retry (default 30000ms).
    pub max_delay_ms: Option<u64>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RetrySettings {
    pub enabled: Option<bool>,
    pub max_retries: Option<u64>,
    pub base_delay_ms: Option<u64>,
    pub failover: Option<RetryFailoverSettings>,
    pub provider: Option<ProviderRetrySettings>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TerminalSettings {
    pub show_images: Option<bool>,
    pub clear_on_shrink: Option<bool>,
    pub show_terminal_progress: Option<bool>,
    pub fullscreen_mouse: Option<bool>,
    /// `terminal.inlineMode`: the TUI renders inline (finished transcript entries go to the
    /// terminal's native scrollback) instead of on the alternate screen. Off by default.
    pub inline_mode: Option<bool>,
}

/// `kernel`: the Python kernel's settings.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct KernelSettings {
    /// What the kernel and its `bash()` children inherit from the host environment:
    /// `"inherit"` (default: everything) or `"scrub-credentials"` (without the model-provider
    /// API keys Prime Agent manages). Read from the global scope only.
    pub environment: Option<String>,
    /// What the `edit` skill checks against the model's reads before it writes a file:
    /// `"stale"` (default: refuse a file changed on disk since the model read it),
    /// `"read"` (also refuse an existing file the model never read, Claude Code's Edit rule)
    /// or `"off"`.
    pub edit_read_check: Option<String>,
}

/// `sandbox`: OS-level confinement of the Python kernel (and everything it spawns) and of the `!`
/// user-bash lane. Unset is `off`: nothing changes.
///
/// ```json
/// "sandbox": { "mode": "workspace-write", "network": false, "writableRoots": ["~/.cache/uv"] }
/// "sandbox": { "mode": "workspace-write", "network": "allowlist",
///              "allowedHosts": ["pypi.org", "*.pythonhosted.org"], "deniedHosts": ["evil.example"] }
/// ```
///
/// A project file may only tighten it (a stricter `mode`, a stricter `network`, more
/// `deniedHosts`); `writableRoots` and `allowedHosts` are read from the global scope only.
/// `--sandbox <mode>` replaces the mode for one run.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SandboxSettings {
    /// `off` (default) | `read-only` | `workspace-write`. An unrecognized value fails closed to
    /// `read-only`.
    pub mode: Option<String>,
    /// What confined processes may reach: `true` (every socket), `false` (only pipes and unix
    /// sockets; the default), or `"allowlist"`: only the hosts `allowedHosts` names, through a
    /// local proxy that asks the user about any other host (`"allowed"` / `"denied"` spell the
    /// booleans). Unset with `allowedHosts` given means `"allowlist"`; an unrecognized string
    /// fails closed to `false`.
    pub network: Option<SandboxNetworkSetting>,
    /// Extra directories writable under `workspace-write` (`~/` expands, relative paths resolve
    /// against the working directory).
    pub writable_roots: Option<Vec<String>>,
    /// The hosts the `allowlist` network reaches: `example.com` (exactly), `*.example.com`
    /// (subdomains), `**.example.com` (the domain and its subdomains), IP literals.
    pub allowed_hosts: Option<Vec<String>>,
    /// Hosts the `allowlist` network never reaches, and never asks about (same patterns; deny
    /// wins over allow).
    pub denied_hosts: Option<Vec<String>>,
}

/// `sandbox.network`: the original boolean, or a mode name.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum SandboxNetworkSetting {
    Enabled(bool),
    Mode(String),
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ImageSettings {
    pub auto_resize: Option<bool>,
    pub block_images: Option<bool>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ThinkingBudgetsSettings {
    pub minimal: Option<u64>,
    pub low: Option<u64>,
    pub medium: Option<u64>,
    pub high: Option<u64>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AutonomousSettings {
    pub max_continuations: Option<AutonomousLimitSetting>,
    pub max_turns: Option<AutonomousLimitSetting>,
    pub max_tokens: Option<AutonomousLimitSetting>,
    pub timeout_ms: Option<AutonomousLimitSetting>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MarkdownSettings {
    pub code_block_indent: Option<String>,
    pub mermaid: Option<MermaidRenderingMode>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BundledSkillsSettings {
    pub websearch: Option<bool>,
}

/// `webSearchProvider`: the service the bundled websearch skill queries.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum WebSearchProvider {
    #[default]
    Serper,
    /// You.com Eco Search.
    Eco,
}

impl WebSearchProvider {
    /// The provider's id: its settings value, its auth-store slot, and the
    /// kernel's `PRIME_AGENT_WEBSEARCH_PROVIDER` value.
    #[must_use]
    pub fn id(self) -> &'static str {
        match self {
            WebSearchProvider::Serper => crate::auth::SERPER_CREDENTIAL_ID,
            WebSearchProvider::Eco => crate::auth::ECO_CREDENTIAL_ID,
        }
    }

    /// The environment variable whose nonblank value overrides the stored key.
    #[must_use]
    pub fn api_key_env(self) -> &'static str {
        match self {
            WebSearchProvider::Serper => "SERPER_API_KEY",
            WebSearchProvider::Eco => "YOU_API_KEY",
        }
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WarningSettings {
    pub anthropic_extra_usage: Option<bool>,
}

/// `reminders`: the per-turn `<system-reminder>` notes, each switchable.
/// Unset keys keep the defaults (`changedFiles`, `taskList` and `tokensLeft`
/// on, the rest off; see `session_engine::reminders`).
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ReminderSettings {
    /// A file the model read changed on disk since.
    pub changed_files: Option<bool>,
    /// A cell re-read a file that had not changed since its last read.
    pub read_dedup: Option<bool>,
    /// The `tasks` skill has not been used for a while.
    pub task_list: Option<bool>,
    /// Several assistant turns in a row said nothing to the user.
    pub silent_turns: Option<bool>,
    /// Time elapsed since the session started.
    pub elapsed_time: Option<bool>,
    /// Tokens left in the context window (`<total_tokens>`).
    pub tokens_left: Option<bool>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AgentTracesSettings {
    pub enabled: Option<bool>,
}

/// `factory` (the agent factory's opt-in gate): `factory.enabled` is
/// unset/false by default, and the `/factory on` client command persists
/// it. Both the daemon's `factory_activity` lane advertisement and the
/// kernel's factory gate read the same shared settings key.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FactorySettings {
    pub enabled: Option<bool>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TelemetrySettings {
    pub enabled: Option<bool>,
    pub notice_shown: Option<bool>,
    /// Local JSONL mirror at `<agentDir>/telemetry.jsonl` (default on:
    /// user-observable transparency).
    pub local_mirror: Option<bool>,
}

/// The default time limit for user `python_repl` cells: 60 seconds.
pub const DEFAULT_PYTHON_CELL_TIMEOUT_MS: u64 = 60_000;

/// The settings document: every known field optional; unknown keys preserved.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct Settings {
    pub onboarding_shown: Option<bool>,
    pub onboarding_completed: Option<bool>,
    pub default_provider: Option<String>,
    pub default_model: Option<String>,
    pub subagent_default_model: Option<String>,
    pub update_channel: Option<UpdateChannel>,
    pub recent_models: Option<Vec<String>>,
    pub auxiliary_model: Option<String>,
    pub default_thinking_level: Option<ThinkingLevelSetting>,
    pub default_service_tier: Option<String>,
    pub rlm_max_depth: Option<u64>,
    /// `number | "off" | "none"`; raw JSON because the TS getter validates at access time.
    pub idle_eviction_minutes: Option<serde_json::Value>,
    /// Session archiving age rule: sessions untouched for this many days are
    /// moved to the daemon's archive directory. `number | "off" | "none"`; raw
    /// JSON validated at access time (same grammar as `idleEvictionMinutes`).
    pub session_archive_max_age_days: Option<serde_json::Value>,
    /// Session archiving count rule: keep at most this many unarchived sessions (newest by mtime
    /// win); `0 | "off" | "none"` disables. Raw JSON validated at access time.
    pub session_archive_max_sessions: Option<serde_json::Value>,
    pub transport: Option<TransportSetting>,
    pub steering_mode: Option<QueueModeSetting>,
    pub follow_up_mode: Option<QueueModeSetting>,
    pub theme: Option<String>,
    pub compaction: Option<CompactionSettings>,
    pub auto_refine: Option<AutoRefineSettings>,
    /// Master switch for harness creation and context loading; unset preserves enabled behavior.
    pub harness_refinements: Option<bool>,
    pub agent_traces: Option<AgentTracesSettings>,
    pub factory: Option<FactorySettings>,
    pub telemetry: Option<TelemetrySettings>,
    pub branch_summary: Option<BranchSummarySettings>,
    pub retry: Option<RetrySettings>,
    pub provider_backup_model: Option<String>,
    /// Model ("provider/model-id" or a bare model id) that serves turns attaching images when the
    /// session model does not accept image input. Default: none - image turns on a text-only model
    /// fail with a configuration hint instead of silently dropping the images.
    pub image_model: Option<String>,
    /// Default time limit for user `python_repl` cells, in milliseconds
    /// (default [`DEFAULT_PYTHON_CELL_TIMEOUT_MS`]; `0` disables). A cell
    /// running longer is interrupted; the model can pass a per-call
    /// `timeout` instead. Daemonless sessions never arm it.
    pub python_cell_timeout_ms: Option<u64>,
    pub autonomous: Option<AutonomousSettings>,
    /// Custom shell that runs every kernel `bash()` and user-bash command as
    /// `<shell> -c <command>`: an absolute path to an existing executable,
    /// validated once at session start (a bad value fails session creation
    /// naming this setting). Only global settings can select this executable.
    pub shell_path: Option<String>,
    pub quiet_startup: Option<bool>,
    pub shell_command_prefix: Option<String>,
    pub npm_command: Option<Vec<String>>,
    /// Execution reads this from global settings only; project overrides are ignored.
    pub mcp_servers: Option<serde_json::Map<String, serde_json::Value>>,
    /// Extra local MCP service-catalog files (~-relative allowed), merged after the
    /// compiled built-ins; first source wins per id, and no bundled id can be shadowed.
    /// Read from global settings only, like executable MCP server configuration.
    pub mcp_catalog_sources: Option<Vec<String>>,
    pub packages: Option<Vec<serde_json::Value>>,
    pub skills: Option<Vec<String>>,
    pub prompts: Option<Vec<String>>,
    pub themes: Option<Vec<String>>,
    pub enable_skill_commands: Option<bool>,
    /// `fileCheckpointingEnabled` (Claude Code's key): back up the files the
    /// kernel's edit helpers write so `/rewind` can restore code (on when
    /// unset; see `file_history`).
    pub file_checkpointing_enabled: Option<bool>,
    pub bundled_skills: Option<BundledSkillsSettings>,
    /// Read from global settings only, like the stored keys it selects between.
    pub web_search_provider: Option<WebSearchProvider>,
    pub enable_builtin_skills: Option<bool>,
    pub terminal: Option<TerminalSettings>,
    pub images: Option<ImageSettings>,
    pub kernel: Option<KernelSettings>,
    /// OS-level confinement of the kernel and the commands it runs (off when unset).
    pub sandbox: Option<SandboxSettings>,
    pub enabled_models: Option<Vec<String>>,
    /// Rust-only daemon-level model allowlist: a model outside fails loudly instead
    /// of resolving, with no fallback. `None` is unrestricted.
    pub allowed_models: Option<Vec<String>>,
    pub tree_filter_mode: Option<String>,
    /// `chatDetail`: the conversation-detail level Ctrl+O cycles and persists
    /// ("overview"/"details"/"all"); `None` reads as the `overview` startup level.
    pub chat_detail: Option<String>,
    pub thinking_budgets: Option<ThinkingBudgetsSettings>,
    pub editor_padding_x: Option<u64>,
    pub autocomplete_max_visible: Option<u64>,
    pub show_hardware_cursor: Option<bool>,
    /// Typing `:name` in the prompt editor suggests matching emoji (unset means on).
    pub emoji_shortcodes: Option<bool>,
    pub markdown: Option<MarkdownSettings>,
    pub warnings: Option<WarningSettings>,
    pub session_dir: Option<String>,
    /// TCP port for the optional daemon mesh listener (read from the global
    /// scope only, TS #2517 `daemonPort`). When set, the daemon listens on
    /// the machine's Tailscale address at this port in addition to the
    /// unix socket, requiring the per-machine token on every command.
    /// Default: unset - no TCP listener.
    pub daemon_port: Option<u64>,
    /// Address the daemon TCP listener binds (read from the global scope
    /// only, TS #2517 `daemonTcpBindHost`). Default: the machine's
    /// Tailscale address. TCP carries the per-machine token in plaintext,
    /// so set this only to a trusted interface; `0.0.0.0` exposes the
    /// token to every on-path peer.
    pub daemon_tcp_bind_host: Option<String>,
    /// Log per-request provider timing phases to the diagnostic log
    /// (unset means OFF, exactly the TS default).
    pub request_timing: Option<bool>,
    /// `lengthContinuations`: how many times in a row a reply cut off at the
    /// output-token limit auto-continues (upstream #969). Unset or 0 is
    /// OFF, the TS v0.9.8 behavior (a truncated reply ends the turn).
    pub length_continuations: Option<u64>,
    /// `askUserQuestionTimeout` (Claude Code's key): how long `rlm.ask_user`
    /// waits before it answers with the away-from-keyboard text (`60s`,
    /// `5m`, `10m`, any `<n>s`/`<n>m`); unset, `never` or `default` waits
    /// for the user.
    pub ask_user_question_timeout: Option<String>,
    /// `plansDirectory` (Claude Code's key): where plan-mode plan files
    /// live, relative to the project root and inside it; unset is
    /// `<agent dir>/plans`.
    pub plans_directory: Option<String>,
    /// `repetitionGuard`: stop a degenerate looping generation mid-stream
    /// instead of streaming it to the output cap (upstream #1798):
    /// `"thinking"` (the default when unset) guards reasoning only, `"all"`
    /// (or `true`) guards reply text too, `"off"` (or `false`) disables it.
    /// Raw JSON validated at access time.
    pub repetition_guard: Option<serde_json::Value>,
    /// `reminders`: which per-turn reminders the model receives.
    pub reminders: Option<ReminderSettings>,
    /// Ordered cross-model fallback chain (`provider/model-id` entries,
    /// upstream #1465): once a turn's same-model provider failover is
    /// spent on a retryable failure (or a provider cooldown beyond the wait
    /// cap), the turn continues on the next entry. Default: empty - no
    /// cross-model fallback.
    pub fallback_models: Option<Vec<String>>,
    /// `contentFilter`: enable the refusal prediction and content filtering
    /// system that guards outbound API requests. When enabled, requests are
    /// scored for refusal probability and filtered/rewritten if needed.
    /// Default: OFF (unset or false).
    pub content_filter: Option<bool>,
    /// `outputStyle` (Claude Code's key): the output style the system
    /// prompt carries (`default`, a built-in, or a custom style's name).
    /// Unset is the default style.
    pub output_style: Option<String>,
    /// `editorMode` (Claude Code's key): `"vim"` turns on the prompt
    /// editor's vim keys; unset or `"normal"` keeps the default keys.
    pub editor_mode: Option<String>,
    /// `statusLine` (Claude Code's shape: `{ "type": "command", "command",
    /// "padding", "refreshInterval" }`): a command whose output renders
    /// under the prompt. Raw JSON validated by the client. Unset is off.
    pub status_line: Option<serde_json::Value>,
    /// `disableSkillShellExecution` (Claude Code's key): `true` leaves
    /// `` !`cmd` `` blocks in custom commands unexpanded. Unset runs them.
    pub disable_skill_shell_execution: Option<bool>,
    /// `autoMemoryEnabled` (Claude Code's key): the per-project auto-memory
    /// directory and its `MEMORY.md` index in the prompt. Unset is ON.
    pub auto_memory_enabled: Option<bool>,
    /// `claudeCodeUserInstructions`: also read Claude Code's user-scope
    /// instruction files (`~/.claude/CLAUDE.md`, `~/.claude/rules/`). Unset
    /// is OFF, so installing Claude Code never changes this agent's prompt.
    pub claude_code_user_instructions: Option<bool>,
    /// `claudeCodeUserSkills`: also load Claude Code's user skills
    /// (`~/.claude/skills/<name>/SKILL.md`, `CLAUDE_CONFIG_DIR` aware) into
    /// the skills inventory. Unset is OFF, like `claudeCodeUserInstructions`:
    /// installing Claude Code never grows this agent's prompt. The project's
    /// `.claude/skills` load in a trusted workspace regardless.
    pub claude_code_user_skills: Option<bool>,
    /// `claudeCodeMemory`: also load Claude Code's per-project memory tier
    /// (`~/.claude/projects/<same-slug>/memory/`) and user-scope memory
    /// (`~/.claude/projects/<home-slug>/memory/`), `CLAUDE_CONFIG_DIR` aware,
    /// as prompt-level overlays beside prime-agent's own auto memory. Unset
    /// is OFF, like `claudeCodeUserInstructions`: installing Claude Code
    /// never grows this agent's prompt. Prime-agent's own memory files win
    /// on filename collision.
    pub claude_code_memory: Option<bool>,
    /// `autoMemoryDirectory` (Claude Code's key): override the auto-memory
    /// directory for prime-agent's own tier. Claude Code's precedence
    /// (`policy > flag > user`): an [`AutoMemoryPolicy`] hook can set it
    /// (hook defaults to `None` — no enterprise layer here), else
    /// `PRIME_AGENT_AUTO_MEMORY_DIRECTORY` env (the flag equivalent), else
    /// this user-settings field. Claude Code excludes `projectSettings` for
    /// security; this agent has no projectSettings tier, so nothing to
    /// gate — a checked-in `.prime/agent/settings.json` would still be
    /// workspace-trust gated like every project file. Does NOT affect the
    /// Claude Code overlay directory (that follows
    /// `CLAUDE_CODE_REMOTE_MEMORY_DIR` or `~/.claude`). Unset is the default
    /// `<agent dir>/projects/<slug>/memory/`.
    pub auto_memory_directory: Option<String>,
    /// `autoMemoryExcluded` (Claude Code's `excluded` on the memory-read
    /// filter): memory file names that are skipped during enumeration on
    /// every tier (primary and overlays). An exact-filename match.
    /// Default: empty.
    pub auto_memory_excluded: Option<Vec<String>>,
    /// `autoMemoryExcludedPrefixes` (Claude Code's `excludedPrefixes`):
    /// memory file names that start with any of these prefixes are skipped
    /// on every tier. Default: empty.
    pub auto_memory_excluded_prefixes: Option<Vec<String>>,
    /// Unknown keys survive load/save round-trips (forward compatibility).
    #[serde(flatten, skip_serializing_if = "serde_json::Map::is_empty")]
    pub extra: serde_json::Map<String, serde_json::Value>,
}
