use std::cell::Cell;
use std::rc::Rc;
use std::sync::Arc;

use gpui::{
    App, Bounds, Context, Entity, EventEmitter, FocusHandle, Focusable, ImageSource, InputHandler,
    InteractiveElement, IntoElement, KeyDownEvent, KeyUpEvent, Keystroke, Modifiers, MouseButton,
    MouseDownEvent, MouseMoveEvent, MouseUpEvent, ParentElement, Pixels, Point, Render,
    RenderImage, ScrollEvent, Styled, Subscription, UTF16Selection, Window, canvas, div, img, px,
};
use ui::prelude::*;
use util::ResultExt;
use workspace::item::{Item, ItemEvent};

use crate::compositor::{
    LINUX_BTN_LEFT, LINUX_BTN_MIDDLE, LINUX_BTN_RIGHT, WaylandCompositor, WaylandWindowId,
};

#[derive(Clone, Copy, Debug)]
pub enum WaylandViewEvent {
    TitleChanged,
    Close,
}

/// Interactive IDE tab displaying and forwarding input to a Wayland `xdg_toplevel` window.
pub struct WaylandView {
    window_id: WaylandWindowId,
    compositor: Arc<WaylandCompositor>,
    title: SharedString,
    app_id: SharedString,
    current_image: Option<Arc<RenderImage>>,
    rendered_frame_seq: u64,
    surface_bounds: Rc<Cell<Bounds<Pixels>>>,
    last_configured_size: Rc<Cell<(i32, i32)>>,
    focus_handle: FocusHandle,
    pointer_entered: bool,
    closed_by_compositor: bool,
    owns_keyboard: bool,
    paused: bool,
    keyboard_interceptor: Option<Subscription>,
    _subscriptions: Vec<Subscription>,
}

impl WaylandView {
    pub fn new(
        window_id: WaylandWindowId,
        compositor: &Arc<WaylandCompositor>,
        title: String,
        app_id: String,
        window: &mut Window,
        cx: &mut App,
    ) -> Entity<Self> {
        cx.new(|cx| {
            let focus_handle = cx.focus_handle();
            let focus_subscription = cx.on_focus(&focus_handle, window, |this: &mut Self, window, cx| {
                this.compositor.send_keyboard_enter(this.window_id);
                this.sync_keyboard_interceptor(window, cx);
            });
            let blur_subscription = cx.on_blur(&focus_handle, window, |this: &mut Self, _window, _cx| {
                if this.pointer_entered {
                    this.pointer_entered = false;
                    this.compositor.send_pointer_leave(this.window_id);
                }
                this.compositor.send_keyboard_leave(this.window_id);
                this.keyboard_interceptor = None;
            });
            let release_subscription = cx.on_release(|this: &mut Self, cx| {
                if let Some(image) = this.current_image.take() {
                    cx.drop_image(image, None);
                }
                if !this.closed_by_compositor {
                    this.compositor.request_close(this.window_id);
                }
            });

            let mut view = Self {
                window_id,
                compositor: Arc::clone(compositor),
                title: title.into(),
                app_id: app_id.into(),
                current_image: None,
                rendered_frame_seq: 0,
                surface_bounds: Rc::new(Cell::new(Bounds::default())),
                last_configured_size: Rc::new(Cell::new((0, 0))),
                focus_handle,
                pointer_entered: false,
                closed_by_compositor: false,
                owns_keyboard: false,
                paused: false,
                keyboard_interceptor: None,
                _subscriptions: vec![focus_subscription, blur_subscription, release_subscription],
            };
            view.refresh_frame(window, cx);
            view
        })
    }

    /// Stops consuming compositor frames while the figure is shaded or
    /// off-screen, so a hidden client does not keep requesting paints.
    pub fn set_paused(&mut self, paused: bool, cx: &mut Context<Self>) {
        if self.paused == paused {
            return;
        }
        self.paused = paused;
        if !paused {
            cx.notify();
        }
    }

    pub fn is_paused(&self) -> bool {
        self.paused
    }

    pub fn refresh_frame(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.paused {
            return;
        }
        let Some((frame_seq, frame)) = self.compositor.latest_frame(self.window_id) else {
            return;
        };
        if frame_seq == self.rendered_frame_seq {
            return;
        }
        let Some(next_image) = frame.to_render_image() else {
            return;
        };
        if let Some(previous) = self.current_image.replace(next_image) {
            window.drop_image(previous).log_err();
        }
        self.rendered_frame_seq = frame_seq;
        cx.notify();
    }

