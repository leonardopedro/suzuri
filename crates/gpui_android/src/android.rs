//! Android module wiring.
//!
//! This mirrors the layout of `gpui_ios`: a shared platform state, an
//! application run loop owned by `android_main`, and small display and window
//! modules.

mod application;
mod dispatcher;
mod display;
mod frame_source;
mod input;
pub(super) mod platform;
mod window;

use futures::channel::oneshot;
use parking_lot::Mutex;
use std::{
    cell::{Cell, RefCell},
    path::PathBuf,
    rc::Rc,
    sync::{
        OnceLock,
        atomic::{AtomicBool, Ordering},
    },
};

pub use application::install_app;
pub use display::AndroidDisplay;
pub use platform::AndroidPlatform;
pub use window::AndroidWindow;

/// A callback registered by GPUI and replaced or withdrawn during invocation.
///
/// The generation counter keeps a callback that application code replaced while
/// running from being resurrected when the invocation returns.
pub(super) struct CallbackSlot<T> {
    value: RefCell<Option<T>>,
    generation: Cell<u64>,
}

impl<T> Default for CallbackSlot<T> {
    fn default() -> Self {
        Self {
            value: RefCell::new(None),
            generation: Cell::new(0),
        }
    }
}

impl<T> CallbackSlot<T> {
    pub(super) fn set(&self, value: T) {
        self.generation.set(self.generation.get().wrapping_add(1));
        drop(self.value.replace(Some(value)));
    }

    pub(super) fn take(&self) -> Option<T> {
        // An empty take can still mean the focused handler was withdrawn.
        self.generation.set(self.generation.get().wrapping_add(1));
        self.value.borrow_mut().take()
    }

    pub(super) fn with<R>(&self, callback: impl FnOnce(&mut T) -> R) -> Option<R> {
        let mut value = self.value.borrow_mut().take()?;
        let generation = self.generation.get();
        let result = callback(&mut value);
        if self.generation.get() == generation {
            drop(self.value.replace(Some(value)));
        }
        Some(result)
    }
}

/// Returns the native platform implementation for Android.
///
/// `headless` is accepted for parity with the desktop platforms; Android has no
/// off-screen variant because the GPU surface only exists while the activity
/// owns a native window.
pub fn current_platform(_headless: bool) -> Rc<dyn gpui::Platform> {
    Rc::new(AndroidPlatform::new())
}

/// Inserts text a soft keyboard committed, such as the result of tapping a
/// key or accepting a suggestion.
pub fn commit_text(session: u64, text: String) {
    input::enqueue_text_input(input::TextInput::Commit { session, text });
}

/// Shows the text an IME is still composing, such as a pinyin candidate.
pub fn set_composing_text(
    session: u64,
    text: String,
    selection_start: i32,
    selection_end: i32,
) {
    let start = selection_start.max(0) as usize;
    let end = selection_end.max(0) as usize;
    input::enqueue_text_input(input::TextInput::SetComposing {
        session,
        text,
        selection_start: start.min(end),
        selection_end: start.max(end),
    });
}

pub fn finish_composing_text(session: u64) {
    input::enqueue_text_input(input::TextInput::FinishComposing { session });
}

/// Deletes text around the cursor on behalf of an IME.
pub fn delete_surrounding_text(session: u64, before: i32, after: i32, code_points: bool) {
    input::enqueue_text_input(input::TextInput::Delete {
        session,
        before: before.max(0) as usize,
        after: after.max(0) as usize,
        code_points,
    });
}

/// Reads the text the IME needs to see before the caret, such as for
/// `InputConnection.getTextBeforeCursor`.
pub fn text_before_cursor(max_length: usize) -> Option<String> {
    input::text_around_cursor(max_length, 0).map(|(before, _)| before)
}

/// Reads the text the IME needs to see after the caret.
pub fn text_after_cursor(max_length: usize) -> Option<String> {
    input::text_around_cursor(0, max_length).map(|(_, after)| after)
}

/// Forwards a key the IME synthesised, such as backspace or enter.
pub fn send_key_event(key_code: i32, down: bool, meta_state: i32) {
    input::enqueue_text_input(input::TextInput::Key {
        key_code: key_code.max(0) as u32,
        down,
        meta_state: meta_state.max(0) as u32,
    });
}

