use serde_json::json;

use super::*;

#[test]
fn the_catalog_is_the_low_frequency_set() {
    // New-event vocabulary bumps the schema version: the #2117
    // vocabulary landed at v2, the kernel telemetry bridge's skill
    // events at v3, the feature crates' adoption events at v4, the
    // Claude Code parity features' events at v5, the round-two ones at v6,
    // the wait-handling ones at v7; v8 retired `workflow_durable_request`;
    // v9 added `bash_edit_diff`, v10 the resume-after-Stop events, v11 the
    // ship and watch events.
    assert_eq!(SCHEMA_VERSION, 11);
    assert_eq!(lookup("bash_edit_diff").map(|rule| rule.since), Some(9));
    for name in ["subagent_stop_sweep", "subagent_resume_after_stop"] {
        assert_eq!(lookup(name).map(|rule| rule.since), Some(10), "{name}");
    }
    for name in [
        "ship_started",
        "ship_look",
        "ship_ended",
        "ship_merge_refused",
    ] {
        assert_eq!(lookup(name).map(|rule| rule.since), Some(11), "{name}");
    }
    for name in [
        "bash_sleep_refused",
        "bash_timeout_backgrounded",
        "monitor_started",
    ] {
        assert_eq!(lookup(name).map(|rule| rule.since), Some(7), "{name}");
    }
    assert_eq!(lookup("lsp_session").map(|rule| rule.since), Some(6));
    for name in ["permissions_session", "observer_session", "advisor_ask"] {
        assert_eq!(lookup(name).map(|rule| rule.since), Some(5), "{name}");
    }
    assert_eq!(lookup("toolforge publish").map(|rule| rule.since), Some(4));
    assert_eq!(lookup("web search").map(|rule| rule.since), Some(4));
    assert_eq!(lookup("web fetch").map(|rule| rule.since), Some(4));
    assert_eq!(lookup("workflow_run_agent").map(|rule| rule.since), Some(4));
    assert_eq!(lookup("dream_run").map(|rule| rule.since), Some(4));
    assert_eq!(lookup("dream_session_run").map(|rule| rule.since), Some(4));
    assert_eq!(
        lookup("observability command used").map(|rule| rule.since),
        Some(4)
    );
    assert_eq!(
        lookup("failure_resolution_hint").map(|rule| rule.since),
        Some(4)
    );
    assert_eq!(lookup("ravo_gate_decision").map(|rule| rule.since), Some(4));
    assert_eq!(lookup("learning_report").map(|rule| rule.since), Some(4));
    assert_eq!(
        lookup("anthropic_shared_auth").map(|rule| rule.since),
        Some(4)
    );
    for name in ["computer_use_session_started", "computer_use_action"] {
        let rule = catalog()
            .into_iter()
            .find(|rule| rule.name == name)
            .unwrap_or_else(|| panic!("{name} must be catalogued"));
        assert_eq!(rule.since, 3, "{name} entered the catalog at v3");
    }
    let names: Vec<&str> = catalog().iter().map(|rule| rule.name).collect();
    for name in [
        "agent started",
        "agent run completed",
        "agent session ended",
        "agent command used",
        "onboarding completed",
        "onboarding stage",
        "agent startup stage",
        "agent installation stage",
        "session archived",
        "startup",
        "daemon event",
        "model refused",
        "update completed",
        "tui exit",
        "image delegation",
        "tui image fallback",
    ] {
        assert!(names.contains(&name), "{name} stays catalogued");
    }
    // The per-occurrence events folded into run/session/client counters.
    for name in [
        "agent run started",
        "agent error",
        "agent timing",
        "agent tool summary",
        "agent feature outcome",
        "agent input stage",
        "tool executed",
        "skill used",
        "mcp connector used",
        "rlm child usage attributed",
        "kernel bootstrap",
        "tui scroll used",
    ] {
        assert!(!names.contains(&name), "{name} is folded, not an event");
    }
}

