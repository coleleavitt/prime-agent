//! The stop/delete lifecycle cleanup: stopping or deleting a session must cancel its
//! scheduled jobs so no schedule fire, wake pass, or goal continuation can revive it.
//! Deliberate divergence from TS: the Rust port never wakes at all — a schedule fires
//! only while its session is live; due jobs on not-running sessions report dormant.

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::Result;
use pa_core::cron::store::{AgentCronJobStore, CancelJobsFilter};

use crate::lease::canonical_session_path;
use crate::registry::ResidentWorker;
use crate::rlm_ledger::RlmSpawnLedger;
use crate::scheduled_jobs::session_artifact_dir;
use crate::session_store::{SessionFile, read_session_info};
use crate::supervisor::Supervisor;

/// One tree member of a stopped root: its durable session id and file.
struct TreeMember {
    session_id: String,
    session_file: PathBuf,
}

/// The stopped root's session tree: the root file plus every descendant the ledger
/// reaches from it (the ledger is the only topology store).
fn session_tree(ledger: &RlmSpawnLedger, root_session_file: &Path) -> Vec<TreeMember> {
    let mut members = Vec::new();
    let root = canonical_session_path(root_session_file);
    let root_id = read_session_info(&root).map_or_else(
        || {
            root.file_stem()
                .map(|stem| stem.to_string_lossy().to_string())
                .unwrap_or_default()
        },
        |info| info.id,
    );
    if root_id.is_empty() {
        return members;
    }
    members.push(TreeMember {
        session_id: root_id,
        session_file: root,
    });
    let Ok(family) = ledger.family_edges([root_session_file.to_path_buf()]) else {
        return members;
    };
    for edge in family {
        let child = PathBuf::from(edge.child);
        let Some(info) = read_session_info(&child) else {
            continue;
        };
        members.push(TreeMember {
            session_id: info.id,
            session_file: child,
        });
    }
    members
}

/// Cancel the stopped session tree's scheduled jobs: a member cancels by session file.
/// A live worker covering any tree member owns its stores again, so the walk aborts on
/// a coverage hit (`live_files`, collected before the walk).
pub(crate) fn cancel_scheduled_jobs_for_tree(
    ledger: &RlmSpawnLedger,
    root_session_file: &Path,
    live_files: &HashSet<String>,
) -> Result<usize> {
    cancel_scheduled_jobs_for_members(&session_tree(ledger, root_session_file), live_files)
}

fn cancel_scheduled_jobs_for_members(
    members: &[TreeMember],
    live_files: &HashSet<String>,
) -> Result<usize> {
    if members.iter().any(|member| {
        live_files.contains(
            &canonical_session_path(&member.session_file)
                .to_string_lossy()
                .to_string(),
        )
    }) {
        return Ok(0);
    }
    let store = AgentCronJobStore::for_session_artifacts();
    let mut registered = false;
    for member in members {
        let Some(dir) = session_artifact_dir(&member.session_file, &member.session_id) else {
            continue;
        };
        if !dir
            .join(pa_core::cron::store::SESSION_SCHEDULED_JOBS_FILENAME)
            .is_file()
        {
            continue;
        }
        store.register_session_artifact(&member.session_id, &dir);
        registered = true;
    }
    if !registered {
        return Ok(0);
    }
    let now = crate::util::now_ms();
    let mut cancelled = 0;
    for member in members {
        cancelled += store
            .cancel_jobs_for_session(
                &CancelJobsFilter {
                    active_session_id: None,
                    session_id: None,
                    session_file: Some(member.session_file.to_string_lossy().to_string()),
                },
                now,
            )?
            .len();
    }
    Ok(cancelled)
}

/// The killed session's `archived` state belt: when the worker died before its close
/// wrote the state, the supervisor appends it here.
pub(crate) fn ensure_archived_state(root_session_file: &Path) -> Result<()> {
    let path = canonical_session_path(root_session_file);
    if !path.is_file() {
        return Ok(());
    }
    if read_session_info(&path)
        .and_then(|info| info.state)
        .as_deref()
        == Some("archived")
    {
        return Ok(());
    }
    let mut session = SessionFile::open(&path)?;
    session.append_session_state("archived");
    session.rewrite()
}

