//! `experimental`: Claude Code's flag-gated behaviors. Most ship OFF unless
//! their setting or environment variable turns them on; the three CC
//! defaults-on knobs (`usageLimitWrapUp`, `idleCompaction`,
//! `modelProposedGoals`) match CC's shape and can be turned off through
//! the same keys / env vars.
//!
//! The settings document carries them in one `experimental` object (read
//! from the merged document's unknown keys, so the typed [`Settings`] stays
//! untouched):
//!
//! ```json
//! "experimental": {
//!   "usageLimitWrapUp": true, "usageLimitWrapUpThreshold": 0.95,
//!   "goalEvaluator": true, "goalEvaluatorModel": "provider/model-id",
//!   "modelProposedGoals": true,
//!   "idleCompaction": true, "idleCompactionMinutes": 54, "idleCompactionMinTokens": 200000,
//!   "idleCompactionAfterMs": 3240000,
//!   "observer": true, "observerModel": "provider/model-id", "observerInstructions": "...",
//!   "advisorModel": "provider/model-id",
//!   "coordinatorMode": true, "coordinatorExtraTools": ["Bash"],
//!   "coordinatorForceWorkerInheritModel": true, "coordinatorPropagateNestedMemory": true,
//!   "coordinatorSkillGuidance": true,
//!   "briefMode": true, "autocompactOffer": true,
//!   "continueMode": "autonomous",
//!   "resumeAfterStop": true
//! }
//! ```
//!
//! An environment variable wins over the document (`1`/`true`/`on` enables,
//! `0`/`false`/`off` disables): see the `*_ENV` constants. Values of the
//! wrong type read as unset.
//!
//! [`Settings`]: super::types::Settings

use serde_json::Value;

use crate::continuation::ContinueMode;

/// The settings key holding the object.
pub const EXPERIMENTAL_KEY: &str = "experimental";

/// Disables the default-on output-limit recovery when `lengthContinuations`
/// is unset (`0`); it is pure robustness, so it is the one default-on entry.
pub const OUTPUT_LIMIT_RECOVERY_ENV: &str = "PRIME_AGENT_OUTPUT_LIMIT_RECOVERY";
/// Turns the usage-limit wrap-up on or off.
pub const USAGE_LIMIT_WRAP_UP_ENV: &str = "PRIME_AGENT_USAGE_LIMIT_WRAP_UP";
/// Turns the goal evaluator on or off.
pub const GOAL_EVALUATOR_ENV: &str = "PRIME_AGENT_GOAL_EVALUATOR";
/// Turns model-proposed goals (`rlm.propose_goal`) on or off.
pub const MODEL_PROPOSED_GOALS_ENV: &str = "PRIME_AGENT_MODEL_PROPOSED_GOALS";
/// Turns idle compaction on or off.
pub const IDLE_COMPACTION_ENV: &str = "PRIME_AGENT_IDLE_COMPACT";
/// Overrides the idle-compaction token floor (Claude Code's
/// `CLAUDE_CODE_IDLE_COMPACT_MIN_TOKENS`).
pub const IDLE_COMPACTION_MIN_TOKENS_ENV: &str = "PRIME_AGENT_IDLE_COMPACT_MIN_TOKENS";
/// Turns observer agents on or off (Claude Code's
/// `CLAUDE_CODE_EXPERIMENTAL_OBSERVER_AGENTS`).
pub const OBSERVER_ENV: &str = "PRIME_AGENT_EXPERIMENTAL_OBSERVER_AGENTS";
/// Names the advisor model (`provider/model-id`), enabling `rlm.advisor`.
pub const ADVISOR_MODEL_ENV: &str = "PRIME_AGENT_ADVISOR_MODEL";
/// Turns coordinator mode on or off (Claude Code's
/// `CLAUDE_CODE_COORDINATOR_MODE`).
pub const COORDINATOR_MODE_ENV: &str = "PRIME_AGENT_COORDINATOR_MODE";
/// Comma-separated tools (Claude Code names like `Bash`, `mcp__<server>`, or
/// host-request types) a coordinator may still use (Claude Code's
/// `CLAUDE_CODE_COORDINATOR_EXTRA_TOOLS`).
pub const COORDINATOR_EXTRA_TOOLS_ENV: &str = "PRIME_AGENT_COORDINATOR_EXTRA_TOOLS";
/// Ignores a coordinator's `model=` on `rlm.spawn` so workers inherit the
/// session model (Claude Code's
/// `CLAUDE_CODE_COORDINATOR_FORCE_WORKER_INHERIT_MODEL`).
pub const COORDINATOR_FORCE_WORKER_INHERIT_MODEL_ENV: &str =
    "PRIME_AGENT_COORDINATOR_FORCE_WORKER_INHERIT_MODEL";