/// Every property key matches the platform backend's key pattern
/// (`^[a-zA-Z][a-zA-Z0-9_]*$`, at most 64 chars; a bad key drops the
/// whole event there) and every event stays under its 128-key cap.
#[test]
fn every_key_passes_the_backend_pattern() {
    for rule in catalog() {
        assert!(
            rule.properties.len() + BASE_PROPERTIES.len() <= 128,
            "{} exceeds the backend's 128 keys",
            rule.name
        );
        for (key, _) in rule.properties.iter().chain(BASE_PROPERTIES.iter()) {
            let mut chars = key.chars();
            assert!(
                key.len() <= 64
                    && chars.next().is_some_and(|c| c.is_ascii_alphabetic())
                    && chars.all(|c| c.is_ascii_alphanumeric() || c == '_'),
                "{}: {key}",
                rule.name
            );
        }
        assert!(
            rule.name
                .chars()
                .all(|c| c.is_ascii_lowercase() || c == ' ' || c == '_'),
            "{}",
            rule.name
        );
    }
}

#[test]
fn counter_keys_cover_the_fixed_vocabularies() {
    assert_eq!(
        feature_outcome_key("goal", "completed").as_deref(),
        Some("feature_goal_completed_count")
    );
    assert_eq!(feature_outcome_key("goal", "exploded"), None);
    assert_eq!(input_stage_key("queued").as_deref(), Some("input_queued"));
    assert_eq!(input_stage_key("nope"), None);
    let ended = lookup("agent session ended").unwrap();
    let exit = lookup("tui exit").unwrap();
    for name in FEATURE_NAMES {
        for outcome in FEATURE_OUTCOMES {
            let key = feature_outcome_key(name, outcome).unwrap();
            assert!(ended.properties.iter().any(|(known, _)| *known == key));
            assert!(exit.properties.iter().any(|(known, _)| *known == key));
        }
    }
    for stage in INPUT_STAGES {
        let prefix = input_stage_key(stage).unwrap();
        for suffix in ["count", "max_ms"] {
            let key = format!("{prefix}_{suffix}");
            assert!(exit.properties.iter().any(|(known, _)| *known == key));
        }
    }
}

#[test]
fn sanitize_drops_unknown_keys_and_falls_back_enums() {
    let mut properties = Properties::new();
    properties.set("session_id", json!("0197d0a0-8f5c-7f2a-b0e3-2d7e0d2b3b1a"));
    properties.set("outcome", json!("success"));
    properties.set("duration_ms", json!(5));
    properties.set("trigger", json!("spontaneous")); // out of vocabulary
    properties.set("tool_bash_call_count", json!(3u64));
    properties.set("tool_name", json!("private_tool")); // not a catalogued property
    let adjusted = sanitize("agent run completed", &mut properties);
    assert_eq!(properties.get("trigger"), Some(&json!("unknown")));
    assert_eq!(properties.get("tool_bash_call_count"), Some(&json!(3u64)));
    assert!(properties.get("tool_name").is_none(), "unknown key dropped");
    assert_eq!(adjusted, 2, "one fallback + one dropped key");
}

#[test]
fn vision_read_carries_only_its_outcome_and_count() {
    let mut properties = Properties::new();
    properties.set("session_id", json!("0197d0a0-8f5c-7f2a-b0e3-2d7e0d2b3b1a"));
    properties.set("outcome", json!("exploded"));
    properties.set("image_count", json!(2u64));
    properties.set("model", json!("battery/mock-vision")); // not catalogued
    let adjusted = sanitize("vision read", &mut properties);
    let mut expected = Properties::new();
    expected.set("session_id", json!("0197d0a0-8f5c-7f2a-b0e3-2d7e0d2b3b1a"));
    expected.set("outcome", json!("failed"));
    expected.set("image_count", json!(2u64));
    assert_eq!(properties, expected);
    assert_eq!(adjusted, 2, "one fallback + one dropped key");
}

