//! The telemetry on/off switch and its explanation: one resolution shared by
//! the live client switch, the CLI opt-out check, `/telemetry`, and
//! `prime-agent telemetry`.

use std::path::Path;

use pa_telemetry::parse_bool_override;

use crate::settings::SettingsManager;

/// What decides whether telemetry is on, in precedence order (TS
/// `isTelemetryEnabled`): `PI_OFFLINE` / `DO_NOT_TRACK` force off,
/// `PRIME_AGENT_TELEMETRY` forces either way, then settings
/// `telemetry.enabled`, then the default (on).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TelemetrySwitch {
    /// Nothing set: on.
    Default,
    /// Settings `telemetry.enabled` (any scope false turns it off).
    Settings(bool),
    /// An environment variable decides.
    Env { var: &'static str, enabled: bool },
}

impl TelemetrySwitch {
    #[must_use]
    pub fn enabled(self) -> bool {
        match self {
            Self::Default => true,
            Self::Settings(enabled) | Self::Env { enabled, .. } => enabled,
        }
    }

    /// Why it is on or off, in plain words.
    #[must_use]
    pub fn reason(self) -> String {
        match self {
            Self::Default => "on by default".to_string(),
            Self::Settings(true) => "turned on in settings".to_string(),
            Self::Settings(false) => "turned off in settings".to_string(),
            Self::Env {
                var: "PRIME_AGENT_TELEMETRY",
                enabled,
            } => format!(
                "forced {} by PRIME_AGENT_TELEMETRY={}",
                if enabled { "on" } else { "off" },
                if enabled { "1" } else { "0" }
            ),
            Self::Env { var, .. } => format!("forced off by {var}"),
        }
    }
}

/// Resolve the switch from the environment and `settings`.
#[must_use]
pub fn telemetry_switch(settings: &SettingsManager) -> TelemetrySwitch {
    switch_from(
        |var| std::env::var(var).ok(),
        settings.telemetry_enabled_setting(),
    )
}

/// The environment variables that decide the switch (see [`TelemetrySwitch`]).
pub const TELEMETRY_SWITCH_VARS: [&str; 3] =
    ["PI_OFFLINE", "DO_NOT_TRACK", "PRIME_AGENT_TELEMETRY"];

fn switch_from(env: impl Fn(&str) -> Option<String>, setting: Option<bool>) -> TelemetrySwitch {
    let [offline, do_not_track, forced] = TELEMETRY_SWITCH_VARS;
    for var in [offline, do_not_track] {
        if parse_bool_override(env(var).as_deref()) == Some(true) {
            return TelemetrySwitch::Env {
                var,
                enabled: false,
            };
        }
    }
    if let Some(enabled) = parse_bool_override(env(forced).as_deref()) {
        return TelemetrySwitch::Env {
            var: forced,
            enabled,
        };
    }
    setting.map_or(TelemetrySwitch::Default, TelemetrySwitch::Settings)
}

/// Where events go: the platform endpoint in release builds, nowhere in
/// debug builds (dev runs), so local development never reaches production
/// analytics.
#[must_use]
pub fn telemetry_endpoint() -> Option<&'static str> {
    (!cfg!(debug_assertions)).then_some(pa_telemetry::ANALYTICS_ENDPOINT)
}

/// The `status` report: state and why, the endpoint, the installation id.
#[must_use]
pub fn telemetry_status_text(settings: &SettingsManager, agent_dir: &Path) -> String {
    let switch = telemetry_switch(settings);
    let state = if switch.enabled() { "on" } else { "off" };
    let endpoint = telemetry_endpoint().unwrap_or("nowhere (development build)");
    let installation_id = pa_telemetry::existing_install_id(agent_dir)
        .unwrap_or_else(|| "not created yet".to_string());
    format!(
        "Telemetry is {state} ({}).\nEndpoint: {endpoint}\nInstallation id: {installation_id}",
        switch.reason()
    )
}

/// Persist `telemetry.enabled` (the TS key: global `settings.json`
/// `{"telemetry": {"enabled": <bool>}}`) and report the result. Running
/// clients pick the change up at their next delivery pass. When something
/// else still decides (an environment variable, a project setting), the
/// report says so instead of claiming the requested state.
///
/// # Errors
///
/// Returns an error when the global settings file cannot be written, or
/// when the telemetry-state lock stays contended past its retry window:
/// the command fails before anything changes (an opt-out whose epoch
/// cannot move must not report success).
pub fn set_telemetry_enabled_text(
    settings: &mut SettingsManager,
    agent_dir: &Path,
    enabled: bool,
) -> anyhow::Result<String> {
    // The opt-out is the settings write itself and cannot fail on
    // telemetry state: the recording seams re-check the live switch at
    // turn boundaries and the client drops every queued event while the
    // switch is off, which covers the off period without a persisted
    // epoch — so the command never touches (and never mints) the
    // install-id state.
    settings.set_telemetry_enabled(enabled)?;
    let switch = telemetry_switch(&settings.reopen());
    let requested = if enabled { "on" } else { "off" };
    let headline = if switch.enabled() == enabled {
        if enabled {
            "Telemetry turned on.".to_string()
        } else {
            "Telemetry turned off. Nothing more is sent; unsent events are dropped.".to_string()
        }
    } else {
        format!(
            "Saved telemetry {requested} in settings, but it stays {} ({}).",
            if switch.enabled() { "on" } else { "off" },
            match switch {
                TelemetrySwitch::Settings(_) => "a project setting overrides it".to_string(),
                other => other.reason(),
            }
        )
    };
    Ok(format!(
        "{headline}\n{}",
        telemetry_status_text(settings, agent_dir)
    ))
}
