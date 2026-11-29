//! The kernel's persistent `bash()` shells (prime-agent-runtime `rlm/bash.py`,
//! `bash(..., persistent=True)`): every session's shells live in one home,
//! `<agent dir>/persistent-shells/`, as a `<id>.json` record assigned to the
//! session that started it, plus the shell's `<id>.out` and `<id>.rc`. The
//! daemon reads the records to list each saved session's live shells and every
//! shell machine-wide, reads a shell's output, and kills one on request.
//! Nothing in the session lifecycle kills them: a deleted session's shells keep
//! running as orphans, still assigned to it.

use std::collections::{HashMap, HashSet};
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant, UNIX_EPOCH};

use pa_core::platform::process::{Signal, process_group_exists, signal_process_group};
use pa_core::session_engine::bash_notices::{KernelNotice, KernelNoticeSink};
use pa_core::session_engine::messages::BashCompletionOutput;
use pa_types::sync::MutexExt;
use serde::Deserialize;
use serde_json::{Value, json};

use crate::protocol::{response_failure, response_line, response_success};

const HOME_DIR: &str = "persistent-shells";
/// How long a shell may exit on its own after SIGTERM before its group gets SIGKILL.
const TERM_GRACE: Duration = Duration::from_secs(2);
/// The kernel activity rows cap the command at the same length.
const COMMAND_CAP: usize = 512;
/// The output read serves its lines from at most this many trailing bytes.
const TAIL_BYTES: u64 = 64 * 1024;

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Shell {
    id: String,
    pid: u32,
    start_id: String,
    command: String,
    started_at: String,
    session_id: String,
}

fn shell_file(agent_dir: &Path, id: &str, kind: &str) -> PathBuf {
    agent_dir.join(HOME_DIR).join(format!("{id}.{kind}"))
}

fn registered_shells(agent_dir: &Path) -> Vec<Shell> {
    let Ok(entries) = std::fs::read_dir(agent_dir.join(HOME_DIR)) else {
        return Vec::new();
    };
    let mut shells: Vec<Shell> = entries
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| path.extension().is_some_and(|ext| ext == "json"))
        .filter_map(|path| std::fs::read(path).ok())
        .filter_map(|raw| serde_json::from_slice(&raw).ok())
        .collect();
    shells.sort_by(|a, b| a.started_at.cmp(&b.started_at));
    shells
}

fn find_shell(agent_dir: &Path, id: &str) -> Option<Shell> {
    registered_shells(agent_dir)
        .into_iter()
        .find(|shell| shell.id == id)
}

/// Whether the shell's pid still runs under the recorded start identity.
fn runs_as_registered(shell: &Shell) -> bool {
    matches!(crate::lease::is_process_alive(shell.pid), Ok(true))
        && crate::lease::get_process_start_id(shell.pid).as_deref() == Some(shell.start_id.as_str())
}

/// An extant group with no verified leader is not safely attributable to this record.
fn group_unverified(shell: &Shell) -> bool {
    !runs_as_registered(shell) && process_group_exists(shell.pid as i32)
}

/// One shell as a row with the kernel bash activity row field names.
fn activity_row(shell: &Shell, status: &str) -> Value {
    json!({
        "id": shell.id,
        "command": shell.command.chars().take(COMMAND_CAP).collect::<String>(),
        "pid": shell.pid,
        "startedAt": shell.started_at,
        "status": status,
        "persistent": true,
    })
}

/// The live persistent shells by assigned session id: a recycled pid or an
/// unreadable identity never counts as live.
pub(crate) fn live_shell_rows_by_session(agent_dir: &Path) -> HashMap<String, Vec<Value>> {
    let mut rows: HashMap<String, Vec<Value>> = HashMap::new();
    for shell in registered_shells(agent_dir)
        .into_iter()
        .filter(runs_as_registered)
    {
        let row = activity_row(&shell, "running");
        rows.entry(shell.session_id).or_default().push(row);
    }
    rows
}

