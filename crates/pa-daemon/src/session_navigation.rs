//! The worker arms for `new_session`, `switch_session`, and `import_jsonl`:
//! all three replace the live session with another file, prepared and
//! validated BEFORE the teardown (a failed prepare leaves the old session
//! untouched); tree moves are NOT replacements — the kernel stays warm.

use std::sync::{Arc, Mutex};

use pa_types::sync::MutexExt;
use serde_json::{Value, json};

use crate::agent_engine::AgentSessionEngine;
use crate::protocol::{DaemonErrorInfo, DaemonResponse, response_failure, response_success};
use crate::session_store::{SessionFile, session_file_name};
use crate::worker::{SessionCore, Worker};

/// A prepared replacement session: the opened file, plus the session cwd the
/// replacement rebinds onto (override, else stored header); `None` keeps the live cwd.
pub(crate) struct PreparedReplacement {
    pub(crate) file: SessionFile,
    pub(crate) cwd: Option<String>,
    // A successful fresh write owes scheduling only after publication.
    trace_persisted: bool,
}

/// The navigation surface: the prepare and swap phases of the replacement
/// flow the three commands share.
#[derive(Clone)]
pub(crate) struct SessionNavigation {
    engine: Arc<AgentSessionEngine>,
    core: Arc<Mutex<SessionCore>>,
    /// The digest lane (swarm PRs C/D): a replacement session resets the
    /// lane to its default push state and fresh counters, exactly like the
    /// TS per-session `AgentSession` a replacement rebuilt.
    agent_digest: Arc<crate::worker::AgentMessageDigest>,
}

impl SessionNavigation {
    pub(crate) fn new(
        engine: Arc<AgentSessionEngine>,
        core: Arc<Mutex<SessionCore>>,
        agent_digest: Arc<crate::worker::AgentMessageDigest>,
    ) -> Self {
        SessionNavigation {
            engine,
            core,
            agent_digest,
        }
    }

    /// Swap the live session onto `file` (store, engine session file, rebuilt
    /// context). The caller retires the previous runtime and rebinds the cwd
    /// first, so the context park lands on the fresh session.
    async fn replace_session(&self, target: PreparedReplacement) -> Result<(), String> {
        let PreparedReplacement {
            mut file,
            trace_persisted,
            ..
        } = target;
        let branch_entries = file.branch_file_entries();
        let new_path = file.path.clone();
        // Prime the new store's usage fold before it enters the core: the
        // resume summaries read from this cache and fold only the appended tail.
        let primed = new_path.clone();
        let _ =
            tokio::task::spawn_blocking(move || crate::session_store::read_session_info(&primed))
                .await;
        // The store swap, the lane reset, and the counters reset ride ONE
        // `[counters -> core]` hold on the digest (the delivery path
        // evaluates under the same order; the turn runner accounts under
        // the core lock): a delivery acquiring the locks after the swap
        // sees the replacement store already push-pinned with fresh
        // counters — never the replacement store with the retired
        // session's pin/mode, never the retired session's in-flight
        // traffic in the replacement's counters, and never the
        // replacement's early traffic erased by the reset.
        let (previous, traces) = self.agent_digest.reset_for_replacement(|core| {
            if file.trace_upload.is_none() {
                file.trace_upload = core
                    .store
                    .as_ref()
                    .and_then(|old| old.trace_upload.as_ref())
                    .and_then(|traces| traces.rebind(std::path::Path::new(&core.cwd), &file.path));
            }
            let traces = file.trace_upload.clone();
            // No await or fallible preparation between slot transfer and publication.
            let previous = core.store.replace(file);
            // Another session file took the store: earlier cursors stop replaying.
            core.event_log.rewrite_history();
            (previous, traces)
        });
        // And its watches die with the replaced session (TS #2356: the
        // registry is cleared on dispose; stale subscriptions must not
        // bleed into the new session's notices).
        self.engine.clear_agent_watches();
        if let Some(traces) = traces.filter(|_| trace_persisted) {
            // The successful prepare wrote this file before its controller existed.
            // Record bounded intent outside the core lock, after publication.
            traces.persisted(&new_path);
        }
        // The old store's lease release flushes the window and info
        // sidecars (megabytes for a large session): off the core lock
        // and the runtime.
        let _ = tokio::task::spawn_blocking(move || drop(previous)).await;
        self.engine.set_session_file(new_path.clone());
        // The replacement session resolves to the model its own file pins,
        // not the previous session's (an explicit flag still wins).
        self.engine.restore_session_model(&new_path, None).await;
        // The replacement retired the runtime, so the rebuild parks on the
        // fresh session and seeds the goal state from the moved branch's rows.
        rebuild_engine_context(
            &self.engine,
            branch_entries,
            pa_core::session_engine::goal_driver::GoalBranchReload::FaithfulBranch,
        )
        .await
    }