/// Delivers the nested instruction files a worker loaded to its
/// coordinator (Claude Code's `CLAUDE_CODE_COORDINATOR_PROPAGATE_NESTED_MEMORY`).
pub const COORDINATOR_PROPAGATE_NESTED_MEMORY_ENV: &str =
    "PRIME_AGENT_COORDINATOR_PROPAGATE_NESTED_MEMORY";
/// Adds the skill-briefing guidance to the coordinator prompt (Claude Code's
/// `CLAUDE_CODE_COORDINATOR_SKILL_GUIDANCE`).
pub const COORDINATOR_SKILL_GUIDANCE_ENV: &str = "PRIME_AGENT_COORDINATOR_SKILL_GUIDANCE";
/// Starts sessions in brief mode (Claude Code's `CLAUDE_CODE_BRIEF`).
pub const BRIEF_MODE_ENV: &str = "PRIME_AGENT_BRIEF";
/// Offers a threshold compaction to the user instead of running it silently
/// (Claude Code 2.1.310's autocompact offer).
pub const AUTOCOMPACT_OFFER_ENV: &str = "PRIME_AGENT_AUTOCOMPACT_OFFER";
/// Turns the auto-refine review's multi-vote verification on or off. Mirrors
/// Claude Code's extract-memories gate (`MAX_VERIFY_CLAIMS` / `VOTES_PER_CLAIM`
/// / `REFUTATIONS_REQUIRED`): fans out three parallel reviewers and the
/// majority verdict wins, so one bad reviewer no longer admits a bad
/// refinement. Default off; it triples the side-model spend on every review.
pub const MULTI_VOTE_REFINE_ENV: &str = "PRIME_AGENT_MULTI_VOTE_REFINE";
/// Turns the post-fix recurrence probe on or off. When on, the
/// auto-refine review boundary scans the failure ledger for recurrences of
/// fingerprints tied to accepted entries via
/// `HarnessEntry::targets_fingerprints`; each hit is logged at INFO level
/// so an operator can see which fixes have failed to prevent recurrence.
/// Does NOT yet auto-revert; that is a separate switch.
pub const AUTO_REFINE_RECURRENCE_PROBE_ENV: &str = "PRIME_AGENT_AUTO_REFINE_RECURRENCE_PROBE";
/// Turns the recurrence auto-revert on or off. Requires the probe to be on
/// too (`autoRefineRecurrenceProbe` / [`AUTO_REFINE_RECURRENCE_PROBE_ENV`]).
/// When on, each probe hit is grouped by its originating refinement result
/// and surfaced as a rollback plan on the harness `pending_reverts`
/// extension; when both this and
/// `autoRefineRecurrenceRevertApply` are on, the plans are applied as a
/// rollback refinement on the next auto-refine boundary. Default off:
/// reverting on recurrence is a destructive operation and the opt-in
/// surface mirrors `autoRefineRecurrenceProbe`.
pub const AUTO_REFINE_RECURRENCE_REVERT_ENV: &str = "PRIME_AGENT_AUTO_REFINE_RECURRENCE_REVERT";
/// Applies the planned recurrence reverts (`autoRefineRecurrenceRevert`
/// surfaces plans; this flag applies them). Requires the revert flag to be
/// on too. Default off.
pub const AUTO_REFINE_RECURRENCE_REVERT_APPLY_ENV: &str =
    "PRIME_AGENT_AUTO_REFINE_RECURRENCE_REVERT_APPLY";