/// Every registered shell with its assigned `sessionId`: running while its
/// leader runs as registered, unverified when a group remains without that
/// proof, otherwise finished with its recorded exit code (if any). Its
/// `durationMs` runs from `startedAt` to now, or to the exit code's write
/// once finished.
pub(crate) fn shell_rows(agent_dir: &Path) -> Vec<Value> {
    registered_shells(agent_dir)
        .iter()
        .map(|shell| {
            let running = runs_as_registered(shell);
            let status = if running {
                "running"
            } else if group_unverified(shell) {
                "unverified"
            } else {
                "finished"
            };
            let mut row = activity_row(shell, status);
            row["sessionId"] = json!(shell.session_id);
            let rc = shell_file(agent_dir, &shell.id, "rc");
            let ended_ms = if status == "finished" {
                row["exitCode"] = json!(
                    std::fs::read_to_string(&rc)
                        .ok()
                        .and_then(|rc| rc.trim().parse::<i64>().ok())
                );
                std::fs::metadata(&rc)
                    .and_then(|metadata| metadata.modified())
                    .ok()
                    .and_then(|modified| modified.duration_since(UNIX_EPOCH).ok())
                    .and_then(|since| u64::try_from(since.as_millis()).ok())
            } else {
                Some(crate::util::now_ms())
            };
            row["durationMs"] = json!(
                crate::util::iso_to_unix_ms(&shell.started_at)
                    .zip(ended_ms)
                    .map(|(started, ended)| ended.saturating_sub(started))
            );
            row
        })
        .collect()
}

/// The lines of output a completion notice carries.
const NOTICE_TAIL_LINES: usize = 40;
/// The exit code a notice reports when the shell left no `.rc` (its group was killed).
const UNKNOWN_EXIT_CODE: i64 = -1;
/// How often the fallback poll looks at a shell the exit watch could not register for.
const WATCH_POLL: Duration = Duration::from_secs(1);

/// The shells with a live watch in this process, so a re-armed session never
/// notifies one shell twice.
fn watched() -> &'static Mutex<HashSet<String>> {
    static WATCHED: OnceLock<Mutex<HashSet<String>>> = OnceLock::new();
    WATCHED.get_or_init(Mutex::default)
}

/// The `[bash-done]` notice for a shell that ended: its recorded exit code
/// (`-1` when it left none), the end of its `.out` and the run time.
fn completion_notice(agent_dir: &Path, shell: &Shell) -> KernelNotice {
    let exit_code = std::fs::read_to_string(shell_file(agent_dir, &shell.id, "rc"))
        .ok()
        .and_then(|rc| rc.trim().parse::<i64>().ok())
        .unwrap_or(UNKNOWN_EXIT_CODE);
    let out = shell_file(agent_dir, &shell.id, "out");
    let bytes = std::fs::metadata(&out).map_or(0, |metadata| metadata.len());
    let output = read_tail(&out).ok().map(|tail| {
        let text = String::from_utf8_lossy(&tail);
        let all: Vec<&str> = text.lines().collect();
        BashCompletionOutput {
            tail: all[all.len().saturating_sub(NOTICE_TAIL_LINES)..].join("\n"),
            bytes,
            file: Some(out.to_string_lossy().into_owned()),
        }
    });
    let duration_ms = crate::util::iso_to_unix_ms(&shell.started_at)
        .map(|started| crate::util::now_ms().saturating_sub(started));
    KernelNotice::bash_completion_with_output(
        shell.pid,
        &shell.command,
        exit_code,
        output.as_ref(),
        duration_ms,
    )
}

/// Watch one live shell and send `sink` its completion notice when it ends.
/// The watch parks on the leader's exit notification and falls back to a poll
/// when none can be registered. A shell that is not running as registered, or
/// that already has a watch, is left alone. The sink drops the notice when its
/// session is closed.
pub(crate) fn watch(agent_dir: PathBuf, shell_id: String, sink: KernelNoticeSink) {
    let Some(shell) = find_shell(&agent_dir, &shell_id).filter(runs_as_registered) else {
        return;
    };
    if !watched().lock_or_recover().insert(shell_id.clone()) {
        return;
    }
    tokio::spawn(async move {
        if pa_core::platform::process::wait_for_exit(shell.pid)
            .await
            .is_err()
        {
            while runs_as_registered(&shell) {
                tokio::time::sleep(WATCH_POLL).await;
            }
        }
        watched().lock_or_recover().remove(&shell_id);
        let notice = tokio::task::spawn_blocking(move || completion_notice(&agent_dir, &shell))
            .await
            .ok();
        if let Some(notice) = notice {
            sink(notice);
        }
    });
}

/// Re-arm the watches of `session_id`'s shells that are still running (after a
/// daemon or worker restart). Shells that ended while nothing watched them get
/// no notice: `persistent_shells()` lists them as finished.
pub(crate) fn rearm_session(agent_dir: &Path, session_id: &str, sink: &KernelNoticeSink) {
    for shell in registered_shells(agent_dir)
        .into_iter()
        .filter(|shell| shell.session_id == session_id)
        .filter(runs_as_registered)
    {
        watch(agent_dir.to_path_buf(), shell.id, sink.clone());
    }
}

