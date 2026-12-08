//! The Android implementation of [`gpui::Platform`].

use super::{
    AndroidWindow, CallbackSlot,
    application::{self, AndroidApplicationState},
    dispatcher::AndroidDispatcher,
    window::{self as android_window, AndroidWindowState},
};
use anyhow::{Result, anyhow};
use futures::channel::oneshot;
use gpui::{
    Action, ActivityGuard, AnyWindowHandle, AppLifecyclePhase, BackgroundExecutor, ClipboardItem,
    CursorStyle, ForegroundExecutor, Keymap, Menu, MenuItem, OperatingSystem, OwnedMenu,
    PathPromptOptions, Platform, PlatformDisplay, PlatformInfo, PlatformKeyboardLayout,
    PlatformKeyboardMapper, PlatformTarget, PlatformTextSystem, PowerMode, Task, ThermalState,
    WindowAppearance, WindowParams,
};
use gpui_wgpu::{CosmicTextSystem, GpuContext};
use std::{
    cell::RefCell,
    path::{Path, PathBuf},
    rc::{Rc, Weak},
    sync::Arc,
};

pub struct AndroidPlatform(Rc<AndroidPlatformState>);

// Text from the soft keyboard arrives on the Java thread and needs the looper's
// waker to interrupt the run loop, which only the dispatcher owns.
static DISPATCHER: std::sync::OnceLock<Arc<AndroidDispatcher>> = std::sync::OnceLock::new();

pub(super) fn dispatcher() -> Option<Arc<AndroidDispatcher>> {
    DISPATCHER.get().cloned()
}

pub(super) struct AndroidPlatformState {
    pub(super) application: AndroidApplicationState,
    pub(super) dispatcher: Arc<AndroidDispatcher>,
    background_executor: BackgroundExecutor,
    foreground_executor: ForegroundExecutor,
    text_system: Arc<dyn PlatformTextSystem>,
    pub(super) gpu_context: GpuContext,
    pub(super) windows: RefCell<Vec<Weak<AndroidWindowState>>>,
    displays_changed: CallbackSlot<Box<dyn FnMut()>>,
    keyboard_layout_changed: CallbackSlot<Box<dyn FnMut()>>,
    thermal_state_changed: CallbackSlot<Box<dyn FnMut()>>,
    menus: RefCell<Vec<OwnedMenu>>,
}

impl Default for AndroidPlatform {
    fn default() -> Self {
        Self::new()
    }
}

impl AndroidPlatform {
    pub fn new() -> Self {
        let dispatcher = Arc::new(AndroidDispatcher::new());
        if DISPATCHER.set(dispatcher.clone()).is_err() {
            log::warn!("gpui android: a dispatcher was already installed");
        }
        let shared_dispatcher = dispatcher.clone() as Arc<dyn gpui::PlatformDispatcher>;
        let background_executor = BackgroundExecutor::new(shared_dispatcher.clone());
        let foreground_executor = ForegroundExecutor::new(shared_dispatcher);

        Self(Rc::new(AndroidPlatformState {
            application: AndroidApplicationState::default(),
            dispatcher,
            background_executor,
            foreground_executor,
            text_system: android_text_system(),
            gpu_context: Rc::new(RefCell::new(None)),
            windows: RefCell::new(Vec::new()),
            displays_changed: CallbackSlot::default(),
            keyboard_layout_changed: CallbackSlot::default(),
            thermal_state_changed: CallbackSlot::default(),
            menus: RefCell::new(Vec::new()),
        }))
    }

}

impl AndroidPlatformState {
    fn live_windows(&self) -> Vec<Rc<AndroidWindowState>> {
        let mut live = Vec::new();
        self.windows
            .borrow_mut()
            .retain(|window| match window.upgrade() {
                Some(window) => {
                    live.push(window);
                    true
                }
                None => false,
            });
        live
    }

