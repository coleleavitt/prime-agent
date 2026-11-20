//! The newline hold-back for a message that is still streaming (Codex `markdown_stream.rs`
//! commits only newline-terminated source, `streaming/prose_preview.rs` previews the partial
//! line only when it is plain prose).
//!
//! The transcript re-parses a streaming message's whole text every frame. A half-received
//! line can change the meaning of the rows above it: a partial table row re-measures every
//! column (each token reflows the whole table), a partial `` ` ``/`~` run may be a fence
//! opening or closing, and an indented or quoted partial line may belong to a list, a quote or
//! an open code block. Such a line is held until its newline arrives; a plain prose line
//! renders as it streams, since it can only change its own row. The settled message renders
//! its full text.

/// The part of a streaming block's `text` that is safe to render: every newline-terminated
/// line, plus the trailing partial line when it is plain prose (Codex's preview rule: no `|`,
/// no leading space, tab or `>`, and not a fence or a fence's first characters).
pub(crate) fn streaming_source(text: &str) -> &str {
    let committed = text.rfind('\n').map_or(0, |at| at + 1);
    let pending = &text[committed..];
    if previewable(pending) {
        text
    } else {
        &text[..committed]
    }
}

fn previewable(pending: &str) -> bool {
    !(pending.contains('|')
        || pending.starts_with([' ', '\t', '>'])
        || pending.starts_with("```")
        || pending.starts_with("~~~")
        || matches!(pending, "`" | "``" | "~" | "~~"))
}

#[cfg(test)]
#[path = "streaming_tests.rs"]
mod tests;
