//! The Android implementation of [`PlatformWindow`].
//!
//! A window's GPU surface lives between `InitWindow` and `TerminateWindow`, so
//! the renderer is created once and its surface is torn down and rebuilt across
//! activity recreation. Everything else in the window is process-lived state.

use super::{AndroidDisplay, CallbackSlot};
use anyhow::{Context as _, anyhow};
use futures::channel::oneshot;
use gpui::{
    AnyWindowHandle, AppLifecyclePhase, Bounds, Capslock, DevicePixels, DispatchEventResult, Edges,
    KeyDownEvent, KeyUpEvent, Modifiers, MouseButton, MouseDownEvent, MouseExitEvent,
    MouseMoveEvent, MouseUpEvent, Pixels, Point, PromptButton, PromptLevel, RequestFrameOptions,
    Scene, ScrollDelta, ScrollEvent, ScrollSource, Size, TextInputStateChange, TouchEvent,
    TouchPhase, WindowAppearance, WindowBackgroundAppearance, WindowBounds, WindowInsets,
    WindowParams, WindowVisibility, px,
};
use gpui_wgpu::{GpuContext, WgpuRenderer, WgpuSurfaceConfig, wgpu};
use ndk::native_window::NativeWindow;
use raw_window_handle::{AndroidDisplayHandle, HasDisplayHandle, HasWindowHandle};
use std::{
    cell::{Cell, RefCell},
    ops::Range,
    rc::{Rc, Weak},
    sync::Arc,
};

/// A window handle that outlives individual native windows, so the renderer can
/// be handed to a new surface after the activity is recreated.
#[derive(Clone, Debug)]
struct AndroidRawWindow(NativeWindow);

impl HasWindowHandle for AndroidRawWindow {
    fn window_handle(
        &self,
    ) -> std::result::Result<raw_window_handle::WindowHandle<'_>, raw_window_handle::HandleError>
    {
        let handle = raw_window_handle::AndroidNdkWindowHandle::new(self.0.ptr().cast());
        Ok(unsafe {
            raw_window_handle::WindowHandle::borrow_raw(handle.into())
        })
    }
}

impl HasDisplayHandle for AndroidRawWindow {
    fn display_handle(
        &self,
    ) -> std::result::Result<raw_window_handle::DisplayHandle<'_>, raw_window_handle::HandleError>
    {
        Ok(unsafe { raw_window_handle::DisplayHandle::borrow_raw(AndroidDisplayHandle::new().into()) })
    }
}

pub struct AndroidWindow {
    state: Rc<AndroidWindowState>,
}

impl AndroidWindow {
    pub(super) fn new(
        handle: AnyWindowHandle,
        _options: WindowParams,
        gpu_context: GpuContext,
        native_window: NativeWindow,
        scale_factor: f32,
        appearance: WindowAppearance,
    ) -> anyhow::Result<Self> {
        let raw_window = AndroidRawWindow(native_window.clone());
        let drawable_size = native_window_size(&native_window);
        let config = surface_config(drawable_size);
        let renderer = WgpuRenderer::new(gpu_context.clone(), &raw_window, config, None)
            .context("failed to create the Android window renderer")?;
        let atlas = renderer.sprite_atlas().clone();
        let display = Rc::new(AndroidDisplay::new(drawable_size, scale_factor));
        let bounds = Bounds {
            origin: Point::default(),
            size: to_logical_size(drawable_size, scale_factor),
        };
        let (safe_area, ime) = super::latest_window_insets();
        Ok(Self {
            state: Rc::new(AndroidWindowState {
                handle,
                gpu_context,
                native_window: RefCell::new(Some(native_window)),
                renderer: RefCell::new(Some(renderer)),
                atlas,
                display,
                scale_factor: Cell::new(scale_factor),
                appearance,
                bounds: Cell::new(bounds),
                drawable_size: Cell::new(drawable_size),
                visibility: Cell::new(WindowVisibility::Visible),
                is_active: Cell::new(true),
                is_hovered: Cell::new(false),
                background_appearance: Cell::new(WindowBackgroundAppearance::Opaque),
                mouse_position: Cell::new(Point::default()),
                modifiers: Cell::new(Modifiers::default()),
                capslock: Cell::new(Capslock::default()),
                title: RefCell::new(String::new()),
                input_handler: RefCell::new(None),
                frame_pending: Cell::new(true),
                closed: Cell::new(false),
                request_frame: CallbackSlot::default(),
                input: CallbackSlot::default(),
                active_status_change: CallbackSlot::default(),
                visibility_change: CallbackSlot::default(),
                hover_status_change: CallbackSlot::default(),
                resize: CallbackSlot::default(),
                moved: CallbackSlot::default(),
                display_changed: CallbackSlot::default(),
                should_close: CallbackSlot::default(),
                hit_test_window_control: CallbackSlot::default(),
                close: CallbackSlot::default(),
                appearance_changed: CallbackSlot::default(),
                visual_viewport_changed: CallbackSlot::default(),
                back_handler: CallbackSlot::default(),
                back_enabled: Cell::new(false),
                raw_insets: Cell::new((safe_area, ime)),
                insets: RefCell::new(window_insets_from_raw(safe_area, ime, scale_factor)),
                insets_changed: CallbackSlot::default(),
                ime_bounds: Cell::new(Bounds::default()),
                in_text_input: Cell::new(false),
                soft_keyboard_show_count: Cell::new(0),
                last_pointer_kind: Cell::new(PointerKind::None),
            }),
        })
    }