/// The finalize of a root-kill stop: the tree's scheduled jobs cancel durably
/// and the root file carries the `archived` state. `live_files` is collected
/// after the stopped worker left the registry.
pub(crate) fn finalize_archived_stop(
    ledger: &RlmSpawnLedger,
    root_session_file: &Path,
    live_files: &HashSet<String>,
) -> (usize, Option<anyhow::Error>) {
    let members = session_tree(ledger, root_session_file);
    let cancelled = cancel_scheduled_jobs_for_members(&members, live_files);
    let (cancelled, cancel_error) = match cancelled {
        Ok(count) => (count, None),
        Err(error) => (0, Some(error)),
    };
    // A live worker covering the tree owns its stores again — including the session
    // file's state — so the belt skips covered trees like the cancel does.
    let covered = members.iter().any(|member| {
        live_files.contains(
            &canonical_session_path(&member.session_file)
                .to_string_lossy()
                .to_string(),
        )
    });
    if covered {
        return (cancelled, cancel_error);
    }
    let archive_error = ensure_archived_state(root_session_file).err();
    (cancelled, cancel_error.or(archive_error))
}

/// The kill route's deleted-child finalize (the `rlmLedgerDelete` marker):
/// the `rlmChildId` whose ledger tombstone was persisted before the kill —
/// it narrows a raced path to the exact edge the tombstone recorded.
pub(crate) struct DeletedChild {
    pub child_id: String,
}

/// The capture core: every tombstoned edge at the child's session path receives the
/// amendment delete record carrying the transcript's own-usage snapshot (read
/// post-settlement — the kill reply is the flush barrier). `None` when not a deleted child.
pub(crate) fn append_deleted_child_usage_amendments(
    ledger: &RlmSpawnLedger,
    session_file: &str,
    child_id: &str,
) -> Option<usize> {
    let path = canonical_session_path(Path::new(session_file));
    let edges = ledger.edges(true).ok()?;
    let mut tombstoned = Vec::new();
    for edge in edges {
        let edge_deleted = edge.deleted.is_some();
        let edge_at_path = canonical_session_path(Path::new(&edge.child)) == path;
        let edge_named = child_id.is_empty() || edge.child_id == child_id;
        if edge_deleted && edge_at_path && edge_named {
            tombstoned.push(edge);
        }
    }
    if tombstoned.is_empty() {
        // Not a deleted child: nothing to capture, no sweep to arm.
        return None;
    }
    let summary = crate::session_usage::read_session_usage(&path)
        .and_then(|totals| crate::session_usage::session_usage_summary_from(&totals.own));
    let by_model = summary
        .as_ref()
        .and_then(|summary| crate::state_getters::own_usage_by_model_of(&path, summary));
    let mut captured = 0usize;
    for edge in &tombstoned {
        let Some(reason) = edge.deleted else {
            continue;
        };
        let Some(summary) = &summary else {
            // No billable work: a zero snapshot adds nothing - skip the
            // amendment (the bucket reads zero either way).
            continue;
        };
        if ledger
            .append_delete_with_usage(
                &edge.child_id,
                &edge.child,
                reason,
                summary,
                by_model.as_deref(),
            )
            .is_err()
        {
            continue;
        }
        captured += 1;
    }
    Some(captured)
}

impl Supervisor {
    /// The registry's live coverage set: every resident worker's session file,
    /// canonical, collected after the stopped worker left the registry.
    pub(crate) async fn live_session_files(self: &Arc<Self>) -> HashSet<String> {
        let mut live: HashSet<String> = HashSet::new();
        for resident in self.registry.list().await {
            let owned = resident
                .descriptor
                .lock()
                .await
                .session_file
                .clone()
                .unwrap_or_default();
            if owned.is_empty() {
                continue;
            }
            live.insert(
                canonical_session_path(Path::new(&owned))
                    .to_string_lossy()
                    .to_string(),
            );
        }
        live
    }

