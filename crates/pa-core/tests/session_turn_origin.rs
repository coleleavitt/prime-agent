//! The turn-origin seam end to end: an installed feature reads what put
//! the session's current run in motion while the run calls a tool. A
//! prompt the embedding marks typed reads `Typed`, a prompt without a mark
//! `Program`, a scheduled fire's row `Scheduled`, and a monitor notice
//! folded into a typed turn moves the rest of that turn to `Notice`. Its own
//! test binary, because installation is process-global.

use std::sync::{Arc, Mutex, OnceLock};

use pa_agent::scripted::ScriptedProvider;
use pa_core::features::{
    FeatureFuture,
    FeatureVerdict,
    SessionFeature,
    SessionFeatureContext,
    ToolCallObservation,
    TurnOrigin,
};
use pa_core::session_engine::PromptOptions;
use pa_core::session_engine::engine::{SessionEngineConfig, create_session};
use pa_core::session_engine::steering_fold::{FoldedSteer, SteeringFold};
use pa_core::session_engine::tool_bridge::bridge_tool;
use pa_core::{ExecutionMode, ToolDefinition, ToolExecutionResult};
use serde_json::json;

/// Records the session's turn origin at every tool call.
#[derive(Default)]
struct OriginProbe {
    seen: Mutex<Vec<Option<TurnOrigin>>>,
}

impl SessionFeature for OriginProbe {
    fn name(&self) -> &'static str {
        "origin-probe"
    }

    fn review_tool_call(
        &self,
        context: &Arc<SessionFeatureContext>,
        _call: &ToolCallObservation,
    ) -> FeatureFuture<FeatureVerdict> {
        self.seen
            .lock()
            .unwrap()
            .push(pa_core::features::session_turn_origin(&context.session_id));
        Box::pin(async { FeatureVerdict::Allow })
    }
}

fn probe() -> &'static Arc<OriginProbe> {
    static PROBE: OnceLock<Arc<OriginProbe>> = OnceLock::new();
    PROBE.get_or_init(|| {
        let probe = Arc::new(OriginProbe::default());
        assert!(pa_core::features::install(vec![
            Arc::clone(&probe) as Arc<dyn SessionFeature>
        ]));
        probe
    })
}

fn model() -> pa_agent::types::Model {
    pa_agent::types::Model {
        id: "m".into(),
        name: "m".into(),
        api: "test".into(),
        provider: "test".into(),
        base_url: "http://localhost".into(),
        reasoning: false,
        cost: pa_agent::types::UsageCost::default(),
        context_window: 100_000,
        max_tokens: 100,
        max_tokens_explicit: false,
    }
}

fn echo_tool() -> ToolDefinition {
    ToolDefinition {
        name: "echo".to_string(),
        label: "Echo".to_string(),
        description: "echo".to_string(),
        prompt_snippet: String::new(),
        parameters: json!({ "type": "object", "properties": {} }),
        execution_mode: Some(ExecutionMode::Sequential),
        prepare_arguments: None,
        execute: Arc::new(|_id, _params, _signal, _on_update| {
            Box::pin(async { Ok(ToolExecutionResult::text("echoed")) })
        }),
    }
}

fn custom_row(custom_type: &str, text: &str) -> pa_types::session::CustomMessage {
    pa_types::session::CustomMessage {
        custom_type: custom_type.to_string(),
        content: pa_types::ai::UserContent::Text(text.to_string()),
        display: true,
        details: None,
        timestamp: 1,
        rest: serde_json::Map::default(),
    }
}

/// One monitor notice waiting at the first boundary once armed.
#[derive(Default)]
struct MonitorNotice {
    armed: Mutex<bool>,
}

impl SteeringFold for MonitorNotice {
    fn take(&self) -> Vec<FoldedSteer> {
        let mut armed = self.armed.lock().unwrap();
        if !std::mem::take(&mut *armed) {
            return Vec::new();
        }
        let row = custom_row(
            pa_core::session_engine::messages::MONITOR_EVENT_CUSTOM_TYPE,
            "[monitor] check went red",
        );
        vec![FoldedSteer {
            text: "[monitor] check went red".to_string(),
            ticket: 0,
            custom: Some(
                serde_json::to_value(pa_types::session::AgentMessage::Custom(row)).unwrap(),
            ),
            admitted: None,
        }]
    }

    fn settled(&self, _steer: FoldedSteer, outcome: Result<(), String>) {
        assert_eq!(outcome, Ok(()));
    }
}

#[tokio::test]
async fn features_read_what_put_the_run_in_motion() {
    let probe = probe();
    let model = model();
    let provider = Arc::new(ScriptedProvider::new(model.clone()));
    let tmp = tempfile::tempdir().unwrap();
    let cwd = tmp.path().join("project");
    std::fs::create_dir_all(&cwd).unwrap();
    let notice = Arc::new(MonitorNotice::default());
    let engine = Box::pin(create_session(SessionEngineConfig {
        cwd,
        agent_dir: tmp.path().join("agent"),
        model: Some(model),
        stream_fn: Some(provider.stream_fn()),
        tools: vec![bridge_tool(echo_tool())],
        steering_fold: Some(Arc::clone(&notice) as Arc<_>),
        ..SessionEngineConfig::default()
    }))
    .await
    .unwrap();
    let call = || vec![("call", "echo", json!({}))];

    // A typed line: one tool call, then the answer.
    provider.push_tool_call_turn(None, call());
    provider.push_text_turn("done");
    engine
        .prompt(
            "typed",
            PromptOptions {
                origin: Some(TurnOrigin::Typed),
                ..PromptOptions::default()
            },
        )
        .await
        .unwrap();
    engine.session.agent().wait_for_idle().await;

    // A program's prompt (no mark).
    provider.push_tool_call_turn(None, call());
    provider.push_text_turn("done");
    engine
        .prompt("from a program", PromptOptions::default())
        .await
        .unwrap();
    engine.session.agent().wait_for_idle().await;

    // A scheduled wake-up's row.
    provider.push_tool_call_turn(None, call());
    provider.push_text_turn("done");
    engine
        .session
        .prompt_injected_message(&custom_row(
            pa_core::cron::tasks::SCHEDULED_TASK_FIRE_CUSTOM_TYPE,
            "/steward --tend 12",
        ))
        .await
        .unwrap();
    engine.session.agent().wait_for_idle().await;

    // A typed turn a monitor notice folds into after its first tool batch.
    *notice.armed.lock().unwrap() = true;
    provider.push_tool_call_turn(None, call());
    provider.push_tool_call_turn(None, call());
    provider.push_text_turn("done");
    engine
        .prompt(
            "typed again",
            PromptOptions {
                origin: Some(TurnOrigin::Typed),
                ..PromptOptions::default()
            },
        )
        .await
        .unwrap();
    engine.session.agent().wait_for_idle().await;

    assert_eq!(
        *probe.seen.lock().unwrap(),
        vec![
            Some(TurnOrigin::Typed),
            Some(TurnOrigin::Program),
            Some(TurnOrigin::Scheduled),
            Some(TurnOrigin::Typed),
            Some(TurnOrigin::Notice),
        ]
    );
}