    pub(super) fn downgrade(&self) -> Weak<AndroidWindowState> {
        Rc::downgrade(&self.state)
    }
}

pub(super) struct AndroidWindowState {
    handle: AnyWindowHandle,
    gpu_context: GpuContext,
    native_window: RefCell<Option<NativeWindow>>,
    renderer: RefCell<Option<WgpuRenderer>>,
    atlas: Arc<gpui_wgpu::WgpuAtlas>,
    display: Rc<AndroidDisplay>,
    scale_factor: Cell<f32>,
    appearance: WindowAppearance,
    bounds: Cell<Bounds<Pixels>>,
    drawable_size: Cell<Size<DevicePixels>>,
    visibility: Cell<WindowVisibility>,
    is_active: Cell<bool>,
    is_hovered: Cell<bool>,
    background_appearance: Cell<WindowBackgroundAppearance>,
    mouse_position: Cell<Point<Pixels>>,
    modifiers: Cell<Modifiers>,
    capslock: Cell<Capslock>,
    title: RefCell<String>,
    input_handler: RefCell<Option<gpui::PlatformInputHandler>>,
    frame_pending: Cell<bool>,
    closed: Cell<bool>,
    request_frame: CallbackSlot<Box<dyn FnMut(RequestFrameOptions)>>,
    input: CallbackSlot<Box<dyn FnMut(gpui::PlatformInput) -> DispatchEventResult>>,
    active_status_change: CallbackSlot<Box<dyn FnMut(bool)>>,
    visibility_change: CallbackSlot<Box<dyn FnMut(WindowVisibility)>>,
    hover_status_change: CallbackSlot<Box<dyn FnMut(bool)>>,
    resize: CallbackSlot<Box<dyn FnMut(Size<Pixels>, f32)>>,
    moved: CallbackSlot<Box<dyn FnMut()>>,
    display_changed: CallbackSlot<Box<dyn FnMut()>>,
    should_close: CallbackSlot<Box<dyn FnMut() -> bool>>,
    hit_test_window_control: CallbackSlot<Box<dyn FnMut() -> Option<gpui::WindowControlArea>>>,
    close: CallbackSlot<Box<dyn FnOnce()>>,
    appearance_changed: CallbackSlot<Box<dyn FnMut()>>,
    visual_viewport_changed: CallbackSlot<Box<dyn FnMut()>>,
    back_handler: CallbackSlot<Box<dyn FnMut()>>,
    back_enabled: Cell<bool>,
    raw_insets: Cell<([i32; 4], [i32; 4])>,
    insets: RefCell<WindowInsets>,
    insets_changed: CallbackSlot<Box<dyn FnMut(WindowInsets)>>,
    ime_bounds: Cell<Bounds<Pixels>>,
    in_text_input: Cell<bool>,
    soft_keyboard_show_count: Cell<u64>,
    last_pointer_kind: Cell<PointerKind>,
}

/// Last pointer device that interacted with the window. Cold-launch focus
/// starts at [`PointerKind::None`] so the soft keyboard does not cover half
/// the screen until the user actually taps a text field.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum PointerKind {
    None,
    Touch,
    Mouse,
}

fn should_show_keyboard_on_focus(pointer_kind: PointerKind) -> bool {
    pointer_kind == PointerKind::Touch
}

impl AndroidWindowState {
    pub(super) fn handle(&self) -> AnyWindowHandle {
        self.handle
    }

    pub(super) fn is_active(&self) -> bool {
        self.is_active.get()
    }

