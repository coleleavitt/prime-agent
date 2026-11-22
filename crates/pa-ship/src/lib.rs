//! Ship and watch: Claude Code 2.1.330's local `/ship` and `/steward`.
//!
//! `/ship` commits and pushes the work and opens a pull request when the
//! branch has none, reviews it, fixes the real problems, then watches the
//! pull request (CI failures, conflicts, review comments) until it is
//! merged or closed; `/steward` only watches. The bundled `ship` and
//! `steward` skills hold the flow (put-up, review hand-off, pass steps);
//! this crate holds what must outlive a cell and what the model cannot
//! switch off from Python:
//!
//! - the watch state per session (binding, looks, the pass's wake-up, why it
//!   ended) behind the `ship.start`, `ship.pass`, `ship.stop` and
//!   `ship.status` host requests;
//! - the fence ([`fence`]) over unattended turns' kernel host requests
//!   (`review_host_request`): only a turn the user typed
//!   ([`pa_core::features::TurnOrigin::Typed`]) lifts it;
//! - the integrity pins ([`pins`]) whose change ends a watch;
//! - the wake-up contract: a pass that ends without arming
//!   `/steward --tend N` ends the watch (`no_wakeup`), `stop` ends it
//!   (`model_stop`), another wake-up or a typed `/loop` replacing it ends
//!   it (`chain_ended`), an interrupt that cancels it ends it
//!   (`wakeup_cancelled`);
//! - the left-behind notice when a session whose watch was on resumes (a
//!   watch is process state, not carried over);
//! - the adoption events `ship_started`, `ship_look`, `ship_ended` and
//!   `ship_merge_refused` and the `ship` feature status line.
//!
//! The model is told never to merge the pull request, and the fence refuses
//! every merge of it through `bash()`. Python run directly in the kernel is
//! not confined: the terms tell the user so plainly.

pub mod fence;
pub mod pins;
pub mod prompts;
pub mod watch;

use std::collections::{BTreeMap, HashMap};
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};

use pa_agent::types::AgentMessage;
use pa_core::cron::tasks::ChainEnd;
use pa_core::features::{
    FeatureFuture,
    FeatureNotice,
    FeatureStatus,
    FeatureTelemetry,
    FeatureVerdict,
    HostRequestObservation,
    HostRequestOutcome,
    PromptDecision,
    SessionFeature,
    SessionFeatureContext,
    TurnOrigin,
};
use pa_core::kernel::shared::{HostRequestHandlers, host_handler};
use serde_json::{Value, json};

use crate::fence::{CommandVerdict, MergeKind};
use crate::pins::{PinScope, Pins};
use crate::watch::{Binding, EndReason, LookResult, PassReport, Watch};

/// The feature's name (its status key and notice label).
pub const SHIP_FEATURE: &str = "ship";
/// The host requests the bundled skills send.
pub const START_REQUEST: &str = "ship.start";
pub const PASS_REQUEST: &str = "ship.pass";
pub const STOP_REQUEST: &str = "ship.stop";
pub const STATUS_REQUEST: &str = "ship.status";
/// The wake-up request whose outcome arms (or ends) the watch.
const WAKEUP_REQUEST: &str = "rlm.schedule_wakeup";
/// The environment switch that turns ship and watch off.
pub const DISABLE_ENV: &str = "PRIME_AGENT_DISABLE_SHIP";

/// The adoption events.
pub const SHIP_STARTED_EVENT: &str = "ship_started";
pub const SHIP_LOOK_EVENT: &str = "ship_look";
pub const SHIP_ENDED_EVENT: &str = "ship_ended";
pub const SHIP_MERGE_REFUSED_EVENT: &str = "ship_merge_refused";

/// The `ship` settings (Claude Code's constants, settable for tests).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ShipSettings {
    pub enabled: bool,
    /// How often the background look checks the pull request.
    pub poll_seconds: u64,
    /// The least time between two early wakes.
    pub min_wake_gap_seconds: u64,
    /// How long a watch lasts.
    pub max_days: u64,
}

impl Default for ShipSettings {
    fn default() -> Self {
        Self {
            enabled: true,
            poll_seconds: 120,
            min_wake_gap_seconds: 600,
            max_days: 7,
        }
    }
}

