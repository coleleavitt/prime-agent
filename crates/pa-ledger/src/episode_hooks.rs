//! The session side of error episodes: a finished `bash()` command (read
//! from its `bash.run` / `bash.follow` reply) and a finished cell feed one
//! session's [`EpisodeTracker`]; closed episodes and the session's record
//! go to the project's [`EpisodeStore`]; a key that failed before brings
//! its earlier fix back as an `<error_resolution_hint>`.

use std::io::{Read as _, Seek as _, SeekFrom};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use pa_core::features::SessionFeatureContext;
use serde_json::Value;

use crate::episode::{BuildId, CellObservation, EpisodeTracker, FixHunk};
use crate::episode_store::{EpisodeStore, episode_project};
use crate::error_key::{
    CellFacts,
    command_errors,
    command_kinds,
    kernel_cell_errors,
    kernel_cell_kinds,
    parse_shell_line,
    runs_formatter,
};
use crate::resolution::{ResolutionOrigin, format_episode_hint};

/// The most output read from a spilled command (its tail, where compilers
/// and test runners summarize).
const MAX_OUTPUT_BYTES: u64 = 4 * 1024 * 1024;
/// Commands started in the background whose finish a later `bash.follow`
/// reports.
const MAX_RUNNING_JOBS: usize = 64;

/// A command's output: in the reply, or spilled to a file.
pub(crate) enum CommandOutput {
    Inline(String),
    Spilled(PathBuf),
}

impl CommandOutput {
    fn read(self) -> String {
        match self {
            Self::Inline(text) => text,
            Self::Spilled(path) => {
                let Ok(mut file) = std::fs::File::open(&path) else {
                    return String::new();
                };
                let length = file.metadata().map_or(0, |metadata| metadata.len());
                if length > MAX_OUTPUT_BYTES {
                    let _ = file.seek(SeekFrom::Start(length - MAX_OUTPUT_BYTES));
                }
                let mut bytes = Vec::new();
                let _ = file.take(MAX_OUTPUT_BYTES).read_to_end(&mut bytes);
                String::from_utf8_lossy(&bytes).into_owned()
            }
        }
    }
}

/// An earlier fix to show the model, and where it came from.
pub(crate) struct EpisodeHint {
    pub text: String,
    pub origin: ResolutionOrigin,
}

/// A finished command whose output must be read.
pub(crate) struct FinishedCommand {
    command: String,
    exit_code: i64,
    output: CommandOutput,
}

/// One session's tracker, its project's store and its background jobs.
pub(crate) struct EpisodeSession {
    tracker: EpisodeTracker,
    store: Arc<EpisodeStore>,
    /// `(job id, command)` of commands still running in the background.
    running: Vec<(String, String)>,
}

/// The `finished` event of a `bash.*` reply, when it carries one.
fn finished_event(reply: &Value) -> Option<&Value> {
    reply
        .get("events")
        .and_then(Value::as_array)?
        .iter()
        .find(|event| event.get("type").and_then(Value::as_str) == Some("finished"))
}

impl EpisodeSession {
    pub(crate) fn new(context: &SessionFeatureContext) -> Self {
        Self::for_project(
            &context.session_id,
            &episode_project(&context.cwd),
            &context.agent_dir,
        )
    }

    fn for_project(session_id: &str, project: &str, agent_dir: &std::path::Path) -> Self {
        Self {
            tracker: EpisodeTracker::new(
                session_id,
                project,
                BuildId::current(),
                &crate::js::now_iso(),
            ),
            store: Arc::new(EpisodeStore::new(project, agent_dir)),
            running: Vec::new(),
        }
    }

    /// Read one `bash.run` / `bash.follow` reply. A command that exited 0
    /// with a status that speaks for it is recorded at once; one whose
    /// output must be parsed comes back to be read off the tool path.
    pub(crate) fn finished_command(
        &mut self,
        request_type: &str,
        data: &Value,
        reply: &Value,
    ) -> Option<FinishedCommand> {
        if reply.get("status").and_then(Value::as_str) != Some("ok") {
            return None;
        }
        let command = match request_type {
            "bash.run" => {
                let command = data.get("command").and_then(Value::as_str)?.to_string();
                if finished_event(reply).is_none() {
                    let id = reply.get("job")?.get("id")?.as_str()?;
                    if self.running.len() >= MAX_RUNNING_JOBS {
                        self.running.remove(0);
                    }
                    self.running.push((id.to_string(), command));
                    return None;
                }
                command
            }
            "bash.follow" => {
                let id = data.get("id").and_then(Value::as_str)?;
                finished_event(reply)?;
                let index = self.running.iter().position(|(held, _)| held == id)?;
                self.running.remove(index).1
            }
            _ => return None,
        };
        let event = finished_event(reply)?;
        let exit_code = event.get("exitCode").and_then(Value::as_i64)?;
        if exit_code == 0 && parse_shell_line(&command).exit_is_reliable {
            let kinds = command_kinds(&command);
            self.tracker.observe_command(&command, &kinds, &[], true);
            return None;
        }
        let output = match event.get("output").and_then(Value::as_str) {
            Some(output) => CommandOutput::Inline(output.to_string()),
            None => CommandOutput::Spilled(PathBuf::from(
                event.get("outputFile").and_then(Value::as_str)?,
            )),
        };
        Some(FinishedCommand {
            command,
            exit_code,
            output,
        })
    }

