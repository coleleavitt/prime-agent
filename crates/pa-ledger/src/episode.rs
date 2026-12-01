//! Error episodes: a failing run of a command kind, followed by a run of
//! the same kind where that failure's key is gone. The edits in between are
//! the fix. One [`EpisodeTracker`] per session joins the two from the
//! finished `bash()` commands and cells it is shown, in order, and records
//! which kinds and keys the session met (the outer loop compares builds by
//! these).

use std::collections::{BTreeMap, HashSet};

use indexmap::IndexMap;
use serde::{Deserialize, Serialize};

use crate::error_key::{KeyedError, clip_chars};

/// A key still failing this many cells after its last failure is dropped
/// unresolved: whatever ended it was not a fix.
const MAX_PENDING_CELLS: u64 = 40;
/// The fix hunks an episode keeps, and their total text.
const MAX_FIX_HUNKS: usize = 4;
const MAX_FIX_CHARS: usize = 1200;
/// The hunks a pending failure collects before the bound applies.
const MAX_COLLECTED_HUNKS: usize = 24;
/// The longest failing command line an episode keeps (characters).
const MAX_COMMAND_CHARS: usize = 300;
/// The keys one session record keeps.
pub const MAX_RECORD_KEYS: usize = 50;
/// The fix hunk path of a fix that was a command, not an edit.
pub const COMMAND_FIX_PATH: &str = "<command>";
/// The fix hunk path of a fix that was a cell's source.
pub const CELL_FIX_PATH: &str = "<cell>";

/// The commit this crate was built from (`build.rs`), when the build saw
/// a git checkout.
const BUILD_COMMIT: Option<&str> = option_env!("PA_LEDGER_BUILD_COMMIT");

/// The prime-agent build that recorded an episode or a session.
#[derive(Debug, Clone, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BuildId {
    pub version: String,
    /// The git commit the binary was built from.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub commit: Option<String>,
}

impl BuildId {
    /// This binary's build.
    #[must_use]
    pub fn current() -> Self {
        Self {
            version: env!("CARGO_PKG_VERSION").to_string(),
            commit: BUILD_COMMIT
                .filter(|commit| !commit.is_empty())
                .map(str::to_string),
        }
    }
}

/// One file's change, as the tool result showed it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FixHunk {
    /// The file, or [`COMMAND_FIX_PATH`] / [`CELL_FIX_PATH`].
    pub path: String,
    pub diff: String,
}

/// A failure and what made it go away.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Episode {
    pub key: String,
    pub kind: String,
    pub excerpt: String,
    #[serde(default)]
    pub fix: Vec<FixHunk>,
    /// Runs that failed with the key before it was gone.
    pub failed_runs: u32,
    pub session: String,
    /// The project (git worktree root, else the working directory).
    pub project: String,
    pub build: BuildId,
    pub at: String,
    /// The `bash()` command line that first failed with the key, clipped;
    /// none for a failure a cell reported. A lesson built from the episode
    /// shows it as the wrong form beside the fix.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub command: Option<String>,
}

/// What one session ran and met: the outer loop's denominator.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionRecord {
    pub session: String,
    pub build: BuildId,
    pub started_at: String,
    pub updated_at: String,
    /// The command kinds it ran.
    #[serde(default)]
    pub kinds: Vec<String>,
    /// Each key it met (at most [`MAX_RECORD_KEYS`]).
    #[serde(default)]
    pub keys: BTreeMap<String, SeenKey>,
}

/// A key one session met: how often, under which kind, and its first
/// excerpt (the evidence an issue shows when no episode fixed it).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SeenKey {
    pub runs: u32,
    pub kind: String,
    pub excerpt: String,
}

/// A failure waiting for its clean run.
#[derive(Debug, Clone)]
struct Pending {
    error: KeyedError,
    failed_runs: u32,
    first_cell: u64,
    last_cell: u64,
    hunks: Vec<FixHunk>,
    command: Option<String>,
}

/// What made a pending failure go away in the current cell.
#[derive(Debug, Clone)]
struct Closing {
    key: String,
    /// The clean command, for a fix that changed no file.
    command: Option<String>,
}

/// One cell as the tracker needs it.
#[derive(Debug, Clone, Default)]
pub struct CellObservation {
    pub code: String,
    /// The edits the cell made (its result's `diffs`).
    pub diffs: Vec<FixHunk>,
    pub errors: Vec<KeyedError>,
    pub kinds: Vec<String>,
}

