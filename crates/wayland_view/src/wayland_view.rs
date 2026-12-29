mod compositor;
mod wayland_item;

use std::cell::RefCell;
use std::collections::HashMap;
use std::path::PathBuf;
use std::rc::Rc;

use gpui::{AnyWindowHandle, App, Entity, WeakEntity, Window};
use workspace::Workspace;

use crate::compositor::{CompositorEvent, WaylandCompositor, WaylandWindowId};
pub use crate::wayland_item::WaylandView;

type WorkspaceEntry = (AnyWindowHandle, WeakEntity<Workspace>);

/// A Wayland client that belongs inside a document instead of a tab.
///
/// A figure block in a document registers one of these before it launches its
/// client. The first client whose `app_id` matches the glob is handed to
/// `bind` and never becomes a workspace tab, so the only windows that open a
/// tab are the ones no document claimed.
pub struct FigureSlot {
    /// Glob over the client's `app_id`; `*` matches any run of characters and
    /// `?` matches exactly one.
    pub app_id: String,
    /// Receives the new view on the main thread, with the window it was
    /// created in. A slot is used once: a figure shows one client.
    pub bind: Box<dyn FnOnce(Entity<WaylandView>, &mut Window, &mut App)>,
}

/// Registered figure slots, claimed in registration order.
#[derive(Default)]
struct FigureRoutes(RefCell<Vec<FigureSlot>>);

impl gpui::Global for FigureRoutes {}

/// Declares where a matching Wayland client should be shown.
pub fn register_figure_slot(slot: FigureSlot, cx: &mut App) {
    cx.default_global::<FigureRoutes>()
        .0
        .borrow_mut()
        .push(slot);
}

/// Whether `pattern` matches `app_id`.
///
/// Only `*` and `?` are special: an `app_id` is a plain reverse-DNS label, so
/// there is no character class or escaping to honour. Matching backtracks on
/// the last `*`, which keeps it linear for the patterns a document writes
/// (`org.example.*`, `foot*`) without recursion.
pub fn app_id_matches(pattern: &str, app_id: &str) -> bool {
    let pattern: Vec<char> = pattern.chars().collect();
    let app_id: Vec<char> = app_id.chars().collect();
    let (mut p, mut a) = (0, 0);
    let mut star: Option<(usize, usize)> = None;

    while a < app_id.len() {
        match pattern.get(p) {
            Some('*') => {
                star = Some((p, a));
                p += 1;
            }
            Some('?') => {
                p += 1;
                a += 1;
            }
            Some(&expected) if expected == app_id[a] => {
                p += 1;
                a += 1;
            }
            _ => match star {
                // The star can absorb one more character of the app id.
                Some((star_p, star_a)) => {
                    p = star_p + 1;
                    a = star_a + 1;
                    star = Some((star_p, star_a + 1));
                }
                None => return false,
            },
        }
    }

    // Anything left in the pattern must be able to match the empty string.
    pattern[p..].iter().all(|character| *character == '*')
}

/// The first slot whose glob matches, in registration order.
fn matching_slot(slots: &[FigureSlot], app_id: &str) -> Option<usize> {
    slots
        .iter()
        .position(|slot| app_id_matches(&slot.app_id, app_id))
}

/// Takes the first slot whose glob matches, if any.
fn claim_figure_slot(app_id: &str, cx: &App) -> Option<FigureSlot> {
    let routes = cx.try_global::<FigureRoutes>()?;
    let mut slots = routes.0.borrow_mut();
    let index = matching_slot(&slots, app_id)?;
    Some(slots.remove(index))
}

