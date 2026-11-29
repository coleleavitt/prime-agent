//! The worker's live side-question runs: the run registry, the
//! `start_side_question`/`abort_side_question` handlers with their exact
//! error strings, and the `side_question_event` frames pushed to the supervisor.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use pa_core::session_engine::side_question::{SideQuestionSink, SideQuestionTurn};
use pa_types::sync::MutexExt;
use serde_json::{Map, Value, json};

use crate::agent_engine::AgentSessionEngine;
use crate::engine::{
    SIDE_QUESTION_STATUS_RUNNING,
    SideQuestionOutcome,
    SideQuestionRequest,
    side_question_event_value,
};
use crate::protocol::{DaemonOutbound, DaemonResponse, response_failure, response_success};
use crate::worker::{EventPump, OutboundFrame};

struct SideQuestionRun {
    client_id: String,
    abort: pa_agent::abort::AbortController,
}

pub(crate) struct SideQuestionManager {
    engine: Arc<AgentSessionEngine>,
    events: Arc<EventPump>,
    active_session_id: String,
    runs: Arc<Mutex<HashMap<String, SideQuestionRun>>>,
    /// Set (under the registry lock) once a close path begins aborting: a run
    /// admitted after would wedge on a turn no terminal event will ever settle.
    closing: AtomicBool,
}

impl SideQuestionManager {
    pub(crate) fn new(
        engine: Arc<AgentSessionEngine>,
        events: Arc<EventPump>,
        active_session_id: String,
    ) -> Self {
        SideQuestionManager {
            engine,
            events,
            active_session_id,
            runs: Arc::new(Mutex::new(HashMap::new())),
            closing: AtomicBool::new(false),
        }
    }

    /// `start_side_question`: one run per client per session; the response
    /// acknowledges before the run answers, results stream as `side_question_event` frames.
    pub(crate) fn start(&self, payload: &Value) -> DaemonResponse {
        let side_question_id = payload
            .get("sideQuestionId")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        if side_question_id.is_empty() {
            return response_failure(
                None,
                "start_side_question",
                "Side question id is required",
                None,
            );
        }
        let question = payload
            .get("question")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        if question.is_empty() {
            return response_failure(
                None,
                "start_side_question",
                "Question cannot be empty",
                None,
            );
        }
        let client_id = payload
            .get("clientId")
            .and_then(Value::as_str)
            .unwrap_or("anonymous")
            .to_string();
        let previous_turns: Vec<SideQuestionTurn> = payload
            .get("previousTurns")
            .and_then(Value::as_array)
            .map(|turns| {
                turns
                    .iter()
                    .filter_map(|turn| serde_json::from_value(turn.clone()).ok())
                    .collect()
            })
            .unwrap_or_default();

        let controller = pa_agent::abort::AbortController::new();
        {
            let mut runs = self.runs.lock_or_recover();
            // The admission check rides the registry lock: `abort_all` sets
            // `closing` under the same lock, so a start is either admitted
            // before the close's aborts or rejected once the close owns the registry.
            if self.closing.load(Ordering::SeqCst) {
                return response_failure(
                    None,
                    "start_side_question",
                    &format!("Active session {} is closing", self.active_session_id),
                    None,
                );
            }
            if runs.contains_key(&side_question_id) {
                return response_failure(
                    None,
                    "start_side_question",
                    &format!("Side question already exists: {side_question_id}"),
                    None,
                );
            }
            if runs.values().any(|run| run.client_id == client_id) {
                return response_failure(
                    None,
                    "start_side_question",
                    "A side question is already running for this client and session",
                    None,
                );
            }
            runs.insert(
                side_question_id.clone(),
                SideQuestionRun {
                    client_id,
                    abort: controller.clone(),
                },
            );
        }
        self.spawn_run(side_question_id, question, previous_turns, controller);
        response_success(None, "start_side_question", None)
    }

    /// `abort_side_question` (TS handler): only the owner client can abort.
    pub(crate) fn abort(&self, payload: &Value) -> DaemonResponse {
        let side_question_id = payload
            .get("sideQuestionId")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        let client_id = payload
            .get("clientId")
            .and_then(Value::as_str)
            .unwrap_or("anonymous")
            .to_string();
        let runs = self.runs.lock_or_recover();
        let aborted = match runs.get(&side_question_id) {
            Some(run) if run.client_id == client_id => {
                run.abort.abort();
                true
            }
            _ => false,
        };
        response_success(
            None,
            "abort_side_question",
            Some(json!({ "aborted": aborted })),
        )
    }

