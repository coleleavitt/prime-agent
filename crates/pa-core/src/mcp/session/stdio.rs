//! A stdio MCP server process: spawned in its own process group with the
//! environment it is configured to see, its stderr drained into a bounded
//! tail, and reaped as a tree (gracefully first) when its connection closes
//! or is dropped.

use std::time::Duration;

use super::connect::StdioLaunch;
use super::diagnostic::StderrTail;
use super::error::{McpErrorKind, McpSessionError};
use crate::platform::process as platform_process;

/// How long a server may take to exit once its stdin closes before its
/// process tree is killed.
const GRACEFUL_EXIT: Duration = Duration::from_secs(2);

pub(crate) struct StdioChild {
    child: tokio::process::Child,
    pid: Option<u32>,
    pub(crate) stderr: StderrTail,
    reaped: bool,
}

impl StdioChild {
    /// Spawn `launch`; returns the child and its stdout/stdin pipes.
    ///
    /// # Errors
    ///
    /// `FileNotFoundError` / `PermissionError` / `OSError` for a command
    /// that cannot start.
    pub(crate) fn spawn(
        launch: &StdioLaunch,
        sandbox: Option<&crate::os_sandbox::SessionSandbox>,
    ) -> Result<
        (
            Self,
            tokio::process::ChildStdout,
            tokio::process::ChildStdin,
        ),
        McpSessionError,
    > {
        #[cfg(windows)]
        let program = resolve_windows_command(
            &launch.command,
            launch
                .env
                .iter()
                .find(|(key, _)| key.eq_ignore_ascii_case("PATH"))
                .map(|(_, value)| value.as_str()),
            std::env::var("PATHEXT").ok().as_deref(),
            &launch.cwd,
            std::path::Path::is_file,
        );
        #[cfg(not(windows))]
        let program = launch.command.clone();
        // A resolved `.cmd`/`.bat` runs through `cmd.exe /c`: std's Windows
        // spawn does that itself, quoting each argument for cmd (and refusing
        // one it cannot quote safely).
        // Under the session's OS sandbox the server is confined like the
        // kernel: the cwd writable under `workspace-write`, its temp dir in
        // every mode. A sandbox this machine cannot enforce refuses the spawn.
        let mut command = match sandbox {
            Some(sandbox) => {
                let tmpdir = launch
                    .env
                    .iter()
                    .find(|(key, _)| key == "TMPDIR")
                    .map(|(_, value)| value.as_str());
                sandbox
                    .command(
                        &program,
                        &launch.cwd,
                        vec![crate::os_sandbox::temp_dir_for(tmpdir)],
                    )
                    .map_err(|error| McpSessionError::runtime(error.to_string()))?
            }
            None => std::process::Command::new(&program),
        };
        command
            .args(&launch.args)
            .current_dir(&launch.cwd)
            .env_clear()
            .envs(launch.env.iter().map(|(key, value)| (key, value)))
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped());
        // Its own group: closing the connection reaps everything it spawned.
        platform_process::set_new_process_group(&mut command);
        let mut command = tokio::process::Command::from(command);
        command.kill_on_drop(true);
        let mut child = command
            .spawn()
            .map_err(|error| spawn_error(&launch.command, &error))?;
        let pid = child.id();
        let stderr = StderrTail::default();
        if let Some(pipe) = child.stderr.take() {
            stderr.drain(pipe);
        }
        let (Some(stdout), Some(stdin)) = (child.stdout.take(), child.stdin.take()) else {
            return Err(McpSessionError::runtime("MCP stdio pipes are unavailable"));
        };
        Ok((
            Self {
                child,
                pid,
                stderr,
                reaped: false,
            },
            stdout,
            stdin,
        ))
    }

    /// Wait (bounded) for the server to exit on its own (its stdin is
    /// closed), then kill whatever is left of its process tree.
    pub(crate) async fn shutdown(mut self) {
        if tokio::time::timeout(GRACEFUL_EXIT, self.child.wait())
            .await
            .is_err()
        {
            self.kill_tree();
            let _ = self.child.kill().await;
        }
        // Descendants the leader left behind in its group.
        if let Some(pid) = self.pid {
            let _ =
                platform_process::signal_process_group(pid as i32, platform_process::Signal::Kill);
        }
        self.reaped = true;
    }

    fn kill_tree(&self) {
        if let Some(pid) = self.pid {
            let _ = platform_process::kill_process_group_or_pid(pid as i32);
        }
    }

    /// True once the server process exited.
    pub(crate) fn has_exited(&mut self) -> bool {
        !matches!(self.child.try_wait(), Ok(None))
    }
}