/// One session's episode bookkeeping.
#[derive(Debug, Clone)]
pub struct EpisodeTracker {
    project: String,
    build: BuildId,
    cell: u64,
    pending: IndexMap<String, Pending>,
    closing: Vec<Closing>,
    record: SessionRecord,
    record_dirty: bool,
    recorded: Vec<Episode>,
    hinted: HashSet<String>,
    formatter_in_cell: bool,
    formatter_in_previous_cell: bool,
}

impl EpisodeTracker {
    /// A tracker for `session` in `project`, built by `build`.
    #[must_use]
    pub fn new(session: &str, project: &str, build: BuildId, now: &str) -> Self {
        Self {
            project: project.to_string(),
            cell: 0,
            pending: IndexMap::new(),
            closing: Vec::new(),
            record: SessionRecord {
                session: session.to_string(),
                build: build.clone(),
                started_at: now.to_string(),
                updated_at: now.to_string(),
                kinds: Vec::new(),
                keys: BTreeMap::new(),
            },
            build,
            record_dirty: false,
            recorded: Vec::new(),
            hinted: HashSet::new(),
            formatter_in_cell: false,
            formatter_in_previous_cell: false,
        }
    }

    /// Whether this cell or the one before it ran a formatter.
    #[must_use]
    pub fn formatter_recent(&self) -> bool {
        self.formatter_in_cell || self.formatter_in_previous_cell
    }

    /// The failures still waiting for a clean run.
    #[must_use]
    pub fn pending_keys(&self) -> Vec<String> {
        self.pending.keys().cloned().collect()
    }

    /// Whether a run of `kinds` could close a pending failure (the caller
    /// then reads the run's output).
    #[must_use]
    pub fn waits_for_any(&self, kinds: &[String]) -> bool {
        self.pending
            .values()
            .any(|pending| kinds.contains(&pending.error.kind))
    }

    fn note_run(&mut self, kinds: &[String], errors: &[KeyedError]) {
        for kind in kinds {
            if !self.record.kinds.contains(kind) {
                self.record.kinds.push(kind.clone());
                self.record_dirty = true;
            }
        }
        for error in errors {
            if let Some(seen) = self.record.keys.get_mut(&error.key) {
                seen.runs += 1;
            } else if self.record.keys.len() < MAX_RECORD_KEYS {
                self.record.keys.insert(
                    error.key.clone(),
                    SeenKey {
                        runs: 1,
                        kind: error.kind.clone(),
                        excerpt: error.excerpt.clone(),
                    },
                );
            }
            self.record_dirty = true;
        }
    }

    /// `command` is the `bash()` line that reported the failure, when one did.
    fn fail(&mut self, error: &KeyedError, command: Option<&str>) {
        let cell = self.cell;
        self.closing.retain(|closing| closing.key != error.key);
        let pending = self
            .pending
            .entry(error.key.clone())
            .or_insert_with(|| Pending {
                error: error.clone(),
                failed_runs: 0,
                first_cell: cell,
                last_cell: cell,
                hunks: Vec::new(),
                command: command.map(|command| clip_chars(command.trim(), MAX_COMMAND_CHARS)),
            });
        pending.failed_runs += 1;
        pending.last_cell = cell;
    }

    /// The failures a run's `kinds` can show gone: the key is absent and the
    /// run either succeeded or reported other failures of the same kind.
    fn close_absent(
        &mut self,
        kinds: &[String],
        errors: &[KeyedError],
        clean: bool,
        command: Option<&str>,
    ) {
        let present: HashSet<&str> = errors.iter().map(|error| error.key.as_str()).collect();
        for (key, pending) in &self.pending {
            let kind = &pending.error.kind;
            if present.contains(key.as_str()) || !kinds.contains(kind) {
                continue;
            }
            let ran = clean || errors.iter().any(|error| &error.kind == kind);
            if ran && !self.closing.iter().any(|closing| &closing.key == key) {
                self.closing.push(Closing {
                    key: key.clone(),
                    command: command.map(str::to_string),
                });
            }
        }
    }

    /// One finished `bash()` command: its kinds, the failures its output
    /// reported, and whether it exited 0.
    pub fn observe_command(
        &mut self,
        command: &str,
        kinds: &[String],
        errors: &[KeyedError],
        exit_ok: bool,
    ) {
        if crate::error_key::runs_formatter(command) {
            self.formatter_in_cell = true;
        }
        self.note_run(kinds, errors);
        for error in errors {
            self.fail(error, Some(command));
        }
        self.close_absent(kinds, errors, exit_ok, Some(command));
    }

