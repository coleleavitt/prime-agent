//! The worker arms for the daemon commands that flip live session settings:
//! `cycle_model`, `set_scoped_models`, `cycle_thinking_level`,
//! `set_service_tier`, `set_transport`, `set_steering_mode`,
//! `set_follow_up_mode`, `set_auto_compaction`, `set_auto_retry`, and
//! `abort_retry`; the wire contracts are TS-verbatim.

use pa_types::ai::{ServiceTier, Transport};
use pa_types::sync::MutexExt;
use serde_json::{Value, json};

use crate::agent_engine::AgentSessionEngine;
use crate::engine::EngineModelSelection;
use crate::protocol::{DaemonResponse, response_failure, response_success};
use crate::worker::Worker;

const QUEUE_MODES: &[&str] = &["all", "one-at-a-time"];

/// Whether the engine's resolved model supports `tier`; a session without
/// a resolved model supports only the `default` tier.
pub(crate) fn engine_supports_service_tier(engine: &AgentSessionEngine, tier: ServiceTier) -> bool {
    let model = engine.model_metadata();
    model
        .as_ref()
        .and_then(|model| {
            Some(pa_types::ai::supports_service_tier_fields(
                model.get("provider")?.as_str()?,
                model.get("api")?.as_str()?,
                model.get("id")?.as_str()?,
                tier,
            ))
        })
        .unwrap_or(tier == ServiceTier::Default)
}

/// The wire name of a service tier (the serde lowercase form).
pub(crate) fn service_tier_wire_name(tier: ServiceTier) -> &'static str {
    match tier {
        ServiceTier::Auto => "auto",
        ServiceTier::Default => "default",
        ServiceTier::Flex => "flex",
        ServiceTier::Scale => "scale",
        ServiceTier::Priority => "priority",
    }
}

/// A tier the current model does not support degrades to `default`; an
/// unset preference passes through, and `None` on the wire reads as `auto`.
pub(crate) fn effective_service_tier(
    tier: Option<ServiceTier>,
    engine: &AgentSessionEngine,
) -> Option<ServiceTier> {
    match tier {
        None | Some(ServiceTier::Default) => tier,
        Some(tier) => engine_supports_service_tier(engine, tier)
            .then_some(tier)
            .or(Some(ServiceTier::Default)),
    }
}

