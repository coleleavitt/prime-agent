use std::collections::BTreeMap;
use std::sync::Arc;

use pa_agent::agent::{Agent, AgentOptions};
use pa_types::ai::{AssistantContentBlock, AssistantMessage, Model, StopReason, TextContent};
use tempfile::TempDir;

use super::*;
use crate::refinement::executor::RefinerFn;
use crate::refinement::gate::{GateAdmission, RefinementGateRequest, RefinementGating};

#[test]
fn run_recurrence_probe_reads_the_failures_extension_and_reports_hits() {
    use crate::refinement::{HarnessEntry, HarnessScope, HarnessState, RefinementKind};
    let entry = HarnessEntry {
        id: "e1".to_string(),
        kind: RefinementKind::Memory,
        title: "N".to_string(),
        content: "C".to_string(),
        path: "general".to_string(),
        scope: Some(HarnessScope::Local),
        reference: serde_json::Map::new(),
        arguments: serde_json::Map::new(),
        metadata: serde_json::Map::new(),
        source: "refine".to_string(),
        created_at: "2026-11-04T00:00:00Z".to_string(),
        updated_at: "2026-11-04T00:00:00Z".to_string(),
        version: 1,
        targets_fingerprints: vec!["fp-a".to_string()],
        lane: crate::refinement::RefinementLane::Lesson,
        extensions: serde_json::Map::new(),
    };
    let mut entries: BTreeMap<RefinementKind, BTreeMap<String, HarnessEntry>> = BTreeMap::new();
    entries
        .entry(RefinementKind::Memory)
        .or_default()
        .insert(entry.id.clone(), entry);
    let mut extensions = serde_json::Map::new();
    extensions.insert(
        "failures".to_string(),
        serde_json::json!({
            "schema": 1,
            "failures": {
                "fp-a": {
                    "lastSeenAt": "2026-11-05T00:00:00Z",
                    "count": 3,
                },
                "fp-unused": {
                    "lastSeenAt": "2026-11-05T00:00:00Z",
                    "count": 1,
                },
            },
            "lastScannedEntryIndex": 0,
        }),
    );
    let state = HarnessState {
        schema: 1,
        entries,
        refinements: Vec::new(),
        extensions,
    };
    let hits = run_recurrence_probe(&state);
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].entry_id, "e1");
    assert_eq!(hits[0].fingerprint_id, "fp-a");
    assert_eq!(hits[0].total_count, 3);
}

/// Gap 2 regression: `stage_pending_reverts` appends plans
/// deduplicating by `refinement_result_id`, and `drain_pending_reverts`
/// consumes them and clears the extension so a crash mid-apply does
/// not re-apply the same reverts.
#[test]
fn stage_then_drain_pending_reverts_dedupes_and_clears() {
    use crate::refinement::HarnessState;
    use crate::refinement::recurrence::{RecurrenceHit, RecurrenceRevertPlan};
    let mut state = HarnessState {
        schema: 1,
        entries: BTreeMap::new(),
        refinements: Vec::new(),
        extensions: serde_json::Map::new(),
    };
    let hit = RecurrenceHit {
        entry_id: "e1".into(),
        entry_kind: crate::refinement::RefinementKind::Memory,
        entry_updated_at: "2026-11-04T00:00:00Z".into(),
        fingerprint_id: "fp-a".into(),
        last_seen_at: "2026-11-05T00:00:00Z".into(),
        total_count: 3,
    };
    let plan = RecurrenceRevertPlan {
        refinement_result_id: "r1".into(),
        proposal: crate::refinement::planner::RefinementProposal {
            summary: "s".into(),
            rationale: "rat".into(),
            expected_outcome: "e".into(),
            edits: Vec::new(),
        },
        motivating_hits: vec![hit],
    };
    stage_pending_reverts(&mut state, std::slice::from_ref(&plan));
    // Restaging the same plan twice must not duplicate.
    stage_pending_reverts(&mut state, &[plan]);
    let ids = drain_pending_reverts(&mut state);
    assert_eq!(ids, vec!["r1".to_string()]);
    assert!(
        state.extensions.get(PENDING_REVERTS_KEY).is_none(),
        "drain clears the extension",
    );
    // A second drain is an empty no-op (fail-closed).
    assert!(drain_pending_reverts(&mut state).is_empty());
}

#[test]
fn run_recurrence_probe_returns_empty_when_the_failures_key_is_absent() {
    use crate::refinement::HarnessState;
    let state = HarnessState {
        schema: 1,
        entries: BTreeMap::new(),
        refinements: Vec::new(),
        extensions: serde_json::Map::new(),
    };
    assert!(run_recurrence_probe(&state).is_empty());
}