    /// The window that receives input: the active one, else the first open one.
    pub(super) fn primary_window(&self) -> Option<Rc<AndroidWindowState>> {
        let live = self.live_windows();
        live.iter()
            .find(|window| window.is_active())
            .or_else(|| live.first())
            .cloned()
    }

    /// Delivers queued frame requests, returning whether any window drew.
    pub(super) fn deliver_frames(&self) -> bool {
        let mut drew = false;
        for window in self.live_windows() {
            drew |= window.deliver_frame();
        }
        drew
    }

    pub(super) fn has_drawable_window(&self) -> bool {
        self.live_windows()
            .iter()
            .any(|window| window.has_surface())
    }

    pub(super) fn request_frames(&self) {
        for window in self.live_windows() {
            window.request_frame();
        }
    }

    pub(super) fn resume_frames(&self) {
        for window in self.live_windows() {
            window.mark_frame_pending();
        }
        super::frame_source::resume();
    }

    /// Applies a new native window to every open window after the activity was
    /// recreated. GPUI keeps its own window across the transition.
    pub(super) fn attach_native_window(&self, native_window: ndk::native_window::NativeWindow) {
        let windows = self.live_windows();
        if windows.is_empty() {
            return;
        }
        for window in windows {
            window.attach_native_window(native_window.clone());
        }
    }

    pub(super) fn detach_native_windows(&self) {
        for window in self.live_windows() {
            window.detach_native_window();
        }
    }

    /// Reports the destroyed activity to GPUI, which keeps its application
    /// state alive until the last window closes.
    pub(super) fn close_windows(&self) {
        for window in self.live_windows() {
            window.close();
        }
    }

    pub(super) fn apply_configuration(&self) {
        let Some(app) = application::current_app() else {
            return;
        };
        let appearance = android_window::current_appearance(&app);
        let scale_factor = android_window::current_scale_factor(&app);
        for window in self.live_windows() {
            window.set_appearance(appearance);
            window.set_scale_factor(scale_factor);
        }
    }

    pub(super) fn update_geometry(&self) {
        for window in self.live_windows() {
            // The native window reports the current drawable size, which is the
            // only geometry signal the NDK exposes.
            if let Some(native_window) = self.application.native_window() {
                window.update_geometry(gpui::size(
                    gpui::DevicePixels(native_window.width().max(1)),
                    gpui::DevicePixels(native_window.height().max(1)),
                ));
            }
        }
    }

    pub(super) fn set_lifecycle(&self, phase: AppLifecyclePhase) {
        for window in self.live_windows() {
            window.lifecycle(phase);
        }
        self.application.app_lifecycle.with(|callback| callback(phase));
    }

    pub(super) fn set_active(&self, active: bool) {
        for window in self.live_windows() {
            window.set_active(active);
        }
    }

    pub(super) fn notify_memory_warning(&self) {
        self.application.memory_warning.with(|callback| callback());
    }

    pub(super) fn update_insets(&self, safe_area: [i32; 4], ime: [i32; 4]) {
        for window in self.live_windows() {
            window.set_raw_insets(safe_area, ime);
        }
    }
}

impl Platform for AndroidPlatform {
    fn platform_info(&self) -> PlatformInfo {
        PlatformInfo {
            os: OperatingSystem::Android,
            target: PlatformTarget::Native,
        }
    }

    fn gestures(&self) -> Option<Rc<dyn gpui::PlatformGestures>> {
        Some(Rc::new(AndroidGestures))
    }

    fn background_executor(&self) -> BackgroundExecutor {
        self.0.background_executor.clone()
    }

    fn foreground_executor(&self) -> ForegroundExecutor {
        self.0.foreground_executor.clone()
    }

    fn text_system(&self) -> Arc<dyn PlatformTextSystem> {
        self.0.text_system.clone()
    }

    fn run(&self, on_finish_launching: Box<dyn 'static + FnOnce()>) {
        application::run(&self.0, on_finish_launching);
    }