impl Worker {
    /// `cycle_model { direction? }`: cycle within the scoped model list
    /// when one is set (clamped to the catalog), else within the catalog; fewer
    /// than two candidates answer success with `null` data.
    pub(crate) async fn handle_cycle_model(&self, payload: &Value) -> DaemonResponse {
        if let Err(response) = self.require_created("cycle_model") {
            return response;
        }
        // Same serialization as `set_model`: the switch and tier re-clamp
        // run under the replacement gate.
        let _replacement_gate = self.replacement_gate.lock().await;
        let backward = payload.get("direction").and_then(Value::as_str) == Some("backward");
        let (scoped, current) = {
            let core = self.core.lock_or_recover();
            (
                core.scoped_models.clone(),
                self.engine.model_metadata().and_then(|model| {
                    Some((
                        model.get("provider")?.as_str()?.to_string(),
                        model.get("id")?.as_str()?.to_string(),
                    ))
                }),
            )
        };
        // Candidates: scoped entries (available ones only), else the available catalog.
        let registry = crate::state_getters::worker_model_registry(&self.config.agent_dir);
        let available: Vec<pa_types::ai::Model> =
            registry.get_available().into_iter().cloned().collect();
        let is_scoped = !scoped.is_empty();
        let candidates: Vec<(Option<String>, Option<pa_types::ai::Model>)> = if is_scoped {
            scoped
                .iter()
                .filter_map(|entry| {
                    let model = entry.get("model")?;
                    let provider = model.get("provider")?.as_str()?;
                    let id = model.get("id")?.as_str()?;
                    available
                        .iter()
                        .find(|candidate| candidate.provider == provider && candidate.id == id)
                        .map(|candidate| {
                            (
                                entry
                                    .get("thinkingLevel")
                                    .and_then(Value::as_str)
                                    .map(str::to_string),
                                Some(candidate.clone()),
                            )
                        })
                })
                .collect()
        } else {
            available
                .into_iter()
                .map(|model| (None, Some(model)))
                .collect()
        };
        if candidates.len() <= 1 {
            return response_success(None, "cycle_model", Some(Value::Null));
        }
        let current_index = current
            .and_then(|(provider, id)| {
                candidates.iter().position(|(_, candidate)| {
                    candidate
                        .as_ref()
                        .is_some_and(|model| model.provider == provider && model.id == id)
                })
            })
            .unwrap_or(0);
        let len = candidates.len();
        let next_index = if backward {
            (current_index + len - 1) % len
        } else {
            (current_index + 1) % len
        };
        let (scoped_thinking, next_model) =
            candidates.get(next_index).cloned().unwrap_or((None, None));
        let Some(next_model) = next_model else {
            return response_success(None, "cycle_model", Some(Value::Null));
        };
        let provider = next_model.provider.clone();
        let model_id = next_model.id.clone();
        // The allowlist gate before the switch: an off-list candidate answers with the loud
        // refusal (the engine would also refuse it, but the response should say why).
        {
            let selector = format!("{provider}/{model_id}");
            let cwd = {
                let core = self.core.lock_or_recover();
                core.cwd.clone()
            };
            let allowlist =
                crate::model_allowlist::load(std::path::Path::new(&cwd), &self.config.agent_dir);
            if let Err(refusal) = crate::model_allowlist::assert_allowed(&allowlist, &selector) {
                // The event rides the typed refusal only: a fail-closed unreadable-allowlist
                // error is a settings problem, not an allowlist refusal.
                if refusal
                    .downcast_ref::<pa_core::models::ModelAllowlistRefusal>()
                    .is_some()
                {
                    self.engine.note_model_refused("cycle_model", &selector);
                }
                return response_failure(None, "cycle_model", &refusal.to_string(), None);
            }
        }
        let engine = std::sync::Arc::clone(&self.engine);
        let core = std::sync::Arc::clone(&self.core);
        let agent_dir = self.config.agent_dir.clone();
        let switched = tokio::task::spawn_blocking(move || {
            if !engine.switch_model(EngineModelSelection {
                provider: Some(provider.clone()),
                model: Some(model_id.clone()),
                api_key: None,
                thinking: None,
            }) {
                return None;
            }
            // A scoped entry may pin the switched-to model's level.
            if let Some(level) = scoped_thinking
                .as_deref()
                .and_then(pa_ai::models::thinking_level_from_str)
                && !engine.switch_thinking_level(level)
            {
                return None;
            }
            let cwd = {
                let mut core = core.lock_or_recover();
                if let Some(store) = core.store.as_mut() {
                    let _ = store.persist_entry(
                        "model_change",
                        json!({ "provider": provider, "modelId": model_id }),
                    );
                }
                core.cwd.clone()
            };
            // Persist the default so the next session starts here.
            let mut settings = pa_core::settings::SettingsManager::create(&cwd, &agent_dir);
            let _ = settings.set_default_model_and_provider(&provider, &model_id);
            Some(())
        })
        .await
        .unwrap_or(None);
        if switched.is_none() {
            return response_failure(
                None,
                "cycle_model",
                "This session does not support model switching",
                None,
            );
        }
        // The new model may not keep the tier: the clamp runs BEFORE the roster
        // flush so the published snapshot never carries the previous model's tier.
        self.clamp_service_tier_for_model();
        // The cycled model must reach the roster surfaces immediately.
        self.push_roster_delta();
        let (thinking_level, service_tier) = {
            let core = self.core.lock_or_recover();
            (
                self.engine
                    .effective_thinking_level()
                    .unwrap_or_else(|| "off".to_string()),
                effective_service_tier(core.service_tier, self.engine.as_ref())
                    .unwrap_or(ServiceTier::Auto),
            )
        };
        response_success(
            None,
            "cycle_model",
            Some(json!({
                "model": next_model,
                "thinkingLevel": thinking_level,
                "serviceTier": service_tier_wire_name(service_tier),
                "isScoped": is_scoped,
            })),
        )
    }

