//! The boot adoption pass's unsettled descriptors: a command addressed to one
//! of their sessions waits for its adoption instead of failing as unknown
//! while the pass still relaunches the session's worker.

use std::path::{Path, PathBuf};

use pa_types::sync::MutexExt;

use crate::descriptor::WorkerDescriptor;
use crate::registry::selector_matches;

/// One descriptor the pass has not settled: the identities a selector can
/// name its session by (the registry's resolve rules).
struct PendingAdoption {
    worker_id: String,
    file_stem: String,
}

/// The descriptors the boot adoption pass is still adopting or reviving. A
/// revived worker joins the registry only once its relaunch finished, so a
/// command for its session (a restarted parent probing its children) would
/// otherwise race the relaunch and read the session as gone.
#[derive(Default)]
pub(crate) struct BootAdoptions {
    pending: std::sync::Mutex<Vec<PendingAdoption>>,
    settled: tokio::sync::Notify,
}

impl BootAdoptions {
    /// The pass starts on these descriptors.
    pub(super) fn begin(&self, descriptors: &[(PathBuf, WorkerDescriptor)]) {
        let mut pending = self.pending.lock_or_recover();
        pending.extend(descriptors.iter().map(|(_, descriptor)| {
            PendingAdoption {
                worker_id: descriptor.worker_id.clone(),
                file_stem: descriptor
                    .session_file
                    .as_deref()
                    .and_then(|file| Path::new(file).file_stem())
                    .map(|stem| stem.to_string_lossy().into_owned())
                    .unwrap_or_default(),
            }
        }));
    }

    /// The pass settled one descriptor (adopted, revived, or left down).
    pub(super) fn settle(&self, worker_id: &str) {
        self.pending
            .lock_or_recover()
            .retain(|adoption| adoption.worker_id != worker_id);
        self.settled.notify_waiters();
    }

    fn owns(&self, selector: &str) -> bool {
        self.pending.lock_or_recover().iter().any(|adoption| {
            selector_matches(&adoption.worker_id, selector)
                || selector_matches(&adoption.file_stem, selector)
        })
    }

    /// Wait until no unsettled descriptor names `selector`; a selector the
    /// pass does not own returns at once.
    pub(super) async fn wait_for(&self, selector: &str) {
        loop {
            let settled = self.settled.notified();
            tokio::pin!(settled);
            // Registered before the check: a settle between the check and
            // the await still wakes this waiter.
            settled.as_mut().enable();
            if !self.owns(selector) {
                return;
            }
            settled.await;
        }
    }
}
