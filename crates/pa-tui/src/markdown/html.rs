//! Portable HTML for copying a Markdown reply into rich-text applications (Codex
//! `clipboard_html.rs`). The source is parsed by the same block parser the transcript renders
//! with, so a pasted reply has the structure the user saw: headings, paragraphs, fenced code,
//! lists, blockquotes, rules, tables, and inline emphasis, code, strikethrough and links.
//!
//! The output is inert: every text run is escaped (raw HTML in the reply arrives as visible
//! text), code is never interpreted, images render only their alt text (pasting must not fetch
//! a remote image), and only `http`, `https` and `mailto` destinations become links; any other
//! destination stays visible after its label as escaped text. The Markdown source remains the
//! clipboard's plain-text representation.

use std::fmt::Write as _;

use super::{Block, BlockKind, ListBlock, ListPart, inline, normalize_source, parse_blocks};

/// Nested blockquotes past this depth render their remaining source as escaped paragraphs, so
/// untrusted content cannot drive unbounded recursion.
const MAX_QUOTE_DEPTH: usize = 16;

/// The reply's HTML fragment (no `<html>`/`<body>` wrapper; clipboard consumers accept a
/// fragment).
pub(crate) fn markdown_to_html(markdown: &str) -> String {
    let normalized = normalize_source(markdown);
    let mut out = String::new();
    render_blocks(&parse_blocks(&normalized), 0, &mut out);
    out
}

fn render_blocks(blocks: &[Block], depth: usize, out: &mut String) {
    for block in blocks {
        render_block(block, depth, out);
    }
}

fn render_block(block: &Block, depth: usize, out: &mut String) {
    match &block.kind {
        BlockKind::Heading { depth: level } => {
            let level = (*level).clamp(1, 6);
            let text = block.lines.first().map_or("", String::as_str);
            let _ = write!(out, "<h{level}>");
            push_inline(text.trim(), out);
            let _ = writeln!(out, "</h{level}>");
        }
        // Mermaid art never reaches this module (the clipboard parse skips the diagram pass);
        // its rows would be plain text anyway.
        BlockKind::Paragraph | BlockKind::ArtParagraph { .. } => {
            out.push_str("<p>");
            push_lines(&block.lines, out);
            out.push_str("</p>\n");
        }
        BlockKind::Code { lang } => {
            match lang
                .as_deref()
                .and_then(|lang| lang.split_whitespace().next())
            {
                Some(lang) => {
                    out.push_str("<pre><code class=\"language-");
                    push_escaped(lang, out);
                    out.push_str("\">");
                }
                None => out.push_str("<pre><code>"),
            }
            for line in &block.lines {
                push_escaped(line, out);
                out.push('\n');
            }
            out.push_str("</code></pre>\n");
        }
        BlockKind::List(list) => render_list(list, out),
        BlockKind::Quote => {
            out.push_str("<blockquote>\n");
            if depth >= MAX_QUOTE_DEPTH {
                out.push_str("<p>");
                push_lines(&block.lines, out);
                out.push_str("</p>\n");
            } else {
                render_blocks(&parse_blocks(&block.lines.join("\n")), depth + 1, out);
            }
            out.push_str("</blockquote>\n");
        }
        BlockKind::Hr => out.push_str("<hr>\n"),
        BlockKind::Table { header, rows } => {
            out.push_str("<table>\n<thead>\n<tr>");
            for cell in header {
                out.push_str("<th>");
                push_inline(cell, out);
                out.push_str("</th>");
            }
            out.push_str("</tr>\n</thead>\n");
            if !rows.is_empty() {
                out.push_str("<tbody>\n");
                for row in rows {
                    out.push_str("<tr>");
                    for cell in row {
                        out.push_str("<td>");
                        push_inline(cell, out);
                        out.push_str("</td>");
                    }
                    out.push_str("</tr>\n");
                }
                out.push_str("</tbody>\n");
            }
            out.push_str("</table>\n");
        }
    }
}

