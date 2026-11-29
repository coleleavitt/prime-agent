//! `bash.run`'s follow window and its cancellation: the run follows the job
//! it just started for a short window, so a quick command answers with its
//! whole life (result and reap) in the one request, and a cancel arriving
//! meanwhile (the kernel was interrupted while it waited) kills the job the
//! way a cancelled one-shot `await bash(...)` does.

use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use crate::platform::Signal;
use crate::runner::{Job, JobEvent};

/// A cancelled run's teardown, as the kernel's cancelled one-shot await:
/// SIGTERM, SIGKILL after this grace, then this long for a confirmed group
/// exit.
const CANCEL_TERM_GRACE: Duration = Duration::from_millis(500);
const CANCEL_KILL_WAIT: Duration = Duration::from_secs(2);
/// After a confirmed group exit, how long the run waits for the job's reaped
/// event (the reap follows the leader's exit at once).
const CANCEL_SETTLE: Duration = Duration::from_secs(2);

/// Ends a `bash.run` early from another thread (the host's `host_cancel`,
/// the sidecar's cancel frame). Cancelling before the job starts keeps it
/// from starting; cancelling after kills it, and the run answers once its
/// process group is gone.
#[derive(Debug, Clone, Default)]
pub struct RunCancel(Arc<Mutex<CancelState>>);

#[derive(Debug, Default)]
enum CancelState {
    /// No job yet, not cancelled.
    #[default]
    Waiting,
    /// The run is following this job.
    Following(Arc<Job>),
    Cancelled,
}

impl RunCancel {
    fn lock(&self) -> MutexGuard<'_, CancelState> {
        self.0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Cancel the run: SIGTERM its job now (SIGKILL after the grace), or keep
    /// it from starting. Idempotent.
    pub fn cancel(&self) {
        let previous = std::mem::replace(&mut *self.lock(), CancelState::Cancelled);
        if let CancelState::Following(job) = previous {
            job.kill(Signal::TERM, CANCEL_TERM_GRACE);
        }
    }

    pub(crate) fn is_cancelled(&self) -> bool {
        matches!(*self.lock(), CancelState::Cancelled)
    }

    /// Hand the started job to the canceller. False when the run was already
    /// cancelled (the job is signalled here then).
    fn attach(&self, job: &Arc<Job>) -> bool {
        let mut state = self.lock();
        if matches!(*state, CancelState::Cancelled) {
            drop(state);
            job.kill(Signal::TERM, CANCEL_TERM_GRACE);
            return false;
        }
        *state = CancelState::Following(Arc::clone(job));
        true
    }
}

/// What the window saw.
#[derive(Debug)]
pub(crate) struct Followed {
    pub events: Vec<JobEvent>,
    /// The `bash.follow` cursor after `events`.
    pub cursor: usize,
    /// The reaped event is among `events`: nothing more will happen.
    pub done: bool,
    pub cancelled: bool,
}

/// Follow `job` until it is reaped or `window` passes, whichever is first;
/// a cancel ends the window, confirms the group's death and collects the
/// events up to the reap (bounded).
pub(crate) fn follow_window(job: &Arc<Job>, window: Duration, cancel: &RunCancel) -> Followed {
    let mut followed = Followed {
        events: Vec::new(),
        cursor: 0,
        done: false,
        cancelled: !cancel.attach(job),
    };
    let deadline = Instant::now() + window;
    while !followed.cancelled && !followed.done {
        let remaining = deadline.saturating_duration_since(Instant::now());
        collect(job, &mut followed, remaining);
        followed.cancelled = cancel.is_cancelled();
        if remaining.is_zero() {
            break;
        }
    }
    if followed.cancelled {
        job.confirm_group_exit(CANCEL_TERM_GRACE, CANCEL_KILL_WAIT);
        let settle = Instant::now() + CANCEL_SETTLE;
        while !followed.done {
            let remaining = settle.saturating_duration_since(Instant::now());
            collect(job, &mut followed, remaining);
            if remaining.is_zero() {
                break;
            }
        }
    }
    followed
}

fn collect(job: &Job, followed: &mut Followed, wait: Duration) {
    let (events, cursor, done) = job.follow(followed.cursor, wait);
    followed.events.extend(events);
    followed.cursor = cursor;
    followed.done = done;
}
