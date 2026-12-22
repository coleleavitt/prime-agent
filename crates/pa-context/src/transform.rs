//! The per-request pipeline: tags, the rebuild permission, compartments,
//! drops, the emergency drop, and the historian's next range. Pure over the
//! messages and the session state, so a request that changes nothing
//! replays the previous request's bytes (the provider's prompt cache).

use std::collections::HashMap;
use std::fmt::Write as _;

use pa_agent::types::{AgentMessage, Message};

use crate::message::{self, Kind};
use crate::render;
use crate::state::{ContextState, Frozen, Latch};

/// The default usage share at or above which queued work applies
/// (magic-context's execute threshold); [`EXECUTE_PCT_ENV`] overrides it.
pub(crate) const EXECUTE: f64 = 0.65;
/// The historian folds this far below the execute share, so a fold is ready
/// just before queued work would apply (magic-context's proactive offset).
const PROACTIVE_HISTORIAN_OFFSET: f64 = 0.02;
/// Overrides the execute share with a percent such as `70`, clamped to keep
/// headroom below [`FORCE`].
pub(crate) const EXECUTE_PCT_ENV: &str = "PRIME_AGENT_CONTEXT_EXECUTE_PCT";

/// The effective execute share: [`EXECUTE_PCT_ENV`] (clamped) or [`EXECUTE`].
pub(crate) fn execute_share() -> f64 {
    std::env::var(EXECUTE_PCT_ENV)
        .ok()
        // pa: allow-rule pa-float-parse-js-parity -- fork-only env knob, no TS predecessor to match
        .and_then(|value| value.trim().parse::<f64>().ok())
        .filter(|percent| percent.is_finite() && *percent > 0.0)
        .map_or(EXECUTE, |percent| {
            (percent / 100.0).clamp(0.30, FORCE - 0.05)
        })
}

/// The share at or above which the historian folds older history.
pub(crate) fn historian_trigger() -> f64 {
    (execute_share() - PROACTIVE_HISTORIAN_OFFSET).max(0.0)
}
/// Usage at or above which the emergency drop runs.
pub(crate) const FORCE: f64 = 0.85;
/// The usage the emergency drop aims below.
const EMERGENCY_TARGET: f64 = 0.75;
/// The usage a pressure rewrite (a warm cache, usage at or above
/// [`EXECUTE`]) aims below. Every such rewrite costs the provider's cache
/// for everything after the first changed message, so one rewrite drops
/// enough old tool outputs to leave real headroom under [`EXECUTE`]: the
/// next one waits until the conversation has grown back by that margin,
/// not until the next historian fold a few minutes later (the 2026-11-20
/// trace: a session parked at 0.78-0.85 rewrote, and broke a 150k-token
/// cache, every three to five minutes).
const PRESSURE_TARGET: f64 = 0.5;
/// The share of the window a rewrite that pressure alone permits (a warm
/// cache, usage between [`EXECUTE`] and [`FORCE`]) must free, or it is held
/// and the cache kept. With nothing left to drop or fold, the 2026-12-01
/// session rewrote its whole 620k-token prefix every two or three requests
/// for three hours, each time to free about 8k tokens; held, the
/// conversation grows on a warm cache until a historian fold pays, the cache
/// goes cold, or the emergency drop.
const PRESSURE_MIN_SHARE: f64 = 0.1;
/// How far below [`EXECUTE`] usage must fall to clear the drain latch
/// (magic-context's `EMERGENCY_DRAIN_EXIT_MARGIN`).
const DRAIN_EXIT_MARGIN: f64 = 0.10;
/// After a drain frees nothing, the latch's bypass is suppressed this long,
/// so a drain that cannot free anything does not rewrite the cache each pass.
const DRAIN_FAILURE_BACKOFF_MS: u64 = 60_000;
/// The longest the drain latch stays armed without re-crossing the force band.
const DRAIN_MAX_LATCH_MS: u64 = 30 * 60 * 1_000;
/// The share of the window the rendered history may take.
const HISTORY_BUDGET: f64 = 0.15;
/// The share of the history budget fresh compartments may take before a
/// permitted pass refolds them into the frozen part.
const REFOLD_SHARE: f64 = 0.2;
/// A historian range needs at least this many messages...
const MIN_RANGE_MESSAGES: usize = 12;
/// ...and this many tokens.
const MIN_RANGE_TOKENS: usize = 6_000;
/// The most tokens one historian run reads.
const MAX_RANGE_TOKENS: usize = 100_000;
/// The longest tool output the historian reads per item.
const TRANSCRIPT_ITEM_CHARS: usize = 2_000;

