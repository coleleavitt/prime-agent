//! The opt-in inline render mode (`docs/tui-inline-mode.md`): instead of the alternate screen,
//! finished transcript entries are written into the terminal's native scrollback and only a live
//! region (the uncommitted entries, the loader, the dock) is redrawn below them, the way Codex and
//! Claude Code render. The view half (which entries are final) is `view::inline`; this module owns
//! the switch and the escape-sequence painter.

use std::io::Write;
use std::sync::atomic::{AtomicBool, Ordering};

use anyhow::Result;
use ratatui::Terminal;

use crate::Line;
use crate::view::AgentView;
use crate::view::inline::InlineBatch;

/// The environment override: `1` turns the inline mode on, `0` off, over the setting.
pub(crate) const ENV_SWITCH: &str = "PRIME_AGENT_TUI_INLINE";

/// Rows an inline surface of this process wrote into the scrollback: the next inline surface
/// (a session reopened through the agents view) clears them before committing its transcript.
static SCROLLBACK_OWNED: AtomicBool = AtomicBool::new(false);

/// An inline session surface owns the primary screen (the keyboard enhancements arm on it).
static SURFACE_ACTIVE: AtomicBool = AtomicBool::new(false);

/// The switch: the env override wins over the `terminal.inlineMode` setting.
pub(crate) fn resolve(setting: bool, env: Option<&std::ffi::OsStr>) -> bool {
    match env.and_then(std::ffi::OsStr::to_str).map(str::trim) {
        Some("1" | "true" | "on") => true,
        Some("0" | "false" | "off") => false,
        _ => setting,
    }
}

/// Whether a session surface renders inline.
pub(crate) fn enabled(settings: Option<&dyn crate::client_settings::ClientSettings>) -> bool {
    resolve(
        settings.is_some_and(crate::client_settings::ClientSettings::inline_mode),
        std::env::var_os(ENV_SWITCH).as_deref(),
    )
}

pub(crate) fn note_scrollback_owned() {
    SCROLLBACK_OWNED.store(true, Ordering::SeqCst);
}

pub(crate) fn scrollback_owned() -> bool {
    SCROLLBACK_OWNED.load(Ordering::SeqCst)
}

pub(crate) fn set_surface_active(active: bool) {
    SURFACE_ACTIVE.store(active, Ordering::SeqCst);
}

/// Whether an inline surface is mounted on the primary screen.
pub(crate) fn surface_active() -> bool {
    SURFACE_ACTIVE.load(Ordering::SeqCst)
}

/// The live region's paint bookkeeping. Positions are relative: the region starts on the row
/// the cursor stood on at the first paint and never exceeds the screen height, so a relative
/// cursor-up always reaches its top row.
#[derive(Debug, Default)]
pub(crate) struct InlinePainter {
    /// Rows of the live region on screen (0: nothing painted yet).
    live_rows: usize,
    /// The live-region row the cursor was left on.
    cursor_row: usize,
    /// The encoded rows painted last: an unchanged-height repaint rewrites only changed rows.
    painted: Vec<String>,
    size: Option<(u16, u16)>,
}

impl InlinePainter {
    /// Forget the painted rows (the next paint rewrites the whole region), keeping its position.
    pub(crate) fn invalidate(&mut self) {
        self.painted.clear();
    }

    fn move_to_top(&self, out: &mut String) {
        out.push('\r');
        if self.live_rows > 0 && self.cursor_row > 0 {
            csi(out, self.cursor_row, 'A');
        }
    }

    fn reset_position(&mut self) {
        self.live_rows = 0;
        self.cursor_row = 0;
        self.painted.clear();
    }

    /// Encode one paint: the batch's scrollback rows, then the live region, then the cursor.
    pub(crate) fn paint(
        &mut self,
        out: &mut String,
        size: (u16, u16),
        batch: &InlineBatch,
        live: &[Line],
        cursor: Option<(usize, usize)>,
        show_cursor: bool,
    ) {
        let resized = self.size.is_some_and(|previous| previous != size);
        self.size = Some(size);
        let encoded: Vec<String> = live.iter().map(crate::ansi::line_to_ansi_exact).collect();
        if batch.clear {
            // A replay: the terminal (scrollback included) restarts from the top-left.
            out.push_str("\x1b[H\x1b[2J\x1b[3J");
            self.reset_position();
        } else if resized && self.live_rows > 0 {
            // A resize can reflow the old live rows: relative moves are no longer trustworthy.
            out.push_str("\x1b[H\x1b[2J");
            self.reset_position();
        } else {
            self.move_to_top(out);
        }
        let mut row = 0usize;
        if batch.rows.is_empty() && encoded.len() == self.painted.len() && self.live_rows > 0 {
            // Same height, nothing committed: rewrite only the changed rows, moving down without
            // scrolling (`CSI B` stops at the region's existing rows).
            for (index, text) in encoded.iter().enumerate() {
                if self.painted[index] == *text {
                    continue;
                }
                if index > row {
                    csi(out, index - row, 'B');
                    row = index;
                }
                out.push_str("\r\x1b[2K");
                out.push_str(text);
            }
        } else {
            out.push_str("\r\x1b[J");
            for committed in &batch.rows {
                out.push_str(&crate::ansi::line_to_ansi_exact(committed));
                out.push_str("\r\n");
            }
            for (index, text) in encoded.iter().enumerate() {
                if index > 0 {
                    out.push_str("\r\n");
                }
                out.push_str(text);
            }
            row = encoded.len().saturating_sub(1);
        }
        self.live_rows = encoded.len();
        self.painted = encoded;
        let target = cursor.filter(|(cursor_row, _)| *cursor_row < self.live_rows);
        let target_row = target.map_or(row, |(cursor_row, _)| cursor_row);
        if target_row < row {
            csi(out, row - target_row, 'A');
        } else if target_row > row {
            csi(out, target_row - row, 'B');
        }
        match target {
            Some((_, col)) => csi(out, col + 1, 'G'),
            None => out.push('\r'),
        }
        self.cursor_row = target_row;
        out.push_str(if show_cursor && target.is_some() {
            "\x1b[?25h"
        } else {
            "\x1b[?25l"
        });
    }

