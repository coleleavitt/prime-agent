//! The memory feature: when built in, the personal memory tree
//! (`rlm.memory.*`) lives in the agent dir's `memory/memory.db` instead of
//! `memory/personal/`. The files there are imported once and left in place.
//! The native file-backed handlers stay in place when the database cannot be
//! opened or imported.

use std::path::Path;
use std::sync::Arc;

use pa_core::features::{SessionFeature, SessionFeatureContext};
use pa_core::kernel::shared::HostRequestHandlers;

use crate::MemoryDb;

/// The personal memory tree as a session feature (installed by the
/// composition root). It holds no state: each session opens the shared
/// database for its agent dir.
#[derive(Debug, Default)]
pub struct MemoryFeature;

impl MemoryFeature {
    #[must_use]
    pub fn new() -> Self {
        Self
    }
}

impl SessionFeature for MemoryFeature {
    fn name(&self) -> &'static str {
        "memory"
    }

    fn register_host_handlers(
        &self,
        context: &SessionFeatureContext,
        handlers: &mut HostRequestHandlers,
    ) {
        match open_personal(&context.agent_dir) {
            Ok(db) => crate::host::register_host_handlers(handlers, db),
            Err(error) => {
                tracing::warn!(
                    target: "pa_memory",
                    %error,
                    "memory database unavailable; rlm.memory keeps the file-backed tree"
                );
            }
        }
    }
}

/// Open the agent dir's database and import its personal files (once).
fn open_personal(agent_dir: &Path) -> anyhow::Result<Arc<MemoryDb>> {
    let db = MemoryDb::open(agent_dir)?;
    let imported = db.import_personal_files(&pa_core::memory::personal_dir(agent_dir))?;
    if imported > 0 {
        tracing::info!(target: "pa_memory", imported, "personal memory files imported");
    }
    Ok(db)
}