/// Turns Claude Code's per-turn memory-extraction cadence on or off (Claude
/// Code's `CLAUDE_CODE_POST_TURN_MEMORY`). With it on, the refinement
/// pipeline runs at every settled turn in addition to compaction, gated by
/// the usual skip guards: no new user prose since the last extraction, the
/// turn already wrote memory through `rlm.memory`, an extraction is already
/// in flight. Off by default: per-turn refinements multiply the side-model
/// spend. RAVO still gates every proposal, so a bad per-turn fire cannot
/// admit a bad memory.
pub const PER_TURN_MEMORY_ENV: &str = "PRIME_AGENT_POST_TURN_MEMORY";
/// Turns the per-turn "Churned for 3m 4s \u{00B7} done 11:47 AM" chat row
/// on or off (Claude Code 2.1.316's `showTurnDuration`, default on there).
/// Prime-agent renders an in-stream `turn_duration` custom row at every
/// settled turn with CC's eight-verb hashed selector
/// (`["Baked","Brewed","Churned","Cogitated","Cooked","Crunched","Saut\u{00E9}ed","Worked"]`),
/// duration since `turn_start`, and localised completion clock time.
pub const SHOW_TURN_DURATION_ENV: &str = "PRIME_AGENT_SHOW_TURN_DURATION";

/// Leaves the RLM children a sweeping Stop ends resumable by the parent's
/// model (Claude Code 2.1.330's `tengu_tender_feather`, off by default
/// there): see [`crate::session_engine::rlm_stop`].
pub const RESUME_AFTER_STOP_ENV: &str = "PRIME_AGENT_RESUME_AFTER_STOP";

/// Overrides `continueMode` (`interactive` / `autonomous`).
pub const CONTINUE_MODE_ENV: &str = "PRIME_AGENT_CONTINUE_MODE";

/// Claude Code's near-limit threshold on the five-hour window's utilization
/// (`cS`).
pub const DEFAULT_USAGE_LIMIT_WRAP_UP_THRESHOLD: f64 = 0.95;
/// Claude Code fires idle compaction at 0.9 of the one-hour prompt-cache
/// TTL (`fireAtFraction` default `Cao`): 54 minutes.
pub const DEFAULT_IDLE_COMPACTION_MINUTES: u64 = 54;
/// Claude Code's default idle-compaction token floor (`_ao`).
pub const DEFAULT_IDLE_COMPACTION_MIN_TOKENS: u64 = 200_000;
/// Claude Code's lowest accepted idle-compaction floor (`Rao`).
pub const MIN_IDLE_COMPACTION_MIN_TOKENS: u64 = 100_000;

