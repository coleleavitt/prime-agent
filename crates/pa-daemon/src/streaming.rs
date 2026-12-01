//! Live token-stream coalescing: the emit path parks `message_update` frames in a
//! single-slot coalescer — a flusher emits at most one parked update per interval;
//! every other frame flushes the parked update first, so wire order stays identical.
//! The deltas are ADDITIVE, so the parked run merges delta text; block-end events flush it.
//! A parked update takes its event sequence when it is sent, under the core lock, so the
//! session's sequence stays gap-free and in wire order.
//!
//! The coalescer also keeps the core's in-progress assistant message (the attach summary's
//! `streamingMessage`): every sent update sets it, the message's end clears it.

use std::sync::Mutex;
use std::time::Duration;

use pa_types::sync::MutexExt;
use serde_json::{Value, json};

use crate::engine::AssistantSnapshot;
use crate::worker::{EventPump, SessionCore};

/// One parked update flushes per interval; anything parked longer is a
/// stream stall, so this bounds both broadcast rate and update staleness.
pub(crate) const UPDATE_FLUSH_INTERVAL: Duration = Duration::from_millis(50);

/// The parked `message_update`: the newest snapshot plus the merged
/// additive delta run of the superseded frames.
struct PendingUpdate {
    message: AssistantSnapshot,
    /// The stream event kind of the parked run (`text_delta`, ...).
    kind: String,
    /// The concatenated delta text of every merged frame of the same kind.
    delta: String,
}

/// Single-slot coalescer for one turn's `message_update` frames. Shared
/// between the turn's emit path (park/direct-send) and the flusher task;
/// every send happens under the core lock and then `inner`, so frame order is total.
pub(crate) struct TurnStreamCoalescer {
    inner: Mutex<CoalescerInner>,
}

struct CoalescerInner {
    /// The latest parked update. Replaced by newer snapshots of the same
    /// stream-event kind (their delta text merges into `delta`).
    pending: Option<PendingUpdate>,
    /// The turn ended: park no more, flush nothing, stop the flusher.
    closed: bool,
}

impl TurnStreamCoalescer {
    pub(crate) fn new() -> Self {
        TurnStreamCoalescer {
            inner: Mutex::new(CoalescerInner {
                pending: None,
                closed: false,
            }),
        }
    }

    /// Park one streamed update: the newest snapshot wins; the delta merges into the
    /// parked run (same kind) or starts a fresh one. `false` when the turn already ended.
    pub(crate) fn park_update(&self, message: AssistantSnapshot, kind: &str, delta: &str) -> bool {
        let mut inner = self.inner.lock_or_recover();
        if inner.closed {
            return false;
        }
        match &mut inner.pending {
            // Same kind: the newer snapshot wins and its delta text joins
            // the run (deltas are additive for delta-mapping consumers).
            Some(pending) if pending.kind == kind => {
                pending.delta.push_str(delta);
                pending.message = message;
            }
            // Kind switch: the newer snapshot wins whole. A `*_start`
            // event carries no delta, so nothing additive is lost.
            _ => {
                inner.pending = Some(PendingUpdate {
                    message,
                    kind: kind.to_string(),
                    delta: delta.to_string(),
                });
            }
        }
        true
    }

    /// Send every frame in `frames` directly, after flushing any parked update first. The
    /// caller holds the core lock, so the flusher can never interleave between the parked
    /// update and its settling frame.
    pub(crate) fn send_direct(
        &self,
        core: &mut SessionCore,
        events: &EventPump,
        frames: Vec<Value>,
    ) {
        let mut inner = self.inner.lock_or_recover();
        Self::flush_locked(&mut inner, core, events);
        for frame in frames {
            track_streaming_message(core, &frame);
            core.emit_event(events, frame);
        }
    }

    /// Flusher tick: send the parked update when one is waiting.
    /// Returns `false` once the turn closed and the flusher should stop.
    pub(crate) fn flush_pending(&self, core: &Mutex<SessionCore>, events: &EventPump) -> bool {
        {
            let inner = self.inner.lock_or_recover();
            if inner.closed {
                return false;
            }
            if inner.pending.is_none() {
                return true;
            }
        }
        // The core lock comes first (the emit path's order); the slot is re-checked under it.
        let mut core = core.lock_or_recover();
        let mut inner = self.inner.lock_or_recover();
        if inner.closed {
            return false;
        }
        Self::flush_locked(&mut inner, &mut core, events);
        true
    }

    /// End of turn: nothing parked after this point is sent (an aborted
    /// turn's stale partial must not appear after its settle events),
    /// anything still parked is dropped, and no reply is in progress any more.
    pub(crate) fn close(&self, core: &mut SessionCore) {
        let mut inner = self.inner.lock_or_recover();
        inner.closed = true;
        inner.pending = None;
        core.streaming_message = None;
    }