fn text_assistant(text: &str) -> AssistantMessage {
    AssistantMessage {
        content: vec![AssistantContentBlock::Text(TextContent {
            text: text.to_string(),
            text_signature: None,
            rest: serde_json::Map::default(),
        })],
        api: "openai-completions".to_string(),
        provider: "test".to_string(),
        model: "m".to_string(),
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

fn seam(text: &str) -> RefinerFn {
    let text = text.to_string();
    Box::new(move |_model, _system, _prompt| {
        let text = text;
        Box::pin(async move { Ok(text_assistant(&text)) })
    })
}

/// A refiner seam that rewrites the factory settings file mid-request
/// (the `/factory` flip during the model request), then returns the
/// plan authored under the pre-flip value.
fn flip_seam(settings: &Path, flipped: &'static str, reply: &'static str) -> RefinerFn {
    let settings = settings.to_path_buf();
    Box::new(move |_model, _system, _prompt| {
        std::fs::write(&settings, flipped).unwrap();
        Box::pin(async move { Ok(text_assistant(reply)) })
    })
}

fn test_model() -> Model {
    Model {
        id: "test".to_string(),
        name: "test".to_string(),
        api: "openai-completions".to_string(),
        provider: "test".to_string(),
        base_url: "https://example.invalid".to_string(),
        reasoning: false,
        thinking_level_map: None,
        input: vec![],
        cost: pa_types::ai::ModelCost {
            input: 0.0.into(),
            output: 0.0.into(),
            cache_read: 0.0.into(),
            cache_write: 0.0.into(),
        },
        context_window: 100_000,
        max_tokens: 8_000,
        max_tokens_explicit: false,
        featured: None,
        serving: None,
        headers: None,
        compat: None,
    }
}

fn persisted_session(dir: &TempDir) -> SessionManager {
    let session_dir = dir.path().join("session");
    std::fs::create_dir_all(&session_dir).unwrap();
    let mut session = SessionManager::in_memory(dir.path());
    session.materialize_session_file(Some(session_dir));
    session
}

fn user_message(text: &str) -> AgentMessage {
    AgentMessage::User(UserMessage {
        content: UserContent::Text(text.to_string()),
        timestamp: 0,
        rest: serde_json::Map::default(),
    })
}

#[tokio::test]
async fn disabling_refinements_blocks_planning_and_discards_in_flight_results() {
    let dir = TempDir::new().unwrap();
    let mut manager = persisted_session(&dir);
    manager
        .append_message(user_message("remember this"))
        .unwrap();
    let session = tokio::sync::Mutex::new(manager);
    let agent = Arc::new(Agent::new(AgentOptions::default()));
    let global_dir = dir.path().join("harness");
    let agent_dir = dir.path().join("agent");
    std::fs::create_dir_all(&agent_dir).unwrap();
    let settings = agent_dir.join("settings.json");
    std::fs::write(&settings, r#"{"harnessRefinements":false}"#).unwrap();
    let entries_before = session.lock().await.retained_entries().to_vec();
    let error = execute_refinement(
        &session,
        &agent,
        RefinementTranscript {
            messages: &[],
            refinement_history: &[],
        },
        &global_dir,
        &test_model(),
        &RefineOptions::default(),
        RefinementSource::User,
        Box::new(|_, _, _| panic!("disabled refinement must not call the planner")),
        Some(&agent_dir),
    )
    .await
    .unwrap_err();
    assert!(error.to_string().contains("disabled"));
    std::fs::write(&settings, r#"{"harnessRefinements":true}"#).unwrap();
    let error = execute_refinement(
            &session,
            &agent,
            RefinementTranscript {
                messages: &[user_message("remember this")],
                refinement_history: &[],
            },
            &global_dir,
            &test_model(),
            &RefineOptions::default(),
            RefinementSource::SelfRefine,
            flip_seam(
                &settings,
                r#"{"harnessRefinements":false}"#,
                r#"{"summary":"memory","edits":[{"action":"create","kind":"memory","id":"note","title":"Note","content":"Remember this"}]}"#,
            ),
            Some(&agent_dir),
        )
        .await
        .unwrap_err();
    assert!(error.to_string().contains("discarded"));
    assert_eq!(
        session.lock().await.retained_entries(),
        entries_before.as_slice()
    );
    assert!(
        !local_harness_state_dir(&*session.lock().await)
            .join("harness_state.json")
            .exists()
    );
    assert!(!global_dir.exists());
}

#[test]
fn refinement_messages_match_wire_shape() {
    let result = RefinementResult {
        id: "refine_1".to_string(),
        summary: "add memory".to_string(),
        rationale: "seen twice".to_string(),
        expected_outcome: "recall".to_string(),
        applied_edits: vec![],
        harness_state_path: String::new(),
        rollback_of: None,
        scope: Some(HarnessScope::Local),
        extensions: serde_json::Map::new(),
    };
    let outcome = create_refinement_outcome_message(&result);
    assert_eq!(outcome.custom_type, "refinement_outcome");
    assert_eq!(
        outcome.content,
        UserContent::Text("Refinement complete: add memory".to_string())
    );
    assert!(outcome.display);
    let notice = create_refinement_notice_message(&result, RefinementSource::User);
    assert_eq!(notice.custom_type, "refinement_notice");
    assert!(!notice.display);
    assert_eq!(
        notice.content,
        UserContent::Text("[user-refinement]\n\nadd memory".to_string())
    );
}

#[test]
fn refinement_decline_row_carries_reason_and_rationale_tail() {
    // Short rationale: whole thing fits in the display line.
    let message = create_refinement_decline_message(
        "nothing durable this turn, user was iterating on a layout",
        AUTO_REFINE_PER_TURN_REASON,
    );
    assert_eq!(message.custom_type, "refinement_decline");
    assert!(message.display, "declines must be visible in the TUI");
    assert_eq!(
        message.content,
        UserContent::Text(
            "Refinement declined (per_turn): nothing durable this turn, user was iterating \
                 on a layout"
                .to_string(),
        )
    );
    let details = message.details.expect("details");
    assert_eq!(
        details.get("reason").and_then(|value| value.as_str()),
        Some(AUTO_REFINE_PER_TURN_REASON),
    );
    assert_eq!(
        details.get("rationale").and_then(|value| value.as_str()),
        Some("nothing durable this turn, user was iterating on a layout"),
    );

    // Multi-line rationale: only the first line shows in the display tail;
    // the full rationale rides in `details.rationale`.
    let multi = create_refinement_decline_message(
        "first-line summary\nsecond-line detail about why not to extract",
        AUTO_REFINE_COMPACT_REASON,
    );
    assert_eq!(
        multi.content,
        UserContent::Text("Refinement declined (compact): first-line summary".to_string()),
    );
    assert_eq!(
        multi
            .details
            .unwrap()
            .get("rationale")
            .and_then(|value| value.as_str()),
        Some("first-line summary\nsecond-line detail about why not to extract"),
    );

    // Overflow rationale: clipped on display, full text preserved in details.
    let long: String = "a".repeat(REFINEMENT_DECLINE_DISPLAY_CLIP + 50);
    let clipped = create_refinement_decline_message(&long, AUTO_REFINE_PER_TURN_REASON);
    let UserContent::Text(ref body) = clipped.content else {
        panic!("expected text content");
    };
    assert!(body.ends_with('\u{2026}'), "ellipsis on overflow");
    assert_eq!(
        clipped
            .details
            .unwrap()
            .get("rationale")
            .and_then(|value| value.as_str())
            .map(str::len),
        Some(long.len()),
        "full rationale preserved for grep audit",
    );

    // Empty rationale: row still emits, just with the bare reason tag.
    let empty = create_refinement_decline_message("", AUTO_REFINE_PER_TURN_REASON);
    assert_eq!(
        empty.content,
        UserContent::Text("Refinement declined (per_turn)".to_string()),
    );
}

#[test]
fn auto_refine_gates_resolve_the_ts_defaults_and_clamps() {
    assert_eq!(
        AutoRefineGates::from_settings(None),
        AutoRefineGates {
            enabled: true,
            turn_interval: 25,
            compact: true,
            cooldown_ms: 20 * 60 * 1000,
        }
    );
    let raw = crate::settings::AutoRefineSettings {
        enabled: Some(false),
        turn_interval: Some(0),
        compact: Some(false),
        cooldown_ms: Some(5),
    };
    assert_eq!(
        AutoRefineGates::from_settings(Some(&raw)),
        AutoRefineGates {
            enabled: false,
            turn_interval: 1,
            compact: false,
            cooldown_ms: 5,
        }
    );
}

#[test]
fn auto_refine_instructions_compose_the_ts_text() {
    let review = AutoRefineReview {
        should_refine: true,
        rationale: "reusable tactic".to_string(),
        instructions: Some("record it".to_string()),
        score: None,
        bar: None,
        reply: serde_json::Map::new(),
    };
    assert_eq!(
            auto_refine_instructions("compact", &review),
            "Automatic refine review triggered by compact. Only create/update/delete local harness entries if there is clear evidence that should help this session continue. Prefer an empty edits array over speculative or one-off memories. Do not promote anything global unless explicitly requested. Reviewer rationale: reusable tactic

Reviewer instructions: record it"
        );
    let bare = AutoRefineReview {
        should_refine: true,
        rationale: "reusable tactic".to_string(),
        instructions: None,
        score: None,
        bar: None,
        reply: serde_json::Map::new(),
    };
    assert_eq!(
        auto_refine_instructions("compact", &bare),
        "Automatic refine review triggered by compact. Only create/update/delete local harness entries if there is clear evidence that should help this session continue. Prefer an empty edits array over speculative or one-off memories. Do not promote anything global unless explicitly requested. Reviewer rationale: reusable tactic"
    );
}

#[tokio::test]
async fn factory_edits_in_a_refinement_respect_the_opt_in_gate() {
    // The host /refine flow funnels factory create edits through the
    // same opt-in gate as the kernel writers: while `factory.enabled`
    // is off, the edit refuses with the one exact disabled message
    // and nothing persists; enabled, the same proposal applies.
    let dir = TempDir::new().unwrap();
    let session = tokio::sync::Mutex::new(persisted_session(&dir));
    let agent = Arc::new(Agent::new(AgentOptions::default()));
    let global_dir = dir.path().join("harness");
    let reply = r#"{"summary":"sweep","edits":[{"action":"create","kind":"factory","id":"sweep","title":"Factory","content":"Sweep review.","arguments":{"machine":{"states":[{"id":"collect","entry":true,"subagent":"worker"}],"transitions":[]}}}]}"#;
    let disabled = execute_refinement(
        &session,
        &agent,
        RefinementTranscript {
            messages: &[user_message("do a thing twice")],
            refinement_history: &[],
        },
        &global_dir,
        &test_model(),
        &RefineOptions::default(),
        RefinementSource::User,
        seam(reply),
        None,
    )
    .await
    .unwrap();
    assert!(!disabled.applied_edits[0].applied);
    assert_eq!(
        disabled.applied_edits[0].error.as_deref(),
        Some(crate::refinement::FACTORY_DISABLED_MESSAGE)
    );
    let harness_dir = crate::refinement::get_local_harness_state_dir(
        session.lock().await.get_session_artifact_dir().as_deref(),
    )
    .unwrap();
    let state = load_harness_state(&harness_dir, HarnessScope::Local);
    assert!(state.entries[&crate::refinement::RefinementKind::Factory].is_empty());
    // The user opts in: the same proposal applies, read live from the
    // agent dir's settings.json.
    let agent_dir = dir.path().join("agent");
    std::fs::create_dir_all(&agent_dir).unwrap();
    std::fs::write(
        agent_dir.join(crate::refinement::FACTORY_SETTINGS_FILE_NAME),
        r#"{"factory": {"enabled": true}}"#,
    )
    .unwrap();
    let enabled = execute_refinement(
        &session,
        &agent,
        RefinementTranscript {
            messages: &[user_message("do a thing twice")],
            refinement_history: &[],
        },
        &global_dir,
        &test_model(),
        &RefineOptions::default(),
        RefinementSource::User,
        seam(reply),
        Some(&agent_dir),
    )
    .await
    .unwrap();
    assert!(enabled.applied_edits[0].applied);
    assert!(enabled.applied_edits[0].error.is_none());
    let state = load_harness_state(&harness_dir, HarnessScope::Local);
    assert!(state.entries[&crate::refinement::RefinementKind::Factory].contains_key("sweep"));
}

#[tokio::test]
async fn factory_gate_decides_on_the_apply_time_setting_not_a_planning_snapshot() {
    // The opt-in re-reads immediately before the apply — after the
    // planning request — so a `/factory` flip during the model request
    // decides, not the value the plan was authored under: a plan
    // authored while enabled that lands after the setting turned off
    // refuses with the one exact disabled message and nothing
    // persists, and a plan authored while disabled that lands after
    // the opt-in applies.
    let dir = TempDir::new().unwrap();
    let session = tokio::sync::Mutex::new(persisted_session(&dir));
    let agent = Arc::new(Agent::new(AgentOptions::default()));
    let global_dir = dir.path().join("harness");
    let agent_dir = dir.path().join("agent");
    std::fs::create_dir_all(&agent_dir).unwrap();
    let settings = agent_dir.join(crate::refinement::FACTORY_SETTINGS_FILE_NAME);
    let reply = r#"{"summary":"sweep","edits":[{"action":"create","kind":"factory","id":"sweep","title":"Factory","content":"Sweep review.","arguments":{"machine":{"states":[{"id":"collect","entry":true,"subagent":"worker"}],"transitions":[]}}}]}"#;
    // Authored while enabled; the request flips the setting off.
    std::fs::write(&settings, r#"{"factory": {"enabled": true}}"#).unwrap();
    let turned_off = execute_refinement(
        &session,
        &agent,
        RefinementTranscript {
            messages: &[user_message("do a thing twice")],
            refinement_history: &[],
        },
        &global_dir,
        &test_model(),
        &RefineOptions::default(),
        RefinementSource::User,
        flip_seam(&settings, r#"{"factory": {"enabled": false}}"#, reply),
        Some(&agent_dir),
    )
    .await
    .unwrap();
    assert!(!turned_off.applied_edits[0].applied);
    assert_eq!(
        turned_off.applied_edits[0].error.as_deref(),
        Some(crate::refinement::FACTORY_DISABLED_MESSAGE)
    );
    let harness_dir = crate::refinement::get_local_harness_state_dir(
        session.lock().await.get_session_artifact_dir().as_deref(),
    )
    .unwrap();
    let state = load_harness_state(&harness_dir, HarnessScope::Local);
    assert!(state.entries[&crate::refinement::RefinementKind::Factory].is_empty());
    // Authored while disabled; the request opts in.
    std::fs::write(&settings, r#"{"factory": {"enabled": false}}"#).unwrap();
    let turned_on = execute_refinement(
        &session,
        &agent,
        RefinementTranscript {
            messages: &[user_message("do a thing twice")],
            refinement_history: &[],
        },
        &global_dir,
        &test_model(),
        &RefineOptions::default(),
        RefinementSource::User,
        flip_seam(&settings, r#"{"factory": {"enabled": true}}"#, reply),
        Some(&agent_dir),
    )
    .await
    .unwrap();
    assert!(turned_on.applied_edits[0].applied);
    assert!(turned_on.applied_edits[0].error.is_none());
}

#[tokio::test]
async fn execute_refinement_persists_state_and_entries() {
    let dir = TempDir::new().unwrap();
    let mut manager = persisted_session(&dir);
    manager
        .append_message(user_message("do a thing twice"))
        .unwrap();
    let session = tokio::sync::Mutex::new(manager);
    let agent = Arc::new(Agent::new(AgentOptions::default()));
    let global_dir = dir.path().join("harness");
    let reply = r#"{"summary":"note it","rationale":"repeated","expectedOutcome":"recall","edits":[{"action":"create","kind":"memory","id":"m1","title":"Tactic","content":"Use tactic A"}]}"#;
    let result = execute_refinement(
        &session,
        &agent,
        RefinementTranscript {
            messages: &[user_message("do a thing twice")],
            refinement_history: &[],
        },
        &global_dir,
        &test_model(),
        &RefineOptions::default(),
        RefinementSource::User,
        seam(reply),
        None,
    )
    .await
    .unwrap();
    assert_eq!(result.applied_edits.len(), 1);
    assert!(result.applied_edits[0].applied);
    let state_path = Path::new(&result.harness_state_path);
    assert!(state_path.exists());
    let harness_dir = crate::refinement::get_local_harness_state_dir(
        session.lock().await.get_session_artifact_dir().as_deref(),
    )
    .unwrap();
    let state = load_harness_state(&harness_dir, HarnessScope::Local);
    assert!(state.entries[&crate::refinement::RefinementKind::Memory].contains_key("m1"));
    let entries = session.lock().await.get_all_entries().to_vec();
    assert_eq!(session_refinement_history(&entries).len(), 1);
    let custom_messages: Vec<&FileEntry> = entries
        .iter()
        .filter(|entry| {
            matches!(entry, FileEntry::CustomMessage { payload, .. }
                    if payload.custom_type == REFINEMENT_OUTCOME_CUSTOM_TYPE
                        || payload.custom_type == REFINEMENT_NOTICE_CUSTOM_TYPE)
        })
        .collect();
    assert_eq!(custom_messages.len(), 2);
    let session = session.lock().await;
    assert_eq!(load_refinement_history(&session, &global_dir).len(), 1);
}

/// A refiner seam that must never run (a pinned plan never re-plans).
fn no_replan() -> RefinerFn {
    Box::new(|_model, _system, _prompt| {
        Box::pin(async { anyhow::bail!("a pinned plan must not re-plan") })
    })
}

/// Upstream #899: `refine.preview` plans without writing anything, and the
/// approved plan applies exactly as previewed (no second planning call).
#[tokio::test]
async fn a_previewed_plan_applies_exactly_without_replanning() {
    let dir = TempDir::new().unwrap();
    let session = tokio::sync::Mutex::new(persisted_session(&dir));
    let agent = Agent::new(AgentOptions::default());
    let global_dir = dir.path().join("harness");
    let reply = r#"{"summary":"note it","rationale":"repeated","expectedOutcome":"recall","edits":[{"action":"create","kind":"memory","id":"local:m1","title":"Tactic","content":"Use tactic A","reason":"seen twice"}]}"#;
    let preview = preview_refinement(
        RefinementSessionDirs::of(&*session.lock().await),
        RefinementTranscript {
            messages: &[user_message("do a thing twice")],
            refinement_history: &[],
        },
        &global_dir,
        &test_model(),
        false,
        Some("note the tactic".to_string()),
        seam(reply),
    )
    .await
    .unwrap();
    let mut payload = preview.to_payload();
    let plan_id = payload["plan_id"].as_str().unwrap().to_string();
    assert!(plan_id.starts_with("refine_"), "{plan_id}");
    payload["plan_id"] = json!("<id>");
    assert_eq!(
        payload,
        json!({
            "plan_id": "<id>",
            "summary": "note it",
            "rationale": "repeated",
            "expected_outcome": "recall",
            "scope": "local",
            "edits": [{
                "action": "create", "kind": "memory", "id": "m1",
                "title": "Tactic", "content": "Use tactic A", "reason": "seen twice"
            }]
        })
    );
    // Nothing was written by the preview. The store the plan applies to is the one the
    // kernel's `rlm.harness` and the digest read (`RLM_HARNESS_STATE_DIR`).
    let harness_dir = crate::refinement::get_local_harness_state_dir(
        session.lock().await.get_session_artifact_dir().as_deref(),
    )
    .unwrap();
    assert!(
        load_harness_state(&harness_dir, HarnessScope::Local)
            .entries
            .values()
            .all(BTreeMap::is_empty)
    );

    let result = execute_refinement(
        &session,
        &agent,
        RefinementTranscript {
            messages: &[user_message("do a thing twice")],
            refinement_history: &[],
        },
        &global_dir,
        &test_model(),
        &RefineOptions {
            pinned_plan: Some(preview),
            ..RefineOptions::default()
        },
        RefinementSource::SelfRefine,
        no_replan(),
        None,
    )
    .await
    .unwrap();
    assert_eq!(result.id, plan_id);
    assert_eq!(result.applied_edits.len(), 1);
    assert!(result.applied_edits[0].applied);
    let state = load_harness_state(&harness_dir, HarnessScope::Local);
    assert_eq!(
        state.entries[&crate::refinement::RefinementKind::Memory]["m1"].content,
        "Use tactic A"
    );
}

/// A store edited between the preview and the apply is not clobbered:
/// the preview's baseline rejects the stale edit.
#[tokio::test]
async fn a_previewed_plan_is_rejected_when_the_store_changed_since() {
    let dir = TempDir::new().unwrap();
    let session = tokio::sync::Mutex::new(persisted_session(&dir));
    let agent = Agent::new(AgentOptions::default());
    let global_dir = dir.path().join("harness");
    let first = r#"{"summary":"v1","edits":[{"action":"create","kind":"memory","id":"m1","title":"T","content":"one"}]}"#;
    execute_refinement(
        &session,
        &agent,
        RefinementTranscript {
            messages: &[user_message("x")],
            refinement_history: &[],
        },
        &global_dir,
        &test_model(),
        &RefineOptions::default(),
        RefinementSource::User,
        seam(first),
        None,
    )
    .await
    .unwrap();
    let update = r#"{"summary":"v2","edits":[{"action":"update","kind":"memory","id":"m1","title":"T","content":"two"}]}"#;
    let preview = preview_refinement(
        RefinementSessionDirs::of(&*session.lock().await),
        RefinementTranscript {
            messages: &[user_message("x")],
            refinement_history: &[],
        },
        &global_dir,
        &test_model(),
        false,
        None,
        seam(update),
    )
    .await
    .unwrap();
    // The store moves on after the preview.
    let concurrent = r#"{"summary":"v3","edits":[{"action":"update","kind":"memory","id":"m1","title":"T","content":"three"}]}"#;
    execute_refinement(
        &session,
        &agent,
        RefinementTranscript {
            messages: &[user_message("x")],
            refinement_history: &[],
        },
        &global_dir,
        &test_model(),
        &RefineOptions::default(),
        RefinementSource::User,
        seam(concurrent),
        None,
    )
    .await
    .unwrap();
    let result = execute_refinement(
        &session,
        &agent,
        RefinementTranscript {
            messages: &[user_message("x")],
            refinement_history: &[],
        },
        &global_dir,
        &test_model(),
        &RefineOptions {
            pinned_plan: Some(preview),
            ..RefineOptions::default()
        },
        RefinementSource::SelfRefine,
        no_replan(),
        None,
    )
    .await
    .unwrap();
    assert!(
        !result.applied_edits[0].applied,
        "{:?}",
        result.applied_edits
    );
    let harness_dir = crate::refinement::get_local_harness_state_dir(
        session.lock().await.get_session_artifact_dir().as_deref(),
    )
    .unwrap();
    let state = load_harness_state(&harness_dir, HarnessScope::Local);
    assert_eq!(
        state.entries[&crate::refinement::RefinementKind::Memory]["m1"].content,
        "three"
    );
}

/// The failed rows stay live-indexed so the in-process history sees
/// the refinement.
#[tokio::test]
async fn audit_write_failure_reports_after_durable_edits() {
    let dir = TempDir::new().unwrap();
    let mut manager = persisted_session(&dir);
    // Bootstrap the flush rule: rows only persist after the first
    // assistant entry (persist_entry defers them until then).
    manager
        .append_message(AgentMessage::Assistant(text_assistant("seed")))
        .unwrap();
    let global_dir = dir.path().join("harness");
    let reply = r#"{"summary":"lesson","edits":[{"action":"create","kind":"memory","id":"m9","title":"Lesson","content":"durable"}]}"#;
    // Fail every session-file write: the path becomes a directory (the
    // harness stores live under a sibling dir and stay writable).
    let file = manager.get_session_file().unwrap().to_path_buf();
    std::fs::remove_file(&file).unwrap();
    std::fs::create_dir(&file).unwrap();
    let session = tokio::sync::Mutex::new(manager);
    let agent = Arc::new(Agent::new(AgentOptions::default()));
    let error = execute_refinement(
        &session,
        &agent,
        RefinementTranscript {
            messages: &[user_message("x")],
            refinement_history: &[],
        },
        &global_dir,
        &test_model(),
        &RefineOptions::default(),
        RefinementSource::User,
        seam(reply),
        None,
    )
    .await
    .unwrap_err();
    assert!(
        error.to_string().contains("audit:"),
        "the audit error surfaces after the durable writes: {error:#}"
    );
    let harness_dir = crate::refinement::get_local_harness_state_dir(
        session.lock().await.get_session_artifact_dir().as_deref(),
    )
    .unwrap();
    let state = load_harness_state(&harness_dir, HarnessScope::Local);
    assert!(state.entries[&crate::refinement::RefinementKind::Memory].contains_key("m9"));
    let entries = session.lock().await.get_all_entries().to_vec();
    assert_eq!(session_refinement_history(&entries).len(), 1);
    assert!(entries.iter().any(|entry| matches!(entry,
            FileEntry::CustomMessage { payload, .. }
            if payload.custom_type == REFINEMENT_NOTICE_CUSTOM_TYPE)));
    assert!(
        serde_json::to_string(&agent.state().await.messages)
            .unwrap()
            .contains(REFINEMENT_NOTICE_CUSTOM_TYPE),
        "a committed edit remains visible to the model even when its audit write fails"
    );
}

fn oracle_fixture() -> String {
    let mut rows = vec![
        serde_json::json!({"type":"session","id":"s","version":3,"cwd":"/tmp","timestamp":"2026-01-01T00:00:00Z"}),
    ];
    let mut parent: Option<String> = None;
    for i in 0..5 {
        let id = format!("u{i}");
        rows.push(serde_json::json!({"type":"message","id":id.clone(),"parentId":parent,"message":{"role":"user","content":format!("hello {i}"),"timestamp":0}}));
        parent = Some(id);
    }
    rows.push(serde_json::json!({"type":"custom","id":"audit","parentId":parent,"customType":"prime-agent.refinement","data":{"id":"refine_0","summary":"seed","rationale":"seeded rationale","expectedOutcome":"seeded outcome","appliedEdits":[],"harnessStatePath":""}}));
    rows.into_iter().map(|row| row.to_string() + "\n").collect()
}

/// One captured refiner request.
#[derive(Debug, Clone, PartialEq)]
struct CapturedRequest {
    max_tokens: u64,
    system: &'static str,
    user: String,
}

/// Byte-identical across every extraction path; the leased-window leg
/// deletes the file first, so a hidden fallback fails.
#[tokio::test]
async fn refine_request_is_identical_across_extraction_paths() {
    use std::io::Write as _;
    let body = oracle_fixture();
    let agent = Arc::new(Agent::new(AgentOptions::default()));
    let mut captured: Vec<CapturedRequest> = Vec::new();
    for leg in ["full-reader", "windowed-leased", "windowed-unleased"] {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("session.jsonl");
        std::fs::write(&path, &body).unwrap();
        let mut session = if leg == "full-reader" {
            SessionManager::open(dir.path(), dir.path(), &path)
        } else {
            SessionManager::open_windowed(dir.path(), dir.path(), &path)
                .await
                .unwrap()
        };
        if leg == "windowed-leased" {
            session.set_append_ownership(crate::session::window::AppendOwnership::SessionLeaseHeld);
            // The served-path proof: removing the file cannot fail
            // the shared-window parts.
            std::fs::remove_file(&path).unwrap();
            let probe = session.refine_transcript_parts();
            probe.await.unwrap();
            std::fs::write(&path, &body).unwrap();
        }
        let global_harness_dir = dir.path().join("harness");
        let parts = session.refine_transcript_parts();
        let crate::session::manager::RefineTranscriptParts {
            messages,
            refinement_history,
        } = parts.await.unwrap();
        let session = tokio::sync::Mutex::new(session);
        let captured_requests: std::sync::Arc<std::sync::Mutex<Vec<CapturedRequest>>> =
            std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let sink = std::sync::Arc::clone(&captured_requests);
        let reply = r#"{"summary":"bench","edits":[]}"#.to_string();
        let result = execute_refinement(
            &session,
            &agent,
            RefinementTranscript {
                messages: &messages,
                refinement_history: &refinement_history,
            },
            &global_harness_dir,
            &test_model(),
            &RefineOptions::default(),
            RefinementSource::User,
            Box::new(move |model, system, prompt| {
                sink.lock().unwrap().push(CapturedRequest {
                    max_tokens: model.max_tokens,
                    system,
                    user: prompt,
                });
                let reply = reply;
                Box::pin(async move { Ok(text_assistant(&reply)) })
            }),
            None,
        )
        .await
        .unwrap_or_else(|error| panic!("'{leg}' leg failed: {error:#}"));
        assert!(result.applied_edits.is_empty());
        let got = captured_requests.lock().unwrap().clone();
        assert_eq!(got.len(), 1, "'{leg}' leg: exactly one refiner call");
        captured.push(got[0].clone());
    }
    for (a, b) in captured.iter().zip(captured.iter().skip(1)) {
        assert_eq!(
            a, b,
            "the refiner request diverged between extraction paths (the frozen surface)"
        );
    }
    assert!(
        captured[0].user.contains("[refine_0] seed"),
        "the fixture's audit history must appear in the prompt"
    );
    assert!(
        captured[0].user.contains("hello 4"),
        "the fixture's conversation must appear in the prompt"
    );

    // The read-leg proof: the unleased window must serve an
    // out-of-band audit row.
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("session.jsonl");
    std::fs::write(&path, &body).unwrap();
    let session = SessionManager::open_windowed(dir.path(), dir.path(), &path)
        .await
        .unwrap();
    let mut file = std::fs::OpenOptions::new()
        .append(true)
        .open(&path)
        .unwrap();
    file.write_all(
            br#"{"type":"custom","id":"oob-audit","parentId":"audit","customType":"prime-agent.refinement","data":{"id":"refine_oob","summary":"oob","rationale":"r","expectedOutcome":"o","appliedEdits":[],"harnessStatePath":""}}"#
        )
        .unwrap();
    file.write_all(b"\n").unwrap();
    drop(file);
    let parts = session.refine_transcript_parts();
    let crate::session::manager::RefineTranscriptParts {
        refinement_history, ..
    } = parts.await.unwrap();
    assert!(
        refinement_history
            .iter()
            .any(|item| item.id == "refine_oob"),
        "the unleased window must keep re-reading the file (out-of-band audit visible)"
    );
}

#[tokio::test]
async fn global_refinement_appends_history() {
    let dir = TempDir::new().unwrap();
    let session = tokio::sync::Mutex::new(persisted_session(&dir));
    let agent = Arc::new(Agent::new(AgentOptions::default()));
    let global_dir = dir.path().join("harness");
    let reply = r#"{"summary":"global lesson","edits":[{"action":"create","kind":"memory","id":"g1","title":"Lesson","content":"durable"}]}"#;
    let result = execute_refinement(
        &session,
        &agent,
        RefinementTranscript {
            messages: &[user_message("x")],
            refinement_history: &[],
        },
        &global_dir,
        &test_model(),
        &RefineOptions {
            global: true,
            ..Default::default()
        },
        RefinementSource::SelfRefine,
        seam(reply),
        None,
    )
    .await
    .unwrap();
    assert_eq!(result.scope, Some(HarnessScope::Global));
    let global_state = load_harness_state(&global_dir, HarnessScope::Global);
    assert!(global_state.entries[&crate::refinement::RefinementKind::Memory].contains_key("g1"));
    let history = load_global_refinement_history(&global_dir);
    assert_eq!(history.len(), 1);
    assert_eq!(history[0].id, result.id);
    let rolled = execute_refinement(
        &session,
        &agent,
        RefinementTranscript {
            messages: &[],
            refinement_history: &[],
        },
        &global_dir,
        &test_model(),
        &RefineOptions {
            global: true,
            rollback_id: Some(result.id.clone()),
            ..Default::default()
        },
        RefinementSource::User,
        seam("unused"),
        None,
    )
    .await
    .unwrap();
    assert_eq!(rolled.rollback_of.as_deref(), Some(result.id.as_str()));
    let global_state = load_harness_state(&global_dir, HarnessScope::Global);
    assert!(!global_state.entries[&crate::refinement::RefinementKind::Memory].contains_key("g1"));
}

/// A stub gate: refuses or admits every proposal, records a `stub` key
/// in the state it saves and a `stubReport` key on the result, and
/// counts the refines it was held across.
struct StubGate {
    admit: bool,
    held: std::sync::Arc<std::sync::atomic::AtomicUsize>,
    evaluated: std::sync::Arc<std::sync::Mutex<Vec<String>>>,
}

struct StubVerdict {
    admit: bool,
    judged: String,
    log: std::sync::Arc<std::sync::Mutex<Vec<String>>>,
}

struct StubHold(std::sync::Arc<std::sync::atomic::AtomicUsize>);

impl Drop for StubHold {
    fn drop(&mut self) {
        self.0.fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
    }
}

impl crate::refinement::gate::RefinementGate for StubGate {
    fn begin_refine(&self) -> Option<crate::refinement::gate::RefineGuard> {
        self.held.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        Some(Box::new(StubHold(std::sync::Arc::clone(&self.held))))
    }

    fn evaluate(
        &self,
        request: RefinementGateRequest,
    ) -> crate::features::FeatureFuture<
        anyhow::Result<Option<Box<dyn crate::refinement::gate::RefinementGateVerdict>>>,
    > {
        let admit = self.admit;
        let evaluated = std::sync::Arc::clone(&self.evaluated);
        let held = self.held.load(std::sync::atomic::Ordering::SeqCst);
        Box::pin(async move {
            let reply = (request.model_call)(
                request.model.clone(),
                "judge",
                request.proposal.summary.clone(),
            )
            .await?;
            let judged = reply
                .content
                .iter()
                .find_map(|block| match block {
                    pa_types::ai::AssistantContentBlock::Text(text) => Some(text.text.clone()),
                    _ => None,
                })
                .unwrap_or_default();
            evaluated.lock().unwrap().push(format!(
                "{} {} {:?} held={held}",
                request.proposal_id.starts_with("refine_"),
                request.source.as_str(),
                request.scope
            ));
            let log = std::sync::Arc::clone(&evaluated);
            Ok(Some(Box::new(StubVerdict { admit, judged, log })
                as Box<dyn crate::refinement::gate::RefinementGateVerdict>))
        })
    }
}

impl crate::refinement::gate::RefinementGateVerdict for StubVerdict {
    fn admit(
        &self,
        proposal: &crate::refinement::planner::RefinementProposal,
        _current: &crate::refinement::HarnessState,
    ) -> GateAdmission {
        if self.admit {
            return GateAdmission::Apply;
        }
        let mut extensions = serde_json::Map::new();
        extensions.insert("stubReport".to_string(), json!(self.judged));
        GateAdmission::Reject(Box::new(RefinementResult {
            id: "refused".to_string(),
            summary: format!("refused: {}", proposal.summary),
            rationale: proposal.rationale.clone(),
            expected_outcome: proposal.expected_outcome.clone(),
            applied_edits: vec![],
            harness_state_path: String::new(),
            rollback_of: None,
            scope: Some(HarnessScope::Local),
            extensions,
        }))
    }

    fn record_rejection(&self, state: &mut crate::refinement::HarnessState) -> bool {
        state
            .extensions
            .insert("stub".to_string(), json!({ "rejected": 1 }));
        true
    }

    fn prepare_application(&self, state: &mut crate::refinement::HarnessState) {
        self.log.lock().unwrap().push("prepare".to_string());
        state
            .extensions
            .insert("stubPrepared".to_string(), json!(true));
    }

    fn record_application(
        &self,
        state: &mut crate::refinement::HarnessState,
        result: &mut RefinementResult,
    ) {
        self.log.lock().unwrap().push("apply".to_string());
        state
            .extensions
            .insert("stub".to_string(), json!({ "applied": 1 }));
        result
            .extensions
            .insert("stubReport".to_string(), json!(self.judged));
    }
}

fn stub_gating(
    admit: bool,
) -> (
    RefinementGating,
    std::sync::Arc<std::sync::atomic::AtomicUsize>,
    std::sync::Arc<std::sync::Mutex<Vec<String>>>,
) {
    let held = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let evaluated = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let gating = RefinementGating {
        gate: std::sync::Arc::new(StubGate {
            admit,
            held: std::sync::Arc::clone(&held),
            evaluated: std::sync::Arc::clone(&evaluated),
        }),
        model_call: seam("judged ok"),
    };
    (gating, held, evaluated)
}

const MEMORY_REPLY: &str = r#"{"summary":"note it","rationale":"repeated","expectedOutcome":"recall","edits":[{"action":"create","kind":"memory","id":"m1","title":"Tactic","content":"Use tactic A"}]}"#;

fn custom_types(session: &SessionManager) -> Vec<String> {
    session
        .get_all_entries()
        .iter()
        .filter_map(|entry| match entry {
            FileEntry::CustomMessage { payload, .. } => Some(payload.custom_type.clone()),
            FileEntry::Custom { payload, .. } => Some(payload.custom_type.clone()),
            _ => None,
        })
        .collect()
}

/// A gate that refuses a proposal: nothing applies, the gate's own
/// result is what the session records (audit and outcome rows, no
/// model-facing notice), and the state the verdict updated is saved.
#[tokio::test]
async fn a_refusing_gate_applies_nothing_and_records_its_result() {
    let dir = TempDir::new().unwrap();
    let session = tokio::sync::Mutex::new(persisted_session(&dir));
    let agent = Agent::new(AgentOptions::default());
    session
        .lock()
        .await
        .append_message(user_message("seed"))
        .unwrap();
    let global_dir = dir.path().join("harness");
    let (gating, held, evaluated) = stub_gating(false);
    let CommittedRefinement { result, rows } = execute_refinement_gated(
        &session,
        &agent,
        RefinementTranscript {
            messages: &[user_message("do a thing twice")],
            refinement_history: &[],
        },
        &global_dir,
        &test_model(),
        &RefineOptions::default(),
        RefinementSource::User,
        seam(MEMORY_REPLY),
        None,
        Some(gating),
    )
    .await
    .unwrap();
    let harness_dir = crate::refinement::get_local_harness_state_dir(
        session.lock().await.get_session_artifact_dir().as_deref(),
    )
    .unwrap();
    let mut extensions = serde_json::Map::new();
    extensions.insert("stubReport".to_string(), json!("judged ok"));
    assert_eq!(
        result,
        RefinementResult {
            id: "refused".to_string(),
            summary: "refused: note it".to_string(),
            rationale: "repeated".to_string(),
            expected_outcome: "recall".to_string(),
            applied_edits: vec![],
            harness_state_path: crate::refinement::get_harness_state_path(&harness_dir)
                .to_string_lossy()
                .to_string(),
            rollback_of: None,
            scope: Some(HarnessScope::Local),
            extensions,
        }
    );
    assert_eq!(rows.len(), 1);
    let state = load_harness_state(&harness_dir, HarnessScope::Local);
    assert!(state.entries[&crate::refinement::RefinementKind::Memory].is_empty());
    assert_eq!(
        state.extensions.get("stub"),
        Some(&json!({ "rejected": 1 }))
    );
    assert_eq!(
        custom_types(&*session.lock().await),
        [REFINEMENT_AUDIT_CUSTOM_TYPE, REFINEMENT_OUTCOME_CUSTOM_TYPE]
    );
    assert_eq!(
        evaluated.lock().unwrap().clone(),
        ["true user Local held=1"]
    );
    assert_eq!(held.load(std::sync::atomic::Ordering::SeqCst), 0);
}

/// An admitting gate: the verdict prepares the re-read store, the edits
/// apply, and the verdict's records land in the saved state and on the
/// recorded result.
#[tokio::test]
async fn an_admitting_gate_applies_and_records_into_state_and_result() {
    let dir = TempDir::new().unwrap();
    let session = tokio::sync::Mutex::new(persisted_session(&dir));
    let agent = Agent::new(AgentOptions::default());
    session
        .lock()
        .await
        .append_message(user_message("seed"))
        .unwrap();
    let global_dir = dir.path().join("harness");
    let (gating, held, evaluated) = stub_gating(true);
    let CommittedRefinement { result, .. } = execute_refinement_gated(
        &session,
        &agent,
        RefinementTranscript {
            messages: &[user_message("do a thing twice")],
            refinement_history: &[],
        },
        &global_dir,
        &test_model(),
        &RefineOptions::default(),
        RefinementSource::Auto,
        seam(MEMORY_REPLY),
        None,
        Some(gating),
    )
    .await
    .unwrap();
    assert!(result.applied_edits[0].applied);
    assert_eq!(
        result.extensions.get("stubReport"),
        Some(&json!("judged ok"))
    );
    let harness_dir = crate::refinement::get_local_harness_state_dir(
        session.lock().await.get_session_artifact_dir().as_deref(),
    )
    .unwrap();
    let state = load_harness_state(&harness_dir, HarnessScope::Local);
    assert!(state.entries[&crate::refinement::RefinementKind::Memory].contains_key("m1"));
    assert_eq!(state.extensions.get("stub"), Some(&json!({ "applied": 1 })));
    assert_eq!(state.extensions.get("stubPrepared"), Some(&json!(true)));
    assert_eq!(
        custom_types(&*session.lock().await),
        [
            REFINEMENT_AUDIT_CUSTOM_TYPE,
            REFINEMENT_OUTCOME_CUSTOM_TYPE,
            REFINEMENT_NOTICE_CUSTOM_TYPE
        ]
    );
    assert_eq!(
        evaluated.lock().unwrap().clone(),
        ["true auto Local held=1", "prepare", "apply"]
    );
    assert_eq!(held.load(std::sync::atomic::Ordering::SeqCst), 0);
}

/// Every refine, gated or not, writes under the harness state file's
/// lock (upstream #3380): while another live writer holds it, the
/// refine waits for the holder and then re-reads, so it keeps what the
/// holder saved instead of racing or overwriting it.
#[tokio::test]
async fn a_refine_writes_only_under_the_harness_store_lock() {
    let dir = TempDir::new().unwrap();
    let session = tokio::sync::Mutex::new(persisted_session(&dir));
    let agent = Agent::new(AgentOptions::default());
    session
        .lock()
        .await
        .append_message(user_message("seed"))
        .unwrap();
    let global_dir = dir.path().join("harness");
    let harness_dir = crate::refinement::get_local_harness_state_dir(
        session.lock().await.get_session_artifact_dir().as_deref(),
    )
    .unwrap();
    let (held_tx, held_rx) = std::sync::mpsc::channel();
    let holder = {
        let harness_dir = harness_dir.clone();
        std::thread::spawn(move || {
            let held = crate::refinement::lock_harness_state(&harness_dir).unwrap();
            held_tx.send(()).unwrap();
            std::thread::sleep(std::time::Duration::from_millis(200));
            let mut state = crate::refinement::empty_harness_state();
            state
                .extensions
                .insert("holderMark".to_string(), json!(true));
            crate::refinement::save_harness_state(&harness_dir, &state).unwrap();
            drop(held);
        })
    };
    held_rx.recv().unwrap();
    let result = execute_refinement(
        &session,
        &agent,
        RefinementTranscript {
            messages: &[user_message("do a thing twice")],
            refinement_history: &[],
        },
        &global_dir,
        &test_model(),
        &RefineOptions::default(),
        RefinementSource::User,
        seam(MEMORY_REPLY),
        None,
    )
    .await
    .unwrap();
    holder.join().unwrap();
    assert!(result.applied_edits[0].applied);
    let saved =
        std::fs::read_to_string(crate::refinement::get_harness_state_path(&harness_dir)).unwrap();
    assert!(
        saved.contains("holderMark") && saved.contains("Use tactic A"),
        "the refine re-read after the holder's save and kept it: {saved}"
    );
    assert!(
        !crate::platform::LockDir::path_for(&crate::refinement::get_harness_state_path(
            &harness_dir
        ))
        .exists()
    );
}

/// An empty proposal is no candidate: the gate never evaluates it.
#[tokio::test]
async fn an_empty_proposal_never_meets_the_gate() {
    let dir = TempDir::new().unwrap();
    let session = tokio::sync::Mutex::new(persisted_session(&dir));
    let agent = Agent::new(AgentOptions::default());
    let global_dir = dir.path().join("harness");
    let (gating, _, evaluated) = stub_gating(false);
    let CommittedRefinement { result, .. } = execute_refinement_gated(
        &session,
        &agent,
        RefinementTranscript {
            messages: &[user_message("nothing to learn")],
            refinement_history: &[],
        },
        &global_dir,
        &test_model(),
        &RefineOptions::default(),
        RefinementSource::User,
        seam(r#"{"summary":"nothing","edits":[]}"#),
        None,
        Some(gating),
    )
    .await
    .unwrap();
    assert_eq!(result.summary, "nothing");
    // Not evaluated: the gate saw nothing (the store lock is the
    // refine's own `lock_harness_state`, not a gate seam).
    assert!(evaluated.lock().unwrap().is_empty());
}
