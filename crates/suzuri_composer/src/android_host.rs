//! Host-testable Android input translation for the Tier-0 host.
//!
//! The platform layer feeds numeric Android key codes and meta state into
//! these helpers so key and tap behaviour stays testable without a device.
//! The values match Android's `<android/keycodes.h>` and `KeyEvent` meta
//! constants.

use crate::app::{Key, Shortcut};

/// `KeyEvent.META_SHIFT_ON`.
pub const META_SHIFT_ON: i32 = 0x1;
/// `KeyEvent.META_CTRL_ON`.
pub const META_CTRL_ON: i32 = 0x1000;
/// `KeyEvent.META_ALT_ON`.
pub const META_ALT_ON: i32 = 0x2;

/// A key event reduced to one action the Tier-0 host understands.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MappedKey {
    /// An editing or navigation key, with the shift state that extends a
    /// selection.
    Key(Key, bool),
    /// A shortcut with no printable character.
    Shortcut(Shortcut),
    /// A printable character.
    Text(char),
}

/// Android `KeyEvent` codes used by the Tier-0 host.
pub mod keycode {
    pub const A: i32 = 29;
    pub const C: i32 = 31;
    pub const F: i32 = 34;
    pub const V: i32 = 47;
    pub const X: i32 = 50;
    pub const Y: i32 = 53;
    pub const Z: i32 = 54;
    pub const ZERO: i32 = 7;
    pub const NINE: i32 = 16;
    pub const SPACE: i32 = 62;
    pub const COMMA: i32 = 55;
    pub const PERIOD: i32 = 56;
    pub const TAB: i32 = 61;
    pub const ENTER: i32 = 66;
    pub const DEL: i32 = 67;
    pub const GRAVE: i32 = 68;
    pub const MINUS: i32 = 69;
    pub const EQUALS: i32 = 70;
    pub const LEFT_BRACKET: i32 = 71;
    pub const RIGHT_BRACKET: i32 = 72;
    pub const BACKSLASH: i32 = 73;
    pub const SEMICOLON: i32 = 74;
    pub const APOSTROPHE: i32 = 75;
    pub const SLASH: i32 = 76;
    pub const PLUS: i32 = 81;
    pub const DPAD_UP: i32 = 19;
    pub const DPAD_DOWN: i32 = 20;
    pub const DPAD_LEFT: i32 = 21;
    pub const DPAD_RIGHT: i32 = 22;
    pub const MOVE_HOME: i32 = 122;
    pub const MOVE_END: i32 = 123;
    pub const FORWARD_DEL: i32 = 112;
    pub const ESCAPE: i32 = 111;
    pub const F3: i32 = 133;
}

/// Map an Android key code, meta state, and optional character produced by the
/// IME to one host action. `None` means the key has no host action.
pub fn map_key_event(
    key_code: i32,
    meta_state: i32,
    character: Option<char>,
) -> Option<MappedKey> {
    let shift = meta_state & META_SHIFT_ON != 0;
    let ctrl = meta_state & META_CTRL_ON != 0;

    match key_code {
        keycode::ENTER => return Some(MappedKey::Key(Key::Enter, shift)),
        keycode::DEL => return Some(MappedKey::Key(Key::Backspace, shift)),
        keycode::FORWARD_DEL => return Some(MappedKey::Key(Key::Delete, shift)),
        keycode::DPAD_LEFT if ctrl => return Some(MappedKey::Key(Key::WordLeft, shift)),
        keycode::DPAD_RIGHT if ctrl => return Some(MappedKey::Key(Key::WordRight, shift)),
        keycode::DPAD_LEFT => return Some(MappedKey::Key(Key::Left, shift)),
        keycode::DPAD_RIGHT => return Some(MappedKey::Key(Key::Right, shift)),
        keycode::DPAD_UP => return Some(MappedKey::Key(Key::Up, shift)),
        keycode::DPAD_DOWN => return Some(MappedKey::Key(Key::Down, shift)),
        keycode::MOVE_HOME => return Some(MappedKey::Key(Key::Home, shift)),
        keycode::MOVE_END => return Some(MappedKey::Key(Key::End, shift)),
        _ => {}
    }

    if ctrl {
        let shortcut = match key_code {
            keycode::A => Some(Shortcut::SelectAll),
            keycode::C => Some(Shortcut::Copy),
            keycode::V => Some(Shortcut::Paste),
            keycode::X => Some(Shortcut::Cut),
            keycode::Z if shift => Some(Shortcut::Redo),
            keycode::Z => Some(Shortcut::Undo),
            keycode::Y => Some(Shortcut::Redo),
            keycode::F => Some(Shortcut::OpenSearch),
            keycode::PLUS | keycode::EQUALS => Some(Shortcut::ZoomIn),
            keycode::MINUS => Some(Shortcut::ZoomOut),
            keycode::ZERO => Some(Shortcut::ResetZoom),
            _ => None,
        };
        if let Some(shortcut) = shortcut {
            return Some(MappedKey::Shortcut(shortcut));
        }
    }

    match key_code {
        keycode::ESCAPE => return Some(MappedKey::Shortcut(Shortcut::DismissSearch)),
        keycode::F3 => return Some(MappedKey::Shortcut(Shortcut::NextMatch)),
        _ => {}
    }

    if let Some(character) = character {
        if !character.is_control() {
            return Some(MappedKey::Text(character));
        }
        return None;
    }

    ascii_for_key(key_code, meta_state).map(MappedKey::Text)
}

