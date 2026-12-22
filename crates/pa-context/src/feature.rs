//! The session feature: the request-context hook, the `ctx.*` requests and
//! skill, the reduce nudge after tool batches, and the reset of folded
//! history after a native compaction or a branch move. RLM children run
//! magic-context's subagent mode: everything but the historian and its
//! folded history.

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex, PoisonError};

use pa_agent::types::AgentMessage;
use pa_core::features::{
    CompactionObservation,
    FeatureFuture,
    RequestContextHook,
    SessionFeature,
    SessionFeatureContext,
    ToolBatchObservation,
};
use pa_core::kernel::shared::HostRequestHandlers;

use crate::session::{ContextSession, switched_off};
use crate::{host, nudge};

/// `0`/`off`/`false` turns the context manager off.
pub const CONTEXT_MANAGER_ENV: &str = "PRIME_AGENT_CONTEXT_MANAGER";
/// The bundled skill (`skills/.features/ctx`).
pub const CTX_SKILL: &str = "ctx";

/// The context manager as a session feature.
#[derive(Default)]
pub struct ContextFeature {
    sessions: Mutex<HashMap<String, Arc<ContextSession>>>,
}

impl ContextFeature {
    /// The feature with no session yet.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    fn enabled(context: &SessionFeatureContext) -> bool {
        context.model.context_window > 0 && !switched_off(CONTEXT_MANAGER_ENV)
    }

    fn session(&self, context: &SessionFeatureContext) -> Arc<ContextSession> {
        Arc::clone(
            self.sessions
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .entry(context.session_id.clone())
                .or_insert_with(|| Arc::new(ContextSession::new(context))),
        )
    }

    fn existing(&self, session_id: &str) -> Option<Arc<ContextSession>> {
        self.sessions
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(session_id)
            .cloned()
    }
}

struct Hook(Arc<ContextSession>);

impl RequestContextHook for Hook {
    fn transform(
        &self,
        messages: Vec<AgentMessage>,
        model: &pa_agent::types::Model,
    ) -> FeatureFuture<anyhow::Result<Vec<AgentMessage>>> {
        let session = Arc::clone(&self.0);
        let target = (
            model.provider.clone(),
            model.id.clone(),
            usize::try_from(model.context_window).unwrap_or(usize::MAX),
        );
        Box::pin(async move {
            Ok(session.transform(
                messages,
                Some((target.0.as_str(), target.1.as_str(), target.2)),
            ))
        })
    }
}

impl SessionFeature for ContextFeature {
    fn name(&self) -> &'static str {
        "context"
    }

    /// A reply the provider refused as too long tells the session the real
    /// limit and how full the refused request was.
    fn on_message_end(&self, context: &Arc<SessionFeatureContext>, message: &AgentMessage) {
        if let AgentMessage::Standard(pa_agent::types::Message::Assistant(reply)) = message
            && let Some(session) = self.existing(&context.session_id)
        {
            session.observe_reply(reply);
        }
    }

    fn request_context_hook(
        &self,
        context: &Arc<SessionFeatureContext>,
    ) -> Option<Arc<dyn RequestContextHook>> {
        Self::enabled(context)
            .then(|| Arc::new(Hook(self.session(context))) as Arc<dyn RequestContextHook>)
    }

    fn register_host_handlers(
        &self,
        context: &SessionFeatureContext,
        handlers: &mut HostRequestHandlers,
    ) {
        if Self::enabled(context) {
            host::register(&self.session(context), handlers);
        }
    }

    fn bundled_skills(&self) -> Vec<&'static str> {
        vec![CTX_SKILL]
    }

    fn session_skill_visible(&self, context: &SessionFeatureContext, skill_name: &str) -> bool {
        skill_name != CTX_SKILL || Self::enabled(context)
    }

    fn after_tool_batch(
        &self,
        context: &Arc<SessionFeatureContext>,
        _batch: &ToolBatchObservation,
    ) -> FeatureFuture<Option<String>> {
        let text = self.existing(&context.session_id).and_then(|session| {
            let report = session.snapshot()?.report;
            session.update(|state| nudge::nudge(&report, &mut state.nudge))
        });
        Box::pin(async move { text })
    }

    fn after_compaction(
        &self,
        context: &Arc<SessionFeatureContext>,
        _compaction: &CompactionObservation,
        _summary: &str,
    ) {
        if let Some(session) = self.existing(&context.session_id) {
            session.update(crate::state::ContextState::clear_compartments);
        }
    }

    /// The folds, tags and queued drops follow the conversation to its new
    /// branch: what the abandoned turns left is dropped, not re-anchored.
    fn after_branch_change(&self, context: &Arc<SessionFeatureContext>, messages: &[AgentMessage]) {
        if !Self::enabled(context) {
            return;
        }
        let keys = crate::message::keys(messages);
        let present: HashSet<&str> = keys.iter().flatten().map(String::as_str).collect();
        self.session(context)
            .update(|state| state.retain_branch(&present));
    }

    fn on_session_end(&self, context: &Arc<SessionFeatureContext>, _reason: &str) {
        self.sessions
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(&context.session_id);
    }
}
