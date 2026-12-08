mod compositor;
mod wayland_item;

use std::cell::RefCell;
use std::collections::HashMap;
use std::path::PathBuf;
use std::rc::Rc;

use gpui::{AnyWindowHandle, App, WeakEntity};
use workspace::Workspace;

use crate::compositor::{CompositorEvent, WaylandCompositor, WaylandWindowId};
use crate::wayland_item::WaylandView;

type WorkspaceEntry = (AnyWindowHandle, WeakEntity<Workspace>);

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
                        if let Err(error) = window_handle.update(cx, |_, window, cx| {
                            view.update(cx, |view, cx| view.refresh_frame(window, cx));
                        }) {
                            log::debug!("wayland_view: skipping frame refresh: {error}");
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