/// The resolved `experimental` knobs.
#[derive(Debug, Clone, PartialEq)]
#[expect(
    clippy::struct_excessive_bools,
    reason = "independent on/off switches, one per flag-gated behavior"
)]
pub struct ExperimentalSettings {
    pub usage_limit_wrap_up: bool,
    /// Utilization fraction (0..=1) at which the wrap-up note arms.
    pub usage_limit_wrap_up_threshold: f64,
    pub goal_evaluator: bool,
    /// `provider/model-id` for the evaluator; `None` uses the session model.
    pub goal_evaluator_model: Option<String>,
    pub model_proposed_goals: bool,
    pub idle_compaction: bool,
    /// How long a session sits idle before it compacts:
    /// `idleCompactionAfterMs`, else `idleCompactionMinutes` (Claude Code's
    /// `CLAUDE_CODE_SLEEP_COMPACT_AFTER_MS` / `fireAtFraction` of the cache
    /// TTL).
    pub idle_compaction_after_ms: u64,
    pub idle_compaction_min_tokens: u64,
    pub observer: bool,
    /// `provider/model-id` for the observer; `None` uses the session model.
    pub observer_model: Option<String>,
    /// Supplemental postamble appended to each digest (Claude Code's
    /// `observerMessage`).
    pub observer_instructions: Option<String>,
    /// `provider/model-id` of the advisor; `None` leaves `rlm.advisor` off.
    pub advisor_model: Option<String>,
    /// The root session only coordinates workers (Claude Code's coordinator
    /// mode): orchestration requests only, and the coordinator prompt.
    pub coordinator_mode: bool,
    /// What a coordinator may use beyond orchestration
    /// (`coordinatorExtraTools`).
    pub coordinator_extra_tools: Vec<String>,
    pub coordinator_force_worker_inherit_model: bool,
    pub coordinator_propagate_nested_memory: bool,
    pub coordinator_skill_guidance: bool,
    /// Sessions start in brief mode: replies go through
    /// `rlm.send_user_message` (`/brief` toggles it per session).
    pub brief_mode: bool,
    /// A threshold (not overflow) auto-compaction asks the user first, through
    /// the session's confirmation surface (Claude Code 2.1.310's autocompact
    /// offer); a declined offer is suppressed until the next compaction. Off
    /// leaves threshold compaction silent, and a session with no surface
    /// (print, headless, unwatched) compacts without asking.
    pub autocompact_offer: bool,
    /// The auto-refine review fans out three parallel reviewers and the
    /// majority verdict wins (Claude Code's extract-memories verification
    /// loop). Off by default — three reviewers per auto-refine review is
    /// pricey; see [`MULTI_VOTE_REFINE_ENV`] for the runtime toggle.
    pub multi_vote_refine: bool,
    /// Scan the failure ledger at the auto-refine review boundary for
    /// recurrences of fingerprints tied to accepted entries, log each hit
    /// at INFO. Off by default; pure read side-effect (no auto-revert).
    pub auto_refine_recurrence_probe: bool,
    /// Plan auto-reverts for every probe hit via
    /// `plan_recurrence_reverts`. Requires
    /// [`Self::auto_refine_recurrence_probe`]; the plans are stored on the
    /// harness state's `pending_reverts` extension and logged at INFO.
    /// Off by default.
    pub auto_refine_recurrence_revert: bool,
    /// Apply the planned auto-reverts at the next refinement boundary
    /// through `apply_refinement_plan` with
    /// [`crate::refinement::planner::rollback_proposal`]. Requires both
    /// [`Self::auto_refine_recurrence_probe`] and
    /// [`Self::auto_refine_recurrence_revert`]. Off by default.
    pub auto_refine_recurrence_revert_apply: bool,
    /// Claude Code's per-turn memory-extraction cadence: the refinement
    /// pipeline fires at every settled turn in addition to compaction. The
    /// usual skip guards keep this cheap in practice (no new user prose,
    /// in-turn `rlm.memory` write, extraction already in flight). Default
    /// off: per-turn refinements multiply the side-model spend; RAVO still
    /// gates every proposal.
    pub per_turn_memory: bool,
    /// Claude Code's `showTurnDuration` (on by default there): emit a
    /// `turn_duration` custom row at every settled turn with the eight-verb
    /// hashed selector (`"Churned for 3m 4s \u{00B7} done 11:47 AM"`).
    /// Prime-agent matches the default; setting `showTurnDuration: false`
    /// or [`SHOW_TURN_DURATION_ENV`] `=0` suppresses the row.
    pub show_turn_duration: bool,
    /// How hard the guards feature pushes a stalled turn on at agent stop:
    /// `interactive` (default) treats a bare "want me to?" question as the
    /// user's to answer, `autonomous` drives through it.
    pub continue_mode: ContinueMode,
    /// A sweeping Stop (`/stop`, the ACP stop) leaves the children it ends
    /// resumable: the parent's model may continue one by sending it a
    /// message, under Claude Code's checks. Off: a Stop ends them for good
    /// and a message restarts a stopped child as before.
    pub resume_after_stop: bool,
}

impl Default for ExperimentalSettings {
    fn default() -> Self {
        Self {
            // Claude Code 2.1.31x defaults for the "while gone" / idle
            // memory surfaces: `usageLimitWrapUp`, `idleCompaction`, and
            // `modelProposedGoals` ship on there (consumers gate via
            // `flag_default_on`), and prime-agent matches the default.
            // Per-knob env vars + the JSON key still turn them off.
            usage_limit_wrap_up: true,
            usage_limit_wrap_up_threshold: DEFAULT_USAGE_LIMIT_WRAP_UP_THRESHOLD,
            goal_evaluator: false,
            goal_evaluator_model: None,
            model_proposed_goals: true,
            idle_compaction: true,
            idle_compaction_after_ms: DEFAULT_IDLE_COMPACTION_MINUTES * 60_000,
            idle_compaction_min_tokens: DEFAULT_IDLE_COMPACTION_MIN_TOKENS,
            observer: false,
            observer_model: None,
            observer_instructions: None,
            advisor_model: None,
            coordinator_mode: false,
            coordinator_extra_tools: Vec::new(),
            coordinator_force_worker_inherit_model: false,
            coordinator_propagate_nested_memory: false,
            coordinator_skill_guidance: false,
            brief_mode: false,
            autocompact_offer: false,
            multi_vote_refine: false,
            // The probe is purely observational (INFO logs + the
            // `observedRecurrences` counter), so keeping it on by default
            // costs nothing and surfaces when accepted refinements fail to
            // prevent the recurrences they claim to. The destructive revert
            // and apply flags stay off — they only engage when the operator
            // trusts the revert plan.
            auto_refine_recurrence_probe: true,
            auto_refine_recurrence_revert: false,
            auto_refine_recurrence_revert_apply: false,
            per_turn_memory: false,
            show_turn_duration: true,
            continue_mode: ContinueMode::Interactive,
            resume_after_stop: false,
        }
    }
}

