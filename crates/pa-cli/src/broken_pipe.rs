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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_print_to_a_closed_pipe_is_a_broken_pipe_print() {
        assert!(is_broken_pipe_print(
            "failed printing to stdout: Broken pipe (os error 32)"
        ));
        assert!(is_broken_pipe_print(
            "failed printing to stderr: Broken pipe (os error 32)"
        ));
        assert!(!is_broken_pipe_print(
            "failed printing to stdout: No space left on device (os error 28)"
        ));
        assert!(!is_broken_pipe_print(
            "Broken pipe while writing the session"
        ));
        assert!(!is_broken_pipe_print("index out of bounds"));
    }

    /// The installed hook ends a broken-pipe print with status 141 and no
    /// report: run in a child copy of this test binary, whose stdout pipe
    /// is closed before it prints.
    #[test]
    fn a_print_to_a_closed_stdout_exits_141_without_a_report() {
        const CHILD_ENV: &str = "PA_CLI_BROKEN_PIPE_CHILD";
        if std::env::var_os(CHILD_ENV).is_some() {
            install();
            println!("ready");
            // Wait for the parent to close its end of the stdout pipe.
            let mut line = String::new();
            let _ = std::io::stdin().read_line(&mut line);
            for _ in 0..10_000 {
                println!("a line nobody reads");
            }
            std::process::exit(0);
        }
        let mut child = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "broken_pipe::tests::a_print_to_a_closed_stdout_exits_141_without_a_report",
                "--nocapture",
                "--test-threads=1",
            ])
            .env(CHILD_ENV, "1")
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        // Read past libtest's own header to the child's ready line, then
        // close the pipe and let the child print into it.
        let stdout = child.stdout.take().unwrap();
        let mut reader = std::io::BufRead::lines(std::io::BufReader::new(stdout));
        assert!(
            reader.any(|line| line.is_ok_and(|line| line == "ready")),
            "the child never got ready"
        );
        drop(reader);
        drop(child.stdin.take());
        let output = child.wait_with_output().unwrap();
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert_eq!(
            output.status.code(),
            Some(BROKEN_PIPE_EXIT_CODE),
            "{stderr}"
        );
        assert!(!stderr.contains("panicked"), "{stderr}");
    }
}
