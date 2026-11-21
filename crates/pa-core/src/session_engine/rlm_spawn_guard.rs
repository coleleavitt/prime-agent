//! The spawn guard rails every `rlm.spawn` admission passes (Claude Code's
//! concurrency cap and shared-checkout note, docs/claude-code-delegation.md
//! section 1.5 and 4): at most [`DEFAULT_MAX_CONCURRENT_SUBAGENTS`] live
//! children per session, refused with a "do not retry" message, and a note
//! when a write-capable child joins another one in the same working
//! directory without worktree isolation.
//!
//! The guard counts the host's own roster (`list_subagents`, status
//! `running`) plus the admissions in flight, so every child host behaves
//! the same. Orchestrator spawns that pick their child id (a workflow's
//! journal, a factory run) bring their own concurrency bound and adoption
//! rules, so the cap does not refuse them; they still count.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, PoisonError};

/// Claude Code's default concurrent-subagent cap.
pub const DEFAULT_MAX_CONCURRENT_SUBAGENTS: u64 = 20;

/// The setting that raises or lowers the cap.
pub const MAX_CONCURRENT_SUBAGENTS_SETTING: &str = "rlmMaxConcurrentSubagents";

/// The environment overrides, in precedence order (prime-agent's, then
/// Claude Code's).
pub const MAX_CONCURRENT_SUBAGENTS_ENV: [&str; 2] = [
    "PRIME_AGENT_MAX_CONCURRENT_SUBAGENTS",
    "CLAUDE_CODE_MAX_CONCURRENT_SUBAGENTS",
];

/// The note a write-capable child gets, and its parent, when another
/// write-capable child already runs in the same working directory without
/// isolation (Claude Code's `p4a`).
pub const SHARED_CHECKOUT_WARNING: &str = "Note: another write-capable agent is already \
    running in this same working directory, and parallel agents sharing a checkout can \
    overwrite each other's work. For parallel code-writing agents, spawn each with \
    isolation=\"worktree\".";

/// The line prepended to the child's task when it shares a checkout.
const SHARED_CHECKOUT_CHILD_NOTE: &str = "Note: another agent that can write files is \
    already running in this working directory. Keep your changes to what your task needs, \
    and re-read a file before you edit it: the other agent may have changed it.";

/// The cap for a session: an environment override, else the setting, else
/// the default. A value below 1 is ignored.
#[must_use]
pub fn max_concurrent_subagents(cwd: &Path, agent_dir: &Path) -> u64 {
    let from_env = MAX_CONCURRENT_SUBAGENTS_ENV.iter().find_map(|key| {
        std::env::var(key)
            .ok()
            .and_then(|value| value.trim().parse::<u64>().ok())
            .filter(|cap| *cap >= 1)
    });
    from_env
        .or_else(|| {
            crate::settings::SettingsManager::create(cwd, agent_dir)
                .settings()
                .extra
                .get(MAX_CONCURRENT_SUBAGENTS_SETTING)
                .and_then(serde_json::Value::as_u64)
                .filter(|cap| *cap >= 1)
        })
        .unwrap_or(DEFAULT_MAX_CONCURRENT_SUBAGENTS)
}

/// The refusal at the cap (Claude Code's text, with prime-agent's way to
/// wait).
#[must_use]
pub fn concurrent_limit_error(cap: u64) -> anyhow::Error {
    anyhow::anyhow!(
        "Concurrent subagent limit reached: this session can run {cap} subagents at once. Do not \
         retry; wait for a running subagent to finish (its <task-notification> arrives on its \
         own), or delete one you no longer need with rlm.delete_subagent."
    )
}

/// The child's task with the shared-checkout note before it.
#[must_use]
pub fn with_shared_checkout_note(prompt: &str) -> String {
    format!("{SHARED_CHECKOUT_CHILD_NOTE}\n\n{prompt}")
}