    /// Re-clamp the effective tier for the current model: an unsupported
    /// preference degrades to `default`, and the engine's request slot follows
    /// the model switch; the event fires only when the ACTIVE tier moves.
    pub(crate) fn clamp_service_tier_for_model(&self) {
        // The preference/active pair and the engine's request slot move under one lock: concurrent
        // commands must never see the active tier and the provider target disagree.
        let (changed, clamped) = {
            let mut core = self.core.lock_or_recover();
            let clamped = effective_service_tier(core.service_tier, self.engine.as_ref());
            let previous_active = core.active_service_tier;
            core.active_service_tier = clamped;
            self.engine.configure_service_tier(clamped);
            (clamped != previous_active, clamped)
        };
        if changed {
            self.emit_worker_event(json!({
                "type": "service_tier_changed",
                "serviceTier": service_tier_wire_name(clamped.unwrap_or(ServiceTier::Auto)),
            }));
        }
    }

    /// Replacement sessions re-seed the tier like a create: the file's
    /// `service_tier_change` row, else the settings default, then re-clamp.
    pub(crate) fn reseed_service_tier_for_replacement(&self) {
        let (restored, cwd) = {
            let core = self.core.lock_or_recover();
            let restored = core.store.as_ref().and_then(|store| {
                store
                    .has_service_tier()
                    .then(|| store.restored_settings().service_tier)
            });
            (restored, core.cwd.clone())
        };
        let default_tier = pa_core::settings::SettingsManager::create(&cwd, &self.config.agent_dir)
            .get_default_service_tier();
        {
            let mut core = self.core.lock_or_recover();
            core.service_tier = restored.unwrap_or(Some(default_tier));
        }
        self.clamp_service_tier_for_model();
    }

    /// `set_scoped_models { scopedModels }`: store the scoped model list the cycler
    /// and the connection state surface.
    pub(crate) fn handle_set_scoped_models(&self, payload: &Value) -> DaemonResponse {
        if let Err(response) = self.require_created("set_scoped_models") {
            return response;
        }
        let Some(scoped) = payload.get("scopedModels").and_then(Value::as_array) else {
            return response_failure(
                None,
                "set_scoped_models",
                "set_scoped_models requires a scopedModels array",
                None,
            );
        };
        for entry in scoped {
            let model = entry
                .get("model")
                .and_then(Value::as_object)
                .filter(|model| {
                    model.get("provider").and_then(Value::as_str).is_some()
                        && model.get("id").and_then(Value::as_str).is_some()
                });
            if model.is_none() {
                return response_failure(
                    None,
                    "set_scoped_models",
                    "set_scoped_models requires scopedModels entries with a model",
                    None,
                );
            }
            if let Some(level) = entry.get("thinkingLevel")
                && level
                    .as_str()
                    .and_then(pa_ai::models::thinking_level_from_str)
                    .is_none()
            {
                return response_failure(
                    None,
                    "set_scoped_models",
                    "Invalid thinking level: expected one of off, minimal, low, medium, high, xhigh, max",
                    None,
                );
            }
        }
        self.core.lock_or_recover().scoped_models.clone_from(scoped);
        response_success(None, "set_scoped_models", None)
    }

    /// `cycle_thinking_level`: reasoning models cycle their supported levels (the same flow as
    /// `set_thinking_level`); models without reasoning answer success with `null` data.
    pub(crate) async fn handle_cycle_thinking_level(&self) -> DaemonResponse {
        if let Err(response) = self.require_created("cycle_thinking_level") {
            return response;
        }
        let reasoning = self
            .engine
            .model_metadata()
            .and_then(|model| model.get("reasoning").and_then(Value::as_bool))
            .unwrap_or(false);
        if !reasoning {
            return response_success(None, "cycle_thinking_level", Some(Value::Null));
        }
        let levels = self
            .engine
            .supported_thinking_levels()
            .unwrap_or_else(|| vec!["off".to_string()]);
        if levels.is_empty() {
            return response_success(None, "cycle_thinking_level", Some(Value::Null));
        }
        let current = self
            .engine
            .effective_thinking_level()
            .unwrap_or_else(|| "off".to_string());
        let index = levels.iter().position(|level| *level == current);
        let next = match index {
            Some(index) => &levels[(index + 1) % levels.len()],
            None => &levels[0],
        };
        let applied = self
            .handle_set_thinking_level(&json!({ "level": next }))
            .await;
        if !applied.success {
            return applied;
        }
        response_success(None, "cycle_thinking_level", Some(json!({ "level": next })))
    }

