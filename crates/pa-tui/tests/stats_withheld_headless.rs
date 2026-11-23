//! Headless e2e for the chat event loop when `get_session_stats` never answers: the tray's
//! context refresh runs off the event loop, so a settled turn and the keys typed after it still
//! paint long before the 10 s request bound, and a burst of queued frames folds in order and
//! runs to its end across the loop's per-frame drain budget.
#![cfg(unix)]
#![warn(clippy::allow_attributes_without_reason)]

mod support;

use std::os::unix::net::UnixStream;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use pa_tui::interactive::{HeadlessPlan, HeadlessStep};
use serde_json::{Value, json};
use support::{
    MockSupervisor,
    Request,
    attach_response,
    create_response,
    detach_response,
    options,
    run_headless,
    serve_connection,
    write_json,
};

/// Well under the client's 10 s request bound: a loop that awaited the withheld reply could
/// not paint inside it.
const PAINT_TIMEOUT_MS: u64 = 2500;
const SETTLED_REPLY: &str = "settled reply while stats hang";
const BURST: usize = 200;

fn event(writer: &mut UnixStream, payload: &Value) {
    write_json(
        writer,
        &json!({ "type": "session_event", "activeSessionId": "s1", "event": payload }),
    );
}

fn assistant(writer: &mut UnixStream, text: &str) {
    event(
        writer,
        &json!({
            "type": "message_end",
            "message": {
                "role": "assistant",
                "stopReason": "stop",
                "content": [{ "type": "text", "text": text }],
            },
        }),
    );
}

fn burst_line(index: usize) -> String {
    format!("burst-line-{index:03}")
}

impl MockSupervisor {
    /// Serve one connection: `get_session_stats` is read and never answered. The first prompt
    /// settles one reply; the second queues a burst of replies in one write run.
    fn serve(self, stats_reads: &AtomicUsize) {
        let (stream, _) = self.listener.accept().expect("accept");
        let mut prompts = 0;
        serve_connection(stream, &[], |writer, Request { id, kind, .. }| {
            let reply = match kind {
                "create" => create_response(id),
                "attach" => attach_response(id, "withheld stats"),
                "get_session_stats" => {
                    stats_reads.fetch_add(1, Ordering::SeqCst);
                    return true;
                }
                "prompt" => {
                    json!({ "type": "response", "id": id, "command": kind, "success": true })
                }
                "detach" => detach_response(id),
                _ => return false,
            };
            write_json(writer, &reply);
            if kind == "prompt" {
                prompts += 1;
                event(writer, &json!({ "type": "agent_start" }));
                event(writer, &json!({ "type": "turn_start" }));
                if prompts == 1 {
                    assistant(writer, SETTLED_REPLY);
                } else {
                    for index in 0..BURST {
                        assistant(writer, &burst_line(index));
                    }
                }
                event(writer, &json!({ "type": "turn_end" }));
                event(writer, &json!({ "type": "agent_end" }));
            }
            true
        });
    }
}

#[test]
fn a_withheld_stats_reply_never_holds_the_settled_turn_or_typed_keys() {
    let stats_reads = Arc::new(AtomicUsize::new(0));
    let start = std::time::Instant::now();
    let outcome = run_headless(
        HeadlessPlan {
            steps: vec![
                HeadlessStep::Submit("first".to_string()),
                HeadlessStep::WaitRender {
                    needle: SETTLED_REPLY.to_string(),
                    timeout_ms: PAINT_TIMEOUT_MS,
                },
                HeadlessStep::Type("typed-after-settle".to_string()),
                HeadlessStep::WaitRender {
                    needle: "typed-after-settle".to_string(),
                    timeout_ms: PAINT_TIMEOUT_MS,
                },
                HeadlessStep::Key(crossterm::event::KeyEvent::new(
                    crossterm::event::KeyCode::Enter,
                    crossterm::event::KeyModifiers::NONE,
                )),
                HeadlessStep::WaitRender {
                    needle: burst_line(BURST - 1),
                    timeout_ms: PAINT_TIMEOUT_MS,
                },
                HeadlessStep::WaitIdle {
                    timeout_ms: PAINT_TIMEOUT_MS,
                },
            ],
            width: 100,
            height: 30,
        },
        options,
        {
            let stats_reads = stats_reads.clone();
            move |socket| {
                let supervisor = MockSupervisor::bind(socket);
                move || supervisor.serve(&stats_reads)
            }
        },
    );
    let frames = outcome.frames.join("\n");
    // A wait that times out only moves on, so the bound is checked on the clock: the whole plan,
    // two settled turns included, ran well inside the client's 10 s request bound that a loop
    // awaiting the withheld reply would sit out.
    let elapsed = start.elapsed();
    assert!(
        elapsed < std::time::Duration::from_millis(2 * PAINT_TIMEOUT_MS),
        "the turns and the typed keys painted without waiting on the stats reply: {elapsed:?}"
    );
    assert!(
        stats_reads.load(Ordering::SeqCst) >= 1,
        "the settled turn asked for the tray's context"
    );
    let settled = outcome
        .frames
        .iter()
        .position(|frame| frame.contains(SETTLED_REPLY))
        .unwrap_or_else(|| panic!("the settled reply painted:\n{frames}"));
    assert!(
        outcome.frames[settled..]
            .iter()
            .any(|frame| frame.contains("typed-after-settle")),
        "the keys typed after the settle painted:\n{frames}"
    );
    // The burst folds in order: the last frame shows its tail, ascending, ending on the last.
    let last = outcome
        .frames
        .iter()
        .rev()
        .find(|frame| frame.contains(&burst_line(BURST - 1)))
        .unwrap_or_else(|| panic!("the burst ran to its end:\n{frames}"));
    let shown: Vec<usize> = last
        .lines()
        .filter_map(|line| line.trim().strip_prefix("burst-line-"))
        .filter_map(|number| number.trim().parse().ok())
        .collect();
    assert!(shown.len() > 1, "the burst's tail is on screen:\n{last}");
    assert!(
        shown.windows(2).all(|pair| pair[1] == pair[0] + 1),
        "the burst painted in order: {shown:?}"
    );
    assert_eq!(shown.last(), Some(&(BURST - 1)));
}