#[test]
fn failure_resolution_hint_carries_only_its_origin() {
    let mut properties = Properties::new();
    properties.set("origin", json!("store"));
    properties.set("fingerprint", json!("0123456789abcdef")); // not catalogued
    let adjusted = sanitize("failure_resolution_hint", &mut properties);
    let mut expected = Properties::new();
    expected.set("origin", json!("store"));
    assert_eq!(properties, expected);
    assert_eq!(adjusted, 1, "one dropped key");
    let mut odd = Properties::new();
    odd.set("origin", json!("elsewhere"));
    sanitize("failure_resolution_hint", &mut odd);
    assert_eq!(odd.get("origin"), Some(&json!("unknown")));
}

#[test]
fn ravo_gate_decision_carries_only_its_vocabulary_and_counts() {
    let mut properties = Properties::new();
    properties.set("decision", json!("reject_criteria"));
    properties.set("scope", json!("global"));
    properties.set("reason", json!("manual"));
    properties.set("cause", json!("gate"));
    properties.set("recurring", json!(2u64));
    properties.set("claimed", json!(1u64));
    let expected = properties.clone();
    properties.set("rationale", json!("judge text")); // not catalogued
    assert_eq!(sanitize("ravo_gate_decision", &mut properties), 1);
    assert_eq!(properties, expected);
    let mut odd = Properties::new();
    odd.set("decision", json!("approve"));
    sanitize("ravo_gate_decision", &mut odd);
    assert_eq!(odd.get("decision"), Some(&json!("unknown")));
}

#[test]
fn learning_report_carries_only_its_vocabulary_and_counts() {
    let mut properties = Properties::new();
    properties.set("subcommand", json!("trajectory"));
    properties.set("outcome", json!("withheld"));
    properties.set("days", json!(16u64));
    properties.set("sealed", json!(2u64));
    properties.set("backfill", json!(true));
    properties.set("duration_ms", json!(40u64));
    let expected = properties.clone();
    properties.set("fingerprint", json!("0123456789abcdef")); // not catalogued
    assert_eq!(sanitize("learning_report", &mut properties), 1);
    assert_eq!(properties, expected);
    let mut odd = Properties::new();
    odd.set("subcommand", json!("chart"));
    sanitize("learning_report", &mut odd);
    assert_eq!(odd.get("subcommand"), Some(&json!("unknown")));
}

#[test]
fn ravo_run_carries_only_its_vocabulary_and_counts() {
    assert_eq!(lookup("ravo_run").map(|rule| rule.since), Some(4));
    let mut properties = Properties::new();
    properties.set("outcome", json!("accepted"));
    properties.set("scope", json!("local"));
    properties.set("rounds", json!(2u64));
    properties.set("repairs", json!(1u64));
    let expected = properties.clone();
    properties.set("task", json!("turn the checklist into a skill")); // not catalogued
    assert_eq!(sanitize("ravo_run", &mut properties), 1);
    assert_eq!(properties, expected);
    let mut odd = Properties::new();
    odd.set("outcome", json!("exploded"));
    sanitize("ravo_run", &mut odd);
    assert_eq!(odd.get("outcome"), Some(&json!("unknown")));
}

#[test]
fn observability_command_used_carries_only_its_vocabulary() {
    let mut properties = Properties::new();
    properties.set("command", json!("trace"));
    properties.set("outcome", json!("exploded")); // out of vocabulary
    properties.set("duration_ms", json!(12));
    properties.set("trace_id", json!("0af7651916cd43dd8448eb211c80319c")); // not catalogued
    let adjusted = sanitize("observability command used", &mut properties);
    let mut expected = Properties::new();
    expected.set("command", json!("trace"));
    expected.set("outcome", json!("unknown"));
    expected.set("duration_ms", json!(12));
    assert_eq!((properties, adjusted), (expected, 2));
}