    /// `set_service_tier { serviceTier }`: the preference and the durable row keep the
    /// REQUESTED tier (only the active state clamps), so a capable model re-applies it.
    pub(crate) async fn handle_set_service_tier(&self, payload: &Value) -> DaemonResponse {
        if let Err(response) = self.require_created("set_service_tier") {
            return response;
        }
        // The tier mutation runs under the replacement gate so a session swap's re-seed can never
        // interleave with an in-flight tier change.
        let _replacement_gate = self.replacement_gate.lock().await;
        let Some(tier) = payload
            .get("serviceTier")
            .cloned()
            .filter(|value| !value.is_null())
            .and_then(|value| serde_json::from_value::<ServiceTier>(value).ok())
        else {
            return response_failure(
                None,
                "set_service_tier",
                "set_service_tier requires a serviceTier",
                None,
            );
        };
        let effective = effective_service_tier(Some(tier), self.engine.as_ref()).unwrap_or(tier);
        let (preference_changed, effective_changed, cwd) = {
            let mut core = self.core.lock_or_recover();
            // The engine's request slot moves under the SAME lock as the core publish:
            // a concurrent turn must never read the new state with the old-tier target.
            self.engine.configure_service_tier(Some(effective));
            let preference = core.service_tier;
            let previous_active = core.active_service_tier;
            core.service_tier = Some(tier);
            core.active_service_tier = Some(effective);
            let effective_changed = previous_active != Some(effective);
            let preference_changed = preference != Some(tier);
            let mut cwd = core.cwd.clone();
            if preference_changed {
                if let Some(store) = core.store.as_mut() {
                    // The durable row keeps the REQUESTED tier, not the clamped one.
                    let _ =
                        store.persist_entry("service_tier_change", json!({ "serviceTier": tier }));
                }
                cwd.clone_from(&core.cwd);
            }
            (preference_changed, effective_changed, cwd)
        };
        if preference_changed && engine_supports_service_tier(self.engine.as_ref(), tier) {
            // Persist the default only when the model supports the tier.
            let mut settings =
                pa_core::settings::SettingsManager::create(&cwd, &self.config.agent_dir);
            let _ = settings.set_default_service_tier(tier);
        }
        if effective_changed {
            self.emit_worker_event(json!({
                "type": "service_tier_changed",
                "serviceTier": service_tier_wire_name(effective),
            }));
        }
        response_success(None, "set_service_tier", None)
    }

    /// `set_transport { transport }`: persist the transport setting; the live stream resolves
    /// transport per request from settings, so the persisted default is the whole switch.
    pub(crate) fn handle_set_transport(&self, payload: &Value) -> DaemonResponse {
        if let Err(response) = self.require_created("set_transport") {
            return response;
        }
        let transport = payload
            .get("transport")
            .cloned()
            .and_then(|value| serde_json::from_value::<Transport>(value).ok());
        let Some(transport) = transport else {
            return response_failure(
                None,
                "set_transport",
                "set_transport requires a transport",
                None,
            );
        };
        let core = self.core.lock_or_recover();
        let cwd = core.cwd.clone();
        drop(core);
        let setting = match transport {
            Transport::Auto => pa_core::settings::TransportSetting::Auto,
            Transport::Sse => pa_core::settings::TransportSetting::Sse,
            Transport::Websocket | Transport::WebsocketCached => {
                pa_core::settings::TransportSetting::WebSocket
            }
        };
        let mut settings = pa_core::settings::SettingsManager::create(&cwd, &self.config.agent_dir);
        if let Err(error) = settings.set_transport(setting) {
            return response_failure(None, "set_transport", &error.to_string(), None);
        }
        response_success(None, "set_transport", None)
    }

