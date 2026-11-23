//! The child-lifecycle concern: session creation (create/launch), the
//! prompt/kill/close routing, settle watching with its notices, and the
//! spawn-admission outbox types (`CreatedSessionIds`, `CreatedChild`).
use pa_core::session_engine::semantic_edges::ChildCancelledReason;
use pa_types::sync::MutexExt;

use super::run_state::{RunEvent, RunVerdict};
use super::{
    ANSWER_TEXT_MAX_CHARS,
    Arc,
    CREATE_TIMEOUT_MS,
    ChildCloseReason,
    ChildObservationSource,
    ChildRecord,
    Context,
    CustomMessage,
    DaemonCommand,
    DaemonSessionLifecycle,
    Duration,
    IDLE_WAIT_GRACE_MS,
    Instant,
    KILL_TIMEOUT_MS,
    Map,
    Mutex,
    NOTICE_DELIVERY_TIMEOUT_MS,
    PROMPT_TIMEOUT_MS,
    ParentIdentity,
    Path,
    PromptInput,
    RUNTIME_METADATA_PROMPT_MAX,
    Result,
    RlmChildTerminalNotice,
    STATE_TIMEOUT_MS,
    SupervisorChildSessionsInner,
    Value,
    WATCH_MAX_UNREACHABLE_POLLS,
    WATCH_POLL_INTERVAL_MS,
    WATCH_SETTLE_GRACE_MS,
    WATCH_WAIT_SLICE_MS,
    anyhow,
    cap_text,
    compact_rlm_text,
    create_rlm_child_failure_message_with,
    create_rlm_child_terminal_notice_with,
    json,
    now_ms,
};

/// Parsed ids of one created child session.
struct CreatedSessionIds {
    active_session_id: String,
    session_id: Option<String>,
    session_file: Option<String>,
    session_name: Option<String>,
}

pub(super) struct CreatedChild {
    pub(super) active_session_id: String,
    pub(super) session_id: Option<String>,
    pub(super) session_file: Option<String>,
    pub(super) session_name: Option<String>,
    pub(super) session_dir: String,
    pub(super) summary_rlm_depth: Option<u64>,
}

impl CreatedChild {
    fn from_summary(summary: &Value, session_dir: &Path) -> Result<Self> {
        let ids = SupervisorChildSessionsInner::created_summary_ids(summary)?;
        Ok(Self {
            active_session_id: ids.active_session_id,
            session_id: ids.session_id,
            session_file: ids.session_file,
            session_name: ids.session_name,
            session_dir: session_dir.to_string_lossy().to_string(),
            summary_rlm_depth: summary.get("rlmDepth").and_then(Value::as_u64),
        })
    }
}

/// The plain text of a custom row's content (the notice turn's model
/// prompt); `None` for non-text content shapes.
fn custom_message_text(message: &CustomMessage) -> Option<String> {
    match &message.content {
        pa_types::ai::UserContent::Text(text) => Some(text.clone()),
        pa_types::ai::UserContent::Blocks(_) => None,
    }
}