/// Convert the code point Java's `KeyEvent.getUnicodeChar` returns into a
/// character. Dead keys return a combining-accent flag bit, and `0` means the
/// key types nothing, so both become `None`.
pub fn key_character(unicode_char: i32) -> Option<char> {
    if unicode_char <= 0 {
        return None;
    }
    char::from_u32(unicode_char as u32)
}

/// Best-effort US-layout character for a hardware key when the IME supplies
/// no committed character. Soft keyboards normally deliver text separately.
pub fn ascii_for_key(key_code: i32, meta_state: i32) -> Option<char> {
    let shift = meta_state & META_SHIFT_ON != 0;
    match key_code {
        keycode::A..=keycode::Z => {
            let index = (key_code - keycode::A) as u8;
            let letter = (b'a' + index) as char;
            if shift {
                Some(letter.to_ascii_uppercase())
            } else {
                Some(letter)
            }
        }
        keycode::ZERO..=keycode::NINE => {
            if shift {
                Some(match key_code {
                    7 => ')',
                    8 => '!',
                    9 => '@',
                    10 => '#',
                    11 => '$',
                    12 => '%',
                    13 => '^',
                    14 => '&',
                    15 => '*',
                    16 => '(',
                    _ => return None,
                })
            } else {
                Some((b'0' + (key_code - keycode::ZERO) as u8) as char)
            }
        }
        keycode::SPACE => Some(' '),
        keycode::COMMA => Some(if shift { '<' } else { ',' }),
        keycode::PERIOD => Some(if shift { '>' } else { '.' }),
        keycode::GRAVE => Some(if shift { '~' } else { '`' }),
        keycode::MINUS => Some(if shift { '_' } else { '-' }),
        keycode::EQUALS => Some(if shift { '+' } else { '=' }),
        keycode::PLUS => Some('+'),
        keycode::LEFT_BRACKET => Some(if shift { '{' } else { '[' }),
        keycode::RIGHT_BRACKET => Some(if shift { '}' } else { ']' }),
        keycode::BACKSLASH => Some(if shift { '|' } else { '\\' }),
        keycode::SEMICOLON => Some(if shift { ':' } else { ';' }),
        keycode::APOSTROPHE => Some(if shift { '"' } else { '\'' }),
        keycode::SLASH => Some(if shift { '?' } else { '/' }),
        _ => None,
    }
}

/// Maximum time between taps that still counts as a double or triple tap.
pub const MULTI_TAP_TIMEOUT_MS: i64 = 300;
/// Maximum distance in pixels between taps of the same multi-tap.
pub const MULTI_TAP_SLOP_PX: i32 = 24;

/// How many taps a contact completed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TapCount {
    Single,
    Double,
    Triple,
}

/// Classifies consecutive taps on the same spot into single, double, and
/// triple taps, matching the editing model's double-tap word and triple-tap
/// line selection.
#[derive(Default)]
pub struct TapTracker {
    last: Option<TapRecord>,
}

#[derive(Clone, Copy)]
struct TapRecord {
    time_ms: i64,
    x: i32,
    y: i32,
    streak: u8,
}

impl TapTracker {
    pub fn new() -> Self {
        Self::default()
    }

    /// Record a completed tap at `(x, y)` at `time_ms`. A tap far from or long
    /// after the previous one starts a new streak.
    pub fn register_tap(&mut self, time_ms: i64, x: i32, y: i32) -> TapCount {
        let streak = match self.last {
            Some(last)
                if time_ms.saturating_sub(last.time_ms) <= MULTI_TAP_TIMEOUT_MS
                    && (x - last.x).abs() <= MULTI_TAP_SLOP_PX
                    && (y - last.y).abs() <= MULTI_TAP_SLOP_PX =>
            {
                (last.streak + 1).min(3)
            }
            _ => 1,
        };
        self.last = Some(TapRecord {
            time_ms,
            x,
            y,
            streak,
        });
        match streak {
            1 => TapCount::Single,
            2 => TapCount::Double,
            _ => TapCount::Triple,
        }
    }

