//! SGR mouse-report decoding. Terminals with SGR tracking report clicks, wheel turns, and drags as
//! `ESC [ < cb ; cx ; cy (M|m)` (`M` press, `m` release). The low bits of `cb` carry modifiers and
//! a motion flag, so the base button code is the report with those bits cleared; everything
//! downstream reasons about the base code only.

/// A decoded SGR mouse report.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct MouseEvent {
    /// Base SGR button code with modifier and motion bits removed; wheel up/down are 64/65.
    pub button: u8,
    pub x: u16,
    pub y: u16,
    /// True for SGR `M` reports (press, wheel, or drag), false for release `m`.
    pub press: bool,
    pub motion: bool,
    pub shift: bool,
    pub alt: bool,
    pub ctrl: bool,
}

/// SGR wheel-up button code.
pub(crate) const WHEEL_UP: u8 = 64;
/// SGR wheel-down button code.
pub(crate) const WHEEL_DOWN: u8 = 65;
/// SGR left-button code.
pub(crate) const BUTTON_LEFT: u8 = 0;
/// SGR right-button code.
pub(crate) const BUTTON_RIGHT: u8 = 2;
/// SGR buttonless-motion code (`?1003` any-event tracking reports the mouse's position as base code
/// 3 with the motion bit and no button): the hover affordance's report.
pub(crate) const BUTTON_NONE: u8 = 3;

const MODIFIER_SHIFT: u32 = 4;
const MODIFIER_ALT: u32 = 8;
const MODIFIER_CTRL: u32 = 16;
const MOTION_BIT: u32 = 32;

/// Whether `sequence` is a mouse report (SGR `ESC [ <` or legacy X10 `ESC [ M`): both are terminal
/// noise downstream, so callers consume them even when tracking is disabled.
pub(crate) fn is_mouse_sequence(sequence: &str) -> bool {
    sequence.starts_with("\x1b[<") || sequence.starts_with("\x1b[M")
}

/// Decode an SGR mouse report; `None` for anything that is not a complete
/// `ESC [ < cb ; cx ; cy (M|m)` sequence.
pub(crate) fn parse_sgr_mouse_event(sequence: &str) -> Option<MouseEvent> {
    let rest = sequence.strip_prefix("\x1b[<")?;
    let final_byte = rest.as_bytes().last()?;
    if !matches!(final_byte, b'M' | b'm') {
        return None;
    }
    let numbers = rest[..rest.len() - 1].split(';').collect::<Vec<_>>();
    if numbers.len() != 3 {
        return None;
    }
    let raw = numbers[0].parse::<u32>().ok()?;
    let x = numbers[1].parse::<u16>().ok()?;
    let y = numbers[2].parse::<u16>().ok()?;
    // x/y are one-based in the report; a zero column/row is malformed.
    if x == 0 || y == 0 {
        return None;
    }
    Some(MouseEvent {
        button: (raw & !(MODIFIER_SHIFT | MODIFIER_ALT | MODIFIER_CTRL | MOTION_BIT)) as u8,
        x,
        y,
        press: *final_byte == b'M',
        motion: (raw & MOTION_BIT) != 0,
        shift: (raw & MODIFIER_SHIFT) != 0,
        alt: (raw & MODIFIER_ALT) != 0,
        ctrl: (raw & MODIFIER_CTRL) != 0,
    })
}

pub(crate) fn is_wheel_up(event: &MouseEvent) -> bool {
    event.press && event.button == WHEEL_UP
}

pub(crate) fn is_wheel_down(event: &MouseEvent) -> bool {
    event.press && event.button == WHEEL_DOWN
}

/// The transcript delta for a wheel turn, `None` for other presses.
pub(crate) fn wheel_scroll_delta(event: &MouseEvent) -> Option<isize> {
    if is_wheel_up(event) {
        Some(-WHEEL_SCROLL_LINES)
    } else if is_wheel_down(event) {
        Some(WHEEL_SCROLL_LINES)
    } else {
        None
    }
}

/// One transcript row per wheel report (upstream #887). TS v0.9.8 hardcoded three (not
/// configurable), which jumps on terminals and trackpads that send several reports per notch.
const WHEEL_SCROLL_LINES: isize = 1;

/// Wheel reports closer together than this continue one scroll gesture.
const WHEEL_GESTURE_GAP: std::time::Duration = std::time::Duration::from_millis(60);
/// Reports in one gesture before the step grows by a row.
const WHEEL_RAMP_REPORTS: u32 = 4;
/// The largest step acceleration reaches (rows per report, before the speed).
const WHEEL_MAX_STEP: isize = 6;
/// The scroll-speed multiplier's environment knob (1 to 20, default 1; Claude
/// Code's `CLAUDE_CODE_SCROLL_SPEED`).
pub(crate) const SCROLL_SPEED_ENV: &str = "PRIME_AGENT_SCROLL_SPEED";

