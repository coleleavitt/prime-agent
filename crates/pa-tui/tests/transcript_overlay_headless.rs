//! Headless e2e for the full-transcript overlay (codex's transcript search and select mode):
//! Alt+T opens the whole transcript, typing filters live and Enter jumps the main transcript to
//! the match; Alt+V opens the keyboard cursor, Space marks, `j` extends, and `y` copies the range
//! as Markdown (recorded `copies` stand in for the clipboard write).
#![cfg(unix)]
#![warn(clippy::allow_attributes_without_reason)]

mod support;

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use pa_tui::interactive::{HeadlessPlan, HeadlessStep, UiMode, run_interactive};
use serde_json::{Value, json};
use support::{
    MockSupervisor,
    Request,
    attach_response,
    create_response,
    detach_response,
    options,
    serve_connection,
    session_stats_response,
    write_json,
};

const PROSE: &str = "Here is a paragraph of prose that is wide enough to wrap across the hundred \
                     column frame when the transcript view renders it, and then some more words.";

fn serve(supervisor: &MockSupervisor, messages: Value) {
    let (stream, _) = supervisor.listener.accept().expect("accept");
    serve_connection(stream, &[], move |writer, Request { id, kind, .. }| {
        match kind {
            "create" => write_json(writer, &create_response(id)),
            "attach" => {
                let mut response = attach_response(id, "overlay session");
                response["data"]["snapshot"]["messages"] = messages.clone();
                write_json(writer, &response);
            }
            "get_session_stats" => write_json(writer, &session_stats_response(id)),
            "detach" => write_json(writer, &detach_response(id)),
            _ => return false,
        }
        true
    });
}

fn user(text: &str) -> Value {
    json!({ "role": "user", "content": [{ "type": "text", "text": text }] })
}

fn assistant(text: &str) -> Value {
    json!({ "role": "assistant", "content": [{ "type": "text", "text": text }] })
}

fn key(code: KeyCode, modifiers: KeyModifiers) -> HeadlessStep {
    HeadlessStep::Key(KeyEvent::new(code, modifiers))
}

fn run_plan(messages: Value, steps: Vec<HeadlessStep>) -> (Vec<String>, Vec<String>) {
    let dir = tempfile::TempDir::new().expect("temp dir");
    let socket = dir.path().join("tui.sock");
    let supervisor = MockSupervisor::bind(&socket);
    let handle = std::thread::spawn(move || serve(&supervisor, messages));
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .expect("tokio runtime");
    let plan = HeadlessPlan {
        steps,
        width: 100,
        height: 30,
    };
    let outcome = runtime
        .block_on(run_interactive(options(socket), UiMode::Headless(plan)))
        .expect("interactive run");
    let _ = handle.join();
    (outcome.frames, outcome.copies)
}

/// Forty one-row messages, the oldest carrying the needle: far above the 30-row frame, so only
/// the overlay's search can reach it without scrolling.
fn long_transcript() -> Value {
    let messages: Vec<Value> = (0..40)
        .map(|index| match index {
            0 => user("row 0 zebra needle"),
            index if index % 2 == 0 => user(&format!("row {index}")),
            index => assistant(&format!("answer {index}")),
        })
        .collect();
    json!(messages)
}

#[test]
fn alt_t_searches_the_whole_transcript_and_enter_jumps_there() {
    let steps = vec![
        key(KeyCode::Char('t'), KeyModifiers::ALT),
        HeadlessStep::Type("zebra".to_string()),
        HeadlessStep::WaitRender {
            needle: "/ zebra".to_string(),
            timeout_ms: 5_000,
        },
        key(KeyCode::Enter, KeyModifiers::NONE),
    ];
    let (frames, copies) = run_plan(long_transcript(), steps);
    let first = frames.first().expect("frames");
    assert!(
        !first.contains("row 0 zebra"),
        "the needle starts off screen: {first}"
    );
    let overlay = frames
        .iter()
        .find(|frame| frame.contains("/ zebra"))
        .unwrap_or_else(|| panic!("the live search found the needle: {frames:#?}"));
    assert!(overlay.contains("Transcript"), "{overlay}");
    assert!(overlay.contains("match 1/1"), "one match: {overlay}");
    assert!(overlay.contains("row 0 zebra needle"), "{overlay}");
    let last = frames.last().expect("frames");
    assert!(
        !last.contains("match 1/1") && !last.contains("Transcript \u{b7}"),
        "Enter closed the overlay: {last}"
    );
    assert!(
        last.contains("row 0 zebra needle"),
        "the main transcript jumped to the match: {last}"
    );
    assert!(copies.is_empty());
}

#[test]
fn alt_v_marks_lines_and_copies_them_as_markdown() {
    let answer = format!("{PROSE}\n\n```sh\nls -la\necho done\n```");
    let messages = json!([user("list the files"), assistant(&answer)]);
    let down = || HeadlessStep::Type("j".to_string());
    let steps = vec![
        key(KeyCode::Char('v'), KeyModifiers::ALT),
        // The cursor starts on the newest message's first line (the prose); mark it and
        // extend line by line (the wrapped prose is one step) over the blank line and the fence into
        // the first command.
        key(KeyCode::Char(' '), KeyModifiers::NONE),
        down(),
        down(),
        down(),
        HeadlessStep::WaitRender {
            needle: "4 lines marked".to_string(),
            timeout_ms: 5_000,
        },
        HeadlessStep::Type("y".to_string()),
    ];
    let (frames, copies) = run_plan(messages, steps);
    assert!(
        frames.iter().any(|frame| frame.contains("4 lines marked")),
        "the mark extended over four lines: {frames:#?}"
    );
    assert_eq!(
        copies,
        vec![format!("{PROSE}\n\n```sh\nls -la\n```")],
        "wrapped prose copied as one line and the cut code block closed"
    );
    let last = frames.last().expect("frames");
    assert!(
        !last.contains("lines marked"),
        "the copy closed the overlay: {last}"
    );
}
