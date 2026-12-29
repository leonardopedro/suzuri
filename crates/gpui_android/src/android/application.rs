//! The Android application run loop.
//!
//! `android_main` is started by `android-activity` on a thread of its own. That
//! thread owns the `ALooper` loop, so [`run`] blocks there until the activity is
//! destroyed, pumping both the looper and GPUI's foreground executor.
//!
//! The first `InitWindow` is when the activity first owns a native window, so
//! the launch callback is deferred until then: GPUI cannot open a window before
//! there is a surface to render into.

use super::{CallbackSlot, init_logger, input, platform::AndroidPlatformState};
use android_activity::{AndroidApp, MainEvent, PollEvent};
use gpui::AppLifecyclePhase;
use parking_lot::Mutex;
use std::{cell::RefCell, sync::OnceLock};

// One activity owns the process at a time, so the current handle is global. It
// is replaced when Android recreates the activity.
static CURRENT_APP: OnceLock<Mutex<Option<AndroidApp>>> = OnceLock::new();

fn current_app_cell() -> &'static Mutex<Option<AndroidApp>> {
    CURRENT_APP.get_or_init(|| Mutex::new(None))
}

/// Makes the activity available to the platform before it is constructed.
///
/// Call this from `android_main` before building the GPUI application, because
/// the platform's dispatcher needs the activity's looper to schedule frames.
pub fn install_app(app: AndroidApp) {
    init_logger();
    *current_app_cell().lock() = Some(app);
}

pub(super) fn current_app() -> Option<AndroidApp> {
    current_app_cell().lock().clone()
}

#[derive(Default)]
pub(super) struct AndroidApplicationState {
    finish_launching: RefCell<Option<Box<dyn FnOnce()>>>,
    pub(super) quit: CallbackSlot<Box<dyn FnMut() -> bool>>,
    pub(super) open_urls: CallbackSlot<Box<dyn FnMut(Vec<String>)>>,
    pub(super) app_lifecycle: CallbackSlot<Box<dyn FnMut(AppLifecyclePhase)>>,
    pub(super) memory_warning: CallbackSlot<Box<dyn FnMut()>>,
    quit_requested: std::cell::Cell<bool>,
}

impl AndroidApplicationState {
    pub(super) fn request_quit(&self) {
        if let Some(should_quit) = self.quit.with(|callback| callback()) {
            if !should_quit {
                return;
            }
        }
        self.quit_requested.set(true);
    }

    pub(super) fn quitting(&self) -> bool {
        self.quit_requested.get()
    }

    pub(super) fn native_window(&self) -> Option<ndk::native_window::NativeWindow> {
        current_app()?.native_window()
    }
}

pub(super) fn run(platform: &std::rc::Rc<AndroidPlatformState>, on_finish_launching: Box<dyn FnOnce()>) {
    let Some(app) = current_app() else {
        log::error!("gpui android: `install_app` must be called from `android_main` first");
        return;
    };

    platform.dispatcher.set_waker(app.create_waker());
    super::frame_source::install();
    platform
        .application
        .finish_launching
        .replace(Some(on_finish_launching));

    let mut launched = false;
    loop {
        input::answer_text_query(platform);
        deliver_text_input(platform);
        if let Some((safe_area, ime)) = super::take_window_insets_update() {
            platform.update_insets(safe_area, ime);
        }
        if super::take_memory_warning() {
            platform.notify_memory_warning();
        }
        while platform.dispatcher.run_foreground_tasks() {}

        let can_draw = platform.has_drawable_window();
        if can_draw && super::frame_source::take_frame() {
            platform.deliver_frames();
        }

        if platform.application.quitting() {
            break;
        }

        let timeout = super::frame_source::poll_timeout(can_draw);
        app.poll_events(Some(timeout), |event| match event {
            PollEvent::Main(event) => handle_main_event(platform, &app, event, &mut launched),
            _ => {}
        });

        deliver_input_events(platform, &app);
    }

    platform.detach_native_windows();
    platform.close_windows();
}

fn handle_main_event(
    platform: &AndroidPlatformState,
    app: &AndroidApp,
    event: MainEvent<'_>,
    launched: &mut bool,
) {
    match event {
        MainEvent::InitWindow { .. } => {
            let Some(native_window) = app.native_window() else {
                log::error!("gpui android: InitWindow without a native window");
                return;
            };
            if *launched {
                platform.attach_native_window(native_window);
            } else {
                *launched = true;
                if let Some(on_finish_launching) = platform
                    .application
                    .finish_launching
                    .borrow_mut()
                    .take()
                {
                    on_finish_launching();
                }
            }
            platform.resume_frames();
        }
        MainEvent::TerminateWindow { .. } => {
            platform.detach_native_windows();
        }
        MainEvent::WindowResized { .. }
        | MainEvent::ContentRectChanged { .. }
        | MainEvent::InsetsChanged { .. } => {
            platform.update_geometry();
            platform.request_frames();
        }
        MainEvent::RedrawNeeded { .. } => {
            platform.request_frames();
        }
        MainEvent::GainedFocus => {
            platform.set_lifecycle(AppLifecyclePhase::Active);
            platform.request_frames();
        }
        MainEvent::LostFocus => {
            platform.set_lifecycle(AppLifecyclePhase::Inactive);
        }
        MainEvent::Resume { .. } => {
            platform.set_lifecycle(AppLifecyclePhase::Foreground);
            platform.resume_frames();
        }
        MainEvent::Pause => {
            platform.set_lifecycle(AppLifecyclePhase::Background);
        }
        MainEvent::LowMemory => {
            platform.notify_memory_warning();
        }
        MainEvent::Destroy => {
            platform.application.request_quit();
        }
        MainEvent::ConfigChanged { .. } => {
            platform.apply_configuration();
            platform.update_geometry();
            platform.request_frames();
        }
        MainEvent::InputAvailable
        | MainEvent::Start
        | MainEvent::Stop
        | MainEvent::SaveState { .. } => {}
        _ => {}
    }
}

// Edits from the soft keyboard are queued by the Java thread; applying them
// here keeps window state on the run loop's thread.
fn deliver_text_input(platform: &AndroidPlatformState) {
    while let Some(event) = input::take_text_input() {
        input::dispatch_text(platform, event);
    }
}

fn deliver_input_events(platform: &AndroidPlatformState, app: &AndroidApp) {
    let mut events = match app.input_events_iter() {
        Ok(events) => events,
        Err(error) => {
            log::error!("gpui android: failed to read input events: {error}");
            return;
        }
    };
    loop {
        let had_event = events.next(|event| input::dispatch(platform, event));
        if !had_event {
            return;
        }
    }
}