    pub(super) fn has_surface(&self) -> bool {
        !self.closed.get() && self.native_window.borrow().is_some()
    }

    pub(super) fn mark_frame_pending(&self) {
        self.frame_pending.set(true);
    }

    pub(super) fn display(&self) -> Rc<AndroidDisplay> {
        self.display.clone()
    }

    pub(super) fn set_scale_factor(&self, scale_factor: f32) {
        if scale_factor <= 0.0 {
            return;
        }
        let previous = self.scale_factor.replace(scale_factor);
        if previous == scale_factor {
            return;
        }
        self.update_geometry(self.drawable_size.get());
        let (safe_area, ime) = self.raw_insets.get();
        self.set_raw_insets(safe_area, ime);
    }

    pub(super) fn set_raw_insets(&self, safe_area: [i32; 4], ime: [i32; 4]) {
        self.raw_insets.set((safe_area, ime));
        let next = window_insets_from_raw(safe_area, ime, self.scale_factor.get());
        let mut current = self.insets.borrow_mut();
        if *current == next {
            return;
        }
        *current = next.clone();
        drop(current);
        self.insets_changed.with(|callback| callback(next));
        self.visual_viewport_changed.with(|callback| callback());
        self.request_frame();
    }

    /// Recreates the GPU surface for a native window the activity just created
    /// or replaced.
    pub(super) fn attach_native_window(&self, native_window: NativeWindow) {
        let raw_window = AndroidRawWindow(native_window.clone());
        let drawable_size = native_window_size(&native_window);
        let config = surface_config(drawable_size);

        let mut renderer_slot = self.renderer.borrow_mut();
        let instance = self
            .gpu_context
            .borrow()
            .as_ref()
            .map(|context| context.instance.clone());

        match (renderer_slot.as_mut(), instance) {
            (Some(renderer), Some(instance)) => {
                match renderer.replace_surface(&raw_window, config, &instance) {
                    Ok(()) => {
                        renderer.update_drawable_size(drawable_size);
                    }
                    Err(error) => {
                        renderer.destroy();
                        *renderer_slot = None;
                        log::error!("gpui android: failed to replace the window surface: {error:#}");
                    }
                }
            }
            _ => {
                match WgpuRenderer::new(self.gpu_context.clone(), &raw_window, config, None) {
                    Ok(renderer) => {
                        *renderer_slot = Some(renderer);
                    }
                    Err(error) => {
                        log::error!("gpui android: failed to create the window surface: {error:#}");
                    }
                }
            }
        }
        drop(renderer_slot);

        self.native_window.replace(Some(native_window));
        self.update_geometry(drawable_size);
        self.frame_pending.set(true);
        super::frame_source::resume();
    }

    /// Drops the GPU surface while keeping the renderer's device and atlas, so
    /// a recreated activity resumes without re-uploading glyphs.
    pub(super) fn detach_native_window(&self) {
        if let Some(renderer) = self.renderer.borrow_mut().as_mut() {
            renderer.unconfigure_surface();
        }
        drop(self.native_window.borrow_mut().take());
        self.set_visibility(WindowVisibility::Hidden);
    }

    pub(super) fn scale_factor(&self) -> f32 {
        self.scale_factor.get()
    }

    pub(super) fn update_geometry(&self, drawable_size: Size<DevicePixels>) {
        self.drawable_size.set(drawable_size);
        let scale_factor = self.scale_factor.get();
        let bounds = Bounds {
            origin: Point::default(),
            size: to_logical_size(drawable_size, scale_factor),
        };
        if self.bounds.get() == bounds {
            return;
        }
        self.bounds.set(bounds);
        let size = bounds.size;
        self.resize.with(|callback| callback(size, scale_factor));
        self.visual_viewport_changed.with(|callback| callback());
        self.request_frame();
    }

    pub(super) fn set_active(&self, active: bool) {
        if self.is_active.replace(active) == active {
            return;
        }
        self.active_status_change.with(|callback| callback(active));
        self.request_frame();
    }

    pub(super) fn set_visibility(&self, visibility: WindowVisibility) {
        if self.visibility.replace(visibility) == visibility {
            return;
        }
        self.visibility_change
            .with(|callback| callback(visibility));
    }

    pub(super) fn request_frame(&self) {
        self.frame_pending.set(true);
        super::frame_source::schedule_frame();
    }

