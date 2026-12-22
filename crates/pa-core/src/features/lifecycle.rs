//! The lifecycle seams' plumbing: the installed features' answers at the
//! agent's stop, after a tool batch, around a compaction, after a branch
//! change, and at the session's end, each composed in installation order.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use super::isolate::isolate_hook;
use super::{
    AgentStopObservation,
    CompactionObservation,
    SessionFeature,
    SessionFeatureContext,
    ToolBatchObservation,
};

/// Non-empty texts, joined in order; `None` when there are none.
fn joined(texts: Vec<Option<String>>) -> Option<String> {
    let texts: Vec<String> = texts
        .into_iter()
        .flatten()
        .filter(|text| !text.trim().is_empty())
        .collect();
    (!texts.is_empty()).then(|| texts.join("\n\n"))
}

/// Every feature's [`SessionFeature::before_agent_stop`] answer: the
/// continuation texts joined in installation order, `None` to let the agent
/// stop.
pub(crate) async fn review_agent_stop(
    features: &[Arc<dyn SessionFeature>],
    context: &Arc<SessionFeatureContext>,
    stop: &AgentStopObservation,
) -> Option<String> {
    joined(
        futures::future::join_all(features.iter().map(|feature| {
            isolate_hook(
                "before_agent_stop",
                feature.before_agent_stop(context, stop),
            )
        }))
        .await,
    )
}

/// Every feature's [`SessionFeature::after_tool_batch`] context, joined in
/// installation order.
pub(crate) async fn review_tool_batch(
    features: &[Arc<dyn SessionFeature>],
    context: &Arc<SessionFeatureContext>,
    batch: &ToolBatchObservation,
) -> Option<String> {
    joined(
        futures::future::join_all(features.iter().map(|feature| {
            isolate_hook("after_tool_batch", feature.after_tool_batch(context, batch))
        }))
        .await,
    )
}

/// The compaction's summary instructions: the user's own, then every
/// feature's [`SessionFeature::before_compaction`] addition.
pub(crate) async fn compaction_instructions(
    features: &[Arc<dyn SessionFeature>],
    context: &Arc<SessionFeatureContext>,
    compaction: &CompactionObservation,
) -> Option<String> {
    let added = joined(
        futures::future::join_all(features.iter().map(|feature| {
            isolate_hook(
                "before_compaction",
                feature.before_compaction(context, compaction),
            )
        }))
        .await,
    );
    joined(vec![compaction.custom_instructions.clone(), added])
}

/// Tell every feature a compaction committed with `summary`.
pub(crate) fn observe_compaction(
    features: &[Arc<dyn SessionFeature>],
    context: &Arc<SessionFeatureContext>,
    compaction: &CompactionObservation,
    summary: &str,
) {
    for feature in features {
        feature.after_compaction(context, compaction, summary);
    }
}

/// Tell every feature the conversation moved to the branch whose live
/// context is `messages`.
pub(crate) fn observe_branch_change(
    features: &[Arc<dyn SessionFeature>],
    context: &Arc<SessionFeatureContext>,
    messages: &[pa_agent::types::AgentMessage],
) {
    for feature in features {
        feature.after_branch_change(context, messages);
    }
}

/// The session engine's end-of-session notice: tells the features once,
/// when the host ends the session or the engine drops, whichever is first.
pub(crate) struct SessionEndNotice {
    features: Vec<Arc<dyn SessionFeature>>,
    context: Arc<SessionFeatureContext>,
    fired: AtomicBool,
}

impl SessionEndNotice {
    pub(crate) fn new(
        features: &[Arc<dyn SessionFeature>],
        context: &Arc<SessionFeatureContext>,
    ) -> Self {
        Self {
            features: features.to_vec(),
            context: Arc::clone(context),
            fired: AtomicBool::new(false),
        }
    }

    /// Tell every feature the session ended with `reason`; later calls do
    /// nothing.
    pub(crate) fn fire(&self, reason: &str) {
        if self.fired.swap(true, Ordering::SeqCst) {
            return;
        }
        crate::session_engine::auto_refine_trigger::take_observer_refine_signal(
            &self.context.session_id,
        );
        for feature in &self.features {
            feature.on_session_end(&self.context, reason);
        }
    }
}

impl Drop for SessionEndNotice {
    fn drop(&mut self) {
        self.fire("other");
    }
}