/// Wheel acceleration (Claude Code's ramp): a slow turn moves one row per
/// report, as upstream #887 settled, while a fast continuous spin in one
/// direction grows the step, so long transcripts are quick to cross.
#[derive(Debug)]
pub(crate) struct WheelAcceleration {
    last: Option<(std::time::Instant, isize)>,
    streak: u32,
    speed: isize,
}

impl Default for WheelAcceleration {
    fn default() -> Self {
        let speed = std::env::var(SCROLL_SPEED_ENV)
            .ok()
            .and_then(|value| value.trim().parse::<isize>().ok())
            .map_or(1, |speed| speed.clamp(1, 20));
        Self {
            last: None,
            streak: 0,
            speed,
        }
    }
}

impl WheelAcceleration {
    /// The rows one wheel report at `now` scrolls, signed like `direction`.
    pub(crate) fn step(&mut self, direction: isize, now: std::time::Instant) -> isize {
        let continues = self.last.is_some_and(|(at, last_direction)| {
            last_direction == direction && now.saturating_duration_since(at) <= WHEEL_GESTURE_GAP
        });
        self.streak = if continues { self.streak + 1 } else { 0 };
        self.last = Some((now, direction));
        let step = (1 + (self.streak / WHEEL_RAMP_REPORTS) as isize).min(WHEEL_MAX_STEP);
        direction * step * self.speed
    }
}

/// The multi-click window: a press within this long of the previous one, on the same row and
/// within [`MULTI_CLICK_SLOP_COLS`], continues the click run (the common desktop double-click
/// default).
pub(crate) const MULTI_CLICK_INTERVAL: std::time::Duration = std::time::Duration::from_millis(500);
/// How far (in columns) a follow-up press may drift and still count as the same spot.
const MULTI_CLICK_SLOP_COLS: usize = 1;

/// Counts consecutive plain left presses on one spot (upstream #1089): 1 a single click, 2 a
/// double click (word selection), 3 a triple click (line selection); a fourth press starts over.
#[derive(Debug, Default)]
pub(crate) struct ClickCounter {
    last: Option<(std::time::Instant, usize, usize, u8)>,
}

impl ClickCounter {
    /// Register a plain press at `(row, col)` and return its click count.
    pub(crate) fn register(&mut self, at: std::time::Instant, row: usize, col: usize) -> u8 {
        let count = match self.last {
            Some((previous, last_row, last_col, count))
                if count < 3
                    && last_row == row
                    && last_col.abs_diff(col) <= MULTI_CLICK_SLOP_COLS
                    && at.saturating_duration_since(previous) <= MULTI_CLICK_INTERVAL =>
            {
                count + 1
            }
            _ => 1,
        };
        self.last = Some((at, row, col, count));
        count
    }

    /// Forget the run: a drag, a press elsewhere (a modified press, a wheel turn), or a key press
    /// breaks it.
    pub(crate) fn reset(&mut self) {
        self.last = None;
    }
}

/// A report read back from a crossterm mouse event: wheel turns, left-button presses, drags,
/// releases, and the buttonless motion of `?1003` tracking (crossterm's `Moved` — operator
/// directive 2026-09-26). `None` for other buttons: those reports are consumed at the source
/// without a dispatch.
pub(crate) fn from_crossterm(event: crossterm::event::MouseEvent) -> Option<MouseEvent> {
    let (button, press, motion) = match event.kind {
        crossterm::event::MouseEventKind::ScrollUp => (WHEEL_UP, true, false),
        crossterm::event::MouseEventKind::ScrollDown => (WHEEL_DOWN, true, false),
        crossterm::event::MouseEventKind::Down(crossterm::event::MouseButton::Left) => {
            (BUTTON_LEFT, true, false)
        }
        crossterm::event::MouseEventKind::Up(crossterm::event::MouseButton::Left) => {
            (BUTTON_LEFT, false, false)
        }
        crossterm::event::MouseEventKind::Drag(crossterm::event::MouseButton::Left) => {
            (BUTTON_LEFT, true, true)
        }
        crossterm::event::MouseEventKind::Moved => (BUTTON_NONE, true, true),
        _ => return None,
    };
    Some(MouseEvent {
        button,
        // crossterm reports zero-based cells; SGR coordinates are 1-based.
        x: event.column + 1,
        y: event.row + 1,
        press,
        motion,
        shift: event
            .modifiers
            .contains(crossterm::event::KeyModifiers::SHIFT),
        alt: event
            .modifiers
            .contains(crossterm::event::KeyModifiers::ALT),
        ctrl: event
            .modifiers
            .contains(crossterm::event::KeyModifiers::CONTROL),
    })
}
