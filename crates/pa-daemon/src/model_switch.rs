//! The live model/thinking switches (`set_model`, `set_thinking_level`).
//! The engine owns the runtime switch; this module owns the wire
//! contract: registry resolution, the durable `model_change` /
//! `thinking_level_change` rows, and the persisted settings defaults.

use pa_types::sync::MutexExt;
use serde_json::Value;

use crate::engine::EngineModelSelection;
use crate::protocol::{DaemonResponse, response_failure, response_success};
use crate::worker::Worker;

/// The wire levels a thinking switch accepts (TS `ThinkingLevel`).
const THINKING_LEVELS: &[&str] = &["off", "minimal", "low", "medium", "high", "xhigh", "max"];

impl Worker {
    /// `set_model { provider, modelId }`: resolve through the registry's
    /// available catalog, enforce the daemon model allowlist (outside it
    /// fails loudly, never a fallback), switch the engine, record the
    /// durable `model_change` row, and persist the settings default unless the command
    /// carries `persistDefault: false` (a session-only switch). The
    /// switch parks the runtime, so it runs on the blocking pool.
    pub(crate) async fn handle_set_model(&self, payload: &Value) -> DaemonResponse {
        if let Err(response) = self.require_created("set_model") {
            return response;
        }
        // Worker commands dispatch concurrently: a model switch runs under
        // the replacement gate so a session swap's model restore can never
        // interleave with it (one session, one mutation at a time).
        let _replacement_gate = self.replacement_gate.lock().await;
        let Some(provider) = payload.get("provider").and_then(Value::as_str) else {
            return response_failure(None, "set_model", "set_model requires a provider", None);
        };
        let Some(model_id) = payload.get("modelId").and_then(Value::as_str) else {
            return response_failure(None, "set_model", "set_model requires a modelId", None);
        };
        // `persistDefault: false` (the TUI's `/switch`, upstream #840) switches this session only:
        // the settings default the next session starts on stays put.
        let persist_default = payload.get("persistDefault").and_then(Value::as_bool) != Some(false);
        let model = match resolve_available_model(&self.config.agent_dir, provider, model_id) {
            Ok(model) => model,
            // A model whose provider is not signed in is a typed refusal
            // (`errorInfo.modelProviderUnauthenticated`): the client offers
            // the sign-in flow and retries.
            Err(
                refusal @ pa_core::models::SetModelSelectionError::ProviderUnauthenticated {
                    ..
                },
            ) => {
                return response_failure(
                    None,
                    "set_model",
                    &refusal.to_string(),
                    Some(
                        pa_types::daemon::DaemonErrorInfo::ModelProviderUnauthenticated {
                            provider: refusal
                                .unauthenticated_provider()
                                .expect("the sign-in refusal names its provider")
                                .to_string(),
                        },
                    ),
                );
            }
            Err(error) => return response_failure(None, "set_model", &error.to_string(), None),
        };
        // The daemon model allowlist (settings `allowedModels`): outside
        // it fails loudly, never a fallback.
        let selector = format!("{provider}/{model_id}");
        let cwd = {
            let core = self.core.lock_or_recover();
            core.cwd.clone()
        };
        let allowlist =
            crate::model_allowlist::load(std::path::Path::new(&cwd), &self.config.agent_dir);
        if let Err(refusal) = crate::model_allowlist::assert_allowed(&allowlist, &selector) {
            // The event rides the typed refusal only (the other seams'
            // rule): a fail-closed unreadable-allowlist error is a
            // settings problem, not an allowlist refusal.
            if refusal
                .downcast_ref::<pa_core::models::ModelAllowlistRefusal>()
                .is_some()
            {
                self.engine.note_model_refused("set_model", &selector);
            }
            return response_failure(None, "set_model", &refusal.to_string(), None);
        }
        let engine = std::sync::Arc::clone(&self.engine);
        let core = std::sync::Arc::clone(&self.core);
        let agent_dir = self.config.agent_dir.clone();
        let provider = provider.to_string();
        let model_id = model_id.to_string();
        let switched = tokio::task::spawn_blocking(move || {
            if !engine.switch_model(EngineModelSelection {
                provider: Some(provider.clone()),
                model: Some(model_id.clone()),
                api_key: None,
                thinking: None,
            }) {
                return None;
            }
            let cwd = {
                let mut core = core.lock_or_recover();
                if let Some(store) = core.store.as_mut() {
                    // TS `appendModelChange` records every switch, even to
                    // the current model.
                    let _ = store.persist_entry(
                        "model_change",
                        serde_json::json!({ "provider": provider, "modelId": model_id }),
                    );
                }
                core.cwd.clone()
            };
            // TS `session.setModel` persists the default provider/model so
            // the next session starts on the switched model.
            if persist_default {
                let mut settings = pa_core::settings::SettingsManager::create(&cwd, &agent_dir);
                let _ = settings.set_default_model_and_provider(&provider, &model_id);
            }
            Some(())
        })
        .await
        .unwrap_or(None);
        if switched.is_none() {
            return response_failure(
                None,
                "set_model",
                "This session does not support model switching",
                None,
            );
        }
        // TS `session.setModel` re-clamps the tier for the switched model:
        // an unsupported preference degrades to `default`.
        self.clamp_service_tier_for_model();
        // The switched model reaches the roster surfaces immediately (TS
        // schedules a roster flush after the switch).
        self.push_roster_delta();
        response_success(
            None,
            "set_model",
            Some(serde_json::to_value(&model).unwrap_or(Value::Null)),
        )
    }

