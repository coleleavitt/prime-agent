//! Generic cron job operations: create/list/cancel, session binding and
//! rebinding, run and skip result recording, and due-claim dispatch with
//! result recording and interrupted-dispatch recovery.

use uuid::Uuid;

use super::state::{
    claim_due_in_state,
    compare_optional_iso,
    normalize_optional_label,
    recover_interrupted_in_state,
    resolve_path,
};
use super::{
    AgentCronDispatch,
    AgentCronJobStore,
    CancelJobsFilter,
    CreateAgentCronJobInput,
    DispatchResultOptions,
    RecordRunOptions,
    SessionBinding,
    iso_from_millis,
    now_millis,
};
use crate::cron::{
    AgentCronJob,
    JobStatus,
    ScheduleKind,
    is_due_job,
    next_run_at_for_schedule,
    next_run_at_in_phase,
    parse_agent_cron_schedule,
    parse_iso_millis,
};

impl AgentCronJobStore {
    pub fn list(&self) -> Vec<AgentCronJob> {
        let mut jobs = self.read_jobs();
        jobs.sort_by(|left, right| {
            compare_optional_iso(left.next_run_at.as_deref(), right.next_run_at.as_deref())
        });
        jobs
    }

    /// Create a cron job from the input schedule and prompt.
    ///
    /// # Errors
    ///
    /// Returns an error when the prompt is empty or the schedule text cannot be parsed.
    pub fn create(&self, input: &CreateAgentCronJobInput) -> anyhow::Result<AgentCronJob> {
        let prompt = input.prompt.trim();
        if prompt.is_empty() {
            anyhow::bail!("Cron job prompt cannot be empty");
        }
        let now = input.now.unwrap_or_else(now_millis);
        let parsed = parse_agent_cron_schedule(&input.schedule_text, now)?;
        let now_iso = iso_from_millis(now);
        let job = AgentCronJob {
            id: Uuid::new_v4().to_string(),
            status: JobStatus::Active,
            source: Some(input.source.clone().unwrap_or_else(|| "cron".to_string())),
            runtime_kind: input.runtime_kind.clone(),
            delivery_mode: None,
            active_session_id: input.active_session_id.clone(),
            session_id: input.session_id.clone(),
            session_file: input.session_file.clone(),
            cwd: input.cwd.clone(),
            label: normalize_optional_label(input.label.as_deref()),
            prompt: prompt.to_string(),
            schedule: parsed.0,
            created_at: now_iso.clone(),
            updated_at: now_iso,
            next_run_at: Some(iso_from_millis(parsed.1)),
            last_run_at: None,
            last_skipped_at: None,
            last_error: None,
            run_count: 0,
        };
        let mut jobs = self.read_jobs();
        jobs.push(job.clone());
        self.write_jobs(&jobs)?;
        Ok(job)
    }

    /// Bind jobs stored for a session file to a live session id on restore, or
    /// move a live session's jobs to a new file when it switches.
    ///
    /// # Errors
    ///
    /// Returns an error when the state lock or write fails.
    pub fn rebind_session_jobs(&self, input: &SessionBinding) -> anyhow::Result<Vec<AgentCronJob>> {
        let target_session_file = resolve_path(&input.session_file);
        let mut rebound_jobs = Vec::new();
        let jobs: Vec<AgentCronJob> = self
            .read_jobs()
            .into_iter()
            .map(|job| {
                if job.active_session_id != input.active_session_id
                    && resolve_path(&job.session_file) != target_session_file
                {
                    return job;
                }
                if job.active_session_id == input.active_session_id
                    && job.session_id == input.session_id
                    && resolve_path(&job.session_file) == target_session_file
                    && job.cwd == input.cwd
                {
                    return job;
                }
                let rebound = AgentCronJob {
                    active_session_id: input.active_session_id.clone(),
                    session_id: input.session_id.clone(),
                    session_file: input.session_file.clone(),
                    cwd: input.cwd.clone(),
                    ..job
                };
                rebound_jobs.push(rebound.clone());
                rebound
            })
            .collect();
        if !rebound_jobs.is_empty() {
            self.write_jobs(&jobs)?;
        }
        Ok(rebound_jobs)
    }
    /// # Errors
    ///
    /// Returns an error when the state lock or write fails.
    pub fn cancel_jobs_for_session(
        &self,
        input: &CancelJobsFilter,
        now: u64,
    ) -> anyhow::Result<Vec<AgentCronJob>> {
        let now_iso = iso_from_millis(now);
        let target_session_file = input.session_file.as_ref().map(|file| resolve_path(file));
        let mut cancelled = Vec::new();
        let jobs: Vec<AgentCronJob> = self
            .read_jobs()
            .into_iter()
            .map(|job| {
                let matches = input
                    .active_session_id
                    .as_ref()
                    .is_some_and(|id| *id == job.active_session_id)
                    || input
                        .session_id
                        .as_ref()
                        .is_some_and(|id| *id == job.session_id)
                    || target_session_file
                        .as_ref()
                        .is_some_and(|file| resolve_path(&job.session_file) == *file);
                if !matches || !matches!(job.status, JobStatus::Active | JobStatus::Paused) {
                    return job;
                }
                let cancelled_job = AgentCronJob {
                    status: JobStatus::Cancelled,
                    next_run_at: None,
                    updated_at: now_iso.clone(),
                    ..job
                };
                cancelled.push(cancelled_job.clone());
                cancelled_job
            })
            .collect();
        if !cancelled.is_empty() {
            self.write_jobs(&jobs)?;
        }
        Ok(cancelled)
    }
    /// # Errors
    ///
    /// Returns an error when the state lock or write fails.
    pub fn cancel(&self, id: &str, now: u64) -> anyhow::Result<Option<AgentCronJob>> {
        let now_iso = iso_from_millis(now);
        let mut cancelled = None;
        let jobs: Vec<AgentCronJob> = self
            .read_jobs()
            .into_iter()
            .map(|job| {
                if job.id != id || job.status == JobStatus::Cancelled {
                    return job;
                }
                let cancelled_job = AgentCronJob {
                    status: JobStatus::Cancelled,
                    next_run_at: None,
                    updated_at: now_iso.clone(),
                    ..job
                };
                cancelled = Some(cancelled_job.clone());
                cancelled_job
            })
            .collect();
        if cancelled.is_some() {
            self.write_jobs(&jobs)?;
        }
        Ok(cancelled)
    }