impl SupervisorChildSessionsInner {
    /// Create one child session over the supervisor link (no prompt yet);
    /// `model` is the resolved `provider/id` selector.
    ///
    /// `launch_env` is the environment the child's worker process runs
    /// in: the parent worker's own env (filtered) for an `rlm.spawn`
    /// child — TS runs those in-process inside the parent worker, so
    /// parity means the child inherits the parent's environment — or
    /// the minimal TS set for a depth-0 `create_session` root.
    #[expect(
        clippy::too_many_arguments,
        reason = "A child's creation takes its parent, identity, model and environment inputs separately, as the TS create path does"
    )]
    pub(super) async fn create_child(
        &self,
        child_id: &str,
        name: Option<&str>,
        // The spawned task's prompt, mirrored into the create runtime
        // metadata (`None` for a depth-0 resident session).
        prompt: Option<&str>,
        depth: u32,
        model: &str,
        thinking: Option<&str>,
        cwd: &str,
        session_dir: &Path,
        // The parent's in-flight turn request the child anchors to (TS
        // `spawnedByRequestId` rides the child's session options, never
        // the runtime metadata).
        spawned_by_request_id: Option<&str>,
        runtime_metadata: Option<Value>,
        identity: &ParentIdentity,
        launch_env: Option<std::collections::BTreeMap<String, String>>,
        // The typed agent the child runs as (`rlm.spawn(agent=...)`): the
        // worker appends its instructions and gates its tool scope.
        agent_definition: Option<&pa_core::agents::AgentDefinition>,
        // A fork's pre-seeded session file (`rlm.spawn(agent="fork")`):
        // the worker reopens it instead of starting a fresh session.
        session_path: Option<&Path>,
    ) -> Result<CreatedChild> {
        let mut config = json!({
            "cwd": cwd,
            "sessionDir": session_dir.to_string_lossy(),
            "rlmDepth": depth,
            "rlmMaxDepth": identity.rlm_max_depth,
        });
        if let Some((provider, id)) = model.split_once('/') {
            config["provider"] = json!(provider);
            config["model"] = json!(id);
        } else {
            config["model"] = json!(model);
        }
        if let Some(thinking) = thinking {
            config["thinking"] = json!(thinking);
        }
        if let Some(parent_file) = &identity.session_file {
            config["parentSessionPath"] = json!(parent_file);
        }
        if let Some(request_id) = spawned_by_request_id {
            config["spawnedByRequestId"] = json!(request_id);
        }
        if let Some(sandbox) = &identity.sandbox {
            config["sandbox"] = json!(sandbox);
        }
        if let Some(definition) = agent_definition {
            config["agentDefinition"] = serde_json::to_value(definition)
                .context("serialize the child's agent definition")?;
        }
        inherit_resource_exclusions(&mut config, identity.resource_exclusions);
        if let Some(script) = &identity.child_script {
            config["script"] = json!(script);
            // The scripted engine rides the identity down the recursion (TS
            // inherits the parent's sessionConfig, so harness children spawn
            // the same way).
            config["childScript"] = json!(script);
        }
        // Runtime metadata mirrors the TS subagent runtime identity.
        let runtime_metadata = runtime_metadata.map(|mut metadata| {
            if let Some(session_id) = &identity.session_id {
                metadata["parentSessionId"] = json!(session_id);
            }
            if let Some(parent_file) = &identity.session_file {
                metadata["parentSessionFile"] = json!(parent_file);
            }
            if let Some(prompt) =
                prompt.filter(|prompt| prompt.len() <= RUNTIME_METADATA_PROMPT_MAX)
            {
                metadata["prompt"] = json!(prompt);
            }
            // The resolved model rides the metadata so the supervisor's
            // display entry carries it for passive hydration.
            if let Some((provider, model_id)) = model.split_once('/') {
                metadata["model"] = json!({ "provider": provider, "modelId": model_id });
            }
            metadata
        });
        let create = DaemonCommand::Create {
            id: None,
            session_path: session_path.map(|path| path.to_string_lossy().into_owned()),
            continue_recent: None,
            no_session: None,
            name: name.map(str::to_string),
            config: Some(config),
            // RLM children never report telemetry (the depth-0 gate installs
            // nothing); the worker's own opt-out stays process-level.
            telemetry_disabled: None,
            runtime_metadata,
            lifecycle: Some(DaemonSessionLifecycle::Resident),
            env: None,
            launch_env,
            rest: Map::default(),
        };
        let summary = self
            .command(&create, CREATE_TIMEOUT_MS)
            .await
            .with_context(|| format!("spawn RLM child session {child_id}"))?;
        let created = CreatedChild::from_summary(&summary, session_dir)?;
        Ok(created)
    }

    /// Create and promptly admit one child's task (the depth-0 resident
    /// session path: the prompt is part of the awaited admission).
    #[expect(
        clippy::too_many_arguments,
        reason = "A child's launch takes its parent, identity, model, environment and prompt separately, as the TS create path does"
    )]
    pub(super) async fn launch_child(
        &self,
        child_id: &str,
        name: Option<&str>,
        prompt: &str,
        depth: u32,
        model: &str,
        thinking: Option<&str>,
        cwd: &str,
        session_dir: &Path,
        runtime_metadata: Option<Value>,
        identity: &ParentIdentity,
        launch_env: Option<std::collections::BTreeMap<String, String>>,
    ) -> Result<CreatedChild> {
        let created = self
            .create_child(
                child_id,
                name,
                None,
                depth,
                model,
                thinking,
                cwd,
                session_dir,
                /*spawned_by_request_id*/ None,
                runtime_metadata,
                identity,
                launch_env,
                /*agent_definition*/ None,
                /*session_path*/ None,
            )
            .await?;
        // A failed prompt tears the just-created session down (TS kills the
        // created session in the create-path catch block).
        if let Err(error) = self
            .prompt_child(&created.active_session_id, prompt, &[], None)
            .await
        {
            let _ = self
                .kill_child(&created.active_session_id, ChildCloseReason::Killed)
                .await;
            return Err(error);
        }
        Ok(created)
    }

    /// Parse a created-session summary into its ids.
    fn created_summary_ids(summary: &Value) -> Result<CreatedSessionIds> {
        let active_session_id = summary
            .get("activeSessionId")
            .or_else(|| summary.get("id"))
            .and_then(Value::as_str)
            .filter(|id| !id.is_empty())
            .ok_or_else(|| anyhow!("supervisor returned a session summary without an id"))?;
        Ok(CreatedSessionIds {
            active_session_id: active_session_id.to_string(),
            session_id: summary
                .get("sessionId")
                .and_then(Value::as_str)
                .map(str::to_string),
            session_file: summary
                .get("sessionFile")
                .and_then(Value::as_str)
                .map(str::to_string),
            session_name: summary
                .get("sessionName")
                .and_then(Value::as_str)
                .map(str::to_string),
        })
    }

    /// Send one child-addressed daemon command and retry it ONCE by the
    /// child's durable selector when its routing id no longer resolves
    /// (the passivation-aware wake, TS's tier-2 revival — shared by the
    /// prompt and the parent-directed rename): the child's worker was
    /// idle-evicted, or a prior wake re-keyed the supervisor roster's
    /// child row to a fresh worker id, so the routing id the caller
    /// holds (the record's spawn-time active id) resolves nowhere. The
    /// retry addresses the child by its DURABLE selector (its session id
    /// — the session-file stem the supervisor's wake resolves through
    /// the spawn ledger, then the child id) — the daemon's wake arm
    /// launches a fresh worker over the child's session file and the
    /// command lands on the replay. `subject` renders the failure
    /// contexts; the retry's context appends the wake provenance. A
    /// non-miss failure and a child with no record keep the original
    /// error.
    pub(super) async fn command_with_durable_wake(
        &self,
        make_command: impl Fn(&str) -> DaemonCommand,
        active_session_id: &str,
        timeout_ms: u64,
        subject: &str,
    ) -> Result<()> {
        let command = make_command(active_session_id);
        match self.command(&command, timeout_ms).await {
            Ok(_) => Ok(()),
            Err(error) => {
                let rendered = format!("{error:#}");
                if !rendered.starts_with("Unknown active session:") {
                    return Err(error).with_context(|| subject.to_string());
                }
                let durable = self.durable_child_selector_for(active_session_id).await;
                let Some(durable) = durable else {
                    return Err(error).with_context(|| subject.to_string());
                };
                let retry = make_command(&durable);
                self.command(&retry, timeout_ms)
                    .await
                    .with_context(|| format!("{subject} (woken by {durable})"))?;
                Ok(())
            }
        }
    }

    /// The durable selector of the child whose routing id is
    /// `active_session_id`: the address that reaches a passivated child
    /// through the supervisor's ledger wake.
    async fn durable_child_selector_for(&self, active_session_id: &str) -> Option<String> {
        let children = self.children.lock().await;
        for record in children.iter() {
            let record = record.lock().await;
            if record.active_session_id == active_session_id {
                return Some(crate::rlm_children::durable_child_selector(
                    record.session_id.as_deref(),
                    &record.rlm_child_id,
                ));
            }
        }
        None
    }

    /// Prompt one child over the supervisor link (TS `promptAndWait`):
    /// `custom_message` replaces the persisted user row (TS
    /// `customMessage`).
    pub(super) async fn prompt_child(
        &self,
        active_session_id: &str,
        prompt: &str,
        images: &[pa_agent::types::ImageContent],
        custom_message: Option<&Value>,
    ) -> Result<()> {
        // The wire image blocks (`parse_prompt_images`' shape): the
        // delegation path rides the actual image bytes natively; every
        // text-only caller admits an empty list.
        let wire_images = (!images.is_empty()).then(|| {
            json!(
                images
                    .iter()
                    .map(|image| json!({
                        "type": "image",
                        "data": image.data,
                        "mimeType": image.mime_type,
                    }))
                    .collect::<Vec<_>>()
            )
        });
        // Cloned per call: the closure may run twice (the retry below).
        let make_command = |selector: &str| DaemonCommand::Prompt {
            id: None,
            active_session_id: selector.to_string(),
            message: prompt.to_string(),
            input: PromptInput {
                content: None,
                images: wire_images.clone(),
                streaming_behavior: None,
                queue_if_busy: None,
                expand_prompt_templates: None,
                source: Some(json!("rpc")),
                agent_message_id: None,
                custom_message: custom_message.cloned(),
                queue_key: None,
                prefix_messages: None,
                admission_id: None,
                rlm_notice_nonce: None,
            },
            rest: Map::default(),
        };
        self.command_with_durable_wake(
            make_command,
            active_session_id,
            PROMPT_TIMEOUT_MS,
            &format!("prompt RLM child session {active_session_id}"),
        )
        .await
    }

    pub(super) async fn kill_child(
        &self,
        active_session_id: &str,
        reason: ChildCloseReason,
    ) -> Result<()> {
        let deadline = Instant::now() + Duration::from_millis(KILL_TIMEOUT_MS);
        self.kill_child_by(active_session_id, reason, deadline)
            .await
    }

    /// Deadline-based variant of [`Self::kill_child`]: uses the remaining
    /// time until `deadline` for the request timeout.
    pub(super) async fn kill_child_by(
        &self,
        active_session_id: &str,
        reason: ChildCloseReason,
        deadline: Instant,
    ) -> Result<()> {
        let mut rest = serde_json::Map::new();
        if let Some(marker) = reason.wire_marker() {
            rest.insert("rlmCloseReason".to_string(), json!(marker));
        }
        let command = DaemonCommand::Kill {
            id: None,
            active_session_id: active_session_id.to_string(),
            rest,
        };
        self.command_by(&command, deadline, 1_000)
            .await
            .with_context(|| format!("kill RLM child session {active_session_id}"))?;
        Ok(())
    }

    /// The child's live session summary (`get_state`): the busy verdict,
    /// the note, and the tool count read one round trip.
    pub(super) async fn child_state(&self, active_session_id: &str) -> Result<Value> {
        let command = DaemonCommand::GetState {
            id: None,
            active_session_id: active_session_id.to_string(),
            rest: Map::default(),
        };
        self.command(&command, STATE_TIMEOUT_MS).await
    }

    /// Whether the child worker still has work in flight (streaming,
    /// queued, or its own children still running - so a child stays
    /// running while any descendant does). `Err` means the child cannot be
    /// reached right now.
    pub(super) async fn child_busy(&self, active_session_id: &str) -> Result<bool> {
        let state = self.child_state(active_session_id).await?;
        Ok(child_busy_flags(&state))
    }

    /// The child's live summary with its settlement (`get_state` with
    /// `includeSettlement`): the busy verdict and the run's final answer
    /// come from one worker snapshot, so a settle carries its answer and
    /// never races a separate answer read.
    pub(super) async fn child_settlement_state(&self, active_session_id: &str) -> Result<Value> {
        let mut rest = Map::default();
        rest.insert("includeSettlement".to_string(), Value::Bool(true));
        let command = DaemonCommand::GetState {
            id: None,
            active_session_id: active_session_id.to_string(),
            rest,
        };
        self.command(&command, STATE_TIMEOUT_MS).await
    }

    /// Best-effort bounded wait for one child and its descendants to go
    /// idle. The wait is a
    /// snapshot helper, not a gate: its timeout is not an error, and the
    /// caller re-reads the child's state afterwards (TS collect: "a
    /// timeout returns current snapshots, never an error").
    pub(super) async fn wait_for_child(&self, active_session_id: &str, budget: Duration) {
        if budget.is_zero() {
            return;
        }
        // The child's own descendants keep it busy (`child_busy`), so the
        // wait holds until they settle too.
        let command = DaemonCommand::WaitForIdle {
            id: None,
            active_session_id: active_session_id.to_string(),
            wait_for_rlm_quiescence: Some(true),
            rest: Map::default(),
        };
        let _ = self
            .command(&command, budget.as_millis() as u64 + IDLE_WAIT_GRACE_MS)
            .await;
    }

    /// Refresh one record against its worker: settle a child whose worker ran out of work and
    /// capture its answer once; an unreachable child keeps its last known state. The same
    /// round trip observes the child's live note and tool count onto the record. Returns
    /// whether the child read busy.
    pub(super) async fn refresh_record(&self, record: &Arc<Mutex<ChildRecord>>) -> bool {
        {
            let record = record.lock().await;
            if !record.prompt_admitted {
                return false;
            }
        }
        let (active_session_id, direct_observation, recheck_idle, unsettled_session_file) = {
            let record = record.lock().await;
            (
                record.active_session_id.clone(),
                Arc::clone(&record.direct_observation),
                !record.run.funnel_fired()
                    || matches!(record.run.verdict(), Some(RunVerdict::Cancelled(_))),
                record
                    .run
                    .is_running()
                    .then(|| record.session_file.clone())
                    .flatten()
                    .filter(|path| !path.is_empty()),
            )
        };
        let state = {
            let _direct = direct_observation.lock().await;
            let request_order = self
                .observation_requests
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            let state = self.child_settlement_state(&active_session_id).await;
            if let Ok(state) = &state {
                self.observe_live_state(
                    record,
                    state,
                    request_order,
                    ChildObservationSource::Direct,
                )
                .await;
            }
            state
        };
        let Ok(state) = state else {
            return false;
        };
        if child_busy_flags(&state) {
            return true;
        }
        // Stability re-check of an idle read that can still end the run (a
        // verdict, or the watcher's settle tail): a prompt admitted to an
        // idle worker can read idle once between the admission and the turn
        // pop (the queue snapshot and the busy flag change under different
        // locks on the far side of a socket). A short grace closes that
        // window; a child that went busy again (a queued continuation) is
        // still running. A cancel stays re-checked after its funnel fired:
        // an abort that reached the idle worker before the task turn started
        // leaves the run going. An unreachable worker (an idle passivation,
        // a crash) does not undo the idle read.
        if recheck_idle {
            tokio::time::sleep(Duration::from_millis(WATCH_SETTLE_GRACE_MS)).await;
            if matches!(self.child_busy(&active_session_id).await, Ok(true)) {
                return true;
            }
        }
        // The answer rides the idle snapshot itself: the compact preview
        // for the roster rows and the full text (capped at
        // [`ANSWER_TEXT_MAX_CHARS`], so the whole fenced JSON a settle binds
        // from survives) for the collect envelope's binding lane.
        let raw_answer = settlement_answer(&state);
        let subagent_tokens = state
            .get("settlement")
            .and_then(|settlement| settlement.get("subagentTokens"))
            .and_then(Value::as_u64);
        // How the run's final turn ended (#3366): a run whose last model
        // call failed (a provider error, after its retries if it had any)
        // settles `error` with that text instead of a `done` with no
        // answer. The worker persists every row before it reads idle,
        // so its durable file holds the final turn; the read stays off
        // the async workers.
        let final_turn_error = match unsettled_session_file {
            Some(path) => tokio::task::spawn_blocking(move || final_turn_error_from_file(&path))
                .await
                .ok()
                .flatten(),
            None => None,
        }
        // A provider error can carry a whole raw response body (a gateway's
        // HTML error page); the text reaches the parent's context.
        .map(|error| compact_rlm_text(&error));
        let answer = raw_answer.as_deref().map(compact_rlm_text);
        let answer_text = raw_answer
            .as_deref()
            .map(|text| cap_text(text, ANSWER_TEXT_MAX_CHARS));
        let mut record = record.lock().await;
        // The verdict and its answer land in one record update (Claude
        // Code's `uls`): a settle never exposes a `done` row whose answer
        // a later read has to fill in. A row settled without an answer (a
        // ledger reseed after a restart) takes the idle snapshot's answer.
        let verdict = record.run.apply(RunEvent::IdleRead { final_turn_error });
        if verdict || !record.answer_captured {
            record.answer_captured = answer.is_some();
            record.answer_preview = answer;
            record.answer_text = answer_text;
            record.subagent_tokens = subagent_tokens;
        }
        false
    }

    /// Watch one admitted child: each run until it settles, delivering the
    /// parent's terminal notice (the failure row or the completion notice),
    /// then the settled child until it runs again — a notice of its own
    /// background work, or its parent's follow-up, starts a run without a new
    /// task, and that run owes its own notice. One watcher per child; it
    /// stops once the record is removed or the child can no longer wake.
    pub(super) async fn watch_child_settle(&self, record: &Arc<Mutex<ChildRecord>>) {
        if !claim_settle_watch(record).await {
            return;
        }
        while self.watch_run(record).await && self.wait_for_child_wake(record).await {}
        record.lock().await.settle_watch_live = false;
    }

    /// Start the settle watcher of a settled child the parent is writing
    /// to, unless one is live: a follow-up to a child whose watcher retired
    /// (its worker passivated while it sat settled) still reports the run it
    /// starts.
    pub(super) fn ensure_settle_watch(this: &Arc<Self>, record: &Arc<Mutex<ChildRecord>>) {
        let watcher = Arc::clone(this);
        let record = Arc::clone(record);
        tokio::spawn(async move {
            if !claim_settle_watch(&record).await {
                return;
            }
            while watcher.wait_for_child_wake(&record).await && watcher.watch_run(&record).await {}
            record.lock().await.settle_watch_live = false;
        });
    }

    /// Wait for a settled child to run again, polling it while it stays
    /// reachable: it reads busy, or its final answer is not the one its last
    /// notice carried (a run that started and ended between two polls).
    /// Re-arms the record for that run and returns `true`; `false` once the
    /// child is retired or unreachable.
    async fn wait_for_child_wake(&self, record: &Arc<Mutex<ChildRecord>>) -> bool {
        let mut unreachable_polls: u32 = 0;
        loop {
            {
                let record = record.lock().await;
                if record.retirement.closed_by_parent() || record.retirement.retiring() {
                    return false;
                }
                // Something else brought the run back (a resume, an adoption).
                if record.run.is_running() {
                    return true;
                }
            }
            tokio::time::sleep(Duration::from_millis(WATCH_POLL_INTERVAL_MS)).await;
            let (active_session_id, delivered) = {
                let record = record.lock().await;
                (record.active_session_id.clone(), record.answer_text.clone())
            };
            let Ok(state) = self.child_settlement_state(&active_session_id).await else {
                unreachable_polls += 1;
                if unreachable_polls >= WATCH_MAX_UNREACHABLE_POLLS {
                    return false;
                }
                continue;
            };
            unreachable_polls = 0;
            let answer =
                settlement_answer(&state).map(|answer| cap_text(&answer, ANSWER_TEXT_MAX_CHARS));
            // A run that ended without a captured answer (a cancel) has none
            // to compare: only a busy read counts then.
            let answered_again = delivered.is_some() && answer.is_some() && answer != delivered;
            if !child_busy_flags(&state) && !answered_again {
                continue;
            }
            {
                let mut record = record.lock().await;
                record.run.apply(RunEvent::Wake);
                record.notice_delivered = false;
                record.replied_since_task = false;
                record.interrupted = false;
                record.return_recorded = false;
            }
            self.refresh_running().await;
            self.emit_child_update(record).await;
            return true;
        }
    }

    /// Watch one run until it settles and its settle tail ran: `true` then,
    /// `false` when the watcher must stop (the record was closed, or the
    /// child is gone).
    pub(super) async fn watch_run(&self, record: &Arc<Mutex<ChildRecord>>) -> bool {
        let mut unreachable_polls: u32 = 0;
        loop {
            // The parent closed with this child running: the child dies
            // with it and no notice is owed — end without polling it.
            if record.lock().await.retirement.closed_by_parent() {
                return false;
            }
            // Slice-top usage flush: rows of turns that completed since the
            // last slice land here (crash loss is bounded to one slice).
            self.emit_child_usage(record).await;
            let active_session_id = record.lock().await.active_session_id.clone();
            // One bounded idle-wait slice: a timeout while the child still
            // runs re-slices; a returned slice means the queue drained.
            self.wait_for_child(
                &active_session_id,
                Duration::from_millis(WATCH_WAIT_SLICE_MS),
            )
            .await;
            let busy = self.refresh_record(record).await;
            let settled = !record.lock().await.run.is_running();
            if settled {
                // A delete in flight (`retiring`) owns this run's terminal
                // edge: the watcher must not run the settle tail into the
                // delete's kill window. The tail would record nothing
                // (`record_child_return` holds the mark), deliver the
                // terminal notice and exit, so a failed kill would strand
                // a settled row with no watcher and no ledger line, and a
                // confirmed kill would race its cancel line with the
                // notice, the goal hook and the display flip. Park
                // instead: a failed kill clears the mark and the loop
                // settles the run normally, and a confirmed kill closes
                // the record (`closed_by_parent` ends the watch at the
                // loop top).
                if record.lock().await.retirement.retiring() {
                    tokio::time::sleep(Duration::from_millis(WATCH_POLL_INTERVAL_MS)).await;
                    continue;
                }
                // A registry-set `cancelled` (a user abort or a parent kill
                // in flight, `cancel_child_run`/`close_children_inner`) lands
                // before the run stops, and a verdict whose funnel has not
                // fired can see a follow-up turn start: keep watching until
                // the child reads idle (the cancel path owns the terminal
                // handling).
                if busy {
                    continue;
                }
                if !self.run_settle_tail(record).await {
                    // The verdict was re-cleared while this tail ran its
                    // round trips (a collect's grace found the child busy
                    // again, or a refused abort rolled a cancelled run back
                    // to running): the watcher owns the run again and keeps
                    // watching instead of retiring on a verdict nobody owns.
                    continue;
                }
                return true;
            }
            // Still running (a timed-out slice or a re-queued continuation):
            // re-check liveness so a dead worker cannot spin the watch.
            let busy = self.child_busy(&active_session_id).await;
            if busy.is_ok() {
                unreachable_polls = 0;
            } else {
                unreachable_polls += 1;
                if unreachable_polls >= WATCH_MAX_UNREACHABLE_POLLS {
                    // A dead child keeps whatever rows its file already
                    // holds; capture them before the terminal notice.
                    self.emit_final_child_usage(record).await;
                    if self
                        .settle_failed(record, "Child worker unreachable".to_string())
                        .await
                    {
                        return false;
                    }
                    // The claim lost to a verdict a reader's refresh landed
                    // after this pass's settle read (the worker answered
                    // idle, so the dead streak is broken): the settled
                    // branch owes that verdict its notice and funnel. With
                    // no verdict left, a cancel or a parent close owns the
                    // tail.
                    if record.lock().await.run.is_running() {
                        return false;
                    }
                    unreachable_polls = 0;
                    continue;
                }
            }
            tokio::time::sleep(Duration::from_millis(WATCH_POLL_INTERVAL_MS)).await;
        }
    }

    /// The watcher's settle tail: the run-settle effects in TS order —
    /// the final usage flush, the child's return on the parent's
    /// semantic-edge ledger, the notice claim, the display completion,
    /// and the settle funnel. The claim is the funnel's commit AND the
    /// verdict's commit: every effect that marks the run durably
    /// complete lands only after it. Returns whether the watcher may
    /// retire (`false`: a collect's grace re-cleared the verdict while
    /// this tail ran its round trips, or a refused abort rolled a
    /// cancelled run back to running; the watcher keeps watching).
    pub(super) async fn run_settle_tail(&self, record: &Arc<Mutex<ChildRecord>>) -> bool {
        // The run's final rows are attributed before the terminal notice
        // rides the parent's follow-up route (TS: the run task's
        // `finally` flushes pending usage at settlement).
        self.emit_final_child_usage(record).await;
        // TS records the return before delivering the notice: the pending
        // edge must be on the parent's ledger before the notice's
        // follow-up turn mints its own request. A re-clear cannot undo
        // it: the misread case (the child never ran) finds nothing
        // committed, and a genuine prior settle keeps the return its run
        // really owes the ledger.
        self.record_child_return(record).await;
        self.emit_child_update(record).await;
        if !self.deliver_settle_notice(record).await {
            // The settled row already went out above; republish the
            // re-cleared (running) status so the session event stream
            // does not show a done child while its follow-up turn runs.
            self.emit_child_update(record).await;
            return false;
        }
        // Only a successful run completes the display (TS
        // `completeRlmSubagentRuntime`); a cancelled or failed run stays
        // `running`, which a restart relists as `error`. The write sits
        // AFTER the claim: a display marked completed before the commit
        // could outlive a re-cleared verdict — the record would read
        // `running` while the durable display said `completed`, and the
        // restart reseed (`ledger_child_records`) trusts the display, so
        // a live child would relist as `done` with no notice owed.
        let completed = {
            let record = record.lock().await;
            matches!(record.run.verdict(), Some(RunVerdict::Done))
                .then(|| (record.session_dir.clone(), record.rlm_child_id.clone()))
        };
        if let Some((session_dir, child_id)) = completed
            && let Err(error) = tokio::task::spawn_blocking(move || {
                let Some(mut display) =
                    crate::rlm_ledger::read_rlm_subagent_display(Path::new(&session_dir))
                else {
                    return Ok(());
                };
                if display.child_id != child_id || display.status != "running" {
                    return Ok(());
                }
                display.status = "completed".to_string();
                crate::rlm_ledger::write_rlm_subagent_display(&display).map(|_| ())
            })
            .await
            .unwrap_or_else(|error| Err(anyhow!(error)))
        {
            eprintln!("pa-daemon: RLM child display completion failed: {error:#}");
        }
        // A settled child releases an owed goal continuation (TS
        // `_maybeResumeGoalContinuationAfterRlmWork` at the child settle
        // sites). A refused abort can roll a cancelled run back to running
        // inside this tail: the live run keeps its watcher.
        self.fire_settle_hook(record).await
    }

    /// Record a settled child's return in the parent's semantic-edge ledger
    /// (TS `recordChildReturned` at the run-settle sites): the child's last
    /// committed request, read from the child's own ledger file (the
    /// cross-process form of TS's in-process
    /// `child.semanticEdges.lastCommittedRequestId`). Only a `done` or
    /// `error` settle returns — a cancelled run never returns (it is the
    /// parent's action, so it records through
    /// [`Self::record_child_cancelled`] instead, nano-rlm #202) — and a
    /// delete in flight (`Retirement::retiring`) returns nothing either.
    /// A child without a durable session id, or a parent without a
    /// recorder, records nothing.
    pub(super) async fn record_child_return(&self, record: &Arc<Mutex<ChildRecord>>) {
        let Some(recorder) = self.semantic_edges.lock_or_recover().clone() else {
            return;
        };
        let (child_session_id, child_dir) = {
            let mut record = record.lock().await;
            // Only a run that actually settled (`done`/`error`) owes a return.
            // An unsettled child returns nothing (a delete in flight records its
            // cancel line instead); a child that already settled still records
            // its return even when a delete is now in flight — deleting a
            // settled child cancels nothing.
            //
            // The watcher's settle tail and a settled child's delete
            // (`finish_retirement`, which discards the ephemeral child dir the
            // ledger read below needs) both reach here, and
            // `record_child_returned` is not idempotent: claim the return under
            // the lock so the first caller reads the child ledger and records
            // while the dir still stands, and the other skips.
            if record.return_recorded
                || !matches!(
                    record.run.verdict(),
                    Some(RunVerdict::Done | RunVerdict::Error(_))
                )
            {
                return;
            }
            record.return_recorded = true;
            (record.session_id.clone(), record.session_dir.clone())
        };
        let Some(child_session_id) = child_session_id else {
            return;
        };
        let ledger_path = pa_core::session_engine::semantic_edges::semantic_edge_ledger_path(
            Some(Path::new(&child_dir)),
            None,
        );
        // The file read stays off the async workers (the usage walk's
        // discipline).
        let last_committed = tokio::task::spawn_blocking(move || {
            ledger_path
                .as_deref()
                .and_then(pa_core::session_engine::semantic_edges::last_committed_request_id)
        })
        .await
        .ok()
        .flatten();
        recorder.record_child_returned(&child_session_id, last_committed);
    }

    /// Record a parent-cancelled child in the parent's semantic-edge
    /// ledger (nano-rlm #202's `recordSubagentCancel`): the cancel twin
    /// of a spawn — an action the PARENT took, anchored to the parent's
    /// in-flight (cancelling) request, never a passive child return.
    /// `reason` names the parent-side action (a delete, a user cancel,
    /// the session-kill close walk) on the line; a daemon lifecycle
    /// close never reaches here. A child without a durable session id,
    /// or a parent without a recorder, records nothing.
    pub(super) async fn record_child_cancelled(
        &self,
        record: &Arc<Mutex<ChildRecord>>,
        reason: ChildCancelledReason,
    ) {
        let recorder = self
            .semantic_edges
            .lock()
            .expect("semantic edges lock")
            .clone();
        let Some(recorder) = recorder else {
            return;
        };
        let child_session_id = record.lock().await.session_id.clone();
        let Some(child_session_id) = child_session_id else {
            return;
        };
        recorder.record_child_cancelled(&child_session_id, reason);
    }

    /// Deliver the settled run's terminal notice: the failure row for a run
    /// whose final turn ended in an error, else the completion notice with
    /// the run's final answer. The completion notice goes out whether or not
    /// the child sent its parent messages during the run (Claude Code's
    /// contract: the final message is the result, a progress message is
    /// not); it is withheld for a run the parent itself interrupted, and the
    /// failure row for a child that replied before its last call failed.
    /// Exactly once
    /// per run: the record's notice claim collapses the races between the
    /// watcher, a natural settle during `delete_subagent`, and the delete
    /// path itself.
    ///
    /// The claim is the settle tail's commit, and a verdict a collect's
    /// grace re-cleared while the tail ran its round trips (the child went
    /// busy again: a follow-up turn) has nothing to commit. Returns whether
    /// the tail may retire (`false`: the watcher keeps watching the run).
    pub(super) async fn deliver_settle_notice(&self, record: &Arc<Mutex<ChildRecord>>) -> bool {
        let message = {
            let mut record = record.lock().await;
            if record.run.is_running() {
                return false;
            }
            // The parent itself interrupted the run: no notice is owed.
            if record.notice_delivered || record.interrupted {
                return true;
            }
            let failed = matches!(record.run.verdict(), Some(RunVerdict::Error(Some(_))));
            // A child that replied and then failed its last model call (a
            // cleanup call after the reply, #3366) already gave its answer:
            // the failure is no news for the parent (the roster and collect
            // still report it).
            if failed && record.replied_since_task {
                return true;
            }
            record.notice_delivered = true;
            if let Some(RunVerdict::Error(Some(error))) = record.run.verdict() {
                create_rlm_child_failure_message_with(
                    &record.rlm_child_id,
                    &record.session_name,
                    error,
                    &record.notice_extras(),
                    now_ms(),
                )
            } else {
                let notice = RlmChildTerminalNotice::CompletedWithoutReply {
                    child_id: record.rlm_child_id.clone(),
                    session_name: record.session_name.clone(),
                    last_assistant_text_preview: record.answer_preview.clone(),
                    final_answer: record.answer_text.clone(),
                };
                create_rlm_child_terminal_notice_with(&notice, &record.notice_extras(), now_ms())
            }
        };
        self.deliver_terminal_notice(record, message).await;
        true
    }

    /// Settle one child as failed (TS's thrown-run arm): the record
    /// settles `error` with its failure text and the parent receives the
    /// `rlm_child_failure` row — whether or not the child replied — then
    /// the settle funnel fires like TS's `finally` resume. Exactly-once:
    /// a child that already holds a verdict keeps it
    /// (`should_mark_error`; #3104's passivation semantics: a verdict a
    /// reader's refresh lands inside the unreachable give-up keeps
    /// standing, and the claim reports the loss so the watcher runs that
    /// verdict's settle tail). Returns whether this call claimed the
    /// settle.
    pub(super) async fn settle_failed(
        &self,
        record: &Arc<Mutex<ChildRecord>>,
        error: String,
    ) -> bool {
        // The exit capture (the M4 seam): a child that dies without
        // reporting still said something — the live worker's last
        // assistant text when it is still reachable, else the durable
        // session file's last assistant row. It lands on the record only
        // when no answer was captured, so a positive verdict's capture
        // stands and the round trip never runs when one does; the
        // parent-side reader (the factory's provisional answer) sees
        // what the child last said instead of a bare failure row.
        let live_or_file = {
            let record = record.lock().await;
            if record.answer_captured && record.answer_preview.is_some() {
                None
            } else {
                Some((
                    record.active_session_id.clone(),
                    record.session_file.clone(),
                ))
            }
        };
        let exit_text = match live_or_file {
            Some((active_session_id, session_file)) => {
                let live = self
                    .child_settlement_state(&active_session_id)
                    .await
                    .ok()
                    .as_ref()
                    .and_then(settlement_answer);
                if live.is_some() {
                    live
                } else {
                    match session_file.filter(|path| !path.is_empty()) {
                        Some(path) => tokio::task::spawn_blocking(move || {
                            last_assistant_text_from_file(&path)
                        })
                        .await
                        .ok()
                        .flatten(),
                        None => None,
                    }
                }
            }
            None => None,
        };
        let message = {
            let mut record = record.lock().await;
            if !should_mark_error(&record) {
                return false;
            }
            record.notice_delivered = true;
            if let Some(text) = exit_text
                && (!record.answer_captured || record.answer_preview.is_none())
            {
                record.answer_preview = Some(compact_rlm_text(&text));
                record.answer_text = Some(cap_text(&text, ANSWER_TEXT_MAX_CHARS));
                record.answer_captured = true;
            }
            let message = create_rlm_child_failure_message_with(
                &record.rlm_child_id,
                &record.session_name,
                &error,
                &record.notice_extras(),
                now_ms(),
            );
            record.run.apply(RunEvent::Failed(error));
            message
        };
        self.emit_child_update(record).await;
        // TS records a failed child's return too (`recordChildReturned` in
        // the thrown-run arm): a child that committed requests before
        // failing still returns them; a zero-commit child records nothing.
        self.record_child_return(record).await;
        self.deliver_terminal_notice(record, message).await;
        self.fire_settle_hook(record).await;
        true
    }

    /// Deliver one terminal notice into the parent session: the notice rides
    /// the supervisor's `steer` route as a custom row (Claude Code's
    /// `priority: "next"` task notification): a busy parent folds it into
    /// its running turn at the next tool boundary
    /// (`worker::steer_fold::FOLDABLE_NOTICE_TYPES`), an idle one wakes and
    /// runs a turn on it. The row renders in the parent transcript. The reserved
    /// custom kinds are daemon provenance, so the command carries the
    /// one-shot notice capability minted in this same worker process
    /// (`child_status_notices`): the parent's queue admission accepts a
    /// reserved-kind row exclusively with a live mint, and answers
    /// anything a caller sends — with or without a guessed nonce —
    /// loudly instead. A factory child's notice is dropped: the factory
    /// reads the settle through collect and posts its own milestones.
    pub(super) async fn deliver_terminal_notice(
        &self,
        record: &Arc<Mutex<ChildRecord>>,
        message: CustomMessage,
    ) {
        // The claim is durable before the delivery (Claude Code's one-shot
        // `notified` claim): a parent that restarts after this point never
        // adopts the run again, so it never notifies twice.
        let (session_dir, child_id, factory) = {
            let record = record.lock().await;
            (
                record.session_dir.clone(),
                record.rlm_child_id.clone(),
                record.factory,
            )
        };
        let persisted = tokio::task::spawn_blocking(move || {
            let Some(mut display) =
                crate::rlm_ledger::read_rlm_subagent_display(Path::new(&session_dir))
            else {
                return Ok(false);
            };
            if display.child_id != child_id || display.notified {
                return Ok(false);
            }
            display.notified = true;
            crate::rlm_ledger::write_rlm_subagent_display(&display)
        })
        .await
        .unwrap_or_else(|error| Err(anyhow!(error)));
        if let Err(error) = persisted {
            eprintln!("pa-daemon: RLM child notice claim was not persisted: {error:#}");
        }
        if factory {
            return;
        }
        let Some(content) = custom_message_text(&message) else {
            eprintln!("pa-daemon: RLM child notice carried no text content");
            return;
        };
        let wire = serde_json::to_value(pa_types::session::AgentMessage::Custom(message))
            .unwrap_or(Value::Null);
        let nonce = crate::child_status_notices::mint();
        let command = DaemonCommand::Steer {
            id: None,
            active_session_id: self.parent_active_session_id.clone(),
            message: content,
            input: PromptInput {
                content: None,
                images: None,
                streaming_behavior: None,
                queue_if_busy: None,
                expand_prompt_templates: None,
                source: None,
                agent_message_id: None,
                custom_message: Some(wire),
                queue_key: None,
                prefix_messages: None,
                admission_id: None,
                rlm_notice_nonce: Some(nonce),
            },
            rest: Map::default(),
        };
        if let Err(error) = self.command(&command, NOTICE_DELIVERY_TIMEOUT_MS).await {
            eprintln!(
                "pa-daemon: RLM child terminal notice was not delivered to the parent session: {error:#}"
            );
        }
    }
}

