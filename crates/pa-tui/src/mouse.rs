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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn click_counter_counts_runs_on_one_spot_within_the_window() {
        let start = std::time::Instant::now();
        let ms = |n| start + std::time::Duration::from_millis(n);
        let mut counter = ClickCounter::default();
        // Single, double, triple; a fourth press starts over.
        let counts: Vec<u8> = [0, 100, 200, 300]
            .into_iter()
            .map(|at| counter.register(ms(at), 5, 10))
            .collect();
        assert_eq!(counts, vec![1, 2, 3, 1]);
        // One column of drift still counts; two columns or another row does not.
        let mut counter = ClickCounter::default();
        assert_eq!(
            [
                counter.register(ms(0), 5, 10),
                counter.register(ms(50), 5, 11),
                counter.register(ms(100), 5, 13),
                counter.register(ms(150), 6, 13),
            ],
            [1, 2, 1, 1]
        );
        // A press after the window starts a new run, and reset breaks one.
        let mut counter = ClickCounter::default();
        counter.register(ms(0), 1, 1);
        assert_eq!(counter.register(ms(501), 1, 1), 1);
        counter.reset();
        assert_eq!(counter.register(ms(600), 1, 1), 1);
    }

    /// The production path the headless driver bypasses: crossterm parses `?1003` buttonless motion
    /// as `Moved`, and the live path flows through `from_crossterm` — the hover affordance's report
    /// must map through it, not drop.
    #[test]
    fn crossterm_moved_maps_to_the_buttonless_motion_report() {
        let event = crossterm::event::MouseEvent {
            kind: crossterm::event::MouseEventKind::Moved,
            column: 6,
            row: 8,
            modifiers: crossterm::event::KeyModifiers::NONE,
        };
        let report = from_crossterm(event).expect("the hover motion maps through");
        assert_eq!(report.button, BUTTON_NONE);
        assert!(report.motion);
        assert!(report.press);
        assert_eq!(report.x, 7);
        assert_eq!(report.y, 9);
    }

    #[test]
    fn decodes_a_wheel_up_press() {
        let event = parse_sgr_mouse_event("\x1b[<64;20;5M").expect("valid SGR report");
        assert_eq!(
            event,
            MouseEvent {
                button: WHEEL_UP,
                x: 20,
                y: 5,
                press: true,
                motion: false,
                shift: false,
                alt: false,
                ctrl: false,
            }
        );
    }

    #[test]
    fn decodes_a_wheel_down_press() {
        let event = parse_sgr_mouse_event("\x1b[<65;1;1M").expect("valid SGR report");
        assert_eq!(event.button, WHEEL_DOWN);
        assert!(is_wheel_down(&event));
        assert_eq!(wheel_scroll_delta(&event), Some(WHEEL_SCROLL_LINES));
        // A slow turn stays at one row per report; a fast spin ramps up, capped,
        // and a pause or a reversal starts over.
        let mut wheel = WheelAcceleration {
            last: None,
            streak: 0,
            speed: 1,
        };
        let start = std::time::Instant::now();
        let at = |ms: u64| start + std::time::Duration::from_millis(ms);
        assert_eq!(wheel.step(1, at(0)), 1);
        assert_eq!(wheel.step(1, at(500)), 1);
        let fast: Vec<isize> = (0..40).map(|n| wheel.step(1, at(1000 + n * 10))).collect();
        assert_eq!(fast[..5], [1, 1, 1, 1, 2]);
        assert_eq!(*fast.last().unwrap(), WHEEL_MAX_STEP);
        assert_eq!(wheel.step(-1, at(1400)), -1);
        wheel.speed = 3;
        assert_eq!(wheel.step(-1, at(2000)), -3);
    }

    #[test]
    fn decodes_a_release_report() {
        let event = parse_sgr_mouse_event("\x1b[<0;13;2m").expect("valid SGR report");
        assert_eq!(event.button, BUTTON_LEFT);
        assert!(!event.press);
        assert!(!is_wheel_up(&event) && !is_wheel_down(&event));
        assert_eq!(wheel_scroll_delta(&event), None);
    }

    #[test]
    fn strips_modifier_and_motion_bits_from_the_button_code() {
        // 32 (motion) + 4 (shift) + 64 (wheel up): a shift-dragged wheel turn
        // still reports the base wheel-up code.
        let event = parse_sgr_mouse_event("\x1b[<100;7;9M").expect("valid SGR report");
        assert_eq!(event.button, WHEEL_UP);
        assert!(event.motion);
        assert!(event.shift);
        assert!(!event.alt);
        assert!(!event.ctrl);
        assert!(is_wheel_up(&event));
    }

    #[test]
    fn decodes_ctrl_and_alt_modifiers() {
        // 16 (ctrl) + 8 (alt) + 1 (middle button).
        let event = parse_sgr_mouse_event("\x1b[<25;4;4M").expect("valid SGR report");
        assert_eq!(event.button, 1);
        assert!(event.ctrl);
        assert!(event.alt);
        assert!(!event.motion);
    }

    #[test]
    fn wheel_up_scrolls_three_lines_up() {
        let event = parse_sgr_mouse_event("\x1b[<64;10;10M").expect("valid SGR report");
        assert_eq!(wheel_scroll_delta(&event), Some(-1));
    }

    #[test]
    fn rejects_non_sgr_and_malformed_sequences() {
        assert_eq!(parse_sgr_mouse_event("\x1b[<64;20;5"), None);
        assert_eq!(parse_sgr_mouse_event("\x1b[<64;20M"), None);
        assert_eq!(parse_sgr_mouse_event("\x1b[<;20;5M"), None);
        assert_eq!(parse_sgr_mouse_event("\x1b[<64;0;5M"), None, "zero column");
        assert_eq!(parse_sgr_mouse_event("\x1b[<64;20;0M"), None, "zero row");
        assert_eq!(parse_sgr_mouse_event("\x1b[<64;20;5X"), None);
        assert_eq!(parse_sgr_mouse_event("hello"), None);

        assert!(is_mouse_sequence("\x1b[M abc"));
        assert_eq!(parse_sgr_mouse_event("\x1b[M abc"), None);
    }

    #[test]
    fn maps_crossterm_wheel_events() {
        let up = crossterm::event::MouseEvent {
            kind: crossterm::event::MouseEventKind::ScrollUp,
            column: 19,
            row: 4,
            modifiers: crossterm::event::KeyModifiers::SHIFT,
        };
        let event = from_crossterm(up).expect("wheel-up event");
        assert_eq!(event.button, WHEEL_UP);
        assert_eq!((event.x, event.y), (20, 5));
        assert!(event.press);
        assert!(event.shift);
        assert_eq!(wheel_scroll_delta(&event), Some(-1));

        let down = crossterm::event::MouseEvent {
            kind: crossterm::event::MouseEventKind::ScrollDown,
            column: 0,
            row: 0,
            modifiers: crossterm::event::KeyModifiers::NONE,
        };
        let event = from_crossterm(down).expect("wheel-down event");
        assert_eq!(event.button, WHEEL_DOWN);
        assert_eq!(wheel_scroll_delta(&event), Some(1));
    }

    #[test]
    fn maps_crossterm_left_button_reports() {
        let click = crossterm::event::MouseEvent {
            kind: crossterm::event::MouseEventKind::Down(crossterm::event::MouseButton::Left),
            column: 2,
            row: 2,
            modifiers: crossterm::event::KeyModifiers::NONE,
        };
        let event = from_crossterm(click).expect("left press");
        assert_eq!(event.button, BUTTON_LEFT);
        assert!(event.press);
        assert!(!event.motion);
        assert_eq!(wheel_scroll_delta(&event), None);

        let drag = crossterm::event::MouseEvent {
            kind: crossterm::event::MouseEventKind::Drag(crossterm::event::MouseButton::Left),
            column: 3,
            row: 2,
            modifiers: crossterm::event::KeyModifiers::NONE,
        };
        let event = from_crossterm(drag).expect("left drag");
        assert!(event.motion);

        let release = crossterm::event::MouseEvent {
            kind: crossterm::event::MouseEventKind::Up(crossterm::event::MouseButton::Left),
            column: 3,
            row: 2,
            modifiers: crossterm::event::KeyModifiers::NONE,
        };
        let event = from_crossterm(release).expect("left release");
        assert!(!event.press);

        let other = crossterm::event::MouseEvent {
            kind: crossterm::event::MouseEventKind::Down(crossterm::event::MouseButton::Right),
            column: 1,
            row: 1,
            modifiers: crossterm::event::KeyModifiers::NONE,
        };
        assert_eq!(from_crossterm(other), None);
    }

    #[test]
    fn recognizes_mouse_sequence_prefixes() {
        assert!(is_mouse_sequence("\x1b[<64;20;5M"));
        assert!(is_mouse_sequence("\x1b[M##"));
        assert!(!is_mouse_sequence("\x1b[A"));
        assert!(!is_mouse_sequence("plain text"));
    }
}