    /// Record one run: bump counters, roll `nextRunAt`, complete one-shots.
    ///
    /// # Errors
    ///
    /// The current implementation never returns `Err`.
    pub fn record_run_result(
        &self,
        id: &str,
        result: &RecordRunOptions,
    ) -> anyhow::Result<Option<AgentCronJob>> {
        let now = result.now.unwrap_or_else(now_millis);
        let now_iso = iso_from_millis(now);
        let mut updated = None;
        let jobs: Vec<AgentCronJob> = self
            .read_jobs()
            .into_iter()
            .map(|mut job| {
                if job.id != id {
                    return job;
                }
                if job.status != JobStatus::Active {
                    updated = Some(job.clone());
                    return job;
                }
                let next_run_at = match job.schedule.kind {
                    ScheduleKind::Cron => next_run_at_for_schedule(&job.schedule, now + 1)
                        .ok()
                        .flatten()
                        .map(iso_from_millis),
                    ScheduleKind::Interval => next_run_at_for_schedule(&job.schedule, now)
                        .ok()
                        .flatten()
                        .map(iso_from_millis),
                    ScheduleKind::Once => None,
                };
                job.status = if job.schedule.kind == ScheduleKind::Once {
                    JobStatus::Completed
                } else {
                    JobStatus::Active
                };
                job.next_run_at = next_run_at;
                job.last_run_at = Some(now_iso.clone());
                job.last_error.clone_from(&result.error);
                job.run_count += 1;
                job.updated_at.clone_from(&now_iso);
                updated = Some(job.clone());
                job
            })
            .collect();
        if updated.is_some() {
            self.write_jobs(&jobs)?;
        }
        Ok(updated)
    }

    /// Record a skipped run: roll `nextRunAt`, stamp `lastSkippedAt`.
    ///
    /// # Errors
    ///
    /// Returns an error when the state lock or write fails.
    pub fn record_skip_result(&self, id: &str, now: u64) -> anyhow::Result<Option<AgentCronJob>> {
        let now_iso = iso_from_millis(now);
        let mut updated = None;
        let jobs: Vec<AgentCronJob> = self
            .read_jobs()
            .into_iter()
            .map(|mut job| {
                if job.id != id {
                    return job;
                }
                if job.status != JobStatus::Active {
                    updated = Some(job.clone());
                    return job;
                }
                job.next_run_at = next_run_at_for_schedule(&job.schedule, now)
                    .ok()
                    .flatten()
                    .map(iso_from_millis);
                job.last_skipped_at = Some(now_iso.clone());
                job.updated_at.clone_from(&now_iso);
                updated = Some(job.clone());
                job
            })
            .collect();
        if updated.is_some() {
            self.write_jobs(&jobs)?;
        }
        Ok(updated)
    }

    /// Push a job's next run later, never earlier (the scheduler's consecutive-failure backoff); an
    /// already-later `nextRunAt` wins.
    ///
    /// Runs under the store's state locks: a cancel landing between the failure and this
    /// defer must stay cancelled, so the status check and the write are one atomic
    /// state mutation.
    ///
    /// # Errors
    ///
    /// Returns an error when the state lock or write fails.
    pub fn defer_next_run(&self, id: &str, until_ms: u64) -> anyhow::Result<Option<AgentCronJob>> {
        let until_iso = iso_from_millis(until_ms);
        let mut updated = None;
        self.mutate_states(|state| {
            state.jobs = state
                .jobs
                .clone()
                .into_iter()
                .map(|mut job| {
                    if job.id != id || job.status != JobStatus::Active {
                        return job;
                    }
                    if let Some(current) = job.next_run_at.as_deref().and_then(parse_iso_millis)
                        && current >= until_ms
                    {
                        return job;
                    }
                    job.next_run_at = Some(until_iso.clone());
                    job.updated_at = iso_from_millis(now_millis());
                    updated = Some(job.clone());
                    job
                })
                .collect();
            Vec::new()
        })?;
        Ok(updated)
    }

