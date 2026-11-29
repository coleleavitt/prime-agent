//! Desktop notifications (codex's `notifications`): when a turn finishes, an
//! action waits for approval, or the agent asks a question while you are in
//! another window, the terminal posts a desktop notification.
//!
//! The terminal reports focus (`?1004`); a notification is sent only while it
//! is unfocused (`PRIME_AGENT_TUI_NOTIFY=always` sends it regardless, `off`
//! never). The method follows the terminal: OSC 9 for Ghostty, `iTerm2`, kitty,
//! `WezTerm` and Warp, OSC 777 for foot, a bell elsewhere
//! (`PRIME_AGENT_TUI_NOTIFY_METHOD=osc9|osc777|bel` overrides). Inside tmux the
//! sequence rides a DCS passthrough. Bytes go out with the next frame's flush,
//! never a paint-path wait of their own.

use std::io::{IsTerminal, Write};
use std::sync::atomic::{AtomicBool, Ordering};

/// `off` never notifies, `always` notifies even while focused; unset or
/// anything else notifies while the terminal is unfocused.
pub(crate) const NOTIFY_ENV: &str = "PRIME_AGENT_TUI_NOTIFY";
/// `osc9`, `osc777` or `bel` instead of the terminal's default.
pub(crate) const METHOD_ENV: &str = "PRIME_AGENT_TUI_NOTIFY_METHOD";
/// Focus reporting on and off (`?1004`).
pub(crate) const ENABLE_FOCUS_REPORTING: &[u8] = b"\x1b[?1004h";
pub(crate) const DISABLE_FOCUS_REPORTING: &[u8] = b"\x1b[?1004l";
/// Ghostty copies the body into a 255-byte buffer (codex's note).
const BODY_BYTES: usize = 240;

static FOCUSED: AtomicBool = AtomicBool::new(true);

/// The terminal reported a focus change.
pub(crate) fn set_focused(focused: bool) {
    FOCUSED.store(focused, Ordering::Relaxed);
}

/// How a notification is written.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Method {
    Osc9,
    Osc777,
    Bel,
}

fn method_for(term_program: &str, term: &str, kitty: bool) -> Method {
    let program = term_program.to_ascii_lowercase();
    if ["ghostty", "iterm.app", "wezterm", "warpterminal"].contains(&program.as_str())
        || kitty
        || term.contains("kitty")
        || term.contains("ghostty")
    {
        Method::Osc9
    } else if term.starts_with("foot") {
        Method::Osc777
    } else {
        Method::Bel
    }
}

fn method() -> Method {
    match std::env::var(METHOD_ENV)
        .map(|value| value.trim().to_ascii_lowercase())
        .as_deref()
    {
        Ok("osc9") => Method::Osc9,
        Ok("osc777") => Method::Osc777,
        Ok("bel") => Method::Bel,
        _ => method_for(
            &std::env::var("TERM_PROGRAM").unwrap_or_default(),
            &std::env::var("TERM").unwrap_or_default(),
            std::env::var_os("KITTY_WINDOW_ID").is_some(),
        ),
    }
}

/// The bytes that post `message` (control characters dropped, the body
/// capped), wrapped for tmux when `tmux`.
pub(crate) fn sequence(method: Method, message: &str, tmux: bool) -> String {
    let mut body: String = message
        .chars()
        .map(|c| match c {
            ';' if method == Method::Osc777 => '\u{ff1b}', // OSC 777 fields are `;`-separated
            c if c.is_control() => ' ',
            c => c,
        })
        .collect();
    if body.len() > BODY_BYTES {
        let mut end = BODY_BYTES;
        while !body.is_char_boundary(end) {
            end -= 1;
        }
        body.truncate(end);
        body.push('\u{2026}');
    }
    let sequence = match method {
        Method::Osc9 => format!("\x1b]9;{body}\x07"),
        Method::Osc777 => format!("\x1b]777;notify;prime-agent;{body}\x1b\\"),
        Method::Bel => "\x07".to_string(),
    };
    if tmux && method != Method::Bel {
        format!("\x1bPtmux;{}\x1b\\", sequence.replace('\x1b', "\x1b\x1b"))
    } else {
        sequence
    }
}

/// Whether a notification goes out now (the switch and the focus).
fn wanted() -> bool {
    match std::env::var(NOTIFY_ENV)
        .map(|value| value.trim().to_ascii_lowercase())
        .as_deref()
    {
        Ok("off" | "0" | "false" | "no") => false,
        Ok("always") => true,
        _ => !FOCUSED.load(Ordering::Relaxed),
    }
}

/// Post `message` as a desktop notification when wanted.
pub(crate) fn notify(message: &str) {
    if !wanted() || !std::io::stdout().is_terminal() {
        return;
    }
    let bytes = sequence(method(), message, std::env::var_os("TMUX").is_some());
    let _ = std::io::stdout().write_all(bytes.as_bytes());
}

/// A notification's text: `what`, then the first line of `detail` when it has one.
pub(crate) fn summary(what: &str, detail: Option<&str>) -> String {
    match detail.and_then(|detail| detail.lines().map(str::trim).find(|line| !line.is_empty())) {
        Some(line) => format!("{what}: {line}"),
        None => what.to_string(),
    }
}
