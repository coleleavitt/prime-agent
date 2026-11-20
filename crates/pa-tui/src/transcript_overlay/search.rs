//! Live search over the overlay's document (codex `transcript_view/search.rs`): every
//! case-insensitive occurrence of the query in the body lines, titles excluded, in document
//! order.

use super::document::{DocLine, LineRole};

/// One occurrence: a line and the character range it covers there.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Match {
    pub(crate) line: usize,
    pub(crate) start: usize,
    pub(crate) end: usize,
}

/// One character case-folded to a single character, so match ranges stay character indices
/// into the original text.
fn fold(c: char) -> char {
    let mut lower = c.to_lowercase();
    match (lower.next(), lower.next()) {
        (Some(single), None) => single,
        _ => c,
    }
}

/// The non-overlapping occurrences of `needle` (already folded) in `text`, as character ranges.
fn ranges_in(text: &str, needle: &[char]) -> Vec<(usize, usize)> {
    let hay: Vec<char> = text.chars().map(fold).collect();
    let mut out = Vec::new();
    if needle.is_empty() || needle.len() > hay.len() {
        return out;
    }
    let mut start = 0;
    while start + needle.len() <= hay.len() {
        if hay[start..start + needle.len()] == *needle {
            out.push((start, start + needle.len()));
            start += needle.len();
        } else {
            start += 1;
        }
    }
    out
}

/// Every match of `query` over the searchable lines (prose and code; titles and gaps are
/// chrome). An empty or blank query matches nothing.
pub(crate) fn find_matches(lines: &[DocLine], query: &str) -> Vec<Match> {
    if query.trim().is_empty() {
        return Vec::new();
    }
    let needle: Vec<char> = query.chars().map(fold).collect();
    lines
        .iter()
        .enumerate()
        .filter(|(_, line)| matches!(line.role, LineRole::Prose | LineRole::Code))
        .flat_map(|(index, line)| {
            ranges_in(&line.text, &needle)
                .into_iter()
                .map(move |(start, end)| Match {
                    line: index,
                    start,
                    end,
                })
        })
        .collect()
}

/// The match a fresh query lands on: the first at or after `focus_line`, else the last one.
pub(crate) fn landing_match(matches: &[Match], focus_line: usize) -> Option<usize> {
    matches
        .iter()
        .position(|m| m.line >= focus_line)
        .or_else(|| matches.len().checked_sub(1))
}

/// One step through the matches from `current`, wrapping at either end.
pub(crate) fn step_match(len: usize, current: Option<usize>, forward: bool) -> Option<usize> {
    if len == 0 {
        return None;
    }
    Some(match (current, forward) {
        (None, true) => 0,
        (None, false) => len - 1,
        (Some(index), true) => (index + 1) % len,
        (Some(index), false) => (index + len - 1) % len,
    })
}