    /// TS `persistWorkerStopTombstone(worker, true)`: the root-kill stop's durable intent,
    /// persisted BEFORE the worker is told — a mid-stop death adopts the tombstone
    /// instead of relaunching the killed worker.
    pub(crate) async fn persist_stop_tombstone(
        self: &Arc<Self>,
        resident: &Arc<ResidentWorker>,
    ) -> anyhow::Result<()> {
        let mut descriptor = resident.descriptor.lock().await;
        if descriptor.stop_requested_at.is_none() {
            descriptor.stop_requested_at = Some(crate::util::now_iso());
        }
        descriptor.archive_on_stop = Some(true);
        crate::descriptor::persist_worker(&resident.descriptor_path, &descriptor)?;
        drop(descriptor);
        resident.transition(crate::registry::WorkerTransition::RequestStop);
        Ok(())
    }

    /// TS `persistWorkerStopTombstone(worker, false)`: the per-session stop's durable
    /// intent (the stopped session stays resumable); `archive_on_stop = false` routes boot
    /// adoption to the graceful shutdown + schedule-cancel half, never the kill's cascade.
    /// EXCEPT when the durable intent already exists: a re-write failure must not abort
    /// the stop (the worker would run on its lease until the next boot).
    pub(crate) async fn persist_stop_tombstone_stop(
        self: &Arc<Self>,
        resident: &Arc<ResidentWorker>,
    ) -> anyhow::Result<()> {
        let mut descriptor = resident.descriptor.lock().await;
        let old_stop_requested_at = descriptor.stop_requested_at.clone();
        let old_archive_on_stop = descriptor.archive_on_stop;
        if descriptor.stop_requested_at.is_none() {
            descriptor.stop_requested_at = Some(crate::util::now_iso());
        }
        if descriptor.archive_on_stop.is_none() {
            descriptor.archive_on_stop = Some(false);
        }
        if let Err(error) =
            crate::descriptor::persist_worker(&resident.descriptor_path, &descriptor)
            && old_stop_requested_at.is_none()
        {
            // No durable intent anywhere: roll the in-memory mutation back (a later
            // descriptor write must not carry a tombstone the rejected stop never
            // durably set) and fail the stop.
            descriptor.stop_requested_at = old_stop_requested_at;
            descriptor.archive_on_stop = old_archive_on_stop;
            return Err(error);
        }
        drop(descriptor);
        resident.transition(crate::registry::WorkerTransition::RequestStop);
        Ok(())
    }
    pub(crate) async fn finalize_worker_stop(
        self: &Arc<Self>,
        resident: &Arc<ResidentWorker>,
        deleted_child: Option<&DeletedChild>,
    ) -> bool {
        let root_session_file = resident
            .descriptor
            .lock()
            .await
            .session_file
            .clone()
            .unwrap_or_default();
        if root_session_file.is_empty() {
            return true;
        }
        let ledger = match self.rlm_spawn_ledger_for(None).await {
            Ok(ledger) => ledger,
            Err(error) => {
                self.log_line(&format!(
                    "stop finalize: could not resolve the spawn ledger: {error:#}"
                ));
                return false;
            }
        };
        let live = self.live_session_files().await;
        let (cancelled, archive_error) =
            finalize_archived_stop(&ledger, Path::new(&root_session_file), &live);
        if cancelled > 0 {
            self.log_line(&format!(
                "stop finalize: cancelled {cancelled} scheduled job(s) of {root_session_file}"
            ));
        }
        let settled = match archive_error {
            None => true,
            Some(error) => {
                self.log_line(&format!(
                    "stop finalize: could not archive {root_session_file}: {error:#}"
                ));
                false
            }
        };
        match deleted_child {
            Some(deleted) => {
                // The durable usage capture: the kill reply was the flush barrier, so the
                // frozen transcript holds the child's final own spend. Capture it BEFORE
                // the sweep; a failed capture never fails the stop.
                self.capture_deleted_child_usage(
                    &root_session_file,
                    &deleted.child_id,
                    "rlm_delete",
                )
                .await;
                crate::saved_session_commands::remove_session_artifacts(Path::new(
                    &root_session_file,
                ));
            }
            None => {
                // The adoption finalize (an interrupted stop re-runs here): a crash
                // between the ledger tombstone and this sweep leaves the capture undone;
                // the durable tombstone reconstructs the delete — the capture and sweep finish.
                if let Some(child_id) = self.tombstoned_child_at(&root_session_file).await {
                    self.capture_deleted_child_usage(&root_session_file, &child_id, "adoption")
                        .await;
                    crate::saved_session_commands::remove_session_artifacts(Path::new(
                        &root_session_file,
                    ));
                }
            }
        }
        settled
    }