#[test]
fn sanitize_clamps_numbers_and_caps_strings() {
    let mut properties = Properties::new();
    properties.set("session_id", json!("0197d0a0-8f5c-7f2a-b0e3-2d7e0d2b3b1a"));
    properties.set("outcome", json!("success"));
    properties.set("duration_ms", json!(5));
    properties.set("turn_count", json!(u64::MAX)); // over the count cap
    properties.set("retry_count", json!(3.5)); // fractional where integer
    let _ = sanitize("agent run completed", &mut properties);
    assert_eq!(properties.get("turn_count"), Some(&json!(1_000_000u64)));
    assert!(properties.get("retry_count").is_none(), "fraction dropped");
}

#[test]
fn sanitize_keeps_null_only_where_nullable() {
    let mut properties = Properties::new();
    properties.set("session_id", json!("0197d0a0-8f5c-7f2a-b0e3-2d7e0d2b3b1a"));
    properties.set("outcome", json!("error"));
    properties.set("duration_ms", json!(120));
    properties.set("error_category", Value::Null); // nullable
    properties.set("compaction_count", Value::Null); // NOT nullable
    let _ = sanitize("agent run completed", &mut properties);
    assert_eq!(properties.get("error_category"), Some(&Value::Null));
    assert!(properties.get("compaction_count").is_none());
}

#[test]
fn sanitize_pins_the_image_events() {
    // `image delegation`: the outcome vocabulary, nothing else rides.
    let mut properties = Properties::new();
    properties.set("session_id", json!("0197d0a0-8f5c-7f2a-b0e3-2d7e0d2b3b1a"));
    properties.set("outcome", json!("answered"));
    properties.set("child_id", json!("sub-1234"));
    assert_eq!(sanitize("image delegation", &mut properties), 1);
    assert_eq!(properties.get("outcome"), Some(&json!("answered")));
    assert!(properties.get("child_id").is_none());

    // `tui image fallback`: the action vocabulary, fallback `cancel`.
    let mut properties = Properties::new();
    properties.set("action", json!("ask_agent"));
    assert_eq!(sanitize("tui image fallback", &mut properties), 0);
    assert_eq!(properties.get("action"), Some(&json!("ask_agent")));
    let mut properties = Properties::new();
    properties.set("action", json!("send_everything"));
    assert_eq!(sanitize("tui image fallback", &mut properties), 1);
    assert_eq!(properties.get("action"), Some(&json!("cancel")));
}

#[test]
fn tui_exit_carries_the_inline_image_protocol_and_count() {
    let mut properties = Properties::new();
    properties.set("exit_reason", json!("ctrl_d"));
    properties.set("turn_active", json!(false));
    properties.set("tui_inline_images", json!("kitty"));
    properties.set("tui_inline_image_count", json!(2u64));
    let expected = properties.clone();
    properties.set("tui_inline_image_name", json!("render.png")); // not catalogued
    assert_eq!(sanitize("tui exit", &mut properties), 1);
    assert_eq!(properties, expected);
    let mut odd = Properties::new();
    odd.set("exit_reason", json!("ctrl_d"));
    odd.set("turn_active", json!(false));
    odd.set("tui_inline_images", json!("sixel"));
    sanitize("tui exit", &mut odd);
    assert_eq!(odd.get("tui_inline_images"), Some(&json!("off")));
}