/// Whether a child may still settle as an error (the failed task prompt's
/// or the unreachable give-up's claim): a parent-closed child, a noticed child, or an
/// ALREADY-SETTLED child keeps its POSITIVE verdict — its worker leaving
/// afterward (the idle passivation's graceful stop, a crash after
/// settle, or a give-up) is residency churn, not a settle verdict
/// change. The settle state is durable and the passive roster row
/// stays the representation.
pub(super) fn should_mark_error(state: &ChildRecord) -> bool {
    !(state.retirement.closed_by_parent() || state.notice_delivered || !state.run.is_running())
}

/// The child's last assistant text from its durable session file (the exit
/// capture's fallback when the worker is already gone): the file is the
/// record a worker replacement replays from, so its last assistant row is
/// the child's final say even after a crash. The newest non-empty text row
/// wins; a file with no assistant rows (the prompt arm's never-started
/// turn) answers nothing.
pub(super) fn last_assistant_text_from_file(session_file: &str) -> Option<String> {
    let content = std::fs::read_to_string(session_file).ok()?;
    for line in content.lines().rev() {
        let Ok(pa_types::session::FileEntry::Message {
            message: pa_types::session::AgentMessage::Assistant(assistant),
            ..
        }) = serde_json::from_str::<pa_types::session::FileEntry>(line.trim())
        else {
            continue;
        };
        let text = assistant
            .content
            .iter()
            .filter_map(|block| match block {
                pa_types::ai::AssistantContentBlock::Text(text) => Some(text.text.clone()),
                _ => None,
            })
            .collect::<String>();
        if !text.is_empty() {
            return Some(text);
        }
    }
    None
}