impl Drop for StdioChild {
    fn drop(&mut self) {
        if !self.reaped {
            self.kill_tree();
        }
    }
}

/// Script extensions tried after `PATHEXT` (the Python SDK's fallback list,
/// minus `.ps1`, which no process spawn can run directly).
#[cfg(windows)]
const WINDOWS_SCRIPT_FALLBACKS: [&str; 3] = [".cmd", ".bat", ".exe"];

/// Resolve a stdio server command to the file Windows can spawn, as the
/// in-kernel client (the Python SDK's `get_windows_executable_command`) did:
/// `npx` becomes `C:\...\npx.cmd`. The `PATHEXT` candidates are searched
/// across `path` (the server's own `PATH`, `;`-separated) first, then the
/// script fallbacks; an extensionless file never matches (npm installs a
/// POSIX `npx` script next to `npx.cmd`). A command with a directory part is
/// probed where it points (relative to `cwd`, returned joined so the
/// spawn does not re-resolve it against the host's own directory). The current directory is not
/// searched: a planted executable there must not win. Unresolved, the
/// command is returned as given.
#[cfg(windows)]
fn resolve_windows_command(
    command: &str,
    path: Option<&str>,
    pathext: Option<&str>,
    cwd: &std::path::Path,
    is_file: impl Fn(&std::path::Path) -> bool,
) -> String {
    let has_extension = |name: &str| std::path::Path::new(name).extension().is_some();
    // Pass one is the SDK's `shutil.which(command)` (PATHEXT); pass two its
    // per-extension fallbacks. Each pass walks `path` in order.
    let pathext: Vec<String> = platform_process::windows_executable_candidates(command, pathext)
        .into_iter()
        .filter(|candidate| has_extension(candidate))
        .collect();
    let fallbacks: Vec<Vec<String>> = WINDOWS_SCRIPT_FALLBACKS
        .iter()
        .map(|extension| vec![format!("{command}{extension}")])
        .collect();
    let passes = std::iter::once(pathext).chain(fallbacks);
    if command.contains(['\\', '/', ':']) {
        return passes
            .flatten()
            .map(|candidate| cwd.join(candidate))
            .find(|candidate| is_file(candidate))
            .map_or_else(
                || command.to_string(),
                |candidate| candidate.to_string_lossy().into_owned(),
            );
    }
    let dirs: Vec<&str> = path
        .unwrap_or_default()
        .split(';')
        .map(str::trim)
        .filter(|dir| !dir.is_empty())
        .collect();
    for pass in passes {
        for dir in &dirs {
            for candidate in &pass {
                let full = std::path::Path::new(dir).join(candidate);
                if is_file(&full) {
                    return full.to_string_lossy().into_owned();
                }
            }
        }
    }
    command.to_string()
}

/// The in-kernel client's `OSError` for a command that cannot start
/// (`[Errno 2] No such file or directory: 'cmd'`).
fn spawn_error(command: &str, error: &std::io::Error) -> McpSessionError {
    let kind = match error.kind() {
        std::io::ErrorKind::NotFound => McpErrorKind::FileNotFound,
        std::io::ErrorKind::PermissionDenied => McpErrorKind::Permission,
        _ => McpErrorKind::Os,
    };
    let message = match error.raw_os_error() {
        Some(code) => {
            let text = error.to_string();
            let description = text
                .strip_suffix(&format!(" (os error {code})"))
                .unwrap_or(&text);
            format!("[Errno {code}] {description}: '{command}'")
        }
        None => error.to_string(),
    };
    McpSessionError::new(kind, message)
}