/// What a request knows besides the messages.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Inputs {
    /// The model's context window in tokens.
    pub(crate) window: usize,
    /// The provider's cache is cold anyway (first request of the process,
    /// or idle past the cache lifetime): queued work may apply.
    pub(crate) cold: bool,
    /// The least the request's usage is taken to be: the input a provider
    /// just refused as too long (0 otherwise). The estimate can sit far
    /// under it when the window was wrong; the refusal is a measurement.
    pub(crate) min_usage: usize,
    /// Wall-clock Unix ms for this pass, for the drain latch's hysteresis.
    pub(crate) now_ms: u64,
    /// The effective execute share for this pass ([`execute_share`]).
    pub(crate) execute: f64,
}

/// One undropped tool output, for nudges and `ctx.status`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Output {
    pub(crate) tag: u32,
    pub(crate) tokens: usize,
    pub(crate) preview: String,
}

/// A range for the historian to fold.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Job {
    /// The end key of the last published compartment when the range was
    /// chosen: a reply publishes only while it still is.
    pub(crate) after: Option<String>,
    pub(crate) start_key: String,
    pub(crate) end_key: String,
    pub(crate) first_tag: u32,
    pub(crate) last_tag: u32,
    pub(crate) tokens: usize,
    pub(crate) transcript: String,
}

/// What one request saw.
#[derive(Debug, Clone, Default, PartialEq)]
pub(crate) struct Report {
    pub(crate) usage: usize,
    pub(crate) window: usize,
    /// Whether queued work applied on this request.
    pub(crate) permitted: bool,
    /// Tokens of the messages the history does not cover.
    pub(crate) tail_tokens: usize,
    /// Tool outputs outside the history that are neither dropped nor queued
    /// to drop, oldest first.
    pub(crate) outputs: Vec<Output>,
    /// Estimated tokens of the tool outputs queued to drop but still sent.
    pub(crate) queued_tokens: usize,
    /// Those outputs by tag.
    pub(crate) queued: Vec<(u32, usize)>,
    /// Tags the emergency drop added.
    pub(crate) emergency_dropped: Vec<u32>,
    /// Tags a pressure rewrite dropped to make room under [`EXECUTE`].
    pub(crate) pressure_dropped: Vec<u32>,
    /// Estimated tokens the emergency and pressure drops freed.
    pub(crate) freed_tokens: usize,
    /// This request's bytes differ from what the state sent before (a drop,
    /// a fold applied or refolded): a warm cache pays for it.
    pub(crate) changed: bool,
    /// A rewrite this request held back to keep a warm cache.
    pub(crate) held: Option<Held>,
    /// Tags dropped on this request because a later run of the same call
    /// superseded them.
    pub(crate) superseded: Vec<u32>,
    /// The newest tags (protected from `ctx.reduce`).
    pub(crate) newest_tags: Vec<u32>,
    pub(crate) placement: Placement,
    pub(crate) job: Option<Job>,
}

/// Why a request kept a warm cache instead of rewriting it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Held {
    /// Usage passed [`EXECUTE`], but the rewrite would free less than
    /// [`PRESSURE_MIN_SHARE`] of the window.
    Pressure,
}

/// Where the applied history found its span among a request's messages.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) enum Placement {
    /// Its anchors name messages (or no history is applied).
    #[default]
    Exact,
    /// Anchors re-found through their tool outputs, and compartments
    /// dropped whose messages are all gone.
    Repaired { anchors: usize, dropped: usize },
    /// It names no span: the request carries the folded messages raw, so
    /// its usage is their estimate rather than the last measured request.
    Unplaced,
}

impl Report {
    /// Usage as a share of the window.
    #[expect(
        clippy::cast_precision_loss,
        reason = "token counts fit an f64 exactly"
    )]
    pub(crate) fn share(&self) -> f64 {
        if self.window == 0 {
            0.0
        } else {
            self.usage as f64 / self.window as f64
        }
    }
}

#[expect(
    clippy::cast_precision_loss,
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    reason = "token arithmetic on window-sized values; results are clamped to the window"
)]
fn scaled(window: usize, share: f64) -> usize {
    (window as f64 * share).max(0.0).round() as usize
}

/// The prompt a reply's usage measured. `total_tokens` is the reply's own
/// request (input, cache and output); the four fields of a reply that spawned
/// children also hold the children's tokens (`ChildUsageAttributed` folds them in),
/// so they overstate the context by whatever the children spent. Without a
/// total (older rows) the fields are the only measure.
fn measured_prompt(usage: &pa_agent::types::Usage) -> u64 {
    if usage.total_tokens > 0 {
        usage.total_tokens.saturating_sub(usage.output)
    } else {
        usage.input + usage.cache_read + usage.cache_write
    }
}