/// The parent's resource exclusions on a child's create config, under the
/// create-config names the worker reads back (`noContextFiles`, ...); an
/// unset exclusion stays off the config.
fn inherit_resource_exclusions(
    config: &mut Value,
    exclusions: pa_types::daemon::SessionResourceExclusions,
) {
    let pa_types::daemon::SessionResourceExclusions {
        no_skills,
        no_prompt_templates,
        no_context_files,
    } = exclusions;
    for (key, set) in [
        ("noSkills", no_skills),
        ("noPromptTemplates", no_prompt_templates),
        ("noContextFiles", no_context_files),
    ] {
        if set {
            config[key] = json!(true);
        }
    }
}

/// The error a child's final turn ended in, read from its durable session
/// file (#3366), scanning back from the newest row. A failed
/// `provider_retry_outcome` row (the retry episode's one durable outcome)
/// answers its text, and an assistant row that stopped on `error` answers
/// its error message. The scan answers `None` at the first other row that
/// bounds the final turn: any other message row (a successful or aborted
/// assistant reply, a tool result, a user prompt) or an `agent_message`
/// row (a task delivered after an older failure). A missing file answers
/// `None`. Non-message entries and other custom rows (notices, a recovered
/// retry's outcome) are skipped.
pub(super) fn final_turn_error_from_file(session_file: &str) -> Option<String> {
    use pa_types::session::{AgentMessage, FileEntry};
    let content = std::fs::read_to_string(session_file).ok()?;
    for line in content.lines().rev() {
        let Ok(entry) = serde_json::from_str::<FileEntry>(line.trim()) else {
            continue;
        };
        match entry {
            FileEntry::CustomMessage { payload, .. } => {
                if payload.custom_type
                    == pa_core::session_engine::agent_messaging::AGENT_MESSAGE_CUSTOM_TYPE
                {
                    return None;
                }
                if payload.custom_type
                    != pa_core::session_engine::messages::PROVIDER_RETRY_OUTCOME_CUSTOM_TYPE
                {
                    continue;
                }
                let failed = payload
                    .details
                    .as_ref()
                    .and_then(|details| details.get("success"))
                    .and_then(Value::as_bool)
                    == Some(false);
                if !failed {
                    continue;
                }
                // The outcome row always carries the exhausted-retry text.
                if let pa_types::ai::UserContent::Text(text) = payload.content {
                    return Some(text);
                }
            }
            FileEntry::Message {
                message: AgentMessage::Assistant(assistant),
                ..
            } => {
                if assistant.stop_reason != pa_types::ai::StopReason::Error {
                    return None;
                }
                let error = assistant
                    .error_message
                    .filter(|message| !message.trim().is_empty())
                    .unwrap_or_else(|| "The final model call failed".to_string());
                return Some(format!("Error: {error}"));
            }
            FileEntry::Message { .. } => return None,
            FileEntry::Header { .. }
            | FileEntry::ToolStarted { .. }
            | FileEntry::ToolProgress { .. }
            | FileEntry::ThinkingLevelChange { .. }
            | FileEntry::ServiceTierChange { .. }
            | FileEntry::ModelChange { .. }
            | FileEntry::Compaction { .. }
            | FileEntry::BranchSummary { .. }
            | FileEntry::Custom { .. }
            | FileEntry::ChildUsageAttributed { .. }
            | FileEntry::Label { .. }
            | FileEntry::SessionInfo { .. }
            | FileEntry::SessionState { .. }
            | FileEntry::GitState { .. }
            | FileEntry::Unknown { .. } => {}
        }
    }
    None
}

