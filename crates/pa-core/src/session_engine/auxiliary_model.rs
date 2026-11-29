//! Auxiliary-model routing for background summarizer passes: compaction
//! and branch summaries resolve their model through the `auxiliaryModel`
//! setting, so their one-off prompts stay off the prompt-cache prefix; an
//! unset, equal, or unusable selector falls back to the session model.

use std::path::PathBuf;

use pa_types::ai::Model;

/// The directories the settings (`auxiliaryModel`, `allowedModels`) and the
/// model registry resolve against; `None` keeps the session model.
#[derive(Debug, Clone)]
pub struct AuxiliaryModelContext {
    pub cwd: PathBuf,
    pub agent_dir: PathBuf,
}

/// The session fallback for a summarizer call, WITH its merged request
/// headers: the registry (auth storage + models.json) is the single owner
/// of the team header, so a fallback call ships the session's team (the
/// session directory's prime CLI context, else the stored team) exactly
/// like the session's own requests (TS `_resolveAuxiliaryModel`'s fallback
/// resolves through the same storage the session request path uses).
pub(crate) fn session_fallback_with_headers(
    context: &AuxiliaryModelContext,
    session_model: &Model,
    session_api_key: Option<String>,
) -> ResolvedAuxiliaryModel {
    let mut registry = crate::models::ModelRegistry::for_session(&context.agent_dir, &context.cwd);
    let resolved = registry.get_api_key_and_headers(session_model, session_model.headers.as_ref());
    ResolvedAuxiliaryModel {
        model: session_model.clone(),
        api_key: session_api_key,
        headers: resolved.headers,
    }
}

/// One routed summarizer target: the model, the key, and the merged
/// request headers its provider needs.
#[derive(Debug, Clone)]
pub struct ResolvedAuxiliaryModel {
    pub model: Model,
    pub api_key: Option<String>,
    pub headers: Option<std::collections::BTreeMap<String, String>>,
}

/// The fallback warning: the selector is logged, never the auth-stack
/// error details (those can embed credential material).
fn warn_fallback(selector: &str, purpose: &str) {
    eprintln!(
        "Warning: auxiliaryModel \"{selector}\" unusable for {purpose}; using the session model."
    );
}

/// Resolve a background summarizer pass's model through the `auxiliaryModel`
/// setting; `session_model` + `session_api_key` are the fallback.
/// `required_context_tokens` is the pass's request size (None when unknown):
/// a smaller known auxiliary window falls back instead of failing on the wire.
#[must_use]
pub fn resolve_auxiliary_model(
    context: &AuxiliaryModelContext,
    purpose: &str,
    session_model: &Model,
    session_api_key: Option<&str>,
    required_context_tokens: Option<u64>,
) -> ResolvedAuxiliaryModel {
    let fallback = || {
        session_fallback_with_headers(context, session_model, session_api_key.map(str::to_string))
    };
    let settings = crate::settings::SettingsManager::create(&context.cwd, &context.agent_dir);
    // A malformed or whitespace value behaves as unset.
    let selector = settings
        .get_auxiliary_model()
        .map(|selector| selector.trim().to_lowercase())
        .filter(|selector| !selector.is_empty());
    let Some(selector) = selector else {
        return fallback();
    };
    if format!("{}/{}", session_model.provider, session_model.id).to_lowercase() == selector {
        return fallback();
    }
    // The daemon's `allowedModels` pin (rust-only guardrail, no TS
    // equivalent) covers every pass model: a selector outside the pin
    // falls back to the session model.
    if let Some(allowlist) = settings.get_allowed_models()
        && !crate::models::model_allowed(&selector, &allowlist)
    {
        warn_fallback(&selector, purpose);
        return fallback();
    }
    // The TS find runs over the authenticated, non-stale catalog
    // (`_authenticatedRlmModels`); the registry's set is the same filter.
    let mut registry = crate::models::ModelRegistry::for_session(&context.agent_dir, &context.cwd);
    let model = registry
        .get_rlm_searchable_models()
        .into_iter()
        .find(|model| format!("{}/{}", model.provider, model.id).to_lowercase() == selector)
        .cloned();
    let Some(model) = model else {
        warn_fallback(&selector, purpose);
        return fallback();
    };
    let resolved = registry.get_api_key_and_headers(&model, model.headers.as_ref());
    if !resolved.ok {
        warn_fallback(&selector, purpose);
        return fallback();
    }
    if let Some(required) = required_context_tokens
        && model.context_window > 0
        && model.context_window < required
    {
        warn_fallback(&selector, purpose);
        return fallback();
    }
    ResolvedAuxiliaryModel {
        model,
        api_key: resolved.api_key,
        headers: resolved.headers,
    }
}
