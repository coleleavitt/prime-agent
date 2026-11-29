//! Captured corrections queued for the next refinement: explicit refiner
//! input beside the transcript.
//!
//! A feature that recognizes a correction (pa-retrieval's correction tap: the
//! user saying the agent got something wrong) queues it with
//! [`enqueue_corrections`]: what the agent ran, what was said, and what ran
//! next. The next refinement that plans in the same workspace receives the
//! pending items (at most [`MAX_PER_RUN`], [`pending_corrections`]) as a
//! `<captured_corrections>` prompt section ([`prompt_section`]), so a
//! mechanical correction can become a `rule` edit and a judgment call a
//! memory even when the correction scrolled out of the refiner's
//! conversation window. Once a plan was made from them they are removed
//! ([`consume_corrections`]); a failed plan leaves them queued.
//!
//! Queuing never starts a refinement: the items wait for the next scheduled
//! or requested one. The queue lives in the global harness directory
//! (`correction_queue.jsonl`, one item per line) and holds at most
//! [`MAX_QUEUED`] items, the oldest dropped first. Writers take the file's
//! harness lock ([`super::lock`]). With nothing queued (the native product
//! queues nothing) a refinement's prompt is unchanged.

use std::fmt::Write as _;
use std::io;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use super::lock::{HARNESS_STATE_LOCK, lock_harness_state_file};

/// The queue file, in the global harness directory.
pub const CORRECTION_QUEUE_FILE: &str = "correction_queue.jsonl";

/// Items the queue keeps; older ones are dropped first.
pub const MAX_QUEUED: usize = 50;

/// Items one refinement receives.
pub const MAX_PER_RUN: usize = 5;

/// Characters kept of each text field.
pub const FIELD_CHARS: usize = 1500;

/// One captured correction.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct QueuedCorrection {
    /// Stable per correction (the producer's choice, e.g.
    /// `<session id>@<timestamp>`); a queued id is not queued twice.
    pub id: String,
    /// Who corrected: `user` (the user said so) or `self` (the agent's own
    /// fix after a failure).
    pub source: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    /// The workspace the correction happened in; `None` matches any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cwd: Option<String>,
    /// When it happened (the transcript row's timestamp).
    #[serde(default)]
    pub at: String,
    /// What the agent ran that was corrected (a cell's code, a command).
    pub corrected: String,
    /// What was said (the user's message).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub said: Option<String>,
    /// What the agent ran next.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fix: Option<String>,
}

/// The queue file of `harness_dir`.
#[must_use]
pub fn queue_path(harness_dir: &Path) -> PathBuf {
    harness_dir.join(CORRECTION_QUEUE_FILE)
}

/// `text` cut to [`FIELD_CHARS`] characters, saying how many it dropped.
fn clip(text: &str) -> String {
    let total = text.chars().count();
    if total <= FIELD_CHARS {
        return text.to_string();
    }
    let mut clipped: String = text.chars().take(FIELD_CHARS).collect();
    let _ = write!(clipped, "\n...[{} more characters]", total - FIELD_CHARS);
    clipped
}

fn read_queue(path: &Path) -> Vec<QueuedCorrection> {
    let Ok(text) = std::fs::read_to_string(path) else {
        return Vec::new();
    };
    text.lines()
        .filter(|line| !line.trim().is_empty())
        .filter_map(|line| serde_json::from_str(line).ok())
        .collect()
}

fn write_queue(path: &Path, items: &[QueuedCorrection]) -> io::Result<()> {
    let mut body = String::new();
    for item in items {
        body.push_str(&serde_json::to_string(item).map_err(io::Error::other)?);
        body.push('\n');
    }
    let tmp = path.with_extension("jsonl.tmp");
    std::fs::write(&tmp, body)?;
    std::fs::rename(&tmp, path)
}