/// The request's token estimate: the last reply's measured prompt (input and
/// cache tokens) plus the estimate of what came after it, else the estimate
/// of everything. An unplaced history goes out raw, so the measured request
/// (which had it folded) says nothing about this one.
fn usage(messages: &[AgentMessage], tokens: &[usize], placement: Placement) -> usize {
    let last = messages.iter().rposition(|message| {
        matches!(message, AgentMessage::Standard(Message::Assistant(assistant))
            if measured_prompt(&assistant.usage) > 0)
    });
    let last = last.filter(|_| placement != Placement::Unplaced);
    match last {
        Some(index) => {
            let AgentMessage::Standard(Message::Assistant(assistant)) = &messages[index] else {
                unreachable!("rposition matched an assistant message");
            };
            let measured = measured_prompt(&assistant.usage);
            usize::try_from(measured).unwrap_or(usize::MAX) + tokens[index..].iter().sum::<usize>()
        }
        None => tokens.iter().sum(),
    }
}

/// The index range the applied compartments cover in `keys`, when both ends
/// are present in order.
fn cut(keys: &[Option<String>], state: &ContextState) -> Option<(usize, usize)> {
    let applied = &state.compartments[..state.applied.min(state.compartments.len())];
    let start_key = applied.iter().find_map(|c| c.start_key.as_deref())?;
    let end_key = applied.iter().rev().find_map(|c| c.end_key.as_deref())?;
    let position = |wanted: &str| keys.iter().position(|key| key.as_deref() == Some(wanted));
    let (start, end) = (position(start_key)?, position(end_key)?);
    (start <= end).then_some((start, end))
}

/// Places the folded history among `messages`, repairing what an older
/// state or a changed conversation left behind:
///
/// - A chunk whose start or end key names no message (a state written while
///   user and custom rows were keyed by their timestamps, `message::keys`)
///   is re-found through its tool outputs, whose call-id keys never
///   changed: it starts at the boundary before its first output and ends
///   before the boundary after its last, inside the span the historian
///   folded, so no message is hidden without its summary.
/// - Chunks at either end whose messages are all gone (a compaction this
///   state did not see; a branch move drops its gone chunks first,
///   `ContextState::retain_branch`) are dropped:
///   kept, they left the cut unplaceable and the historian stopped for good
///   (it continues after the last chunk's end key).
fn place_history(
    messages: &[AgentMessage],
    keys: &[Option<String>],
    tags: &[Option<u32>],
    state: &mut ContextState,
) -> Placement {
    let index_of: HashMap<&str, usize> = keys
        .iter()
        .enumerate()
        .filter_map(|(index, key)| key.as_deref().map(|key| (key, index)))
        .collect();
    let find = |key: Option<&String>| key.and_then(|key| index_of.get(key.as_str()).copied());
    let mut anchors = 0;
    // Each chunk's first and last compartment, and whether it was placed.
    let mut chunks: Vec<(usize, usize, bool)> = Vec::new();
    // Where the next chunk may start: after the previous chunk's end.
    let mut lower = 0;
    let mut opening = None;
    for closing in 0..state.compartments.len() {
        if state.compartments[closing].start_key.is_some() {
            opening = Some(closing);
        }
        if state.compartments[closing].end_key.is_none() {
            continue;
        }
        let Some(first) = opening.take() else {
            continue;
        };
        let mut start = find(state.compartments[first].start_key.as_ref());
        let mut end = find(state.compartments[closing].end_key.as_ref());
        if start.is_none() || end.is_none() {
            let upper = state.compartments[closing + 1..]
                .iter()
                .find_map(|compartment| find(compartment.start_key.as_ref()))
                .unwrap_or(messages.len());
            let span = state.compartments[first].start_tag..=state.compartments[closing].end_tag;
            let outputs: Vec<usize> = (lower..upper.max(lower))
                .filter(|&index| {
                    message::kind(&messages[index]) == Kind::ToolResult
                        && tags[index].is_some_and(|tag| span.contains(&tag))
                })
                .collect();
            if start.is_none()
                && let Some(&first_output) = outputs.first()
                && let Some(boundary) = (lower..=first_output)
                    .rev()
                    .find(|&index| message::is_boundary(&messages[index]))
            {
                state.compartments[first]
                    .start_key
                    .clone_from(&keys[boundary]);
                start = Some(boundary);
                anchors += 1;
            }
            if end.is_none()
                && let Some(&last_output) = outputs.last()
            {
                let next_boundary = (last_output + 1..messages.len())
                    .find(|&index| message::is_boundary(&messages[index]))
                    .unwrap_or(messages.len());
                if let Some(last) = (last_output..next_boundary)
                    .rev()
                    .find(|&index| keys[index].is_some())
                {
                    state.compartments[closing].end_key.clone_from(&keys[last]);
                    end = Some(last);
                    anchors += 1;
                }
            }
        }
        let placed = matches!((start, end), (Some(start), Some(end)) if start <= end);
        if let (true, Some(end)) = (placed, end) {
            lower = end + 1;
        }
        chunks.push((first, closing, placed));
    }
    let keep_from = chunks
        .iter()
        .find(|(_, _, placed)| *placed)
        .map_or(state.compartments.len(), |(first, _, _)| *first);
    let keep_to = chunks
        .iter()
        .rev()
        .find(|(_, _, placed)| *placed)
        .map_or(keep_from, |(_, closing, _)| closing + 1);
    let dropped = state.compartments.len() - (keep_to - keep_from);
    if dropped > 0 {
        state.compartments.truncate(keep_to);
        state.compartments.drain(..keep_from);
        state.applied = state
            .applied
            .saturating_sub(keep_from)
            .min(state.compartments.len());
        if keep_from > 0 {
            state.frozen = None;
        }
    }
    if state.applied > 0 && cut(keys, state).is_none() {
        Placement::Unplaced
    } else if anchors + dropped > 0 {
        Placement::Repaired { anchors, dropped }
    } else {
        Placement::Exact
    }
}