#[test]
fn tui_exit_carries_the_mermaid_counts_and_mode_only() {
    let mut properties = Properties::new();
    properties.set("exit_reason", json!("ctrl_d"));
    properties.set("turn_active", json!(false));
    properties.set("tui_mermaid_mode", json!("final"));
    properties.set("tui_mermaid_rendered", json!(2u64));
    properties.set("tui_mermaid_kept_source", json!(1u64));
    properties.set("tui_mermaid_rotated", json!(1u64));
    let expected = properties.clone();
    properties.set("tui_mermaid_source", json!("flowchart TD\n  A --> B")); // not catalogued
    properties.set("tui_mermaid_kind", json!("flowchart")); // not catalogued
    assert_eq!(sanitize("tui exit", &mut properties), 2);
    assert_eq!(properties, expected);
    let mut odd = Properties::new();
    odd.set("exit_reason", json!("ctrl_d"));
    odd.set("turn_active", json!(false));
    odd.set("tui_mermaid_mode", json!("sometimes"));
    odd.set("tui_mermaid_rendered", json!(u64::MAX));
    sanitize("tui exit", &mut odd);
    assert_eq!(odd.get("tui_mermaid_mode"), Some(&json!("streaming")));
    assert_eq!(odd.get("tui_mermaid_rendered"), Some(&json!(1_000_000u64)));
}

/// The recently added settings ride `agent started` as categories and
/// counts only (never a model id, a path, or a budget figure).
#[test]
fn agent_started_carries_the_settings_adoption_categories() {
    let mut properties = Properties::new();
    properties.set("session_id", json!("0197d0a0-8f5c-7f2a-b0e3-2d7e0d2b3b1a"));
    properties.set("length_continuations", json!(3u64));
    properties.set("repetition_guard", json!("all"));
    properties.set("fallback_model_count", json!(2u64));
    properties.set("context_cap_source", json!("project"));
    properties.set("kernel_environment", json!("scrub_credentials"));
    properties.set("sandbox_mode", json!("workspace_write"));
    let expected = properties.clone();
    properties.set("fallback_models", json!("openai/gpt-5,anthropic/claude")); // not catalogued
    assert_eq!(sanitize("agent started", &mut properties), 1);
    assert_eq!(properties, expected);
    let mut odd = Properties::new();
    odd.set("session_id", json!("0197d0a0-8f5c-7f2a-b0e3-2d7e0d2b3b1a"));
    odd.set("repetition_guard", json!("sometimes"));
    odd.set("context_cap_source", json!("chat"));
    odd.set("kernel_environment", json!("minimal"));
    odd.set("sandbox_mode", json!("/home/me/project"));
    sanitize("agent started", &mut odd);
    let mut fallen = Properties::new();
    fallen.set("session_id", json!("0197d0a0-8f5c-7f2a-b0e3-2d7e0d2b3b1a"));
    fallen.set("repetition_guard", json!("reasoning"));
    fallen.set("context_cap_source", json!("none"));
    fallen.set("kernel_environment", json!("inherit"));
    fallen.set("sandbox_mode", json!("off"));
    assert_eq!(odd, fallen);
}

/// The runtime behaviours ride the run and session events as counts.
#[test]
fn run_and_session_events_carry_the_runtime_behaviour_counts() {
    let mut run = Properties::new();
    run.set("session_id", json!("0197d0a0-8f5c-7f2a-b0e3-2d7e0d2b3b1a"));
    run.set("outcome", json!("success"));
    run.set("duration_ms", json!(5u64));
    run.set("fallback_model_switch_count", json!(1u64));
    run.set("repetition_guard_trip_count", json!(1u64));
    run.set("empty_turn_retry_count", json!(2u64));
    let expected = run.clone();
    assert_eq!(sanitize("agent run completed", &mut run), 0);
    assert_eq!(run, expected);

    let mut ended = Properties::new();
    ended.set("session_id", json!("0197d0a0-8f5c-7f2a-b0e3-2d7e0d2b3b1a"));
    ended.set("duration_ms", json!(5u64));
    for key in [
        "fallback_model_switch_count",
        "repetition_guard_trip_count",
        "length_continuation_count",
        "harness_enable_count",
        "harness_disable_count",
        "refine_preview_count",
        "refine_plan_run_count",
        "artifact_present_count",
        "empty_turn_retry_count",
        "tool_intent_recovery_count",
        "messaging_stats_read_count",
        "path_watch_register_count",
        "cwd_change_count",
        "package_harness_entry_count",
    ] {
        ended.set(key, json!(2u64));
    }
    let expected = ended.clone();
    ended.set("harness_entry", json!("global:subagent:reviewer")); // not catalogued
    assert_eq!(sanitize("agent session ended", &mut ended), 1);
    assert_eq!(ended, expected);
}