/// Queue `items` (their text fields clipped) for the next refinement; an id
/// already queued is skipped. Returns how many were added. Blocking.
///
/// # Errors
///
/// The lock or I/O error that kept the queue from being written.
pub fn enqueue_corrections(harness_dir: &Path, items: &[QueuedCorrection]) -> io::Result<usize> {
    if items.is_empty() {
        return Ok(0);
    }
    let path = queue_path(harness_dir);
    let _lock = lock_harness_state_file(&path, HARNESS_STATE_LOCK)?;
    let mut queue = read_queue(&path);
    let mut added = 0;
    for item in items {
        if queue.iter().any(|known| known.id == item.id) {
            continue;
        }
        queue.push(QueuedCorrection {
            corrected: clip(&item.corrected),
            said: item.said.as_deref().map(clip),
            fix: item.fix.as_deref().map(clip),
            ..item.clone()
        });
        added += 1;
    }
    if added == 0 {
        return Ok(0);
    }
    let excess = queue.len().saturating_sub(MAX_QUEUED);
    queue.drain(..excess);
    write_queue(&path, &queue)?;
    Ok(added)
}

/// The newest `max` queued items for a refinement in `cwd`, oldest first:
/// items of another workspace stay queued for a refinement there. Blocking.
#[must_use]
pub fn pending_corrections(harness_dir: &Path, cwd: &Path, max: usize) -> Vec<QueuedCorrection> {
    let matching: Vec<QueuedCorrection> = read_queue(&queue_path(harness_dir))
        .into_iter()
        .filter(|item| {
            item.cwd
                .as_deref()
                .is_none_or(|item_cwd| pa_types::platform::same_directory(Path::new(item_cwd), cwd))
        })
        .collect();
    let skip = matching.len().saturating_sub(max);
    matching.into_iter().skip(skip).collect()
}

/// Remove the items `ids` from the queue (a refinement planned with them).
/// Blocking.
///
/// # Errors
///
/// The lock or I/O error that kept the queue from being rewritten.
pub fn consume_corrections(harness_dir: &Path, ids: &[String]) -> io::Result<()> {
    if ids.is_empty() {
        return Ok(());
    }
    let path = queue_path(harness_dir);
    let _lock = lock_harness_state_file(&path, HARNESS_STATE_LOCK)?;
    let queue = read_queue(&path);
    let before = queue.len();
    let kept: Vec<QueuedCorrection> = queue
        .into_iter()
        .filter(|item| !ids.contains(&item.id))
        .collect();
    if kept.len() == before {
        return Ok(());
    }
    write_queue(&path, &kept)
}

/// The refiner prompt section for `items`; `None` when there are none.
#[must_use]
pub fn prompt_section(items: &[QueuedCorrection]) -> Option<String> {
    if items.is_empty() {
        return None;
    }
    let mut text = String::from(
        "<captured_corrections>\nThese corrections were captured since the last refinement (some may be outside the \
         conversation above). Each shows what the agent ran, what was said, and what the agent ran next. For a \
         MECHANICAL correction (a code pattern, a command or cell shape a matcher can recognize) propose a `rule` \
         edit when that kind is listed under extension_kinds, with `bad` examples from the corrected action and \
         `good` ones from the fix; a judgment call (taste, priorities, when to ask) is a memory; a one-off slip \
         needs no edit.\n",
    );
    for item in items {
        let _ = writeln!(
            text,
            "<correction source=\"{}\" at=\"{}\">",
            item.source, item.at
        );
        let _ = writeln!(text, "<corrected>\n{}\n</corrected>", item.corrected.trim());
        if let Some(said) = &item.said {
            let _ = writeln!(text, "<said>\n{}\n</said>", said.trim());
        }
        if let Some(fix) = &item.fix {
            let _ = writeln!(text, "<fix>\n{}\n</fix>", fix.trim());
        }
        text.push_str("</correction>\n");
    }
    text.push_str("</captured_corrections>");
    Some(text)
}