    fn quit(&self) {
        self.0.application.request_quit();
    }

    fn restart(&self, _binary_path: Option<PathBuf>, _arguments: Vec<std::ffi::OsString>) {
        // Android owns the activity lifecycle, so the process cannot restart
        // itself. Finish instead and let the launcher start a new activity.
        log::warn!("gpui android: restart is not supported; quitting instead");
        self.quit();
    }

    fn activate(&self, _ignoring_other_apps: bool) {
        self.0.set_active(true);
    }

    fn hide(&self) {}

    fn hide_other_apps(&self) {}

    fn unhide_other_apps(&self) {}

    fn displays(&self) -> Vec<Rc<dyn PlatformDisplay>> {
        self.primary_display().into_iter().collect()
    }

    fn primary_display(&self) -> Option<Rc<dyn PlatformDisplay>> {
        let window = self.0.primary_window()?;
        Some(window.display())
    }

    fn active_window(&self) -> Option<AnyWindowHandle> {
        self.0
            .live_windows()
            .into_iter()
            .find(|window| window.is_active())
            .map(|window| window.handle())
    }

    fn open_window(
        &self,
        handle: AnyWindowHandle,
        options: WindowParams,
    ) -> Result<Box<dyn gpui::PlatformWindow>> {
        let app = application::current_app()
            .ok_or_else(|| anyhow!("gpui android: no activity is installed"))?;
        let native_window = app
            .native_window()
            .ok_or_else(android_window::missing_native_window)?;
        let window = AndroidWindow::new(
            handle,
            options,
            self.0.gpu_context.clone(),
            native_window,
            android_window::current_scale_factor(&app),
            android_window::current_appearance(&app),
        )?;
        self.0.windows.borrow_mut().push(window.downgrade());
        Ok(Box::new(window))
    }

    fn window_appearance(&self) -> WindowAppearance {
        application::current_app()
            .map(|app| android_window::current_appearance(&app))
            .unwrap_or(WindowAppearance::Light)
    }

    fn open_url(&self, url: &str) {
        if super::open_url(url) {
            return;
        }
        // Without an intent there is nothing to hand the URL to, so a host that
        // registered a callback gets the chance to route it itself.
        log::warn!("gpui android: no URL opener is installed, requesting {url}");
        self.0
            .application
            .open_urls
            .with(|callback| callback(vec![url.to_string()]));
    }

    fn on_open_urls(&self, callback: Box<dyn FnMut(Vec<String>)>) {
        self.0.application.open_urls.set(callback);
    }

    fn register_url_scheme(&self, _url: &str) -> Task<Result<()>> {
        // URL schemes on Android are declared in the manifest intent filters.
        Task::ready(Ok(()))
    }

    fn prompt_for_paths(
        &self,
        options: PathPromptOptions,
    ) -> oneshot::Receiver<Result<Option<Vec<PathBuf>>>> {
        let Some(bridge) = super::path_prompt_bridge() else {
            return unsupported_prompt("file picker");
        };
        // The system picker hands back documents, which are copied into the
        // app's cache; a tree copy of an arbitrary folder is not something the
        // editor can work with, so a folder request falls back to the in-app
        // prompt.
        if options.directories {
            return failed_prompt(
                "gpui android: the system picker opens files, not folders".to_string(),
            );
        }
        let (sender, receiver) = oneshot::channel();
        bridge.pick_files(options.multiple, sender);
        receiver
    }

    fn prompt_for_new_path(
        &self,
        _directory: &Path,
        suggested_name: Option<&str>,
    ) -> oneshot::Receiver<Result<Option<PathBuf>>> {
        let Some(bridge) = super::path_prompt_bridge() else {
            return unsupported_prompt("save dialog");
        };
        let (sender, receiver) = oneshot::channel();
        bridge.pick_new_file(suggested_name.map(str::to_string), sender);
        receiver
    }