    /// `set_steering_mode` / `set_follow_up_mode { mode }`: the queue delivery mode, persisted
    /// to settings and surfaced on the connection state.
    pub(crate) fn handle_set_queue_mode(&self, command: &str, payload: &Value) -> DaemonResponse {
        if let Err(response) = self.require_created(command) {
            return response;
        }
        let Some(mode) = payload.get("mode").and_then(Value::as_str) else {
            return response_failure(
                None,
                command,
                &format!("{command} requires mode \"all\" or \"one-at-a-time\""),
                None,
            );
        };
        if !QUEUE_MODES.contains(&mode) {
            return response_failure(
                None,
                command,
                &format!("{command} requires mode \"all\" or \"one-at-a-time\""),
                None,
            );
        }
        let setting = match mode {
            "all" => pa_core::settings::QueueModeSetting::All,
            _ => pa_core::settings::QueueModeSetting::OneAtATime,
        };
        {
            let mut core = self.core.lock_or_recover();
            if command == "set_steering_mode" {
                core.steering_mode = mode.to_string();
            } else {
                core.follow_up_mode = mode.to_string();
            }
        }
        let core = self.core.lock_or_recover();
        let cwd = core.cwd.clone();
        drop(core);
        let mut settings = pa_core::settings::SettingsManager::create(&cwd, &self.config.agent_dir);
        let persisted = if command == "set_steering_mode" {
            settings.set_steering_mode(setting)
        } else {
            settings.set_follow_up_mode(setting)
        };
        if let Err(error) = persisted {
            return response_failure(None, command, &error.to_string(), None);
        }
        // The live agent's queue mode is written here too: the engine's
        // queues drain per the new mode from the next boundary.
        if command == "set_steering_mode" {
            self.engine.set_queue_modes(Some(mode), None);
        } else {
            self.engine.set_queue_modes(None, Some(mode));
        }
        response_success(None, command, None)
    }

    /// `set_auto_retry { enabled }`: the provider retry policy reads the setting on every turn.
    pub(crate) fn handle_set_auto_retry(&self, payload: &Value) -> DaemonResponse {
        if let Err(response) = self.require_created("set_auto_retry") {
            return response;
        }
        let Some(enabled) = payload.get("enabled").and_then(Value::as_bool) else {
            return response_failure(
                None,
                "set_auto_retry",
                "set_auto_retry requires enabled",
                None,
            );
        };
        let core = self.core.lock_or_recover();
        let cwd = core.cwd.clone();
        drop(core);
        let mut settings = pa_core::settings::SettingsManager::create(&cwd, &self.config.agent_dir);
        if let Err(error) = settings.set_retry_enabled(enabled) {
            return response_failure(None, "set_auto_retry", &error.to_string(), None);
        }
        response_success(None, "set_auto_retry", None)
    }

    /// `set_auto_compaction { enabled }`: the connection-state flag, the built session's
    /// live toggle, and the settings value change together; a failed save fails the
    /// command without flipping the flag.
    pub(crate) async fn handle_set_auto_compaction(&self, payload: &Value) -> DaemonResponse {
        if let Err(response) = self.require_created("set_auto_compaction") {
            return response;
        }
        let enabled = payload
            .get("enabled")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let cwd = self.core.lock_or_recover().cwd.clone();
        let mut settings = pa_core::settings::SettingsManager::create(&cwd, &self.config.agent_dir);
        if let Err(error) = settings.set_compaction_enabled(enabled) {
            return response_failure(None, "set_auto_compaction", &error.to_string(), None);
        }
        self.compaction.set_auto_compaction(enabled).await;
        response_success(None, "set_auto_compaction", None)
    }

    /// `abort_retry`: stop an in-flight retry; the turn's abort probe polls the flag and the
    /// next turn start clears it.
    pub(crate) fn handle_abort_retry(&self) -> DaemonResponse {
        if let Err(response) = self.require_created("abort_retry") {
            return response;
        }
        let mut core = self.core.lock_or_recover();
        core.retry_abort_requested = true;
        // An explicit cancellation: a graceful shutdown never continues it.
        core.turn_cancelled = true;
        drop(core);
        response_success(None, "abort_retry", None)
    }
}