impl ShipSettings {
    /// The settings from the `ship` settings value and the
    /// [`DISABLE_ENV`] switch.
    #[must_use]
    pub fn from_parts(ship: Option<&Value>, disable: Option<&str>) -> Self {
        let defaults = Self::default();
        let number = |key: &str, default: u64| {
            ship.and_then(|ship| ship.get(key))
                .and_then(Value::as_u64)
                .filter(|value| *value > 0)
                .unwrap_or(default)
        };
        let disabled = pa_bash::is_truthy_env_value(disable);
        Self {
            enabled: !disabled
                && ship
                    .and_then(|ship| ship.get("enabled"))
                    .and_then(Value::as_bool)
                    .unwrap_or(defaults.enabled),
            poll_seconds: number("pollSeconds", defaults.poll_seconds),
            min_wake_gap_seconds: number("minWakeGapSeconds", defaults.min_wake_gap_seconds),
            max_days: number("maxDays", defaults.max_days),
        }
    }

    /// The session's settings (reads files: off the paint path).
    #[must_use]
    pub fn load(cwd: &Path, agent_dir: &Path) -> Self {
        let settings = pa_core::settings::SettingsManager::create(cwd, agent_dir);
        Self::from_parts(
            settings.settings().extra.get("ship"),
            std::env::var(DISABLE_ENV).ok().as_deref(),
        )
    }

    fn max_age_ms(self) -> u64 {
        self.max_days.saturating_mul(24 * 3600 * 1000)
    }
}

/// Reads a session's settings.
pub type SettingsReader = Arc<dyn Fn(&SessionFeatureContext) -> ShipSettings + Send + Sync>;
/// The clock, in Unix milliseconds.
pub type Clock = Arc<dyn Fn() -> u64 + Send + Sync>;

/// What the feature reads from its process (injected in tests).
#[derive(Clone)]
pub struct ShipOptions {
    pub settings: SettingsReader,
    pub clock: Clock,
    /// The user's home (shell start-up files, git and gh settings).
    pub home: Option<PathBuf>,
    /// The `PATH` the commands resolve through.
    pub path_var: Option<OsString>,
}

impl Default for ShipOptions {
    fn default() -> Self {
        Self {
            settings: Arc::new(|context: &SessionFeatureContext| {
                ShipSettings::load(&context.cwd, &context.agent_dir)
            }),
            clock: Arc::new(|| u64::try_from(pa_agent::now_ms()).unwrap_or_default()),
            home: std::env::var_os("HOME").map(PathBuf::from),
            path_var: std::env::var_os("PATH"),
        }
    }
}

/// One session's ship state.
#[derive(Default)]
struct SessionState {
    watch: Option<Watch>,
    /// A left-behind notice no sink took: the next prompt carries it.
    left_behind: Option<String>,
}

/// The state every session's handlers share.
struct Shared {
    sessions: Mutex<HashMap<String, SessionState>>,
    options: ShipOptions,
}

/// The feature.
#[derive(Clone)]
pub struct ShipFeature {
    shared: Arc<Shared>,
}

impl Default for ShipFeature {
    fn default() -> Self {
        Self::new()
    }
}

impl ShipFeature {
    /// The production feature.
    #[must_use]
    pub fn new() -> Self {
        Self::with(ShipOptions::default())
    }

    /// A feature over injected options (tests, embedders).
    #[must_use]
    pub fn with(options: ShipOptions) -> Self {
        Self {
            shared: Arc::new(Shared {
                sessions: Mutex::new(HashMap::new()),
                options,
            }),
        }
    }
}

fn track(telemetry: Option<&FeatureTelemetry>, event: &str, fields: &[(&str, Value)]) {
    let Some(telemetry) = telemetry else {
        return;
    };
    let mut properties = pa_telemetry::Properties::new();
    for (key, value) in fields {
        properties.set(key, value.clone());
    }
    telemetry.track(event, &properties);
}

/// Where a session keeps its watch record (read on resume).
fn record_path(context: &SessionFeatureContext) -> Option<PathBuf> {
    context
        .session_artifact_dir
        .as_ref()
        .map(|dir| dir.join("ship").join("watch.json"))
}

