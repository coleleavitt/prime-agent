//! The rule store's two learning paths across the feature crates pa-cli
//! composes: a captured user correction reaches the refiner and becomes a
//! draft user rule (pa-retrieval -> pa-core refinement -> pa-rules), and the
//! scaffold detector runs after a cell's write under the built-in rule's
//! lifecycle (pa-guards -> pa-core checks policy -> pa-rules).
#![cfg(all(feature = "retrieval", feature = "rules", feature = "guards"))]

use std::path::Path;
use std::sync::{Arc, Mutex};

use pa_agent::agent::{Agent, AgentOptions};
use pa_core::features::{SessionFeature, SessionFeatureContext, ToolResultObservation};
use pa_core::session::manager::SessionManager;
use pa_core::session_engine::refine::{
    RefineOptions,
    RefinementSource,
    RefinementTranscript,
    execute_refinement,
};
use pa_types::ai::{AssistantContentBlock, AssistantMessage, Model, StopReason, TextContent};
use serde_json::{Value, json};

fn model() -> Model {
    serde_json::from_value(json!({
        "id": "m1", "name": "M1", "api": "test", "provider": "p1",
        "baseUrl": "http://localhost", "reasoning": false, "input": ["text"],
        "cost": { "input": 0, "output": 0, "cacheRead": 0, "cacheWrite": 0 },
        "contextWindow": 100_000, "maxTokens": 8000
    }))
    .expect("model")
}

fn reply(text: &str) -> AssistantMessage {
    AssistantMessage {
        content: vec![AssistantContentBlock::Text(TextContent {
            text: text.to_string(),
            text_signature: None,
            rest: serde_json::Map::default(),
        })],
        api: "test".to_string(),
        provider: "p1".to_string(),
        model: "m1".to_string(),
        response_model: None,
        response_id: None,
        diagnostics: None,
        usage: pa_types::ai::Usage::default(),
        stop_reason: StopReason::Stop,
        stop_reason_raw: None,
        error_message: None,
        timestamp: 0,
        rest: serde_json::Map::default(),
        discarded_usage: None,
    }
}

fn row(role: &str, content: &Value, at: &str) -> String {
    json!({"type": "message", "timestamp": at, "message": {"role": role, "content": content}})
        .to_string()
}

fn cell(code: &str, at: &str) -> String {
    row(
        "assistant",
        &json!([{"type": "toolCall", "id": "t", "name": "python_repl", "arguments": {"code": code}}]),
        at,
    )
}

fn user(text: &str, at: &str) -> String {
    row("user", &json!([{"type": "text", "text": text}]), at)
}

const CORRECTED: &str = "import os\nos.system('ls crates')";
const FIX: &str = "await bash('ls crates')";

/// The rule the fake refiner proposes from the correction it was shown.
fn proposed_rule(id: &str) -> String {
    format!(
        "id: {id}\nscope: cell\naction: refuse\nmessage: use bash() instead of os.system\nmatch:\n  query: '((call function: (attribute object: (identifier) @o attribute: (identifier) @a)) @c (#eq? @o \"os\") (#eq? @a \"system\"))'\n  at: c\nbad: [{bad}]\ngood: [{good}]\n",
        bad = serde_json::to_string(CORRECTED).expect("json"),
        good = serde_json::to_string(FIX).expect("json"),
    )
}

/// A transcript in `agent_dir` in which the user corrects a cell in `cwd`,
/// and the agent's fix.
fn write_corrected_transcript(cwd: &Path, agent_dir: &Path) {
    let transcript = [
        json!({"type": "session", "id": "s1", "cwd": cwd.display().to_string()}).to_string(),
        user("list the crates", "2026-11-20T10:00:00.000Z"),
        cell(CORRECTED, "2026-11-20T10:00:01.000Z"),
        user(
            "no don't shell out with os.system, use bash()",
            "2026-11-20T10:00:02.000Z",
        ),
        cell(FIX, "2026-11-20T10:00:03.000Z"),
    ];
    let sessions = agent_dir.join("sessions");
    std::fs::create_dir_all(&sessions).expect("mkdir");
    std::fs::write(
        sessions.join("s1.jsonl"),
        format!("{}\n", transcript.join("\n")),
    )
    .expect("write");
}

