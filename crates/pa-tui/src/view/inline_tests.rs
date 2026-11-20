//! The inline mode's commit bookkeeping: which entries reach the scrollback, once, in order.

use super::{InlineCommit, commit_end};
use crate::chat::{AssistantMessage, ChatEntry, Detail, MessageBlock, StatusKind, WorkingState};
use crate::theme::{ColorMode, Theme};
use crate::view::AgentView;

fn inline_view() -> AgentView {
    let mut view = AgentView::new(Theme::builtin("prime", ColorMode::TrueColor));
    view.enable_inline(false);
    view
}

fn user(text: &str) -> ChatEntry {
    ChatEntry::User {
        text: text.to_string(),
    }
}

fn assistant(text: &str, streaming: bool) -> ChatEntry {
    ChatEntry::Assistant(Box::new(AssistantMessage {
        blocks: vec![MessageBlock::Text(text.to_string())],
        has_tool_calls: false,
        streaming,
        error: None,
        aborted: false,
    }))
}

fn status(text: &str) -> ChatEntry {
    ChatEntry::Status {
        text: text.to_string(),
        kind: StatusKind::Info,
    }
}

fn working() -> WorkingState {
    WorkingState {
        activity: "Working",
        message: None,
        download: true,
        tokens: 0,
        elapsed_secs: 0,
    }
}

/// The plain text of a batch's rows.
fn batch_text(view: &mut AgentView, width: usize, height: usize) -> (bool, Vec<String>) {
    let batch = view
        .inline_commit_batch(width, height, false)
        .expect("the view is inline");
    (
        batch.clear,
        batch.rows.iter().map(crate::app::plain_row).collect(),
    )
}

fn count(rows: &[String], needle: &str) -> usize {
    rows.iter().filter(|row| row.contains(needle)).count()
}

#[test]
fn the_commit_end_stops_at_the_first_unfinished_entry() {
    let chat = vec![user("one"), assistant("streaming", true), user("two")];
    assert_eq!(
        commit_end(&chat, 0, false, None),
        1,
        "a streaming reply holds"
    );
    let chat = vec![user("one"), assistant("done", false), user("two")];
    assert_eq!(
        commit_end(&chat, 0, false, None),
        3,
        "idle: every final entry"
    );
    assert_eq!(
        commit_end(&chat, 0, true, None),
        2,
        "a running turn holds its last entry"
    );
    assert_eq!(commit_end(&chat, 3, false, None), 3, "nothing past the end");
}

#[test]
fn a_trailing_status_row_is_held_until_something_follows_it() {
    let chat = vec![user("one"), status("note")];
    assert_eq!(
        commit_end(&chat, 0, false, None),
        1,
        "a back-to-back status rewrites the last row in place"
    );
    let chat = vec![user("one"), status("note"), user("two")];
    assert_eq!(commit_end(&chat, 0, false, None), 3);
}

#[test]
fn brief_mode_holds_the_running_turn_whole() {
    let chat = vec![
        user("one"),
        assistant("a", false),
        user("two"),
        assistant("b", false),
        assistant("c", false),
    ];
    assert_eq!(commit_end(&chat, 0, true, Some(3)), 3);
    assert_eq!(
        commit_end(&chat, 0, false, Some(3)),
        5,
        "an idle turn commits"
    );
}

#[test]
fn entries_commit_once_and_never_again_on_redraw() {
    let mut view = inline_view();
    view.push_entry(user("first prompt"));
    view.push_entry(assistant("first answer", false));
    view.push_entry(user("second prompt"));
    let (clear, rows) = batch_text(&mut view, 60, 20);
    assert!(!clear, "a fresh terminal's scrollback is never cleared");
    assert_eq!(count(&rows, "first prompt"), 1);
    assert_eq!(count(&rows, "first answer"), 1);
    assert_eq!(count(&rows, "second prompt"), 1);
    // Redraws at the same geometry commit nothing more.
    for _ in 0..3 {
        let (clear, rows) = batch_text(&mut view, 60, 20);
        assert!(!clear);
        assert!(rows.is_empty(), "{rows:?}");
    }
    // The live region no longer holds the committed entries.
    let (live, _) = view.render_inline_live(60, 20);
    let live: Vec<String> = live.iter().map(crate::app::plain_row).collect();
    assert_eq!(count(&live, "first prompt"), 0, "{live:?}");
}

#[test]
fn a_streaming_reply_stays_live_until_it_settles() {
    let mut view = inline_view();
    view.push_entry(user("question"));
    view.push_entry(assistant("partial", true));
    view.working = Some(working());
    let (_, rows) = batch_text(&mut view, 60, 20);
    assert_eq!(count(&rows, "question"), 1);
    assert_eq!(count(&rows, "partial"), 0, "the stream is not final");
    let (live, _) = view.render_inline_live(60, 20);
    let live: Vec<String> = live.iter().map(crate::app::plain_row).collect();
    assert_eq!(
        count(&live, "partial"),
        1,
        "the stream renders live: {live:?}"
    );
    // The stream settles in place; the turn ends.
    view.prepare_entry_mutation(1);
    if let Some(ChatEntry::Assistant(message)) = view.chat.get_mut(1) {
        message.blocks = vec![MessageBlock::Text("complete answer".to_string())];
        message.streaming = false;
    }
    view.mark_entry_stale(1);
    view.working = None;
    let (_, rows) = batch_text(&mut view, 60, 20);
    assert_eq!(count(&rows, "complete answer"), 1);
    assert_eq!(count(&rows, "question"), 0, "never re-committed");
}