    pub fn update_metadata(&mut self, title: String, app_id: String, cx: &mut Context<Self>) {
        let next_title: SharedString = title.into();
        let next_app_id: SharedString = app_id.into();
        if self.title == next_title && self.app_id == next_app_id {
            return;
        }
        self.title = next_title;
        self.app_id = next_app_id;
        cx.emit(WaylandViewEvent::TitleChanged);
        cx.notify();
    }

    pub fn close_from_compositor(&mut self, cx: &mut Context<Self>) {
        self.closed_by_compositor = true;
        cx.emit(WaylandViewEvent::Close);
    }

    /// Lets the client take every key while it holds focus.
    ///
    /// A figure lives inside an editor, and the editor binds plain keys
    /// (Enter, Tab, the arrows) as its own actions. GPUI runs those bindings
    /// before an element's key listener, so a client that only listened would
    /// never receive them. A tab keeps the default, where the surrounding
    /// application shortcuts still work.
    pub fn set_owns_keyboard(&mut self, owns: bool, window: &mut Window, cx: &mut Context<Self>) {
        if self.owns_keyboard == owns {
            return;
        }
        self.owns_keyboard = owns;
        self.sync_keyboard_interceptor(window, cx);
    }

    fn sync_keyboard_interceptor(&mut self, window: &Window, cx: &mut Context<Self>) {
        if !self.owns_keyboard || !self.focus_handle.is_focused(window) {
            self.keyboard_interceptor = None;
            return;
        }
        if self.keyboard_interceptor.is_some() {
            return;
        }
        let view = cx.entity().downgrade();
        self.keyboard_interceptor = Some(cx.intercept_keystrokes(move |event, _window, cx| {
            let Some((keycode, needs_shift)) = evdev_keycode(&event.keystroke) else {
                return;
            };
            let modifiers = wayland_modifiers(&event.keystroke.modifiers) | u32::from(needs_shift);
            let forwarded = view.update(cx, |view, _cx| {
                view.compositor
                    .send_keyboard_key(view.window_id, keycode, true, modifiers);
            });
            if forwarded.is_ok() {
                cx.stop_propagation();
            }
        }));
    }

    fn local_coordinates(&self, position: Point<Pixels>) -> (f64, f64) {
        let bounds = self.surface_bounds.get();
        let max_x = f64::from(f32::from(bounds.size.width)).max(1.0);
        let max_y = f64::from(f32::from(bounds.size.height)).max(1.0);
        let local_x = f64::from(f32::from(position.x - bounds.origin.x)).clamp(0.0, max_x);
        let local_y = f64::from(f32::from(position.y - bounds.origin.y)).clamp(0.0, max_y);
        (local_x, local_y)
    }

    fn ensure_pointer_entered(&mut self, x: f64, y: f64) {
        if !self.pointer_entered {
            self.pointer_entered = true;
            self.compositor.send_pointer_enter(self.window_id, x, y);
        }
    }

    fn handle_mouse_down(
        &mut self,
        event: &MouseDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        window.focus(&self.focus_handle, cx);
        let Some(button) = map_mouse_button(event.button) else {
            return;
        };
        let (x, y) = self.local_coordinates(event.position);
        self.ensure_pointer_entered(x, y);
        self.compositor
            .send_pointer_button(self.window_id, button, true, x, y);
    }

    fn handle_mouse_up(
        &mut self,
        event: &MouseUpEvent,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) {
        let Some(button) = map_mouse_button(event.button) else {
            return;
        };
        let (x, y) = self.local_coordinates(event.position);
        self.ensure_pointer_entered(x, y);
        self.compositor
            .send_pointer_button(self.window_id, button, false, x, y);
    }

    fn handle_mouse_move(
        &mut self,
        event: &MouseMoveEvent,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) {
        let (x, y) = self.local_coordinates(event.position);
        self.ensure_pointer_entered(x, y);
        self.compositor.send_pointer_motion(self.window_id, x, y);
    }

