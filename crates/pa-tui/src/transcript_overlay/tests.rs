use serde_json::json;

use super::document::{Document, LineRole, layout_rows};
use super::search::{find_matches, landing_match, step_match};
use super::*;
use crate::chat::{AssistantMessage, MessageBlock, ToolCallCard, ToolResultView};
use crate::theme::{ColorMode, Theme};

fn user(text: &str) -> ChatEntry {
    ChatEntry::User {
        text: text.to_string(),
    }
}

fn assistant(text: &str) -> ChatEntry {
    ChatEntry::Assistant(Box::new(AssistantMessage {
        blocks: vec![MessageBlock::Text(text.to_string())],
        has_tool_calls: false,
        streaming: false,
        error: None,
        aborted: false,
    }))
}

fn tool(code: &str, output: &str) -> ChatEntry {
    ChatEntry::Tool(Box::new(ToolCallCard {
        id: "call-1".to_string(),
        name: "python_repl".to_string(),
        args: json!({ "code": code }),
        started: true,
        result: Some(ToolResultView {
            content: vec![json!({ "type": "text", "text": output })],
            details: json!({}),
            is_error: false,
        }),
        ..ToolCallCard::default()
    }))
}

fn texts(doc: &Document) -> Vec<(&str, LineRole)> {
    doc.lines
        .iter()
        .map(|line| (line.text.as_str(), line.role))
        .collect()
}

fn line_of(doc: &Document, text: &str) -> usize {
    doc.lines
        .iter()
        .position(|line| line.text == text)
        .unwrap_or_else(|| panic!("no line {text:?}"))
}

#[test]
fn the_document_carries_tool_code_and_full_output_as_fenced_blocks() {
    let doc = Document::build(&[
        user("hello"),
        tool("print(1)", "collapsed-output-line\nsecond"),
    ]);
    assert_eq!(
        texts(&doc),
        vec![
            ("You", LineRole::Title),
            ("hello", LineRole::Prose),
            ("", LineRole::Gap),
            ("Tool python_repl", LineRole::Title),
            ("```python", LineRole::Code),
            ("print(1)", LineRole::Code),
            ("```", LineRole::Code),
            ("", LineRole::Prose),
            ("```", LineRole::Code),
            ("collapsed-output-line", LineRole::Code),
            ("second", LineRole::Code),
            ("```", LineRole::Code),
            ("", LineRole::Gap),
        ]
    );
    assert_eq!(doc.sections.len(), 2);
    assert_eq!(doc.lines[9].entry, 1, "lines map back to their chat entry");
}

#[test]
fn a_fence_inside_the_output_gets_a_longer_fence() {
    let doc = Document::build(&[tool("x", "```\ninner\n```")]);
    let output: Vec<&str> = doc.lines[4..].iter().map(|l| l.text.as_str()).collect();
    assert_eq!(output, vec!["", "````", "```", "inner", "```", "````", ""]);
}

#[test]
fn search_is_case_insensitive_skips_titles_and_reaches_tool_output() {
    let doc = Document::build(&[
        user("Find the Needle"),
        tool("needle = 1", "NEEDLE in output"),
    ]);
    let matches = find_matches(&doc.lines, "needle");
    let lines: Vec<(&str, usize, usize)> = matches
        .iter()
        .map(|m| (doc.lines[m.line].text.as_str(), m.start, m.end))
        .collect();
    assert_eq!(
        lines,
        vec![
            ("Find the Needle", 9, 15),
            ("needle = 1", 0, 6),
            ("NEEDLE in output", 0, 6),
        ]
    );
    assert!(
        find_matches(&doc.lines, "python_repl").is_empty(),
        "titles are chrome"
    );
    assert!(find_matches(&doc.lines, "  ").is_empty());
}

#[test]
fn match_steps_wrap_and_a_fresh_query_lands_below_the_view_top() {
    assert_eq!(step_match(3, None, true), Some(0));
    assert_eq!(step_match(3, Some(2), true), Some(0));
    assert_eq!(step_match(3, Some(0), false), Some(2));
    assert_eq!(step_match(0, None, true), None);
    let doc = Document::build(&[user("a x"), user("b x"), user("c x")]);
    let matches = find_matches(&doc.lines, "x");
    assert_eq!(landing_match(&matches, line_of(&doc, "b x")), Some(1));
    assert_eq!(landing_match(&matches, doc.lines.len()), Some(2));
}