    /// Delivers a queued frame request to GPUI, which draws from the callback.
    pub(super) fn deliver_frame(&self) -> bool {
        if self.closed.get() || !self.frame_pending.replace(false) {
            return false;
        }
        self.request_frame.with(|callback| {
            callback(RequestFrameOptions {
                require_presentation: true,
                force_render: false,
                signal_at: None,
                signal_source: gpui::FrameRequestSource::NativeCallback,
            })
        });
        true
    }

    pub(super) fn handle_input(&self, event: gpui::PlatformInput) -> DispatchEventResult {
        self.input.with(|callback| callback(event)).unwrap_or_default()
    }

    pub(super) fn touch(
        &self,
        id: u64,
        phase: TouchPhase,
        position: Point<Pixels>,
        force: Option<f32>,
    ) -> DispatchEventResult {
        self.mouse_position.set(position);
        self.handle_input(gpui::PlatformInput::Touch(TouchEvent {
            id: gpui::TouchId(id),
            phase,
            position,
            predicted_position: None,
            force,
        }))
    }

    pub(super) fn soft_keyboard_show_count(&self) -> u64 {
        self.soft_keyboard_show_count.get()
    }

    pub(super) fn set_last_pointer_kind(&self, kind: PointerKind) {
        self.last_pointer_kind.set(kind);
    }

    pub(super) fn last_pointer_kind(&self) -> PointerKind {
        self.last_pointer_kind.get()
    }

    pub(super) fn show_soft_keyboard(&self) {
        self.soft_keyboard_show_count
            .set(self.soft_keyboard_show_count.get().wrapping_add(1));
        let session = super::input::new_ime_session();
        super::show_soft_keyboard(session);
    }

    pub(super) fn targets_text_input(&self, position: Point<Pixels>) -> bool {
        let mut targets = false;
        self.with_input_handler(|handler| {
            targets = handler.query_accepts_text_input()
                && handler
                    .element_bounds()
                    .is_some_and(|bounds| bounds.contains(&position));
        });
        targets
    }

    pub(super) fn set_hovered(&self, hovered: bool) {
        if self.is_hovered.replace(hovered) == hovered {
            return;
        }
        self.hover_status_change.with(|callback| callback(hovered));
    }

    pub(super) fn mouse_down(
        &self,
        button: MouseButton,
        position: Point<Pixels>,
        modifiers: Modifiers,
        click_count: usize,
    ) {
        self.mouse_position.set(position);
        self.set_hovered(true);
        self.handle_input(gpui::PlatformInput::MouseDown(MouseDownEvent {
            button,
            position,
            modifiers,
            click_count,
            first_mouse: false,
        }));
    }

    pub(super) fn mouse_up(
        &self,
        button: MouseButton,
        position: Point<Pixels>,
        modifiers: Modifiers,
        click_count: usize,
    ) {
        self.mouse_position.set(position);
        self.handle_input(gpui::PlatformInput::MouseUp(MouseUpEvent {
            button,
            position,
            modifiers,
            click_count,
        }));
    }

    pub(super) fn mouse_move(
        &self,
        position: Point<Pixels>,
        pressed_button: Option<MouseButton>,
        modifiers: Modifiers,
    ) {
        self.mouse_position.set(position);
        self.set_hovered(true);
        self.handle_input(gpui::PlatformInput::MouseMove(MouseMoveEvent {
            position,
            pressed_button,
            modifiers,
        }));
    }

    pub(super) fn mouse_exit(
        &self,
        position: Point<Pixels>,
        pressed_button: Option<MouseButton>,
        modifiers: Modifiers,
    ) {
        self.set_hovered(false);
        self.handle_input(gpui::PlatformInput::MouseExited(MouseExitEvent {
            position,
            pressed_button,
            modifiers,
        }));
    }

    pub(super) fn scroll_wheel(
        &self,
        position: Point<Pixels>,
        delta: ScrollDelta,
        modifiers: Modifiers,
    ) {
        self.mouse_position.set(position);
        self.handle_input(gpui::PlatformInput::Scroll(ScrollEvent {
            position,
            delta,
            modifiers,
            touch_phase: TouchPhase::Moved,
            source: ScrollSource::Pointer,
        }));
    }

    pub(super) fn update_modifiers(&self, modifiers: Modifiers, capslock: Capslock) {
        self.capslock.set(capslock);
        if self.modifiers.replace(modifiers) == modifiers {
            return;
        }
        self.handle_input(gpui::PlatformInput::ModifiersChanged(
            gpui::ModifiersChangedEvent {
                modifiers,
                capslock,
            },
        ));
    }