/// Controls the host's soft keyboard and composition session.
///
/// The Java side owns the `EditText` that carries the `InputConnection`, so
/// only the host can raise, dismiss, or reset it.
pub trait SoftKeyboardBridge: Send + Sync {
    fn show(&self, session: u64);

    fn hide(&self, session: u64);

    fn reset_composition(&self, session: u64);
}

static SOFT_KEYBOARD: OnceLock<Box<dyn SoftKeyboardBridge>> = OnceLock::new();

/// Installs the host's soft keyboard controller.
pub fn set_soft_keyboard_bridge(bridge: impl SoftKeyboardBridge + 'static) {
    if SOFT_KEYBOARD.set(Box::new(bridge)).is_err() {
        log::warn!("gpui android: a soft keyboard bridge is already installed");
    }
}

/// Reads and writes the system clipboard.
///
/// `ClipboardManager` is only reachable through Java, so the host installs this
/// the same way it installs the soft keyboard handler.
pub trait ClipboardBridge: Send + Sync {
    fn read_text(&self) -> Option<String>;

    fn write_text(&self, text: &str);
}

static CLIPBOARD: OnceLock<Box<dyn ClipboardBridge>> = OnceLock::new();

pub fn set_clipboard_bridge(bridge: impl ClipboardBridge + 'static) {
    if CLIPBOARD.set(Box::new(bridge)).is_err() {
        log::warn!("gpui android: a clipboard bridge is already installed");
    }
}

pub(super) fn read_clipboard_text() -> Option<String> {
    CLIPBOARD.get()?.read_text()
}

pub(super) fn write_clipboard_text(text: &str) {
    match CLIPBOARD.get() {
        Some(bridge) => bridge.write_text(text),
        None => {
            log::warn!("gpui android: no clipboard bridge is installed");
        }
    }
}

/// Opens a URL in whichever application the system associates with its scheme.
///
/// `ACTION_VIEW` is only reachable through Java, so the host installs this the
/// same way it installs the clipboard bridge. Without it, `open_url` reports the
/// request through the platform's `open_urls` callback instead.
pub trait UrlOpener: Send + Sync {
    fn open(&self, url: &str) -> anyhow::Result<()>;
}

static URL_OPENER: OnceLock<Box<dyn UrlOpener>> = OnceLock::new();

pub fn set_url_opener(opener: impl UrlOpener + 'static) {
    if URL_OPENER.set(Box::new(opener)).is_err() {
        log::warn!("gpui android: a URL opener is already installed");
    }
}

/// Returns whether an opener was installed to take the request.
pub(super) fn open_url(url: &str) -> bool {
    match URL_OPENER.get() {
        Some(opener) => {
            if let Err(error) = opener.open(url) {
                log::error!("gpui android: cannot open {url}: {error:#}");
            }
            true
        }
        None => false,
    }
}

/// Asks the system for the documents a user picks to open or save.
///
/// Both pickers are activities, so the platform cannot open them on its own and
/// the host installs this the same way it installs the clipboard bridge. The
/// answer arrives through the sender, which the picker's result uses long after
/// the request returns; `Ok(None)` is a cancelled picker. The paths are local
/// files the editor can read and write, not the documents themselves.
pub trait PathPromptBridge: Send + Sync {
    fn pick_files(
        &self,
        multiple: bool,
        result: oneshot::Sender<anyhow::Result<Option<Vec<PathBuf>>>>,
    );

    fn pick_new_file(
        &self,
        suggested_name: Option<String>,
        result: oneshot::Sender<anyhow::Result<Option<PathBuf>>>,
    );
}

static PATH_PROMPTS: OnceLock<Box<dyn PathPromptBridge>> = OnceLock::new();

pub fn set_path_prompt_bridge(bridge: impl PathPromptBridge + 'static) {
    if PATH_PROMPTS.set(Box::new(bridge)).is_err() {
        log::warn!("gpui android: a path prompt bridge is already installed");
    }
}

pub(super) fn path_prompt_bridge() -> Option<&'static dyn PathPromptBridge> {
    PATH_PROMPTS.get().map(|bridge| bridge.as_ref())
}