    /// Erase the live region and leave the cursor at its top: the next paint starts fresh there.
    /// `committed` rows (the exit's last commit) are written in its place first.
    pub(crate) fn erase(&mut self, out: &mut String, committed: &[Line]) {
        self.move_to_top(out);
        out.push_str("\r\x1b[J");
        for row in committed {
            out.push_str(&crate::ansi::line_to_ansi_exact(row));
            out.push_str("\r\n");
        }
        self.reset_position();
    }
}

/// Paint one inline frame. A fullscreen overlay (the transcript overlay, onboarding) takes the
/// alternate screen and the fullscreen compose; closing it returns to the live region, which the
/// alternate screen's cursor restore kept in place.
///
/// # Errors
///
/// Returns `Err` when the terminal write fails.
pub(crate) fn draw(
    terminal: &mut Terminal<crate::hyperlinks::LinkBackend>,
    view: &mut AgentView,
) -> Result<()> {
    // The inline frames live on the primary screen: a forced exit has nothing to reprint.
    crate::exit_guard::forget_frame();
    let wants_fullscreen = view.inline_wants_fullscreen();
    let Some(state) = view.inline_state() else {
        return Ok(());
    };
    if wants_fullscreen {
        if !state.overlay {
            state.overlay = true;
            crate::altscreen::enter()?;
            terminal.clear()?;
        }
        let drawn = crate::app::draw_fullscreen(terminal, view);
        crate::exit_guard::forget_frame();
        return drawn;
    }
    if state.overlay {
        state.overlay = false;
        state.painter.invalidate();
        crate::altscreen::leave()?;
    }
    let area = terminal.size()?;
    let text = paint_text(view, area.width, area.height);
    let mut out = std::io::stdout();
    crossterm::queue!(out, crossterm::terminal::BeginSynchronizedUpdate)?;
    out.write_all(text.as_bytes())?;
    crossterm::queue!(out, crossterm::terminal::EndSynchronizedUpdate)?;
    out.flush()?;
    Ok(())
}

/// The bytes of one inline paint at `width` x `height`.
fn paint_text(view: &mut AgentView, width: u16, height: u16) -> String {
    let (w, h) = (usize::from(width), usize::from(height).max(1));
    let Some(batch) = view.inline_commit_batch(w, h, false) else {
        return String::new();
    };
    let (live, cursor) = view.render_inline_live(w, h);
    let show_cursor = view.show_hardware_cursor;
    let mut out = String::new();
    if let Some(state) = view.inline_state() {
        state.painter.paint(
            &mut out,
            (width, height),
            &batch,
            &live,
            cursor,
            show_cursor,
        );
    }
    out
}

/// The headless capture of an inline frame: the modeled scrollback (every committed row, in
/// order) followed by the live region, as plain text.
pub(crate) fn headless_text(view: &mut AgentView, width: u16, height: u16) -> String {
    let (w, h) = (usize::from(width), usize::from(height).max(1));
    let Some(batch) = view.inline_commit_batch(w, h, false) else {
        return String::new();
    };
    let (live, _) = view.render_inline_live(w, h);
    let Some(state) = view.inline_state() else {
        return String::new();
    };
    if batch.clear {
        state.headless_scrollback.clear();
    }
    state
        .headless_scrollback
        .extend(batch.rows.iter().map(crate::app::plain_row));
    let mut rows = state.headless_scrollback.clone();
    rows.extend(live.iter().map(crate::app::plain_row));
    rows.join("\n")
}

/// Hand the terminal away (a suspend, an external editor): the live region is erased, so the
/// shell's output starts where it stood, and the next paint starts a fresh region at the cursor.
pub(crate) fn release_live_region(view: &mut AgentView) {
    let Some(state) = view.inline_state() else {
        return;
    };
    let mut out = String::new();
    if state.overlay {
        state.overlay = false;
        let _ = crate::altscreen::leave();
    }
    state.painter.erase(&mut out, &[]);
    write_now(&out);
}