    /// Dispatches a key press and reports whether something still wants it, so
    /// the caller can insert the key's character when nothing did.
    pub(super) fn key_down(&self, keystroke: gpui::Keystroke, is_held: bool) -> bool {
        self.handle_input(gpui::PlatformInput::KeyDown(KeyDownEvent {
            keystroke,
            is_held,
            prefer_character_input: false,
        }))
        .propagate
    }

    pub(super) fn key_up(&self, keystroke: gpui::Keystroke) {
        self.handle_input(gpui::PlatformInput::KeyUp(KeyUpEvent { keystroke }));
    }

    /// Inserts text typed by a hardware key.
    pub(super) fn insert_text(&self, text: &str) {
        self.with_input_handler(|handler| handler.replace_text_in_range(None, text));
    }

    /// Commits text from the soft keyboard and clears any active composition.
    pub(super) fn commit_text(&self, text: &str) {
        self.with_text_input_guard(|| {
            self.with_input_handler(|handler| {
                handler.replace_text_in_range(None, text);
                handler.unmark_text();
            });
        });
    }

    /// Shows the IME's in-progress text without committing it.
    pub(super) fn set_composing_text(&self, text: &str, selected_range: Option<Range<usize>>) {
        self.with_text_input_guard(|| {
            self.with_input_handler(|handler| {
                handler.replace_and_mark_text_in_range(None, text, selected_range);
            });
        });
    }

    pub(super) fn unmark_text(&self) {
        self.with_text_input_guard(|| {
            self.with_input_handler(|handler| handler.unmark_text());
        });
    }

    /// Deletes UTF-16 units or Unicode code points around the caret without
    /// pulling the whole buffer across the input handler.
    pub(super) fn delete_surrounding_text(&self, before: usize, after: usize, code_points: bool) {
        if before == 0 && after == 0 {
            return;
        }
        self.with_text_input_guard(|| {
            self.with_input_handler(|handler| {
                let Some(selection) = handler.selected_text_range(false) else {
                    return;
                };
                let window_range = crate::android_helpers::local_deletion_window(
                    selection.range.clone(),
                    before,
                    after,
                    code_points,
                );
                let mut adjusted = None;
                let Some(text) = handler.text_for_range(window_range.clone(), &mut adjusted) else {
                    return;
                };
                let base = adjusted.map_or(window_range.start, |range| range.start);
                let text_utf16_len = text.encode_utf16().count();
                let local_selection = selection
                    .range
                    .start
                    .saturating_sub(base)
                    .min(text_utf16_len)
                    ..selection
                        .range
                        .end
                        .saturating_sub(base)
                        .min(text_utf16_len);
                let local_delete = crate::android_helpers::deletion_range(
                    &text,
                    local_selection,
                    before,
                    after,
                    code_points,
                );
                let document_range = base.saturating_add(local_delete.start)
                    ..base.saturating_add(local_delete.end);
                if document_range.start < document_range.end {
                    handler.replace_text_in_range(Some(document_range), "");
                }
            });
        });
    }

    fn with_text_input_guard(&self, run: impl FnOnce()) {
        // Editor updates emit SelectionChanged/ContentChanged synchronously;
        // guarding prevents our own IME edit from resetting composition.
        let previous = self.in_text_input.replace(true);
        run();
        self.in_text_input.set(previous);
    }

    /// Reads the text on both sides of the caret, which is what the IME asks
    /// for through `InputConnection`.
    pub(super) fn text_around_cursor(&self, before: usize, after: usize) -> Option<(String, String)> {
        let mut text = None;
        self.with_input_handler(|handler| {
            let Some(selection) = handler.selected_text_range(false) else {
                return;
            };
            let start = selection.range.start.saturating_sub(before);
            let text_before = handler
                .text_for_range(start..selection.range.start, &mut None)
                .unwrap_or_default();
            let end = selection.range.end;
            let text_after = handler
                .text_for_range(end..end.saturating_add(after), &mut None)
                .unwrap_or_default();
            text = Some((text_before, text_after));
        });
        text
    }

    // The handler must be taken out of the slot while it runs: it dispatches
    // window updates, which would otherwise re-enter the borrow.
    fn with_input_handler(&self, run: impl FnOnce(&mut gpui::PlatformInputHandler)) {
        let Some(mut handler) = self.input_handler.borrow_mut().take() else {
            return;
        };
        run(&mut handler);
        drop(self.input_handler.borrow_mut().replace(handler));
    }