/// Where the background look keeps its comparison count (a decimal
/// number it rewrites after each comparison).
fn looks_path(context: &SessionFeatureContext) -> Option<PathBuf> {
    context
        .session_artifact_dir
        .as_ref()
        .map(|dir| dir.join("ship").join("looks"))
}

/// The background look's comparison count, when it has written one.
fn read_background_looks(path: &Path) -> Option<u64> {
    std::fs::read_to_string(path).ok()?.trim().parse().ok()
}

/// Clear the count a former watch's background look left; `false` when
/// the file cannot be kept (the watch then does not count looks).
fn reset_background_looks(path: &Path) -> bool {
    let dir_made = path
        .parent()
        .is_some_and(|dir| std::fs::create_dir_all(dir).is_ok());
    let cleared = match std::fs::remove_file(path) {
        Ok(()) => true,
        Err(error) => error.kind() == std::io::ErrorKind::NotFound,
    };
    dir_made && cleared
}

fn write_record(context: &SessionFeatureContext, record: &Value) {
    let Some(path) = record_path(context) else {
        return;
    };
    let written = path
        .parent()
        .map_or(Ok(()), std::fs::create_dir_all)
        .and_then(|()| std::fs::write(&path, record.to_string()));
    if let Err(error) = written {
        tracing::warn!(path = %path.display(), %error, "ship: the watch record was not written");
    }
}

/// Why a watch cannot start in this session, Claude Code's reason and the
/// user's line; `None` when nothing stands in the way.
fn start_refusal(
    context: &SessionFeatureContext,
    settings: ShipSettings,
    path_var: Option<&OsString>,
    binding: &Binding,
) -> Option<(&'static str, String)> {
    if !settings.enabled {
        return Some((
            "flag_off",
            "Ship and watch is turned off (the `ship.enabled` setting or PRIME_AGENT_DISABLE_SHIP).".to_string(),
        ));
    }
    if pa_core::features::session_turn_origin(&context.session_id) != Some(TurnOrigin::Typed) {
        return Some((
            "not_typed",
            "Nothing started. /ship and /steward start a watch only from a line that you type, not from a program, a queued message or a wake-up.".to_string(),
        ));
    }
    if context.rlm_depth > 0 {
        return Some((
            "hosted_agent",
            "Nothing started. A watch starts only in a session the user works in, not in one another session started.".to_string(),
        ));
    }
    if cfg!(windows) {
        return Some((
            "no_fence",
            "Nothing started. The watch's command limits are not available on Windows yet."
                .to_string(),
        ));
    }
    if pa_core::features::session_permission_mode(&context.session_id) == "bypassPermissions" {
        return Some((
            "bypass",
            "Nothing started. This session bypasses permissions, so nothing would govern the commands an unattended watch runs.".to_string(),
        ));
    }
    let relative_path =
        path_var.is_some_and(|path| std::env::split_paths(path).any(|dir| !dir.is_absolute()));
    if relative_path {
        return Some((
            "no_fence",
            "Nothing started. PATH has a relative entry, so `gh` and `git` could resolve to a program in the checkout.".to_string(),
        ));
    }
    if !pa_core::workspace_trust::evaluate(&context.cwd, &context.agent_dir).is_trusted() {
        return Some((
            "no_fence",
            "Nothing started. This folder is not trusted, so its configuration could change what the watch's commands do.".to_string(),
        ));
    }
    if binding.host != "github.com" {
        return Some((
            "elsewhere",
            "Nothing started. /ship only works with pull requests on github.com for now."
                .to_string(),
        ));
    }
    None
}

/// The project's own steward instructions, when it has them.
fn project_instructions(cwd: &Path) -> Option<String> {
    [
        ".prime/skills/steward/SKILL.md",
        ".claude/skills/steward/SKILL.md",
        ".claude/skills/babysit/SKILL.md",
    ]
    .iter()
    .find_map(|relative| std::fs::read_to_string(cwd.join(relative)).ok())
    .filter(|text| !text.trim().is_empty())
}

impl Shared {
    fn sessions(&self) -> std::sync::MutexGuard<'_, HashMap<String, SessionState>> {
        self.sessions.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn pins(&self, cwd: &Path) -> Pins {
        Pins::record(&PinScope {
            cwd,
            home: self.options.home.as_deref(),
            path_var: self.options.path_var.as_deref(),
        })
    }

