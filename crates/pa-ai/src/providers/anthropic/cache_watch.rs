//! Why a request's prompt cache broke (Claude Code 2.1.328's
//! `[PROMPT CACHE]` check and its `tengu_prompt_cache_break` causes,
//! `chunk-k90mh50x.js`): each conversation request's wire body is
//! fingerprinted (system blocks, each tool, model, betas, the request
//! parameters that key the cache, each message; `cache_control` markers
//! left out, since they move with every request), and when a request reads
//! clearly less from the cache than the conversation's previous one, the
//! two fingerprints say what changed: the system prompt, the tools (by
//! name), the model, the betas, the parameters, the cache lifetime, or the
//! message history (with the first rewritten message). With nothing
//! changed the gap since the previous reply names an expired lifetime, and
//! a short gap a cache the server dropped.
//!
//! Two additions over Claude Code's check:
//! - **Account.** The cache belongs to the organization the request is
//!   billed to. A request whose `metadata.user_id` names another account
//!   (the shared store moved the session to another login) starts with an
//!   empty cache: `account_changed`.
//! - **Content shape.** A user turn whose `content` is a string is the same
//!   prompt as that string in one text block. The breakpoint on the last
//!   user turn turns its string into such a block, so the request after it
//!   sends the same turn as a string again; that is not a rewrite.

use std::collections::VecDeque;
use std::hash::{DefaultHasher, Hash, Hasher};
use std::sync::Mutex;

use pa_types::ai::CacheRetention;
use pa_types::sync::MutexExt;
use serde_json::Value;

/// The body keys besides system, tools, model and messages whose change
/// rewrites the cache (thinking, effort, fast mode, tool choice, context
/// management).
const PARAM_KEYS: [&str; 5] = [
    "thinking",
    "output_config",
    "speed",
    "tool_choice",
    "context_management",
];
/// A drop counts as a break below this share of the previous read
/// (Claude Code's `0.95`)...
const BREAK_SHARE_PERCENT: u64 = 95;
/// ...and by at least this many tokens.
const BREAK_MIN_TOKENS: u64 = 2_000;
/// The conversations remembered (one per session and origin).
const REMEMBERED: usize = 32;

/// What a request sent, as far as the cache is keyed on it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Fingerprint {
    system: u64,
    tools: Vec<(String, u64)>,
    model: String,
    betas: Vec<String>,
    params: u64,
    /// The account the request is billed to (`metadata.user_id`).
    account: u64,
    messages: Vec<u64>,
    retention: CacheRetention,
}

/// A request's token usage.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) struct CacheUsage {
    pub(crate) input: u64,
    pub(crate) cache_read: u64,
    pub(crate) cache_write: u64,
}

/// A detected break.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub(crate) struct CacheBreak {
    /// What changed, or why nothing did.
    pub(crate) causes: Vec<&'static str>,
    /// The first message that differs from the previous request's.
    pub(crate) first_changed_message: Option<usize>,
    /// How many messages the previous request and this one sent.
    pub(crate) previous_messages: usize,
    pub(crate) messages: usize,
    pub(crate) added_tools: Vec<String>,
    pub(crate) removed_tools: Vec<String>,
    pub(crate) changed_tools: Vec<String>,
    pub(crate) added_betas: Vec<String>,
    pub(crate) removed_betas: Vec<String>,
    pub(crate) previous_cache_read: u64,
    /// Since the previous request finished.
    pub(crate) gap_ms: i64,
}

#[derive(Debug, Clone)]
struct Prior {
    fingerprint: Fingerprint,
    cache_read: u64,
    finished_ms: i64,
}

/// `value`'s hash with every `cache_control` key left out.
fn hash_without_markers(value: &Value, hasher: &mut DefaultHasher) {
    match value {
        Value::Null => 0u8.hash(hasher),
        Value::Bool(flag) => (1u8, flag).hash(hasher),
        Value::Number(number) => (2u8, number.to_string()).hash(hasher),
        Value::String(text) => (3u8, text).hash(hasher),
        Value::Array(items) => {
            (4u8, items.len()).hash(hasher);
            for item in items {
                hash_without_markers(item, hasher);
            }
        }
        Value::Object(map) => {
            5u8.hash(hasher);
            for (key, item) in map {
                if key == "cache_control" {
                    continue;
                }
                key.hash(hasher);
                hash_without_markers(item, hasher);
            }
        }
    }
}

