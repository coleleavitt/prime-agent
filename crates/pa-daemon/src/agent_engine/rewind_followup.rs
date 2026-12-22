//! The engine side of a conversation rewind, after the branch moved: count
//! what the harness step did and tell the model what the rewound kernel
//! cells left behind. (The branch rebuild already re-armed the digest, so
//! the next turn carries one that matches the rolled-back harness.)

use pa_core::session_engine::refine::HarnessRewind;
use pa_core::session_engine::rewound_kernel;
use pa_core::session_engine::telemetry::SessionAdoption;
use pa_types::session::{CustomMessageEntry, EntryBase, FileEntry};
use pa_types::sync::MutexExt;

use super::AgentSessionEngine;

impl AgentSessionEngine {
    /// Follow a rewind whose conversation moved off `abandoned` (the old
    /// leaf back to the rewound prompt) and whose harness step did
    /// `harness`. Returns the hidden kernel-state row the engine appended,
    /// for the worker to persist; `None` when no kernel cell was rewound.
    pub async fn after_rewind(
        &self,
        abandoned: &[FileEntry],
        harness: &HarnessRewind,
    ) -> Option<FileEntry> {
        if let Some(telemetry) = self.session_telemetry.lock_or_recover().clone() {
            for _ in &harness.rolled_back {
                telemetry.note_adoption(SessionAdoption::RewindRefinementRolledBack);
            }
            for _ in &harness.kept {
                telemetry.note_adoption(SessionAdoption::RewindRefinementKept);
            }
        }
        if let Some(engine) = self.session.lock().await.clone() {
            return engine.disclose_rewound_kernel_state(abandoned).await;
        }
        // Not built yet (a resumed session's first command): the kernel will
        // revive its snapshot, rewound names included, so the row is said
        // without a live listing and joins the parked branch the build adopts.
        let rewound = rewound_kernel::rewound_cells(abandoned);
        if rewound.cells == 0 {
            return None;
        }
        let row = rewound_kernel::notice_message(rewound_kernel::notice_content(&rewound, None));
        let mut parked = self
            .pending_branch
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let entry = FileEntry::CustomMessage {
            payload: CustomMessageEntry {
                custom_type: row.custom_type,
                content: row.content,
                details: row.details,
                display: row.display,
                rest: row.rest,
            },
            base: EntryBase {
                id: Some(uuid::Uuid::new_v4().to_string()),
                parent_id: parked
                    .as_ref()
                    .and_then(|branch| branch.last())
                    .and_then(FileEntry::id)
                    .map(str::to_string),
                timestamp: Some(pa_core::session::manager::format_iso_now()),
                rest: serde_json::Map::default(),
            },
        };
        if let Some(branch) = parked.as_mut() {
            branch.push(entry.clone());
        }
        Some(entry)
    }
}