/// The newest `lines` lines of the shell's output (read from its last
/// [`TAIL_BYTES`]); `None` for an unknown shell. The kernel creates the `.out`
/// before it writes the record, so a failed read is an error, never an empty tail.
pub(crate) fn output_tail(
    agent_dir: &Path,
    id: &str,
    lines: usize,
) -> Result<Option<String>, String> {
    let Some(shell) = find_shell(agent_dir, id) else {
        return Ok(None);
    };
    let bytes = read_tail(&shell_file(agent_dir, &shell.id, "out"))
        .map_err(|error| format!("Could not read persistent shell output: {error}"))?;
    let text = String::from_utf8_lossy(&bytes);
    let all: Vec<&str> = text.lines().collect();
    Ok(Some(all[all.len().saturating_sub(lines)..].join("\n")))
}

/// The shell's output as-is (its last [`TAIL_BYTES`], newlines preserved),
/// for a full `.output()` read; `None` for an unknown shell. Unlike
/// [`output_tail`], it does not collapse to whole lines, so a trailing
/// newline survives.
pub(crate) fn output_raw(agent_dir: &Path, id: &str) -> Result<Option<String>, String> {
    let Some(shell) = find_shell(agent_dir, id) else {
        return Ok(None);
    };
    let bytes = read_tail(&shell_file(agent_dir, &shell.id, "out"))
        .map_err(|error| format!("Could not read persistent shell output: {error}"))?;
    Ok(Some(String::from_utf8_lossy(&bytes).to_string()))
}

fn read_tail(path: &Path) -> std::io::Result<Vec<u8>> {
    let mut file = std::fs::File::open(path)?;
    let size = file.metadata()?.len();
    file.seek(SeekFrom::Start(size.saturating_sub(TAIL_BYTES)))?;
    let mut bytes = Vec::new();
    file.take(TAIL_BYTES).read_to_end(&mut bytes)?;
    Ok(bytes)
}