    pub(super) fn lifecycle(&self, phase: AppLifecyclePhase) {
        let visible = matches!(
            phase,
            AppLifecyclePhase::Active | AppLifecyclePhase::Inactive | AppLifecyclePhase::Foreground
        );
        self.set_visibility(if visible {
            WindowVisibility::Visible
        } else {
            WindowVisibility::Hidden
        });
        self.set_active(phase == AppLifecyclePhase::Active);
    }

    /// Reports the activity's destruction to GPUI as a window close, since the
    /// activity will not deliver another frame.
    pub(super) fn close(&self) {
        if self.closed.replace(true) {
            return;
        }
        self.frame_pending.set(false);
        if let Some(callback) = self.close.take() {
            callback();
        }
    }

    pub(super) fn set_appearance(&self, appearance: WindowAppearance) {
        if self.appearance == appearance {
            return;
        }
        self.appearance_changed.with(|callback| callback());
        self.request_frame();
    }

    /// Runs the system back handler when the application claims it, or sends
    /// `escape` so open GPUI menus/modals dismiss cleanly on Android Back. An
    /// unclaimed back gesture finishes the activity.
    pub(super) fn press_back(&self) -> bool {
        if self.back_enabled.get() {
            self.back_handler.with(|callback| callback());
            return true;
        }
        let escape = gpui::Keystroke {
            modifiers: Modifiers::default(),
            key: "escape".into(),
            key_char: None,
        };
        let propagate = self.key_down(escape.clone(), false);
        if !propagate {
            self.key_up(escape);
            return true;
        }
        false
    }

    fn native_handle(&self) -> Option<NativeWindow> {
        self.native_window.borrow().clone()
    }
}

impl HasWindowHandle for AndroidWindowState {
    fn window_handle(
        &self,
    ) -> std::result::Result<raw_window_handle::WindowHandle<'_>, raw_window_handle::HandleError>
    {
        let native_window = self
            .native_handle()
            .ok_or(raw_window_handle::HandleError::Unavailable)?;
        let handle = raw_window_handle::AndroidNdkWindowHandle::new(native_window.ptr().cast());
        Ok(unsafe {
            raw_window_handle::WindowHandle::borrow_raw(handle.into())
        })
    }
}

impl HasDisplayHandle for AndroidWindowState {
    fn display_handle(
        &self,
    ) -> std::result::Result<raw_window_handle::DisplayHandle<'_>, raw_window_handle::HandleError>
    {
        Ok(unsafe { raw_window_handle::DisplayHandle::borrow_raw(AndroidDisplayHandle::new().into()) })
    }
}

impl HasWindowHandle for AndroidWindow {
    fn window_handle(
        &self,
    ) -> std::result::Result<raw_window_handle::WindowHandle<'_>, raw_window_handle::HandleError>
    {
        self.state.window_handle()
    }
}

impl HasDisplayHandle for AndroidWindow {
    fn display_handle(
        &self,
    ) -> std::result::Result<raw_window_handle::DisplayHandle<'_>, raw_window_handle::HandleError>
    {
        self.state.display_handle()
    }
}

impl gpui::PlatformWindow for AndroidWindow {
    fn bounds(&self) -> Bounds<Pixels> {
        self.state.bounds.get()
    }

    fn is_maximized(&self) -> bool {
        false
    }

    fn window_bounds(&self) -> WindowBounds {
        WindowBounds::Windowed(self.state.bounds.get())
    }

    fn content_size(&self) -> Size<Pixels> {
        self.state.bounds.get().size
    }

    fn resize(&mut self, size: Size<Pixels>) {
        let scale_factor = self.state.scale_factor.get();
        let drawable_size = Size {
            width: DevicePixels((f32::from(size.width) * scale_factor).round() as i32),
            height: DevicePixels((f32::from(size.height) * scale_factor).round() as i32),
        };
        if let Some(renderer) = self.state.renderer.borrow_mut().as_mut() {
            renderer.update_drawable_size(drawable_size);
        }
        self.state.update_geometry(drawable_size);
    }

    fn scale_factor(&self) -> f32 {
        self.state.scale_factor.get()
    }

    fn appearance(&self) -> WindowAppearance {
        self.state.appearance
    }

    fn display(&self) -> Option<Rc<dyn gpui::PlatformDisplay>> {
        Some(self.state.display())
    }

    fn mouse_position(&self) -> Point<Pixels> {
        self.state.mouse_position.get()
    }

    fn modifiers(&self) -> Modifiers {
        self.state.modifiers.get()
    }

    fn capslock(&self) -> Capslock {
        self.state.capslock.get()
    }