/// The interactive client's new adoption counters ride `tui exit`.
#[test]
fn tui_exit_carries_the_switch_fork_and_plan_counts() {
    let mut properties = Properties::new();
    properties.set("exit_reason", json!("ctrl_d"));
    properties.set("turn_active", json!(false));
    for key in [
        "tui_session_switch_count",
        "tui_fork_replace_count",
        "tui_clone_replace_count",
        "tui_plan_key_count",
        "tui_plan_flag_count",
    ] {
        properties.set(key, json!(1u64));
    }
    properties.set("tui_vim_mode", json!(true));
    properties.set("tui_status_line", json!(false));
    let expected = properties.clone();
    assert_eq!(sanitize("tui exit", &mut properties), 0);
    assert_eq!(properties, expected);
}

#[test]
fn cli_command_used_carries_only_its_vocabulary() {
    assert_eq!(lookup("cli command used").map(|rule| rule.since), Some(4));
    let mut properties = Properties::new();
    properties.set("command", json!("name"));
    properties.set("outcome", json!("ok"));
    properties.set("created", json!(true));
    let expected = properties.clone();
    properties.set("session_name", json!("my secret project")); // not catalogued
    assert_eq!(sanitize("cli command used", &mut properties), 1);
    assert_eq!(properties, expected);
    let mut odd = Properties::new();
    odd.set("command", json!("rm -rf"));
    odd.set("outcome", json!("exploded"));
    sanitize("cli command used", &mut odd);
    let mut fallen = Properties::new();
    fallen.set("command", json!("unknown"));
    fallen.set("outcome", json!("unknown"));
    assert_eq!(odd, fallen);
}

#[test]
fn acp_session_load_carries_only_its_outcome() {
    assert_eq!(lookup("acp session load").map(|rule| rule.since), Some(4));
    let mut properties = Properties::new();
    properties.set("outcome", json!("loaded"));
    let expected = properties.clone();
    properties.set("session_id", json!("0197d0a0-8f5c-7f2a-b0e3-2d7e0d2b3b1a")); // not catalogued
    properties.set("cwd", json!("/home/someone/project")); // not catalogued
    assert_eq!(sanitize("acp session load", &mut properties), 2);
    assert_eq!(properties, expected);
    let mut odd = Properties::new();
    odd.set("outcome", json!("partially"));
    sanitize("acp session load", &mut odd);
    assert_eq!(odd.get("outcome"), Some(&json!("failed")));
}

#[test]
fn sanitize_passes_uncatalogued_events_through() {
    let mut properties = Properties::new();
    properties.set("anything", json!("kept"));
    assert_eq!(sanitize("a future event", &mut properties), 0);
    assert_eq!(properties.get("anything"), Some(&json!("kept")));
}

#[test]
fn uuid_shape_and_string_caps() {
    assert!(is_uuid("0197d0a0-8f5c-7f2a-b0e3-2d7e0d2b3b1a"));
    assert!(!is_uuid("not-a-uuid"));
    assert!(!is_uuid("0197d0a0-8f5c-7f2a-b0e3-2d7e0d2b3b1"));
    assert_eq!(cap_string("abcdef", 3), "abc");
    let capped = cap_string("private tool text", 7);
    assert_eq!(capped, "private");
}

