//! Key identifiers and matching, ported from `packages/tui/src/keys.ts`. Input arrives as crossterm
//! events; we map them to the same string key ids the TS product uses ("ctrl+c", "shift+enter",
//! "alt+left", ...) so `KeybindingsManager` matching behaves identically. crossterm's parsed events
//! fold some encodings TS disambiguates on raw bytes; the mode-aware mappings follow TS where the
//! kitty protocol flag disambiguates, and the irreducible folds are documented divergences (see
//! `ctrl_char_id`, the term-enhanced-keys rows).

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::crossterm::event as ct;

pub type KeyId = String;

#[must_use]
pub fn key_event_to_id(key: &KeyEvent) -> Option<KeyId> {
    if key.kind == ct::KeyEventKind::Release || key.kind == ct::KeyEventKind::Repeat {
        // Release events are filtered (TS wantsKeyRelease opt-in); repeats behave as presses.
        if key.kind == ct::KeyEventKind::Release {
            return None;
        }
    }
    // TS ids support super/hyper/meta combos but no TS keybinding binds one, so a TS-keyed
    // binding never matches them. The prompt-editor keybind lane (2026-09-24, documented
    // divergence) binds the macOS Cmd keys: the kitty protocol delivers them as the SUPER
    // modifier, so a SUPER-modified key resolves to its `super+<key>` id. HYPER/META stay
    // undecoded: no binding names one and terminals never deliver the bits on their own.
    if key
        .modifiers
        .intersects(KeyModifiers::HYPER | KeyModifiers::META)
    {
        return None;
    }
    let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
    let alt = key.modifiers.contains(KeyModifiers::ALT);
    let shift = key.modifiers.contains(KeyModifiers::SHIFT);
    let super_key = key.modifiers.contains(KeyModifiers::SUPER);
    let base = match key.code {
        KeyCode::Char(c) => {
            if ctrl {
                return Some(ctrl_char_id(c, alt, shift, super_key));
            }
            if super_key {
                // The plain-super identity (macOS Cmd with kitty delivering it): `super+a`
                // select-all and `super+z` undo style bindings.
                let shift_prefix = if shift || c.is_ascii_uppercase() {
                    "shift+"
                } else {
                    ""
                };
                let alt_prefix = if alt { "alt+" } else { "" };
                let name = if c == ' ' {
                    "space".to_string()
                } else {
                    c.to_ascii_lowercase().to_string()
                };
                return Some(format!("{alt_prefix}{shift_prefix}super+{name}"));
            }
            if alt {
                if c == '\r' || c == '\n' {
                    return Some("alt+enter".into());
                }
                if c == ' ' {
                    return Some(modified_name("space", false, true, shift, false));
                }
                // rxvt-family alt+arrow encodings (TS `LEGACY_SEQUENCE_KEY_IDS`): those terminals
                // send ESC p/n/b/f for Option+Up/Down/Left/Right, and TS parseKey maps the byte
                // sequence before its alt+letter fallback. crossterm folds the bytes into the same
                // Char+ALT event a real alt+letter press produces, so the mapping is mode-aware:
                // only while the kitty protocol is inactive. The word-motion defaults carry
                // alt+b/alt+f alongside, so the visible behavior is unchanged.
                if !crate::enhanced_keys::kitty_active() {
                    match c {
                        'p' => return Some("alt+up".into()),
                        'n' => return Some("alt+down".into()),
                        'b' => return Some("alt+left".into()),
                        'f' => return Some("alt+right".into()),
                        // ESC + uppercase is the rxvt alt+shift+arrow encoding: TS matches the
                        // SHIFT+ALT uppercase event as the bare arrow identity only.
                        'B' if shift => return Some("alt+left".into()),
                        'F' if shift => return Some("alt+right".into()),
                        _ => {}
                    }
                }
                // Shift+alt+letter: the CSI-u alternate resolves to the produced uppercase
                // char with SHIFT cleared, and a legacy ESC+uppercase carries the SHIFT bit —
                // both are the TS `shift+alt+<letter>` identity.
                let prefix = if shift || c.is_ascii_uppercase() {
                    "shift+alt+"
                } else {
                    "alt+"
                };
                return Some(format!("{prefix}{}", c.to_ascii_lowercase()));
            }
            if c == '\r' || c == '\n' {
                if shift {
                    return Some("shift+enter".into());
                }
                return Some("enter".into());
            }
            if c == '\t' {
                return Some(if shift {
                    "shift+tab".into()
                } else {
                    "tab".into()
                });
            }
            if c == ' ' {
                // parseKey maps the raw space to the `space` key id; the printable
                // decoders (`decode_printable`) map it back for text surfaces.
                if shift {
                    return Some("shift+space".into());
                }
                return Some("space".into());
            }
            return Some(c.to_string());
        }
        // The super prefix keeps Cmd-modified keys their own identity
        // (unbound combos match nothing instead of falling through to the
        // bare action and submitting); ctrl and alt do the same.
        KeyCode::Enter => modified_name("enter", ctrl, alt, shift, super_key),
        KeyCode::Tab => modified_name("tab", ctrl, alt, shift, super_key),
        // A bare shift+backspace stays `backspace`.
        KeyCode::Backspace => modified_name("backspace", ctrl, alt, false, super_key),
        KeyCode::Esc => modified_name("escape", ctrl, alt, shift, super_key),
        KeyCode::Left => return Some(modified_name("left", ctrl, alt, shift, super_key)),
        KeyCode::Right => return Some(modified_name("right", ctrl, alt, shift, super_key)),
        KeyCode::Up => return Some(modified_name("up", ctrl, alt, shift, super_key)),
        KeyCode::Down => return Some(modified_name("down", ctrl, alt, shift, super_key)),
        KeyCode::Home => return Some(modified_name("home", ctrl, alt, shift, super_key)),
        KeyCode::End => return Some(modified_name("end", ctrl, alt, shift, super_key)),
        KeyCode::PageUp => return Some(modified_name("pageUp", ctrl, alt, shift, super_key)),
        KeyCode::PageDown => return Some(modified_name("pageDown", ctrl, alt, shift, super_key)),
        KeyCode::Delete => return Some(modified_name("delete", ctrl, alt, shift, super_key)),
        KeyCode::Insert => return Some(modified_name("insert", ctrl, alt, shift, super_key)),
        KeyCode::F(n) => return Some(modified_name(&format!("f{n}"), ctrl, alt, shift, super_key)),
        // With alt this is also the merged meta-wrapped `ESC ESC [ Z`
        // (Option+Shift+Tab with option-as-meta): TS's double-ESC branch
        // strips alt and matches the rest, so the identity keeps the ALT.
        KeyCode::BackTab => return Some(modified_name("tab", ctrl, alt, true, super_key)),
        KeyCode::Null
        | KeyCode::CapsLock
        | KeyCode::ScrollLock
        | KeyCode::NumLock
        | KeyCode::PrintScreen
        | KeyCode::Pause
        | KeyCode::Menu
        | KeyCode::KeypadBegin
        | KeyCode::Modifier(_)
        | KeyCode::Media(_) => {
            return None;
        }
    };
    Some(base)
}