    fn can_select_mixed_files_and_dirs(&self) -> bool {
        false
    }

    fn reveal_path(&self, _path: &Path) {}

    fn open_with_system(&self, _path: &Path) {}

    fn on_quit(&self, callback: Box<dyn FnMut() -> bool>) {
        self.0.application.quit.set(callback);
    }

    fn on_reopen(&self, _callback: Box<dyn FnMut()>) {}

    fn on_system_sleep(&self, _callback: Box<dyn FnMut()>) {}

    fn on_system_wake(&self, _callback: Box<dyn FnMut()>) {}

    fn on_app_lifecycle(&self, callback: Box<dyn FnMut(AppLifecyclePhase)>) {
        self.0.application.app_lifecycle.set(callback);
    }

    fn on_memory_warning(&self, callback: Box<dyn FnMut()>) {
        self.0.application.memory_warning.set(callback);
    }

    fn on_displays_changed(&self, callback: Box<dyn FnMut()>) {
        self.0.displays_changed.set(callback);
    }

    fn on_thermal_state_change(&self, callback: Box<dyn FnMut()>) {
        self.0.thermal_state_changed.set(callback);
    }

    fn thermal_state(&self) -> ThermalState {
        // The NDK API level this crate targets does not expose thermal status.
        ThermalState::Nominal
    }

    fn power_mode(&self) -> PowerMode {
        PowerMode::Unknown
    }

    fn prevent_idle_sleep(&self, reason: &str) -> Task<Result<ActivityGuard>> {
        log::warn!("gpui android: cannot keep the screen awake yet ({reason})");
        Task::ready(Err(anyhow!(
            "preventing idle sleep is not implemented on Android"
        )))
    }

    fn set_menus(&self, menus: Vec<Menu>, _keymap: &Keymap) {
        *self.0.menus.borrow_mut() = menus.into_iter().map(|menu| menu.owned()).collect();
    }

    fn get_menus(&self) -> Option<Vec<OwnedMenu>> {
        Some(self.0.menus.borrow().clone())
    }

    fn set_dock_menu(&self, _menu: Vec<MenuItem>, _keymap: &Keymap) {}

    fn on_app_menu_action(&self, _callback: Box<dyn FnMut(&dyn Action)>) {}

    fn on_will_open_app_menu(&self, _callback: Box<dyn FnMut()>) {}

    fn on_validate_app_menu_command(&self, _callback: Box<dyn FnMut(&dyn Action) -> bool>) {}

    fn app_path(&self) -> Result<PathBuf> {
        let app = application::current_app()
            .ok_or_else(|| anyhow!("gpui android: no activity is installed"))?;
        app.internal_data_path()
            .ok_or_else(|| anyhow!("gpui android: the activity has no internal data path"))
    }

    fn path_for_auxiliary_executable(&self, name: &str) -> Result<PathBuf> {
        Ok(self.app_path()?.join(name))
    }

    fn set_cursor_style(&self, _style: CursorStyle) {}

    fn hide_cursor_until_mouse_moves(&self) {}

    fn is_cursor_visible(&self) -> bool {
        false
    }

    fn should_auto_hide_scrollbars(&self) -> bool {
        true
    }

    fn read_from_clipboard(&self) -> Option<ClipboardItem> {
        super::read_clipboard_text().map(ClipboardItem::new_string)
    }

    fn write_to_clipboard(&self, item: ClipboardItem) {
        let Some(text) = item.text() else {
            log::warn!("gpui android: only text can be written to the clipboard");
            return;
        };
        super::write_clipboard_text(&text);
    }

    fn write_credentials(&self, _url: &str, _username: &str, _password: &[u8]) -> Task<Result<()>> {
        Task::ready(Err(anyhow!(
            "the Android keystore is not wired up yet"
        )))
    }