    /// Reset the streak, for example after a drag or a key press.
    pub fn cancel(&mut self) {
        self.last = None;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn editing_keys_and_ctrl_shortcuts_map_to_host_actions() {
        assert_eq!(map_key_event(keycode::ENTER, 0, None), Some(MappedKey::Key(Key::Enter, false)));
        assert_eq!(
            map_key_event(keycode::DPAD_LEFT, META_CTRL_ON, None),
            Some(MappedKey::Key(Key::WordLeft, false))
        );
        assert_eq!(
            map_key_event(keycode::DPAD_RIGHT, META_SHIFT_ON, None),
            Some(MappedKey::Key(Key::Right, true))
        );
        assert_eq!(
            map_key_event(keycode::A, META_CTRL_ON, None),
            Some(MappedKey::Shortcut(Shortcut::SelectAll))
        );
        assert_eq!(
            map_key_event(keycode::Z, META_CTRL_ON, None),
            Some(MappedKey::Shortcut(Shortcut::Undo))
        );
        assert_eq!(
            map_key_event(keycode::Z, META_CTRL_ON | META_SHIFT_ON, None),
            Some(MappedKey::Shortcut(Shortcut::Redo))
        );
        assert_eq!(
            map_key_event(keycode::PLUS, META_CTRL_ON, None),
            Some(MappedKey::Shortcut(Shortcut::ZoomIn))
        );
        assert_eq!(
            map_key_event(keycode::MINUS, META_CTRL_ON, None),
            Some(MappedKey::Shortcut(Shortcut::ZoomOut))
        );
        assert_eq!(
            map_key_event(keycode::F3, 0, None),
            Some(MappedKey::Shortcut(Shortcut::NextMatch))
        );
        assert_eq!(
            map_key_event(keycode::ESCAPE, 0, None),
            Some(MappedKey::Shortcut(Shortcut::DismissSearch))
        );
    }

    #[test]
    fn java_unicode_char_values_become_characters() {
        assert_eq!(key_character('é' as i32), Some('é'));
        assert_eq!(key_character(0), None);
        assert_eq!(key_character(-1), None);
        assert_eq!(key_character(0x8000_0000u32 as i32), None);
        assert_eq!(key_character(0x11_0000), None);
    }

    #[test]
    fn printable_characters_win_over_keycode_fallbacks() {
        assert_eq!(map_key_event(keycode::A, 0, Some('é')), Some(MappedKey::Text('é')));
        assert_eq!(map_key_event(keycode::A, META_CTRL_ON, Some('a')), Some(MappedKey::Shortcut(Shortcut::SelectAll)));
        assert_eq!(map_key_event(keycode::A, 0, None), Some(MappedKey::Text('a')));
        assert_eq!(
            map_key_event(keycode::A, META_SHIFT_ON, None),
            Some(MappedKey::Text('A'))
        );
        assert_eq!(
            map_key_event(keycode::ZERO, META_SHIFT_ON, None),
            Some(MappedKey::Text(')'))
        );
        assert_eq!(
            map_key_event(keycode::SLASH, META_SHIFT_ON, None),
            Some(MappedKey::Text('?'))
        );
        assert_eq!(map_key_event(keycode::TAB, 0, Some('\t')), None);
        assert_eq!(map_key_event(keycode::TAB, 0, None), None);
    }

    #[test]
    fn taps_become_single_double_and_triple_with_time_and_distance_limits() {
        let mut tracker = TapTracker::new();
        assert_eq!(tracker.register_tap(1000, 100, 100), TapCount::Single);
        assert_eq!(tracker.register_tap(1150, 104, 97), TapCount::Double);
        assert_eq!(tracker.register_tap(1300, 98, 102), TapCount::Triple);
        // A fourth quick tap stays clamped to triple.
        assert_eq!(tracker.register_tap(1400, 100, 100), TapCount::Triple);

        // A long pause starts a new streak.
        assert_eq!(tracker.register_tap(2000, 100, 100), TapCount::Single);
        // A far tap starts a new streak too.
        assert_eq!(tracker.register_tap(2100, 300, 100), TapCount::Single);
        tracker.cancel();
        assert_eq!(tracker.register_tap(2150, 300, 100), TapCount::Single);
    }
}