/// The ctrl-modified character identities (TS parseKey/formatParsedKey):
///
/// - Shift+ctrl/alt+letter: the kitty CSI-u shifted alternate resolves to the produced uppercase
///   char with SHIFT cleared by crossterm's parser, the no-alternate form keeps the SHIFT bit; both
///   report the TS `shift+ctrl+<letter>` identity.
/// - Raw LF: crossterm parses it as Ctrl+J because the app runs raw mode. TS maps `\n` to
///   shift+enter while the kitty protocol is active (Ghostty's `shift+enter=text:\n` mapping)
///   and to enter otherwise. A real Ctrl+J under kitty inserts the newline (TS leaves the CSI-u
///   Ctrl+J unbound — documented divergence).
/// - The xterm 0x1c-0x1f control-byte complement: crossterm folds it into `Char('4'..='7') + CTRL`,
///   but TS keeps the literal ids (`\x1d` is "ctrl+]", `\x1f` is "ctrl+-"); the remap stays
///   legacy-only, because under kitty the same events are the real CSI-u ctrl+digit keys.
/// - Raw BS (0x08): crossterm folds it into Ctrl+H. TS parseKey reads the byte as Ctrl+Backspace
///   on Windows Terminal (which sends it for that chord) and as plain Backspace elsewhere (legacy
///   terminals and tmux setups send it for Backspace); legacy-only, because under kitty Ctrl+H
///   and Ctrl+Backspace arrive as their own CSI-u keys.
fn ctrl_char_id(c: char, alt: bool, shift: bool, super_key: bool) -> String {
    let lower = c.to_ascii_lowercase();
    let shifted = shift || c.is_ascii_uppercase();
    let super_prefix = if super_key { "super+" } else { "" };
    let name = if lower == ' ' {
        "space".to_string()
    } else {
        lower.to_string()
    };
    if shifted {
        return if alt {
            format!("shift+ctrl+alt+{super_prefix}{name}")
        } else {
            format!("shift+ctrl+{super_prefix}{name}")
        };
    }
    if !alt && lower == 'j' {
        return if super_key {
            if crate::enhanced_keys::kitty_active() {
                "shift+super+enter".to_string()
            } else {
                "super+enter".to_string()
            }
        } else if crate::enhanced_keys::kitty_active() {
            "shift+enter".to_string()
        } else {
            "enter".to_string()
        };
    }
    if alt {
        return format!("ctrl+alt+{super_prefix}{name}");
    }
    if !crate::enhanced_keys::kitty_active() {
        match lower {
            'h' if !super_key => {
                return if windows_terminal_session(|name| std::env::var_os(name)) {
                    "ctrl+backspace".to_string()
                } else {
                    "backspace".to_string()
                };
            }
            '4' => return "ctrl+\\".to_string(),
            '5' => return "ctrl+]".to_string(),
            '7' => return "ctrl+-".to_string(),
            _ => {}
        }
    }
    format!("ctrl+{super_prefix}{name}")
}