    /// The hint for each failure that has an earlier fix.
    fn hints(&mut self, keys: &[String]) -> Vec<EpisodeHint> {
        let store = Arc::clone(&self.store);
        keys.iter()
            .filter_map(|key| {
                self.tracker
                    .hint_for(key, || store.load().episodes)
                    .map(|(episode, origin)| EpisodeHint {
                        text: format_episode_hint(&episode, origin),
                        origin,
                    })
            })
            .collect()
    }
}

/// Read a finished command's output, key its failures, feed the tracker,
/// and return the hints for failures fixed before. Blocking.
pub(crate) fn observe_command(
    session: &Mutex<EpisodeSession>,
    finished: FinishedCommand,
) -> Vec<EpisodeHint> {
    let output = finished.output.read();
    let errors = command_errors(&finished.command, finished.exit_code, &output);
    let kinds = command_kinds(&finished.command);
    let mut session = crate::feature::lock(session);
    session
        .tracker
        .observe_command(&finished.command, &kinds, &errors, finished.exit_code == 0);
    let keys: Vec<String> = errors.into_iter().map(|error| error.key).collect();
    session.hints(&keys)
}

/// What a finished cell's tool result carried.
pub(crate) struct CellInput {
    pub code: String,
    pub details: Value,
    pub text: String,
    pub is_error: bool,
    pub host_facts: Value,
}

/// The edits a cell's result shows (`details.diffs`, edit skill and
/// `bash()` alike).
fn cell_diffs(details: &Value) -> Vec<FixHunk> {
    details
        .get("diffs")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|entry| {
            Some(FixHunk {
                path: entry.get("path")?.as_str()?.to_string(),
                diff: entry.get("diff")?.as_str()?.to_string(),
            })
        })
        .collect()
}

/// Feed one finished cell to the tracker, store the episodes it closed,
/// and return the hints for its kernel failures fixed before (none when
/// `python_hint` already offered the cell that fixed it). Blocking.
pub(crate) fn observe_cell(
    session: &Mutex<EpisodeSession>,
    cell: &CellInput,
    python_hint: bool,
) -> Vec<EpisodeHint> {
    let commands: Vec<&str> = cell
        .host_facts
        .get("bashCommands")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|command| command.get("command")?.as_str())
        .collect();
    let mut session = crate::feature::lock(session);
    let facts = CellFacts {
        code: &cell.code,
        details: &cell.details,
        text: &cell.text,
        is_error: cell.is_error,
        after_formatter: session.tracker.formatter_recent()
            || commands.iter().any(|command| runs_formatter(command)),
        ran_bash: !commands.is_empty(),
    };
    let errors = kernel_cell_errors(&facts);
    let kinds = kernel_cell_kinds(&facts);
    let keys: Vec<String> = errors.iter().map(|error| error.key.clone()).collect();
    let episodes = session.tracker.observe_cell(
        &CellObservation {
            code: cell.code.clone(),
            diffs: cell_diffs(&cell.details),
            errors,
            kinds,
        },
        &crate::js::now_iso(),
    );
    let hints = if python_hint {
        Vec::new()
    } else {
        session.hints(&keys)
    };
    let store = Arc::clone(&session.store);
    drop(session);
    for episode in &episodes {
        store.record_episode(episode);
    }
    hints
}