/// A block's source lines as inline HTML, one `<br>` per soft newline: the transcript keeps
/// each source line on its own row, so the paste does too.
fn push_lines(lines: &[String], out: &mut String) {
    for (index, line) in lines.iter().enumerate() {
        if index > 0 {
            out.push_str("<br>\n");
        }
        push_inline(line, out);
    }
}

fn render_list(list: &ListBlock, out: &mut String) {
    let tag = if list.ordered { "ol" } else { "ul" };
    if list.ordered && list.start != 1 {
        let _ = writeln!(out, "<ol start=\"{}\">", list.start);
    } else {
        let _ = writeln!(out, "<{tag}>");
    }
    for item in &list.items {
        out.push_str("<li>");
        let mut text_lines = 0usize;
        for part in &item.parts {
            match part {
                ListPart::Text(text) | ListPart::LazyText(text) => {
                    if text_lines > 0 {
                        out.push_str("<br>\n");
                    }
                    push_inline(text, out);
                    text_lines += 1;
                }
                ListPart::List(child) => {
                    out.push('\n');
                    render_list(child, out);
                    text_lines = 0;
                }
            }
        }
        out.push_str("</li>\n");
    }
    let _ = writeln!(out, "</{tag}>");
}

/// HTML-escape text content and attribute values alike.
fn push_escaped(text: &str, out: &mut String) {
    for c in text.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            c => out.push(c),
        }
    }
}

/// The link destinations that become `<a href>`: web and mail only, so a paste can never carry
/// a `javascript:`/`data:`/`file:` link.
fn linkable(destination: &str) -> bool {
    let Some((scheme, _)) = destination.split_once(':') else {
        return false;
    };
    matches!(
        scheme.to_ascii_lowercase().as_str(),
        "http" | "https" | "mailto"
    )
}

fn push_inline(text: &str, out: &mut String) {
    let chars: Vec<char> = text.chars().collect();
    // Byte offset per char index plus the end sentinel: the autolink rules read a slice of the
    // original text, so a long line stays linear in its attempts.
    let offsets: Vec<usize> = text
        .char_indices()
        .map(|(at, _)| at)
        .chain(std::iter::once(text.len()))
        .collect();
    InlineHtml {
        text,
        chars: &chars,
        offsets: &offsets,
        line_has_at: chars.contains(&'@'),
        in_link: false,
        out,
    }
    .run(0, chars.len());
}

/// One inline pass over a char range, mirroring the transcript's inline rules
/// (`markdown::inline`): backslash escapes, code spans, links and images, `*`/`_` emphasis
/// with the same `_` flanking, `~~` strikethrough, and angle/bare autolinks.
struct InlineHtml<'a> {
    text: &'a str,
    chars: &'a [char],
    offsets: &'a [usize],
    line_has_at: bool,
    /// Inside a link label: a bare URL there is label text, not a nested link.
    in_link: bool,
    out: &'a mut String,
}

