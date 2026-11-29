//! Billed model calls made for a session from outside its engine: a
//! feature's (the observer's digest reads, the advisor's answers, a RAVO
//! run's prompts) and the side model's (the goal evaluator, titles, recaps,
//! tool-use labels). The engine registers the session's durable usage store
//! when it builds the session, and each such call lands there as a
//! `model_usage` row, the way the engine's own refinement and side-question
//! calls do ([`super::AgentSession::record_model_usage`]).

use std::collections::HashMap;
use std::sync::{Arc, Mutex, OnceLock, PoisonError, Weak};

use super::model_usage::ModelUsage;
use super::rlm_usage::RlmChildUsageStore;

type UsageStores = Mutex<HashMap<String, Weak<dyn RlmChildUsageStore>>>;

fn usage_stores() -> &'static UsageStores {
    static STORES: OnceLock<UsageStores> = OnceLock::new();
    STORES.get_or_init(UsageStores::default)
}

/// Route the calls billed for session `session_id` to `store` while the
/// engine keeps it alive (the registry holds it weakly); replaces an
/// earlier store.
pub fn register_session_usage_store(session_id: &str, store: &Arc<dyn RlmChildUsageStore>) {
    let mut stores = usage_stores()
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    stores.retain(|_, store| store.strong_count() > 0);
    stores.insert(session_id.to_string(), Arc::downgrade(store));
}

/// Record one call billed for session `session_id` as a `model_usage` row
/// in its durable store. A session without a live store (it ended, or was
/// never built in this process) drops the bill; a failed append is logged.
/// Once handed off, the append survives cancellation of this caller.
pub async fn record_session_model_usage(session_id: &str, usage: Option<ModelUsage>) {
    let Some(usage) = usage else {
        return;
    };
    let store = usage_stores()
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .get(session_id)
        .and_then(Weak::upgrade);
    let Some(store) = store else {
        return;
    };
    let session_id = session_id.to_string();
    let recording = tokio::spawn(async move {
        if let Err(error) = store.append_model_usage(session_id, usage).await {
            eprintln!("pa-core: model usage row not persisted: {error}");
        }
    });
    if let Err(error) = recording.await {
        eprintln!("pa-core: model usage recording task failed: {error}");
    }
}
