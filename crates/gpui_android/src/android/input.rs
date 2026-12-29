//! Conversion from Android input events to GPUI input events.
//!
//! Android delivers one motion event carrying every active pointer, so a
//! multi-touch drag becomes one [`TouchEvent`](gpui::TouchEvent) per pointer.
//! GPUI recognizes taps, scrolls, and long presses from that stream, which is
//! why no synthetic mouse events are produced here.

use super::platform::AndroidPlatformState;
use crate::android_helpers::{
    MouseTracker, PointerButton, TapCandidate, ascii_key_character, ime_key_character,
};
use android_activity::{
    InputStatus,
    input::{
        Axis, Button, ButtonState, InputEvent, KeyAction, KeyEvent, Keycode, MetaState,
        MotionAction, MotionEvent, Source, ToolType,
    },
};
use gpui::{Capslock, Modifiers, MouseButton, NavigationDirection, ScrollDelta, TouchPhase, point, px};
use std::{
    cell::RefCell,
    collections::{HashMap, VecDeque},
    sync::{
        Mutex,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};

#[derive(Default)]
struct TouchIdAllocator {
    next_id: u64,
    active_pointers: HashMap<i32, u64>,
}

impl TouchIdAllocator {
    fn touch_id_for_event(&mut self, pointer_id: i32, phase: TouchPhase) -> Option<u64> {
        match phase {
            TouchPhase::Started => {
                // Android reuses pointer IDs after a finger lifts, so assign a
                // fresh monotonic ID per contact for GPUI's gesture recognizer.
                let touch_id = self.next_id;
                self.next_id = self.next_id.wrapping_add(1);
                self.active_pointers.insert(pointer_id, touch_id);
                Some(touch_id)
            }
            TouchPhase::Moved => self.active_pointers.get(&pointer_id).copied(),
            TouchPhase::Ended | TouchPhase::Cancelled => self.active_pointers.remove(&pointer_id),
        }
    }
}

thread_local! {
    static TOUCH_IDS: RefCell<TouchIdAllocator> = RefCell::new(TouchIdAllocator::default());
    static MOUSE_TRACKER: RefCell<MouseTracker> = RefCell::new(MouseTracker::default());
    static TAP_CANDIDATE: RefCell<TapCandidate> = RefCell::new(TapCandidate::default());
}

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
    Commit {
        session: u64,
        text: String,
    },
    SetComposing {
        session: u64,
        text: String,
        selection_start: usize,
        selection_end: usize,
    },
    FinishComposing {
        session: u64,
    },
    Delete {
        session: u64,
        before: usize,
        after: usize,
        code_points: bool,
    },
    Key {
        key_code: u32,
        down: bool,
        meta_state: u32,
    },
}

impl TextInput {
    fn session(&self) -> Option<u64> {
        match self {
            Self::Commit { session, .. }
            | Self::SetComposing { session, .. }
            | Self::FinishComposing { session }
            | Self::Delete { session, .. } => Some(*session),
            Self::Key { .. } => None,
        }
    }
}

static PENDING: Mutex<VecDeque<TextInput>> = Mutex::new(VecDeque::new());
static IME_SESSION: AtomicU64 = AtomicU64::new(0);
static IME_COMPOSING: AtomicBool = AtomicBool::new(false);

pub(super) fn new_ime_session() -> u64 {
    let session = IME_SESSION.fetch_add(1, Ordering::AcqRel) + 1;
    match PENDING.lock() {
        Ok(mut pending) => {
            pending.retain(|item| matches!(item, TextInput::Key { .. }));
        }
        Err(_) => log::error!("gpui android: the text input queue is poisoned"),
    }
    IME_COMPOSING.store(false, Ordering::Release);
    session
}

pub(super) fn is_composing() -> bool {
    IME_COMPOSING.load(Ordering::Acquire)
}