/// The usage share at or below which the drain latch clears.
fn drain_exit(execute: f64) -> f64 {
    (execute - DRAIN_EXIT_MARGIN).max(0.0)
}

/// Advance the drain latch from this pass's usage share and the clock
/// (magic-context's `advance_drain_latch`): it arms at [`FORCE`], holds while
/// usage stays in the band above [`drain_exit`], and clears below that band
/// or after [`DRAIN_MAX_LATCH_MS`].
fn advance_latch(latch: Latch, share: f64, execute: f64, now_ms: u64) -> Latch {
    if share >= FORCE {
        return Latch {
            active_since_ms: latch.active_since_ms.or(Some(now_ms)),
            ..latch
        };
    }
    let Some(since) = latch.active_since_ms else {
        return latch;
    };
    let expired = now_ms.saturating_sub(since) > DRAIN_MAX_LATCH_MS;
    if share < drain_exit(execute) || expired {
        Latch {
            active_since_ms: None,
            ..latch
        }
    } else {
        latch
    }
}

/// Whether an active latch may drain a warm cache below [`EXECUTE`]
/// (magic-context's `drain_bypass_allowed`): active, and not inside the
/// backoff after a drain that freed nothing.
fn drain_bypass(latch: Latch, now_ms: u64) -> bool {
    latch.active_since_ms.is_some()
        && !(latch.failure_at_ms > 0
            && now_ms.saturating_sub(latch.failure_at_ms) < DRAIN_FAILURE_BACKOFF_MS)
}

