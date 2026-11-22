//! The session-feature lifecycle seam end to end: a stub feature installed
//! the way the composition root installs one observes a session's tool
//! calls, appends text to the result the model sees, hears the run end and
//! the agent's stop (but no stop when a queued steer ended the run), and is
//! flushed. Its own test binary, because installation is
//! process-global.

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use pa_agent::scripted::ScriptedProvider;
use pa_agent::types::{AgentMessage, Message, ToolResultContent};
use pa_core::features::{
    FeatureFuture,
    SessionFeature,
    SessionFeatureContext,
    ToolCallObservation,
    ToolResultObservation,
};
use pa_core::session_engine::PromptOptions;
use pa_core::session_engine::engine::{SessionEngineConfig, create_session};
use pa_core::session_engine::tool_bridge::bridge_tool;
use pa_core::{ExecutionMode, ToolDefinition, ToolExecutionResult};

#[derive(Debug, Clone, PartialEq)]
enum Seen {
    SessionStart {
        history: usize,
        artifact_dir: Option<std::path::PathBuf>,
    },
    MessageEnd(String),
    Before(ToolCallObservation),
    After(ToolResultObservation),
    AgentEnd {
        session_id: String,
        rlm_depth: u32,
    },
    AgentStop,
    Flush,
}

#[derive(Default)]
struct Stub {
    seen: Mutex<Vec<Seen>>,
}

impl SessionFeature for Stub {
    fn name(&self) -> &'static str {
        "stub"
    }

    fn on_session_start(&self, context: &Arc<SessionFeatureContext>, history: &[AgentMessage]) {
        self.seen.lock().unwrap().push(Seen::SessionStart {
            history: history.len(),
            artifact_dir: context.session_artifact_dir.clone(),
        });
    }

    fn on_message_end(&self, _context: &Arc<SessionFeatureContext>, message: &AgentMessage) {
        self.seen
            .lock()
            .unwrap()
            .push(Seen::MessageEnd(message.role().to_string()));
    }

    fn before_tool_call(
        &self,
        _context: &Arc<SessionFeatureContext>,
        call: &ToolCallObservation,
    ) -> FeatureFuture<()> {
        self.seen.lock().unwrap().push(Seen::Before(call.clone()));
        Box::pin(async {})
    }

    fn after_tool_call(
        &self,
        _context: &Arc<SessionFeatureContext>,
        result: &ToolResultObservation,
    ) -> FeatureFuture<Option<String>> {
        self.seen.lock().unwrap().push(Seen::After(result.clone()));
        Box::pin(async { Some("<stub>appended</stub>".to_string()) })
    }

    fn on_agent_end(&self, context: &Arc<SessionFeatureContext>) {
        self.seen.lock().unwrap().push(Seen::AgentEnd {
            session_id: context.session_id.clone(),
            rlm_depth: context.rlm_depth,
        });
    }

    fn on_agent_stop(&self, _context: &Arc<SessionFeatureContext>) {
        self.seen.lock().unwrap().push(Seen::AgentStop);
    }

    fn flush(&self, _deadline: Instant) {
        self.seen.lock().unwrap().push(Seen::Flush);
    }
}

fn echo_definition() -> ToolDefinition {
    ToolDefinition {
        name: "echo".to_string(),
        label: "Echo".to_string(),
        description: "Echoes its input".to_string(),
        prompt_snippet: String::new(),
        parameters: serde_json::json!({
            "type": "object",
            "properties": { "text": { "type": "string" } },
            "required": ["text"]
        }),
        execution_mode: Some(ExecutionMode::Sequential),
        prepare_arguments: None,
        execute: Arc::new(|_id, _params, _signal, _on_update| {
            Box::pin(async move {
                Ok(ToolExecutionResult {
                    host_facts: serde_json::json!({ "fact": 1 }),
                    details: Some(serde_json::json!({ "status": "ok" })),
                    ..ToolExecutionResult::text("echo: hi")
                })
            })
        }),
    }
}