/// TS `isWindowsTerminalSession`: Windows Terminal sets `WT_SESSION`; an SSH hop means the
/// keys come from whatever terminal the remote user runs.
fn windows_terminal_session(var: impl Fn(&str) -> Option<std::ffi::OsString>) -> bool {
    var("WT_SESSION").is_some_and(|value| !value.is_empty())
        && ["SSH_CONNECTION", "SSH_CLIENT", "SSH_TTY"]
            .iter()
            .all(|name| var(name).is_none_or(|value| value.is_empty()))
}

fn modified_name(name: &str, ctrl: bool, alt: bool, shift: bool, super_key: bool) -> String {
    let mut s = String::new();
    if shift {
        s.push_str("shift+");
    }
    if ctrl {
        s.push_str("ctrl+");
    }
    if alt {
        s.push_str("alt+");
    }
    if super_key {
        s.push_str("super+");
    }
    s.push_str(name);
    s
}

/// Repeated escape presses arrive as separate events; TS splits combined data. Kept for
/// API parity with CustomEditor.splitRepeatedKeybinding.
#[must_use]
pub fn split_repeated(data: &[KeyId], keybinding_id: &str) -> Option<Vec<KeyId>> {
    let hits: Vec<KeyId> = data
        .iter()
        .filter(|k| k.as_str() == keybinding_id)
        .cloned()
        .collect();
    if hits.len() > 1 { Some(hits) } else { None }
}
