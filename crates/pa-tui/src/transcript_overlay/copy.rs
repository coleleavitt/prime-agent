//! Markdown-aware copy of a line range (codex `markdown_copy.rs`). The document holds each
//! message's Markdown source, unwrapped, so prose that the screen wrapped copies as one line and a
//! quote keeps its `> `. A range that starts or ends inside a code block is closed back into a
//! fenced block, and a range that starts inside a table's body takes the table's header and
//! delimiter rows along, so the copy is valid Markdown on its own.

use super::document::{Document, Fence, step_fence};

/// A Markdown table row: a line that starts with `|` after its indent.
fn is_table_row(line: &str) -> bool {
    line.trim_start().starts_with('|')
}

/// A table's delimiter row: `|---|:--:|`.
fn is_table_delimiter(line: &str) -> bool {
    let trimmed = line.trim();
    is_table_row(trimmed)
        && trimmed.contains('-')
        && trimmed.chars().all(|c| matches!(c, '|' | '-' | ':' | ' '))
}

/// The copy text of document lines `from..=to` (either order): each touched section's selected
/// body lines, repaired into standalone Markdown, sections joined by a blank line. Titles and
/// section gaps never copy. Empty when the range holds no body text.
pub(crate) fn markdown_copy(doc: &Document, from: usize, to: usize) -> String {
    let (from, to) = if from <= to { (from, to) } else { (to, from) };
    let mut parts: Vec<String> = Vec::new();
    for section in &doc.sections {
        let start = section.body.start.max(from);
        let end = section.body.end.min(to.saturating_add(1));
        if start >= end {
            continue;
        }
        let text = |index: usize| doc.lines[index].text.as_str();
        let mut out: Vec<&str> = Vec::new();
        let mut fence: Option<Fence> = None;
        let mut opener: Option<usize> = None;
        for index in section.body.start..start {
            let before = fence;
            fence = step_fence(fence, text(index));
            if before.is_none() && fence.is_some() {
                opener = Some(index);
            }
        }
        if let (Some(_), Some(opener)) = (fence, opener) {
            out.push(text(opener));
        } else if is_table_row(text(start)) {
            let mut head = start;
            while head > section.body.start && is_table_row(text(head - 1)) {
                head -= 1;
            }
            let has_delimiter = head + 1 < section.body.end && is_table_delimiter(text(head + 1));
            if has_delimiter && start > head {
                out.push(text(head));
                if start > head + 1 {
                    out.push(text(head + 1));
                }
            }
        }
        for index in start..end {
            fence = step_fence(fence, text(index));
            out.push(text(index));
        }
        let closer = fence.map(Fence::closer);
        if let Some(closer) = &closer {
            out.push(closer);
        }
        while out.first().is_some_and(|line| line.trim().is_empty()) {
            out.remove(0);
        }
        while out.last().is_some_and(|line| line.trim().is_empty()) {
            out.pop();
        }
        if !out.is_empty() {
            parts.push(out.join("\n"));
        }
    }
    parts.join("\n\n")
}