    /// The tombstoned edges' child id at one session path (the adoption
    /// finalize's ledger consult): `None` when nothing is tombstoned
    /// there - a plain kill, an untouched subagent, a top-level session.
    async fn tombstoned_child_at(self: &Arc<Self>, session_file: &str) -> Option<String> {
        let ledger = self.rlm_spawn_ledger_for(None).await.ok()?;
        let path = crate::lease::canonical_session_path(Path::new(session_file));
        let edges = ledger.edges(true).ok()?;
        edges
            .iter()
            .find(|edge| {
                edge.deleted.is_some()
                    && crate::lease::canonical_session_path(Path::new(&edge.child)) == path
            })
            .map(|edge| edge.child_id.clone())
    }

    /// The deleted child's durable usage capture: read the frozen transcript's own usage
    /// and append the amendment delete record carrying the snapshot (the spend survives
    /// the transcript's removal). Best effort — a failure logs and leaves the lazy fallback.
    pub(crate) async fn capture_deleted_child_usage(
        self: &Arc<Self>,
        session_file: &str,
        child_id: &str,
        source: &'static str,
    ) {
        let Ok(ledger) = self.rlm_spawn_ledger_for(None).await else {
            self.log_line("deleted-child capture: could not resolve the spawn ledger");
            return;
        };
        // The capture reads and JSON-parses the whole frozen transcript — blocking work
        // that must not stall an async runtime worker, so it runs on the blocking executor.
        let session_file = session_file.to_string();
        let child_id = child_id.to_string();
        let captured = tokio::task::spawn_blocking(move || {
            append_deleted_child_usage_amendments(&ledger, &session_file, &child_id)
        })
        .await
        .unwrap_or(None);
        self.note_deleted_child_usage_captured(source, captured.unwrap_or(0));
    }

    /// The ephemeral stop's schedule cancel: a client-owned worker's schedules die with
    /// the registration. The stopping worker's own file is excluded from the live
    /// coverage set (it is still in the registry at this point of the stop).
    pub(crate) async fn finalize_owned_stop(self: &Arc<Self>, resident: &Arc<ResidentWorker>) {
        let root_session_file = resident
            .descriptor
            .lock()
            .await
            .session_file
            .clone()
            .unwrap_or_default();
        if root_session_file.is_empty() {
            return;
        }
        let Ok(ledger) = self.rlm_spawn_ledger_for(None).await else {
            return;
        };
        let mut live = self.live_session_files().await;
        live.remove(
            &canonical_session_path(Path::new(&root_session_file))
                .to_string_lossy()
                .to_string(),
        );
        let cancelled =
            cancel_scheduled_jobs_for_tree(&ledger, Path::new(&root_session_file), &live);
        let cancelled = match cancelled {
            Ok(count) => count,
            Err(error) => {
                self.log_line(&format!("owned stop: cron cancel failed: {error}"));
                return;
            }
        };
        if cancelled > 0 {
            self.log_line(&format!(
                "owned stop: cancelled {cancelled} scheduled job(s) of {root_session_file}"
            ));
        }
    }
}