    fn target_lease(
        &self,
        path: &std::path::Path,
    ) -> anyhow::Result<Option<Arc<crate::lease::SessionLease>>> {
        let source = self
            .core
            .lock_or_recover()
            .store
            .as_ref()
            .and_then(|store| store.lease.clone());
        match source {
            Some(source) if source.session_path == crate::lease::canonical_session_path(path) => {
                Ok(Some(source))
            }
            Some(source) => source.acquire_target(path).map(Some),
            None => Ok(None),
        }
    }

    /// `new_session`'s prepare phase: a fresh session in the same directory,
    /// optionally parented on `parentSession`; a failure never touches the live session.
    #[expect(
        clippy::result_large_err,
        reason = "the refusal is the wire `DaemonResponse` the caller sends back unchanged; boxing it only to move it is churn"
    )]
    pub(crate) fn prepare_new_session(
        &self,
        payload: &Value,
    ) -> Result<PreparedReplacement, DaemonResponse> {
        let parent_session = payload
            .get("parentSession")
            .and_then(Value::as_str)
            .map(str::to_string);
        let (cwd, session_dir, rlm_depth) = {
            let core = self.core.lock_or_recover();
            match core.store.as_ref() {
                Some(store) => (
                    core.cwd.clone(),
                    store.path.parent().map(std::path::Path::to_path_buf),
                    store.header.rlm_depth.unwrap_or(0) as u32,
                ),
                None => {
                    return Err(response_failure(
                        None,
                        "new_session",
                        "Session is still initializing",
                        None,
                    ));
                }
            }
        };
        let mut fresh = SessionFile::create(&cwd, parent_session.as_deref(), rlm_depth);
        if let Some(session_dir) = session_dir {
            fresh.set_path(session_dir.join(session_file_name(fresh.session_id())));
            fresh.lease = self
                .target_lease(&fresh.path)
                .map_err(|error| response_failure(None, "new_session", &error.to_string(), None))?;
            if let Err(error) = fresh.rewrite() {
                return Err(response_failure(
                    None,
                    "new_session",
                    &error.to_string(),
                    None,
                ));
            }
        }
        // TS `newSession` keeps the runtime's cwd: the fresh session runs where the live one did.
        let trace_persisted = !fresh.path.as_os_str().is_empty();
        Ok(PreparedReplacement {
            file: fresh,
            cwd: None,
            trace_persisted,
        })
    }

    /// `switch_session`'s prepare phase: a missing file or a gone cwd fails
    /// here, before the teardown, so the live session keeps its kernel.
    #[expect(
        clippy::result_large_err,
        reason = "the refusal is the wire `DaemonResponse` the caller sends back unchanged; boxing it only to move it is churn"
    )]
    pub(crate) fn prepare_switch_session(
        &self,
        payload: &Value,
    ) -> Result<PreparedReplacement, DaemonResponse> {
        let session_path = payload
            .get("sessionPath")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let cwd_override = payload
            .get("cwdOverride")
            .and_then(Value::as_str)
            .map(str::to_string);
        self.open_replacement(session_path, cwd_override, "switch_session", None)
    }

    /// `import_jsonl`'s prepare phase: copy the input file into the session
    /// dir and open the copy; a missing input answers the TS import error.
    #[expect(
        clippy::result_large_err,
        reason = "the refusal is the wire `DaemonResponse` the caller sends back unchanged; boxing it only to move it is churn"
    )]
    pub(crate) fn prepare_import_jsonl(
        &self,
        payload: &Value,
    ) -> Result<PreparedReplacement, DaemonResponse> {
        let input_path = payload
            .get("inputPath")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let cwd_override = payload
            .get("cwdOverride")
            .and_then(Value::as_str)
            .map(str::to_string);
        let resolved = std::path::Path::new(input_path);
        if !resolved.is_file() {
            return Err(response_failure(
                None,
                "import_jsonl",
                &format!("File not found: {}", resolved.display()),
                Some(DaemonErrorInfo::SessionImportFileNotFound {
                    file_path: resolved.display().to_string(),
                }),
            ));
        }
        // The destination is the session dir; an in-place import (the input already lives there)
        // opens the file itself, every other import becomes a new session with a fresh id.
        let destination = {
            let core = self.core.lock_or_recover();
            core.store
                .as_ref()
                .and_then(|store| store.path.parent().map(std::path::Path::to_path_buf))
        };
        let Some(dir) = destination else {
            return Err(response_failure(
                None,
                "import_jsonl",
                "Session is still initializing",
                None,
            ));
        };
        let in_place = resolved
            .file_name()
            .map(|name| dir.join(name))
            .filter(|candidate| {
                std::fs::canonicalize(candidate).ok() == std::fs::canonicalize(resolved).ok()
            });
        if let Some(target) = in_place {
            return self.open_replacement(
                &target.to_string_lossy(),
                cwd_override,
                "import_jsonl",
                None,
            );
        }
        let target = crate::session_store::copy_as_new_session(resolved, &dir)
            .map_err(|error| response_failure(None, "import_jsonl", &format!("{error:#}"), None))?;
        let prepared = self.open_replacement(
            &target.to_string_lossy(),
            cwd_override,
            "import_jsonl",
            None,
        );
        if prepared.is_err() {
            // A refused import leaves no half-imported session behind.
            let _ = std::fs::remove_file(&target);
        }
        prepared
    }

    /// Open one replacement session file and check its stored cwd exists:
    /// the `MissingSessionCwdError` text is TS-verbatim.
    #[expect(
        clippy::result_large_err,
        reason = "the refusal is the wire `DaemonResponse` the caller sends back unchanged; boxing it only to move it is churn"
    )]
    fn open_replacement(
        &self,
        path: &str,
        cwd_override: Option<String>,
        command: &'static str,
        lease: Option<Arc<crate::lease::SessionLease>>,
    ) -> Result<PreparedReplacement, DaemonResponse> {
        let lease = match lease {
            Some(lease) => Some(lease),
            None => self
                .target_lease(std::path::Path::new(path))
                .map_err(|error| response_failure(None, command, &error.to_string(), None))?,
        };
        if lease.is_some() {
            pa_core::session::manager::repair_jsonl_damage(std::path::Path::new(path));
        }
        let mut file = SessionFile::open(std::path::Path::new(path))
            .map_err(|error| response_failure(None, command, &error.to_string(), None))?;
        file.lease = lease;
        let cwd =
            cwd_override.or_else(|| (!file.header.cwd.is_empty()).then(|| file.header.cwd.clone()));
        if let Some(cwd) = cwd.as_deref()
            && !std::path::Path::new(cwd).is_dir()
        {
            let fallback = {
                let core = self.core.lock_or_recover();
                core.cwd.clone()
            };
            // The typed error info lets clients render the TS missing-cwd prompt (the issue
            // carries the fallback cwd).
            return Err(response_failure(
                None,
                command,
                &format!(
                    "Stored session working directory does not exist: {cwd}\nSession file: {path}\nCurrent working directory: {fallback}"
                ),
                Some(DaemonErrorInfo::MissingSessionCwd {
                    issue: json!({
                        "sessionFile": path,
                        "sessionCwd": cwd,
                        "fallbackCwd": fallback,
                    }),
                }),
            ));
        }
        Ok(PreparedReplacement {
            file,
            cwd,
            trace_persisted: false,
        })
    }
}

