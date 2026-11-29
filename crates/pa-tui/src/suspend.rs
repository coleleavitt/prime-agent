//! Process-group suspend/resume (TS `handleCtrlZ` + its `SIGCONT` handler):
//! `app.suspend` hands the terminal to the shell (SIGINT ignored, TUI stopped,
//! process group SIGTSTP'd); the resume re-applies raw mode, the alternate screen,
//! and SGR mouse tracking, behind two small traits for unit-testable sequencing.

use anyhow::Result;

/// Whether this platform can suspend to the background at all. TS gates
/// `handleCtrlZ` on win32 and shows a status message instead.
pub(crate) fn supported() -> bool {
    cfg!(unix)
}

/// The signal operations of one suspend cycle.
pub(crate) trait SuspendSignals {
    /// Ignore SIGINT for the suspended window: a Ctrl+C at the shell
    /// prompt must not kill the backgrounded process.
    fn ignore_sigint(&mut self) -> Result<()>;
    /// Restore default SIGINT handling on resume, before the terminal
    /// is taken back.
    fn restore_sigint(&mut self) -> Result<()>;
    /// Stop the process group (TS `process.kill(0, "SIGTSTP")`): the
    /// process stops, and continues after SIGCONT.
    fn stop_process_group(&mut self) -> Result<()>;
}

/// The terminal handoff of one suspend cycle: `stop` hands the terminal
/// to the shell; `resume` takes it back after SIGCONT and re-applies
/// the modes.
pub(crate) trait SuspendTerminal {
    fn stop(&mut self) -> Result<()>;
    fn resume(&mut self) -> Result<()>;
}

/// Drive one suspend cycle (TS `handleCtrlZ`): SIGINT ignored, terminal
/// handed over, process group stopped; SIGCONT resumes inside this
/// function, restoring SIGINT and taking the terminal back. A failure
/// restores SIGINT without resuming.
pub(crate) fn suspend_cycle<S, T>(signals: &mut S, terminal: &mut T) -> Result<()>
where
    S: SuspendSignals,
    T: SuspendTerminal,
{
    signals.ignore_sigint()?;
    let outcome = terminal.stop().and_then(|()| signals.stop_process_group());
    // The SIGTSTP stops the process between the stop and this line, so
    // the restore and the resume below are the SIGCONT continuation.
    let _ = signals.restore_sigint();
    outcome?;
    terminal.resume()
}

/// The production signals: a real SIGINT disposition swap and a
/// process-group-wide SIGTSTP, through the pa-types platform wall.
pub(crate) struct ProcessSignals;

impl SuspendSignals for ProcessSignals {
    fn ignore_sigint(&mut self) -> Result<()> {
        pa_types::platform::process::ignore_sigint_for_suspend()
    }

    fn restore_sigint(&mut self) -> Result<()> {
        pa_types::platform::process::restore_default_sigint()
    }

    fn stop_process_group(&mut self) -> Result<()> {
        pa_types::platform::process::stop_own_process_group()
    }
}