/// The surface's teardown. An exit commits every remaining entry (finished or not: the
/// transcript stays readable after the process ends) in place of the live region; a handoff to
/// the agents view only erases the region (the next surface owns the screen).
pub(crate) fn finish(view: &mut AgentView, handoff: bool) {
    let committed = if handoff {
        Vec::new()
    } else {
        let (width, height) = crossterm::terminal::size().unwrap_or((80, 24));
        view.inline_commit_batch(usize::from(width), usize::from(height).max(1), true)
            .map(|batch| batch.rows)
            .unwrap_or_default()
    };
    let Some(state) = view.inline_state() else {
        return;
    };
    if state.overlay {
        state.overlay = false;
        let _ = crate::altscreen::leave();
    }
    let mut out = String::new();
    state.painter.erase(&mut out, &committed);
    write_now(&out);
    set_surface_active(false);
}

/// Append `CSI <n> <final>` (a cursor move).
fn csi(out: &mut String, n: usize, final_byte: char) {
    out.push_str("\x1b[");
    out.push_str(&n.to_string());
    out.push(final_byte);
}

fn write_now(text: &str) {
    let mut out = std::io::stdout();
    let _ = out.write_all(text.as_bytes());
    let _ = out.flush();
}

#[cfg(test)]
mod tests {
    use super::{InlinePainter, resolve};
    use crate::Span;
    use crate::view::inline::InlineBatch;

    fn rows(texts: &[&str]) -> Vec<crate::Line> {
        texts.iter().map(|text| vec![Span::raw(*text)]).collect()
    }

    #[test]
    fn the_env_override_wins_over_the_setting() {
        assert!(!resolve(false, None));
        assert!(resolve(true, None));
        assert!(resolve(false, Some(std::ffi::OsStr::new("1"))));
        assert!(!resolve(true, Some(std::ffi::OsStr::new("0"))));
        assert!(resolve(true, Some(std::ffi::OsStr::new("maybe"))));
    }

    /// The first paint writes the committed rows, then the live rows; the cursor lands on the
    /// requested live cell.
    #[test]
    fn a_paint_appends_committed_rows_above_the_live_region() {
        let mut painter = InlinePainter::default();
        let mut out = String::new();
        let batch = InlineBatch {
            clear: false,
            rows: rows(&["user", "reply"]),
        };
        painter.paint(
            &mut out,
            (20, 10),
            &batch,
            &rows(&["loader", "> prompt"]),
            Some((1, 2)),
            false,
        );
        assert_eq!(
            out,
            "\r\r\x1b[Juser\r\nreply\r\nloader\r\n> prompt\x1b[3G\x1b[?25l"
        );
    }

    /// An unchanged frame writes no row; a one-row change rewrites only that row, reached from
    /// the region's top by relative moves.
    #[test]
    fn an_unchanged_height_repaint_rewrites_only_changed_rows() {
        let mut painter = InlinePainter::default();
        let mut out = String::new();
        let empty = InlineBatch::default();
        painter.paint(
            &mut out,
            (20, 10),
            &empty,
            &rows(&["a", "b", "c"]),
            None,
            false,
        );
        out.clear();
        painter.paint(
            &mut out,
            (20, 10),
            &empty,
            &rows(&["a", "b", "c"]),
            None,
            false,
        );
        assert_eq!(out, "\r\x1b[2A\r\x1b[?25l", "no row rewritten");
        out.clear();
        painter.paint(
            &mut out,
            (20, 10),
            &empty,
            &rows(&["a", "B", "c"]),
            None,
            false,
        );
        assert_eq!(out, "\r\x1b[1B\r\x1b[2KB\r\x1b[?25l");
    }

    /// A replay clears the terminal and the scrollback before re-committing.
    #[test]
    fn a_replay_clears_the_scrollback_first() {
        let mut painter = InlinePainter::default();
        let mut out = String::new();
        painter.paint(
            &mut out,
            (20, 10),
            &InlineBatch::default(),
            &rows(&["x"]),
            None,
            false,
        );
        out.clear();
        let batch = InlineBatch {
            clear: true,
            rows: rows(&["user"]),
        };
        painter.paint(&mut out, (30, 10), &batch, &rows(&["x"]), None, false);
        assert!(out.starts_with("\x1b[H\x1b[2J\x1b[3J"), "{out:?}");
        assert!(out.contains("user\r\nx"), "{out:?}");
    }

    /// Erasing goes back to the region's top, clears below, and writes the exit's last rows.
    #[test]
    fn erase_writes_the_last_commit_in_place_of_the_region() {
        let mut painter = InlinePainter::default();
        let mut out = String::new();
        painter.paint(
            &mut out,
            (20, 10),
            &InlineBatch::default(),
            &rows(&["a", "b"]),
            None,
            false,
        );
        out.clear();
        painter.erase(&mut out, &rows(&["tail"]));
        assert_eq!(out, "\r\x1b[1A\r\x1b[Jtail\r\n");
    }
}
