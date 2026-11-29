//! The session runtime: shared goal-driver + cron-store state with kernel
//! host-handler registration — the wiring layer binding the
//! goal/rlm-heartbeat host requests to a live session (the Rust
//! equivalent of the `AgentSession` host-request controllers).

use std::sync::Arc;

use serde_json::Value;
use tokio::sync::Mutex;

use super::goal_driver::GoalDriver;
use super::host_requests::{
    RlmHeartbeatMutationHook,
    SessionBinding,
    handle_goal_host_request,
    handle_rlm_heartbeat_host_request,
};
use crate::cron::store::AgentCronJobStore;
use crate::goals::GoalHostResponse;
use crate::kernel::shared::{HostRequestHandlers, host_handler};
use crate::session::manager::SessionManager;

/// The host-side purge of queued goal-context turns: the queue lanes live in the daemon
/// worker, so the completing kernel host request invokes this seam — dropping a
/// continuation queued while the goal was completing.
pub type QueuedGoalContextPurge = Arc<dyn Fn() + Send + Sync>;

/// Session-scoped runtime state the kernel bridge reaches.
pub struct SessionRuntime {
    goal_driver: Arc<Mutex<GoalDriver>>,
    cron_store: Option<Arc<AgentCronJobStore>>,
    active_session_id: String,
    binding: SessionBinding,
    /// Invoked after a kernel `goal.complete` settles the goal; `None`
    /// when the embedding owns no queued goal contexts.
    goal_complete_purge: Option<QueuedGoalContextPurge>,
    /// Invoked after a kernel `rlm_heartbeat.*` mutation; `None` when
    /// the embedding owns no scheduler to re-arm.
    cron_mutation_hook: Option<RlmHeartbeatMutationHook>,
}

impl SessionRuntime {
    /// Build a runtime around the embedding's cron store, rehydrating any
    /// persisted goal. `None` is an embedding with no scheduler: kernel
    /// `rlm_heartbeat.*` requests stay unregistered (TS gates on the
    /// heartbeat controller).
    #[must_use]
    pub fn new(
        session: &SessionManager,
        cron_store: Option<Arc<AgentCronJobStore>>,
        active_session_id: String,
        binding: SessionBinding,
    ) -> Self {
        Self {
            goal_driver: Arc::new(Mutex::new(GoalDriver::load_persisted(session))),
            cron_store,
            active_session_id,
            binding,
            goal_complete_purge: None,
            cron_mutation_hook: None,
        }
    }

    /// Set the post-completion purge seam (the daemon worker's queue purge).
    pub fn set_goal_complete_purge(&mut self, purge: QueuedGoalContextPurge) {
        self.goal_complete_purge = Some(purge);
    }

    /// Set the rlm heartbeat mutation hook (queued-fire withdrawal +
    /// scheduler re-arm).
    pub fn set_cron_mutation_hook(&mut self, hook: RlmHeartbeatMutationHook) {
        self.cron_mutation_hook = Some(hook);
    }

    #[must_use]
    pub fn goal_driver(&self) -> &Arc<Mutex<GoalDriver>> {
        &self.goal_driver
    }

    /// The embedding's cron store; `None` when no scheduler is wired.
    #[must_use]
    pub fn cron_store(&self) -> Option<&Arc<AgentCronJobStore>> {
        self.cron_store.as_ref()
    }

