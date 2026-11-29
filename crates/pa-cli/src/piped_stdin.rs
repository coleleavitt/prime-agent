//! Piped-stdin read for the initial prompt: read a piped (non-terminal) stdin
//! without ever hanging a non-interactive boot.
//!
//! Workers and CI runners spawn this CLI with a stdin pipe they never write
//! to or close; the read gives up after an idle window a live producer resets.

use std::io::{IsTerminal as _, Read as _};
use std::sync::mpsc::{Receiver, RecvTimeoutError};
use std::time::Duration;

/// Env override for the no-input window, in milliseconds: `0` skips the read
/// entirely; values above the cap are clamped.
pub const STDIN_IDLE_TIMEOUT_MS_ENV: &str = "PI_STDIN_TIMEOUT_MS";

const DEFAULT_STDIN_IDLE_TIMEOUT_MS: u64 = 250;
const MAX_STDIN_IDLE_TIMEOUT_MS: u64 = 30_000;

/// Absent, empty, or non-numeric/negative values fall back to the
/// default; `0` opts out; the cap clamps.
pub fn resolve_stdin_idle_timeout_ms(raw: Option<&str>) -> u64 {
    let Some(raw) = raw.filter(|raw| !raw.is_empty()) else {
        return DEFAULT_STDIN_IDLE_TIMEOUT_MS;
    };
    match raw.parse::<u64>() {
        Ok(0) => 0,
        Ok(value) => value.min(MAX_STDIN_IDLE_TIMEOUT_MS),
        Err(_) => DEFAULT_STDIN_IDLE_TIMEOUT_MS,
    }
}

/// Read all content from a piped stdin without ever hanging the boot: TTY
/// stdin reads nothing, an empty read is `None`, a silent non-TTY stdin
/// gives up at the idle window with the stderr notice (the reader thread
/// parks on the stream).
pub fn read_piped_stdin(idle_timeout_ms: u64) -> Option<String> {
    if idle_timeout_ms == 0 || std::io::stdin().is_terminal() {
        return None;
    }
    let (sender, receiver) = std::sync::mpsc::channel::<Vec<u8>>();
    std::thread::spawn(move || {
        let mut stdin = std::io::stdin().lock();
        let mut buffer = [0u8; 8192];
        loop {
            match stdin.read(&mut buffer) {
                Ok(0) | Err(_) => break,
                Ok(read) => {
                    if sender.send(buffer[..read].to_vec()).is_err() {
                        break;
                    }
                }
            }
        }
    });
    let (data, idle_expired) = collect_from(&receiver, idle_timeout_ms);
    if idle_expired {
        eprintln!(
            "stdin did not close within {idle_timeout_ms}ms; continuing without waiting for more piped input"
        );
    }
    // Node decodes the stream as UTF-8 while reading (lossy on invalid
    // sequences) and returns `data.trim() || undefined`.
    let data = String::from_utf8_lossy(&data);
    let trimmed = data.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_string())
}

/// Drain chunks until EOF or the idle window lapses, returning whether the window
/// (not EOF) ended the read: a live producer resets it, only silence expires it.
fn collect_from(receiver: &Receiver<Vec<u8>>, idle_timeout_ms: u64) -> (Vec<u8>, bool) {
    let idle_window = Duration::from_millis(idle_timeout_ms);
    let mut data = Vec::new();
    loop {
        match receiver.recv_timeout(idle_window) {
            Ok(chunk) => data.extend_from_slice(&chunk),
            Err(RecvTimeoutError::Timeout) => return (data, true),
            Err(RecvTimeoutError::Disconnected) => return (data, false),
        }
    }
}
