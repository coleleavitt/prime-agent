//! Image-model routing for dispatched turns (`settings.imageModel`): a
//! batch attaching image blocks runs on the configured image model while
//! the session model keeps identifying the session; an unusable reference
//! fails the turn with the actionable refusal — nothing silently
//! downgrades the images.

use pa_core::session_engine::provider_adapter::{
    ProviderTarget,
    json_round_trip,
    map_thinking_level,
};
use pa_types::sync::RwLockExt;

use crate::agent_engine::AgentSessionEngine;

/// The routed image-model serving state for one dispatched episode: the
/// image model serves while the session model keeps identifying the session.
#[derive(Clone)]
pub(crate) struct ImageRoute {
    /// The stream's provider target for the episode (the image model, its
    /// resolved key, and the session tier clamped for it).
    pub(crate) target: ProviderTarget,
    /// The agent's per-run override (the image model + the session thinking
    /// level clamped for it) feeding the loop config.
    pub(crate) agent_override: pa_agent::agent::AgentModelOverride,
    /// The session's serving target captured at the first swap: the
    /// episode-settle restore writes it back when the fresh recompute
    /// cannot run.
    pub(crate) session_target: Option<ProviderTarget>,
}

impl AgentSessionEngine {
    /// The routing decision for one dispatched turn batch: `Ok(None)` when
    /// the batch does not route (no images, a vision session model, or
    /// `images.blockImages`); `Err` is the actionable refusal.
    pub(crate) fn resolve_image_turn_route(
        &self,
        carries_images: bool,
    ) -> anyhow::Result<Option<pa_core::models::ResolvedImageModel>> {
        if !carries_images {
            return Ok(None);
        }
        let session_model = self.session_model()?;
        let settings =
            pa_core::settings::SettingsManager::create(self.cwd(), &self.config.agent_dir);
        let image_model_reference = settings.get_image_model();
        let block_images = settings.get_block_images();
        let mut registry = self.session_model_registry();
        let available: Vec<pa_types::ai::Model> =
            registry.get_available().into_iter().cloned().collect();
        // Route acceptance uses the same resolved-auth result the arm
        // installs: a provider can be signed in while its key resolution
        // still fails, and a route accepted on the status probe alone
        // would arm an unauthenticated target. Keyed (provider, id): one
        // provider's authenticated row must not vouch for another
        // provider's same-id model.
        let pinned_api_key = self.current_selection().api_key.is_some();
        let resolvable_auth: std::collections::HashSet<(String, String)> = available
            .iter()
            .filter(|model| {
                registry
                    .get_api_key_and_headers(model, model.headers.as_ref())
                    .ok
            })
            .map(|model| (model.provider.clone(), model.id.clone()))
            .collect();
        let route = pa_core::models::resolve_image_model_override(
            &pa_core::models::ImageModelRoutingInputs {
                session_model: &session_model,
                thinking_level: self.effective_thinking(),
                service_tier: *self.service_tier.read_or_recover(),
                image_model_reference: image_model_reference.as_deref(),
                available_models: &available,
                // Keyed (provider, id): one provider's authenticated row must
                // not vouch for another provider's same-id model.
                has_configured_auth: &|model| {
                    pinned_api_key
                        || resolvable_auth.contains(&(model.provider.clone(), model.id.clone()))
                },
                block_images,
            },
        )
        .map_err(anyhow::Error::msg)?;
        Ok(route)
    }

    /// The daemon's model allowlist is fail-closed on every model the
    /// session runs on: a resolved image model excluded by `allowedModels`
    /// must not serve a routed turn, a delegation child, or a `vision.read`.
    pub(crate) fn assert_image_model_allowed(
        &self,
        resolved: &pa_core::models::ResolvedImageModel,
    ) -> Result<(), String> {
        let selector = format!("{}/{}", resolved.model.provider, resolved.model.id);
        let allowlist = crate::model_allowlist::load(&self.cwd(), &self.config.agent_dir);
        crate::model_allowlist::assert_allowed(&allowlist, &selector).map_err(|refusal| {
            self.note_model_refused("image_route", &selector);
            format!("{refusal:#}")
        })
    }