#[test]
fn a_resize_replays_the_committed_transcript_over_a_cleared_terminal() {
    let mut view = inline_view();
    view.push_entry(user("prompt"));
    view.push_entry(assistant("answer", false));
    let _ = batch_text(&mut view, 60, 20);
    let (clear, rows) = batch_text(&mut view, 40, 20);
    assert!(clear, "a width change clears and replays");
    assert_eq!(count(&rows, "prompt"), 1);
    assert_eq!(count(&rows, "answer"), 1);
    // The replay is itself committed once.
    let (clear, rows) = batch_text(&mut view, 40, 20);
    assert!(!clear);
    assert!(rows.is_empty());
    // A detail change re-lays the scrollback out the same way.
    view.detail = Detail::All;
    let (clear, rows) = batch_text(&mut view, 40, 20);
    assert!(clear);
    assert_eq!(count(&rows, "answer"), 1);
}

#[test]
fn a_replaced_transcript_commits_once_over_a_cleared_terminal() {
    let mut view = inline_view();
    // The attach's snapshot: nothing was written yet, so no clear.
    view.clear_chat();
    view.push_entry(user("history"));
    let (clear, rows) = batch_text(&mut view, 60, 20);
    assert!(!clear, "the first load never clears the shell's scrollback");
    assert_eq!(count(&rows, "history"), 1);
    // A reconnect rebuild replaces the transcript: one clear, one copy.
    view.clear_chat();
    view.push_entry(user("history"));
    view.push_entry(user("more"));
    let (clear, rows) = batch_text(&mut view, 60, 20);
    assert!(clear);
    assert_eq!(count(&rows, "history"), 1);
    assert_eq!(count(&rows, "more"), 1);
}

#[test]
fn a_second_inline_surface_clears_the_first_ones_transcript() {
    let mut commit = InlineCommit::new(true);
    assert!(
        commit.clear,
        "a reopened session clears the earlier transcript"
    );
    commit.note_clear();
    assert!(commit.clear);
    assert!(!InlineCommit::new(false).clear);
}

#[test]
fn splices_keep_the_committed_boundary_on_the_same_entries() {
    let mut commit = InlineCommit {
        committed: 4,
        ..InlineCommit::default()
    };
    // Older history prepended above the scrollback is never written.
    commit.note_splice(0..0, 3);
    assert_eq!(commit.committed, 7);
    // Leading entries dropped.
    commit.note_splice(0..2, 0);
    assert_eq!(commit.committed, 5);
    // A splice below the boundary leaves it.
    commit.note_splice(6..7, 2);
    assert_eq!(commit.committed, 5);
    // A splice across the boundary: its replacement counts as written.
    commit.note_splice(4..6, 1);
    assert_eq!(commit.committed, 5);
    commit.note_truncate(3);
    assert_eq!(commit.committed, 3);
    // Before anything is committed, a prepend is part of the first commit.
    let mut fresh = InlineCommit::default();
    fresh.note_splice(0..0, 3);
    assert_eq!(fresh.committed, 0);
}

#[test]
fn a_popped_trailing_entry_moves_the_boundary_back() {
    let mut view = inline_view();
    view.push_entry(user("a"));
    view.push_entry(user("b"));
    let _ = batch_text(&mut view, 60, 20);
    assert_eq!(
        view.inline.as_ref().map(|state| state.commit.committed()),
        Some(2)
    );
    let _ = view.pop_chat_entry();
    assert_eq!(
        view.inline.as_ref().map(|state| state.commit.committed()),
        Some(1)
    );
    view.push_entry(user("c"));
    let (_, rows) = batch_text(&mut view, 60, 20);
    assert_eq!(count(&rows, "c"), 1);
    assert_eq!(count(&rows, "a"), 0);
}

#[test]
fn the_exit_commit_forces_unfinished_entries_out() {
    let mut view = inline_view();
    view.push_entry(user("q"));
    view.push_entry(assistant("cut off", true));
    let _ = batch_text(&mut view, 60, 20);
    let batch = view.inline_commit_batch(60, 20, true).expect("inline");
    let rows: Vec<String> = batch.rows.iter().map(crate::app::plain_row).collect();
    assert_eq!(count(&rows, "cut off"), 1);
}

#[test]
fn the_live_region_fits_the_screen_and_keeps_the_dock() {
    let mut view = inline_view();
    view.push_entry(user("q"));
    let long = (0..80)
        .map(|i| format!("line {i}"))
        .collect::<Vec<_>>()
        .join("\n\n");
    view.push_entry(assistant(&long, true));
    view.working = Some(working());
    let _ = batch_text(&mut view, 60, 12);
    let (live, _) = view.render_inline_live(60, 12);
    assert_eq!(live.len(), 12, "cropped to the screen height");
    let live: Vec<String> = live.iter().map(crate::app::plain_row).collect();
    assert_eq!(
        count(&live, "line 0"),
        0,
        "the top of the stream is cropped"
    );
}

#[test]
fn a_fullscreen_view_carries_no_inline_state() {
    let mut view = AgentView::new(Theme::builtin("prime", ColorMode::TrueColor));
    assert!(!view.is_inline());
    view.push_entry(user("q"));
    assert!(view.inline_commit_batch(60, 20, false).is_none());
}
