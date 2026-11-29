//! Per-worker stderr capture for spawn diagnostics: each session worker's
//! stderr goes to a per-worker log file under the daemon's logs dir
//! (`<agent-dir>/logs/`, the same layout as the supervisor's own rotating
//! log), and a bounded tail of that file rides the not-ready launch errors
//! (the Codex `app-server-daemon` behavior: `pid_start.rs` opens the file,
//! `pid.rs` reads a 4 KiB tail into the "did not become ready" context).
//!
//! Retention rule: the file is truncated at every spawn of its worker, so
//! it holds exactly the current launch's stderr (never the previous
//! attempt's), and the spawn-time prune keeps only the newest
//! [`RETAINED_FILES`] worker logs by modified time, deleting the older
//! ones — but never a log younger than [`PRUNE_PROTECTION_SECS`] and
//! never the just-opened log itself (coarse-mtime ties could sort either
//! into the deletion window). The tail a not-ready error carries is the
//! last [`TAIL_BYTES`] of the file after backtrace blocks are collapsed
//! (see [`elide_backtraces`]); the log itself keeps the full text.

use std::fs::File;
use std::io::{Read as _, Seek as _, SeekFrom};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, anyhow};

/// The stderr tail attached to not-ready launch failures (Codex
/// `STDERR_LOG_TAIL_BYTES`).
const TAIL_BYTES: u64 = 4096;

/// How far back from the end of the log the tail read scans. Wider than
/// [`TAIL_BYTES`] so a backtrace that follows the error (`RUST_BACKTRACE`
/// or `RUST_LIB_BACKTRACE` in the worker's inherited env) is collapsed
/// before the tail is cut, instead of pushing the error line out of it.
const SCAN_BYTES: u64 = 64 * 1024;

/// How many worker stderr logs the daemon retains (the prune cap).
const RETAINED_FILES: usize = 64;

/// Logs younger than this are never prune targets: a concurrent spawn's prune
/// cannot unlink another launch's fresh log.
const PRUNE_PROTECTION_SECS: u64 = 120;

/// The worker's stderr log: `worker-<id>.stderr.log` under the
/// daemon's logs dir.
pub(crate) fn log_path(agent_dir: &Path, worker_id: &str) -> PathBuf {
    crate::paths::logs_dir(agent_dir).join(format!("worker-{worker_id}.stderr.log"))
}

/// Open the worker's stderr log for a spawn: created or truncated so
/// the child starts with an empty log, then the logs dir is pruned.
///
/// # Errors
///
/// Returns an error when the logs dir cannot be created or the file cannot be opened.
pub(crate) fn open_for_spawn(log_path: &Path) -> Result<File> {
    let logs_dir = log_path
        .parent()
        .context("worker stderr log has no parent dir")?;
    crate::paths::ensure_dir(logs_dir)?;
    let mut options = std::fs::OpenOptions::new();
    options.create(true).truncate(true).write(true);
    pa_core::platform::perms::set_private_mode(&mut options);
    let file = options
        .open(log_path)
        .with_context(|| format!("open worker stderr log {}", log_path.display()))?;
    prune_retained(logs_dir, log_path, worker_stderr_log_name);
    Ok(file)
}