    /// Arm (or clear) the dispatched batch's image-model route: the
    /// resolved image model becomes the episode's serving target, applied
    /// at every model-turn attempt; a text-only session model with an
    /// unusable or missing `settings.imageModel` returns the refusal.
    pub(crate) fn arm_image_turn_route(&self, carries_images: bool) -> Result<(), String> {
        // The lock spans the route's auth resolution and its publication:
        // a `/reload` in between would refresh a route the arm then
        // overwrites with the older pair.
        let _reload_serialized = self
            .reload_lock
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let route = self
            .resolve_image_turn_route(carries_images)
            .map_err(|error| format!("{error:#}"))?;
        if let Some(resolved) = &route {
            self.assert_image_model_allowed(resolved)?;
        }
        let armed = match route {
            Some(resolved) => {
                let agent_model = json_round_trip(&resolved.model)
                    .ok_or_else(|| "model conversion failed".to_string())?;
                Some(ImageRoute {
                    // The daemon's stream re-resolves request auth per
                    // provider call; the slot's auth half is
                    // write-only, so the route's target carries the
                    // model and the tier only.
                    target: ProviderTarget {
                        service_tier: resolved.service_tier,
                        api_key: None,
                        model: resolved.model.clone(),
                        headers: None,
                    },
                    agent_override: pa_agent::agent::AgentModelOverride {
                        thinking_level: map_thinking_level(resolved.thinking_level),
                        model: agent_model,
                    },
                    // Captured at the first swap in
                    // [`Self::apply_armed_image_route`].
                    session_target: None,
                })
            }
            None => None,
        };
        *self
            .image_route
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = armed;
        Ok(())
    }

    /// Whether an injected custom row attaches image blocks: injected
    /// rows route like user turns.
    pub(crate) fn custom_message_carries_images(
        message: &pa_types::session::CustomMessage,
    ) -> bool {
        match &message.content {
            pa_types::ai::UserContent::Blocks(blocks) => blocks
                .iter()
                .any(|block| matches!(block, pa_types::ai::UserContentBlock::Image(_))),
            pa_types::ai::UserContent::Text(_) => false,
        }
    }

    /// Apply the armed route to a model turn (after the session build, so
    /// the build-time target cannot clobber it): the provider target and
    /// the agent's per-run override swap to the routed image model.
    ///
    /// The route lock is held through the slot write: the capture and
    /// its install are one critical section, never overtaken by an older
    /// clone of this route installing itself after the capture.
    pub(crate) fn apply_armed_image_route(&self, agent: &std::sync::Arc<pa_agent::agent::Agent>) {
        // The lock spans the session-target capture AND the route
        // install, fencing them against the clear's take-and-restore:
        // both run under the same lock, so whichever runs last leaves
        // the newest target standing.
        let _reload_serialized = self
            .reload_lock
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut slot = self
            .image_route
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let Some(route) = slot.as_mut() else {
            return;
        };
        // The first swap of the episode captures the session target it
        // replaces (the later builds re-write the slot with the session
        // model).
        if route.session_target.is_none() {
            route
                .session_target
                .clone_from(&self.provider_target.read_or_recover());
        }
        let route = route.clone();
        agent.set_model_override(Some(route.agent_override));
        *self.provider_target.write_or_recover() = Some(route.target);
    }

    /// Install the armed route's target as the serving slot: the route
    /// lock is held through the slot write, so the clone and its install
    /// are one critical section (the failover switch and restore install
    /// through here too). Returns `false` when no route is armed.
    pub(crate) fn install_armed_route_target(&self) -> bool {
        let slot = self
            .image_route
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let Some(route) = slot.as_ref() else {
            return false;
        };
        let target = route.target.clone();
        *self.provider_target.write().expect("provider target lock") = Some(target);
        true
    }

    /// Clear the armed route and restore the session's serving target (a
    /// fresh model resolution, so a mid-episode model switch is honored):
    /// the next dispatched batch re-evaluates the routing against it.
    pub(crate) fn clear_image_route(&self) {
        // The lock spans the route take AND the clear's install: the
        // apply's capture-and-install runs under the same lock, so a
        // clear that took the route first can never be overtaken by an
        // apply installing a stale capture afterward — whichever runs
        // last leaves the newest target standing. This runs on the turn's
        // blocking thread (the worker parks the turn there), so the
        // synchronous resolution never touches an async executor worker.
        let _reload_serialized = self
            .reload_lock
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let route = self
            .image_route
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take();
        let Some(route) = route else {
            return;
        };
        // The agent override clears even when the session target cannot be
        // rebuilt: the next run must not silently serve on the routed
        // image model (a stale pin beats a leftover routed image target).
        if let Some(handles) = self.built_handles() {
            handles.turn_agent.set_model_override(None);
        }
        // The cleared slot returns to the CURRENT session state: the
        // freshly resolved model (a mid-episode switch is honored); the
        // daemon's stream re-resolves request auth per provider call, so
        // the restored target carries the model and the tier only. The
        // captured session target only backs a resolution that cannot
        // rebuild the model at all.
        let mut target = match self.resolve_model() {
            Ok(model) => Some(ProviderTarget {
                service_tier: *self.service_tier.read_or_recover(),
                api_key: None,
                headers: None,
                model,
            }),
            Err(_) => route.session_target,
        };
        if let Some(target) = target.take() {
            *self.provider_target.write_or_recover() = Some(target);
        }
    }

    /// Whether an image-model route is armed for the running episode (the
    /// failover primary capture keys off it: a routed episode's failover
    /// restores the routed target).
    pub(crate) fn armed_image_route(&self) -> Option<ImageRoute> {
        self.image_route
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }
}