/// Maps a hardware key press to the character it types.
///
/// Android's NDK input events carry a key code but no Unicode character, so the
/// mapping from key code and modifier state to a character lives behind
/// `KeyCharacterMap`, which only Java exposes. The host installs this the same
/// way it installs the clipboard bridge; without it the input module falls back
/// to its own ASCII table.
pub trait KeyCharacterMap: Send + Sync {
    fn unicode_char(&self, key_code: u32, meta_state: u32, device_id: i32) -> Option<char>;
}

static KEY_CHARACTER_MAP: OnceLock<Box<dyn KeyCharacterMap>> = OnceLock::new();

pub fn set_key_character_map(map: impl KeyCharacterMap + 'static) {
    if KEY_CHARACTER_MAP.set(Box::new(map)).is_err() {
        log::warn!("gpui android: a key character map is already installed");
    }
}

pub(super) fn key_character(key_code: u32, meta_state: u32, device_id: i32) -> Option<char> {
    let character = KEY_CHARACTER_MAP
        .get()?
        .unicode_char(key_code, meta_state, device_id)?;
    // Control characters are commands (or the leftovers of ctrl chords), and
    // DEL is what backspace maps to, so neither is text.
    if character.is_control() {
        return None;
    }
    Some(character)
}

pub(super) fn show_soft_keyboard(session: u64) {
    if let Some(bridge) = SOFT_KEYBOARD.get() {
        bridge.show(session);
        return;
    }
    // Without a host bridge, android-activity can still raise the keyboard for
    // the decor view, which lets a system IME cover the screen even though it
    // cannot reach a text field.
    match application::current_app() {
        Some(app) => app.show_soft_input(true),
        None => log::warn!("gpui android: cannot control the soft keyboard without an activity"),
    }
}

pub(super) fn hide_soft_keyboard(session: u64) {
    if let Some(bridge) = SOFT_KEYBOARD.get() {
        bridge.hide(session);
        return;
    }
    match application::current_app() {
        Some(app) => app.hide_soft_input(false),
        None => log::warn!("gpui android: cannot control the soft keyboard without an activity"),
    }
}

pub(super) fn reset_soft_keyboard_composition(session: u64) {
    if let Some(bridge) = SOFT_KEYBOARD.get() {
        bridge.reset_composition(session);
    }
}

static WINDOW_INSETS: Mutex<([i32; 4], [i32; 4])> = Mutex::new(([0; 4], [0; 4]));
static WINDOW_INSETS_DIRTY: AtomicBool = AtomicBool::new(false);

pub fn update_window_insets(safe_area: [i32; 4], ime: [i32; 4]) {
    let mut stored = WINDOW_INSETS.lock();
    if *stored == (safe_area, ime) {
        return;
    }
    *stored = (safe_area, ime);
    drop(stored);
    WINDOW_INSETS_DIRTY.store(true, Ordering::Release);
    if let Some(waker) = platform::dispatcher().and_then(|dispatcher| dispatcher.waker()) {
        waker.wake();
    }
}

pub(super) fn latest_window_insets() -> ([i32; 4], [i32; 4]) {
    *WINDOW_INSETS.lock()
}

pub(super) fn take_window_insets_update() -> Option<([i32; 4], [i32; 4])> {
    if !WINDOW_INSETS_DIRTY.swap(false, Ordering::AcqRel) {
        return None;
    }
    Some(*WINDOW_INSETS.lock())
}

static MEMORY_WARNING_PENDING: AtomicBool = AtomicBool::new(false);

/// Reports memory pressure from the Java activity (`Activity.onTrimMemory`).
///
/// The Java thread cannot call the GPUI platform state directly, so the
/// request is parked here and the run loop delivers it like a native
/// `LowMemory` event.
pub fn request_memory_warning() {
    MEMORY_WARNING_PENDING.store(true, Ordering::Release);
    if let Some(waker) = platform::dispatcher().and_then(|dispatcher| dispatcher.waker()) {
        waker.wake();
    }
}

pub(super) fn take_memory_warning() -> bool {
    MEMORY_WARNING_PENDING.swap(false, Ordering::AcqRel)
}

/// Routes `log::*` output to logcat. Safe to call more than once.
pub fn init_logger() {
    use std::sync::OnceLock;
    static INIT: OnceLock<()> = OnceLock::new();
    INIT.get_or_init(|| {
        android_logger::init_once(
            android_logger::Config::default()
                .with_max_level(log::LevelFilter::Info)
                .with_tag("gpui-android"),
        );
    });
}
