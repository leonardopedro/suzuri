//! Conversion from Android input events to GPUI input events.
//!
//! Android delivers one motion event carrying every active pointer, so a
//! multi-touch drag becomes one [`TouchEvent`](gpui::TouchEvent) per pointer.
//! GPUI recognizes taps, scrolls, and long presses from that stream, which is
//! why no synthetic mouse events are produced here.

use super::platform::AndroidPlatformState;
use android_activity::{
    InputStatus,
    input::{InputEvent, KeyAction, KeyEvent, Keycode, MetaState, MotionAction, MotionEvent},
};
use gpui::{Capslock, Modifiers, TouchPhase, point, px};
use std::{
    collections::VecDeque,
    sync::{
        Mutex,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};

pub(super) fn dispatch(platform: &AndroidPlatformState, event: &InputEvent<'_>) -> InputStatus {
    match event {
        InputEvent::MotionEvent(motion_event) => handle_motion(platform, &motion_event),
        InputEvent::KeyEvent(key_event) => handle_key(platform, &key_event),
        _ => InputStatus::Unhandled,
    }
}

/// An edit produced by the Java `InputConnection` behind the soft keyboard.
///
/// The IME runs on the Java UI thread, so it cannot touch window state; the
/// events are queued here and applied by the run loop on the thread that owns
/// GPUI.
pub(crate) enum TextInput {
    Commit(String),
    SetComposing(String),
    FinishComposing,
    Delete { before: usize, after: usize },
    Key {
        key_code: u32,
        down: bool,
        meta_state: u32,
    },
}

static PENDING: Mutex<VecDeque<TextInput>> = Mutex::new(VecDeque::new());

pub(super) fn enqueue_text_input(event: TextInput) {
    match PENDING.lock() {
        Ok(mut pending) => pending.push_back(event),
        Err(_) => {
            log::error!("gpui android: the text input queue is poisoned");
            return;
        }
    };
    // `poll_events` blocks until the looper is woken, so queued text has to
    // interrupt it the same way a frame request does.
    if let Some(waker) = super::platform::dispatcher().and_then(|dispatcher| dispatcher.waker()) {
        waker.wake();
    }
}

pub(super) fn take_text_input() -> Option<TextInput> {
    match PENDING.lock() {
        Ok(mut pending) => pending.pop_front(),
        Err(_) => {
            log::error!("gpui android: the text input queue is poisoned");
            None
        }
    }
}

pub(super) fn dispatch_text(platform: &AndroidPlatformState, event: TextInput) {
    let Some(window) = platform.primary_window() else {
        return;
    };
    match event {
        TextInput::Commit(text) => {
            log::debug!("gpui android: IME committed {text:?}");
            window.insert_text(&text);
        }
        TextInput::SetComposing(text) => {
            log::debug!("gpui android: IME composing {text:?}");
            window.set_composing_text(&text);
        }
        TextInput::FinishComposing => {
            log::debug!("gpui android: IME finished composing");
            window.unmark_text();
        }
        TextInput::Delete { before, after } => {
            log::debug!("gpui android: IME deleted {before} before, {after} after");
            // The editor owns its text, so a deletion is expressed as the
            // keystrokes that perform it rather than as a range edit.
            for _ in 0..before {
                send_keystroke(&window, "backspace");
            }
            for _ in 0..after {
                send_keystroke(&window, "delete");
            }
        }
        TextInput::Key {
            key_code,
            down,
            meta_state,
        } => {
            log::debug!("gpui android: IME key {key_code} down={down}");
            let meta_state = MetaState(meta_state);
            window.update_modifiers(modifiers(meta_state), capslock(meta_state));
            if key_code == u32::from(Keycode::Back) {
                // While the keyboard's view holds focus, back no longer comes
                // through the native input queue.
                if down {
                    window.press_back();
                }
                return;
            }
            let Some(key) = key_name(Keycode::from(key_code)) else {
                return;
            };
            let keystroke = gpui::Keystroke {
                modifiers: modifiers(meta_state),
                key: key.into(),
                key_char: ascii_character(key, modifiers(meta_state), capslock(meta_state)),
            };
            if down {
                window.key_down(keystroke, false);
            } else {
                window.key_up(keystroke);
            }
        }
    }
}

/// A request from the Java UI thread for the text around the cursor.
///
/// `InputConnection` getters are synchronous, but the text belongs to the run
/// loop's thread, so the request is parked here and the IME thread waits until
/// the run loop answers it.
struct TextQuery {
    id: u64,
    before: usize,
    after: usize,
}

static NEXT_TEXT_QUERY: AtomicU64 = AtomicU64::new(1);
static PENDING_TEXT_QUERY: parking_lot::Mutex<Option<TextQuery>> = parking_lot::Mutex::new(None);
static TEXT_QUERY_RESPONSE: parking_lot::Mutex<Option<(u64, String, String)>> =
    parking_lot::Mutex::new(None);
static TEXT_QUERY_ANSWERED: parking_lot::Condvar = parking_lot::Condvar::new();

fn take_text_query_response(id: u64) -> Option<(String, String)> {
    let mut response = TEXT_QUERY_RESPONSE.lock();
    let (response_id, before, after) = response.as_ref()?;
    if *response_id != id {
        return None;
    }
    let text = before.clone();
    let text_after = after.clone();
    *response = None;
    Some((text, text_after))
}

pub(crate) fn text_around_cursor(before: usize, after: usize) -> Option<(String, String)> {
    let id = NEXT_TEXT_QUERY.fetch_add(1, Ordering::Relaxed);
    *PENDING_TEXT_QUERY.lock() = Some(TextQuery { id, before, after });
    if let Some(waker) = super::platform::dispatcher().and_then(|dispatcher| dispatcher.waker()) {
        waker.wake();
    }

    // The run loop has to finish drawing before it can answer, but a stalled
    // loop must not block the Java UI thread into an ANR.
    let deadline = Instant::now() + Duration::from_millis(250);
    loop {
        if let Some(response) = take_text_query_response(id) {
            return Some(response);
        }
        let mut pending = PENDING_TEXT_QUERY.lock();
        if !TEXT_QUERY_ANSWERED
            .wait_until(&mut pending, deadline)
            .timed_out()
        {
            continue;
        }
        drop(pending);
        // The answer may have landed just before the wait began.
        if let Some(response) = take_text_query_response(id) {
            return Some(response);
        }
        *PENDING_TEXT_QUERY.lock() = None;
        log::warn!("gpui android: the IME text query timed out");
        return None;
    }
}

/// Answers the parked query, if any, from the run loop's thread.
pub(super) fn answer_text_query(platform: &AndroidPlatformState) {
    let Some(query) = PENDING_TEXT_QUERY.lock().take() else {
        return;
    };
    let text = platform
        .primary_window()
        .and_then(|window| window.text_around_cursor(query.before, query.after))
        .unwrap_or_default();
    *TEXT_QUERY_RESPONSE.lock() = Some((query.id, text.0, text.1));
    TEXT_QUERY_ANSWERED.notify_all();
}

fn send_keystroke(window: &super::window::AndroidWindowState, key: &str) {
    let keystroke = gpui::Keystroke {
        modifiers: Modifiers::default(),
        key: key.into(),
        key_char: None,
    };
    window.key_down(keystroke.clone(), false);
    window.key_up(keystroke);
}

fn handle_motion(platform: &AndroidPlatformState, event: &MotionEvent<'_>) -> InputStatus {
    let Some(window) = platform.primary_window() else {
        return InputStatus::Unhandled;
    };
    // A pointer add or removal names the pointer that changed; every other
    // pointer in the same event is simply moving.
    let (common_phase, changed_phase) = match event.action() {
        MotionAction::Down => (TouchPhase::Started, TouchPhase::Started),
        MotionAction::PointerDown => (TouchPhase::Moved, TouchPhase::Started),
        MotionAction::Move => (TouchPhase::Moved, TouchPhase::Moved),
        MotionAction::Up => (TouchPhase::Ended, TouchPhase::Ended),
        MotionAction::PointerUp => (TouchPhase::Moved, TouchPhase::Ended),
        MotionAction::Cancel | MotionAction::Outside => {
            (TouchPhase::Cancelled, TouchPhase::Cancelled)
        }
        _ => return InputStatus::Unhandled,
    };
    let changed_index = event.pointer_index();
    // MotionEvent coordinates are device pixels, while GPUI lays the window out
    // in logical pixels, so a hit test done without this division lands at the
    // wrong element (or outside the window) on every scaled display.
    let scale_factor = window.scale_factor().max(f32::EPSILON);

    for index in 0..event.pointer_count() {
        let pointer = event.pointer_at_index(index);
        let phase = if index == changed_index {
            changed_phase
        } else {
            common_phase
        };
        let position = point(
            px(pointer.x() / scale_factor),
            px(pointer.y() / scale_factor),
        );
        // Android reports pressure normalized to the device maximum, matching
        // the 0..=1 range GPUI expects.
        let force = Some(pointer.pressure().clamp(0.0, 1.0));
        window.touch(
            pointer.pointer_id() as u64,
            phase,
            position,
            force.filter(|force| *force > 0.0),
        );
    }
    InputStatus::Handled
}

fn handle_key(platform: &AndroidPlatformState, event: &KeyEvent<'_>) -> InputStatus {
    let Some(window) = platform.primary_window() else {
        return InputStatus::Unhandled;
    };
    window.update_modifiers(modifiers(event.meta_state()), capslock(event.meta_state()));

    if event.key_code() == Keycode::Back {
        // Leaving back unhandled lets the activity finish, as the system
        // expects when the application has nothing to go back to.
        return if window.press_back() {
            InputStatus::Handled
        } else {
            InputStatus::Unhandled
        };
    }

    let modifiers = modifiers(event.meta_state());
    let key = key_name(event.key_code());
    let character = typed_character(key, modifiers, event);
    let Some(key) = key else {
        // Punctuation and other layout-dependent keys have no name GPUI could
        // bind, but they still type a character.
        return match (event.action(), character) {
            (KeyAction::Down, Some(text)) => {
                log::debug!("gpui android: hardware key {:?} typed {text:?}", event.key_code());
                window.insert_text(&text);
                InputStatus::Handled
            }
            _ => InputStatus::Unhandled,
        };
    };
    let keystroke = gpui::Keystroke {
        modifiers,
        key: key.into(),
        key_char: character,
    };
    match event.action() {
        KeyAction::Down => {
            // Android delivers typed characters only as key events, while GPUI
            // expects a character to be inserted separately once no binding
            // wanted the key. Without this a physical keyboard would only ever
            // trigger keybindings.
            let unhandled = window.key_down(keystroke.clone(), event.repeat_count() > 0);
            if unhandled && let Some(text) = &keystroke.key_char {
                log::debug!("gpui android: hardware key {key} typed {text:?}");
                window.insert_text(text);
            }
        }
        KeyAction::Up => window.key_up(keystroke),
        KeyAction::Multiple => {}
        _ => {}
    }
    InputStatus::Handled
}

/// The character a key press types.
///
/// The key's Unicode character comes from `KeyCharacterMap`, so it follows the
/// keyboard layout of the device; without that map only the layout-independent
/// ASCII keys are known.
fn typed_character(
    key: Option<&str>,
    modifiers: Modifiers,
    event: &KeyEvent<'_>,
) -> Option<String> {
    if modifiers.control || modifiers.alt || modifiers.platform {
        return None;
    }
    if let Some(character) = super::key_character(
        event.key_code().into(),
        event.meta_state().0,
        event.device_id(),
    ) {
        return Some(character.to_string());
    }
    ascii_character(key?, modifiers, capslock(event.meta_state()))
}

/// The character of a key whose name is an ASCII letter, digit, or the space
/// bar, which is what a device without a `KeyCharacterMap` can still report.
fn ascii_character(key: &str, modifiers: Modifiers, capslock: Capslock) -> Option<String> {
    if key == "space" {
        return Some(" ".to_string());
    }
    let mut characters = key.chars();
    let character = characters.next()?;
    if characters.next().is_some() {
        return None;
    }
    let uppercase = modifiers.shift ^ capslock.on;
    match character {
        'a'..='z' => Some(if uppercase {
            character.to_ascii_uppercase().to_string()
        } else {
            character.to_string()
        }),
        '0'..='9' if !modifiers.shift => Some(character.to_string()),
        _ => None,
    }
}

fn modifiers(meta_state: MetaState) -> Modifiers {
    Modifiers {
        control: meta_state.ctrl_on(),
        alt: meta_state.alt_on(),
        shift: meta_state.shift_on(),
        // Android maps the platform modifier onto the Meta/Search key.
        platform: meta_state.meta_on(),
        function: meta_state.function_on(),
    }
}

fn capslock(meta_state: MetaState) -> Capslock {
    Capslock {
        on: meta_state.caps_lock_on(),
    }
}

/// Android key codes are stable offsets into the `AKEYCODE_*` range, so the
/// letter and digit runs map without naming all thirty-six codes.
fn key_name(key_code: Keycode) -> Option<&'static str> {
    const NAMES: &[&str] = &[
        "backspace", "tab", "shift", "space", "escape", "delete", "enter", "home", "end",
    ];

    let code: u32 = key_code.into();
    let key = match code {
        // AKEYCODE_0..=AKEYCODE_9
        7..=16 => ["0", "1", "2", "3", "4", "5", "6", "7", "8", "9"][(code - 7) as usize],
        // AKEYCODE_A..=AKEYCODE_Z
        29..=54 => {
            const LETTERS: &[&str] = &[
                "a", "b", "c", "d", "e", "f", "g", "h", "i", "j", "k", "l", "m", "n", "o", "p",
                "q", "r", "s", "t", "u", "v", "w", "x", "y", "z",
            ];
            LETTERS[(code - 29) as usize]
        }
        19 => "up",
        20 => "down",
        21 => "left",
        22 => "right",
        62 => NAMES[3],
        61 => NAMES[1],
        66 => NAMES[6],
        67 => NAMES[0],
        111 => NAMES[4],
        112 => NAMES[5],
        122 => NAMES[7],
        123 => NAMES[8],
        92 => "pageup",
        93 => "pagedown",
        _ => return None,
    };
    Some(key)
}