/// An environment flag's value: `Some(true)` for `1`/`true`/`on`/`yes`,
/// `Some(false)` for `0`/`false`/`off`/`no`, `None` otherwise.
#[must_use]
pub fn env_flag(value: Option<&str>) -> Option<bool> {
    match value.map(|raw| raw.trim().to_ascii_lowercase()).as_deref() {
        Some("1" | "true" | "on" | "yes") => Some(true),
        Some("0" | "false" | "off" | "no") => Some(false),
        _ => None,
    }
}

/// A comma-separated list (`" a, ,b "` is `["a", "b"]`).
fn comma_list(raw: &str) -> Vec<String> {
    raw.split(',')
        .map(str::trim)
        .filter(|entry| !entry.is_empty())
        .map(str::to_string)
        .collect()
}

/// A settings list: an array of strings or one comma-separated string.
fn string_list(value: Option<&Value>) -> Vec<String> {
    match value {
        Some(Value::String(raw)) => comma_list(raw),
        Some(Value::Array(items)) => items
            .iter()
            .filter_map(Value::as_str)
            .flat_map(comma_list)
            .collect(),
        _ => Vec::new(),
    }
}

fn non_empty(value: Option<&Value>) -> Option<String> {
    value
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|text| !text.is_empty())
        .map(str::to_string)
}

