//! The `ctx.*` host requests the bundled `ctx` skill sends.

use std::collections::{BTreeSet, HashMap};
use std::sync::Arc;

use anyhow::{Context as _, bail};
use pa_core::kernel::shared::{HostRequestHandlers, host_handler};
use serde_json::{Value, json};

use crate::message::{self, Kind};
use crate::session::ContextSession;
use crate::transform;

/// `ctx.status`.
pub(crate) const STATUS_REQUEST: &str = "ctx.status";
/// `ctx.reduce`.
pub(crate) const REDUCE_REQUEST: &str = "ctx.reduce";
/// `ctx.expand`.
pub(crate) const EXPAND_REQUEST: &str = "ctx.expand";
/// `ctx.flush`.
pub(crate) const FLUSH_REQUEST: &str = "ctx.flush";

/// The most tags one `ctx.reduce` accepts.
const MAX_REDUCE: usize = 200;
/// The most characters `ctx.expand` returns (~15k tokens).
const EXPAND_CHARS: usize = 60_000;

/// The tags of a `"3-5,9"` spec.
pub(crate) fn parse_spec(spec: &str) -> anyhow::Result<BTreeSet<u32>> {
    let mut tags = BTreeSet::new();
    for part in spec
        .split(',')
        .map(str::trim)
        .filter(|part| !part.is_empty())
    {
        let number = |text: &str| -> anyhow::Result<u32> {
            text.trim()
                .trim_matches('§')
                .parse()
                .with_context(|| format!("ctx.reduce: {text:?} is not a tag number"))
        };
        match part.split_once('-') {
            Some((start, end)) => {
                let (start, end) = (number(start)?, number(end)?);
                if start > end {
                    bail!("ctx.reduce: range {part} runs backwards");
                }
                if usize::try_from(end - start).unwrap_or(usize::MAX) >= MAX_REDUCE {
                    bail!("ctx.reduce: range {part} is too wide; name the outputs you used");
                }
                tags.extend(start..=end);
            }
            None => {
                tags.insert(number(part)?);
            }
        }
    }
    if tags.is_empty() {
        bail!("ctx.reduce needs tags, like \"3-5,9\"");
    }
    if tags.len() > MAX_REDUCE {
        bail!("ctx.reduce accepts at most {MAX_REDUCE} tags at once");
    }
    Ok(tags)
}

/// `ctx.status`.
pub(crate) fn status(session: &ContextSession) -> Value {
    let snapshot = session.snapshot();
    let state = session
        .state
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clone();
    let report = snapshot.map(|snapshot| snapshot.report).unwrap_or_default();
    // Before the first request no report exists; the session's model window stands in.
    let window = if report.window == 0 {
        session.window
    } else {
        report.window
    };
    let mut biggest = report.outputs.clone();
    biggest.sort_by(|a, b| b.tokens.cmp(&a.tokens).then(a.tag.cmp(&b.tag)));
    json!({
        "usageTokens": report.usage,
        "window": window,
        "usagePercent": (report.share() * 1000.0).round() / 10.0,
        "note": "usage is as of the last request; queuedTokens frees on the next permitted rewrite",
        "queuedTokens": ContextSession::queued_tokens(&state, Some(&report)),
        "tags": state.last_tag,
        "dropped": state.dropped.len(),
        "queued": state.queued.iter().collect::<Vec<_>>(),
        "compartments": state.compartments.len(),
        "appliedCompartments": state.applied,
        "historian": {
            "enabled": session.has_historian(),
            "running": session.historian_running(),
            "runs": state.historian.runs,
            "failures": state.historian.failures,
            "lastError": state.historian.last_error,
        },
        "biggestOutputs": biggest.iter().take(10).map(|output| json!({
            "tag": output.tag,
            "tokens": output.tokens,
            "preview": output.preview,
        })).collect::<Vec<_>>(),
        "protectedTags": report.newest_tags,
        "thresholds": {
            "applyPercent": transform::execute_share() * 100.0,
            "historianPercent": transform::historian_trigger() * 100.0,
            "emergencyPercent": transform::FORCE * 100.0,
        },
    })
}