/// This request's rewrite of the state: queued work lands when the request
/// is permitted (a cold cache, a `ctx.flush`, usage at [`EXECUTE`], or an
/// active drain latch), the emergency drop runs at [`FORCE`], and a
/// warm-cache pressure rewrite drops deep enough to leave headroom; one that
/// pressure alone permitted and that frees under [`PRESSURE_MIN_SHARE`] is
/// undone to keep the cache. Once usage crosses [`FORCE`] the drain latch
/// keeps the drain running through the high-usage band (down to a margin
/// below [`EXECUTE`]) instead of flapping a rewrite each turn near it.
/// Returns the applied history's range.
#[expect(
    clippy::too_many_arguments,
    reason = "the request's per-message vectors ride every step of the pass"
)]
fn rewrite(
    messages: &[AgentMessage],
    tokens: &[usize],
    tags: &[Option<u32>],
    keys: &[Option<String>],
    state: &mut ContextState,
    inputs: &Inputs,
    report: &mut Report,
    flush: bool,
) -> Option<(usize, usize)> {
    let share = report.share();
    // The drain latch arms at the force band and keeps the drain running
    // through the high-usage band, so it drains in one stretch instead of
    // flapping a cache rewrite each turn near the threshold.
    state.latch = advance_latch(state.latch, share, inputs.execute, inputs.now_ms);
    let bypass = drain_bypass(state.latch, inputs.now_ms);
    report.permitted = inputs.cold || flush || share >= inputs.execute || bypass;
    // A rewrite only pressure permits must pay for the warm cache it costs,
    // unless the latch is draining the high-usage band.
    let unrewritten =
        (!inputs.cold && !flush && !bypass && (inputs.execute..FORCE).contains(&share))
            .then(|| state.clone());
    if report.permitted {
        apply_queued(messages, tokens, tags, state, report);
    }

    let mut cut = cut(keys, state);
    if share >= FORCE && state.queued.is_empty() {
        let dropped = drop_oldest(messages, tokens, tags, cut, state, report, EMERGENCY_TARGET);
        report.emergency_dropped = dropped;
    }
    // A rewrite that pressure forced on a warm cache goes deep enough to
    // leave headroom (a cold cache rewrites for free, so it drops nothing
    // extra); a latch bypass drains the band below the execute share too.
    if report.permitted && !inputs.cold && (share >= inputs.execute || bypass) {
        let dropped = drop_oldest(messages, tokens, tags, cut, state, report, PRESSURE_TARGET);
        report.pressure_dropped = dropped;
    }
    if let Some(unrewritten) = unrewritten
        && report.permitted
        && rewrite_frees(messages, tokens, tags, keys, &unrewritten, state)
            < scaled(inputs.window, PRESSURE_MIN_SHARE)
    {
        *state = unrewritten;
        cut = self::cut(keys, state);
        report.permitted = false;
        report.held = Some(Held::Pressure);
        report.superseded.clear();
        report.pressure_dropped.clear();
        report.freed_tokens = 0;
    }
    // A latched drain that could free nothing this pass backs off, so it does
    // not keep rewriting a warm cache for no gain.
    if state.latch.active_since_ms.is_some() {
        state.latch.failure_at_ms =
            if report.emergency_dropped.is_empty() && report.pressure_dropped.is_empty() {
                inputs.now_ms
            } else {
                0
            };
    }
    cut
}

/// The estimated tokens a rewrite from `before` to `after` takes out of the
/// request: the messages newly inside the history's range (less the
/// compartments' text that replaces them) and the tool outputs newly
/// dropped outside it.
fn rewrite_frees(
    messages: &[AgentMessage],
    tokens: &[usize],
    tags: &[Option<u32>],
    keys: &[Option<String>],
    before: &ContextState,
    after: &ContextState,
) -> usize {
    let (old_cut, new_cut) = (cut(keys, before), cut(keys, after));
    let dropped_in = |state: &ContextState, index: usize| {
        message::kind(&messages[index]) == Kind::ToolResult
            && tags[index].is_some_and(|tag| state.dropped.contains(&tag))
    };
    let freed: usize = (0..messages.len())
        .filter(|&index| {
            if inside(new_cut, index) {
                !inside(old_cut, index) && !dropped_in(before, index)
            } else {
                dropped_in(after, index) && !dropped_in(before, index)
            }
        })
        .map(|index| tokens[index])
        .sum();
    let history: usize = after
        .compartments
        .get(before.applied..after.applied)
        .unwrap_or_default()
        .iter()
        .map(|compartment| compartment.tiers[0].len() / 4)
        .sum();
    freed.saturating_sub(history)
}

/// Whether `index` lies inside the applied history's range.
fn inside(cut: Option<(usize, usize)>, index: usize) -> bool {
    cut.is_some_and(|(start, end)| (start..=end).contains(&index))
}

/// What decides a request's bytes besides its messages: the drops, the
/// applied compartments and the frozen history's reach.
fn sent(state: &ContextState) -> (usize, usize, Option<usize>) {
    (
        state.dropped.len(),
        state.applied,
        state.frozen.as_ref().map(|frozen| frozen.covers),
    )
}

/// A permitted request's rewrite: queued drops land, outputs a later run of
/// the same call replaced drop with them (the newest tags stay, as for
/// `ctx.reduce`), and every published compartment applies.
fn apply_queued(
    messages: &[AgentMessage],
    tokens: &[usize],
    tags: &[Option<u32>],
    state: &mut ContextState,
    report: &mut Report,
) {
    let queued = std::mem::take(&mut state.queued);
    let mut landed: std::collections::HashSet<u32> = queued
        .into_iter()
        .filter(|tag| state.dropped.insert(*tag))
        .collect();
    let newest: std::collections::HashSet<u32> =
        tags.iter().flatten().rev().take(3).copied().collect();
    report.superseded = crate::supersede::superseded(messages, tags, &newest)
        .into_iter()
        .filter(|tag| state.dropped.insert(*tag))
        .collect();
    landed.extend(report.superseded.iter().copied());
    report.freed_tokens += tags
        .iter()
        .zip(tokens)
        .filter(|(tag, _)| tag.is_some_and(|tag| landed.contains(&tag)))
        .map(|(_, tokens)| *tokens)
        .sum::<usize>();
    state.applied = state.compartments.len();
    state.flush_requested = false;
}

