//! RLM child model resolution behind the daemon's `allowedModels` gate:
//! the reference resolves against the credential-backed catalog
//! (`pa_core`'s shared resolver, the same one the daemonless and
//! in-process hosts use), then the resolved selector must pass the
//! allowlist.

use std::path::Path;

use anyhow::Result;
use pa_core::session_engine::rlm_in_process::resolve_child_selector;

/// Resolve the child model reference, then enforce the daemon
/// `allowedModels` allowlist on the resolved selector (inherited parent
/// model included): outside the allowlist fails loudly, never a fallback.
///
/// # Errors
/// Returns an error when the reference cannot be resolved or the selector is outside the allowlist.
pub fn resolve_child_model(
    agent_dir: &Path,
    reference: Option<&str>,
    parent_model: Option<&str>,
    target: &str,
    allowlist: &crate::model_allowlist::DaemonAllowlist,
) -> Result<String> {
    let registry = crate::state_getters::worker_model_registry(agent_dir);
    let model = resolve_child_selector(&registry, reference, parent_model, target)?;
    crate::model_allowlist::assert_allowed(allowlist, &model)?;
    Ok(model)
}