    fn publish(context: &SessionFeatureContext, watch: Option<&Watch>) {
        let (line, status) = match watch.filter(|watch| watch.on()) {
            Some(watch) => (
                Some(format!(
                    "watching #{} ({} looks)",
                    watch.binding.pr, watch.looks
                )),
                json!({ "pr": watch.binding.pr, "looks": watch.looks }),
            ),
            None => (None, Value::Null),
        };
        pa_core::features::publish_feature_status(
            &context.session_id,
            FeatureStatus {
                feature: SHIP_FEATURE.to_string(),
                line,
                status,
            },
        );
    }

    /// End `watch` with `reason`: the event, the record, the status line.
    fn end(&self, context: &SessionFeatureContext, watch: &mut Watch, reason: EndReason) {
        if !watch.end(reason) {
            return;
        }
        let now = (self.options.clock)();
        track(
            context.telemetry.as_ref(),
            SHIP_ENDED_EVENT,
            &[
                ("reason", Value::from(reason.as_str())),
                ("count", Value::from(watch.looks)),
                (
                    "duration_ms",
                    Value::from(now.saturating_sub(watch.started_ms)),
                ),
            ],
        );
        write_record(
            context,
            &json!({ "pr": watch.binding.pr, "state": "ended", "reason": reason.as_str() }),
        );
        Self::publish(context, None);
    }

    fn start(&self, context: &SessionFeatureContext, data: &Value) -> anyhow::Result<Value> {
        let binding = Binding::from_payload(data)?;
        let reviews = data
            .get("reviews")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let put_up = data.get("putUp").cloned().unwrap_or(Value::Null);
        let flag = |key: &str| put_up.get(key).and_then(Value::as_bool).unwrap_or(false);
        let started_fields = |kind: &str, reason: Option<&str>| {
            vec![
                ("kind", Value::from(kind)),
                ("reason", reason.map_or(Value::Null, Value::from)),
                (
                    "effort_level",
                    data.get("effortLevel").cloned().unwrap_or(Value::Null),
                ),
                ("committed", Value::from(flag("committed"))),
                ("pushed", Value::from(flag("pushed"))),
                ("opened", Value::from(flag("opened"))),
            ]
        };
        let settings = (self.options.settings)(context);
        if let Some((reason, message)) =
            start_refusal(context, settings, self.options.path_var.as_ref(), &binding)
        {
            let kind = if reviews { "review_only" } else { "no_watch" };
            track(
                context.telemetry.as_ref(),
                SHIP_STARTED_EVENT,
                &started_fields(kind, Some(reason)),
            );
            return Ok(json!({ "started": false, "reason": reason, "message": message }));
        }
        let now = (self.options.clock)();
        let pins = self.pins(&context.cwd);
        let mut sessions = self.sessions();
        let state = sessions.entry(context.session_id.clone()).or_default();
        if let Some(mut old) = state.watch.take() {
            self.end(context, &mut old, EndReason::NewStart);
        }
        let mut watch = Watch::new(binding.clone(), reviews, pins, now);
        // A new watch's background look counts from nothing.
        let looks_file = looks_path(context).filter(|path| reset_background_looks(path));
        if looks_file.is_some() {
            watch.background_looks = watch::BackgroundLooks::Counted(None);
        }
        write_record(
            context,
            &json!({ "pr": binding.pr, "state": "watching", "startedMs": now }),
        );
        Self::publish(context, Some(&watch));
        state.watch = Some(watch);
        drop(sessions);
        track(
            context.telemetry.as_ref(),
            SHIP_STARTED_EVENT,
            &started_fields("watch", None),
        );
        Ok(json!({
            "started": true,
            "terms": prompts::terms(&binding, settings.max_days),
            "prompt": prompts::pass_prompt(&binding, project_instructions(&context.cwd).as_deref()),
            "wakePrompt": binding.wake_prompt(),
            "pollSeconds": settings.poll_seconds,
            "minWakeGapSeconds": settings.min_wake_gap_seconds,
            "looksFile": looks_file.map(|path| path.display().to_string()),
        }))
    }