/// Drop the oldest tool outputs outside the history and the protected tail
/// until the estimate (the request's usage less what this request already
/// freed) is under `share` of the window; the tags it dropped, oldest first.
fn drop_oldest(
    messages: &[AgentMessage],
    tokens: &[usize],
    tags: &[Option<u32>],
    cut: Option<(usize, usize)>,
    state: &mut ContextState,
    report: &mut Report,
    share: f64,
) -> Vec<u32> {
    let target = scaled(report.window, share);
    let mut dropped = Vec::new();
    let protected = scaled(report.window, 0.08).max(8_000);
    let mut tail = 0;
    let protected_from = (0..messages.len())
        .rev()
        .find(|&index| {
            tail += tokens[index];
            tail >= protected
        })
        .unwrap_or(0);
    let mut estimate = report.usage.saturating_sub(report.freed_tokens);
    for index in 0..protected_from {
        if estimate <= target {
            break;
        }
        if inside(cut, index) || message::kind(&messages[index]) != Kind::ToolResult {
            continue;
        }
        if let Some(tag) = tags[index]
            && !state.queued.contains(&tag)
            && state.dropped.insert(tag)
        {
            estimate = estimate.saturating_sub(tokens[index]);
            report.freed_tokens += tokens[index];
            dropped.push(tag);
        }
    }
    dropped
}

/// The history message text of the applied compartments: the frozen
/// decay-rendered part (refolded only when there is none yet, or on a
/// permitted pass with a cold cache or too many fresh compartments), then
/// the fresh ones.
fn history_text(state: &mut ContextState, inputs: &Inputs, permitted: bool) -> String {
    let applied = state.applied.min(state.compartments.len());
    let budget = scaled(inputs.window, HISTORY_BUDGET);
    let fresh_from = state
        .frozen
        .as_ref()
        .map_or(0, |frozen| frozen.covers.min(applied));
    let fresh_tokens: usize = state.compartments[fresh_from..applied]
        .iter()
        .map(|compartment| compartment.tiers[0].len() / 4)
        .sum();
    let refold = state
        .frozen
        .as_ref()
        .is_none_or(|frozen| frozen.covers > applied)
        || (permitted && (inputs.cold || fresh_tokens > scaled(budget, REFOLD_SHARE)));
    if refold {
        #[expect(clippy::cast_precision_loss, reason = "a token budget fits an f64")]
        let budget = budget as f64;
        state.frozen = Some(Frozen {
            text: render::decayed(&state.compartments[..applied], budget),
            covers: applied,
        });
    }
    let (frozen, covers) = state.frozen.as_ref().map_or((String::new(), 0), |frozen| {
        (frozen.text.clone(), frozen.covers)
    });
    render::history(
        &frozen,
        &render::fresh(&state.compartments[covers..applied]),
    )
}

/// Run the pipeline over `messages`.
pub(crate) fn run(
    messages: &[AgentMessage],
    state: &mut ContextState,
    inputs: &Inputs,
) -> (Vec<AgentMessage>, Report) {
    let keys = message::keys(messages);
    let tokens: Vec<usize> = messages.iter().map(message::tokens).collect();
    let tags: Vec<Option<u32>> = messages
        .iter()
        .zip(&keys)
        .map(|(message, key)| match (message::kind(message), key) {
            (Kind::User | Kind::ToolResult, Some(key)) => Some(state.tag_for(key)),
            _ => None,
        })
        .collect();

    let placement = place_history(messages, &keys, &tags, state);
    let mut report = Report {
        usage: usage(messages, &tokens, placement).max(inputs.min_usage),
        window: inputs.window,
        placement,
        ..Report::default()
    };
    let share = report.share();
    let before = sent(state);
    let flush = state.flush_requested;
    let cut = rewrite(
        messages,
        &tokens,
        &tags,
        &keys,
        state,
        inputs,
        &mut report,
        flush,
    );
    let history = cut.map(|_| history_text(state, inputs, report.permitted));

    let mut out = Vec::with_capacity(messages.len());
    for (index, message) in messages.iter().enumerate() {
        if let Some((start, _)) = cut
            && inside(cut, index)
        {
            if index == start
                && let Some(history) = &history
            {
                out.push(message::synthetic_user(
                    history.clone(),
                    message::timestamp(message),
                ));
            }
            continue;
        }
        out.push(match tags[index] {
            // Only tool outputs drop: a user message carries instructions the
            // model must keep seeing (an older state may still list one).
            Some(tag)
                if state.dropped.contains(&tag) && message::kind(message) == Kind::ToolResult =>
            {
                message::dropped(message.clone(), tag)
            }
            Some(tag) => message::tagged(message.clone(), tag),
            None => message.clone(),
        });
        if message::kind(message) == Kind::ToolResult
            && let Some(tag) = tags[index]
            && !state.dropped.contains(&tag)
            && state.queued.contains(&tag)
        {
            report.queued_tokens += tokens[index];
            report.queued.push((tag, tokens[index]));
        } else if message::kind(message) == Kind::ToolResult
            && let Some(tag) = tags[index]
            && !state.dropped.contains(&tag)
        {
            report.outputs.push(Output {
                tag,
                tokens: tokens[index],
                preview: message::text(message).chars().take(80).collect(),
            });
        }
    }
    report.tail_tokens = (cut.map_or(0, |(_, end)| end + 1)..messages.len())
        .map(|index| tokens[index])
        .sum();
    let mut newest: Vec<u32> = tags.iter().flatten().copied().collect();
    newest.sort_unstable();
    report.newest_tags = newest.into_iter().rev().take(3).collect();

    if share >= inputs.execute - PROACTIVE_HISTORIAN_OFFSET {
        report.job = job(messages, &keys, &tags, &tokens, state, inputs, share);
    }
    report.changed = before != sent(state);
    (out, report)
}