    fn read_credentials(&self, _url: &str) -> Task<Result<Option<(String, Vec<u8>)>>> {
        Task::ready(Err(anyhow!(
            "the Android keystore is not wired up yet"
        )))
    }

    fn delete_credentials(&self, _url: &str) -> Task<Result<()>> {
        Task::ready(Err(anyhow!(
            "the Android keystore is not wired up yet"
        )))
    }

    fn keyboard_layout(&self) -> Box<dyn PlatformKeyboardLayout> {
        Box::new(AndroidKeyboardLayout)
    }

    fn keyboard_mapper(&self) -> Rc<dyn PlatformKeyboardMapper> {
        Rc::new(gpui::DummyKeyboardMapper)
    }

    fn on_keyboard_layout_change(&self, callback: Box<dyn FnMut()>) {
        self.0.keyboard_layout_changed.set(callback);
    }
}

/// Builds the text system and gives it Android's system fonts.
///
/// cosmic-text discovers fonts from desktop font directories, which Android does
/// not have, so without this every glyph falls back to a missing-face box.
fn android_text_system() -> Arc<dyn PlatformTextSystem> {
    let text_system = CosmicTextSystem::new("sans-serif");
    let fonts = match load_system_fonts() {
        Ok(fonts) => fonts,
        Err(error) => {
            log::error!("gpui android: cannot read /system/fonts: {error}");
            return Arc::new(text_system);
        }
    };
    if fonts.is_empty() {
        log::error!("gpui android: /system/fonts holds no usable font files");
        return Arc::new(text_system);
    }
    let count = fonts.len();
    if let Err(error) = text_system.add_fonts(fonts) {
        log::error!("gpui android: cannot load system fonts: {error}");
    } else {
        log::info!("gpui android: loaded {count} system font files");
    }

    // `.SystemUIFont` resolves through this name, and cosmic-text matches
    // families by name only, so it has to be one the loaded fonts provide.
    let family = select_ui_font_family(&text_system.all_font_names());
    log::info!("gpui android: UI font family is {family}");
    text_system.set_system_font_fallback(&family);
    Arc::new(text_system)
}

/// Android ships Roboto; vendor images replace it, so the common substitutes
/// are tried before whatever the font database lists first.
const UI_FONT_FAMILIES: [&str; 4] = ["Roboto", "Noto Sans", "Open Sans", "Droid Sans"];

fn select_ui_font_family(names: &[String]) -> String {
    UI_FONT_FAMILIES
        .iter()
        .find_map(|preferred| {
            names
                .iter()
                .find(|name| name.eq_ignore_ascii_case(preferred))
        })
        .or_else(|| names.first())
        .cloned()
        .unwrap_or_else(|| UI_FONT_FAMILIES[0].to_string())
}

/// Fonts larger than this are skipped, to keep a pathological file from being
/// held in memory. The limit has to clear the CJK collections (`NotoSansCJK` is
/// about 19 MB, `NotoSerifCJK` about 24 MB): skipping them turns every Chinese,
/// Japanese, and Korean character into a missing glyph box.
const MAX_FONT_FILE_SIZE: u64 = 32 * 1024 * 1024;

fn load_apk_asset(app: &android_activity::AndroidApp, asset_path: &str) -> Result<Vec<u8>> {
    let asset_manager = app.asset_manager();
    let c_path = std::ffi::CString::new(asset_path)?;
    let mut asset = asset_manager
        .open(&c_path)
        .ok_or_else(|| anyhow!("asset not found: {asset_path}"))?;
    let bytes = asset
        .buffer()
        .map_err(|error| anyhow!("cannot read asset {asset_path}: {error}"))?;
    Ok(bytes.to_vec())
}