/// Keep only the newest [`RETAINED_FILES`] matching logs: worker ids are
/// minted per launch and socket paths accumulate, so without the prune
/// every session ever hosted leaves a log. The `keep` path is spared;
/// deletion is best-effort.
fn prune_retained(logs_dir: &Path, keep: &Path, matches: impl Fn(&str) -> bool) -> usize {
    let Ok(entries) = std::fs::read_dir(logs_dir) else {
        return 0;
    };
    let mut logs: Vec<(std::time::SystemTime, PathBuf)> = entries
        .filter_map(std::result::Result::ok)
        .map(|entry| entry.path())
        .filter(|path| {
            path.file_name()
                .and_then(|name| name.to_str())
                .is_some_and(&matches)
        })
        .filter_map(|path| {
            let modified = std::fs::metadata(&path).and_then(|m| m.modified()).ok()?;
            // A future mtime (clock skew) reads as protected: a skewed clock must not
            // turn a fresh log into a prune target.
            let fresh = modified.elapsed().map_or(true, |age| {
                age < std::time::Duration::from_secs(PRUNE_PROTECTION_SECS)
            });
            if fresh {
                return None;
            }
            Some((modified, path))
        })
        .collect();
    if logs.len() <= RETAINED_FILES {
        return 0;
    }
    logs.sort_by_key(|(modified, _)| *modified);
    let excess = logs.len() - RETAINED_FILES;
    let mut deleted = 0;
    for (_, path) in &logs {
        if deleted == excess {
            break;
        }
        if path == keep {
            continue;
        }
        let _ = std::fs::remove_file(path);
        deleted += 1;
    }
    deleted
}

fn worker_stderr_log_name(name: &str) -> bool {
    name.starts_with("worker-") && name.ends_with(".stderr.log")
}

fn socket_log_name(name: &str) -> bool {
    let stem = name
        .strip_suffix(".log.1")
        .or_else(|| name.strip_suffix(".log"))
        .unwrap_or("");
    stem.rsplit_once('.')
        .is_some_and(|(_, hash)| hash.len() == 8 && hash.bytes().all(|b| b.is_ascii_hexdigit()))
}

pub(crate) fn prune_socket_logs(agent_dir: &Path, socket_path: &Path) -> usize {
    let keep = crate::paths::daemon_log_path(socket_path, agent_dir);
    prune_retained(&crate::paths::logs_dir(agent_dir), &keep, socket_log_name)
}

/// Read the last [`TAIL_BYTES`] of a worker stderr log, with backtrace
/// blocks collapsed (see [`elide_backtraces`]) and the leading partial
/// line dropped so the tail starts on a line boundary (the Codex
/// `read_log_tail` shape). The read itself is bounded to [`SCAN_BYTES`]:
/// the not-ready error can fire while the worker is still running (the
/// auth-budget arm), and an unbounded read would let the worker's ongoing
/// stderr output grow the read without limit. Returns `Ok(None)` for a
/// missing or empty log.
///
/// # Errors
///
/// Returns an error when the log cannot be opened, inspected, or read and it exists.
fn read_tail(path: &Path) -> Result<Option<String>> {
    let mut file = match File::open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => {
            return Err(error)
                .with_context(|| format!("open worker stderr log {}", path.display()));
        }
    };
    let len = file
        .metadata()
        .with_context(|| format!("inspect worker stderr log {}", path.display()))?
        .len();
    if len == 0 {
        return Ok(None);
    }
    let start = len.saturating_sub(SCAN_BYTES);
    file.seek(SeekFrom::Start(start))
        .with_context(|| format!("seek worker stderr log {}", path.display()))?;
    let mut bytes = Vec::new();
    file.take(SCAN_BYTES)
        .read_to_end(&mut bytes)
        .with_context(|| format!("read worker stderr log {}", path.display()))?;
    if start > 0
        && let Some(newline) = bytes.iter().position(|byte| *byte == b'\n')
    {
        bytes.drain(..=newline);
    }
    let window = String::from_utf8_lossy(&bytes);
    let collapsed = elide_backtraces(&window, start > 0);
    let contents = last_whole_lines(collapsed.trim_end(), TAIL_BYTES);
    if contents.is_empty() {
        return Ok(None);
    }
    Ok(Some(contents.to_string()))
}

/// A backtrace section header: anyhow's `Stack backtrace:` (an error
/// returned from `main`) or std's `stack backtrace:` (a panic).
fn is_backtrace_header(line: &str) -> bool {
    matches!(line.trim(), "Stack backtrace:" | "stack backtrace:")
}