    /// One finished cell: its kernel failures and kinds, and its edits. A
    /// failure whose clean run happened in this cell (a command or the cell
    /// itself) becomes an episode, its fix the edits since it first failed.
    pub fn observe_cell(&mut self, cell: &CellObservation, now: &str) -> Vec<Episode> {
        self.note_run(&cell.kinds, &cell.errors);
        for error in &cell.errors {
            self.fail(error, None);
        }
        self.close_absent(&cell.kinds, &cell.errors, true, None);
        let closing: HashSet<String> = self
            .closing
            .iter()
            .map(|closing| closing.key.clone())
            .collect();
        let current = self.cell;
        for (key, pending) in &mut self.pending {
            // The edits of the cell a failure first appeared in came before
            // it, unless the same cell also ended it.
            if pending.first_cell < current || closing.contains(key) {
                for hunk in &cell.diffs {
                    if pending.hunks.len() < MAX_COLLECTED_HUNKS {
                        pending.hunks.push(hunk.clone());
                    }
                }
            }
        }
        let mut episodes = Vec::new();
        for closed in std::mem::take(&mut self.closing) {
            let Some(pending) = self.pending.shift_remove(&closed.key) else {
                continue;
            };
            let mut fix = select_fix(&pending.hunks, pending.error.path.as_deref());
            if fix.is_empty() {
                fix.push(match closed.command {
                    Some(command) => FixHunk {
                        path: COMMAND_FIX_PATH.to_string(),
                        diff: clip_chars(&command, MAX_FIX_CHARS),
                    },
                    None => FixHunk {
                        path: CELL_FIX_PATH.to_string(),
                        diff: clip_chars(cell.code.trim(), MAX_FIX_CHARS),
                    },
                });
            }
            let episode = Episode {
                key: pending.error.key,
                kind: pending.error.kind,
                excerpt: pending.error.excerpt,
                fix,
                failed_runs: pending.failed_runs,
                session: self.record.session.clone(),
                project: self.project.clone(),
                build: self.build.clone(),
                at: now.to_string(),
                command: pending.command,
            };
            self.recorded.push(episode.clone());
            episodes.push(episode);
        }
        self.pending
            .retain(|_, pending| current.saturating_sub(pending.last_cell) <= MAX_PENDING_CELLS);
        self.cell += 1;
        self.formatter_in_previous_cell = self.formatter_in_cell;
        self.formatter_in_cell = false;
        episodes
    }

    /// The session record when it changed since the last call.
    pub fn take_dirty_record(&mut self, now: &str) -> Option<SessionRecord> {
        if !self.record_dirty {
            return None;
        }
        self.record_dirty = false;
        self.record.updated_at = now.to_string();
        Some(self.record.clone())
    }

    /// The earlier fix of `key` to show the model, once per key and
    /// episode: this session's newest, else the newest `stored` one.
    pub fn hint_for(
        &mut self,
        key: &str,
        stored: impl FnOnce() -> Vec<Episode>,
    ) -> Option<(Episode, crate::resolution::ResolutionOrigin)> {
        use crate::resolution::ResolutionOrigin;
        let (episode, origin) = match self
            .recorded
            .iter()
            .rev()
            .find(|episode| episode.key == key)
        {
            Some(episode) => (episode.clone(), ResolutionOrigin::Session),
            None => (
                stored()
                    .into_iter()
                    .rev()
                    .find(|episode| episode.key == key)?,
                ResolutionOrigin::Store,
            ),
        };
        let seen = format!("{key}\u{0}{}\u{0}{}", episode.session, episode.at);
        self.hinted.insert(seen).then_some((episode, origin))
    }
}

/// Whether two paths name the same file (one may be relative to the other's root).
fn same_file(left: &str, right: &str) -> bool {
    let left = left.trim_start_matches("./");
    let right = right.trim_start_matches("./");
    !left.is_empty() && !right.is_empty() && (left.ends_with(right) || right.ends_with(left))
}