/// The run's final answer a settlement `get_state` carries (`None`: the
/// run produced no text, or an older worker sent no settlement).
pub(super) fn settlement_answer(state: &Value) -> Option<String> {
    state
        .get("settlement")?
        .get("finalAnswer")?
        .as_str()
        .filter(|text| !text.is_empty())
        .map(str::to_string)
}

/// Claim the child's one settle watcher: `false` when one is already live.
async fn claim_settle_watch(record: &Arc<Mutex<ChildRecord>>) -> bool {
    !std::mem::replace(&mut record.lock().await.settle_watch_live, true)
}

/// The busy flags of one child `get_state` summary (streaming, its own
/// descendants, or queued work in flight).
pub(super) fn child_busy_flags(state: &Value) -> bool {
    let flag = |name: &str| state.get(name).and_then(Value::as_bool).unwrap_or(false);
    // A child its parent interrupted starts no turn from its queue or its
    // background work until the parent writes to it: neither keeps it busy.
    let held = flag("heldByParent");
    flag("isStreaming")
        || flag("hasRunningSubagents")
        // A child that ended its turn to wait for its own background job
        // parks (Claude Code's async subagent): the job's completion notice
        // wakes it, so it has not finished for its parent.
        || (!held && flag("hasRunningBackgroundJobs"))
        || (!held
            && state
                .get("sessionActions")
                .and_then(|actions| actions.get("queuedCount"))
                .and_then(Value::as_u64)
                .unwrap_or(0)
                > 0)
}

