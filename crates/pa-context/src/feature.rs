//! The session feature: the request-context hook, the `ctx.*` requests and
//! skill, the reduce nudge after tool batches, and the reset of folded
//! history after a native compaction. RLM children run magic-context's
//! subagent mode: everything but the historian and its folded history.

use std::collections::HashMap;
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

    fn on_session_end(&self, context: &Arc<SessionFeatureContext>, _reason: &str) {
        self.sessions
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(&context.session_id);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::message::tests::{tool_result, user};

    fn context(
        rlm_depth: u32,
        artifacts: Option<std::path::PathBuf>,
    ) -> Arc<SessionFeatureContext> {
        // The artifacts dir is also the agent dir, so the memory database a
        // session opens stays inside the tempdir.
        let agent_dir = artifacts
            .clone()
            .unwrap_or_else(|| std::path::PathBuf::from("/nonexistent-agent"));
        Arc::new(SessionFeatureContext {
            agent_dir,
            cwd: std::path::PathBuf::from("/nonexistent-cwd"),
            session_id: "s1".to_string(),
            python_skill_import_names: Vec::new(),
            model: serde_json::from_value(serde_json::json!({
                "id": "m1", "name": "M1", "api": "test", "provider": "p1",
                "baseUrl": "http://localhost", "reasoning": false,
                "cost": { "input": 0, "output": 0, "cacheRead": 0, "cacheWrite": 0 },
                "contextWindow": 200_000, "maxTokens": 100
            }))
            .unwrap(),
            telemetry: None,
            rlm_depth,
            session_artifact_dir: artifacts,
            daemonless: true,
        })
    }

    /// A child gets tags, drops and the `ctx` skill, but no historian.
    #[tokio::test]
    async fn children_run_the_subagent_mode() {
        let child = context(1, None);
        let feature = ContextFeature::new();
        let hook = feature.request_context_hook(&child).unwrap();
        assert!(feature.session_skill_visible(&child, CTX_SKILL));
        assert!(!feature.session(&child).has_historian());
        let messages = vec![user("task", 0), tool_result("c0", "out", 1)];
        let sent = hook.transform(messages, &child.model).await.unwrap();
        assert_eq!(crate::message::text(&sent[1]), "§2§ out");
    }

    /// The hook tags the request, a `ctx.reduce` queued through the
    /// registered handler lands after `ctx.flush`, and the state survives a
    /// new process (resume) byte for byte.
    #[tokio::test]
    async fn the_hook_handlers_and_resume_agree() {
        let artifacts = tempfile::tempdir().unwrap();
        let ctx = context(0, Some(artifacts.path().to_path_buf()));
        let feature = ContextFeature::new();
        let hook = feature.request_context_hook(&ctx).unwrap();
        let mut handlers = HostRequestHandlers::new();
        feature.register_host_handlers(&ctx, &mut handlers);
        let messages: Vec<AgentMessage> = (0..6)
            .flat_map(|turn: i64| {
                [
                    user(&format!("task {turn}"), turn * 10),
                    // The first output is large enough (most of this small
                    // context) that flushing its drop pays for a warm cache.
                    tool_result(
                        &format!("c{turn}"),
                        &if turn == 0 {
                            format!("out {turn} {}", "x".repeat(4_000))
                        } else {
                            format!("out {turn}")
                        },
                        turn * 10 + 1,
                    ),
                ]
            })
            .collect();
        let first = hook.transform(messages.clone(), &ctx.model).await.unwrap();
        assert!(crate::message::text(&first[1]).starts_with("§2§ out 0 x"));

        let call = |request: &'static str, data: serde_json::Value| {
            let handler = handlers.get(request).unwrap().clone();
            async move {
                handler(pa_core::kernel::shared::HostRequestPayload { data })
                    .await
                    .unwrap()
            }
        };
        let reply = call(host::REDUCE_REQUEST, serde_json::json!({"tags": "2"})).await;
        assert_eq!(reply["queued"], serde_json::json!([2]));
        call(host::FLUSH_REQUEST, serde_json::json!({})).await;
        let second = hook.transform(messages.clone(), &ctx.model).await.unwrap();
        assert_eq!(crate::message::text(&second[1]), "[dropped §2§]");

        let resumed = ContextFeature::new();
        let resumed_hook = resumed.request_context_hook(&ctx).unwrap();
        let third = resumed_hook.transform(messages, &ctx.model).await.unwrap();
        assert_eq!(third, second, "a resumed session renders the same bytes");
    }
}