/// One backtrace frame line: indented, and either a numbered frame
/// (`   3: symbol`, `   3:     0x55d0 - symbol` under `full`) or its
/// source location (`      at src/main.rs:18:28`).
fn is_frame_line(line: &str) -> bool {
    let trimmed = line.trim_start();
    if trimmed.len() == line.len() {
        return false;
    }
    trimmed.starts_with("at ")
        || trimmed.split_once(':').is_some_and(|(index, _)| {
            !index.is_empty() && index.bytes().all(|byte| byte.is_ascii_digit())
        })
}

/// Collapse every backtrace section to its header plus one marker line,
/// so the tail shows the error instead of frames. Frames are only removed
/// under a header, so anyhow's `Caused by:` list (whose `    0: cause`
/// entries look like numbered frames) is never touched. `mid_file` says
/// the window starts partway into the log: frame lines that open it are
/// the remainder of a backtrace whose header fell outside the window, and
/// are collapsed too, but only when they include an `at` location line,
/// which a `Caused by:` list never has. std's trailing
/// `note: Some details are omitted, ...` hint goes with its block.
fn elide_backtraces(text: &str, mid_file: bool) -> String {
    fn marker(elided: usize) -> String {
        format!("[backtrace: {elided} lines elided; the full trace is in the log file]")
    }
    let mut out: Vec<String> = Vec::new();
    let mut lines = text.lines().peekable();
    if mid_file {
        let leading: Vec<&str> =
            std::iter::from_fn(|| lines.next_if(|line| is_frame_line(line))).collect();
        if leading
            .iter()
            .any(|line| line.trim_start().starts_with("at "))
        {
            out.push(marker(leading.len()));
        } else {
            out.extend(leading.into_iter().map(str::to_string));
        }
    }
    while let Some(line) = lines.next() {
        out.push(line.to_string());
        if !is_backtrace_header(line) {
            continue;
        }
        let mut elided = 0_usize;
        while lines.next_if(|line| is_frame_line(line)).is_some() {
            elided += 1;
        }
        if lines
            .next_if(|line| line.starts_with("note: Some details are omitted"))
            .is_some()
        {
            elided += 1;
        }
        if elided > 0 {
            out.push(format!("  {}", marker(elided)));
        }
    }
    out.join("\n")
}

/// The last `max_bytes` of `text`, starting on a line boundary: when the
/// text is longer, the leading partial line of the cut is dropped. A
/// single line longer than the cap keeps its last `max_bytes` (from the
/// next char boundary) rather than vanishing.
fn last_whole_lines(text: &str, max_bytes: u64) -> &str {
    let max = usize::try_from(max_bytes).unwrap_or(usize::MAX);
    if text.len() <= max {
        return text;
    }
    let cut = text.len() - max;
    // `\n` is ASCII, so the byte after it is always a char boundary.
    if let Some(newline) = text.as_bytes()[cut..]
        .iter()
        .position(|byte| *byte == b'\n')
    {
        return &text[cut + newline + 1..];
    }
    let start = (cut..=text.len())
        .find(|index| text.is_char_boundary(*index))
        .unwrap_or(text.len());
    &text[start..]
}

/// Attach the worker's captured stderr tail to a not-ready launch failure so
/// the error names the panic the supervisor only saw as silence. The base
/// headline stays first; an unreadable log degrades to a note.
pub(crate) fn not_ready_with_tail(base: anyhow::Error, log_path: &Path) -> anyhow::Error {
    match read_tail(log_path) {
        Ok(Some(tail)) => anyhow!(
            "{base}\n\nsession worker stderr ({}):\n{}",
            log_path.display(),
            tail.lines()
                .map(|line| format!("  {line}"))
                .collect::<Vec<_>>()
                .join("\n")
        ),
        Ok(None) => base,
        Err(error) => anyhow!("{base}\n\nfailed to read session worker stderr log: {error:#}"),
    }
}