/// One session's admission state: the admissions in flight and the
/// unisolated write-capable children by working directory.
#[derive(Debug, Default)]
pub struct SpawnGuard {
    admitting: AtomicU64,
    writers: Mutex<HashMap<String, PathBuf>>,
}

/// One admission's slot: held until the host answered the spawn.
#[derive(Debug)]
pub struct AdmissionSlot<'a> {
    guard: &'a SpawnGuard,
}

impl Drop for AdmissionSlot<'_> {
    fn drop(&mut self) {
        self.guard.admitting.fetch_sub(1, Ordering::SeqCst);
    }
}

impl SpawnGuard {
    /// Take an admission slot, or refuse when `running` children plus the
    /// admissions in flight reach `cap`. An `exempt` spawn (an
    /// orchestrator's) always gets one.
    ///
    /// # Errors
    ///
    /// [`concurrent_limit_error`] at the cap.
    pub fn admit(
        &self,
        running: usize,
        cap: u64,
        exempt: bool,
    ) -> anyhow::Result<AdmissionSlot<'_>> {
        let in_flight = self.admitting.fetch_add(1, Ordering::SeqCst);
        let slot = AdmissionSlot { guard: self };
        if !exempt && running as u64 + in_flight >= cap {
            return Err(concurrent_limit_error(cap));
        }
        Ok(slot)
    }

    /// Whether a running, unisolated write-capable child already works in
    /// `cwd`.
    #[must_use]
    pub fn shares_checkout(&self, cwd: &Path, running: &HashSet<String>) -> bool {
        let writers = self.writers.lock().unwrap_or_else(PoisonError::into_inner);
        writers
            .iter()
            .any(|(child_id, dir)| running.contains(child_id) && same_dir(dir, cwd))
    }

    /// Record an admitted unisolated write-capable child.
    pub fn record_writer(&self, child_id: &str, cwd: &Path) {
        self.writers
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(child_id.to_string(), cwd.to_path_buf());
    }
}

fn same_dir(left: &Path, right: &Path) -> bool {
    left == right
        || std::fs::canonicalize(left)
            .ok()
            .zip(std::fs::canonicalize(right).ok())
            .is_some_and(|(left, right)| left == right)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_cap_counts_running_children_and_admissions_in_flight() {
        let guard = SpawnGuard::default();
        let first = guard.admit(18, 20, false).unwrap();
        // 18 running + 1 in flight: the 20th slot is still free.
        let second = guard.admit(18, 20, false).unwrap();
        let refused = guard.admit(18, 20, false).unwrap_err();
        assert!(
            refused
                .to_string()
                .starts_with("Concurrent subagent limit reached: this session can run 20 subagents at once. Do not retry;"),
            "{refused:#}"
        );
        // An orchestrator's spawn is never refused, and a released slot
        // frees its place.
        assert!(guard.admit(30, 20, true).is_ok());
        drop((first, second));
        assert!(guard.admit(19, 20, false).is_ok());
    }

    #[test]
    fn the_setting_sets_the_cap() {
        let dir = tempfile::tempdir().unwrap();
        let agent_dir = dir.path().join("agent");
        std::fs::create_dir_all(&agent_dir).unwrap();
        assert_eq!(max_concurrent_subagents(dir.path(), &agent_dir), 20);
        std::fs::write(
            agent_dir.join("settings.json"),
            r#"{"rlmMaxConcurrentSubagents": 3}"#,
        )
        .unwrap();
        assert_eq!(max_concurrent_subagents(dir.path(), &agent_dir), 3);
    }

    #[test]
    fn a_writer_shares_a_checkout_only_while_it_runs() {
        let dir = tempfile::tempdir().unwrap();
        let guard = SpawnGuard::default();
        guard.record_writer("sub-1", dir.path());
        let running: HashSet<String> = ["sub-1".to_string()].into();
        assert!(guard.shares_checkout(dir.path(), &running));
        assert!(!guard.shares_checkout(dir.path(), &HashSet::new()));
        assert!(!guard.shares_checkout(&dir.path().join("other"), &running));
    }
}