    fn handle_scroll(&mut self, event: &ScrollEvent, _window: &mut Window, _cx: &mut Context<Self>) {
        let (x, y) = self.local_coordinates(event.position);
        self.ensure_pointer_entered(x, y);
        let delta = event.delta.pixel_delta(px(20.0));
        let horizontal = -f64::from(f32::from(delta.x));
        let vertical = -f64::from(f32::from(delta.y));
        self.compositor
            .send_pointer_axis(self.window_id, horizontal, vertical);
    }

    fn handle_key_down(
        &mut self,
        event: &KeyDownEvent,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some((keycode, needs_shift)) = evdev_keycode(&event.keystroke) {
            let modifiers =
                wayland_modifiers(&event.keystroke.modifiers) | u32::from(needs_shift);
            self.compositor
                .send_keyboard_key(self.window_id, keycode, true, modifiers);
            cx.stop_propagation();
        }
    }

    fn handle_key_up(&mut self, event: &KeyUpEvent, _window: &mut Window, cx: &mut Context<Self>) {
        if let Some((keycode, needs_shift)) = evdev_keycode(&event.keystroke) {
            let modifiers =
                wayland_modifiers(&event.keystroke.modifiers) | u32::from(needs_shift);
            self.compositor
                .send_keyboard_key(self.window_id, keycode, false, modifiers);
            cx.stop_propagation();
        }
    }
}

struct WaylandInputHandler {
    window_id: WaylandWindowId,
    compositor: Arc<WaylandCompositor>,
    surface_bounds: Rc<Cell<Bounds<Pixels>>>,
}

impl InputHandler for WaylandInputHandler {
    fn selected_text_range(
        &mut self,
        _ignore_disabled_input: bool,
        _window: &mut Window,
        _cx: &mut App,
    ) -> Option<UTF16Selection> {
        Some(UTF16Selection {
            range: 0..0,
            reversed: false,
        })
    }

    fn marked_text_range(
        &mut self,
        _window: &mut Window,
        _cx: &mut App,
    ) -> Option<std::ops::Range<usize>> {
        None
    }

    fn unmark_text(&mut self, _window: &mut Window, _cx: &mut App) {}

    fn replace_text_in_range(
        &mut self,
        _range_utf16: Option<std::ops::Range<usize>>,
        text: &str,
        _window: &mut Window,
        _cx: &mut App,
    ) {
        if !text.is_empty()
            && !text
                .chars()
                .any(|character| matches!(character, '\n' | '\r' | '\t' | '\x08' | '\x7f'))
            && self.compositor.send_text_input_commit(self.window_id, text)
        {
            return;
        }
        for character in text.chars() {
            let Some((keycode, needs_shift)) = ascii_char_to_evdev(character) else {
                continue;
            };
            let modifiers = u32::from(needs_shift);
            self.compositor
                .send_keyboard_key(self.window_id, keycode, true, modifiers);
            self.compositor
                .send_keyboard_key(self.window_id, keycode, false, modifiers);
        }
    }

    fn replace_and_mark_text_in_range(
        &mut self,
        _range_utf16: Option<std::ops::Range<usize>>,
        _new_text: &str,
        _new_selected_range_utf16: Option<std::ops::Range<usize>>,
        _window: &mut Window,
        _cx: &mut App,
    ) {
    }

    fn text_for_range(
        &mut self,
        _range_utf16: std::ops::Range<usize>,
        _adjusted_range: &mut Option<std::ops::Range<usize>>,
        _window: &mut Window,
        _cx: &mut App,
    ) -> Option<String> {
        None
    }

    fn bounds_for_range(
        &mut self,
        _range_utf16: std::ops::Range<usize>,
        _window: &mut Window,
        _cx: &mut App,
    ) -> Option<Bounds<Pixels>> {
        Some(self.surface_bounds.get())
    }

    fn character_index_for_point(
        &mut self,
        _point: Point<Pixels>,
        _window: &mut Window,
        _cx: &mut App,
    ) -> Option<usize> {
        None
    }
}