    fn set_input_handler(&mut self, input_handler: gpui::PlatformInputHandler) {
        drop(self.state.input_handler.replace(Some(input_handler)));
    }

    fn take_input_handler(&mut self) -> Option<gpui::PlatformInputHandler> {
        self.state.input_handler.borrow_mut().take()
    }

    fn prompt(
        &self,
        _level: PromptLevel,
        _msg: &str,
        _detail: Option<&str>,
        _answers: &[PromptButton],
    ) -> Option<oneshot::Receiver<usize>> {
        // Native dialogs need Java glue the APK does not ship yet.
        None
    }

    fn activate(&self) {
        self.state.set_active(true);
    }

    fn is_active(&self) -> bool {
        self.state.is_active.get()
    }

    fn visibility(&self) -> WindowVisibility {
        self.state.visibility.get()
    }

    fn is_hovered(&self) -> bool {
        self.state.is_hovered.get()
    }

    fn background_appearance(&self) -> WindowBackgroundAppearance {
        self.state.background_appearance.get()
    }

    fn set_title(&mut self, title: &str) {
        drop(self.state.title.replace(title.to_string()));
    }

    fn set_background_appearance(&self, background_appearance: WindowBackgroundAppearance) {
        self.state.background_appearance.set(background_appearance);
        let transparent = background_appearance == WindowBackgroundAppearance::Transparent;
        if let Some(renderer) = self.state.renderer.borrow_mut().as_mut() {
            renderer.update_transparency(transparent);
        }
    }

    fn minimize(&self) {}

    fn zoom(&self) {}

    fn toggle_fullscreen(&self) {}

    fn is_fullscreen(&self) -> bool {
        true
    }

    fn frame_waker(&self) -> Option<Rc<dyn Fn()>> {
        let weak = Rc::downgrade(&self.state);
        Some(Rc::new(move || {
            if let Some(state) = weak.upgrade() {
                state.request_frame();
            }
        }))
    }

    fn on_request_frame(&self, callback: Box<dyn FnMut(RequestFrameOptions)>) {
        self.state.request_frame.set(callback);
    }

    fn on_input(
        &self,
        callback: Box<dyn FnMut(gpui::PlatformInput) -> DispatchEventResult>,
    ) {
        self.state.input.set(callback);
    }

    fn on_active_status_change(&self, callback: Box<dyn FnMut(bool)>) {
        self.state.active_status_change.set(callback);
    }

    fn on_visibility_change(&self, callback: Box<dyn FnMut(WindowVisibility)>) {
        self.state.visibility_change.set(callback);
    }

    fn on_hover_status_change(&self, callback: Box<dyn FnMut(bool)>) {
        self.state.hover_status_change.set(callback);
    }

    fn on_resize(&self, callback: Box<dyn FnMut(Size<Pixels>, f32)>) {
        self.state.resize.set(callback);
    }

    fn on_moved(&self, callback: Box<dyn FnMut()>) {
        self.state.moved.set(callback);
    }

    fn on_display_changed(&self, callback: Box<dyn FnMut()>) {
        self.state.display_changed.set(callback);
    }

    fn on_should_close(&self, callback: Box<dyn FnMut() -> bool>) {
        self.state.should_close.set(callback);
    }

    fn on_hit_test_window_control(
        &self,
        callback: Box<dyn FnMut() -> Option<gpui::WindowControlArea>>,
    ) {
        self.state.hit_test_window_control.set(callback);
    }

    fn on_close(&self, callback: Box<dyn FnOnce()>) {
        self.state.close.set(callback);
    }

    fn on_appearance_changed(&self, callback: Box<dyn FnMut()>) {
        self.state.appearance_changed.set(callback);
    }

    fn on_visual_viewport_changed(&self, callback: Box<dyn FnMut()>) {
        self.state.visual_viewport_changed.set(callback);
    }

    fn draw(&self, scene: &Scene) {
        let mut renderer = self.state.renderer.borrow_mut();
        let Some(renderer) = renderer.as_mut() else {
            return;
        };
        if !renderer.draw(scene) {
            log::debug!("gpui android: frame not presented");
        }
    }

    fn schedule_frame(&self) {
        self.state.request_frame();
    }

    fn sprite_atlas(&self) -> Arc<dyn gpui::PlatformAtlas> {
        self.state.atlas.clone()
    }

    fn is_subpixel_rendering_supported(&self) -> bool {
        false
    }