    /// Abort every run owned by `client_id`. The entries STAY registered: each
    /// run drops its own entry and queues its terminal cancelled event under
    /// one registry hold, so a detach racing a close cannot empty the registry.
    pub(crate) fn abort_for_client(&self, client_id: &str) {
        let runs = self.runs.lock_or_recover();
        for run in runs.values() {
            if run.client_id == client_id {
                run.abort.abort();
            }
        }
    }

    /// Abort every live run (session close) and close the admission gate: the
    /// drained registry means every cancelled event was queued.
    pub(crate) fn abort_all(&self) {
        let runs = self.runs.lock_or_recover();
        self.closing.store(true, Ordering::SeqCst);
        for run in runs.values() {
            run.abort.abort();
        }
    }

    /// Abort every live run and wait (bounded) for their terminal events to
    /// queue: the cancelled events must reach the client before the exit.
    pub(crate) async fn abort_all_and_settle(&self, settle_timeout: Duration) {
        self.abort_all();
        let deadline = tokio::time::Instant::now() + settle_timeout;
        loop {
            let drained = self.runs.lock_or_recover().is_empty();
            if drained || tokio::time::Instant::now() >= deadline {
                return;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    /// Spawn the run task: the engine call runs on a blocking thread while
    /// the task emits the event frames and owns the registry lifetime.
    fn spawn_run(
        &self,
        side_question_id: String,
        question: String,
        previous_turns: Vec<SideQuestionTurn>,
        controller: pa_agent::abort::AbortController,
    ) {
        let engine = Arc::clone(&self.engine);
        let runs = Arc::clone(&self.runs);
        let sink_events = self.events.clone();
        let sink_active_session_id = self.active_session_id.clone();
        let events = self.events.clone();
        let active_session_id = self.active_session_id.clone();
        let sink_request = SideQuestionRequest {
            side_question_id: side_question_id.clone(),
            question: question.clone(),
            previous_turns: Vec::new(),
        };
        let engine_request = SideQuestionRequest {
            side_question_id: side_question_id.clone(),
            question: question.clone(),
            previous_turns,
        };
        // The streaming sink emits one running event per partial answer.
        let sink: SideQuestionSink = Arc::new(move |answer| {
            let event = side_question_event_value(
                &sink_request,
                answer,
                SIDE_QUESTION_STATUS_RUNNING,
                None,
            );
            emit_side_question_frame(&sink_events, &sink_active_session_id, event);
            true
        });
        tokio::spawn(async move {
            // The run opens with a running event before the engine streams (TS emits
            // `running` at the start of the done chain).
            let initial = SideQuestionRequest {
                side_question_id: side_question_id.clone(),
                question: question.clone(),
                previous_turns: Vec::new(),
            };
            emit_side_question_frame(
                &events,
                &active_session_id,
                side_question_event_value(&initial, "", SIDE_QUESTION_STATUS_RUNNING, None),
            );
            let outcome = {
                let engine = Arc::clone(&engine);
                let signal = controller.signal();
                let sink = Arc::clone(&sink);
                tokio::task::spawn_blocking(move || {
                    engine.run_side_question(engine_request, &signal, &sink)
                })
                .await
            };
            let outcome = outcome.unwrap_or_else(|join_error| SideQuestionOutcome::Failed {
                answer: String::new(),
                error: format!("side question run failed: {join_error}"),
            });
            let event_request = SideQuestionRequest {
                side_question_id: side_question_id.clone(),
                question,
                previous_turns: Vec::new(),
            };
            let event = side_question_event_value(
                &event_request,
                outcome.answer(),
                outcome.status_str(),
                outcome.error_message(),
            );
            // The registry entry drops BEFORE the terminal frame queues, both under
            // ONE registry hold: a same-id restart reacting to the cancelled event
            // reads the id as free (with the emit first, TS's own order, a fast
            // restart could read a stale "Side question already exists").
            {
                let mut runs = runs.lock_or_recover();
                runs.remove(&side_question_id);
                emit_side_question_frame(&events, &active_session_id, event);
            }
        });
    }
}

fn emit_side_question_frame(events: &Arc<EventPump>, active_session_id: &str, event: Value) {
    let outbound = DaemonOutbound::SideQuestionEvent {
        active_session_id: active_session_id.to_string(),
        event,
        rest: Map::default(),
    };
    let payload = serde_json::to_vec(&outbound).unwrap_or_default();
    events.send(OutboundFrame::side_question_event(payload));
}