impl InlineHtml<'_> {
    fn run(&mut self, from: usize, to: usize) {
        let mut i = from;
        while i < to {
            let c = self.chars[i];
            if c == '\\' && i + 1 < to && self.chars[i + 1].is_ascii_punctuation() {
                self.push_char(self.chars[i + 1]);
                i += 2;
                continue;
            }
            let next = match c {
                '`' => self.code_span(i, to),
                '[' => self.link(i, to),
                '*' | '_' => self.emphasis(i, to),
                '~' => self.strikethrough(i, to),
                _ => None,
            }
            .or_else(|| self.autolink(i, to));
            if let Some(next) = next {
                i = next;
            } else {
                self.push_char(c);
                i += 1;
            }
        }
    }

    fn push_char(&mut self, c: char) {
        let mut buf = [0u8; 4];
        push_escaped(c.encode_utf8(&mut buf), self.out);
    }

    fn push_range(&mut self, from: usize, to: usize) {
        let text: String = self.chars[from..to].iter().collect();
        push_escaped(&text, self.out);
    }

    fn code_span(&mut self, i: usize, to: usize) -> Option<usize> {
        let close = (i + 1..to).find(|&j| self.chars[j] == '`')?;
        self.out.push_str("<code>");
        self.push_range(i + 1, close);
        self.out.push_str("</code>");
        Some(close + 1)
    }

    fn link(&mut self, i: usize, to: usize) -> Option<usize> {
        let window = &self.chars[..to];
        let close = (i + 1..to).find(|&j| window[j] == ']')?;
        if window.get(close + 1) != Some(&'(') {
            return None;
        }
        let (url, end) = inline::link_destination(window, close + 2)?;
        if inline::image_marker_before(window, i) {
            // The `!` was already emitted as text: take it back, keep only the alt text.
            if self.out.ends_with('!') {
                self.out.pop();
            }
            self.push_range(i + 1, close);
            return Some(end + 1);
        }
        let in_link = std::mem::replace(&mut self.in_link, true);
        if linkable(&url) {
            self.out.push_str("<a href=\"");
            push_escaped(&url, self.out);
            self.out.push_str("\">");
            self.run(i + 1, close);
            self.out.push_str("</a>");
            self.in_link = in_link;
        } else {
            self.run(i + 1, close);
            self.in_link = in_link;
            self.out.push_str(" (");
            push_escaped(&url, self.out);
            self.out.push(')');
        }
        Some(end + 1)
    }

    fn emphasis(&mut self, i: usize, to: usize) -> Option<usize> {
        let window = &self.chars[..to];
        let c = window[i];
        if i + 1 >= to {
            return None;
        }
        if c == '_' && !inline::underscore_can_open(window, i) {
            self.push_char(c);
            return Some(i + 1);
        }
        if i + 2 < to
            && window[i + 1] == c
            && window[i + 2] == c
            && let Some(close) = inline::find_closing(window, i + 3, c, 3)
        {
            self.out.push_str("<strong><em>");
            self.run(i + 3, close);
            self.out.push_str("</em></strong>");
            return Some(close + 3);
        }
        let doubled = window[i + 1] == c;
        let (len, start) = if doubled { (2, i + 2) } else { (1, i + 1) };
        let mut close = inline::find_closing(window, start, c, len);
        while let Some(at) = close
            && c == '_'
            && !inline::underscore_can_close(window, at, len)
        {
            close = inline::find_closing(window, at + len, c, len);
        }
        let close = close?;
        if window[start..close].iter().all(|ch| ch.is_whitespace()) {
            return None;
        }
        let tag = if doubled { "strong" } else { "em" };
        let _ = write!(self.out, "<{tag}>");
        self.run(start, close);
        let _ = write!(self.out, "</{tag}>");
        Some(close + len)
    }

    fn strikethrough(&mut self, i: usize, to: usize) -> Option<usize> {
        let window = &self.chars[..to];
        if window.get(i + 1) != Some(&'~') {
            return None;
        }
        let close = inline::find_closing(window, i + 2, '~', 2)?;
        if window[i + 2..close].iter().all(|ch| ch.is_whitespace()) {
            return None;
        }
        self.out.push_str("<del>");
        self.run(i + 2, close);
        self.out.push_str("</del>");
        Some(close + 2)
    }

    fn autolink(&mut self, i: usize, to: usize) -> Option<usize> {
        let rest = &self.text[self.offsets[i]..self.offsets[to]];
        let token = if self.chars[i] == '<' {
            crate::autolink::angle_token(rest)
        } else if !self.in_link
            && crate::autolink::bare_candidate(&self.chars[..to], i, self.line_has_at)
        {
            crate::autolink::bare_token(rest)
        } else {
            None
        }?;
        if linkable(&token.href) {
            self.out.push_str("<a href=\"");
            push_escaped(&token.href, self.out);
            self.out.push_str("\">");
            push_escaped(&token.text, self.out);
            self.out.push_str("</a>");
        } else {
            push_escaped(&token.raw, self.out);
        }
        Some(i + token.raw.chars().count())
    }
}

#[cfg(test)]
#[path = "html_tests.rs"]
mod tests;