/// Rebuild the engine's live context onto the moved session (the same
/// helper `branch_navigation` runs for forks).
async fn rebuild_engine_context(
    engine: &Arc<AgentSessionEngine>,
    branch_entries: Vec<pa_types::session::FileEntry>,
    goal_reload: pa_core::session_engine::goal_driver::GoalBranchReload,
) -> Result<(), String> {
    let engine = Arc::clone(engine);
    tokio::task::spawn_blocking(move || engine.rebuild_session_context(branch_entries, goal_reload))
        .await
        .map_err(|error| error.to_string())?
        .map_err(|error| format!("{error:#}"))
}

impl Worker {
    /// The shared replacement flow: prepare, retire the runtime, rebind the
    /// cwd (so the fresh kernel spawns in the moved-to cwd), swap the store,
    /// rebuild the context, refresh the derived state.
    async fn run_session_replacement(
        &self,
        command: &'static str,
        prepared: Result<PreparedReplacement, DaemonResponse>,
    ) -> DaemonResponse {
        let target = match prepared {
            Ok(target) => target,
            // A prepare failure never tore anything down: the live session is untouched.
            Err(response) => return response,
        };
        // One replacement at a time: the teardown, swap, restore, and rebuild
        // are one critical section against a concurrent replacement.
        let _replacement_gate = self.replacement_gate.lock().await;
        // A failed retire fails the command with the old runtime already torn down.
        if let Err(error) = self.teardown_for_replacement().await {
            return response_failure(None, command, &format!("{error:#}"), None);
        }
        if let Some(cwd) = target.cwd.as_deref() {
            self.rebind_worker_cwd(cwd);
        }
        match self.navigation.replace_session(target).await {
            Ok(()) => {
                self.refresh_replaced_session_state().await;
                self.reseed_service_tier_for_replacement();
                if let Err(error) = self.bind_scheduled_jobs().await {
                    return response_failure(None, command, &error.to_string(), None);
                }
                self.prewarm_replacement_session();
                // The replacement never pushed a roster delta, so the subscribed
                // surfaces kept the PREVIOUS session's numbers.
                self.push_roster_delta();
                // The pane reporter re-reports for the successor session
                // (the TS replacement arm: the old instance went silent at
                // the teardown, the successor force-publishes with its own
                // session reference immediately — same pane, new session).
                let (active, session_ref) = {
                    let core = self.core.lock_or_recover();
                    (core.busy, Worker::herdr_session_ref(&core))
                };
                self.herdr
                    .lock_or_recover()
                    .session_started(active, session_ref);
                response_success(None, command, Some(json!({ "cancelled": false })))
            }
            Err(error) => {
                // A failed replacement tore the old session down without
                // installing the successor: the reporter goes silent (the
                // TS `session_shutdown` non-quit arm — never release, the
                // pane is not the worker's to free here).
                *self.herdr.lock_or_recover() = crate::herdr::HerdrReporter::default();
                response_failure(None, command, &error, None)
            }
        }
    }