    fn pass(&self, context: &SessionFeatureContext, data: &Value) -> anyhow::Result<Value> {
        let pr = data
            .get("pr")
            .and_then(Value::as_u64)
            .ok_or_else(|| anyhow::anyhow!("ship.pass needs the pull request number (pr)"))?;
        let settings = (self.options.settings)(context);
        let now = (self.options.clock)();
        let pins_now = self.pins(&context.cwd);
        let mut report = PassReport::from_payload(data);
        report.background_looks = looks_path(context)
            .as_deref()
            .and_then(read_background_looks);
        let origin = pa_core::features::session_turn_origin(&context.session_id);
        let mut sessions = self.sessions();
        let state = sessions.entry(context.session_id.clone()).or_default();
        let Some(watch) = state.watch.as_mut().filter(|watch| watch.binding.pr == pr) else {
            anyhow::bail!(
                "No watch of pull request #{pr} is on in this session, and none can be set from here: only a /steward line that the user types starts one."
            );
        };
        if let Some(reason) = watch.ended {
            let prompt = prompts::ended_prompt(&watch.binding, reason, settings.max_days);
            state.watch = None;
            return Ok(json!({ "active": false, "reason": reason.as_str(), "prompt": prompt }));
        }
        let look = if settings.enabled {
            watch.look(&report, &pins_now, settings.max_age_ms(), now)
        } else {
            watch::Look {
                result: LookResult::Ended,
                count: watch.looks,
                wait_ms: 0,
                ended: Some(EndReason::FlagOff),
            }
        };
        let cause = match origin {
            Some(TurnOrigin::Typed) => "typed_line",
            Some(TurnOrigin::Scheduled) => "wakeup",
            Some(TurnOrigin::Notice) => "background_task",
            Some(TurnOrigin::Queued | TurnOrigin::Injected | TurnOrigin::Program) | None => "other",
        };
        track(
            context.telemetry.as_ref(),
            SHIP_LOOK_EVENT,
            &[
                ("cause", Value::from(cause)),
                ("result", Value::from(look.result.as_str())),
                ("count", Value::from(look.count)),
                ("wait_ms", Value::from(look.wait_ms)),
            ],
        );
        if let Some(reason) = look.ended {
            self.end(context, watch, reason);
            let prompt = prompts::ended_prompt(&watch.binding, reason, settings.max_days);
            state.watch = None;
            return Ok(json!({ "active": false, "reason": reason.as_str(), "prompt": prompt }));
        }
        Self::publish(context, Some(watch));
        Ok(json!({
            "active": true,
            "result": look.result.as_str(),
            "prompt": prompts::pass_prompt(&watch.binding, project_instructions(&context.cwd).as_deref()),
            "wakePrompt": watch.binding.wake_prompt(),
        }))
    }

    fn stop(&self, context: &SessionFeatureContext) -> Value {
        let reason = match pa_core::features::session_turn_origin(&context.session_id) {
            Some(TurnOrigin::Typed) => EndReason::TypedStop,
            Some(
                TurnOrigin::Queued
                | TurnOrigin::Scheduled
                | TurnOrigin::Notice
                | TurnOrigin::Injected
                | TurnOrigin::Program,
            )
            | None => EndReason::ModelStop,
        };
        let mut sessions = self.sessions();
        let Some(mut watch) = sessions
            .get_mut(&context.session_id)
            .and_then(|state| state.watch.take())
        else {
            return json!({ "stopped": false, "message": "No watch is on in this session." });
        };
        let pr = watch.binding.pr;
        self.end(context, &mut watch, reason);
        json!({
            "stopped": true,
            "pr": pr,
            "reason": reason.as_str(),
            "message": format!("The watch of pull request #{pr} has ended. Don't set a wake-up for it."),
        })
    }

    fn status(&self, context: &SessionFeatureContext) -> Value {
        let sessions = self.sessions();
        match sessions
            .get(&context.session_id)
            .and_then(|state| state.watch.as_ref())
        {
            Some(watch) => json!({
                "watching": watch.on(),
                "pr": watch.binding.pr,
                "repo": watch.binding.repo,
                "head": watch.binding.head,
                "base": watch.binding.base,
                "looks": watch.looks,
                "ended": watch.ended.map(EndReason::as_str),
                "wakePrompt": watch.binding.wake_prompt(),
            }),
            None => json!({ "watching": false }),
        }
    }