    pub fn due(&self, now: u64) -> Vec<AgentCronJob> {
        self.read_jobs()
            .into_iter()
            .filter(|job| is_due_job(job, now))
            .collect()
    }

    /// Atomically claim due jobs: advance their schedule and record dispatches.
    ///
    /// # Errors
    ///
    /// Returns an error when the state lock or write fails.
    pub fn claim_due(
        &self,
        due_at: u64,
        claimed_at: u64,
    ) -> anyhow::Result<Vec<AgentCronDispatch>> {
        self.mutate_states(|state| claim_due_in_state(state, due_at, claimed_at))
    }

    pub fn get_claimed_job(&self, id: &str) -> Option<AgentCronJob> {
        for state in self.read_states() {
            if !state
                .dispatches
                .iter()
                .any(|dispatch| dispatch.job_id == id)
            {
                continue;
            }
            return state
                .jobs
                .into_iter()
                .find(|job| job.id == id && job.status == JobStatus::Active);
        }
        None
    }

    /// Record the outcome of a claimed dispatch: release the claim, roll the job's next run, and
    /// complete one-shots. Returns the updated job.
    ///
    /// # Errors
    ///
    /// Returns an error when the state lock or write fails.
    pub fn record_dispatch_result(
        &self,
        dispatch_id: &str,
        result: &DispatchResultOptions,
    ) -> anyhow::Result<Option<AgentCronJob>> {
        let now = result.now.unwrap_or_else(now_millis);
        let now_iso = iso_from_millis(now);
        let mut updated = None;
        self.mutate_states(|state| {
            let Some(dispatch) = state
                .dispatches
                .iter()
                .find(|candidate| candidate.id == dispatch_id)
                .cloned()
            else {
                return Vec::new();
            };
            state
                .dispatches
                .retain(|candidate| candidate.id != dispatch_id);
            state.jobs = state
                .jobs
                .clone()
                .into_iter()
                .map(|mut job| {
                    if job.id != dispatch.job_id || job.status != JobStatus::Active {
                        return job;
                    }
                    if result.outcome == "skipped" && result.error.is_none() {
                        job.status = if job.schedule.kind == ScheduleKind::Once {
                            JobStatus::Completed
                        } else {
                            job.status
                        };
                        // The claim already armed the next beat on the
                        // schedule's phase; a skip keeps that phase (upstream
                        // #890) instead of measuring a new interval from now.
                        let next = match job.next_run_at.as_deref().and_then(parse_iso_millis) {
                            Some(anchor) => next_run_at_in_phase(&job.schedule, anchor, now),
                            None => next_run_at_for_schedule(&job.schedule, now),
                        };
                        job.next_run_at = next.ok().flatten().map(iso_from_millis);
                        job.last_skipped_at = Some(now_iso.clone());
                        job.updated_at.clone_from(&now_iso);
                    } else {
                        job.status = if job.schedule.kind == ScheduleKind::Once {
                            JobStatus::Completed
                        } else {
                            job.status
                        };
                        job.last_run_at = Some(now_iso.clone());
                        job.last_error.clone_from(&result.error);
                        job.run_count += 1;
                        job.updated_at.clone_from(&now_iso);
                    }
                    updated = Some(job.clone());
                    job
                })
                .collect();
            Vec::new()
        })?;
        Ok(updated)
    }

    /// # Errors
    ///
    /// Returns an error when the state lock or write fails.
    pub fn recover_interrupted_dispatches(&self, now: u64) -> anyhow::Result<Vec<AgentCronJob>> {
        let mut recovered = Vec::new();
        self.mutate_states(|state| {
            recover_interrupted_in_state(state, now, &mut recovered, None);
            Vec::new()
        })?;
        Ok(recovered)
    }

    /// # Errors
    ///
    /// Returns an error when the state lock or write fails.
    pub fn recover_interrupted_dispatches_by_id(
        &self,
        dispatch_ids: &[String],
        now: u64,
    ) -> anyhow::Result<Vec<AgentCronJob>> {
        let mut recovered = Vec::new();
        let dispatch_ids: std::collections::HashSet<String> =
            dispatch_ids.iter().cloned().collect();
        self.mutate_states(|state| {
            recover_interrupted_in_state(state, now, &mut recovered, Some(&dispatch_ids));
            Vec::new()
        })?;
        Ok(recovered)
    }

    pub fn get_due_job(&self, id: &str, now: u64) -> Option<AgentCronJob> {
        self.read_jobs()
            .into_iter()
            .find(|job| job.id == id && is_due_job(job, now))
    }

    pub fn next_active_run_at(&self) -> Option<u64> {
        self.read_jobs()
            .iter()
            .filter(|job| job.status == JobStatus::Active)
            .filter_map(|job| job.next_run_at.as_deref().and_then(parse_iso_millis))
            .min()
    }
}