#[cfg(test)]
pub(super) mod exit_capture_tests {
    use super::*;

    /// A child idle on its own turn but waiting for a background job it
    /// started has not finished: it parks until the job's notice wakes it
    /// (55% of the "finished without replying" notices in the 2026-11
    /// sessions were children that had only ended a turn to wait).
    #[test]
    fn a_child_waiting_on_its_background_job_is_still_running() {
        let idle = serde_json::json!({"isStreaming": false, "sessionActions": {"queuedCount": 0}});
        assert!(!child_busy_flags(&idle));
        let mut waiting = idle.clone();
        waiting["hasRunningBackgroundJobs"] = serde_json::json!(true);
        assert!(child_busy_flags(&waiting));
    }

    /// A child its parent interrupted is paused: its queued notices and its
    /// background work wait for the parent, so they do not keep it running.
    #[test]
    fn a_child_held_by_its_parent_is_not_busy_with_its_own_work() {
        let held = serde_json::json!({
            "isStreaming": false,
            "heldByParent": true,
            "hasRunningBackgroundJobs": true,
            "sessionActions": {"queuedCount": 2},
        });
        assert!(!child_busy_flags(&held));
    }

    /// One serialized assistant row with the given text.
    fn assistant_row(text: &str) -> String {
        assistant_row_ending(text, pa_types::ai::StopReason::Stop, None)
    }