/// Write the session's record when it changed. Blocking.
pub(crate) fn flush_record(session: &Mutex<EpisodeSession>) {
    let (record, store) = {
        let mut session = crate::feature::lock(session);
        let Some(record) = session.tracker.take_dirty_record(&crate::js::now_iso()) else {
            return;
        };
        (record, Arc::clone(&session.store))
    };
    store.record_session(&record);
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    const CLIPPY_FAIL: &str = "error: item in documentation is missing backticks
  --> crates/pa-ledger/src/episode.rs:12:9
   |
   = help: for further information visit https://rust-lang.github.io/rust-clippy/master/index.html#doc_markdown
error: could not compile `pa-ledger` (lib) due to 1 previous error
";

    fn finished(exit: i64, output: &str) -> Value {
        json!({"status": "ok", "events": [{"type": "finished", "exitCode": exit, "output": output}]})
    }

    fn cell(code: &str, diffs: &Value) -> CellInput {
        CellInput {
            code: code.to_string(),
            details: json!({"status": "ok", "diffs": diffs}),
            text: String::new(),
            is_error: false,
            host_facts: Value::Null,
        }
    }

    /// Run a command through the hooks as the kernel's `bash.run` would.
    fn run(
        session: &Mutex<EpisodeSession>,
        command: &str,
        exit: i64,
        output: &str,
    ) -> Vec<EpisodeHint> {
        let finished = crate::feature::lock(session).finished_command(
            "bash.run",
            &json!({"command": command}),
            &finished(exit, output),
        );
        finished
            .map(|finished| observe_command(session, finished))
            .unwrap_or_default()
    }

    #[test]
    fn a_later_session_gets_the_earlier_sessions_fix() {
        let agent_dir =
            std::env::temp_dir().join(format!("pa-episode-hooks-{}", std::process::id()));
        let clippy = "cargo clippy -p pa-ledger -- -D warnings 2>&1 | tail -30";
        let first = Mutex::new(EpisodeSession::for_project("s1", "/repo", &agent_dir));
        assert!(run(&first, clippy, 0, CLIPPY_FAIL).is_empty());
        observe_cell(&first, &cell("await bash(...)", &json!([])), false);
        let edit = json!([{"path": "crates/pa-ledger/src/episode.rs", "diff": "-/// The PreparedRecord row.\n+/// The `PreparedRecord` row."}]);
        observe_cell(&first, &cell("await edit.run(...)", &edit), false);
        // A clean, reliable run is recorded without reading its output.
        let clean = crate::feature::lock(&first).finished_command(
            "bash.run",
            &json!({"command": "cargo clippy -p pa-ledger -- -D warnings"}),
            &finished(0, ""),
        );
        assert!(clean.is_none());
        observe_cell(&first, &cell("await bash(...)", &json!([])), false);
        flush_record(&first);
        let stored = EpisodeStore::new("/repo", &agent_dir).load();
        assert_eq!(stored.episodes.len(), 1);
        assert_eq!(stored.sessions[0].session, "s1");

        // A background job: the start has no result, the follow carries it.
        let second = Mutex::new(EpisodeSession::for_project("s2", "/repo", &agent_dir));
        let started = crate::feature::lock(&second).finished_command(
            "bash.run",
            &json!({"command": clippy}),
            &json!({"status": "ok", "job": {"id": "job-1", "pid": 7}}),
        );
        assert!(started.is_none());
        let followed = crate::feature::lock(&second)
            .finished_command(
                "bash.follow",
                &json!({"id": "job-1"}),
                &finished(0, CLIPPY_FAIL),
            )
            .expect("the follow finishes the job");
        let hints = observe_command(&second, followed);
        assert_eq!(hints.len(), 1);
        assert_eq!(hints[0].origin, ResolutionOrigin::Store);
        assert!(
            hints[0]
                .text
                .contains("You hit `clippy:doc_markdown` before")
        );
        assert!(hints[0].text.contains("`PreparedRecord`"));
        // Shown once per episode.
        assert!(run(&second, clippy, 0, CLIPPY_FAIL).is_empty());
        let _ = std::fs::remove_dir_all(&agent_dir);
    }

    #[test]
    fn a_kernel_refusal_hint_yields_to_the_cell_hint() {
        let agent_dir =
            std::env::temp_dir().join(format!("pa-episode-hooks-k-{}", std::process::id()));
        let session = Mutex::new(EpisodeSession::for_project("s1", "/repo", &agent_dir));
        let stale = CellInput {
            details: json!({"status": "error", "error": {"ename": "ValueError", "evalue": "File has been modified since read, either by the user or by a linter."}}),
            is_error: true,
            ..cell("await edit.run(p, a, b)", &json!([]))
        };
        assert!(observe_cell(&session, &stale, false).is_empty());
        observe_cell(
            &session,
            &cell("t = open(p).read()\nawait edit.run(p, a, b)", &json!([])),
            false,
        );
        assert!(observe_cell(&session, &stale, true).is_empty());
        let hints = observe_cell(&session, &stale, false);
        assert_eq!(hints.len(), 1);
        assert!(hints[0].text.contains("```python"));
        let _ = std::fs::remove_dir_all(&agent_dir);
    }
}