impl ExperimentalSettings {
    /// Resolve the knobs from the merged document's `experimental` object
    /// and the environment (`env` looks a variable up; production passes
    /// `std::env::var`).
    #[must_use]
    pub fn resolve(object: Option<&Value>, env: &dyn Fn(&str) -> Option<String>) -> Self {
        let defaults = Self::default();
        let get = |key: &str| object.and_then(|object| object.get(key));
        let flag = |key: &str, env_name: &str| {
            env_flag(env(env_name).as_deref())
                .or_else(|| get(key).and_then(Value::as_bool))
                .unwrap_or(false)
        };
        // `flag` but on-by-default, for the Claude Code knobs that ship
        // on. The env var and the JSON key can still turn them off.
        let flag_default_on = |key: &str, env_name: &str| {
            env_flag(env(env_name).as_deref())
                .or_else(|| get(key).and_then(Value::as_bool))
                .unwrap_or(true)
        };
        let threshold = get("usageLimitWrapUpThreshold")
            .and_then(Value::as_f64)
            .filter(|value| value.is_finite() && *value > 0.0 && *value <= 1.0)
            .unwrap_or(defaults.usage_limit_wrap_up_threshold);
        let idle_after_ms = get("idleCompactionAfterMs")
            .and_then(Value::as_u64)
            .filter(|ms| *ms > 0)
            .or_else(|| {
                get("idleCompactionMinutes")
                    .and_then(Value::as_u64)
                    .filter(|minutes| *minutes > 0)
                    .map(|minutes| minutes.saturating_mul(60_000))
            })
            .unwrap_or(defaults.idle_compaction_after_ms);
        let idle_min_tokens = env(IDLE_COMPACTION_MIN_TOKENS_ENV)
            .and_then(|raw| raw.trim().parse::<u64>().ok())
            .or_else(|| get("idleCompactionMinTokens").and_then(Value::as_u64))
            .map_or(defaults.idle_compaction_min_tokens, |tokens| {
                tokens.max(MIN_IDLE_COMPACTION_MIN_TOKENS)
            });
        Self {
            usage_limit_wrap_up: flag_default_on("usageLimitWrapUp", USAGE_LIMIT_WRAP_UP_ENV),
            usage_limit_wrap_up_threshold: threshold,
            goal_evaluator: flag("goalEvaluator", GOAL_EVALUATOR_ENV),
            goal_evaluator_model: non_empty(get("goalEvaluatorModel")),
            model_proposed_goals: flag_default_on("modelProposedGoals", MODEL_PROPOSED_GOALS_ENV),
            idle_compaction: flag_default_on("idleCompaction", IDLE_COMPACTION_ENV),
            idle_compaction_after_ms: idle_after_ms,
            idle_compaction_min_tokens: idle_min_tokens,
            observer: flag("observer", OBSERVER_ENV),
            observer_model: non_empty(get("observerModel")),
            observer_instructions: non_empty(get("observerInstructions")),
            advisor_model: env(ADVISOR_MODEL_ENV)
                .map(|raw| raw.trim().to_string())
                .filter(|raw| !raw.is_empty())
                .or_else(|| non_empty(get("advisorModel"))),
            coordinator_mode: flag("coordinatorMode", COORDINATOR_MODE_ENV),
            coordinator_extra_tools: env(COORDINATOR_EXTRA_TOOLS_ENV).map_or_else(
                || string_list(get("coordinatorExtraTools")),
                |raw| comma_list(&raw),
            ),
            coordinator_force_worker_inherit_model: flag(
                "coordinatorForceWorkerInheritModel",
                COORDINATOR_FORCE_WORKER_INHERIT_MODEL_ENV,
            ),
            coordinator_propagate_nested_memory: flag(
                "coordinatorPropagateNestedMemory",
                COORDINATOR_PROPAGATE_NESTED_MEMORY_ENV,
            ),
            coordinator_skill_guidance: flag(
                "coordinatorSkillGuidance",
                COORDINATOR_SKILL_GUIDANCE_ENV,
            ),
            brief_mode: flag("briefMode", BRIEF_MODE_ENV),
            autocompact_offer: flag("autocompactOffer", AUTOCOMPACT_OFFER_ENV),
            multi_vote_refine: flag("multiVoteRefine", MULTI_VOTE_REFINE_ENV),
            auto_refine_recurrence_probe: flag_default_on(
                "autoRefineRecurrenceProbe",
                AUTO_REFINE_RECURRENCE_PROBE_ENV,
            ),
            auto_refine_recurrence_revert: flag(
                "autoRefineRecurrenceRevert",
                AUTO_REFINE_RECURRENCE_REVERT_ENV,
            ),
            auto_refine_recurrence_revert_apply: flag(
                "autoRefineRecurrenceRevertApply",
                AUTO_REFINE_RECURRENCE_REVERT_APPLY_ENV,
            ),
            per_turn_memory: flag("perTurnMemory", PER_TURN_MEMORY_ENV),
            show_turn_duration: flag_default_on("showTurnDuration", SHOW_TURN_DURATION_ENV),
            continue_mode: env(CONTINUE_MODE_ENV)
                .or_else(|| {
                    get("continueMode")
                        .and_then(Value::as_str)
                        .map(str::to_string)
                })
                .and_then(|raw| ContinueMode::from_setting(&raw))
                .unwrap_or_default(),
            resume_after_stop: flag("resumeAfterStop", RESUME_AFTER_STOP_ENV),
        }
    }
}

/// How a reply cut off at the output-token limit is recovered.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OutputLimitRecovery {
    /// A truncated reply ends the turn.
    Off,
    /// `lengthContinuations: n` (upstream #969): up to `n` visible
    /// `[auto-continue i/n ...]` rows.
    Continuations(u32),
    /// Claude Code's recovery (the default when `lengthContinuations` is
    /// unset): up to [`CLAUDE_CODE_OUTPUT_LIMIT_RECOVERIES`] hidden
    /// "Output token limit hit. Resume directly ..." nudges, reasoning-only
    /// cuts included.
    ClaudeCode,
}

/// Claude Code's bound on consecutive output-limit recoveries (`Cr`).
pub const CLAUDE_CODE_OUTPUT_LIMIT_RECOVERIES: u32 = 3;

/// Claude Code's output-limit nudge (`Mct`), verbatim.
pub const OUTPUT_LIMIT_RECOVERY_TEXT: &str = "Output token limit hit. Resume directly \u{2014} no apology, no recap of what you were doing. Pick up mid-thought if that is where the cut happened. Break remaining work into smaller pieces.";

