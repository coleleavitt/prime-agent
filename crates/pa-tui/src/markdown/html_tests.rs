use super::markdown_to_html;

#[test]
fn headings_paragraphs_and_rules() {
    assert_eq!(
        markdown_to_html("# Findings\n\nFirst line\nsecond line\n\n---\n\n###### Deep"),
        "<h1>Findings</h1>\n<p>First line<br>\nsecond line</p>\n<hr>\n<h6>Deep</h6>\n"
    );
}

#[test]
fn inline_emphasis_code_and_strikethrough() {
    assert_eq!(
        markdown_to_html("**Bold**, *italic*, _under_, ***both***, ~~gone~~ and `x < y`"),
        "<p><strong>Bold</strong>, <em>italic</em>, <em>under</em>, \
         <strong><em>both</em></strong>, <del>gone</del> and <code>x &lt; y</code></p>\n"
    );
}

#[test]
fn snake_case_and_escapes_stay_literal() {
    assert_eq!(
        markdown_to_html("snake_case_name and \\*not italic\\*"),
        "<p>snake_case_name and *not italic*</p>\n"
    );
}

#[test]
fn raw_html_and_ampersands_are_escaped() {
    assert_eq!(
        markdown_to_html("<script>alert(1)</script> & \"quotes\" 'single'"),
        "<p>&lt;script&gt;alert(1)&lt;/script&gt; &amp; &quot;quotes&quot; &#39;single&#39;</p>\n"
    );
}

#[test]
fn code_blocks_are_escaped_and_never_interpreted() {
    let markdown = "```rust\nfn main() { println!(\"<hello> & **not bold**\"); }\n```";
    assert_eq!(
        markdown_to_html(markdown),
        "<pre><code class=\"language-rust\">fn main() { println!(&quot;&lt;hello&gt; &amp; \
         **not bold**&quot;); }\n</code></pre>\n"
    );
    // A fence without a language, and an unterminated one (a cut-off reply), still escape.
    assert_eq!(
        markdown_to_html("```\n<b>`x`</b>"),
        "<pre><code>&lt;b&gt;`x`&lt;/b&gt;\n</code></pre>\n"
    );
}

#[test]
fn a_hostile_fence_language_cannot_break_the_attribute() {
    assert_eq!(
        markdown_to_html("```\"><script>\nx\n```"),
        "<pre><code class=\"language-&quot;&gt;&lt;script&gt;\">x\n</code></pre>\n"
    );
}

#[test]
fn lists_nest_and_keep_their_start_number() {
    let markdown = "- one\n- two **b**\n  - nested\n- three\n\n3. third\n4. fourth";
    assert_eq!(
        markdown_to_html(markdown),
        "<ul>\n<li>one</li>\n<li>two <strong>b</strong>\n<ul>\n<li>nested</li>\n</ul>\n</li>\n\
         <li>three</li>\n</ul>\n<ol start=\"3\">\n<li>third</li>\n<li>fourth</li>\n</ol>\n"
    );
    assert_eq!(
        markdown_to_html("1. a\n2. b"),
        "<ol>\n<li>a</li>\n<li>b</li>\n</ol>\n"
    );
}

#[test]
fn blockquotes_hold_their_own_blocks() {
    assert_eq!(
        markdown_to_html("> A *quoted* finding.\n> - item\n>\n> > deeper"),
        "<blockquote>\n<p>A <em>quoted</em> finding.</p>\n<ul>\n<li>item</li>\n</ul>\n\
         <blockquote>\n<p>deeper</p>\n</blockquote>\n</blockquote>\n"
    );
}

#[test]
fn deep_quote_nesting_is_bounded() {
    let markdown = format!("{} bottom", ">".repeat(200));
    let html = markdown_to_html(&markdown);
    assert_eq!(html.matches("<blockquote>").count(), 17);
    assert_eq!(html.matches("</blockquote>").count(), 17);
}

#[test]
fn tables_render_header_and_body_cells_with_inline_markup() {
    let markdown =
        "| Item | Result |\n| --- | --- |\n| Copy | **Formatted** |\n| a \\| b | <x> & y |";
    assert_eq!(
        markdown_to_html(markdown),
        "<table>\n<thead>\n<tr><th>Item</th><th>Result</th></tr>\n</thead>\n<tbody>\n\
         <tr><td>Copy</td><td><strong>Formatted</strong></td></tr>\n\
         <tr><td>a | b</td><td>&lt;x&gt; &amp; y</td></tr>\n</tbody>\n</table>\n"
    );
}

#[test]
fn links_keep_web_destinations_and_escape_them() {
    assert_eq!(
        markdown_to_html("Read [the *source*](https://example.com/s?q=1&v=\"2\")."),
        "<p>Read <a href=\"https://example.com/s?q=1&amp;v=&quot;2&quot;\">the <em>source</em></a>.</p>\n"
    );
    assert_eq!(
        markdown_to_html("[mail](mailto:a@example.com)"),
        "<p><a href=\"mailto:a@example.com\">mail</a></p>\n"
    );
}

#[test]
fn unsafe_and_local_destinations_stay_visible_text() {
    for (destination, shown) in [
        ("javascript:alert(1)", "javascript:alert(1)"),
        ("JaVaScRiPt:alert(1)", "JaVaScRiPt:alert(1)"),
        ("data:text/html,<b>", "data:text/html,&lt;b&gt;"),
        ("/repo/src/lib.rs:42", "/repo/src/lib.rs:42"),
        ("file:///etc/passwd", "file:///etc/passwd"),
    ] {
        assert_eq!(
            markdown_to_html(&format!("[link]({destination})")),
            format!("<p>link ({shown})</p>\n"),
            "{destination}"
        );
    }
}

#[test]
fn images_render_only_their_alt_text() {
    assert_eq!(
        markdown_to_html("![tracking pixel](https://example.com/pixel) and \\![not](x)"),
        "<p>tracking pixel and !not (x)</p>\n"
    );
}

#[test]
fn autolinks_link_web_urls_but_not_inside_a_label() {
    assert_eq!(
        markdown_to_html("See https://example.com/a and <https://example.com/b>."),
        "<p>See <a href=\"https://example.com/a\">https://example.com/a</a> and \
         <a href=\"https://example.com/b\">https://example.com/b</a>.</p>\n"
    );
    assert_eq!(
        markdown_to_html("[https://example.com](https://example.com/x)"),
        "<p><a href=\"https://example.com/x\">https://example.com</a></p>\n"
    );
}

#[test]
fn ansi_escapes_never_reach_the_html() {
    assert_eq!(
        markdown_to_html("\u{1b}[31mred\u{1b}[0m text"),
        "<p>red text</p>\n"
    );
}

#[test]
fn empty_source_is_an_empty_fragment() {
    assert_eq!(markdown_to_html(""), "");
    assert_eq!(markdown_to_html("\n\n  \n"), "");
}