impl Render for WaylandView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let surface_bounds = Rc::clone(&self.surface_bounds);
        let paint_bounds = Rc::clone(&self.surface_bounds);
        let last_configured_size = Rc::clone(&self.last_configured_size);
        let compositor = Arc::clone(&self.compositor);
        let paint_compositor = Arc::clone(&self.compositor);
        let focus_handle = self.focus_handle.clone();
        let window_id = self.window_id;

        let bounds_tracker = canvas(
            move |bounds, _window, _cx| {
                surface_bounds.set(bounds);
                let width = (f32::from(bounds.size.width).round() as i32).max(64);
                let height = (f32::from(bounds.size.height).round() as i32).max(64);
                if last_configured_size.get() != (width, height) {
                    last_configured_size.set((width, height));
                    compositor.configure(window_id, width, height);
                }
            },
            move |_, (), window, cx| {
                window.handle_input(
                    &focus_handle,
                    WaylandInputHandler {
                        window_id,
                        compositor: Arc::clone(&paint_compositor),
                        surface_bounds: Rc::clone(&paint_bounds),
                    },
                    cx,
                );
            },
        )
        .absolute()
        .inset_0();

        div()
            .id(("wayland-view", self.window_id.client_id))
            .key_context("WaylandView")
            .track_focus(&self.focus_handle)
            .relative()
            .size_full()
            .overflow_hidden()
            .bg(cx.theme().colors().editor_background)
            .flex()
            .items_center()
            .justify_center()
            .on_mouse_down(MouseButton::Left, cx.listener(Self::handle_mouse_down))
            .on_mouse_down(MouseButton::Right, cx.listener(Self::handle_mouse_down))
            .on_mouse_down(MouseButton::Middle, cx.listener(Self::handle_mouse_down))
            .on_mouse_up(MouseButton::Left, cx.listener(Self::handle_mouse_up))
            .on_mouse_up(MouseButton::Right, cx.listener(Self::handle_mouse_up))
            .on_mouse_up(MouseButton::Middle, cx.listener(Self::handle_mouse_up))
            .on_mouse_move(cx.listener(Self::handle_mouse_move))
            .on_scroll(cx.listener(Self::handle_scroll))
            .on_key_down(cx.listener(Self::handle_key_down))
            .on_key_up(cx.listener(Self::handle_key_up))
            .map(|this| match self.current_image.clone() {
                Some(image) => this.child(
                    img(ImageSource::Render(image))
                        .size_full()
                        .with_fallback(|| div().into_any_element()),
                ),
                None => this.child(
                    div()
                        .text_sm()
                        .text_color(cx.theme().colors().text_muted)
                        .child("Waiting for Wayland window..."),
                ),
            })
            .child(bounds_tracker)
    }
}

