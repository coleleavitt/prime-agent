//! The session's event stream: the one sequence every outbound session frame takes, the event
//! generation that names the numbering, and a bounded window of the frames already sent, so a
//! client that reconnects with its cursor gets the events it missed instead of a new snapshot.
//!
//! The sequence lives in this process's memory, so every worker process starts its own
//! generation (the process's generation id) and a cursor from an earlier process never replays.
//! A history rewrite (compaction, tree navigation and rewind, a session replacement) starts
//! another generation and empties the window: the events before it describe a transcript the
//! session no longer has. Making the sequence durable would let a cursor survive a worker
//! restart, but the events themselves (streamed partials, tool progress) are not journaled, so
//! there would be nothing to replay from.

use std::collections::VecDeque;

use pa_types::daemon::{
    DaemonEventCursor,
    DaemonEventMeta,
    DaemonReplayGap,
    DaemonReplayInfo,
    DaemonReplayStatus,
    DaemonResumeCursor,
};
use serde_json::Value;

use super::{EventPump, OutboundFrame};
use crate::protocol::{DaemonOutbound, create_daemon_event_meta};

/// The most frames the replay window keeps.
const WINDOW_FRAMES: usize = 2048;
/// The most payload bytes the replay window keeps (streamed partials repeat the whole message,
/// so bytes bound a long reply before the frame count does).
const WINDOW_BYTES: usize = 4 * 1024 * 1024;

pub(crate) struct EventLog {
    /// The worker process's generation id: the first generation, and the stem of the later ones.
    process_generation: String,
    rewrites: u64,
    generation: String,
    last_sequence: u64,
    /// Every frame sequenced after this one is still in the window.
    floor: u64,
    window: VecDeque<(u64, Vec<u8>)>,
    window_bytes: usize,
}

/// An attach's answer for the client's resume cursor.
pub(crate) struct Replay {
    pub(crate) info: DaemonReplayInfo,
    /// The frames after the cursor, oldest first, each marked `meta.replayed`; `None` when the
    /// client gets the snapshot (no cursor, or a [`DaemonReplayGap`]).
    pub(crate) events: Option<Vec<Value>>,
}

impl EventLog {
    pub(crate) fn new(process_generation: &str) -> Self {
        EventLog {
            process_generation: process_generation.to_string(),
            rewrites: 0,
            generation: process_generation.to_string(),
            last_sequence: 0,
            floor: 0,
            window: VecDeque::new(),
            window_bytes: 0,
        }
    }

    pub(crate) fn last_sequence(&self) -> u64 {
        self.last_sequence
    }

    pub(crate) fn cursor(&self) -> DaemonEventCursor {
        DaemonEventCursor {
            generation: self.generation.clone(),
            sequence: self.last_sequence,
        }
    }

    /// Sequence one frame, keep it for replay and send it. The caller holds the core lock, so
    /// frames reach the pump in sequence order.
    pub(crate) fn emit(
        &mut self,
        events: &EventPump,
        active_session_id: &str,
        frame: impl FnOnce(DaemonEventMeta) -> DaemonOutbound,
    ) {
        self.last_sequence += 1;
        let sequence = self.last_sequence;
        let meta =
            create_daemon_event_meta(active_session_id, sequence, None, Some(&self.generation));
        let payload = match serde_json::to_vec(&frame(meta)) {
            Ok(payload) => payload,
            Err(error) => {
                tracing::error!(sequence, %error, "session event frame did not serialize");
                return;
            }
        };
        self.window_bytes += payload.len();
        self.window.push_back((sequence, payload.clone()));
        while self.window.len() > WINDOW_FRAMES || self.window_bytes > WINDOW_BYTES {
            let Some((evicted, evicted_payload)) = self.window.pop_front() else {
                break;
            };
            self.window_bytes -= evicted_payload.len();
            self.floor = evicted;
        }
        events.send(OutboundFrame::session_event(payload));
    }

    /// The session's history was rewritten: cursors from before this point stop replaying.
    pub(crate) fn rewrite_history(&mut self) {
        self.rewrites += 1;
        self.generation = format!("{}.{}", self.process_generation, self.rewrites);
        self.floor = self.last_sequence;
        self.window.clear();
        self.window_bytes = 0;
    }