    fn gpu_specs(&self) -> Option<gpui::GpuSpecs> {
        self.state.renderer.borrow().as_ref()?.gpu_specs()
    }

    fn update_ime_position(&self, bounds: Bounds<Pixels>) {
        // Kept for the IME glue that will place the candidate window.
        self.state.ime_bounds.set(bounds);
    }

    fn show_soft_keyboard(&self) {
        self.state.show_soft_keyboard();
    }

    fn hide_soft_keyboard(&self) {
        if super::input::is_composing() {
            self.state.unmark_text();
        }
        let session = super::input::new_ime_session();
        super::hide_soft_keyboard(session);
    }

    // On a touch device a text field has to raise the keyboard as soon as it
    // takes focus, because nothing else in the editor asks for it.
    fn text_input_state_changed(&self, change: TextInputStateChange) {
        match change {
            TextInputStateChange::FocusGained => {
                if should_show_keyboard_on_focus(self.state.last_pointer_kind()) {
                    self.show_soft_keyboard();
                }
            }
            TextInputStateChange::FocusLost => self.hide_soft_keyboard(),
            TextInputStateChange::SelectionChanged | TextInputStateChange::ContentChanged => {
                if !self.state.in_text_input.get() && super::input::is_composing() {
                    super::input::finish_composition(&self.state);
                }
            }
        }
    }

    fn insets(&self) -> WindowInsets {
        self.state.insets.borrow().clone()
    }

    fn on_insets_changed(&self, callback: Box<dyn FnMut(WindowInsets)>) {
        self.state.insets_changed.set(callback);
    }

    fn set_back_handler(&self, callback: Box<dyn FnMut()>) {
        self.state.back_handler.set(callback);
    }

    fn set_back_enabled(&self, enabled: bool) {
        self.state.back_enabled.set(enabled);
    }
}

fn native_window_size(native_window: &NativeWindow) -> Size<DevicePixels> {
    Size {
        width: DevicePixels(native_window.width().max(1)),
        height: DevicePixels(native_window.height().max(1)),
    }
}

fn to_logical_size(size: Size<DevicePixels>, scale_factor: f32) -> Size<Pixels> {
    let scale_factor = if scale_factor > 0.0 { scale_factor } else { 1.0 };
    gpui::size(
        px(size.width.0 as f32 / scale_factor),
        px(size.height.0 as f32 / scale_factor),
    )
}

fn window_insets_from_raw(safe_area: [i32; 4], ime: [i32; 4], scale_factor: f32) -> WindowInsets {
    let [safe_left, safe_top, safe_right, safe_bottom] =
        crate::android_helpers::scale_insets(safe_area, scale_factor);
    let [ime_left, ime_top, ime_right, ime_bottom] =
        crate::android_helpers::scale_insets(ime, scale_factor);
    WindowInsets {
        safe_area: Edges {
            top: px(safe_top),
            right: px(safe_right),
            bottom: px(safe_bottom),
            left: px(safe_left),
        },
        ime: Edges {
            top: px(ime_top),
            right: px(ime_right),
            bottom: px(ime_bottom),
            left: px(ime_left),
        },
        ..WindowInsets::default()
    }
}

fn surface_config(size: Size<DevicePixels>) -> WgpuSurfaceConfig {
    WgpuSurfaceConfig {
        size,
        transparent: false,
        // Triple buffering keeps `get_current_texture` from blocking while the
        // activity transitions between foreground and background.
        preferred_present_mode: Some(wgpu::PresentMode::Mailbox),
    }
}

pub(super) fn current_scale_factor(app: &android_activity::AndroidApp) -> f32 {
    match app.config().density() {
        Some(density) => (density as f32 / 160.0).max(1.0),
        None => 1.0,
    }
}

pub(super) fn current_appearance(app: &android_activity::AndroidApp) -> WindowAppearance {
    match app.config().ui_mode_night() {
        ndk::configuration::UiModeNight::Yes => WindowAppearance::Dark,
        _ => WindowAppearance::Light,
    }
}

pub(super) fn missing_native_window() -> anyhow::Error {
    anyhow!("Android has no native window until the activity delivers InitWindow")
}

#[cfg(test)]
mod tests {
    use super::{PointerKind, should_show_keyboard_on_focus};

    #[test]
    fn focus_opens_soft_keyboard_only_after_touch() {
        assert!(!should_show_keyboard_on_focus(PointerKind::None));
        assert!(!should_show_keyboard_on_focus(PointerKind::Mouse));
        assert!(should_show_keyboard_on_focus(PointerKind::Touch));
    }
}