/// One message's digest: its string `content` as the one text block it
/// stands for, so the breakpoint's string-to-block wrap reads as the same
/// message.
fn message_digest(message: &Value) -> u64 {
    match message.get("content") {
        Some(Value::String(text)) => {
            let mut block = message.clone();
            block["content"] = serde_json::json!([{ "type": "text", "text": text }]);
            digest(Some(&block))
        }
        _ => digest(Some(message)),
    }
}

/// The account a request is billed to: `metadata.user_id`, or the
/// `account_uuid` inside it when it is Claude Code's JSON form (whose
/// device and session ids may change with the account alone).
fn account_digest(payload: &Value) -> u64 {
    let Some(user_id) = payload
        .get("metadata")
        .and_then(|metadata| metadata.get("user_id"))
    else {
        return digest(None);
    };
    let account = user_id
        .as_str()
        .and_then(|text| serde_json::from_str::<Value>(text).ok())
        .and_then(|parsed| parsed.get("account_uuid").cloned());
    digest(Some(account.as_ref().unwrap_or(user_id)))
}

fn digest(value: Option<&Value>) -> u64 {
    let mut hasher = DefaultHasher::new();
    if let Some(value) = value {
        hash_without_markers(value, &mut hasher);
    }
    hasher.finish()
}

/// The fingerprint of a request about to be sent: its JSON `payload` (the
/// body as sent), its `headers`, and the cache lifetime it asked for.
pub(crate) fn fingerprint(
    payload: &Value,
    headers: &[(String, String)],
    retention: CacheRetention,
) -> Fingerprint {
    let tools = payload
        .get("tools")
        .and_then(Value::as_array)
        .map(|tools| {
            tools
                .iter()
                .map(|tool| {
                    let name = tool
                        .get("name")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_string();
                    (name, digest(Some(tool)))
                })
                .collect()
        })
        .unwrap_or_default();
    let mut betas: Vec<String> = headers
        .iter()
        .filter(|(name, _)| name.eq_ignore_ascii_case("anthropic-beta"))
        .flat_map(|(_, value)| value.split(','))
        .map(|beta| beta.trim().to_string())
        .filter(|beta| !beta.is_empty())
        .collect();
    betas.sort();
    betas.dedup();
    let mut params = DefaultHasher::new();
    for key in PARAM_KEYS {
        key.hash(&mut params);
        hash_without_markers(payload.get(key).unwrap_or(&Value::Null), &mut params);
    }
    Fingerprint {
        system: digest(payload.get("system")),
        tools,
        model: payload
            .get("model")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string(),
        betas,
        params: params.finish(),
        account: account_digest(payload),
        messages: payload
            .get("messages")
            .and_then(Value::as_array)
            .map(|messages| messages.iter().map(message_digest).collect())
            .unwrap_or_default(),
        retention,
    }
}

fn lifetime_ms(retention: CacheRetention) -> i64 {
    match retention {
        CacheRetention::Long => 60 * 60_000,
        CacheRetention::Short | CacheRetention::None => 5 * 60_000,
    }
}

fn names_only_in(left: &[(String, u64)], right: &[(String, u64)]) -> Vec<String> {
    left.iter()
        .filter(|(name, _)| !right.iter().any(|(other, _)| other == name))
        .map(|(name, _)| name.clone())
        .collect()
}

fn only_in(left: &[String], right: &[String]) -> Vec<String> {
    left.iter()
        .filter(|item| !right.contains(item))
        .cloned()
        .collect()
}