/// `ctx.reduce`: queue drops for the next permitted request.
pub(crate) fn reduce(session: &ContextSession, data: &Value) -> anyhow::Result<Value> {
    let spec = data
        .get("tags")
        .and_then(Value::as_str)
        .context("ctx.reduce needs a string `tags`, like \"3-5,9\"")?;
    let wanted = parse_spec(spec)?;
    let protected: BTreeSet<u32> = session
        .snapshot()
        .map(|snapshot| snapshot.report.newest_tags.into_iter().collect())
        .unwrap_or_default();
    let (queued, skipped) = session.update(|state| {
        let mut queued = Vec::new();
        let mut skipped = Vec::new();
        let keys: HashMap<u32, &str> = state
            .tags
            .iter()
            .map(|(key, tag)| (*tag, key.as_str()))
            .collect();
        for tag in wanted {
            let key = keys.get(&tag).copied();
            let reason = match key {
                None => Some("unknown"),
                Some(key) if !key.starts_with("t:") => {
                    Some("user message: kept, it carries the user's instructions")
                }
                Some(_) if protected.contains(&tag) => Some("protected"),
                Some(_) if state.dropped.contains(&tag) => Some("already dropped"),
                Some(_) if state.queued.contains(&tag) => Some("already queued"),
                Some(_) => None,
            };
            if let Some(reason) = reason {
                skipped.push(json!({ "tag": tag, "reason": reason }));
            } else {
                state.queued.insert(tag);
                queued.push(tag);
            }
        }
        (queued, skipped)
    });
    Ok(json!({
        "queued": queued,
        "skipped": skipped,
        "note": "queued only: nothing is dropped and the context usage does not change yet",
        "appliesWhen": "the next request with a cold prompt cache (first after a restart, or idle past the cache lifetime: an hour for a subscription main conversation, 5 minutes otherwise), at 65% usage, or after ctx.flush()",
    }))
}

/// `ctx.expand`: one item's original text, or a tag range's raw transcript.
pub(crate) fn expand(session: &ContextSession, data: &Value) -> anyhow::Result<Value> {
    let snapshot = session
        .snapshot()
        .context("ctx.expand: no request has run in this session yet")?;
    let raw = snapshot.raw.as_slice();
    let keys = message::keys(raw);
    let state = session
        .state
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clone();
    let index_of = |tag: u32| -> anyhow::Result<usize> {
        let key = state
            .key_of(tag)
            .with_context(|| format!("ctx.expand: no tag §{tag}§"))?;
        keys.iter()
            .position(|candidate| candidate.as_deref() == Some(key))
            .with_context(|| format!("ctx.expand: §{tag}§ is no longer in this session's history"))
    };
    let tag_arg = |name: &str| {
        data.get(name)
            .and_then(Value::as_u64)
            .and_then(|tag| u32::try_from(tag).ok())
    };
    let (start, end) = match (tag_arg("tag"), tag_arg("start"), tag_arg("end")) {
        (Some(tag), _, _) => {
            let index = index_of(tag)?;
            return Ok(json!({ "tag": tag, "text": message::text(&raw[index]) }));
        }
        (None, Some(start), Some(end)) if start <= end => (index_of(start)?, index_of(end)?),
        _ => bail!("ctx.expand needs `tag`, or `start` <= `end`"),
    };
    if start > end {
        bail!(
            "ctx.expand: §{}§ comes after §{}§ in this session's history",
            data["start"],
            data["end"]
        );
    }
    let tags: Vec<Option<u32>> = raw[start..=end]
        .iter()
        .zip(&keys[start..=end])
        .map(|(message, key)| match (message::kind(message), key) {
            (Kind::User | Kind::ToolResult, Some(key)) => state.tags.get(key).copied(),
            _ => None,
        })
        .collect();
    let text = transform::transcript(&raw[start..=end], &tags, usize::MAX);
    let truncated = text.chars().nth(EXPAND_CHARS).is_some();
    let text: String = if truncated {
        let mut cut: String = text.chars().take(EXPAND_CHARS).collect();
        cut.push_str("\n[truncated: expand a narrower range]");
        cut
    } else {
        text
    };
    Ok(json!({ "text": text, "truncated": truncated }))
}

/// `ctx.flush`: apply queued work on the next request (one cache rebuild).
pub(crate) fn flush(session: &ContextSession) -> Value {
    let (queued, folds) = session.update(|state| {
        let queued = state.queued.len();
        let folds = state.compartments.len().saturating_sub(state.applied);
        if queued + folds > 0 {
            state.flush_requested = true;
        }
        (queued, folds)
    });
    if queued + folds == 0 {
        return json!({ "queued": 0, "folds": 0, "note": "nothing queued or folded; nothing to flush" });
    }
    json!({
        "queued": queued,
        "folds": folds,
        "appliesOn": "the next request (it costs one prompt-cache rebuild)"
    })
}

/// One request's synchronous handler.
type Handler = fn(&ContextSession, &Value) -> anyhow::Result<Value>;

/// Register every `ctx.*` request for `session`.
pub(crate) fn register(session: &Arc<ContextSession>, handlers: &mut HostRequestHandlers) {
    let entries: [(&'static str, Handler); 4] = [
        (STATUS_REQUEST, |session, _| Ok(status(session))),
        (REDUCE_REQUEST, reduce),
        (EXPAND_REQUEST, expand),
        (FLUSH_REQUEST, |session, _| Ok(flush(session))),
    ];
    for (request, run) in entries {
        let session = Arc::clone(session);
        handlers.register(
            request,
            host_handler(move |payload| {
                let session = Arc::clone(&session);
                async move { run(&session, &payload.data) }
            }),
        );
    }
}