/// The refiner's prompt holds the captured correction, every part of it.
fn assert_prompt_carries_the_correction(prompt: &str) {
    assert!(prompt.contains("<captured_corrections>"), "{prompt}");
    assert!(
        prompt.contains(&format!("<corrected>\n{CORRECTED}\n</corrected>")),
        "{prompt}"
    );
    assert!(
        prompt.contains("<said>\nno don't shell out with os.system, use bash()\n</said>"),
        "{prompt}"
    );
    assert!(
        prompt.contains(&format!("<fix>\n{FIX}\n</fix>")),
        "{prompt}"
    );
    assert!(prompt.contains("kind `rule`"), "{prompt}");
}

#[tokio::test]
async fn a_user_correction_becomes_a_draft_user_rule_through_refinement() {
    pa_cli::features::install_feature_registries();
    let dir = tempfile::tempdir().expect("tempdir");
    let cwd = dir.path().join("repo");
    let agent_dir = dir.path().join("agent");
    std::fs::create_dir_all(&cwd).expect("mkdir");
    write_corrected_transcript(&cwd, &agent_dir);
    // The retrieval tick's feed captures it (no refinement runs here).
    assert_eq!(pa_retrieval::feed_refinement(&agent_dir).expect("fed"), 1);

    // The next refinement in that workspace receives it.
    let session_dir = dir.path().join("session");
    std::fs::create_dir_all(&session_dir).expect("mkdir");
    let mut manager = SessionManager::in_memory(&cwd);
    manager.materialize_session_file(Some(session_dir));
    let session = tokio::sync::Mutex::new(manager);
    let agent = Arc::new(Agent::new(AgentOptions::default()));
    let prompts: Arc<Mutex<Vec<String>>> = Arc::default();
    let sink = Arc::clone(&prompts);
    let proposal = json!({
        "summary": "learned a rule from a correction",
        "rationale": "the user corrected os.system to bash()",
        "edits": [
            {"action": "create", "kind": "rule", "id": "no-os-system-learned", "title": "no-os-system-learned",
             "content": proposed_rule("no-os-system-learned"), "reason": "mechanical correction"},
            // Refused by the deterministic gate: its own example fails.
            {"action": "create", "kind": "rule", "id": "broken", "title": "broken",
             "content": proposed_rule("broken").replace("os.system('ls crates')", "print(1)"), "reason": "x"}
        ]
    })
    .to_string();
    let result = execute_refinement(
        &session,
        &agent,
        RefinementTranscript {
            messages: &[],
            refinement_history: &[],
        },
        &agent_dir.join("harness"),
        &model(),
        &RefineOptions {
            global: true,
            ..RefineOptions::default()
        },
        RefinementSource::Auto,
        Box::new(move |_model, _system, prompt| {
            sink.lock().expect("lock").push(prompt);
            let proposal = proposal.clone();
            Box::pin(async move { Ok(reply(&proposal)) })
        }),
        Some(&agent_dir),
    )
    .await
    .expect("refined");
    let prompts = prompts.lock().expect("lock").clone();
    assert_eq!(prompts.len(), 1);
    assert_prompt_carries_the_correction(&prompts[0]);

    // Stored as a draft user rule; the broken one was dropped and recorded.
    let stored = std::fs::read_to_string(agent_dir.join("rules/no-os-system-learned.yaml"))
        .expect("stored rule");
    assert!(stored.contains("state: draft"), "{stored}");
    assert!(stored.contains("source: refinement"), "{stored}");
    assert!(!agent_dir.join("rules/broken.yaml").exists());
    let extension = serde_json::to_value(&result).expect("result");
    let records = extension
        .pointer("/extensionEdits")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    assert!(
        records
            .iter()
            .any(|record| record["id"] == "broken" && record["applied"] == false),
        "{extension}"
    );
    assert!(
        records
            .iter()
            .any(|record| record["id"] == "no-os-system-learned" && record["applied"] == true),
        "{extension}"
    );
    // Consumed: the next refinement does not see it again.
    assert!(
        pa_core::refinement::corrections::pending_corrections(&agent_dir.join("harness"), &cwd, 5)
            .is_empty()
    );
}