/// Whether `usage` broke the cache `previous_read` built, and why.
fn diagnose(
    prior: &Prior,
    current: &Fingerprint,
    usage: CacheUsage,
    now_ms: i64,
) -> Option<CacheBreak> {
    let threshold = prior.cache_read.saturating_mul(BREAK_SHARE_PERCENT) / 100;
    if usage.cache_read >= threshold || prior.cache_read - usage.cache_read < BREAK_MIN_TOKENS {
        return None;
    }
    let previous = &prior.fingerprint;
    let mut found = CacheBreak {
        previous_cache_read: prior.cache_read,
        gap_ms: now_ms - prior.finished_ms,
        previous_messages: prior.fingerprint.messages.len(),
        messages: current.messages.len(),
        ..CacheBreak::default()
    };
    if previous.system != current.system {
        found.causes.push("system_prompt_changed");
    }
    if previous.tools != current.tools {
        found.added_tools = names_only_in(&current.tools, &previous.tools);
        found.removed_tools = names_only_in(&previous.tools, &current.tools);
        found.changed_tools = current
            .tools
            .iter()
            .filter(|(name, hash)| {
                previous
                    .tools
                    .iter()
                    .any(|(other, other_hash)| other == name && other_hash != hash)
            })
            .map(|(name, _)| name.clone())
            .collect();
        found.causes.push("tools_changed");
    }
    if previous.model != current.model {
        found.causes.push("model_changed");
    }
    if previous.betas != current.betas {
        found.added_betas = only_in(&current.betas, &previous.betas);
        found.removed_betas = only_in(&previous.betas, &current.betas);
        found.causes.push("betas_changed");
    }
    if previous.params != current.params {
        found.causes.push("request_params_changed");
    }
    if previous.retention != current.retention {
        found.causes.push("cache_ttl_changed");
    }
    if previous.account != current.account {
        found.causes.push("account_changed");
    }
    let shared = previous.messages.len().min(current.messages.len());
    let first_changed = (0..shared)
        .find(|index| previous.messages[*index] != current.messages[*index])
        .or_else(|| (current.messages.len() < previous.messages.len()).then_some(shared));
    if let Some(index) = first_changed {
        found.first_changed_message = Some(index);
        found.causes.push("messages_rewritten");
    }
    // A gap past the cache lifetime expires the whole prefix whatever else
    // changed, so it is named even beside a content cause: a one-message
    // helper conversation always differs at message 0, and the expiry is
    // what actually cost the read.
    if found.gap_ms >= lifetime_ms(previous.retention) {
        found.causes.push(match previous.retention {
            CacheRetention::Long => "ttl_expired_1h",
            CacheRetention::Short | CacheRetention::None => "ttl_expired_5m",
        });
    } else if found.causes.is_empty() {
        found.causes.push("likely_server_side");
    }
    Some(found)
}

fn remembered() -> &'static Mutex<VecDeque<(String, Prior)>> {
    static PRIORS: Mutex<VecDeque<(String, Prior)>> = Mutex::new(VecDeque::new());
    &PRIORS
}

