//! Process-wide SGR mouse tracking state. The interactive session enables button-event tracking
//! (`?1002`), any-event motion (`?1003` — operator directive 2026-09-26, sanctioned divergence: TS
//! keeps `?1002` alone), and SGR encoding (`?1006`) while it owns the terminal, disabling all three
//! on exit; `?1002` stays set under `?1003`, so terminals that ignore the any-event mode keep the
//! native drag reports. Enabled blind: probing is not viable (tmux never answers DECRQM).

use std::io::{IsTerminal, Stdout, Write};
use std::sync::atomic::{AtomicBool, Ordering};

use anyhow::Result;

static ACTIVE: AtomicBool = AtomicBool::new(false);

/// Whether mouse reports are currently expected from the terminal.
pub(crate) fn active() -> bool {
    ACTIVE.load(Ordering::SeqCst)
}

/// Enable SGR mouse tracking (the sequence is written only when the mode is not already active); a
/// non-terminal stdout only records the state: no reports ever arrive on a pipe.
pub(crate) fn enable(out: &mut Stdout) -> Result<()> {
    if !ACTIVE.swap(true, Ordering::SeqCst) && out.is_terminal() {
        write_enable(out)?;
    }
    Ok(())
}

/// Disable SGR mouse tracking (a no-op when the mode is not active, so a teardown that runs after
/// another surface already disabled it cannot emit a stray reset).
pub(crate) fn disable(out: &mut Stdout) -> Result<()> {
    if ACTIVE.swap(false, Ordering::SeqCst) && out.is_terminal() {
        write_disable(out)?;
    }
    Ok(())
}

fn write_enable(out: &mut Stdout) -> Result<()> {
    // `?1003` adds the hover affordance's motion reports.

    out.write_all(b"\x1b[?1002h\x1b[?1003h\x1b[?1006h")?;
    out.flush()?;
    Ok(())
}

fn write_disable(out: &mut Stdout) -> Result<()> {
    out.write_all(b"\x1b[?1006l\x1b[?1003l\x1b[?1002l")?;
    out.flush()?;
    Ok(())
}