    /// `new_session`.
    pub(crate) async fn handle_new_session(&self, payload: &Value) -> DaemonResponse {
        if let Err(response) = self.require_created("new_session") {
            return response;
        }
        let prepared = self.navigation.prepare_new_session(payload);
        self.run_session_replacement("new_session", prepared).await
    }

    /// `switch_session`.
    pub(crate) async fn handle_switch_session(&self, payload: &Value) -> DaemonResponse {
        if let Err(response) = self.require_created("switch_session") {
            return response;
        }
        let navigation = self.navigation.clone();
        let payload = payload.clone();
        // The closure boxes its error (clippy::result_large_err): the
        // DaemonResponse unwraps in the match arms, not inside any closure.
        let prepared = match tokio::task::spawn_blocking(move || {
            navigation
                .prepare_switch_session(&payload)
                .map_err(Box::new)
        })
        .await
        {
            Ok(Ok(prepared)) => Ok(prepared),
            Ok(Err(boxed)) => Err(*boxed),
            Err(error) => Err(response_failure(
                None,
                "switch_session",
                &error.to_string(),
                None,
            )),
        };
        self.run_session_replacement("switch_session", prepared)
            .await
    }

    /// `import_jsonl`.
    pub(crate) async fn handle_import_jsonl(&self, payload: &Value) -> DaemonResponse {
        if let Err(response) = self.require_created("import_jsonl") {
            return response;
        }
        let navigation = self.navigation.clone();
        let payload = payload.clone();
        let prepared = match tokio::task::spawn_blocking(move || {
            navigation.prepare_import_jsonl(&payload).map_err(Box::new)
        })
        .await
        {
            Ok(Ok(prepared)) => Ok(prepared),
            Ok(Err(boxed)) => Err(*boxed),
            Err(error) => Err(response_failure(
                None,
                "import_jsonl",
                &error.to_string(),
                None,
            )),
        };
        self.run_session_replacement("import_jsonl", prepared).await
    }
}