#[test]
fn sanitize_normalizes_computer_use_session_started() {
    let mut properties = Properties::new();
    properties.set("platform", json!("windows")); // out of vocabulary
    properties.set("app_name", json!("private app")); // not a catalogued property
    let adjusted = sanitize("computer_use_session_started", &mut properties);
    assert_eq!(properties.get("platform"), Some(&json!("unknown")));
    assert!(properties.get("app_name").is_none(), "unknown key dropped");
    assert_eq!(adjusted, 2, "one fallback + one dropped key");
}

#[test]
fn sanitize_normalizes_dream_run() {
    let mut properties = Properties::new();
    properties.set("subcommand", json!("loop"));
    properties.set("task", json!("circle-packing"));
    properties.set("outcome", json!("completed"));
    properties.set("rollouts", json!(4u64));
    properties.set("probes", json!(131u64));
    properties.set("improved", json!(true));
    properties.set("duration_ms", json!(2_400u64));
    assert_eq!(sanitize("dream_run", &mut properties), 0);
    // No free string rides the event: an out-of-vocabulary subcommand,
    // task or outcome falls back and an uncatalogued key is dropped.
    let mut properties = Properties::new();
    properties.set("subcommand", json!("frobnicate"));
    properties.set("task", json!("/home/user/secret"));
    properties.set("outcome", json!("exploded"));
    properties.set("rollouts", json!(0u64));
    properties.set("probes", json!(0u64));
    properties.set("improved", json!(false));
    properties.set("duration_ms", json!(1u64));
    properties.set("seed", json!(7u64));
    assert_eq!(sanitize("dream_run", &mut properties), 4);
    assert_eq!(properties.get("subcommand"), Some(&json!("unknown")));
    assert_eq!(properties.get("task"), Some(&json!("unknown")));
    assert_eq!(properties.get("outcome"), Some(&json!("failed")));
    assert!(properties.get("seed").is_none());
}

#[test]
fn sanitize_normalizes_workspace_trust_decision() {
    assert_eq!(
        lookup("workspace_trust_decision").map(|rule| rule.since),
        Some(4)
    );
    let mut properties = Properties::new();
    properties.set("source", json!("prompt"));
    properties.set("decision", json!("trusted"));
    properties.set("content_changed", json!(false));
    assert_eq!(sanitize("workspace_trust_decision", &mut properties), 0);
    // No path or content rides the event.
    let mut properties = Properties::new();
    properties.set("source", json!("/home/user/repo"));
    properties.set("decision", json!("maybe"));
    properties.set("content_changed", json!(true));
    properties.set("workspace", json!("/home/user/repo"));
    assert_eq!(sanitize("workspace_trust_decision", &mut properties), 3);
    assert_eq!(properties.get("source"), Some(&json!("unknown")));
    assert_eq!(properties.get("decision"), Some(&json!("unknown")));
    assert!(properties.get("workspace").is_none());
}

#[test]
fn sanitize_normalizes_anthropic_shared_auth() {
    let mut properties = Properties::new();
    for (key, value) in [
        ("source", json!("refreshed")),
        ("refreshed", json!(1u64)),
        ("failed", json!(0u64)),
        ("migrated", json!(1u64)),
        ("recovered", json!(2u64)),
        ("rotated", json!(0u64)),
        ("polled", json!(3u64)),
        ("poll_failed", json!(1u64)),
        ("quota_routed", json!(2u64)),
        ("blocked", json!(1u64)),
        ("sticky_assigned", json!(4u64)),
        ("sticky_migrated", json!(1u64)),
    ] {
        properties.set(key, value);
    }
    assert_eq!(sanitize("anthropic_shared_auth", &mut properties), 0);
    properties.set("source", json!("keychain"));
    properties.set("account_id", json!("acct"));
    assert_eq!(sanitize("anthropic_shared_auth", &mut properties), 2);
    assert_eq!(properties.get("source"), Some(&json!("unknown")));
    assert!(properties.get("account_id").is_none());
}