    /// Serialize and send the parked update (the caller holds the core lock and `inner`):
    /// the wire conversion runs here, once per flush.
    fn flush_locked(inner: &mut CoalescerInner, core: &mut SessionCore, events: &EventPump) {
        let Some(pending) = inner.pending.take() else {
            return;
        };
        let Some(message) = pending.message.into_wire() else {
            return;
        };
        let mut event = json!({
            "type": "message_update",
            "message": message,
        });
        if !pending.kind.is_empty() {
            let mut stream_event = json!({ "type": pending.kind });
            if !pending.delta.is_empty() {
                stream_event["delta"] = json!(pending.delta);
            }
            event["assistantMessageEvent"] = stream_event;
        }
        track_streaming_message(core, &event);
        core.emit_event(events, event);
    }
}

/// Keep the core's in-progress assistant message in step with a frame going out: an
/// assistant message's start or update sets it, its end clears it.
fn track_streaming_message(core: &mut SessionCore, frame: &Value) {
    let Some(message) = frame
        .get("message")
        .filter(|message| message.get("role").and_then(Value::as_str) == Some("assistant"))
    else {
        return;
    };
    match frame.get("type").and_then(Value::as_str) {
        Some("message_start" | "message_update") => {
            core.streaming_message = Some(message.clone());
        }
        Some("message_end") => core.streaming_message = None,
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn assistant(text: &str) -> Value {
        json!({ "role": "assistant", "content": [{ "type": "text", "text": text }] })
    }

    fn sent(
        receiver: &mut tokio::sync::broadcast::Receiver<
            std::sync::Arc<crate::worker::OutboundFrame>,
        >,
    ) -> Vec<(u64, String)> {
        let mut frames = Vec::new();
        while let Ok(frame) = receiver.try_recv() {
            let value: Value = serde_json::from_slice(&frame.payload).unwrap();
            frames.push((
                value["meta"]["sequence"].as_u64().unwrap(),
                value["event"]["type"].as_str().unwrap().to_string(),
            ));
        }
        frames
    }

    #[test]
    fn the_partial_reply_is_kept_mid_turn_and_cleared_at_its_end() {
        let pump = EventPump::new();
        let core = Mutex::new(SessionCore::new("s1".to_string()));
        let coalescer = TurnStreamCoalescer::new();
        coalescer.send_direct(
            &mut core.lock().unwrap(),
            &pump,
            vec![json!({ "type": "message_start", "message": assistant("") })],
        );
        assert!(coalescer.park_update(
            AssistantSnapshot::Wire(assistant("Hel")),
            "text_delta",
            "Hel"
        ));
        assert!(coalescer.park_update(
            AssistantSnapshot::Wire(assistant("Hello")),
            "text_delta",
            "lo"
        ));
        assert!(coalescer.flush_pending(&core, &pump));
        assert_eq!(
            core.lock().unwrap().streaming_message,
            Some(assistant("Hello"))
        );
        coalescer.send_direct(
            &mut core.lock().unwrap(),
            &pump,
            vec![json!({ "type": "message_end", "message": assistant("Hello") })],
        );
        assert_eq!(core.lock().unwrap().streaming_message, None);
    }

    #[test]
    fn a_parked_update_takes_its_sequence_when_sent_so_the_stream_has_no_gaps() {
        let pump = EventPump::new();
        let mut receiver = pump.subscribe();
        let core = Mutex::new(SessionCore::new("s1".to_string()));
        let coalescer = TurnStreamCoalescer::new();
        // Three updates merge into one frame; the block end flushes it first.
        for text in ["a", "ab", "abc"] {
            assert!(coalescer.park_update(
                AssistantSnapshot::Wire(assistant(text)),
                "text_delta",
                "x"
            ));
        }
        coalescer.send_direct(
            &mut core.lock().unwrap(),
            &pump,
            vec![json!({ "type": "message_end", "message": assistant("abc") })],
        );
        assert_eq!(
            sent(&mut receiver),
            vec![
                (1, "message_update".to_string()),
                (2, "message_end".to_string())
            ]
        );
        assert_eq!(core.lock().unwrap().event_log.last_sequence(), 2);
    }

    #[test]
    fn a_closed_turn_drops_its_parked_update_and_partial() {
        let pump = EventPump::new();
        let core = Mutex::new(SessionCore::new("s1".to_string()));
        let coalescer = TurnStreamCoalescer::new();
        assert!(coalescer.park_update(AssistantSnapshot::Wire(assistant("a")), "text_delta", "a"));
        assert!(coalescer.flush_pending(&core, &pump));
        assert!(coalescer.park_update(AssistantSnapshot::Wire(assistant("ab")), "text_delta", "b"));
        coalescer.close(&mut core.lock().unwrap());
        assert_eq!(core.lock().unwrap().streaming_message, None);
        assert!(!coalescer.flush_pending(&core, &pump));
        assert_eq!(core.lock().unwrap().event_log.last_sequence(), 1);
    }
}