/// Record the request `key` (one conversation: its session and origin)
/// just finished, and whether it broke the cache the conversation's
/// previous request built.
pub(crate) fn observe(
    key: &str,
    fingerprint: Fingerprint,
    usage: CacheUsage,
    now_ms: i64,
) -> Option<CacheBreak> {
    let mut priors = remembered().lock_or_recover();
    let index = priors.iter().position(|(known, _)| known == key);
    let found = index.and_then(|index| diagnose(&priors[index].1, &fingerprint, usage, now_ms));
    if let Some(index) = index {
        priors.remove(index);
    }
    priors.push_back((
        key.to_string(),
        Prior {
            fingerprint,
            cache_read: usage.cache_read,
            finished_ms: now_ms,
        },
    ));
    while priors.len() > REMEMBERED {
        priors.pop_front();
    }
    found
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn body(system: &str, tools: &[&str], messages: &[&str]) -> Value {
        json!({
            "model": "claude-opus-5-5",
            "system": [{"type": "text", "text": system, "cache_control": {"type": "ephemeral"}}],
            "tools": tools.iter().map(|name| json!({"name": name, "input_schema": {}})).collect::<Vec<_>>(),
            "messages": messages.iter().map(|text| json!({"role": "user", "content": text})).collect::<Vec<_>>(),
            "thinking": {"type": "adaptive"},
        })
    }

    fn beta(value: &str) -> Vec<(String, String)> {
        vec![("anthropic-beta".to_string(), value.to_string())]
    }

    fn usage(cache_read: u64) -> CacheUsage {
        CacheUsage {
            input: 10,
            cache_read,
            cache_write: 0,
        }
    }

    fn prior(fingerprint: Fingerprint, cache_read: u64) -> Prior {
        Prior {
            fingerprint,
            cache_read,
            finished_ms: 0,
        }
    }

    /// Moving a `cache_control` marker is not a change: the next request
    /// marks a later message and must still match.
    #[test]
    fn markers_do_not_count() {
        let mut marked = body("sys", &["a"], &["one"]);
        marked["messages"][0]["cache_control"] = json!({"type": "ephemeral", "ttl": "1h"});
        assert_eq!(
            fingerprint(&marked, &beta("x"), CacheRetention::Long),
            fingerprint(
                &body("sys", &["a"], &["one"]),
                &beta("x"),
                CacheRetention::Long
            )
        );
    }

    /// A drop under 95% of the previous read (and by 2,000 tokens or more)
    /// is a break; a smaller one is not.
    #[test]
    fn only_a_clear_drop_is_a_break() {
        let print = fingerprint(&body("s", &[], &["a"]), &[], CacheRetention::Short);
        let before = prior(print.clone(), 100_000);
        assert!(diagnose(&before, &print, usage(96_000), 1).is_none());
        assert!(diagnose(&prior(print.clone(), 3_000), &print, usage(1_500), 1).is_none());
        assert!(diagnose(&before, &print, usage(90_000), 1).is_some());
    }

    /// Each change is named, with the tools, betas and first rewritten
    /// message it concerns.
    #[test]
    fn changes_are_named() {
        let before = fingerprint(
            &body("s", &["read", "edit"], &["a", "b", "c"]),
            &beta("one,two"),
            CacheRetention::Long,
        );
        let mut after_body = body("s2", &["read", "bash"], &["a", "B", "c", "d"]);
        after_body["thinking"] = json!({"type": "disabled"});
        let after = fingerprint(&after_body, &beta("two,three"), CacheRetention::Short);
        let found = diagnose(&prior(before, 50_000), &after, usage(0), 1_000).expect("a break");
        assert_eq!(
            found,
            CacheBreak {
                causes: vec![
                    "system_prompt_changed",
                    "tools_changed",
                    "betas_changed",
                    "request_params_changed",
                    "cache_ttl_changed",
                    "messages_rewritten",
                ],
                first_changed_message: Some(1),
                previous_messages: 3,
                messages: 4,
                added_tools: vec!["bash".to_string()],
                removed_tools: vec!["edit".to_string()],
                changed_tools: Vec::new(),
                added_betas: vec!["three".to_string()],
                removed_betas: vec!["one".to_string()],
                previous_cache_read: 50_000,
                gap_ms: 1_000,
            }
        );
    }

    /// A shorter history (a drop, a fold, a compaction) is a rewrite at
    /// its end.
    #[test]
    fn a_shorter_history_is_a_rewrite() {
        let before = fingerprint(&body("s", &[], &["a", "b", "c"]), &[], CacheRetention::Long);
        let after = fingerprint(&body("s", &[], &["a", "b"]), &[], CacheRetention::Long);
        let found = diagnose(&prior(before, 50_000), &after, usage(0), 1).expect("a break");
        assert_eq!(found.causes, ["messages_rewritten"]);
        assert_eq!(found.first_changed_message, Some(2));
    }

    /// A gap past the lifetime names the expiry even beside a rewrite: a
    /// one-message helper conversation differs at message 0 on every call.
    #[test]
    fn an_expired_gap_is_named_beside_a_rewrite() {
        let before = fingerprint(&body("s", &[], &["title one"]), &[], CacheRetention::Short);
        let after = fingerprint(&body("s", &[], &["title two"]), &[], CacheRetention::Short);
        let found = diagnose(&prior(before, 3_735), &after, usage(0), 6 * 60_000).expect("a break");
        assert_eq!(found.causes, ["messages_rewritten", "ttl_expired_5m"]);
    }

    /// With nothing changed, the gap names the expired lifetime, and a gap
    /// inside the lifetime a server-side drop.
    #[test]
    fn an_unchanged_prompt_names_the_lifetime_or_the_server() {
        for (retention, gap_ms, cause) in [
            (CacheRetention::Short, 6 * 60_000, "ttl_expired_5m"),
            (CacheRetention::Long, 61 * 60_000, "ttl_expired_1h"),
            (CacheRetention::Long, 10 * 60_000, "likely_server_side"),
        ] {
            let print = fingerprint(&body("s", &[], &["a"]), &[], retention);
            let found =
                diagnose(&prior(print.clone(), 50_000), &print, usage(0), gap_ms).expect("a break");
            assert_eq!(found.causes, [cause], "{retention:?} after {gap_ms} ms");
        }
    }

    /// The breakpoint wraps the last user turn's string in a text block;
    /// the next request sends that turn as a string again, which is the
    /// same prompt. 2026-11-22 14:22:00: a subagent's break was logged as
    /// `messages_rewritten` at the previous request's last message.
    #[test]
    fn a_marked_string_turn_is_the_same_turn_unmarked() {
        let mut before = body("s", &[], &["task", "notice"]);
        before["messages"][1]["content"] = json!([
            {"type": "text", "text": "notice", "cache_control": {"type": "ephemeral"}}
        ]);
        let mut after = body("s", &[], &["task", "notice", "reply", "next"]);
        after["messages"][2]["role"] = json!("assistant");
        let found = diagnose(
            &prior(fingerprint(&before, &[], CacheRetention::Short), 50_000),
            &fingerprint(&after, &[], CacheRetention::Short),
            usage(0),
            1_000,
        )
        .expect("a break");
        assert_eq!(found.causes, ["likely_server_side"]);
        assert_eq!(found.first_changed_message, None);
        // A changed text is still a rewrite.
        after["messages"][1]["content"] = json!("notice, edited");
        let found = diagnose(
            &prior(fingerprint(&before, &[], CacheRetention::Short), 50_000),
            &fingerprint(&after, &[], CacheRetention::Short),
            usage(0),
            1_000,
        )
        .expect("a break");
        assert_eq!(found.first_changed_message, Some(1));
    }

    /// A request billed to another account (the shared store moved the
    /// session to another login) starts with that organization's empty
    /// cache. 2026-11-22 14:21:56/14:24:52: both of a subagent's breaks
    /// inside the cache lifetime followed such a move by under 4 s.
    #[test]
    fn another_account_is_named() {
        let user = |account: &str, session: &str| {
            let mut payload = body("s", &[], &["a"]);
            payload["metadata"] = json!({
                "user_id": json!({"device_id": "d", "account_uuid": account, "session_id": session}).to_string()
            });
            fingerprint(&payload, &[], CacheRetention::Short)
        };
        let found = diagnose(
            &prior(user("acct-1", "s-1"), 50_000),
            &user("acct-2", "s-2"),
            usage(0),
            1_000,
        )
        .expect("a break");
        assert_eq!(found.causes, ["account_changed"]);
        // The same account under another session id is the same cache.
        let found = diagnose(
            &prior(user("acct-1", "s-1"), 50_000),
            &user("acct-1", "s-2"),
            usage(0),
            1_000,
        )
        .expect("a break");
        assert_eq!(found.causes, ["likely_server_side"]);
    }

    /// The watch remembers each conversation's last request separately.
    #[test]
    fn conversations_are_kept_apart() {
        let print = fingerprint(&body("s", &[], &["a"]), &[], CacheRetention::Short);
        assert!(observe("watch-test-a", print.clone(), usage(80_000), 0).is_none());
        assert!(observe("watch-test-b", print.clone(), usage(0), 0).is_none());
        let found = observe("watch-test-a", print, usage(1_000), 1_000).expect("a break");
        assert_eq!(found.causes, ["likely_server_side"]);
    }
}
