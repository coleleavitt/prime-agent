//! One-off compaction of the refinement histories written before a row kept
//! the RAVO state by reference (`pa_ravo::compact_ravo_report_record`): each
//! row's `ravo` report drops the authorization's embedded `nextState` (every
//! champion's artifact) for a `nextStateRef`, and the certificate's dormant
//! failure opponents for a count. Rows without a full report stay byte for
//! byte; the retrieval taps' cursors move to the same row in the rewritten
//! files (`pa_core::refinement::history_log::rewrite_history`).
//!
//! It rewrites `local_refinement_history.jsonl` (and its rotated `.1`) and
//! `refinement_history.jsonl` in the given harness directory. Without
//! `--write` it only reports the sizes. Stop every session first
//! (`prime-agent shutdown`): the taps move their cursors without the lock.
//!
//! ```text
//! cargo run -p pa-ravo --example compact_refinement_history -- ~/.prime/agent/harness
//! cargo run -p pa-ravo --example compact_refinement_history -- ~/.prime/agent/harness --write
//! ```

use std::path::PathBuf;

use pa_core::refinement::history_log::rewrite_history;
use pa_core::refinement::{LOCAL_REFINEMENT_HISTORY_FILE_NAME, REFINEMENT_HISTORY_FILE_NAME};
use pa_ravo::compact_ravo_report_record;

/// The retrieval taps' byte cursors over each history (`pa-retrieval`'s
/// `feedback_tap` and `tick`).
const LOCAL_CURSORS: [&str; 2] = [
    "feedback_tap_local.cursor",
    "retrieval_memory_sync_local.cursor",
];
const GLOBAL_CURSORS: [&str; 2] = ["feedback_tap.cursor", "retrieval_memory_sync.cursor"];

fn main() -> anyhow::Result<()> {
    let mut harness = None;
    let mut write = false;
    for argument in std::env::args().skip(1) {
        match argument.as_str() {
            "--write" => write = true,
            _ if harness.is_none() => harness = Some(PathBuf::from(argument)),
            _ => anyhow::bail!("usage: compact_refinement_history <harness dir> [--write]"),
        }
    }
    let Some(harness) = harness else {
        anyhow::bail!("usage: compact_refinement_history <harness dir> [--write]");
    };
    for (file, cursors) in [
        (LOCAL_REFINEMENT_HISTORY_FILE_NAME, LOCAL_CURSORS),
        (REFINEMENT_HISTORY_FILE_NAME, GLOBAL_CURSORS),
    ] {
        let cursors: Vec<PathBuf> = cursors.iter().map(|name| harness.join(name)).collect();
        let stats = rewrite_history(&harness.join(file), &cursors, write, |row| {
            row.get_mut("ravo").is_some_and(compact_ravo_report_record)
        })?;
        for stats in stats {
            println!(
                "{}: {} rows, {} compacted, {} -> {} bytes{}",
                stats.path.display(),
                stats.rows,
                stats.rows_rewritten,
                stats.bytes_before,
                stats.bytes_after,
                if write { "" } else { " (dry run)" }
            );
        }
    }
    Ok(())
}