    /// One serialized assistant row with the given text, stop reason and
    /// error message (a failed model call's row).
    pub(crate) fn assistant_row_ending(
        text: &str,
        stop_reason: pa_types::ai::StopReason,
        error_message: Option<&str>,
    ) -> String {
        let message = pa_types::session::AgentMessage::Assistant(pa_types::ai::AssistantMessage {
            content: vec![pa_types::ai::AssistantContentBlock::Text(
                pa_types::ai::TextContent {
                    text: text.to_string(),
                    text_signature: None,
                    rest: Map::default(),
                },
            )],
            api: "faux".to_string(),
            provider: "faux".to_string(),
            model: "faux-1".to_string(),
            response_model: None,
            response_id: None,
            diagnostics: None,
            usage: pa_types::ai::Usage::default(),
            stop_reason,
            stop_reason_raw: None,
            error_message: error_message.map(str::to_string),
            timestamp: 2,
            rest: Map::default(),
            discarded_usage: None,
        });
        let entry = pa_types::session::FileEntry::Message {
            message,
            base: pa_types::session::EntryBase {
                id: Some("row-1".to_string()),
                parent_id: None,
                timestamp: None,
                rest: Map::default(),
            },
        };
        serde_json::to_string(&entry).expect("serialize the assistant row")
    }

