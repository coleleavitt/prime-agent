//! pi's whole request for representative conversations, against the
//! plugin's own output (`tests/fixtures/golden/pi_requests.json`, recorded
//! by `generate_requests.ts` from pi's provider entry point).

use std::collections::BTreeMap;

use anthropic::claude_code::{stainless_arch, stainless_os};
use pa_ai::request_hooks::{CallerOptions, RequestSource};
use pa_ai::types::{Context, ModelThinkingLevel, ThinkingBudgets};
use serde_json::Value;

use super::*;
use crate::pi::settings::request_settings;

pub(crate) fn golden() -> Value {
    serde_json::from_str(include_str!(
        "../../../tests/fixtures/golden/pi_requests.json"
    ))
    .expect("the golden parses")
}

/// A golden case's conversation, options, settings and identity.
pub(crate) struct Case {
    pub(crate) name: String,
    pub(crate) model: String,
    pub(crate) context: Context,
    pub(crate) options: CallerOptions,
    pub(crate) settings: RequestSettings,
    pub(crate) identity: ShapeIdentity,
    pub(crate) token: String,
    pub(crate) body_text: String,
    pub(crate) headers: BTreeMap<String, String>,
}

impl Case {
    pub(crate) fn source(&self) -> RequestSource<'_> {
        RequestSource {
            context: &self.context,
            options: &self.options,
            session_id: None,
            // The plugin's goldens: its plain five-minute breakpoints.
            origin: None,
            cache_retention: pa_ai::types::CacheRetention::Short,
        }
    }
}

pub(crate) fn cases() -> Vec<Case> {
    golden()["cases"]
        .as_array()
        .expect("cases")
        .iter()
        .map(|case| {
            let options = &case["options"];
            let mut headers: BTreeMap<String, String> = case["headers"]
                .as_object()
                .expect("headers")
                .iter()
                .map(|(name, value)| (name.clone(), value.as_str().unwrap_or_default().to_string()))
                .collect();
            // The plugin maps process.platform/arch as these map Rust's.
            headers.insert("x-stainless-os".to_string(), stainless_os().to_string());
            headers.insert("x-stainless-arch".to_string(), stainless_arch().to_string());
            Case {
                name: case["name"].as_str().expect("a name").to_string(),
                model: case["model"].as_str().expect("a model").to_string(),
                context: serde_json::from_value(case["context"].clone()).expect("a context"),
                options: CallerOptions {
                    reasoning: serde_json::from_value::<Option<ModelThinkingLevel>>(
                        options.get("reasoning").cloned().unwrap_or(Value::Null),
                    )
                    .expect("a reasoning level"),
                    thinking_budgets: options.get("thinkingBudgets").map(|budgets| {
                        serde_json::from_value::<ThinkingBudgets>(budgets.clone()).expect("budgets")
                    }),
                    max_tokens: options.get("maxTokens").and_then(Value::as_u64),
                },
                settings: request_settings(case["settings"].as_object().expect("settings")),
                identity: ShapeIdentity {
                    device_id: case["identity"]["deviceId"].as_str().map(str::to_string),
                    account_uuid: case["identity"]["accountUuid"].as_str().map(str::to_string),
                    session_id: case["identity"]["sessionId"]
                        .as_str()
                        .expect("a session id")
                        .to_string(),
                },
                token: case["token"].as_str().expect("a token").to_string(),
                body_text: case["bodyText"].as_str().expect("a body").to_string(),
                headers,
            }
        })
        .collect()
}

pub(crate) fn version() -> String {
    golden()["version"].as_str().expect("a version").to_string()
}

#[test]
fn the_system_prompt_splits_on_pi_s_documentation_paragraph() {
    assert_eq!(
        split_system_prompt("Identity.\n\n\nPi documentation: here\n\nRules."),
        (
            Some("Identity.\n\nRules.".to_string()),
            "Pi documentation: here".to_string()
        )
    );
    assert_eq!(
        split_system_prompt("An unknown\n\nprompt."),
        (None, "An unknown\n\nprompt.".to_string())
    );
    assert_eq!(
        split_system_prompt("Pi documentation only"),
        (None, "Pi documentation only".to_string())
    );
}

#[test]
fn tool_ids_are_sanitized_per_utf16_unit() {
    assert_eq!(sanitize_tool_id(""), "tool_call_unknown");
    assert_eq!(sanitize_tool_id("call_1|fc 1"), "call_1_fc_1");
    assert_eq!(sanitize_tool_id("a\u{1F600}b"), "a__b");
    assert_eq!(sanitize_tool_id(&"x".repeat(300)).len(), 256);
}