#[expect(
    clippy::too_many_lines,
    reason = "one end-to-end scenario, asserted as a whole sequence"
)]
#[tokio::test]
async fn an_installed_feature_observes_tool_calls_and_run_ends() {
    let stub = Arc::new(Stub::default());
    assert!(pa_core::features::install(vec![
        Arc::clone(&stub) as Arc<dyn SessionFeature>
    ]));

    let model = pa_agent::types::Model {
        id: "m".into(),
        name: "m".into(),
        api: "test".into(),
        provider: "test".into(),
        base_url: "http://localhost".into(),
        reasoning: false,
        cost: pa_agent::types::UsageCost::default(),
        context_window: 1_000,
        max_tokens: 100,
        max_tokens_explicit: false,
    };
    let provider = Arc::new(ScriptedProvider::new(model.clone()));
    provider.push_tool_call_turn(
        None,
        vec![("call-1", "echo", serde_json::json!({ "text": "hi" }))],
    );
    provider.push_tool_call_turn(
        None,
        vec![("call-2", "echo", serde_json::json!({ "text": "again" }))],
    );
    provider.push_text_turn("all done");

    // The daemon's queued-steer probe: off for the first run.
    let steering = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let tmp = tempfile::tempdir().unwrap();
    let cwd = tmp.path().join("project");
    std::fs::create_dir_all(&cwd).unwrap();
    let engine = Box::pin(create_session(SessionEngineConfig {
        cwd,
        agent_dir: tmp.path().join("agent"),
        model: Some(model),
        stream_fn: Some(provider.stream_fn()),
        tools: vec![bridge_tool(echo_definition())],
        queued_steering_probe: Some({
            let steering = Arc::clone(&steering);
            Arc::new(move || steering.load(std::sync::atomic::Ordering::SeqCst))
        }),
        conversation_log_path: Some(tmp.path().join("sessions").join("project").join("s1.jsonl")),
        ..SessionEngineConfig::default()
    }))
    .await
    .unwrap();
    engine
        .prompt("run the echo tool twice", PromptOptions::default())
        .await
        .unwrap();
    engine.session.agent().wait_for_idle().await;
    let session_id = engine.session.session_id().await;
    pa_core::features::flush_installed(Duration::from_secs(1));

    let result = |id: &str, text: &str, earlier: usize| ToolResultObservation {
        tool_call_id: id.to_string(),
        tool_name: "echo".to_string(),
        args: serde_json::json!({ "text": text }),
        is_error: false,
        content: vec![ToolResultContent::text("echo: hi")],
        details: serde_json::json!({ "status": "ok" }),
        host_facts: serde_json::json!({ "fact": 1 }),
        earlier_results_of_tool: earlier,
    };
    let call = |id: &str, text: &str| ToolCallObservation {
        tool_call_id: id.to_string(),
        tool_name: "echo".to_string(),
        args: serde_json::json!({ "text": text }),
    };
    assert_eq!(
        *stub.seen.lock().unwrap(),
        vec![
            Seen::SessionStart {
                history: 0,
                artifact_dir: Some(
                    tmp.path()
                        .join("sessions")
                        .join("session-artifacts")
                        .join("s1")
                ),
            },
            // The prompt, then the hidden session context row and a custom
            // (non-LLM) row the engine adds after it.
            Seen::MessageEnd("user".to_string()),
            Seen::MessageEnd("custom".to_string()),
            Seen::MessageEnd("custom".to_string()),
            Seen::MessageEnd("assistant".to_string()),
            Seen::Before(call("call-1", "hi")),
            Seen::After(result("call-1", "hi", 0)),
            Seen::MessageEnd("toolResult".to_string()),
            Seen::MessageEnd("assistant".to_string()),
            Seen::Before(call("call-2", "again")),
            Seen::After(result("call-2", "again", 1)),
            Seen::MessageEnd("toolResult".to_string()),
            Seen::MessageEnd("assistant".to_string()),
            Seen::AgentEnd {
                session_id: session_id.clone(),
                rlm_depth: 0
            },
            Seen::AgentStop,
            Seen::Flush,
        ]
    );

    // A queued steer ends the next run at its first boundary: the run ends,
    // the agent does not stop (it goes on with the steer).
    stub.seen.lock().unwrap().clear();
    provider.push_tool_call_turn(
        None,
        vec![("call-3", "echo", serde_json::json!({ "text": "steered" }))],
    );
    steering.store(true, std::sync::atomic::Ordering::SeqCst);
    engine
        .prompt("echo once more", PromptOptions::default())
        .await
        .unwrap();
    engine.session.agent().wait_for_idle().await;
    let seen = stub.seen.lock().unwrap().clone();
    assert_eq!(
        seen.last(),
        Some(&Seen::AgentEnd {
            session_id,
            rlm_depth: 0
        })
    );
    assert!(!seen.contains(&Seen::AgentStop), "{seen:?}");

    let state = engine.session.agent().state().await;
    let first_result = state
        .messages
        .iter()
        .find_map(|message| match message {
            AgentMessage::Standard(Message::ToolResult(result)) => Some(result.content.clone()),
            _ => None,
        })
        .expect("a tool result");
    assert_eq!(
        first_result,
        vec![
            ToolResultContent::text("echo: hi"),
            ToolResultContent::text("<stub>appended</stub>"),
        ]
    );
}
