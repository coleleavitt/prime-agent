use super::streaming_source;
use crate::Line;
use crate::markdown::{MarkdownStyle, render_markdown};

fn render(text: &str) -> Vec<Line> {
    render_markdown(text.trim(), 60, &MarkdownStyle::default())
}

/// Every prefix of `text` at char boundaries, as a stream delivers it one char at a time.
fn prefixes(text: &str) -> impl Iterator<Item = &str> {
    text.char_indices()
        .map(|(at, c)| &text[..at + c.len_utf8()])
}

#[test]
fn complete_lines_render_and_partial_structure_waits() {
    assert_eq!(streaming_source("done\nplain prose"), "done\nplain prose");
    assert_eq!(streaming_source("plain"), "plain");
    assert_eq!(streaming_source("a\n"), "a\n");
    for held in [
        "| cell",
        "x | y",
        "  indented",
        "\tcode",
        "> quote",
        "```",
        "```rust",
        "~~~",
        "`",
        "``",
        "~",
        "~~",
    ] {
        assert_eq!(
            streaming_source(&format!("intro\n{held}")),
            "intro\n",
            "{held:?}"
        );
    }
    // Inline code and strikethrough runs inside prose are not fences.
    assert_eq!(streaming_source("a\nuse `x"), "a\nuse `x");
    assert_eq!(streaming_source("a\n~~gone"), "a\n~~gone");
}

const TABLE: &str = "Intro line.\n\n| Name | Value |\n| --- | --- |\n| a | 1 |\n| a much longer \
                     name | 22222 |\n| b | 3 |\n\nAfter.";

/// The regression the hold-back fixes: rendering the raw stream, a token inside a table row
/// re-measures the columns and rewrites rows that were already on screen.
#[test]
fn without_the_hold_back_a_partial_row_rewrites_earlier_rows() {
    let rewrote = prefixes(TABLE)
        .zip(prefixes(TABLE).skip(1))
        .any(|(before, after)| {
            !after.ends_with('\n') && {
                let (before, after) = (render(before), render(after));
                before.len() > 1
                    && after.len() >= before.len()
                    && after[..before.len() - 1] != before[..before.len() - 1]
            }
        });
    assert!(
        rewrote,
        "the raw stream should reflow earlier table rows mid-line"
    );
}

/// With the hold-back a table row reaches the screen whole: a token that does not end a line
/// never changes a rendered table row.
#[test]
fn a_streamed_table_changes_only_when_a_row_completes() {
    let mut previous = render(streaming_source(""));
    for prefix in prefixes(TABLE) {
        let current = render(streaming_source(prefix));
        let completes_a_line = prefix.ends_with('\n');
        let in_table = prefix
            .rsplit('\n')
            .next()
            .is_some_and(|pending| pending.starts_with('|'));
        if in_table {
            assert_eq!(
                current, previous,
                "a partial row changed the render: {prefix:?}"
            );
        }
        if !completes_a_line && !in_table && current.len() > 1 && previous.len() > 1 {
            // Prose previews may only change their own (last) row.
            let stable = previous.len() - 1;
            assert_eq!(current[..stable], previous[..stable], "{prefix:?}");
        }
        previous = current;
    }
    assert_eq!(render(streaming_source(TABLE)), render(TABLE));
}

const FENCE: &str = "Before the code.\n\n```rust\nfn main() {\n    let x = \"| not a table\";\n}\n```\n\
                     Done with `code` here.";

/// An open fence never reformats what is above it: every rendered row but the last one in
/// each frame survives unchanged into the next frame, and the final frame equals the settled
/// render.
#[test]
fn a_streamed_code_fence_never_rewrites_rows_above_the_stream_head() {
    let mut previous = render(streaming_source(""));
    for prefix in prefixes(FENCE) {
        let current = render(streaming_source(prefix));
        let stable = previous.len().saturating_sub(1);
        assert!(
            current.len() >= stable && current[..stable] == previous[..stable],
            "rows above the stream head changed at {prefix:?}:\n{previous:?}\n{current:?}"
        );
        previous = current;
    }
    assert_eq!(render(streaming_source(FENCE)), render(FENCE));
}

/// Held text is only ever withheld, never altered: the settled render is the full text.
#[test]
fn the_hold_back_is_a_prefix_of_the_stream() {
    for prefix in prefixes(TABLE).chain(prefixes(FENCE)) {
        assert!(prefix.starts_with(streaming_source(prefix)));
    }
}
