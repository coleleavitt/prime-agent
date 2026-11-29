//! The compositor's virtual pointer and keyboard, as the backend drives them.
//!
//! Input is focus-bound, never window-targeted: the backend focuses and
//! verifies the bound window first. The keyboard uploads our own xkb keymap
//! binding one keycode per keysym, so typing is layout-independent (every
//! character is typed through its own Unicode keysym, the approach `wtype`
//! uses).

use serde_json::json;

use crate::error::{Result, invalid};
use crate::keymap::{Modifier, ParsedChord};

/// Where the pointer maps: one output by name, in its logical size.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct PointerTarget {
    pub output: Option<String>,
    pub width: i32,
    pub height: i32,
}

/// One key to press and release with the given modifier mask held.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(crate) struct KeyStroke {
    pub keysym: String,
    pub modifiers: u32,
}

impl KeyStroke {
    pub(crate) fn plain(keysym: impl Into<String>) -> Self {
        Self {
            keysym: keysym.into(),
            modifiers: 0,
        }
    }
}

/// Which virtual-input managers the compositor offers this client.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Availability {
    pub pointer: bool,
    pub keyboard: bool,
}

/// The real modifier masks of the generated keymap (xkb types/compat "complete").
pub(crate) fn modifier_mask(modifier: Modifier) -> u32 {
    match modifier {
        Modifier::Shift => 1,
        Modifier::Ctrl => 4,
        Modifier::Alt => 8,
        Modifier::Cmd => 64,
    }
}

/// The keysym that types one character (a newline is Return, a tab Tab).
///
/// # Errors
///
/// `INVALID_ARGUMENT` for other control characters.
pub(crate) fn keysym_for_char(character: char) -> Result<String> {
    match character {
        '\n' => return Ok("Return".to_string()),
        '\t' => return Ok("Tab".to_string()),
        _ if character.is_ascii_alphanumeric() => return Ok(character.to_string()),
        _ => {}
    }
    let code = u32::from(character);
    if code < 0x20 || (0x7F..0xA0).contains(&code) {
        return Err(
            invalid(format!("cannot type control character U+{code:04X}"))
                .with_details(json!({"codepoint": code})),
        );
    }
    Ok(format!("U{code:04X}"))
}

/// One chord as a keysym plus the modifier mask of our keymap (cmd is the
/// Logo/super modifier).
pub(crate) fn chord_stroke(chord: &ParsedChord) -> Result<KeyStroke> {
    let keysym = if let Some(named) = crate::platform::x11::named_keysym(&chord.key) {
        named.to_string()
    } else {
        let mut characters = chord.key.chars();
        match (characters.next(), characters.next()) {
            (Some(only), None) => keysym_for_char(only)?,
            _ => chord.key.clone(),
        }
    };
    Ok(KeyStroke {
        keysym,
        modifiers: chord
            .modifiers
            .iter()
            .map(|&modifier| modifier_mask(modifier))
            .fold(0, |mask, bit| mask | bit),
    })
}

/// The xkb keycode of our first key; the evdev code sent is keycode - 8.
pub(crate) const FIRST_KEYCODE: usize = 9;
const MAX_KEYS_PER_KEYMAP: usize = 240;

/// An xkb keymap binding keycodes 9.. to one keysym each.
pub(crate) fn keymap_text(keysyms: &[String]) -> String {
    use std::fmt::Write;
    let last = FIRST_KEYCODE + keysyms.len().max(1) - 1;
    let mut codes = String::new();
    let mut symbols = String::new();
    for (index, keysym) in keysyms.iter().enumerate() {
        let _ = writeln!(codes, "<K{index}> = {};", FIRST_KEYCODE + index);
        let _ = writeln!(symbols, "key <K{index}> {{[ {keysym} ]}};");
    }
    format!(
        "xkb_keymap {{\nxkb_keycodes \"(unnamed)\" {{\nminimum = 8;\nmaximum = {};\n{codes}}};\n\
         xkb_types \"(unnamed)\" {{ include \"complete\" }};\n\
         xkb_compat \"(unnamed)\" {{ include \"complete\" }};\n\
         xkb_symbols \"(unnamed)\" {{\n{symbols}}};\n}};\n",
        last.max(9)
    )
}

/// Split strokes into runs whose distinct keysyms fit one keymap.
pub(crate) fn groups(strokes: &[KeyStroke]) -> Vec<&[KeyStroke]> {
    let mut groups = Vec::new();
    let mut start = 0;
    let mut seen: Vec<&str> = Vec::new();
    for (index, stroke) in strokes.iter().enumerate() {
        if !seen.contains(&stroke.keysym.as_str()) && seen.len() >= MAX_KEYS_PER_KEYMAP {
            groups.push(&strokes[start..index]);
            start = index;
            seen.clear();
        }
        if !seen.contains(&stroke.keysym.as_str()) {
            seen.push(&stroke.keysym);
        }
    }
    if start < strokes.len() {
        groups.push(&strokes[start..]);
    }
    groups
}