/// Starts the embedded Wayland compositor when running on Android (or when
/// `SUZURI_EMBEDDED_WAYLAND` is set for local testing) and opens each mapped
/// client window as a native workspace tab.
pub fn init(cx: &mut App) {
    if !cfg!(target_os = "android") && std::env::var_os("SUZURI_EMBEDDED_WAYLAND").is_none() {
        return;
    }

    let Some(runtime_dir) = std::env::var_os("XDG_RUNTIME_DIR") else {
        log::debug!("wayland_view: XDG_RUNTIME_DIR is unset; skipping embedded compositor");
        return;
    };
    let display_name = std::env::var_os("WAYLAND_DISPLAY")
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| "wayland-0".into());
    let socket_path = PathBuf::from(runtime_dir).join(display_name);

    let (compositor, events_rx) = match WaylandCompositor::start(&socket_path) {
        Ok(pair) => pair,
        Err(error) => {
            log::error!(
                "wayland_view: failed to start compositor on {}: {error}",
                socket_path.display()
            );
            return;
        }
    };
    log::info!(
        "wayland_view: embedded Wayland compositor listening at {}",
        socket_path.display()
    );

    let workspaces: Rc<RefCell<Vec<WorkspaceEntry>>> = Rc::new(RefCell::new(Vec::new()));
    cx.observe_new({
        let workspaces = Rc::clone(&workspaces);
        move |_workspace: &mut Workspace, window, cx| {
            let Some(window) = window else {
                return;
            };
            let handle = window.window_handle();
            let weak = cx.weak_entity();
            let mut list = workspaces.borrow_mut();
            list.retain(|(_, entry)| entry.upgrade().is_some());
            list.push((handle, weak));
        }
    })
    .detach();

    cx.spawn(async move |cx| {
        // Keep the compositor alive for the lifetime of the application.
        let compositor = compositor;
        let mut windows: HashMap<WaylandWindowId, (AnyWindowHandle, WeakEntity<WaylandView>)> =
            HashMap::new();

        while let Ok(event) = events_rx.recv().await {
            cx.update(|cx| match event {
                CompositorEvent::ToplevelCreated {
                    window_id,
                    title,
                    app_id,
                } => {
                    let target = pick_target_workspace(&workspaces, cx);
                    let Some((window_handle, workspace_weak)) = target else {
                        log::warn!(
                            "wayland_view: no workspace window open for new Wayland toplevel"
                        );
                        return;
                    };

                    // A document figure claims its client by `app_id`; only an
                    // unclaimed client becomes a workspace tab.
                    if let Some(slot) = claim_figure_slot(&app_id, cx) {
                        let bind = slot.bind;
                        match window_handle.update(cx, |_, window, cx| {
                            let view = WaylandView::new(
                                window_id,
                                &compositor,
                                title,
                                app_id,
                                window,
                                cx,
                            );
                            view.update(cx, |view, cx| {
                                view.set_owns_keyboard(true, window, cx)
                            });
                            bind(view.clone(), window, cx);
                            view
                        }) {
                            Ok(view) => {
                                windows.insert(window_id, (window_handle, view.downgrade()));
                            }
                            Err(error) => {
                                log::warn!("wayland_view: cannot embed Wayland figure: {error}");
                            }
                        }
                        return;
                    }
                    let Some(workspace_entity) = workspace_weak.upgrade() else {
                        return;
                    };
                    match window_handle.update(cx, |_, window, cx| {
                        workspace_entity.update(cx, |workspace, cx| {
                            let view = WaylandView::new(
                                window_id,
                                &compositor,
                                title,
                                app_id,
                                window,
                                cx,
                            );
                            workspace.add_item_to_active_pane(
                                Box::new(view.clone()),
                                None,
                                true,
                                window,
                                cx,
                            );
                            view
                        })
                    }) {
                        Ok(view) => {
                            windows.insert(window_id, (window_handle, view.downgrade()));
                        }
                        Err(error) => {
                            log::warn!("wayland_view: cannot open Wayland tab: {error}");
                        }
                    }
                }
                CompositorEvent::ToplevelUpdated {
                    window_id,
                    title,
                    app_id,
                } => {
                    if let Some((_, weak_view)) = windows.get(&window_id)
                        && let Some(view) = weak_view.upgrade()
                    {
                        view.update(cx, |view, cx| view.update_metadata(title, app_id, cx));
                    }
                }
                CompositorEvent::FrameReady(window_id) => {
                    if let Some((window_handle, weak_view)) = windows.get(&window_id).cloned()
                        && let Some(view) = weak_view.upgrade()
                    {
                        // A shaded figure does not wake its window for frames.
                        if !view.read(cx).is_paused() {
                            if let Err(error) = window_handle.update(cx, |_, window, cx| {
                                view.update(cx, |view, cx| view.refresh_frame(window, cx));
                            }) {
                                log::debug!("wayland_view: skipping frame refresh: {error}");
                            }
                        }
                    }
                }
                CompositorEvent::ToplevelClosed { window_id } => {
                    if let Some((_, weak_view)) = windows.remove(&window_id)
                        && let Some(view) = weak_view.upgrade()
                    {
                        view.update(cx, |view, cx| view.close_from_compositor(cx));
                    }
                }
            });
        }
    })
    .detach();
}

fn pick_target_workspace(
    workspaces: &Rc<RefCell<Vec<WorkspaceEntry>>>,
    cx: &App,
) -> Option<WorkspaceEntry> {
    let mut list = workspaces.borrow_mut();
    list.retain(|(_, weak)| weak.upgrade().is_some());
    if let Some(active) = cx.active_window()
        && let Some(matched) = list
            .iter()
            .rev()
            .find(|(handle, _)| *handle == active)
            .cloned()
    {
        return Some(matched);
    }
    list.last().cloned()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn slot(app_id: &str) -> FigureSlot {
        FigureSlot {
            app_id: app_id.to_string(),
            bind: Box::new(|_, _, _| unreachable!("a test never binds a view")),
        }
    }

    #[test]
    fn app_id_globs_match_whole_labels() {
        assert!(app_id_matches("foot", "foot"));
        assert!(!app_id_matches("foot", "foot2"));
        assert!(app_id_matches("foot*", "foot"));
        assert!(app_id_matches("foot*", "foot-term"));
        assert!(app_id_matches("*term", "foot-term"));
        assert!(app_id_matches("org.example.*", "org.example.plot"));
        assert!(app_id_matches("org.*.plot", "org.example.plot"));
        assert!(!app_id_matches("org.*.plot", "org.example.plot2"));
        assert!(app_id_matches("f?ot", "foot"));
        assert!(!app_id_matches("f?ot", "fot"));
        assert!(app_id_matches("*", "anything"));
        assert!(!app_id_matches("", "foot"));
        assert!(app_id_matches("**", "foot"));
        assert!(app_id_matches("a*b*c", "a-b-c"));
        assert!(!app_id_matches("a*b*c", "a-b"));
    }

    #[test]
    fn a_slot_claims_only_a_matching_client() {
        let slots = vec![slot("org.example.plot"), slot("foot*")];

        assert_eq!(matching_slot(&slots, "foot-term"), Some(1));
        assert_eq!(matching_slot(&slots, "org.example.plot"), Some(0));
        assert_eq!(matching_slot(&slots, "kitty"), None);
    }
}