/// The next range to fold: after the last published compartment (else
/// after the first boundary, the session's opening prompt), from a boundary
/// (a user message or displayed custom input) to just before another one
/// ahead of the protected tail.
#[expect(
    clippy::cast_precision_loss,
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    reason = "token arithmetic on window-sized values"
)]
fn job(
    messages: &[AgentMessage],
    keys: &[Option<String>],
    tags: &[Option<u32>],
    tokens: &[usize],
    state: &ContextState,
    inputs: &Inputs,
    share: f64,
) -> Option<Job> {
    let is_boundary = |index: usize| message::is_boundary(&messages[index]);
    let last_end = state
        .compartments
        .iter()
        .rev()
        .find_map(|c| c.end_key.clone());
    let after = match last_end.as_deref() {
        Some(end_key) => {
            keys.iter()
                .position(|key| key.as_deref() == Some(end_key))?
                + 1
        }
        None => (0..messages.len()).find(|&index| is_boundary(index))? + 1,
    };
    let start = (after..messages.len()).find(|&index| is_boundary(index))?;

    let usable = inputs.window as f64 * inputs.execute;
    let floor = (usable * 0.08).round().clamp(2_000.0, 12_000.0);
    let ceiling = 96_000_f64.min(usable * 0.4).max(floor);
    let tail_target = (usable * 0.3 * (1.0 - share).max(0.0))
        .round()
        .clamp(floor, ceiling) as usize;
    let mut tail = 0;
    let tail_start = (0..messages.len())
        .rev()
        .find(|&index| {
            tail += tokens[index];
            tail >= tail_target
        })
        .unwrap_or(0);

    let mut end_exclusive = (start + 1..=tail_start)
        .rev()
        .find(|&index| is_boundary(index))?;
    loop {
        let range_tokens: usize = tokens[start..end_exclusive].iter().sum();
        if range_tokens <= MAX_RANGE_TOKENS {
            break;
        }
        end_exclusive = (start + 1..end_exclusive)
            .rev()
            .find(|&index| is_boundary(index))?;
    }
    let range_tokens: usize = tokens[start..end_exclusive].iter().sum();
    if end_exclusive - start < MIN_RANGE_MESSAGES || range_tokens < MIN_RANGE_TOKENS {
        return None;
    }
    let end = (start..end_exclusive)
        .rev()
        .find(|&index| keys[index].is_some())?;
    // The span's lowest and highest tags: a message keyed anew after the
    // state was written (an older key scheme) holds a tag above its
    // neighbours', so the first and last in order need not bound the rest.
    let range_tags = tags[start..=end].iter().flatten().copied();
    Some(Job {
        after: last_end,
        start_key: keys[start].clone()?,
        end_key: keys[end].clone()?,
        first_tag: range_tags.clone().min()?,
        last_tag: range_tags.max()?,
        tokens: range_tokens,
        transcript: transcript(
            &messages[start..=end],
            &tags[start..=end],
            TRANSCRIPT_ITEM_CHARS,
        ),
    })
}