    /// `set_thinking_level { level }`: apply the requested level through
    /// the engine (clamped to the model's supported levels) and record the
    /// durable `thinking_level_change` row only when the effective level
    /// changed; the settings default follows.
    pub(crate) async fn handle_set_thinking_level(&self, payload: &Value) -> DaemonResponse {
        if let Err(response) = self.require_created("set_thinking_level") {
            return response;
        }
        let Some(level) = payload.get("level").and_then(Value::as_str) else {
            return response_failure(
                None,
                "set_thinking_level",
                "Invalid thinking level: expected a string",
                None,
            );
        };
        let Some(parsed) = pa_ai::models::thinking_level_from_str(level) else {
            return response_failure(
                None,
                "set_thinking_level",
                &format!(
                    "Invalid thinking level \"{level}\". Valid values: {}",
                    THINKING_LEVELS.join(", ")
                ),
                None,
            );
        };
        let previous = self.engine.effective_thinking_level();
        // The blocking switch owns the pre-switch level (the durable-row
        // change gate); the handler keeps its own copy for the roster push.
        let previous_level = previous.clone();
        let engine = std::sync::Arc::clone(&self.engine);
        let core = std::sync::Arc::clone(&self.core);
        let agent_dir = self.config.agent_dir.clone();
        let reasoning = self
            .engine
            .model_metadata()
            .and_then(|model| model.get("reasoning").and_then(Value::as_bool))
            .unwrap_or(false);
        let applied = tokio::task::spawn_blocking(move || {
            if !engine.switch_thinking_level(parsed) {
                return None;
            }
            let effective = engine
                .effective_thinking_level()
                .unwrap_or_else(|| "off".to_string());
            // TS records the durable row only when the effective level
            // changed.
            if previous.as_deref() == Some(effective.as_str()) {
                return Some(effective);
            }
            let cwd = {
                let mut core = core.lock_or_recover();
                if let Some(store) = core.store.as_mut() {
                    let _ = store.persist_entry(
                        "thinking_level_change",
                        serde_json::json!({ "thinkingLevel": effective }),
                    );
                }
                core.cwd.clone()
            };
            // TS persists the default when the model can think or the level
            // is a real reasoning request; the persisted value is the
            // clamped effective level, not the raw request.
            if reasoning || effective != "off" {
                let effective_level = pa_ai::models::thinking_level_from_str(&effective)
                    .expect("the engine reports a valid wire level");
                let mut settings = pa_core::settings::SettingsManager::create(&cwd, &agent_dir);
                let _ = settings.set_default_thinking_level(
                    pa_core::settings::ThinkingLevelSetting::from_model_level(effective_level),
                );
            }
            Some(effective)
        })
        .await
        .unwrap_or(None);
        if applied.is_none() {
            return response_failure(
                None,
                "set_thinking_level",
                "This session does not support thinking levels",
                None,
            );
        }
        // The changed level reaches the roster surfaces immediately (TS
        // emits `thinking_level_changed`, a roster-flush trigger).
        if applied.as_deref() != previous_level.as_deref() {
            self.push_roster_delta();
        }
        response_success(None, "set_thinking_level", None)
    }
}

/// Resolve one `(provider, modelId)` pair against the registry's
/// available catalog (auth-configured models): a model that exists
/// without a signed-in provider is the typed sign-in refusal.
fn resolve_available_model(
    agent_dir: &std::path::Path,
    provider: &str,
    model_id: &str,
) -> Result<pa_types::ai::Model, pa_core::models::SetModelSelectionError> {
    let auth = pa_core::auth::AuthStorage::create(agent_dir);
    pa_core::models::ModelRegistry::create(auth, agent_dir.join("models.json"))
        .resolve_set_model_selection(provider, model_id)
        .cloned()
}
