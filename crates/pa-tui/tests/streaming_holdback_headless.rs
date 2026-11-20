//! Headless e2e for the streaming newline hold-back (`markdown::streaming_source`, Codex
//! `markdown_stream.rs`): a table row streamed token by token never reaches the screen half
//! received, so the rows above it are never re-measured mid-line, and the settled message shows
//! the whole table.
#![cfg(unix)]

mod support;

use std::io::{BufRead, BufReader};
use std::os::unix::net::{UnixListener, UnixStream};
use std::time::Duration;

use pa_tui::interactive::{
    HeadlessPlan,
    HeadlessStep,
    InteractiveOptions,
    UiMode,
    run_interactive,
};
use serde_json::{Value, json};
use support::{options, write_json};

const BARRIER_TIMEOUT_MS: u64 = 5000;
/// The source before the streamed row: prose, then a table with two complete rows.
const HEAD: &str = "Streaming intro.\n\n| Name | Value |\n| --- | --- |\n| a | 1 |\n";
/// The row that streams in pieces; its cell is wider than any column above it, so a
/// half-received render would re-measure (and redraw) every row of the table.
const ROW: &str = "| zz-held-row-with-a-long-name | 22222 |\n";
const TAIL: &str = "\nAll done.";

/// Serve one client: attach answers with the empty-session snapshot and spawns the streaming
/// reply; every other command gets one success response.
fn serve(listener: &UnixListener) {
    let (stream, _) = listener.accept().expect("accept");
    let mut writer = stream.try_clone().expect("clone mock socket");
    let mut reader = BufReader::new(stream);

    write_json(
        &mut writer,
        &json!({
            "type": "daemon_hello",
            "protocol": { "name": "prime-agent.daemon", "version": 7 },
            "serverCapabilities": [],
            "clientId": "mock",
        }),
    );

    let mut line = String::new();
    loop {
        line.clear();
        match reader.read_line(&mut line) {
            Ok(0) | Err(_) => break,
            Ok(_) => {}
        }
        let Ok(envelope) = serde_json::from_str::<Value>(line.trim()) else {
            continue;
        };
        let id = envelope.get("id").and_then(Value::as_str).unwrap_or("");
        let command_type = envelope
            .get("command")
            .and_then(|command| command.get("type"))
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        match command_type.as_str() {
            "attach" => {
                write_json(&mut writer, &attach_data(id));
                // The reply streams on its own handle while this loop keeps answering.
                let stream_writer = writer.try_clone().expect("clone stream socket");
                std::thread::spawn(move || stream_reply(stream_writer));
            }
            // create, get_commands, get_session_stats, detach: one success covers all.
            _ => {
                write_json(
                    &mut writer,
                    &json!({
                        "type": "response",
                        "id": id,
                        "command": command_type,
                        "success": true,
                        "data": {
                            "activeSessionId": "s1",
                            "id": "s1",
                            "sessionId": "sess-1",
                            "sessionFile": "/tmp/sess-1.jsonl",
                        },
                    }),
                );
            }
        }
    }
}

/// Stream the reply: the head, then the row a few chars at a time with a pause on each partial
/// state (long enough for a frame), then the settled message.
fn stream_reply(mut writer: UnixStream) {
    let event = |payload: Value| {
        json!({
            "type": "session_event",
            "activeSessionId": "s1",
            "event": payload,
        })
    };
    let update = |text: &str| {
        event(json!({
            "type": "message_update",
            "message": {
                "role": "assistant",
                "content": [{ "type": "text", "text": text }],
            },
            "assistantMessageEvent": { "type": "text_delta", "delta": "" },
        }))
    };
    write_json(&mut writer, &event(json!({ "type": "turn_start" })));
    let mut text = HEAD.to_string();
    write_json(&mut writer, &update(&text));
    let chars: Vec<char> = ROW.chars().collect();
    for piece in chars.chunks(4) {
        std::thread::sleep(Duration::from_millis(60));
        text.extend(piece);
        write_json(&mut writer, &update(&text));
    }
    std::thread::sleep(Duration::from_millis(60));
    text.push_str(TAIL);
    write_json(&mut writer, &update(&text));
    std::thread::sleep(Duration::from_millis(60));
    write_json(
        &mut writer,
        &event(json!({
            "type": "message_end",
            "message": {
                "role": "assistant",
                "stopReason": "stop",
                "content": [{ "type": "text", "text": text }],
            },
        })),
    );
    write_json(&mut writer, &event(json!({ "type": "turn_end" })));
    write_json(&mut writer, &event(json!({ "type": "agent_end" })));
}

/// The attach result: one empty, quiet session.
fn attach_data(id: &str) -> Value {
    json!({
        "type": "response",
        "id": id,
        "command": "attach",
        "success": true,
        "data": {
            "activeSessionId": "s1",
            "snapshot": {
                "state": {
                    "sessionId": "sess-1",
                    "sessionName": "busy stream session",
                    "isStreaming": false,
                },
                "messages": [],
            },
        },
    })
}

/// Run one plan against the mock and return the rendered frames.
fn run_plan(steps: Vec<HeadlessStep>) -> Vec<String> {
    // Scrub the ambient TMUX variable: its startup notice must not reach the frames.
    pa_types::env::remove_var("TMUX");
    let dir = tempfile::TempDir::new().expect("temp dir");
    let socket = dir.path().join("tui.sock");
    let listener = UnixListener::bind(&socket).expect("bind mock socket");
    let handle = std::thread::spawn(move || serve(&listener));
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
        .block_on(run_interactive(
            InteractiveOptions {
                fullscreen_mouse: false,
                ..options(socket)
            },
            UiMode::Headless(plan),
        ))
        .expect("interactive run");
    handle.join().expect("mock supervisor finished");
    outcome.frames
}

#[test]
fn a_streamed_table_row_never_renders_half_received() {
    let frames = run_plan(vec![
        HeadlessStep::WaitRender {
            needle: "Streaming intro.".to_string(),
            timeout_ms: BARRIER_TIMEOUT_MS,
        },
        HeadlessStep::WaitRender {
            needle: "All done.".to_string(),
            timeout_ms: BARRIER_TIMEOUT_MS,
        },
    ]);
    let all = frames.join("\n");
    assert!(
        !all.contains("timed out waiting"),
        "a render barrier timed out:\n{all}"
    );
    // Mid-stream frames exist (the intro rendered before the row finished) ...
    assert!(
        frames
            .iter()
            .any(|frame| frame.contains("Streaming intro.") && !frame.contains("zz-held")),
        "no mid-stream frame was captured:\n{all}"
    );
    // ... and none of them shows a fragment of the row without the whole cell.
    for frame in &frames {
        if frame.contains("zz-") {
            assert!(
                frame.contains("zz-held-row-with-a-long-name") && frame.contains("22222"),
                "a half-received table row reached the screen:\n{frame}"
            );
        }
    }
    let last = frames.last().expect("frames");
    assert!(
        last.contains("zz-held-row-with-a-long-name") && last.contains("All done."),
        "{last}"
    );
}