/// The hunks of the failing file when any touched it, else every hunk;
/// newest kept last, bounded.
fn select_fix(hunks: &[FixHunk], path: Option<&str>) -> Vec<FixHunk> {
    let matching: Vec<&FixHunk> = match path {
        Some(path) if hunks.iter().any(|hunk| same_file(&hunk.path, path)) => hunks
            .iter()
            .filter(|hunk| same_file(&hunk.path, path))
            .collect(),
        _ => hunks.iter().collect(),
    };
    let skip = matching.len().saturating_sub(MAX_FIX_HUNKS);
    let mut budget = MAX_FIX_CHARS;
    let mut fix = Vec::new();
    for hunk in matching.into_iter().skip(skip) {
        if budget == 0 {
            break;
        }
        let diff = clip_chars(&hunk.diff, budget);
        budget = budget.saturating_sub(diff.chars().count());
        fix.push(FixHunk {
            path: hunk.path.clone(),
            diff,
        });
    }
    fix
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::error_key::command_errors;

    const CLIPPY_FAIL: &str = "error: item in documentation is missing backticks
  --> crates/pa-ledger/src/episode.rs:12:9
   |
   = help: for further information visit https://rust-lang.github.io/rust-clippy/master/index.html#doc_markdown
error: could not compile `pa-ledger` (lib) due to 1 previous error
";
    const CLIPPY_OTHER: &str = "error: this could be a `const fn`
  --> crates/pa-ledger/src/episode.rs:40:1
   |
   = help: for further information visit https://rust-lang.github.io/rust-clippy/master/index.html#missing_const_for_fn
error: could not compile `pa-ledger` (lib) due to 1 previous error
";

    fn run(tracker: &mut EpisodeTracker, command: &str, exit: i64, output: &str) {
        let errors = command_errors(command, exit, output);
        let kinds = crate::error_key::command_kinds(command);
        tracker.observe_command(command, &kinds, &errors, exit == 0);
    }

    fn edit(path: &str, diff: &str) -> CellObservation {
        CellObservation {
            code: "await edit.run(...)".to_string(),
            diffs: vec![FixHunk {
                path: path.to_string(),
                diff: diff.to_string(),
            }],
            errors: Vec::new(),
            kinds: vec!["kernel:cell".to_string(), "kernel:edit".to_string()],
        }
    }

    fn tracker() -> EpisodeTracker {
        EpisodeTracker::new("s1", "/repo", BuildId::default(), "t0")
    }

    #[test]
    fn a_failure_then_a_clean_run_is_an_episode_with_the_edits_between() {
        let mut t = tracker();
        let clippy = "cargo clippy -p pa-ledger -- -D warnings";
        run(&mut t, clippy, 101, CLIPPY_FAIL);
        assert!(t.observe_cell(&CellObservation::default(), "t1").is_empty());
        run(&mut t, clippy, 101, CLIPPY_FAIL);
        assert!(t.observe_cell(&CellObservation::default(), "t2").is_empty());
        let unrelated = edit("crates/pa-core/src/lib.rs", "-a\n+b");
        assert!(t.observe_cell(&unrelated, "t3").is_empty());
        let fix = edit(
            "/home/u/repo/crates/pa-ledger/src/episode.rs",
            "-/// The PreparedRecord row.\n+/// The `PreparedRecord` row.",
        );
        assert!(t.observe_cell(&fix, "t4").is_empty());
        run(&mut t, clippy, 0, "    Finished `dev` profile");
        let episodes = t.observe_cell(&CellObservation::default(), "t5");
        assert_eq!(episodes.len(), 1);
        let episode = &episodes[0];
        assert_eq!(episode.key, "clippy:doc_markdown");
        assert_eq!(episode.failed_runs, 2);
        // Only the failing file's edit is the fix.
        assert_eq!(episode.fix.len(), 1);
        assert!(episode.fix[0].diff.contains("`PreparedRecord`"));
        assert_eq!(episode.session, "s1");
        assert!(t.pending_keys().is_empty());
    }

    #[test]
    fn a_run_that_never_reached_the_tool_does_not_close_it() {
        let mut t = tracker();
        run(&mut t, "cargo clippy -- -D warnings", 101, CLIPPY_FAIL);
        t.observe_cell(&CellObservation::default(), "t1");
        // fmt failed first, so clippy never ran: the key is absent but not gone.
        run(
            &mut t,
            "cargo fmt --check && cargo clippy -- -D warnings",
            1,
            "Diff in /r/crates/pa-ledger/src/episode.rs:3:\n-a\n+b\n",
        );
        assert!(t.observe_cell(&CellObservation::default(), "t2").is_empty());
        assert_eq!(t.pending_keys(), ["clippy:doc_markdown", "rustfmt:diff"]);
    }

    #[test]
    fn another_failure_of_the_same_kind_shows_the_first_gone() {
        let mut t = tracker();
        run(&mut t, "cargo clippy", 101, CLIPPY_FAIL);
        t.observe_cell(&CellObservation::default(), "t1");
        run(&mut t, "cargo clippy", 101, CLIPPY_OTHER);
        let episodes = t.observe_cell(&CellObservation::default(), "t2");
        assert_eq!(episodes.len(), 1);
        assert_eq!(episodes[0].key, "clippy:doc_markdown");
        assert_eq!(t.pending_keys(), ["clippy:missing_const_for_fn"]);
    }

    #[test]
    fn a_fix_without_edits_is_the_clean_command() {
        let mut t = tracker();
        let output = "error: unexpected argument '--raw-image' found\n";
        run(&mut t, "unlace disassemble --raw-image fw.bin", 2, output);
        t.observe_cell(&CellObservation::default(), "t1");
        run(&mut t, "unlace disassemble --raw fw.bin", 0, "ok");
        let episodes = t.observe_cell(&CellObservation::default(), "t2");
        assert_eq!(episodes[0].key, "cli:unlace:unknown-flag:--raw-image");
        assert_eq!(episodes[0].fix[0].path, COMMAND_FIX_PATH);
        assert_eq!(episodes[0].fix[0].diff, "unlace disassemble --raw fw.bin");
        assert_eq!(
            episodes[0].command.as_deref(),
            Some("unlace disassemble --raw-image fw.bin")
        );
    }

    #[test]
    fn a_kernel_refusal_is_fixed_by_the_next_cell_of_its_kind() {
        let mut t = tracker();
        let stale = KeyedError::new(
            "kernel:edit-stale".to_string(),
            "kernel:edit",
            "ValueError: File has been modified since read",
            None,
        );
        let failed = CellObservation {
            code: "await edit.run(p, a, b)".to_string(),
            errors: vec![stale],
            kinds: vec!["kernel:cell".to_string(), "kernel:edit".to_string()],
            ..CellObservation::default()
        };
        assert!(t.observe_cell(&failed, "t1").is_empty());
        // A cell that does not edit cannot show it gone.
        let other = CellObservation {
            code: "print(1)".to_string(),
            kinds: vec!["kernel:cell".to_string()],
            ..CellObservation::default()
        };
        assert!(t.observe_cell(&other, "t2").is_empty());
        let retried = CellObservation {
            code: "src = open(p).read()\nawait edit.run(p, a, b)".to_string(),
            kinds: vec!["kernel:cell".to_string(), "kernel:edit".to_string()],
            ..CellObservation::default()
        };
        let episodes = t.observe_cell(&retried, "t3");
        assert_eq!(episodes.len(), 1);
        assert_eq!(episodes[0].fix[0].path, CELL_FIX_PATH);
        assert!(episodes[0].fix[0].diff.contains("open(p).read()"));
    }

    #[test]
    fn the_session_record_counts_kinds_and_keys() {
        let mut t = tracker();
        run(&mut t, "cargo clippy", 101, CLIPPY_FAIL);
        run(&mut t, "cargo clippy", 101, CLIPPY_FAIL);
        let record = t.take_dirty_record("t9").expect("dirty");
        let seen = &record.keys["clippy:doc_markdown"];
        assert_eq!(seen.runs, 2);
        assert_eq!(seen.kind, "cargo-clippy");
        assert!(seen.excerpt.contains("missing backticks"));
        assert!(record.kinds.contains(&"cargo-clippy".to_string()));
        assert!(t.take_dirty_record("t9").is_none());
    }

    #[test]
    fn a_hint_is_shown_once_per_episode() {
        let mut t = tracker();
        run(&mut t, "cargo clippy", 101, CLIPPY_FAIL);
        t.observe_cell(&CellObservation::default(), "t1");
        run(&mut t, "cargo clippy", 0, "");
        t.observe_cell(&CellObservation::default(), "t2");
        let (_, origin) = t.hint_for("clippy:doc_markdown", Vec::new).expect("hint");
        assert_eq!(origin, crate::resolution::ResolutionOrigin::Session);
        assert!(t.hint_for("clippy:doc_markdown", Vec::new).is_none());
        assert!(t.hint_for("clippy:other", Vec::new).is_none());
    }

    #[test]
    fn a_formatter_marks_the_next_cell() {
        let mut t = tracker();
        run(&mut t, "cargo fmt -p pa-ledger", 0, "");
        assert!(t.formatter_recent());
        t.observe_cell(&CellObservation::default(), "t1");
        assert!(t.formatter_recent());
        t.observe_cell(&CellObservation::default(), "t2");
        assert!(!t.formatter_recent());
    }
}