#[test]
fn rows_record_where_they_start_in_their_line() {
    let doc = Document::build(&[user("alpha beta gamma delta")]);
    let rows = layout_rows(&doc, 11);
    let body: Vec<(&str, usize)> = rows
        .iter()
        .filter(|row| row.line == 1)
        .map(|row| (row.text.trim_end(), row.start))
        .collect();
    assert_eq!(body, vec![("alpha beta", 0), ("gamma delta", 11)]);
}

#[test]
fn copy_joins_wrapped_prose_and_keeps_quotes() {
    let doc = Document::build(&[assistant(
        "> a quoted line that the screen would wrap\n\nplain prose that is long enough to wrap",
    )]);
    let first = line_of(&doc, "> a quoted line that the screen would wrap");
    let last = line_of(&doc, "plain prose that is long enough to wrap");
    assert_eq!(
        markdown_copy(&doc, first, last),
        "> a quoted line that the screen would wrap\n\nplain prose that is long enough to wrap"
    );
}

#[test]
fn copy_inside_a_code_block_comes_out_fenced() {
    let doc = Document::build(&[assistant(
        "intro\n\n```rust\nfn a() {}\nfn b() {}\n```\n\nafter",
    )]);
    let a = line_of(&doc, "fn a() {}");
    let b = line_of(&doc, "fn b() {}");
    assert_eq!(markdown_copy(&doc, b, b), "```rust\nfn b() {}\n```");
    assert_eq!(
        markdown_copy(&doc, line_of(&doc, "intro"), a),
        "intro\n\n```rust\nfn a() {}\n```"
    );
    assert_eq!(
        markdown_copy(&doc, b, line_of(&doc, "after")),
        "```rust\nfn b() {}\n```\n\nafter"
    );
}

#[test]
fn copy_of_table_body_rows_takes_the_header_along() {
    let doc = Document::build(&[assistant(
        "| name | value |\n| --- | --- |\n| a | 1 |\n| b | 2 |",
    )]);
    let b = line_of(&doc, "| b | 2 |");
    assert_eq!(
        markdown_copy(&doc, b, b),
        "| name | value |\n| --- | --- |\n| b | 2 |"
    );
    let header = line_of(&doc, "| name | value |");
    assert_eq!(
        markdown_copy(&doc, header, b),
        "| name | value |\n| --- | --- |\n| a | 1 |\n| b | 2 |"
    );
}

#[test]
fn copy_across_sections_drops_titles_and_joins_with_a_blank_line() {
    let doc = Document::build(&[user("question"), assistant("answer")]);
    assert_eq!(
        markdown_copy(&doc, 0, doc.lines.len() - 1),
        "question\n\nanswer"
    );
    assert_eq!(
        markdown_copy(&doc, 0, 0),
        "",
        "a title alone copies nothing"
    );
}

fn kb() -> KeybindingsManager {
    KeybindingsManager::new()
}

fn frame_text(overlay: &mut TranscriptOverlay, height: usize) -> Vec<String> {
    let theme = Theme::builtin("prime", ColorMode::TrueColor);
    overlay
        .render(&theme, 60, height, &kb())
        .iter()
        .map(|row| row.iter().map(|span| span.content.as_str()).collect())
        .collect()
}

fn type_text(overlay: &mut TranscriptOverlay, text: &str) {
    for c in text.chars() {
        overlay.handle_key(&c.to_string(), &kb());
    }
}

#[test]
fn typing_filters_live_and_enter_jumps_to_the_matching_entry() {
    let entries = [
        user("first zebra"),
        assistant("middle"),
        tool("x", "zebra tail"),
    ];
    let mut overlay =
        TranscriptOverlay::open(&entries, OverlayPhase::SearchInput, None).expect("overlay");
    frame_text(&mut overlay, 20);
    type_text(&mut overlay, "zeb");
    assert_eq!(overlay.query(), "zeb");
    assert_eq!(overlay.match_status(), (2, Some(1)));
    let frame = frame_text(&mut overlay, 20);
    assert!(
        frame.iter().any(|row| row.contains("match 1/2")),
        "{frame:#?}"
    );
    overlay.handle_key("down", &kb());
    assert_eq!(overlay.match_status(), (2, Some(2)));
    assert_eq!(
        overlay.handle_key("enter", &kb()),
        OverlayAction::Jump {
            entry: 2,
            query: Some("zeb".to_string())
        }
    );
    overlay.handle_key("backspace", &kb());
    assert_eq!(overlay.query(), "ze");
    assert_eq!(overlay.handle_key("escape", &kb()), OverlayAction::Close);
}