fn context(cwd: &Path, agent_dir: &Path) -> Arc<SessionFeatureContext> {
    Arc::new(SessionFeatureContext {
        agent_dir: agent_dir.to_path_buf(),
        cwd: cwd.to_path_buf(),
        session_id: "s-scaffold".to_string(),
        python_skill_import_names: Vec::new(),
        model: serde_json::from_value(serde_json::to_value(model()).expect("json")).expect("model"),
        telemetry: None,
        rlm_depth: 0,
        session_artifact_dir: None,
        daemonless: false,
    })
}

fn wrote(path: &Path) -> ToolResultObservation {
    ToolResultObservation {
        tool_call_id: "c1".to_string(),
        tool_name: "python_repl".to_string(),
        args: json!({"code": "edit(...)"}),
        is_error: false,
        content: Vec::new(),
        details: Value::Null,
        host_facts: json!({"fileWrites": [path.display().to_string()]}),
        earlier_results_of_tool: 0,
    }
}

#[tokio::test]
async fn the_scaffold_detector_reminds_after_a_write_under_its_rules_lifecycle() {
    pa_cli::features::install_feature_registries();
    let rules = Arc::new(pa_rules::RulesFeature::with_trust(Arc::new(
        |_: &Path, _: &Path| true,
    )));
    pa_core::features::checks::set_check_policy(Arc::clone(&rules) as _);
    let guards = pa_guards::GuardsFeature::new();
    let dir = tempfile::tempdir().expect("tempdir");
    let cwd = dir.path().join("repo");
    let agent_dir = dir.path().join("agent");
    let file = cwd.join("src/lib.rs");
    std::fs::create_dir_all(file.parent().expect("parent")).expect("mkdir");
    let context = context(&cwd, &agent_dir);

    // A write that adds a stub earns the reminder.
    std::fs::write(&file, "pub fn total() -> u32 {\n    todo!()\n}\n").expect("write");
    let note = guards
        .after_tool_call(&context, &wrote(&file))
        .await
        .expect("reminder");
    assert!(note.contains("Scaffold detector"), "{note}");
    assert!(
        note.contains("src/lib.rs:2 unimplemented (critical): todo!("),
        "{note}"
    );

    // An override with a reason on the line above silences it.
    std::fs::write(
        &file,
        "pub fn total() -> u32 {\n    // pa: allow-rule pa-guards-scaffold -- the trait demands it, unreachable\n    todo!()\n}\n",
    )
    .expect("write");
    let note = guards.after_tool_call(&context, &wrote(&file)).await;
    assert!(
        note.as_deref()
            .is_none_or(|note| !note.contains("Scaffold detector")),
        "{note:?}"
    );

    // Retired by the user, the rule never runs.
    let mut out = Vec::new();
    let mut err = Vec::new();
    let code = pa_rules::cli::run(
        &[
            "retire".to_string(),
            "pa-guards-scaffold".to_string(),
            "--reason".to_string(),
            "too noisy here".to_string(),
        ],
        &cwd,
        &agent_dir,
        &mut out,
        &mut err,
    );
    assert_eq!(code, 0, "{}", String::from_utf8_lossy(&err));
    std::fs::write(&file, "pub fn total() -> u32 {\n    todo!()\n}\n").expect("write");
    let note = guards.after_tool_call(&context, &wrote(&file)).await;
    assert!(
        note.as_deref()
            .is_none_or(|note| !note.contains("Scaffold detector")),
        "{note:?}"
    );
    // The two acting decisions were counted, the override too.
    let stats: Value =
        serde_json::from_slice(&std::fs::read(agent_dir.join("rules/stats.json")).expect("stats"))
            .expect("json");
    assert_eq!(stats["rules"]["pa-guards-scaffold"]["hits"], 1, "{stats}");
    assert_eq!(
        stats["rules"]["pa-guards-scaffold"]["overrides"], 1,
        "{stats}"
    );
}