    /// A wake-up request's outcome while a watch is on: the pass's own
    /// wake-up arms it, `stop` ends it, another prompt replaced it.
    fn observe_wakeup(&self, context: &SessionFeatureContext, data: &Value) {
        let mut sessions = self.sessions();
        let Some(watch) = sessions
            .get_mut(&context.session_id)
            .and_then(|state| state.watch.as_mut())
            .filter(|watch| watch.on())
        else {
            return;
        };
        if data.get("stop").and_then(Value::as_bool) == Some(true) {
            self.end(context, watch, EndReason::ModelStop);
            return;
        }
        let first_line = data
            .get("prompt")
            .and_then(Value::as_str)
            .and_then(|prompt| prompt.lines().next())
            .unwrap_or_default()
            .trim();
        if first_line == watch.binding.wake_line() {
            watch.wakeup_armed = true;
        } else {
            self.end(context, watch, EndReason::ChainEnded);
        }
    }

    /// The session's wake-up chain ended outside the watch's own wake-up
    /// calls: a user interrupt cancelled it (`wakeup_cancelled`), or a
    /// `/loop` the user ran took it over (`chain_ended`); or a user
    /// interrupt with nothing to cancel hit the turn the watch started in
    /// before it armed its check-in (`start_interrupted`, Claude Code's
    /// start-turn abort listener). The watch ends now, not at its next
    /// pass.
    fn chain_ended(&self, context: &SessionFeatureContext, end: ChainEnd) {
        let mut sessions = self.sessions();
        let Some(watch) = sessions
            .get_mut(&context.session_id)
            .and_then(|state| state.watch.as_mut())
            .filter(|watch| watch.on())
        else {
            return;
        };
        let reason = match end {
            ChainEnd::UserAbort { cancelled: true } => EndReason::WakeupCancelled,
            ChainEnd::UserAbort { cancelled: false } => {
                if !watch.starting() {
                    return;
                }
                EndReason::StartInterrupted
            }
            ChainEnd::LoopCommand => EndReason::ChainEnded,
        };
        self.end(context, watch, reason);
    }

    /// The run ended: a pass that armed no wake-up ends the watch.
    fn run_ended(&self, context: &SessionFeatureContext) {
        let mut sessions = self.sessions();
        let Some(watch) = sessions
            .get_mut(&context.session_id)
            .and_then(|state| state.watch.as_mut())
        else {
            return;
        };
        if watch.on() && watch.pass_in_run && !watch.wakeup_armed {
            self.end(context, watch, EndReason::NoWakeup);
        }
        watch.pass_in_run = false;
    }

    /// The fence's review of one kernel host request.
    fn review(
        self: &Arc<Self>,
        context: &Arc<SessionFeatureContext>,
        request: &HostRequestObservation,
    ) -> FeatureFuture<FeatureVerdict> {
        let allow =
            || -> FeatureFuture<FeatureVerdict> { Box::pin(async { FeatureVerdict::Allow }) };
        let binding = {
            let sessions = self.sessions();
            match sessions
                .get(&context.session_id)
                .and_then(|state| state.watch.as_ref())
                .filter(|watch| watch.on())
            {
                Some(watch) => watch.binding.clone(),
                None => return allow(),
            }
        };
        if pa_core::features::session_turn_origin(&context.session_id) == Some(TurnOrigin::Typed) {
            return allow();
        }
        if let Some(reason) = fence::refused_request(&request.request_type) {
            return Box::pin(async move { FeatureVerdict::Block(reason) });
        }
        match request.request_type.as_str() {
            "file.edit" => {
                let path = request
                    .data
                    .get("path")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                match fence::refused_edit(&context.cwd, Path::new(path)) {
                    Some(reason) => Box::pin(async move { FeatureVerdict::Block(reason) }),
                    None => allow(),
                }
            }
            "bash.background" => {
                let command = request
                    .data
                    .get("command")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                let guard = pa_bash::GuardContext::new(context.cwd.clone(), BTreeMap::new());
                match fence::background_refusal(command, &guard) {
                    Some(reason) => Box::pin(async move { FeatureVerdict::Block(reason) }),
                    None => allow(),
                }
            }
            "bash.run" => {
                let text = |key: &str| request.data.get(key).and_then(Value::as_str);
                let command = text("command")
                    .or_else(|| text("script"))
                    .unwrap_or_default();
                let cwd = text("cwd").map_or_else(|| context.cwd.clone(), PathBuf::from);
                let env = request
                    .data
                    .get("env")
                    .and_then(Value::as_object)
                    .map(|env| {
                        env.iter()
                            .filter_map(|(name, value)| {
                                value
                                    .as_str()
                                    .map(|value| (name.clone(), value.to_string()))
                            })
                            .collect()
                    })
                    .unwrap_or_default();
                let guard = pa_bash::GuardContext::new(cwd.clone(), env);
                if request
                    .data
                    .get("background")
                    .is_some_and(|purpose| !purpose.is_null())
                    && let Some(reason) = fence::background_refusal(command, &guard)
                {
                    return Box::pin(async move { FeatureVerdict::Block(reason) });
                }
                match fence::review_command(&binding, command, &guard) {
                    CommandVerdict::Allow => allow(),
                    CommandVerdict::Block(reason) => {
                        Box::pin(async move { FeatureVerdict::Block(reason) })
                    }
                    CommandVerdict::Merge { kind, target } => {
                        let shared = Arc::clone(self);
                        let context = Arc::clone(context);
                        Box::pin(
                            async move { shared.review_merge(&context, &cwd, kind, &target).await },
                        )
                    }
                }
            }
            _ => allow(),
        }
    }

