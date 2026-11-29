//! A closed stdout ends the command quietly. Rust ignores SIGPIPE, so a
//! `println!` into a pipe whose reader went away (`prime-agent prompt |
//! head`) panics with "failed printing to stdout: Broken pipe"; the panic
//! hook logged it as a `fatal_crash` (2026-11-22 15:28:22) and printed a
//! panic report. A shell pipeline expects the writer to stop silently, the
//! way a process killed by SIGPIPE does: status 141 (128 + 13), no output.

/// The exit status of a process that SIGPIPE ended (128 + 13).
pub const BROKEN_PIPE_EXIT_CODE: i32 = 141;

/// Whether `message` is std's panic for a print to a closed stdout or
/// stderr (`print!`/`println!`/`eprint!`/`eprintln!`).
#[must_use]
pub fn is_broken_pipe_print(message: &str) -> bool {
    (message.contains("failed printing to stdout") || message.contains("failed printing to stderr"))
        && (message.contains("Broken pipe") || message.contains("os error 32"))
}

/// The panic's message, when its payload is text.
fn panic_message<'a>(info: &'a std::panic::PanicHookInfo<'_>) -> Option<&'a str> {
    let payload = info.payload();
    payload
        .downcast_ref::<&str>()
        .copied()
        .or_else(|| payload.downcast_ref::<String>().map(String::as_str))
}

/// Install the hook ahead of the ones already installed (the crash record
/// included): a broken-pipe print exits with [`BROKEN_PIPE_EXIT_CODE`] and
/// nothing else runs; any other panic goes on to the previous hook.
pub fn install() {
    let previous = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        if panic_message(info).is_some_and(is_broken_pipe_print) {
            std::process::exit(BROKEN_PIPE_EXIT_CODE);
        }
        previous(info);
    }));
}