/// Kill a shell only while the recorded leader identity still proves ownership.
/// A durable leaderless group may belong to a reused PGID: refuse and retain it.
pub(crate) fn kill_shell(agent_dir: &Path, id: &str) -> Result<bool, String> {
    let Some(shell) = find_shell(agent_dir, id) else {
        return Ok(false);
    };
    if !runs_as_registered(&shell) {
        return if group_unverified(&shell) {
            Err("Cannot verify persistent shell group ownership; no signal sent".to_string())
        } else {
            Ok(true)
        };
    }
    if !signal_process_group(shell.pid as i32, Signal::Term) {
        return Err("Could not signal persistent shell group".to_string());
    }
    // The grace belongs to the whole group: a leader that exits on TERM must not cut short
    // its members' own TERM handling.
    let deadline = Instant::now() + TERM_GRACE;
    while Instant::now() < deadline {
        if !process_group_exists(shell.pid as i32) {
            return Ok(true);
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    kill_group(&shell)?;
    Ok(true)
}

/// The KILL after a verified TERM. A leader that exited during the grace still names the group
/// verified before the TERM: a PGID is not reused while its group has members. A leader pid
/// that runs again under another start identity was recycled, so its group is refused.
fn kill_group(shell: &Shell) -> Result<(), String> {
    let leader_exited = matches!(crate::lease::is_process_alive(shell.pid), Ok(false));
    if !runs_as_registered(shell) && !leader_exited {
        return if group_unverified(shell) {
            Err(
                "Cannot verify persistent shell group ownership; no further signal sent"
                    .to_string(),
            )
        } else {
            Ok(())
        };
    }
    if signal_process_group(shell.pid as i32, Signal::Kill)
        || !process_group_exists(shell.pid as i32)
    {
        Ok(())
    } else {
        Err("Could not signal persistent shell group".to_string())
    }
}

/// A fresh persistent-shell id. Opaque: the reader keys on the record's `id`
/// field, never on a pid-derived name, so a uuid avoids the spawn-time
/// chicken-and-egg of naming files after a pid we do not have yet.
#[cfg(unix)]
fn new_shell_id() -> String {
    uuid::Uuid::new_v4().simple().to_string()
}

/// Single-quote a value for a POSIX shell (`'…'`, with embedded quotes escaped).
#[cfg(unix)]
fn single_quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', "'\\''"))
}

/// Spawn a detached persistent shell assigned to `session_id`: a `setsid`'d
/// `<shell> -c <script>` whose stdout+stderr go to `<id>.out` and whose own
/// exit code lands in `<id>.rc`, recorded in `<id>.json`. It is deliberately
/// neither a kernel bash job nor orphan-journaled, so nothing in the
/// kernel/worker/daemon lifecycle kills it — only its own exit or
/// [`kill_shell`]. `script` is the shell body to run; `command` is the
/// user-facing string kept in the record. Returns the fields the kernel
/// handle needs (`id`, `pid`, `outputPath`, `startedAt`).
#[cfg(unix)]
pub(crate) fn spawn(
    agent_dir: &Path,
    session_id: &str,
    shell: &str,
    script: &str,
    command: &str,
    cwd: &Path,
    env: &[(String, String)],
) -> Result<Value, String> {
    use std::process::{Command, Stdio};

    let home = agent_dir.join(HOME_DIR);
    std::fs::create_dir_all(&home)
        .map_err(|error| format!("Could not create the persistent-shell home: {error}"))?;
    let id = new_shell_id();
    let out_path = shell_file(agent_dir, &id, "out");
    let rc_path = shell_file(agent_dir, &id, "rc");

    // The reader treats a missing `.out` as an error, so it must exist before
    // the record a lister can find (comment on `output_tail`).
    let out = std::fs::File::create(&out_path)
        .map_err(|error| format!("Could not create the persistent shell output: {error}"))?;
    let errout = out
        .try_clone()
        .map_err(|error| format!("Could not open the persistent shell output: {error}"))?;

    // The shell records its own exit code so the group's end survives the
    // worker that spawned it.
    // An EXIT trap, so a script that calls `exit N` still leaves its code.
    let wrapped = format!(
        "__pa_done() {{ printf '%s' \"$1\" > {rc}; }}\ntrap '__pa_done \"$?\"' EXIT\n{script}\n",
        rc = single_quote(&rc_path.to_string_lossy()),
    );

    let mut spawner = Command::new(shell);
    spawner.arg("-c").arg(&wrapped);
    spawner.current_dir(cwd);
    spawner.env_clear();
    for (key, value) in env {
        spawner.env(key, value);
    }
    spawner.stdin(Stdio::null());
    spawner.stdout(Stdio::from(out));
    spawner.stderr(Stdio::from(errout));
    // setsid: its own session and process group, reparented to init when the
    // worker exits, so `signal_process_group(pid, …)` reaches the whole group.
    pa_core::platform::process::set_new_session(&mut spawner);

    let child = spawner
        .spawn()
        .map_err(|error| format!("Could not spawn the persistent shell: {error}"))?;
    let pid = child.id();
    // Reap the child when it exits (no zombie) without ever killing it; if the
    // worker dies first the shell reparents to init, which reaps it instead.
    std::thread::spawn(move || {
        let mut child = child;
        let _ = child.wait();
    });

    let start_id = pa_types::platform::process::process_start_id(pid).unwrap_or_default();
    let started_at = crate::util::now_iso();
    let record = json!({
        "id": id,
        "pid": pid,
        "startId": start_id,
        "command": command,
        "startedAt": started_at,
        "sessionId": session_id,
    });
    std::fs::write(shell_file(agent_dir, &id, "json"), record.to_string())
        .map_err(|error| format!("Could not write the persistent shell record: {error}"))?;

    Ok(json!({
        "id": id,
        "pid": pid,
        "outputPath": out_path.to_string_lossy(),
        "startedAt": started_at,
    }))
}

/// Persistent shells are POSIX-only (they rely on `setsid` session detachment
/// and process-group signalling).
#[cfg(not(unix))]
pub(crate) fn spawn(
    _agent_dir: &Path,
    _session_id: &str,
    _shell: &str,
    _script: &str,
    _command: &str,
    _cwd: &Path,
    _env: &[(String, String)],
) -> Result<Value, String> {
    Err("Persistent shells are POSIX-only".to_string())
}

/// One persistent-shell supervisor arm, run off the runtime (file reads and
/// the kill's grace block): `None` answers an unknown shell.
pub(crate) async fn respond(
    command_id: &str,
    type_name: &str,
    run: impl FnOnce() -> Result<Option<Value>, String> + Send + 'static,
) -> Value {
    let response = match tokio::task::spawn_blocking(run).await {
        Ok(Ok(Some(data))) => response_success(Some(command_id), type_name, Some(data)),
        Ok(Ok(None)) => response_failure(
            Some(command_id),
            type_name,
            "Unknown persistent shell",
            None,
        ),
        Ok(Err(error)) => response_failure(Some(command_id), type_name, &error, None),
        Err(error) => response_failure(Some(command_id), type_name, &error.to_string(), None),
    };
    response_line(&response)
}