    /// What an attach answers for `resume`: without a cursor the snapshot; with a cursor of this
    /// generation still inside the window the frames after it; otherwise the snapshot and why.
    pub(crate) fn replay(&self, resume: Option<&DaemonResumeCursor>) -> Replay {
        let to_cursor = self.cursor();
        let Some(resume) = resume else {
            return Replay {
                info: DaemonReplayInfo {
                    status: DaemonReplayStatus::Complete,
                    from_sequence: None,
                    to_sequence: self.last_sequence,
                    from_cursor: None,
                    to_cursor: Some(to_cursor),
                    reason: None,
                },
                events: None,
            };
        };
        let from_sequence = resume
            .sequence
            .or(resume.event_sequence)
            .unwrap_or_default();
        let from_cursor = resume
            .generation
            .as_ref()
            .map(|generation| DaemonEventCursor {
                generation: generation.clone(),
                sequence: from_sequence,
            });
        let gap = if resume.generation.as_deref() != Some(self.generation.as_str()) {
            Some(DaemonReplayGap::GenerationChanged)
        } else if from_sequence > self.last_sequence {
            Some(DaemonReplayGap::CursorAhead)
        } else if from_sequence < self.floor {
            Some(DaemonReplayGap::CursorTooOld)
        } else {
            None
        };
        let events = gap.is_none().then(|| {
            self.window
                .iter()
                .filter(|(sequence, _)| *sequence > from_sequence)
                .filter_map(|(_, payload)| serde_json::from_slice::<Value>(payload).ok())
                .map(|mut frame| {
                    frame["meta"]["replayed"] = Value::Bool(true);
                    frame
                })
                .collect()
        });
        Replay {
            info: DaemonReplayInfo {
                status: if gap.is_some() {
                    DaemonReplayStatus::Unavailable
                } else {
                    DaemonReplayStatus::Complete
                },
                from_sequence: Some(from_sequence),
                to_sequence: self.last_sequence,
                from_cursor,
                to_cursor: Some(to_cursor),
                reason: gap,
            },
            events,
        }
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn emit_event(log: &mut EventLog, pump: &EventPump, event: Value) {
        log.emit(pump, "s1", |meta| DaemonOutbound::SessionEvent {
            active_session_id: "s1".to_string(),
            event,
            meta: Some(meta),
            rest: serde_json::Map::default(),
        });
    }

    fn emit(log: &mut EventLog, pump: &EventPump, n: u64) {
        for index in 0..n {
            emit_event(log, pump, json!({ "type": "probe", "index": index }));
        }
    }

    fn cursor(generation: &str, sequence: u64) -> DaemonResumeCursor {
        DaemonResumeCursor {
            active_session_id: None,
            generation: Some(generation.to_string()),
            sequence: Some(sequence),
            event_sequence: None,
        }
    }

    fn sequences(events: &[Value]) -> Vec<u64> {
        events
            .iter()
            .map(|frame| frame["meta"]["sequence"].as_u64().unwrap())
            .collect()
    }

    #[test]
    fn replays_the_frames_after_a_gap_in_order() {
        let pump = EventPump::new();
        let mut log = EventLog::new("g");
        emit(&mut log, &pump, 5);
        let replay = log.replay(Some(&cursor("g", 2)));
        assert_eq!(replay.info.status, DaemonReplayStatus::Complete);
        assert_eq!(replay.info.reason, None);
        let events = replay.events.unwrap();
        assert_eq!(sequences(&events), vec![3, 4, 5]);
        assert!(events.iter().all(|frame| frame["meta"]["replayed"] == true));
        assert_eq!(events[0]["event"]["index"], 2);
    }

    #[test]
    fn a_current_cursor_replays_nothing_and_never_overlaps_the_snapshot() {
        let pump = EventPump::new();
        let mut log = EventLog::new("g");
        emit(&mut log, &pump, 3);
        // The attach's cursor: everything at or below it is in the snapshot.
        let snapshot = log.cursor();
        let replay = log.replay(Some(&cursor("g", snapshot.sequence)));
        assert_eq!(replay.events.unwrap(), Vec::<Value>::new());
        // A frame sent after the attach starts right after the snapshot cursor.
        emit(&mut log, &pump, 1);
        let next = log.replay(Some(&cursor("g", snapshot.sequence)));
        assert_eq!(
            sequences(&next.events.unwrap()),
            vec![snapshot.sequence + 1]
        );
    }

    #[test]
    fn a_cursor_older_than_the_window_falls_back_to_the_snapshot() {
        let pump = EventPump::new();
        let mut log = EventLog::new("g");
        emit(&mut log, &pump, WINDOW_FRAMES as u64 + 10);
        let replay = log.replay(Some(&cursor("g", 5)));
        assert_eq!(replay.info.status, DaemonReplayStatus::Unavailable);
        assert_eq!(replay.info.reason, Some(DaemonReplayGap::CursorTooOld));
        assert!(replay.events.is_none());
        // The window's oldest cursor still replays.
        let oldest = log.replay(Some(&cursor("g", 10)));
        assert_eq!(oldest.events.unwrap().len(), WINDOW_FRAMES);
    }

    #[test]
    fn the_byte_bound_evicts_large_frames() {
        let pump = EventPump::new();
        let mut log = EventLog::new("g");
        let big = "x".repeat(WINDOW_BYTES / 3);
        for _ in 0..4 {
            emit_event(&mut log, &pump, json!({ "type": "probe", "text": big }));
        }
        assert_eq!(
            log.replay(Some(&cursor("g", 0))).info.reason,
            Some(DaemonReplayGap::CursorTooOld)
        );
        assert_eq!(
            sequences(&log.replay(Some(&cursor("g", 2))).events.unwrap()),
            vec![3, 4]
        );
    }

    #[test]
    fn a_cursor_from_another_worker_process_never_replays() {
        let pump = EventPump::new();
        let mut log = EventLog::new("second-process");
        emit(&mut log, &pump, 5);
        let replay = log.replay(Some(&cursor("first-process", 2)));
        assert_eq!(replay.info.reason, Some(DaemonReplayGap::GenerationChanged));
        assert!(replay.events.is_none());
        let without_generation = DaemonResumeCursor {
            generation: None,
            ..cursor("", 2)
        };
        assert_eq!(
            log.replay(Some(&without_generation)).info.reason,
            Some(DaemonReplayGap::GenerationChanged)
        );
    }

    #[test]
    fn a_history_rewrite_invalidates_older_cursors() {
        let pump = EventPump::new();
        let mut log = EventLog::new("g");
        emit(&mut log, &pump, 4);
        let before = log.cursor();
        log.rewrite_history();
        emit(&mut log, &pump, 2);
        let after = log.cursor();
        assert_ne!(before.generation, after.generation);
        assert_eq!(
            log.replay(Some(&cursor(&before.generation, 2))).info.reason,
            Some(DaemonReplayGap::GenerationChanged)
        );
        // A cursor taken at the rewrite replays only what followed it; the sequence keeps
        // counting across the rewrite.
        let at_rewrite = cursor(&after.generation, before.sequence);
        assert_eq!(
            sequences(&log.replay(Some(&at_rewrite)).events.unwrap()),
            vec![5, 6]
        );
    }

    #[test]
    fn a_cursor_ahead_of_the_session_falls_back() {
        let pump = EventPump::new();
        let mut log = EventLog::new("g");
        emit(&mut log, &pump, 2);
        assert_eq!(
            log.replay(Some(&cursor("g", 9))).info.reason,
            Some(DaemonReplayGap::CursorAhead)
        );
    }

    #[test]
    fn no_cursor_answers_the_snapshot() {
        let pump = EventPump::new();
        let mut log = EventLog::new("g");
        emit(&mut log, &pump, 2);
        let replay = log.replay(None);
        assert_eq!(replay.info.status, DaemonReplayStatus::Complete);
        assert!(replay.events.is_none());
        assert_eq!(replay.info.to_cursor, Some(log.cursor()));
    }

    #[test]
    fn frames_reach_the_pump_in_sequence_order() {
        let pump = EventPump::new();
        let mut receiver = pump.subscribe();
        let mut log = EventLog::new("g");
        emit(&mut log, &pump, 3);
        let mut seen = Vec::new();
        while let Ok(frame) = receiver.try_recv() {
            let value: Value = serde_json::from_slice(&frame.payload).unwrap();
            seen.push(value["meta"]["cursor"]["sequence"].as_u64().unwrap());
        }
        assert_eq!(seen, vec![1, 2, 3]);
    }
}
