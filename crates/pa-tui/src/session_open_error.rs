//! Descriptive session-open failures (operator-directed product improvement): when a session
//! refuses to open because another holder owns it, the error names the holder and suggests what to
//! do next. The TS refusal (`SessionAlreadyActiveError`) stops at the holder id; the Rust client
//! keeps that first line byte-identical and appends the holder's identity and next steps — a
//! sanctioned divergence.

use std::fmt::Write;
use std::path::Path;

use serde_json::Value;

/// The live session holding a session file (one roster row's fields).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionHolder {
    pub id: String,
    pub name: Option<String>,
    pub cwd: Option<String>,
    pub model: Option<String>,
}

/// Find the roster row currently hosting `session_path`: the first row whose
/// `sessionFile` canonicalizes to the same file; rows without a matching file are skipped.
#[must_use]
pub fn holder_from_roster(rows: &[Value], session_path: &Path) -> Option<SessionHolder> {
    let target = canonical_form(session_path);
    rows.iter().find_map(|row| {
        let file = row.get("sessionFile").and_then(Value::as_str)?;
        if canonical_form(Path::new(file)) != target {
            return None;
        }
        let id = row
            .get("activeSessionId")
            .or_else(|| row.get("id"))
            .and_then(Value::as_str)
            .filter(|id| !id.is_empty())?;
        Some(SessionHolder {
            id: single_line(id),
            name: row
                .get("sessionName")
                .and_then(Value::as_str)
                .filter(|name| !name.is_empty())
                .map(single_line),
            cwd: row.get("cwd").and_then(Value::as_str).map(single_line),
            // Live roster rows carry `model` as `{id, provider}` (the worker's
            // `get_state` summary); a display string is accepted for the mock/older shapes.
            model: row
                .get("model")
                .and_then(model_label)
                .as_deref()
                .map(single_line),
        })
    })
}

/// One roster-controlled field flattened to a single line: line breaks collapse to
/// spaces so a roster-controlled value cannot inject lines into the refusal text.
fn single_line(value: &str) -> String {
    // Every control character flattens (not only line breaks): a roster-controlled
    // value cannot smuggle ANSI/OSC sequences into the refusal text.
    value
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect()
}

/// The model label of a `model` roster field: a display string, or the `{id, provider}`
/// object's id (the provider only when no id rides).
fn model_label(model: &Value) -> Option<String> {
    match model {
        Value::String(label) => Some(label.clone()),
        Value::Object(map) => map
            .get("id")
            .and_then(Value::as_str)
            .or_else(|| map.get("provider").and_then(Value::as_str))
            .map(str::to_string),
        _ => None,
    }
}

/// The roster row for a known holder id (the daemon refusal already names it): a live row whose
/// active session id matches. The path-keyed lookup alone can miss when the caller's resume path
/// does not canonicalize against the process cwd (a relative path).
#[must_use]
pub fn holder_by_id(rows: &[Value], holder_id: &str) -> Option<SessionHolder> {
    rows.iter().find_map(|row| {
        let id = row
            .get("activeSessionId")
            .or_else(|| row.get("id"))
            .and_then(Value::as_str)
            .filter(|id| !id.is_empty())?;
        if id != holder_id {
            return None;
        }
        Some(SessionHolder {
            id: single_line(id),
            name: row
                .get("sessionName")
                .and_then(Value::as_str)
                .filter(|name| !name.is_empty())
                .map(single_line),
            cwd: row.get("cwd").and_then(Value::as_str).map(single_line),
            model: row
                .get("model")
                .and_then(model_label)
                .as_deref()
                .map(single_line),
        })
    })
}

pub fn roster_rows(data: &Value) -> &[Value] {
    data.get("sessions")
        .and_then(Value::as_array)
        .map_or(&[], Vec::as_slice)
}

/// The first line of the refusal: the TS `SessionAlreadyActiveError` message, byte-identical.
pub(crate) fn already_active_line(holder: &str, session_path: &Path) -> String {
    format!(
        "Session is already active in {holder}: {}",
        session_path.display()
    )
}