fn load_system_fonts() -> std::io::Result<Vec<std::borrow::Cow<'static, [u8]>>> {
    let mut fonts = Vec::new();
    let mut system_emoji_loaded = false;
    for entry in std::fs::read_dir("/system/fonts")? {
        let entry = match entry {
            Ok(entry) => entry,
            Err(error) => {
                log::error!("gpui android: cannot read a font directory entry: {error}");
                continue;
            }
        };
        let path = entry.path();
        let is_font = path
            .extension()
            .and_then(|extension| extension.to_str())
            .is_some_and(|extension| {
                matches!(extension.to_ascii_lowercase().as_str(), "ttf" | "otf" | "ttc")
            });
        if !is_font {
            continue;
        }
        match entry.metadata() {
            Ok(metadata) if metadata.len() > MAX_FONT_FILE_SIZE => {
                log::debug!(
                    "gpui android: skipping {} ({} bytes)",
                    path.display(),
                    metadata.len()
                );
                continue;
            }
            Ok(_) => {}
            Err(error) => {
                log::error!("gpui android: cannot stat {}: {error}", path.display());
                continue;
            }
        }
        let is_system_emoji = path
            .file_name()
            .and_then(|name| name.to_str())
            .is_some_and(|name| name.eq_ignore_ascii_case("NotoColorEmoji.ttf"));
        match std::fs::read(&path) {
            Ok(bytes) if is_system_emoji => {
                // Android 13+ ships a COLR v1 NotoColorEmoji that swash cannot
                // rasterize; registering it anyway would shadow the bundled CBDT font.
                if crate::android_helpers::font_has_cbdt_tables(&bytes) {
                    fonts.push(std::borrow::Cow::Owned(bytes));
                    system_emoji_loaded = true;
                } else {
                    log::info!(
                        "gpui android: system NotoColorEmoji.ttf lacks CBDT tables; will try bundled fallback"
                    );
                }
            }
            Ok(bytes) => fonts.push(std::borrow::Cow::Owned(bytes)),
            Err(error) => log::error!("gpui android: cannot read {}: {error}", path.display()),
        }
    }
    if !system_emoji_loaded {
        if let Some(app) = super::application::current_app() {
            match load_apk_asset(&app, "fonts/NotoColorEmoji.ttf") {
                Ok(bytes) if crate::android_helpers::font_has_cbdt_tables(&bytes) => {
                    log::info!(
                        "gpui android: loaded bundled CBDT emoji font from assets ({} bytes)",
                        bytes.len()
                    );
                    fonts.push(std::borrow::Cow::Owned(bytes));
                }
                Ok(_) => {
                    log::warn!("gpui android: bundled fonts/NotoColorEmoji.ttf lacks CBDT tables");
                }
                Err(error) => {
                    log::warn!("gpui android: failed to load bundled emoji font: {error:#}");
                }
            }
        } else {
            log::warn!("gpui android: no activity available to load bundled emoji font");
        }
    }
    Ok(fonts)
}

struct AndroidGestures;

impl gpui::PlatformGestures for AndroidGestures {
    fn tuning(&self) -> gpui::GestureTuning {
        gpui::GestureTuning {
            long_press_duration: std::time::Duration::from_millis(400),
            scroll_physics: gpui::ScrollPhysics::android(),
            ..gpui::GestureTuning::default()
        }
    }
}

struct AndroidKeyboardLayout;

impl PlatformKeyboardLayout for AndroidKeyboardLayout {
    fn id(&self) -> &str {
        "android-default"
    }

    fn name(&self) -> &str {
        "Android Default"
    }
}

fn unsupported_prompt<T>(what: &str) -> oneshot::Receiver<Result<T>> {
    failed_prompt(format!(
        "gpui android: the {what} is not implemented on Android"
    ))
}

/// A prompt that cannot be shown, which the caller reports to the user before
/// falling back to the in-app path prompt.
fn failed_prompt<T>(message: String) -> oneshot::Receiver<Result<T>> {
    let (sender, receiver) = oneshot::channel();
    if sender.send(Err(anyhow!(message))).is_err() {
        log::debug!("gpui android: a prompt receiver was dropped");
    }
    receiver
}