    /// Register the `goal.*` and `rlm_heartbeat.*` handlers onto a handler
    /// map; the heartbeat handlers register only on a runtime that serves
    /// them (embeddings with cron wiring).
    pub fn register_host_handlers(
        &self,
        session: Arc<Mutex<SessionManager>>,
        handlers: &mut HostRequestHandlers,
    ) {
        let driver = self.goal_driver.clone();
        let goal_session = session.clone();
        handlers.register(
            "goal.get",
            host_handler(move |payload| {
                let driver = driver.clone();
                let session = goal_session.clone();
                Box::pin(async move {
                    let mut driver = driver.lock().await;
                    let mut session = session.lock().await;
                    let response = handle_goal_host_request(
                        payload
                            .data
                            .get("type")
                            .and_then(Value::as_str)
                            .unwrap_or("goal.get"),
                        &payload.data,
                        &mut driver,
                        &mut session,
                    )?;
                    host_ok(&response)
                })
            }),
        );
        let driver = self.goal_driver.clone();
        let goal_session = session.clone();
        handlers.register(
            "goal.create",
            host_handler(move |payload| {
                let driver = driver.clone();
                let session = goal_session.clone();
                Box::pin(async move {
                    let mut driver = driver.lock().await;
                    let mut session = session.lock().await;
                    let response = handle_goal_host_request(
                        "goal.create",
                        &payload.data,
                        &mut driver,
                        &mut session,
                    )?;
                    host_ok(&response)
                })
            }),
        );
        // TS `_completeGoalFromHost` clears the queued goal contexts: a continuation
        // queued behind the completing turn never runs post-completion. An
        // agent pause clears them the same way (a paused goal runs nothing).
        let goal_sessions = [session.clone(), session.clone(), session];
        for (request_type, goal_session) in ["goal.complete", "goal.pause", "goal.resume"]
            .into_iter()
            .zip(goal_sessions)
        {
            let driver = self.goal_driver.clone();
            let purge = (request_type != "goal.resume")
                .then(|| self.goal_complete_purge.clone())
                .flatten();
            handlers.register(
                request_type,
                host_handler(move |payload| {
                    let driver = driver.clone();
                    let session = goal_session.clone();
                    let purge = purge.clone();
                    Box::pin(async move {
                        let response = {
                            let mut driver = driver.lock().await;
                            let mut session = session.lock().await;
                            handle_goal_host_request(
                                request_type,
                                &payload.data,
                                &mut driver,
                                &mut session,
                            )?
                        };
                        if let Some(purge) = purge {
                            purge();
                        }
                        host_ok(&response)
                    })
                }),
            );
        }
        // Scheduler-less embeddings expose goals but cannot create heartbeat jobs.
        let Some(store) = self.cron_store.clone() else {
            return;
        };
        let active_session_id = self.active_session_id.clone();
        let binding_session_id = self.binding.session_id.clone();
        let binding_session_file = self.binding.session_file.clone();
        let binding_cwd = self.binding.cwd.clone();
        let cron_mutation_hook = self.cron_mutation_hook.clone();
        for request_type in [
            "rlm_heartbeat.list",
            "rlm_heartbeat.create",
            "rlm_heartbeat.update",
            "rlm_heartbeat.delete",
        ] {
            let store = store.clone();
            let active_session_id = active_session_id.clone();
            let session_id = binding_session_id.clone();
            let session_file = binding_session_file.clone();
            let cwd = binding_cwd.clone();
            let mutation_hook = cron_mutation_hook.clone();
            handlers.register(
                request_type,
                host_handler(move |payload| {
                    let store = store.clone();
                    let active_session_id = active_session_id.clone();
                    let binding = SessionBinding {
                        session_id: session_id.clone(),
                        session_file: session_file.clone(),
                        cwd: cwd.clone(),
                    };
                    let mutation_hook = mutation_hook.clone();
                    Box::pin(async move {
                        let outcome = handle_rlm_heartbeat_host_request(
                            payload
                                .data
                                .get("type")
                                .and_then(Value::as_str)
                                .unwrap_or("rlm_heartbeat.list"),
                            &payload.data,
                            &store,
                            &active_session_id,
                            &binding,
                        )?;
                        // The embedding's post-mutation work: withdraw the
                        // queued fire and re-arm the cron scheduler.
                        if let Some(mutation) = outcome.mutation
                            && let Some(hook) = &mutation_hook
                        {
                            hook(mutation).await;
                        }
                        Ok(outcome.response)
                    })
                }),
            );
        }
    }
}

fn host_ok(response: &GoalHostResponse) -> anyhow::Result<Value> {
    serde_json::to_value(response).map_err(anyhow::Error::new)
}