    /// The exit capture reads the child's last say from its durable file
    /// after the worker is gone: the newest non-empty assistant text wins.
    #[test]
    fn the_exit_capture_reader_takes_the_last_assistant_row() {
        let file = std::env::temp_dir().join(format!(
            "pa-rlm-exit-capture-{}.jsonl",
            uuid::Uuid::new_v4().simple()
        ));
        let user_row = r#"{"type":"message","role":"user","content":"the task"}"#;
        std::fs::write(
            &file,
            format!(
                "{user_row}\n{}\n{}\n",
                assistant_row("an earlier turn's say"),
                assistant_row("the final say")
            ),
        )
        .expect("write the session file");
        let text = last_assistant_text_from_file(&file.to_string_lossy())
            .expect("the last assistant row is readable");
        assert_eq!(text, "the final say");
        // A file with no assistant rows (the prompt arm's never-started
        // turn) answers nothing.
        let bare = std::env::temp_dir().join(format!(
            "pa-rlm-exit-capture-bare-{}.jsonl",
            uuid::Uuid::new_v4().simple()
        ));
        std::fs::write(&bare, format!("{user_row}\n")).expect("write the bare file");
        assert_eq!(last_assistant_text_from_file(&bare.to_string_lossy()), None);
        let _ = std::fs::remove_file(&file);
        let _ = std::fs::remove_file(&bare);
    }

    /// The retry episode's durable outcome row, as the worker persists it.
    pub(crate) fn retry_outcome_row(success: bool) -> String {
        let outcome = pa_core::session_engine::messages::create_provider_retry_outcome_message(
            success,
            3,
            "429 Provider returned error",
        );
        let pa_types::ai::UserContent::Text(content) = outcome.content else {
            unreachable!("the outcome row carries text content");
        };
        json!({
            "type": "custom_message",
            "id": "row-outcome",
            "parentId": null,
            "customType": outcome.custom_type,
            "content": content,
            "display": true,
            "details": outcome.details,
        })
        .to_string()
    }

    /// A stored row of `kind` (`message` or `custom_message`) with `fields`,
    /// in the shape the session file holds.
    fn stored_row(kind: &str, fields: &Value) -> String {
        let mut row = json!({"type": kind, "id": "row-0", "parentId": null});
        row.as_object_mut()
            .expect("row object")
            .extend(fields.as_object().expect("fields object").clone());
        row.to_string()
    }

    /// A user prompt row.
    fn user_row(text: &str) -> String {
        stored_row(
            "message",
            &json!({"message": {"role": "user", "content": text, "timestamp": 1}}),
        )
    }

    /// An `rlm.spawn` task row: an `agent_message` custom row.
    fn task_row() -> String {
        stored_row(
            "custom_message",
            &json!({
                "customType": pa_core::session_engine::agent_messaging::AGENT_MESSAGE_CUSTOM_TYPE,
                "content": "the task",
                "display": true,
                "details": {},
            }),
        )
    }

    fn final_turn_error_of(rows: &[String]) -> Option<String> {
        let file = std::env::temp_dir().join(format!(
            "pa-rlm-final-turn-{}.jsonl",
            uuid::Uuid::new_v4().simple()
        ));
        std::fs::write(&file, format!("{}\n{}\n", task_row(), rows.join("\n")))
            .expect("write the session file");
        let error = final_turn_error_from_file(&file.to_string_lossy());
        let _ = std::fs::remove_file(&file);
        error
    }

    /// #3366: a run whose model calls all failed reads as failed, with the
    /// provider error text; a run whose last turn answered reads clean, and
    /// a failure older than a later turn-bounding row does not stand.
    #[test]
    fn the_final_turn_reader_reports_how_the_run_ended() {
        use pa_types::ai::StopReason;
        let failed_call =
            assistant_row_ending("", StopReason::Error, Some("429 Provider returned error"));
        let failed_run = [failed_call.clone(), retry_outcome_row(false)];
        let with_later = |later: String| {
            let mut rows = failed_run.to_vec();
            rows.push(later);
            final_turn_error_of(&rows)
        };
        assert_eq!(
            [
                final_turn_error_of(&failed_run),
                final_turn_error_of(std::slice::from_ref(&failed_call)),
                final_turn_error_of(&[assistant_row_ending("", StopReason::Aborted, None)]),
                // An earlier failure the run recovered from does not stand.
                final_turn_error_of(&[
                    failed_call.clone(),
                    retry_outcome_row(true),
                    assistant_row("the final say"),
                ]),
                final_turn_error_of(&[assistant_row("the final say"), retry_outcome_row(true)]),
                final_turn_error_of(&[]),
                // An older failure, then a later row that bounds the turn.
                with_later(user_row("try again")),
                with_later(task_row()),
                with_later(assistant_row("the final say")),
            ],
            [
                Some(
                    "\u{26a0} Error: Retry failed after 3 attempts: 429 Provider returned error"
                        .to_string()
                ),
                Some("Error: 429 Provider returned error".to_string()),
                None,
                None,
                None,
                None,
                None,
                None,
                None,
            ]
        );
        assert_eq!(
            final_turn_error_from_file("/nonexistent/pa-rlm-final-turn.jsonl"),
            None
        );
    }
}