/// `§N§ U:` / `A:` / `§N§ T:` lines of `messages`, each tool output cut to
/// `item_chars` characters.
pub(crate) fn transcript(
    messages: &[AgentMessage],
    tags: &[Option<u32>],
    item_chars: usize,
) -> String {
    let mut out = String::new();
    for (message, tag) in messages.iter().zip(tags) {
        let (role, cut) = match message::kind(message) {
            Kind::User | Kind::Input => ("U", usize::MAX),
            Kind::Assistant => ("A", usize::MAX),
            Kind::ToolResult => ("T", item_chars),
            Kind::Custom => continue,
        };
        let text = message::text(message);
        let mut body: String = text.chars().take(cut).collect();
        if body.len() < text.len() {
            body.push_str(" [...]");
        }
        if let Some(tag) = tag {
            let _ = write!(out, "§{tag}§ ");
        }
        out.push_str(role);
        out.push_str(": ");
        out.push_str(body.trim());
        out.push('\n');
    }
    out
}

#[cfg(test)]
mod measured_prompt_tests {
    use super::measured_prompt;

    fn usage(
        input: u64,
        output: u64,
        cache_read: u64,
        cache_write: u64,
        total: u64,
    ) -> pa_agent::types::Usage {
        pa_agent::types::Usage {
            input,
            output,
            cache_read,
            cache_write,
            total_tokens: total,
            ..pa_agent::types::Usage::zero()
        }
    }

    #[test]
    fn a_reply_without_a_total_is_measured_by_its_fields() {
        assert_eq!(measured_prompt(&usage(10, 5, 100, 20, 0)), 130);
    }

    #[test]
    fn the_total_excludes_the_children_folded_into_the_fields() {
        // The fields hold 97.6M of children's cache reads; the total is the reply's own request.
        let folded = usage(10, 5, 97_600_000, 20, 135);
        assert_eq!(measured_prompt(&folded), 130);
    }
}

#[cfg(test)]
mod rewrite_tests {
    use pa_agent::types::{Message, ToolResultContent, ToolResultMessage};

    use super::*;

    fn output(tag: u32) -> AgentMessage {
        AgentMessage::Standard(Message::ToolResult(ToolResultMessage {
            tool_call_id: format!("call-{tag}"),
            tool_name: "read".into(),
            content: vec![ToolResultContent::text("x")],
            details: None,
            is_error: false,
            timestamp: 0,
        }))
    }

    #[test]
    fn queued_drops_count_toward_the_pressure_target() {
        let messages: Vec<_> = (1..=6).map(output).collect();
        let tags: Vec<Option<u32>> = (1..=6).map(Some).collect();
        let tokens = vec![10_000; 6];
        let keys = vec![None; 6];
        let mut state = ContextState::default();
        state.queued.extend([1, 2]);
        let inputs = Inputs {
            window: 100_000,
            cold: false,
            min_usage: 0,
            now_ms: 0,
            execute: EXECUTE,
        };
        let mut report = Report {
            usage: 70_000,
            window: 100_000,
            ..Report::default()
        };

        rewrite(
            &messages,
            &tokens,
            &tags,
            &keys,
            &mut state,
            &inputs,
            &mut report,
            false,
        );

        assert!(report.permitted);
        assert_eq!(report.freed_tokens, 20_000);
        assert!(
            report.pressure_dropped.is_empty(),
            "{:?}",
            report.pressure_dropped
        );
        assert_eq!(state.dropped.len(), 2);
    }

    #[test]
    fn the_drain_latch_arms_holds_and_clears_with_hysteresis() {
        let now = 1_000_000;
        // It arms at the force band.
        let armed = advance_latch(Latch::default(), FORCE, EXECUTE, now);
        assert_eq!(armed.active_since_ms, Some(now));
        // It holds through the band above the exit share, and bypass is live.
        let held = advance_latch(
            armed,
            f64::midpoint(drain_exit(EXECUTE), FORCE),
            EXECUTE,
            now + 1_000,
        );
        assert_eq!(held.active_since_ms, armed.active_since_ms);
        assert!(drain_bypass(held, now + 1_000));
        // It clears once usage falls below the exit share.
        let cleared = advance_latch(held, drain_exit(EXECUTE) - 0.01, EXECUTE, now + 2_000);
        assert!(cleared.active_since_ms.is_none());
        // It clears on expiry even while usage is still in the band.
        let expired = advance_latch(armed, EXECUTE, EXECUTE, now + DRAIN_MAX_LATCH_MS + 1);
        assert!(expired.active_since_ms.is_none());
        // A drain that froze nothing suppresses bypass for the backoff.
        let failing = Latch {
            active_since_ms: Some(now),
            failure_at_ms: now + 10,
        };
        assert!(!drain_bypass(failing, now + 20));
        assert!(drain_bypass(failing, now + 10 + DRAIN_FAILURE_BACKOFF_MS));
    }
}