#[test]
fn sanitize_normalizes_dream_session_run() {
    let mut properties = Properties::new();
    for (key, value) in [
        ("kind", json!("experiment")),
        ("surface", json!("command")),
        ("task", json!("autocorrelation")),
        ("outcome", json!("cancelled")),
        ("llm_proposer", json!(true)),
        ("llm_dreamer", json!(false)),
        ("seeds", json!(3u64)),
        ("improved", json!(false)),
        ("duration_ms", json!(9_000u64)),
    ] {
        properties.set(key, value);
    }
    assert_eq!(sanitize("dream_session_run", &mut properties), 0);
    properties.set("kind", json!("loop"));
    properties.set("outcome", json!("exploded"));
    properties.set("model", json!("anthropic/x"));
    assert_eq!(sanitize("dream_session_run", &mut properties), 3);
    assert_eq!(properties.get("kind"), Some(&json!("unknown")));
    assert_eq!(properties.get("outcome"), Some(&json!("failed")));
    assert!(properties.get("model").is_none());
}

#[test]
fn sanitize_normalizes_computer_use_action() {
    // The ok shape: a null error code stays null (nullable rule).
    let mut properties = Properties::new();
    properties.set("action", json!("click"));
    properties.set("outcome", json!("ok"));
    properties.set("error_code", Value::Null); // null when outcome=ok
    properties.set("duration_ms", json!(45u64));
    assert_eq!(sanitize("computer_use_action", &mut properties), 0);
    assert_eq!(properties.get("error_code"), Some(&Value::Null));
    // The error shape: a frozen code passes unchanged.
    let mut properties = Properties::new();
    properties.set("action", json!("type_text"));
    properties.set("outcome", json!("error"));
    properties.set("error_code", json!("ELEMENT_STALE"));
    properties.set("duration_ms", json!(7u64));
    assert_eq!(sanitize("computer_use_action", &mut properties), 0);
    assert_eq!(properties.get("error_code"), Some(&json!("ELEMENT_STALE")));
    // Out-of-vocabulary action, outcome, and error code fall back;
    // duration clamps to the shared duration cap. No free string
    // rides the event: every property is a fixed vocabulary or a
    // clamped number.
    // The activate action round-trips (App.activate telemetry).
    let mut properties = Properties::new();
    properties.set("action", json!("activate"));
    properties.set("outcome", json!("ok"));
    properties.set("error_code", Value::Null);
    properties.set("duration_ms", json!(12u64));
    assert_eq!(sanitize("computer_use_action", &mut properties), 0);
    assert_eq!(properties.get("action"), Some(&json!("activate")));
    // Out-of-vocabulary action, outcome, and error code fall back;
    // duration clamps to the shared duration cap. No free string
    // rides the event: every property is a fixed vocabulary or a
    // clamped number.
    let mut properties = Properties::new();
    properties.set("action", json!("launch_app"));
    properties.set("outcome", json!("cancelled"));
    properties.set("error_code", json!("EXFIL_ATTEMPT"));
    properties.set("duration_ms", json!(u64::MAX));
    let adjusted = sanitize("computer_use_action", &mut properties);
    assert_eq!(properties.get("action"), Some(&json!("unknown")));
    assert_eq!(properties.get("outcome"), Some(&json!("error")));
    assert_eq!(properties.get("error_code"), Some(&json!("unknown")));
    assert_eq!(
        properties.get("duration_ms"),
        Some(&json!(31_536_000_000u64))
    );
    assert_eq!(adjusted, 4, "three fallbacks + one clamp");
}

#[test]
fn primitive_map_allows_only_primitives() {
    let mut timings = Properties::new();
    timings.set("daemon_ready", json!(120));
    let mut nested = Properties::new();
    nested.set_map("phase_timings", &timings);
    let mut properties = Properties::new();
    properties.set("duration_ms", json!(200));
    properties.merge(&nested);
    properties.set("execution_mode", json!("interactive"));
    let _ = sanitize("startup", &mut properties);
    assert!(properties.get("phase_timings").is_some());
}