impl Focusable for WaylandView {
    fn focus_handle(&self, _cx: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl EventEmitter<WaylandViewEvent> for WaylandView {}

impl Item for WaylandView {
    type Event = WaylandViewEvent;

    fn tab_icon(&self, _window: &Window, _cx: &App) -> Option<Icon> {
        Some(Icon::new(IconName::Screen))
    }

    fn tab_content_text(&self, _detail: usize, _cx: &App) -> SharedString {
        if !self.title.is_empty() {
            self.title.clone()
        } else if !self.app_id.is_empty() {
            self.app_id.clone()
        } else {
            "Wayland App".into()
        }
    }

    fn telemetry_event_text(&self) -> Option<&'static str> {
        Some("wayland view: open")
    }

    fn to_item_events(event: &Self::Event, f: &mut dyn FnMut(ItemEvent)) {
        match event {
            WaylandViewEvent::TitleChanged => f(ItemEvent::UpdateTab),
            WaylandViewEvent::Close => f(ItemEvent::CloseItem),
        }
    }
}

fn map_mouse_button(button: MouseButton) -> Option<u32> {
    match button {
        MouseButton::Left => Some(LINUX_BTN_LEFT),
        MouseButton::Right => Some(LINUX_BTN_RIGHT),
        MouseButton::Middle => Some(LINUX_BTN_MIDDLE),
        _ => None,
    }
}

fn wayland_modifiers(modifiers: &Modifiers) -> u32 {
    let mut mask = 0u32;
    if modifiers.shift {
        mask |= 1;
    }
    if modifiers.control {
        mask |= 4;
    }
    if modifiers.alt {
        mask |= 8;
    }
    if modifiers.platform {
        mask |= 64;
    }
    mask
}

fn evdev_keycode(keystroke: &Keystroke) -> Option<(u32, bool)> {
    let code = match keystroke.key.as_str() {
        "escape" => 1,
        "1" => 2,
        "2" => 3,
        "3" => 4,
        "4" => 5,
        "5" => 6,
        "6" => 7,
        "7" => 8,
        "8" => 9,
        "9" => 10,
        "0" => 11,
        "-" => 12,
        "=" => 13,
        "backspace" => 14,
        "tab" => 15,
        "q" => 16,
        "w" => 17,
        "e" => 18,
        "r" => 19,
        "t" => 20,
        "y" => 21,
        "u" => 22,
        "i" => 23,
        "o" => 24,
        "p" => 25,
        "[" => 26,
        "]" => 27,
        "enter" => 28,
        "a" => 30,
        "s" => 31,
        "d" => 32,
        "f" => 33,
        "g" => 34,
        "h" => 35,
        "j" => 36,
        "k" => 37,
        "l" => 38,
        ";" => 39,
        "'" => 40,
        "`" => 41,
        "\\" => 43,
        "z" => 44,
        "x" => 45,
        "c" => 46,
        "v" => 47,
        "b" => 48,
        "n" => 49,
        "m" => 50,
        "," => 51,
        "." => 52,
        "/" => 53,
        "space" => 57,
        "f1" => 59,
        "f2" => 60,
        "f3" => 61,
        "f4" => 62,
        "f5" => 63,
        "f6" => 64,
        "f7" => 65,
        "f8" => 66,
        "f9" => 67,
        "f10" => 68,
        "f11" => 87,
        "f12" => 88,
        "home" => 102,
        "up" => 103,
        "pageup" => 104,
        "left" => 105,
        "right" => 106,
        "end" => 107,
        "down" => 108,
        "pagedown" => 109,
        "insert" => 110,
        "delete" => 111,
        _ => {
            if let Some(character) = keystroke
                .key_char
                .as_deref()
                .and_then(|text| text.chars().next())
            {
                return ascii_char_to_evdev(character);
            }
            if keystroke.key.chars().count() == 1
                && let Some(character) = keystroke.key.chars().next()
            {
                return ascii_char_to_evdev(character);
            }
            return None;
        }
    };
    Some((code, false))
}

fn ascii_char_to_evdev(character: char) -> Option<(u32, bool)> {
    let mapping = match character {
        'a' => (30, false),
        'b' => (48, false),
        'c' => (46, false),
        'd' => (32, false),
        'e' => (18, false),
        'f' => (33, false),
        'g' => (34, false),
        'h' => (35, false),
        'i' => (23, false),
        'j' => (36, false),
        'k' => (37, false),
        'l' => (38, false),
        'm' => (50, false),
        'n' => (49, false),
        'o' => (24, false),
        'p' => (25, false),
        'q' => (16, false),
        'r' => (19, false),
        's' => (31, false),
        't' => (20, false),
        'u' => (22, false),
        'v' => (47, false),
        'w' => (17, false),
        'x' => (45, false),
        'y' => (21, false),
        'z' => (44, false),
        'A'..='Z' => {
            let lower = character.to_ascii_lowercase();
            let (code, _) = ascii_char_to_evdev(lower)?;
            (code, true)
        }
        '1' => (2, false),
        '!' => (2, true),
        '2' => (3, false),
        '@' => (3, true),
        '3' => (4, false),
        '#' => (4, true),
        '4' => (5, false),
        '$' => (5, true),
        '5' => (6, false),
        '%' => (6, true),
        '6' => (7, false),
        '^' => (7, true),
        '7' => (8, false),
        '&' => (8, true),
        '8' => (9, false),
        '*' => (9, true),
        '9' => (10, false),
        '(' => (10, true),
        '0' => (11, false),
        ')' => (11, true),
        '-' => (12, false),
        '_' => (12, true),
        '=' => (13, false),
        '+' => (13, true),
        '\x08' | '\x7f' => (14, false),
        '\t' => (15, false),
        '[' => (26, false),
        '{' => (26, true),
        ']' => (27, false),
        '}' => (27, true),
        '\n' | '\r' => (28, false),
        ';' => (39, false),
        ':' => (39, true),
        '\'' => (40, false),
        '"' => (40, true),
        '`' => (41, false),
        '~' => (41, true),
        '\\' => (43, false),
        '|' => (43, true),
        ',' => (51, false),
        '<' => (51, true),
        '.' => (52, false),
        '>' => (52, true),
        '/' => (53, false),
        '?' => (53, true),
        ' ' => (57, false),
        _ => return None,
    };
    Some(mapping)
}