    /// The pre-merge check of a listed merge (the base merge limit, then
    /// for the base Claude Code's "is `BASEREMOTE/BASE` where GitHub's base
    /// is" check, then what it would bring in); a refusal is logged and
    /// the watch goes on.
    async fn review_merge(
        &self,
        context: &SessionFeatureContext,
        cwd: &Path,
        kind: MergeKind,
        target: &str,
    ) -> FeatureVerdict {
        let over_limit = kind == MergeKind::Base
            && self
                .sessions()
                .get(&context.session_id)
                .and_then(|state| state.watch.as_ref())
                .is_some_and(|watch| watch.base_merges >= watch::MAX_BASE_MERGES);
        if over_limit {
            return Self::refuse_merge(
                context,
                kind,
                "limit",
                fence::merge_refused_message(kind, target, "limit"),
            );
        }
        if kind == MergeKind::Base {
            let binding = self
                .sessions()
                .get(&context.session_id)
                .and_then(|state| state.watch.as_ref())
                .map(|watch| watch.binding.clone());
            if let Some(binding) = binding
                && let Some(refusal) =
                    fence::base_refusal(cwd, &binding, target, self.options.path_var.as_deref())
                        .await
            {
                return Self::refuse_merge(context, kind, refusal.reason, refusal.message);
            }
        }
        let refusal = fence::merge_refusal(cwd, target).await;
        if let Some(reason) = refusal {
            return Self::refuse_merge(
                context,
                kind,
                reason,
                fence::merge_refused_message(kind, target, reason),
            );
        }
        if kind == MergeKind::Base
            && let Some(watch) = self
                .sessions()
                .get_mut(&context.session_id)
                .and_then(|state| state.watch.as_mut())
        {
            watch.base_merges += 1;
        }
        FeatureVerdict::Allow
    }

    /// Refuse a listed merge: the event, then `message` to the model.
    fn refuse_merge(
        context: &SessionFeatureContext,
        kind: MergeKind,
        reason: &str,
        message: String,
    ) -> FeatureVerdict {
        track(
            context.telemetry.as_ref(),
            SHIP_MERGE_REFUSED_EVENT,
            &[
                ("kind", Value::from(kind.as_str())),
                ("reason", Value::from(reason)),
            ],
        );
        FeatureVerdict::Block(message)
    }

    /// A resumed session whose record says a watch was on: the watch was
    /// not carried over. The model hears it once (a notice, or the next
    /// prompt's context when no sink takes it); the record is closed.
    fn resumed(&self, context: &SessionFeatureContext) {
        let Some(path) = record_path(context) else {
            return;
        };
        let Some(record) = std::fs::read_to_string(&path)
            .ok()
            .and_then(|text| serde_json::from_str::<Value>(&text).ok())
        else {
            return;
        };
        if record.get("state").and_then(Value::as_str) != Some("watching") {
            return;
        }
        let Some(pr) = record.get("pr").and_then(Value::as_u64) else {
            return;
        };
        write_record(
            context,
            &json!({ "pr": pr, "state": "ended", "reason": "left_behind" }),
        );
        let text = prompts::left_behind(pr);
        let delivered = pa_core::features::deliver_feature_notice(
            &context.session_id,
            &FeatureNotice {
                feature: SHIP_FEATURE.to_string(),
                text: text.clone(),
            },
        );
        if !delivered {
            self.sessions()
                .entry(context.session_id.clone())
                .or_default()
                .left_behind = Some(text);
        }
    }
}