#[test]
fn openai_reasoning_signatures_are_recognized() {
    assert!(is_openai_reasoning_signature(Some("gAAAAB")));
    assert!(is_openai_reasoning_signature(Some(
        r#"{"type":"reasoning","id":"rs_1","encrypted_content":"gAAAAx"}"#
    )));
    assert!(!is_openai_reasoning_signature(Some(
        r#"{"type":"reasoning"}"#
    )));
    assert!(!is_openai_reasoning_signature(Some("EqQB")));
    assert!(!is_openai_reasoning_signature(None));
}

/// anthropic-auth #815: thinking is replayed only under the signature of
/// the model it goes to; nothing else becomes assistant text. The live
/// 2026-11-21 session had 49 GLM-5 `reasoning_content` blocks (85k
/// characters) going to Claude as its own text on every request.
#[test]
fn only_the_target_model_s_signed_thinking_is_replayed() {
    let turn = |provider: &str, api: &str, model: &str, signature: Option<&str>| {
        let mut thinking = serde_json::json!({ "type": "thinking", "thinking": "I reason." });
        if let Some(signature) = signature {
            thinking["thinkingSignature"] = signature.into();
        }
        serde_json::from_value::<Message>(serde_json::json!({
            "role": "assistant",
            "content": [thinking, { "type": "text", "text": "Answer." }],
            "api": api, "provider": provider, "model": model,
            "usage": { "input": 0, "output": 0, "cacheRead": 0, "cacheWrite": 0, "totalTokens": 0,
                       "cost": { "input": 0, "output": 0, "cacheRead": 0, "cacheWrite": 0, "total": 0 } },
            "stopReason": "stop", "timestamp": 0
        }))
        .expect("an assistant message")
    };
    let target = "claude-opus-5-5";
    let blocks = |message: Message| {
        convert_messages(&[message], target)[0]["content"]
            .as_array()
            .expect("content blocks")
            .clone()
    };
    let answer_only = vec![serde_json::json!({ "type": "text", "text": "Answer." })];

    let own = blocks(turn(
        "anthropic",
        "anthropic-messages",
        target,
        Some("EqQB"),
    ));
    assert_eq!(
        own[0],
        serde_json::json!({ "type": "thinking", "thinking": "I reason.", "signature": "EqQB" })
    );
    for (provider, api, model, signature) in [
        (
            "glm5",
            "openai-completions",
            "glm-5",
            Some("reasoning_content"),
        ),
        (
            "anthropic",
            "anthropic-messages",
            "claude-opus-4-6",
            Some("EqQB"),
        ),
        ("anthropic", "anthropic-messages", target, None),
        ("anthropic", "anthropic-messages", target, Some("gAAAAB")),
    ] {
        assert_eq!(
            blocks(turn(provider, api, model, signature)),
            answer_only,
            "{provider}/{model} {signature:?}"
        );
    }
}

/// Every `cache_control` object in `value`.
fn markers(value: &Value) -> Vec<Value> {
    match value {
        Value::Array(items) => items.iter().flat_map(markers).collect(),
        Value::Object(map) => map
            .iter()
            .flat_map(|(key, item)| {
                if key == "cache_control" {
                    vec![item.clone()]
                } else {
                    markers(item)
                }
            })
            .collect(),
        _ => Vec::new(),
    }
}

/// With the plugin's `/claude-cache` off, the breakpoints carry the
/// lifetime pa-ai's policy chose: an hour for a subscriber's main
/// conversation, none at all when caching is disabled.
#[test]
fn breakpoints_carry_the_policy_s_lifetime() {
    let case = cases()
        .into_iter()
        .find(|case| !case.settings.cache_enabled)
        .expect("a case with the plugin's cache off");
    let build = |retention| {
        build_request(
            &case.model,
            &RequestSource {
                cache_retention: retention,
                origin: Some(pa_ai::types::RequestOrigin::MainThread),
                ..case.source()
            },
            case.settings,
            &case.identity,
            &version(),
            None,
        )
        .body
    };
    let hour = markers(&build(CacheRetention::Long));
    assert!(!hour.is_empty());
    assert!(
        hour.iter()
            .all(|marker| *marker == serde_json::json!({"type": "ephemeral", "ttl": "1h"})),
        "{hour:?}"
    );
    let short = markers(&build(CacheRetention::Short));
    assert!(
        short
            .iter()
            .all(|marker| *marker == serde_json::json!({"type": "ephemeral"})),
        "{short:?}"
    );
    assert_eq!(markers(&build(CacheRetention::None)), Vec::<Value>::new());
}
