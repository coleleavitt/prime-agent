//! The completion fence: the status script wrapped around every command and
//! the in-band completion marker read back from its output.
//!
//! The command's foreground status travels on a socket the child receives as
//! stdin (remapped to [`STATUS_FD`]), so `cmd &` does not hang the await: the
//! result is final at foreground completion, while the shell then `wait`s for
//! its background jobs and keeps the process group alive. A random marker
//! written to the output just before the status marks where the command's own
//! output ends; halves of the token travel separately so a passive echo of
//! the wrapper (`set -x`, `/proc/$$/cmdline`) never forms it.

use std::path::Path;

use memchr::memmem;

/// Child-side fd of the status channel. POSIX shells (notably dash) accept
/// only single-digit fds in redirections.
pub(crate) const STATUS_FD: u8 = 9;
/// Child-side duplicate of the output pipe the marker is written to.
pub(crate) const OUTPUT_FD: u8 = 8;
pub(crate) const COMPLETION_PREFIX: &[u8] = b"\x1eprime-agent-complete:";
pub(crate) const COMPLETION_SUFFIX: &[u8] = b"\x1f";

/// The default utility search path (`confstr(_CS_PATH)`), where `printf` is
/// resolved so a user function or alias named `command`/`printf` cannot
/// swallow the fence frames.
#[cfg(target_os = "macos")]
const SYSTEM_UTILITY_PATH: &str = "/usr/bin:/bin:/usr/sbin:/sbin";
#[cfg(not(target_os = "macos"))]
const SYSTEM_UTILITY_PATH: &str = "/bin:/usr/bin";

/// The `printf` the fence uses, so a user function or alias named `printf`
/// cannot swallow the fence frames: in bash and zsh the builtin, reached
/// through `builtin` (which skips functions; the backslash skips aliases) at
/// no process cost; in other shells the utility, slash-qualified when it can
/// be found and quoted, else `\command -p printf`. (The fence trusts the
/// shell's own `exec`, `set` and `wait` the same way it trusts `builtin`.)
fn fence_printf(shell: &Path) -> String {
    let name = shell
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or_default();
    if matches!(name, "bash" | "zsh") {
        return "\\builtin printf".to_string();
    }
    match crate::shell::which("printf", Some(SYSTEM_UTILITY_PATH)) {
        Some(path) if !path.to_string_lossy().contains('\'') => {
            format!("'{}'", path.to_string_lossy())
        }
        Some(_) | None => "\\command -p printf".to_string(),
    }
}

/// The script the shell runs for `command`: remap the status channel, wait for
/// the gate byte (sent once the pid is journaled), run the command with the
/// control fds closed, then write the marker and the status.
pub(crate) fn status_script(command: &str, token_a: &str, token_b: &str, shell: &Path) -> String {
    let emit = fence_printf(shell);
    format!(
        "exec {STATUS_FD}>&0 {OUTPUT_FD}>&1 0</dev/null\n\
         read -r _prime_agent_gate <&{STATUS_FD} || exit 127\n\
         {{\n\
         {command}\n\
         }} {OUTPUT_FD}>&- {STATUS_FD}>&-\n\
         __prime_status=$?\n\
         \\set +x\n\
         {emit} '\\036prime-agent-complete:%s%s\\037' '{token_a}' '{token_b}' >&{OUTPUT_FD} || exit \"$__prime_status\"\n\
         {emit} '%s\\n' \"$__prime_status\" >&{STATUS_FD}\n\
         exec {OUTPUT_FD}>&- {STATUS_FD}>&-\n\
         wait\n\
         exit \"$__prime_status\"\n"
    )
}

/// Finds the marker in the output stream, holding back a tail that could be
/// the start of a marker split across reads.
#[derive(Debug)]
pub(crate) struct MarkerScanner {
    finder: memmem::Finder<'static>,
    pending: Vec<u8>,
}

impl MarkerScanner {
    pub(crate) fn new(token: &str) -> Self {
        let mut marker = COMPLETION_PREFIX.to_vec();
        marker.extend_from_slice(token.as_bytes());
        marker.extend_from_slice(COMPLETION_SUFFIX);
        Self {
            finder: memmem::Finder::new(&marker).into_owned(),
            pending: Vec::new(),
        }
    }

    /// Feed one chunk read before the marker was seen: the bytes that are
    /// output now go to `output` (borrowed from `chunk` unless a held-back
    /// tail had to be joined), and the bytes after the marker come back once
    /// it is found.
    pub(crate) fn feed_into(
        &mut self,
        chunk: &[u8],
        output: impl FnOnce(&[u8]),
    ) -> Option<Vec<u8>> {
        let joined;
        let data: &[u8] = if self.pending.is_empty() {
            chunk
        } else {
            let mut held = std::mem::take(&mut self.pending);
            held.extend_from_slice(chunk);
            joined = held;
            &joined
        };
        let marker = self.finder.needle();
        if let Some(at) = self.finder.find(data) {
            output(&data[..at]);
            return Some(data[at + marker.len()..].to_vec());
        }
        let retained = held_back(data, marker);
        let (now, held) = data.split_at(data.len() - retained);
        self.pending = held.to_vec();
        output(now);
        None
    }

    /// The held-back bytes, released when the stream ends without a marker.
    pub(crate) fn take_pending(&mut self) -> Vec<u8> {
        std::mem::take(&mut self.pending)
    }
}

/// How many trailing bytes of `data` could start a marker that the next read
/// completes: the longest suffix that is a proper prefix of `marker`.
fn held_back(data: &[u8], marker: &[u8]) -> usize {
    let window = data.len().min(marker.len() - 1);
    let tail = &data[data.len() - window..];
    // The marker starts with a control byte that output rarely carries, so
    // almost every read is settled by one byte search.
    let Some(first) = memchr::memchr(marker[0], tail) else {
        return 0;
    };
    (1..=window - first)
        .rev()
        .find(|size| data.ends_with(&marker[..*size]))
        .unwrap_or(0)
}
