//! The repetition guard (upstream #1798): a degenerate generation that
//! settles into emitting the same unit back to back ("the the the ...", one
//! line over and over) never stops on its own and streams to the output
//! cap. The guard watches each streamed text and thinking block and reports
//! a loop once the block's tail is one short unit repeated far past what
//! real output does.
//!
//! Detection is the periodic-tail test: the smallest period of every
//! suffix of the block's tail window, from the KMP failure function over
//! the reversed window (O(window) per check). A loop is a suffix whose
//! smallest period `p` is at most [`RepetitionGuardConfig::max_period_chars`]
//! and that covers at least `max(p * min_repeats, min_span_chars)` chars.
//! The span floor keeps the guard conservative: a 4-char unit must repeat
//! 500 times, a 100-char line 20 times, before the guard fires, so code
//! with legitimately repeated lines (closing braces, a few identical
//! asserts, table rows) never trips it.

use crate::types::{AssistantContent, AssistantMessage};

/// The raw stop reason (`stopReasonRaw`) of a response the guard ended;
/// its `stopReason` is `error`, with [`RepetitionLoop::describe`] as the
/// error message.
pub const REPETITION_STOP_REASON: &str = "repetition_loop";

/// The guard's thresholds. [`Default`] is the conservative product setting.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RepetitionGuardConfig {
    /// The longest repeating unit the guard looks for, in chars.
    pub max_period_chars: usize,
    /// The fewest back-to-back repeats of a unit that count as a loop.
    pub min_repeats: usize,
    /// The shortest looping span (all repeats together), in chars.
    pub min_span_chars: usize,
    /// How much of the block's tail one check reads, in chars.
    pub window_chars: usize,
    /// A block is re-checked once it grew by this many bytes.
    pub check_every_bytes: usize,
    /// Guard reply text too, not only thinking. Off by default: a user can
    /// legitimately ask for repetitive output ("write hello 1000 times"),
    /// while no one asks for looping reasoning.
    pub guard_text: bool,
}

impl Default for RepetitionGuardConfig {
    fn default() -> Self {
        RepetitionGuardConfig {
            max_period_chars: 512,
            min_repeats: 8,
            min_span_chars: 2_000,
            window_chars: 8_192,
            check_every_bytes: 256,
            guard_text: false,
        }
    }
}

/// A detected loop in one content block.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RepetitionLoop {
    /// The streamed content block that loops.
    pub content_index: usize,
    /// The repeating unit's length, in chars.
    pub period_chars: usize,
    /// How many whole repeats the looping span holds.
    pub repeats: usize,
    /// The block's char offset where the looping span starts.
    pub start_char: usize,
}

impl RepetitionLoop {
    /// The error text a guarded stop carries.
    #[must_use]
    pub fn describe(&self) -> String {
        format!(
            "Generation stopped by the repetition guard: the output repeated one {}-character unit {} times in a row",
            self.period_chars, self.repeats
        )
    }
}

/// The incremental guard over one assistant response.
#[derive(Debug, Clone)]
pub struct RepetitionGuard {
    config: RepetitionGuardConfig,
    /// The block length (bytes) each block was last checked at.
    checked_len: Vec<usize>,
}

impl RepetitionGuard {
    #[must_use]
    pub fn new(config: RepetitionGuardConfig) -> Self {
        RepetitionGuard {
            config,
            checked_len: Vec::new(),
        }
    }

    /// Check the block at `content_index` of the streamed partial; returns
    /// the loop once its tail is degenerate. Tool-call blocks are never
    /// checked (their arguments are data the model was asked to write), and
    /// text blocks only with [`RepetitionGuardConfig::guard_text`].
    pub fn observe(
        &mut self,
        partial: &AssistantMessage,
        content_index: usize,
    ) -> Option<RepetitionLoop> {
        let text = match partial.content.get(content_index)? {
            AssistantContent::Text(text) if self.config.guard_text => text.text.as_str(),
            AssistantContent::Thinking(thinking) => thinking.thinking.as_str(),
            AssistantContent::Text(_) | AssistantContent::ToolCall(_) => return None,
        };
        if self.checked_len.len() <= content_index {
            self.checked_len.resize(content_index + 1, 0);
        }
        if text.len() < self.checked_len[content_index] + self.config.check_every_bytes {
            return None;
        }
        self.checked_len[content_index] = text.len();
        let found = periodic_tail(text, &self.config)?;
        Some(RepetitionLoop {
            content_index,
            ..found
        })
    }
}

/// The degenerate periodic suffix of `text`, if any (`content_index` 0).
#[must_use]
pub fn periodic_tail(text: &str, config: &RepetitionGuardConfig) -> Option<RepetitionLoop> {
    let total_chars = text.chars().count();
    // The tail window, reversed: a prefix of `reversed` is a suffix of the
    // window, so the failure function gives every suffix's smallest period.
    let reversed: Vec<char> = text.chars().rev().take(config.window_chars).collect();
    let mut failure = vec![0usize; reversed.len()];
    let mut best: Option<(usize, usize)> = None;
    for index in 1..reversed.len() {
        let mut matched = failure[index - 1];
        while matched > 0 && reversed[index] != reversed[matched] {
            matched = failure[matched - 1];
        }
        if reversed[index] == reversed[matched] {
            matched += 1;
        }
        failure[index] = matched;
        let span = index + 1;
        let period = span - matched;
        if period <= config.max_period_chars
            && span >= (period * config.min_repeats).max(config.min_span_chars)
        {
            best = Some((span, period));
        }
    }
    let (span, period) = best?;
    Some(RepetitionLoop {
        content_index: 0,
        period_chars: period,
        repeats: span / period,
        start_char: total_chars - span,
    })
}

/// Cut a looping block down to its first two repeats, so the transcript
/// (and the next request's context) keeps the evidence without the
/// thousands of copies.
pub fn trim_loop(message: &mut AssistantMessage, found: &RepetitionLoop) {
    let keep = found.start_char + found.period_chars * 2;
    let trim = |text: &mut String| {
        if let Some((byte, _)) = text.char_indices().nth(keep) {
            text.truncate(byte);
        }
    };
    match message.content.get_mut(found.content_index) {
        Some(AssistantContent::Text(text)) => trim(&mut text.text),
        Some(AssistantContent::Thinking(thinking)) => trim(&mut thinking.thinking),
        Some(AssistantContent::ToolCall(_)) | None => {}
    }
}