#[test]
fn browse_keys_step_matches_and_bookmarks_jump_back() {
    let entries = [user("one hit"), user("two hit"), user("three")];
    let mut overlay =
        TranscriptOverlay::open(&entries, OverlayPhase::SearchInput, None).expect("overlay");
    frame_text(&mut overlay, 20);
    type_text(&mut overlay, "hit");
    overlay.handle_key("tab", &kb());
    assert_eq!(overlay.phase(), OverlayPhase::Browse);
    assert_eq!(overlay.match_status(), (2, Some(1)));
    overlay.handle_key("m", &kb());
    overlay.handle_key("n", &kb());
    assert_eq!(overlay.match_status(), (2, Some(2)));
    overlay.handle_key("N", &kb());
    overlay.handle_key("N", &kb());
    assert_eq!(overlay.match_status(), (2, Some(2)), "N wraps to the last");
    overlay.handle_key("'", &kb());
    assert_eq!(
        overlay.match_status().1,
        None,
        "the bookmark jump leaves the match"
    );
    let frame = frame_text(&mut overlay, 20);
    assert!(
        frame
            .iter()
            .any(|row| row.starts_with('*') && row.contains("one hit")),
        "the bookmark gutter marks the line: {frame:#?}"
    );
    overlay.handle_key("/", &kb());
    assert_eq!(overlay.phase(), OverlayPhase::SearchInput);
}

#[test]
fn select_mode_marks_extends_and_copies_markdown() {
    let entries = [user("question"), assistant("```sh\nls -la\necho done\n```")];
    let mut overlay =
        TranscriptOverlay::open(&entries, OverlayPhase::Select, Some(1)).expect("overlay");
    frame_text(&mut overlay, 20);
    // The cursor starts on the focused entry's first body line: the opening fence.
    overlay.handle_key("down", &kb());
    overlay.handle_key("space", &kb());
    overlay.handle_key("j", &kb());
    let frame = frame_text(&mut overlay, 20);
    assert!(
        frame.iter().any(|row| row.contains("2 lines marked")),
        "{frame:#?}"
    );
    assert_eq!(
        overlay.handle_key("y", &kb()),
        OverlayAction::Copy("```sh\nls -la\necho done\n```".to_string())
    );
    // Esc drops the mark first, then closes.
    assert_eq!(overlay.handle_key("escape", &kb()), OverlayAction::None);
    assert_eq!(overlay.handle_key("escape", &kb()), OverlayAction::Close);
}

#[test]
fn select_without_a_mark_copies_the_cursor_line_and_titles_copy_nothing() {
    let entries = [user("only line")];
    let mut overlay =
        TranscriptOverlay::open(&entries, OverlayPhase::Select, Some(0)).expect("overlay");
    frame_text(&mut overlay, 10);
    assert_eq!(
        overlay.handle_key("enter", &kb()),
        OverlayAction::Copy("only line".to_string())
    );
    overlay.handle_key("g", &kb());
    assert_eq!(overlay.handle_key("y", &kb()), OverlayAction::EmptyCopy);
}

#[test]
fn an_entry_list_without_text_opens_nothing() {
    assert!(TranscriptOverlay::open(&[], OverlayPhase::SearchInput, None).is_none());
}

#[test]
fn the_frame_is_exactly_the_requested_height() {
    let entries: Vec<ChatEntry> = (0..50).map(|i| user(&format!("row {i}"))).collect();
    let mut overlay =
        TranscriptOverlay::open(&entries, OverlayPhase::SearchInput, None).expect("overlay");
    let frame = frame_text(&mut overlay, 12);
    assert_eq!(frame.len(), 12);
    assert!(frame[0].contains("Transcript"));
    assert!(
        frame.iter().any(|row| row.contains("row 49")),
        "a search opens at the end of the transcript: {frame:#?}"
    );
}