impl OutputLimitRecovery {
    /// The recovery for an explicit `lengthContinuations` value (`None` when
    /// unset) and the [`OUTPUT_LIMIT_RECOVERY_ENV`] value.
    #[must_use]
    pub fn resolve(length_continuations: Option<u32>, env: Option<&str>) -> Self {
        match length_continuations {
            Some(0) => OutputLimitRecovery::Off,
            Some(count) => OutputLimitRecovery::Continuations(count),
            None => match env_flag(env) {
                Some(false) => OutputLimitRecovery::Off,
                Some(true) | None => OutputLimitRecovery::ClaudeCode,
            },
        }
    }
}

impl super::manager::SettingsManager {
    /// The `experimental` knobs, with the process environment's overrides.
    #[must_use]
    pub fn experimental(&self) -> ExperimentalSettings {
        ExperimentalSettings::resolve(self.settings().extra.get(EXPERIMENTAL_KEY), &|name| {
            std::env::var(name).ok()
        })
    }

    /// How a reply cut off at the output-token limit is recovered: an
    /// explicit `lengthContinuations` decides (clamped like
    /// [`Self::get_length_continuations`]); unset is Claude Code's recovery
    /// unless [`OUTPUT_LIMIT_RECOVERY_ENV`] turns it off.
    #[must_use]
    pub fn get_output_limit_recovery(&self) -> OutputLimitRecovery {
        let explicit = self
            .settings()
            .length_continuations
            .map(|_| self.get_length_continuations());
        OutputLimitRecovery::resolve(
            explicit,
            std::env::var(OUTPUT_LIMIT_RECOVERY_ENV).ok().as_deref(),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn env_of(pairs: &'static [(&'static str, &'static str)]) -> impl Fn(&str) -> Option<String> {
        move |name| {
            pairs
                .iter()
                .find(|(key, _)| *key == name)
                .map(|(_, value)| (*value).to_string())
        }
    }

    #[test]
    fn claude_codes_defaults_on_match_without_the_object_or_the_environment() {
        let resolved = ExperimentalSettings::resolve(None, &env_of(&[]));
        assert_eq!(resolved, ExperimentalSettings::default());
        // Guard the CC defaults-on trio from silent regression.
        assert!(resolved.usage_limit_wrap_up);
        assert!(resolved.idle_compaction);
        assert!(resolved.model_proposed_goals);
        assert!(resolved.show_turn_duration);
    }

    #[test]
    fn env_turns_claude_codes_defaults_on_off() {
        let resolved = ExperimentalSettings::resolve(
            None,
            &env_of(&[
                (USAGE_LIMIT_WRAP_UP_ENV, "0"),
                (IDLE_COMPACTION_ENV, "off"),
                (MODEL_PROPOSED_GOALS_ENV, "false"),
            ]),
        );
        assert!(!resolved.usage_limit_wrap_up);
        assert!(!resolved.idle_compaction);
        assert!(!resolved.model_proposed_goals);
        // The other flags stay at their defaults.
        assert!(!resolved.goal_evaluator);
        assert!(resolved.show_turn_duration);
    }

    #[test]
    fn json_object_turns_claude_codes_defaults_on_off() {
        let object = serde_json::json!({
            "usageLimitWrapUp": false,
            "idleCompaction": false,
            "modelProposedGoals": false,
        });
        let resolved = ExperimentalSettings::resolve(Some(&object), &env_of(&[]));
        assert!(!resolved.usage_limit_wrap_up);
        assert!(!resolved.idle_compaction);
        assert!(!resolved.model_proposed_goals);
    }

    #[test]
    fn the_object_turns_knobs_on_and_bounds_their_values() {
        let object = serde_json::json!({
            "usageLimitWrapUp": true,
            "usageLimitWrapUpThreshold": 0.8,
            "goalEvaluator": true,
            "goalEvaluatorModel": " anthropic/claude-haiku ",
            "modelProposedGoals": true,
            "idleCompaction": true,
            "idleCompactionMinutes": 4,
            "idleCompactionMinTokens": 5,
            "observer": true,
            "observerModel": "",
            "observerInstructions": "watch the tests",
            "advisorModel": "anthropic/claude-opus",
            "coordinatorMode": true,
            "coordinatorExtraTools": ["Bash", "mcp__slack, WebFetch"],
            "coordinatorForceWorkerInheritModel": true,
            "coordinatorPropagateNestedMemory": true,
            "coordinatorSkillGuidance": true,
            "briefMode": true,
            "autocompactOffer": true,
            "multiVoteRefine": true,
            "autoRefineRecurrenceProbe": true,
            "autoRefineRecurrenceRevert": true,
            "autoRefineRecurrenceRevertApply": true,
            "perTurnMemory": true,
            "continueMode": "Autonomous",
            "resumeAfterStop": true,
        });
        assert_eq!(
            ExperimentalSettings::resolve(Some(&object), &env_of(&[])),
            ExperimentalSettings {
                usage_limit_wrap_up: true,
                usage_limit_wrap_up_threshold: 0.8,
                goal_evaluator: true,
                goal_evaluator_model: Some("anthropic/claude-haiku".to_string()),
                model_proposed_goals: true,
                idle_compaction: true,
                idle_compaction_after_ms: 240_000,
                idle_compaction_min_tokens: MIN_IDLE_COMPACTION_MIN_TOKENS,
                observer: true,
                observer_model: None,
                observer_instructions: Some("watch the tests".to_string()),
                advisor_model: Some("anthropic/claude-opus".to_string()),
                coordinator_mode: true,
                coordinator_extra_tools: vec![
                    "Bash".to_string(),
                    "mcp__slack".to_string(),
                    "WebFetch".to_string(),
                ],
                coordinator_force_worker_inherit_model: true,
                coordinator_propagate_nested_memory: true,
                coordinator_skill_guidance: true,
                brief_mode: true,
                autocompact_offer: true,
                multi_vote_refine: true,
                auto_refine_recurrence_probe: true,
                auto_refine_recurrence_revert: true,
                auto_refine_recurrence_revert_apply: true,
                per_turn_memory: true,
                show_turn_duration: true,
                continue_mode: ContinueMode::Autonomous,
                resume_after_stop: true,
            }
        );
    }

    #[test]
    fn the_mode_flags_read_their_environment_variables() {
        let object =
            serde_json::json!({ "coordinatorMode": true, "coordinatorExtraTools": "Bash" });
        let resolved = ExperimentalSettings::resolve(
            Some(&object),
            &env_of(&[
                (COORDINATOR_MODE_ENV, "off"),
                (COORDINATOR_EXTRA_TOOLS_ENV, "WebSearch, web.fetch"),
                (COORDINATOR_FORCE_WORKER_INHERIT_MODEL_ENV, "1"),
                (BRIEF_MODE_ENV, "true"),
                (RESUME_AFTER_STOP_ENV, "on"),
            ]),
        );
        assert_eq!(
            resolved,
            ExperimentalSettings {
                coordinator_extra_tools: vec!["WebSearch".to_string(), "web.fetch".to_string()],
                coordinator_force_worker_inherit_model: true,
                brief_mode: true,
                resume_after_stop: true,
                ..ExperimentalSettings::default()
            }
        );
    }

    #[test]
    fn the_environment_wins_over_the_object() {
        let object = serde_json::json!({ "observer": true, "goalEvaluator": false, "usageLimitWrapUpThreshold": 7, "continueMode": "autonomous" });
        let resolved = ExperimentalSettings::resolve(
            Some(&object),
            &env_of(&[
                (OBSERVER_ENV, "0"),
                (GOAL_EVALUATOR_ENV, "on"),
                (IDLE_COMPACTION_MIN_TOKENS_ENV, "300000"),
                (ADVISOR_MODEL_ENV, "openai/gpt-x"),
                (CONTINUE_MODE_ENV, "interactive"),
            ]),
        );
        assert_eq!(
            resolved,
            ExperimentalSettings {
                goal_evaluator: true,
                idle_compaction_min_tokens: 300_000,
                advisor_model: Some("openai/gpt-x".to_string()),
                ..ExperimentalSettings::default()
            }
        );
    }

    #[test]
    fn output_limit_recovery_defaults_to_claude_codes_and_yields_to_the_setting() {
        assert_eq!(
            OutputLimitRecovery::resolve(None, None),
            OutputLimitRecovery::ClaudeCode
        );
        assert_eq!(
            OutputLimitRecovery::resolve(None, Some("0")),
            OutputLimitRecovery::Off
        );
        assert_eq!(
            OutputLimitRecovery::resolve(Some(0), Some("1")),
            OutputLimitRecovery::Off
        );
        assert_eq!(
            OutputLimitRecovery::resolve(Some(2), Some("0")),
            OutputLimitRecovery::Continuations(2)
        );
    }
}