/// The suggested `--resume <holder>` argument, shell-quoted so a holder id the daemon or a roster
/// row controls can never break the suggested command. Unix: POSIX single quotes with the
/// embedded-quote escape. Windows: the CRT parser's backslash/quote rules plus cmd.exe's own
/// metacharacters (both documented in the arm below).
pub(crate) fn quoted_resume_arg(id: &str) -> String {
    #[cfg(windows)]
    {
        // Two parsers see a pasted command on Windows: the CRT argument parser (every backslash
        // doubles and every embedded quote escapes) and cmd.exe itself (every `"` toggles its quote
        // state, so each of cmd's separators is ^-escaped). The caret escapes FIRST: a later caret
        // pass would double the carets just inserted and un-escape the separators again.
        let cmd_escaped = id.replace('^', "^^");
        let cmd_escaped = ['&', '|', '<', '>']
            .iter()
            .fold(cmd_escaped, |escaped, metachar| {
                escaped.replace(*metachar, &format!("^{metachar}"))
            });
        format!(
            "--resume \"{}\"",
            cmd_escaped.replace('\\', "\\\\").replace('"', "\\\"")
        )
    }
    #[cfg(not(windows))]
    {
        format!("--resume '{}'", id.replace('\'', "'\\''"))
    }
}

/// The descriptive refusal for a holder the live roster identifies: the TS first line, then the
/// holder's identity and the next steps (attach to the live session instead of reopening the file).
#[must_use]
pub fn already_active_error(holder: &SessionHolder, session_path: &Path) -> String {
    let mut lines = vec![already_active_line(&holder.id, session_path)];
    let mut identity = format!("Holder: session {}", holder.id);
    if let Some(name) = &holder.name {
        let _ = write!(identity, " \u{201c}{name}\u{201d}");
    }
    if let Some(cwd) = &holder.cwd {
        let _ = write!(identity, " \u{b7} cwd {cwd}");
    }
    if let Some(model) = &holder.model {
        let _ = write!(identity, " \u{b7} model {model}");
    }
    lines.push(identity);
    lines.push(format!(
        "Attach to it instead: prime-agent {}",
        quoted_resume_arg(&holder.id)
    ));
    lines.push("Or wait: the file unlocks when that session exits.".to_string());
    lines.join("\n")
}

/// Decorate the daemon's ORIGINAL refusal for the interactive create path: the original message
/// stays verbatim (never reconstructed from a possibly-relative caller path), and the holder
/// guidance rides the SAME line.
#[must_use]
pub fn decorate_interactive_refusal(
    original: &str,
    holder: Option<SessionHolder>,
    owner: &str,
) -> String {
    let first = original.lines().next().unwrap_or(original);
    let guidance = match holder {
        Some(h) => {
            let mut identity = format!("Holder: session {}", h.id);
            if let Some(name) = &h.name {
                let _ = write!(identity, " \u{201c}{name}\u{201d}");
            }
            if let Some(cwd) = &h.cwd {
                let _ = write!(identity, " \u{b7} cwd {cwd}");
            }
            if let Some(model) = &h.model {
                let _ = write!(identity, " \u{b7} model {model}");
            }
            format!(
                "{identity} \u{b7} Attach instead: prime-agent {} \u{b7} The file unlocks when that session exits",
                quoted_resume_arg(&h.id)
            )
        }
        None if owner.starts_with("another process") => format!(
            "The holder is {owner} \u{b7} It unlocks when that process exits \u{b7} Browse live sessions: prime-agent agents"
        ),
        // A session-id holder the roster cannot see: "retry shortly" would be a false promise — no
        // worker on THIS daemon will ever answer that id — so the guidance names what the holder
        // can be and the two real ways around it.
        None => format!(
            "Holder: session {owner} (no worker on this daemon serves it - another daemon's worker or a leftover process holds the file) \u{b7} Restarting this daemon reaps same-socket leftovers \u{b7} The file unlocks when that process exits"
        ),
    };
    format!("{first} \u{b7} {guidance}")
}

/// The canonical form of a session path matching `pa_daemon::lease::canonical_session_path`
/// without pa-tui depending on pa-daemon.
fn canonical_form(path: &Path) -> std::path::PathBuf {
    match path.canonicalize() {
        Ok(canonical) => canonical,
        Err(_) => match path.parent().map(Path::canonicalize) {
            Some(Ok(parent)) => parent.join(path.file_name().unwrap_or_default()),
            _ => path.to_path_buf(),
        },
    }
}

/// The owner id named in a "Session is already active in {owner}: ..." refusal
/// (the lease error's first line); `None` for any other text.
#[must_use]
pub fn owner_from_refusal(message: &str) -> Option<String> {
    const PREFIX: &str = "Session is already active in ";
    const SUFFIX: &str = ": ";
    let start = message.find(PREFIX)? + PREFIX.len();
    let rest = &message[start..];
    let end = rest.find(SUFFIX)?;
    let owner = &rest[..end];
    (!owner.is_empty()).then(|| owner.to_string())
}