pub(super) fn finish_composition(window: &super::window::AndroidWindowState) {
    if !IME_COMPOSING.swap(false, Ordering::AcqRel) {
        return;
    }
    window.unmark_text();
    let session = new_ime_session();
    super::reset_soft_keyboard_composition(session);
}

pub(super) fn enqueue_text_input(event: TextInput) {
    if let Some(session) = event.session()
        && session != IME_SESSION.load(Ordering::Acquire)
    {
        return;
    }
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
    if let Some(session) = event.session()
        && session != IME_SESSION.load(Ordering::Acquire)
    {
        return;
    }
    let Some(window) = platform.primary_window() else {
        return;
    };
    match event {
        TextInput::Commit { text, .. } => {
            log::debug!("gpui android: IME committed {text:?}");
            IME_COMPOSING.store(false, Ordering::Release);
            window.commit_text(&text);
        }
        TextInput::SetComposing {
            text,
            selection_start,
            selection_end,
            ..
        } => {
            log::debug!("gpui android: IME composing {text:?}");
            IME_COMPOSING.store(!text.is_empty(), Ordering::Release);
            let start = selection_start.min(selection_end);
            let end = selection_start.max(selection_end);
            window.set_composing_text(&text, Some(start..end));
        }
        TextInput::FinishComposing { .. } => {
            log::debug!("gpui android: IME finished composing");
            IME_COMPOSING.store(false, Ordering::Release);
            window.unmark_text();
        }
        TextInput::Delete {
            before,
            after,
            code_points,
            ..
        } => {
            log::debug!(
                "gpui android: IME deleted {before} before, {after} after (code_points={code_points})"
            );
            window.delete_surrounding_text(before, after, code_points);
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
            let key_modifiers = modifiers(meta_state);
            let key_capslock = capslock(meta_state);
            let keystroke = gpui::Keystroke {
                modifiers: key_modifiers,
                key: key.into(),
                key_char: ime_key_character(
                    key,
                    key_modifiers.control,
                    key_modifiers.alt,
                    key_modifiers.platform,
                    key_modifiers.shift,
                    key_capslock.on,
                ),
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

fn handle_motion(platform: &AndroidPlatformState, event: &MotionEvent<'_>) -> InputStatus {
    if is_mouse_motion(event) {
        return handle_mouse_motion(platform, event);
    }
    if event.action() == MotionAction::Down {
        // Flush queued IME edits and close any active composition before a tap
        // can move the caret or switch focus.
        while let Some(queued) = take_text_input() {
            dispatch_text(platform, queued);
        }
        if let Some(window) = platform.primary_window() {
            finish_composition(&window);
        }
    }
    let Some(window) = platform.primary_window() else {
        return InputStatus::Unhandled;
    };
    window.set_last_pointer_kind(super::window::PointerKind::Touch);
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
    let touch_slop = f32::from(gpui::GestureTuning::default().touch_slop);
    if matches!(
        event.action(),
        MotionAction::PointerDown | MotionAction::Cancel | MotionAction::Outside
    ) {
        TAP_CANDIDATE.with(|candidate| candidate.borrow_mut().cancel());
    }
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
        let Some(touch_id) = TOUCH_IDS
            .with(|allocator| allocator.borrow_mut().touch_id_for_event(pointer.pointer_id(), phase))
        else {
            continue;
        };
        let position = point(
            px(pointer.x() / scale_factor),
            px(pointer.y() / scale_factor),
        );
        let position_tuple = (f32::from(position.x), f32::from(position.y));
        // Android reports pressure normalized to the device maximum, matching
        // the 0..=1 range GPUI expects.
        let force = Some(pointer.pressure().clamp(0.0, 1.0)).filter(|force| *force > 0.0);

        match phase {
            TouchPhase::Started => {
                if event.action() == MotionAction::Down {
                    TAP_CANDIDATE.with(|candidate| {
                        candidate
                            .borrow_mut()
                            .start(pointer.pointer_id(), position_tuple);
                    });
                }
                window.touch(touch_id, phase, position, force);
            }
            TouchPhase::Moved => {
                TAP_CANDIDATE.with(|candidate| {
                    candidate.borrow_mut().move_pointer(
                        pointer.pointer_id(),
                        position_tuple,
                        touch_slop,
                    );
                });
                window.touch(touch_id, phase, position, force);
            }
            TouchPhase::Ended => {
                let completes_tap = TAP_CANDIDATE.with(|candidate| {
                    candidate
                        .borrow_mut()
                        .end(pointer.pointer_id(), position_tuple, touch_slop)
                });
                let show_count_before = window.soft_keyboard_show_count();
                let dispatch_result = window.touch(touch_id, phase, position, force);
                // Dismissing the keyboard via Back leaves the editor focused,
                // so a subsequent tap inside it will not trigger FocusGained.
                if completes_tap
                    && !dispatch_result.default_prevented
                    && window.soft_keyboard_show_count() == show_count_before
                    && window.targets_text_input(position)
                {
                    window.show_soft_keyboard();
                }
            }
            TouchPhase::Cancelled => {
                TAP_CANDIDATE.with(|candidate| candidate.borrow_mut().cancel());
                window.touch(touch_id, phase, position, force);
            }
        }
    }
    InputStatus::Handled
}

fn is_mouse_motion(event: &MotionEvent<'_>) -> bool {
    if matches!(
        event.action(),
        MotionAction::HoverMove
            | MotionAction::HoverEnter
            | MotionAction::HoverExit
            | MotionAction::Scroll
            | MotionAction::ButtonPress
            | MotionAction::ButtonRelease
    ) {
        return true;
    }
    if matches!(event.source(), Source::Mouse | Source::MouseRelative) {
        return true;
    }
    event.pointer_count() > 0 && event.pointer_at_index(0).tool_type() == ToolType::Mouse
}

fn handle_mouse_motion(platform: &AndroidPlatformState, event: &MotionEvent<'_>) -> InputStatus {
    if event.pointer_count() == 0 {
        return InputStatus::Unhandled;
    }
    if matches!(
        event.action(),
        MotionAction::Down | MotionAction::ButtonPress
    ) {
        while let Some(queued) = take_text_input() {
            dispatch_text(platform, queued);
        }
        if let Some(window) = platform.primary_window() {
            finish_composition(&window);
        }
    }
    let Some(window) = platform.primary_window() else {
        return InputStatus::Unhandled;
    };
    window.set_last_pointer_kind(super::window::PointerKind::Mouse);

    let current_modifiers = modifiers(event.meta_state());
    window.update_modifiers(current_modifiers, capslock(event.meta_state()));

    let pointer = event.pointer_at_index(0);
    let scale_factor = window.scale_factor().max(f32::EPSILON);
    let position = point(
        px(pointer.x() / scale_factor),
        px(pointer.y() / scale_factor),
    );
    let position_tuple = (f32::from(position.x), f32::from(position.y));
    let now = Instant::now();

    match event.action() {
        MotionAction::HoverEnter | MotionAction::HoverMove => {
            let pressed = MOUSE_TRACKER
                .with(|tracker| tracker.borrow().primary_pressed())
                .map(to_gpui_button);
            window.mouse_move(position, pressed, current_modifiers);
        }
        MotionAction::HoverExit => {
            let pressed = MOUSE_TRACKER
                .with(|tracker| tracker.borrow().primary_pressed())
                .map(to_gpui_button);
            window.mouse_exit(position, pressed, current_modifiers);
        }
        MotionAction::Scroll => {
            const LINES_PER_NOTCH: f32 = 3.0;
            let horizontal = pointer.axis_value(Axis::Hscroll);
            let vertical = pointer.axis_value(Axis::Vscroll);
            if horizontal != 0.0 || vertical != 0.0 {
                let delta = if current_modifiers.shift && horizontal == 0.0 {
                    ScrollDelta::Lines(point(vertical * LINES_PER_NOTCH, 0.0))
                } else {
                    ScrollDelta::Lines(point(
                        -horizontal * LINES_PER_NOTCH,
                        vertical * LINES_PER_NOTCH,
                    ))
                };
                window.scroll_wheel(position, delta, current_modifiers);
            }
        }
        MotionAction::ButtonPress => {
            if let Some(button) = map_action_button(event.action_button())
                && let Some(click_count) = MOUSE_TRACKER
                    .with(|tracker| tracker.borrow_mut().press(button, position_tuple, now))
            {
                window.mouse_down(
                    to_gpui_button(button),
                    position,
                    current_modifiers,
                    click_count,
                );
            }
        }
        MotionAction::ButtonRelease => {
            if let Some(button) = map_action_button(event.action_button())
                && let Some(click_count) =
                    MOUSE_TRACKER.with(|tracker| tracker.borrow_mut().release(button))
            {
                window.mouse_up(
                    to_gpui_button(button),
                    position,
                    current_modifiers,
                    click_count,
                );
            }
        }
        MotionAction::Down => {
            for button in pressed_buttons(event.button_state()) {
                if let Some(click_count) = MOUSE_TRACKER
                    .with(|tracker| tracker.borrow_mut().press(button, position_tuple, now))
                {
                    window.mouse_down(
                        to_gpui_button(button),
                        position,
                        current_modifiers,
                        click_count,
                    );
                }
            }
        }
        MotionAction::Move => {
            let pressed = MOUSE_TRACKER
                .with(|tracker| tracker.borrow().primary_pressed())
                .map(to_gpui_button);
            window.mouse_move(position, pressed, current_modifiers);
        }
        MotionAction::Up | MotionAction::Cancel | MotionAction::Outside => {
            let released = MOUSE_TRACKER.with(|tracker| tracker.borrow_mut().release_all());
            for (button, click_count) in released {
                window.mouse_up(
                    to_gpui_button(button),
                    position,
                    current_modifiers,
                    click_count,
                );
            }
        }
        _ => return InputStatus::Unhandled,
    }
    InputStatus::Handled
}

fn map_action_button(button: Button) -> Option<PointerButton> {
    match button {
        Button::Primary => Some(PointerButton::Left),
        Button::Secondary => Some(PointerButton::Right),
        Button::Tertiary => Some(PointerButton::Middle),
        Button::Back => Some(PointerButton::Back),
        Button::Forward => Some(PointerButton::Forward),
        _ => None,
    }
}

fn pressed_buttons(state: ButtonState) -> Vec<PointerButton> {
    let mut buttons = Vec::new();
    if state.primary() {
        buttons.push(PointerButton::Left);
    }
    if state.secondary() {
        buttons.push(PointerButton::Right);
    }
    if state.teriary() {
        buttons.push(PointerButton::Middle);
    }
    if state.back() {
        buttons.push(PointerButton::Back);
    }
    if state.forward() {
        buttons.push(PointerButton::Forward);
    }
    if buttons.is_empty() {
        // Synthetic tools like `adb shell input mouse tap` omit ButtonState bits.
        buttons.push(PointerButton::Left);
    }
    buttons
}

fn to_gpui_button(button: PointerButton) -> MouseButton {
    match button {
        PointerButton::Left => MouseButton::Left,
        PointerButton::Right => MouseButton::Right,
        PointerButton::Middle => MouseButton::Middle,
        PointerButton::Back => MouseButton::Navigate(NavigationDirection::Back),
        PointerButton::Forward => MouseButton::Navigate(NavigationDirection::Forward),
    }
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
    ascii_key_character(key, modifiers.shift, capslock.on)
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
        // AKEYCODE_F1..=AKEYCODE_F12
        131..=142 => {
            const FUNCTION_KEYS: &[&str] = &[
                "f1", "f2", "f3", "f4", "f5", "f6", "f7", "f8", "f9", "f10", "f11",
                "f12",
            ];
            FUNCTION_KEYS[(code - 131) as usize]
        }
        _ => return None,
    };
    Some(key)
}