impl SessionFeature for ShipFeature {
    fn name(&self) -> &'static str {
        SHIP_FEATURE
    }

    fn register_host_handlers(
        &self,
        context: &SessionFeatureContext,
        handlers: &mut HostRequestHandlers,
    ) {
        let context = Arc::new(context.clone());
        let register = |handlers: &mut HostRequestHandlers,
                        request: &'static str,
                        serve: fn(
            &Shared,
            &SessionFeatureContext,
            &Value,
        ) -> anyhow::Result<Value>| {
            let shared = Arc::clone(&self.shared);
            let context = Arc::clone(&context);
            handlers.register(
                request,
                host_handler(move |payload| {
                    let answer = serve(&shared, &context, &payload.data);
                    async move { answer }
                }),
            );
        };
        register(handlers, START_REQUEST, |shared, context, data| {
            shared.start(context, data)
        });
        register(handlers, PASS_REQUEST, |shared, context, data| {
            shared.pass(context, data)
        });
        register(handlers, STOP_REQUEST, |shared, context, _| {
            Ok(shared.stop(context))
        });
        register(handlers, STATUS_REQUEST, |shared, context, _| {
            Ok(shared.status(context))
        });
    }

    fn review_host_request(
        &self,
        context: &Arc<SessionFeatureContext>,
        request: &HostRequestObservation,
    ) -> FeatureFuture<FeatureVerdict> {
        self.shared.review(context, request)
    }

    fn after_host_request(
        &self,
        context: &Arc<SessionFeatureContext>,
        request: &HostRequestObservation,
        outcome: HostRequestOutcome<'_>,
    ) -> FeatureFuture<Option<String>> {
        if request.request_type == WAKEUP_REQUEST && outcome.is_ok() {
            self.shared.observe_wakeup(context, &request.data);
        }
        Box::pin(async { None })
    }

    fn prompt_context(
        &self,
        context: &Arc<SessionFeatureContext>,
        _prompt: &str,
    ) -> FeatureFuture<PromptDecision> {
        let held = self
            .shared
            .sessions()
            .get_mut(&context.session_id)
            .and_then(|state| state.left_behind.take());
        Box::pin(async move { PromptDecision::Continue { context: held } })
    }

    fn on_session_start(&self, context: &Arc<SessionFeatureContext>, history: &[AgentMessage]) {
        if !history.is_empty() {
            self.shared.resumed(context);
        }
    }

    fn on_agent_stop(&self, context: &Arc<SessionFeatureContext>) {
        self.shared.run_ended(context);
    }

    fn on_wakeup_chain_end(&self, context: &Arc<SessionFeatureContext>, end: ChainEnd) {
        self.shared.chain_ended(context, end);
    }

    fn on_session_end(&self, context: &Arc<SessionFeatureContext>, _reason: &str) {
        let removed = self.shared.sessions().remove(&context.session_id);
        if let Some(mut watch) = removed.and_then(|state| state.watch)
            && watch.on()
        {
            // The record stays `watching`: a resume tells the model the
            // watch was left behind.
            let now = (self.shared.options.clock)();
            watch.ended = Some(EndReason::NewConversation);
            track(
                context.telemetry.as_ref(),
                SHIP_ENDED_EVENT,
                &[
                    ("reason", Value::from(EndReason::NewConversation.as_str())),
                    ("count", Value::from(watch.looks)),
                    (
                        "duration_ms",
                        Value::from(now.saturating_sub(watch.started_ms)),
                    ),
                ],
            );
        }
    }

    /// `/ship` (the `ship` module) and `/steward` (`skills/.features/`).
    fn bundled_skills(&self) -> Vec<&'static str> {
        vec!["ship", "steward"]
    }
}

#[cfg(test)]
mod tests;
