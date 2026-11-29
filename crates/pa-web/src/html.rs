//! HTML to Markdown (Claude Code runs turndown with `style`, `script`,
//! `noscript` and `iframe` removed, over at most the first MiB of the
//! page).

/// The longest HTML converted, in bytes (Claude Code's cap).
pub const MAX_HTML_BYTES: usize = 1024 * 1024;
/// The marker a capped page ends with.
pub const TRUNCATED_MARKER: &str = "\n\n[Content truncated due to length...]";

/// Tags whose content never reaches the Markdown.
const SKIPPED_TAGS: &[&str] = &[
    "script", "style", "noscript", "iframe", "template", "svg", "canvas", "head",
];

/// Convert `html` to Markdown; a page past [`MAX_HTML_BYTES`] is converted
/// up to that point and marked. A conversion failure keeps the raw HTML,
/// as Claude Code does.
#[must_use]
pub fn to_markdown(html: &str) -> String {
    let capped = html.len() > MAX_HTML_BYTES;
    let mut end = html.len().min(MAX_HTML_BYTES);
    while !html.is_char_boundary(end) {
        end -= 1;
    }
    let converter = htmd::HtmlToMarkdown::builder()
        .skip_tags(SKIPPED_TAGS.to_vec())
        .build();
    let mut markdown = converter
        .convert(&html[..end])
        .unwrap_or_else(|_| html[..end].to_string());
    if capped {
        markdown.push_str(TRUNCATED_MARKER);
    }
    markdown
}
