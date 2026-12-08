use std::ops::Range;
use std::time::{Duration, Instant};

use collections::HashMap;
use feature_flags::{DiffReviewFeatureFlag, FeatureFlagAppExt as _};
use gpui::{
    AnyElement, App, AvailableSpace, ClickEvent, Context, DispatchPhase, Element, Entity,
    LongPressEvent, MouseButton, MouseClickEvent, MouseDownEvent, MouseMoveEvent,
    MousePressureEvent, MouseUpEvent, ParentElement, Pixels, PressureStage, ScrollDelta,
    ScrollEvent, TouchDragEvent, TouchPhase, Window, anchored, deferred, point, px,
};
use multi_buffer::MultiBufferRow;
use project::DisableAiSettings;
use settings::Settings;
use sum_tree::Bias;
use text::SelectionGoal;
use util::{RangeExt, debug_panic};

use super::{
    EditorElement, EditorLayout, LineNumberLayout, PositionMap, SelectionHandleGeometry,
    SelectionHandleSide, SplitSide,
};
use crate::{
    CURSORS_VISIBLE_FOR, ColumnarMode, DisplayDiffHunk, DisplayPoint, DisplayRow, Editor,
    EditorSelectionHandleDrag, EditorSettings, EditorSnapshot, GutterHoverButton, HoveredCursor,
    JumpData, PhantomDiffReviewIndicator, SelectPhase, Selection, SelectionDragState,
    SelectionEffects, display_map::ToDisplayPoint, editor_settings::DoubleClickInMultibuffer,
    hover_popover::hover_at, inlays::inlay_hints::HintTarget, mouse_context_menu,
    scroll::ScrollPixelOffset,
};

impl EditorElement {
    pub(crate) fn mouse_moved(
        editor: &mut Editor,
        event: &MouseMoveEvent,
        position_map: &PositionMap,
        split_side: Option<SplitSide>,
        window: &mut Window,
        cx: &mut Context<Editor>,
    ) {
        let text_hitbox = &position_map.text_hitbox;
        let gutter_hitbox = &position_map.gutter_hitbox;
        let modifiers = event.modifiers;
        let text_hovered = text_hitbox.is_hovered(window);
        let gutter_hovered = gutter_hitbox.is_hovered(window);
        editor.set_gutter_hovered(gutter_hovered, cx);

        let point_for_position = position_map.point_for_position(event.position);
        let valid_point = point_for_position.nearest_valid;

        // Update diff review drag state if we're dragging
        if editor.diff_review_drag_state.is_some() {
            editor.update_diff_review_drag(valid_point.row(), window, cx);
        }

        let hovered_diff_control = position_map
            .diff_hunk_control_bounds
            .iter()
            .find(|(_, bounds)| bounds.contains(&event.position))
            .map(|(row, _)| *row);

        let hovered_diff_hunk_row = if let Some(control_row) = hovered_diff_control {
            Some(control_row)
        } else if text_hovered {
            let current_row = valid_point.row();
            position_map.display_hunks.iter().find_map(|(hunk, _)| {
                if let DisplayDiffHunk::Unfolded {
                    display_row_range, ..
                } = hunk
                {
                    if display_row_range.contains(&current_row) {
                        Some(display_row_range.start)
                    } else {
                        None
                    }
                } else {
                    None
                }
            })
        } else {
            None
        };

        if hovered_diff_hunk_row != editor.hovered_diff_hunk_row {
            editor.hovered_diff_hunk_row = hovered_diff_hunk_row;
            cx.notify();
        }

        if text_hovered
            && let Some((bounds, buffer_id, blame_entry)) = &position_map.inline_blame_bounds
        {
            let mouse_over_inline_blame = bounds.contains(&event.position);
            let mouse_over_popover = editor
                .inline_blame_popover
                .as_ref()
                .and_then(|state| state.popover_bounds)
                .is_some_and(|bounds| bounds.contains(&event.position));
            let keyboard_grace = editor
                .inline_blame_popover
                .as_ref()
                .is_some_and(|state| state.keyboard_grace);

            if mouse_over_inline_blame || mouse_over_popover {
                editor.show_blame_popover(*buffer_id, blame_entry, event.position, false, cx);
            } else if !keyboard_grace {
                editor.hide_blame_popover(false, cx);
            }
        } else {
            let keyboard_grace = editor
                .inline_blame_popover
                .as_ref()
                .is_some_and(|state| state.keyboard_grace);
            if !keyboard_grace {
                editor.hide_blame_popover(false, cx);
            }
        }

        // Handle diff review indicator when gutter is hovered in diff mode with AI enabled
        let show_diff_review = editor.show_diff_review_button()
            && cx.has_flag::<DiffReviewFeatureFlag>()
            && !DisableAiSettings::is_ai_disabled_for_buffer(
                editor.buffer.read(cx).as_singleton().as_ref(),
                cx,
            );

        let diff_review_indicator = if gutter_hovered && show_diff_review {
            let is_visible = editor
                .gutter_diff_review_indicator
                .0
                .is_some_and(|indicator| indicator.is_active);

            if !is_visible {
                editor
                    .gutter_diff_review_indicator
                    .1
                    .get_or_insert_with(|| {
                        cx.spawn(async move |this, cx| {
                            cx.background_executor()
                                .timer(Duration::from_millis(200))
                                .await;

                            this.update(cx, |this, cx| {
                                if let Some(indicator) =
                                    this.gutter_diff_review_indicator.0.as_mut()
                                {
                                    indicator.is_active = true;
                                    cx.notify();
                                }
                            })
                            .ok();
                        })
                    });
            }

            let anchor = position_map
                .snapshot
                .display_point_to_anchor(valid_point, Bias::Left);
            Some(PhantomDiffReviewIndicator {
                start: anchor,
                end: anchor,
                is_active: is_visible,
            })
        } else {
            editor.gutter_diff_review_indicator.1 = None;
            None
        };

        if diff_review_indicator != editor.gutter_diff_review_indicator.0 {
            editor.gutter_diff_review_indicator.0 = diff_review_indicator;
            cx.notify();
        }

        // Don't show breakpoint indicator when diff review indicator is active on this row
        let is_on_diff_review_button_row = diff_review_indicator.is_some_and(|indicator| {
            let start_row = indicator
                .start
                .to_display_point(&position_map.snapshot.display_snapshot)
                .row();
            indicator.is_active && start_row == valid_point.row()
        });

        let gutter_hover_button = if gutter_hovered
            && !is_on_diff_review_button_row
            && split_side != Some(SplitSide::Left)
        {
            let buffer_anchor = position_map
                .snapshot
                .display_point_to_anchor(valid_point, Bias::Left);

            // Breakpoints and bookmarks are keyed by absolute file path, so the
            // gutter button would be a no-op for buffers without a worktree file
            // (e.g. untitled buffers). Hide it there.
            if position_map
                .snapshot
                .buffer_snapshot()
                .anchor_to_buffer_anchor(buffer_anchor)
                .is_some_and(|(_, buffer_snapshot)| {
                    project::File::from_dyn(buffer_snapshot.file()).is_some()
                })
            {
                let is_visible = editor
                    .gutter_hover_button
                    .0
                    .is_some_and(|indicator| indicator.is_active);

                if !is_visible {
                    editor.gutter_hover_button.1.get_or_insert_with(|| {
                        cx.spawn(async move |this, cx| {
                            cx.background_executor()
                                .timer(Duration::from_millis(200))
                                .await;

                            this.update(cx, |this, cx| {
                                if let Some(indicator) = this.gutter_hover_button.0.as_mut() {
                                    indicator.is_active = true;
                                    cx.notify();
                                }
                            })
                            .ok();
                        })
                    });
                }

                Some(GutterHoverButton {
                    display_row: valid_point.row(),
                    is_active: is_visible,
                })
            } else {
                editor.gutter_hover_button.1 = None;
                None
            }
        } else if editor.has_mouse_context_menu() {
            editor.gutter_hover_button.1 = None;
            editor.gutter_hover_button.0
        } else {
            editor.gutter_hover_button.1 = None;
            None
        };

        if &gutter_hover_button != &editor.gutter_hover_button.0 {
            editor.gutter_hover_button.0 = gutter_hover_button;
            cx.notify();
        }

        // Don't trigger hover popover if mouse is hovering over context menu
        if text_hovered {
            let hint_glyph = position_map.inlay_hint_glyph_for_position(event.position);
            editor.update_hovered_link(
                point_for_position,
                hint_glyph,
                Some(event.position),
                &position_map.snapshot,
                modifiers,
                window,
                cx,
            );

            if hint_glyph.is_none()
                && let Some(point) = point_for_position.as_valid()
            {
                let anchor = position_map
                    .snapshot
                    .buffer_snapshot()
                    .anchor_before(point.to_offset(&position_map.snapshot, Bias::Left));
                hover_at(editor, Some(anchor), Some(event.position), window, cx);
                Self::update_visible_cursor(editor, point, position_map, window, cx);
            } else {
                editor.update_inlay_link_and_hover_points(
                    &position_map.snapshot,
                    hint_glyph,
                    Some(event.position),
                    modifiers.secondary(cx),
                    modifiers.shift,
                    window,
                    cx,
                );
            }
        } else {
            editor.hide_hovered_link(cx);
            hover_at(editor, None, Some(event.position), window, cx);
        }
    }

    pub(super) fn layout_mouse_context_menu(
        &self,
        editor_snapshot: &EditorSnapshot,
        visible_range: Range<DisplayRow>,
        content_origin: gpui::Point<Pixels>,
        window: &mut Window,
        cx: &mut App,
    ) -> Option<AnyElement> {
        let position = self.editor.update(cx, |editor, cx| {
            let visible_start_point = editor.display_to_pixel_point(
                DisplayPoint::new(visible_range.start, 0),
                editor_snapshot,
                window,
                cx,
            )?;
            let visible_end_point = editor.display_to_pixel_point(
                DisplayPoint::new(visible_range.end, 0),
                editor_snapshot,
                window,
                cx,
            )?;

            let mouse_context_menu = editor.mouse_context_menu.as_ref()?;
            let (source_display_point, position) = match mouse_context_menu.position {
                mouse_context_menu::MenuPosition::PinnedToScreen(point) => (None, point),
                mouse_context_menu::MenuPosition::PinnedToEditor { source, offset } => {
                    let source_display_point = source.to_display_point(editor_snapshot);
                    let source_point =
                        editor.to_pixel_point(source, editor_snapshot, window, cx)?;
                    let position = content_origin + source_point + offset;
                    (Some(source_display_point), position)
                }
            };

            let source_included = source_display_point.is_none_or(|source_display_point| {
                visible_range
                    .to_inclusive()
                    .contains(&source_display_point.row())
            });
            let position_included =
                visible_start_point.y <= position.y && position.y <= visible_end_point.y;
            if !source_included && !position_included {
                None
            } else {
                Some(position)
            }
        })?;

        let mut element = self.editor.read_with(cx, |editor, _| {
            let mouse_context_menu = editor.mouse_context_menu.as_ref()?;
            let context_menu = mouse_context_menu.context_menu.clone();

            Some(
                deferred(
                    anchored()
                        .position(position)
                        .child(context_menu)
                        .anchor(gpui::Anchor::TopLeft)
                        .snap_to_window_with_margin(px(8.)),
                )
                .with_priority(1)
                .into_any(),
            )
        })?;

        element.prepaint_as_root(position, AvailableSpace::min_size(), window, cx);
        Some(element)
    }

    pub(super) fn paint_mouse_listeners(
        &mut self,
        layout: &EditorLayout,
        window: &mut Window,
        cx: &mut App,
    ) {
        if layout.mode.is_minimap() {
            return;
        }

        self.paint_scroll_wheel_listener(layout, window, cx);
        let selection_handles = layout.selection_handles;

        window.on_mouse_event({
            let position_map = layout.position_map.clone();
            let editor = self.editor.clone();
            let line_numbers = layout.line_numbers.clone();

            move |event: &MouseDownEvent, phase, window, cx| {
                if phase == DispatchPhase::Bubble {
                    match event.button {
                        MouseButton::Left => {
                            if !window.default_prevented()
                                && let Some(handle) = selection_handles.hit_test(event.position)
                            {
                                let started = editor.update(cx, |editor, cx| {
                                    Self::begin_selection_handle_drag(
                                        editor,
                                        handle,
                                        event.position,
                                        true,
                                        window,
                                        cx,
                                    )
                                });
                                if started {
                                    window.prevent_default();
                                    cx.stop_propagation();
                                    return;
                                }
                            }
                            editor.update(cx, |editor, cx| {
                                let pending_mouse_down = editor
                                    .pending_mouse_down
                                    .get_or_insert_with(Default::default)
                                    .clone();

                                *pending_mouse_down.borrow_mut() = Some(event.clone());

                                Self::mouse_left_down(
                                    editor,
                                    event,
                                    &position_map,
                                    line_numbers.as_ref(),
                                    window,
                                    cx,
                                );
                            });
                        }
                        MouseButton::Right => editor.update(cx, |editor, cx| {
                            Self::mouse_right_down(editor, event, &position_map, window, cx);
                        }),
                        MouseButton::Middle => editor.update(cx, |editor, cx| {
                            Self::mouse_middle_down(editor, event, &position_map, window, cx);
                        }),
                        _ => {}
                    };
                }
            }
        });

        window.on_mouse_event({
            let editor = self.editor.clone();
            let position_map = layout.position_map.clone();

            move |event: &MouseUpEvent, phase, window, cx| {
                if phase == DispatchPhase::Bubble {
                    let handled_handle_drag = event.button == MouseButton::Left
                        && editor.update(cx, |editor, cx| {
                            if editor
                                .selection_handle_drag
                                .is_some_and(|drag| drag.from_mouse)
                            {
                                editor.selection_handle_drag = None;
                                Self::end_selection_handle_drag(
                                    editor,
                                    true,
                                    event.position,
                                    &position_map,
                                    window,
                                    cx,
                                );
                                true
                            } else {
                                false
                            }
                        });
                    if handled_handle_drag {
                        cx.stop_propagation();
                        return;
                    }
                    editor.update(cx, |editor, cx| {
                        Self::mouse_up(editor, event, &position_map, window, cx)
                    });
                }
            }
        });

        window.on_mouse_event({
            let editor = self.editor.clone();
            let position_map = layout.position_map.clone();
            let mut captured_mouse_down = None;

            move |event: &MouseUpEvent, phase, window, cx| match phase {
                // Clear the pending mouse down during the capture phase,
                // so that it happens even if another event handler stops
                // propagation.
                DispatchPhase::Capture => editor.update(cx, |editor, _cx| {
                    let pending_mouse_down = editor
                        .pending_mouse_down
                        .get_or_insert_with(Default::default)
                        .clone();

                    let mut pending_mouse_down = pending_mouse_down.borrow_mut();
                    if pending_mouse_down.is_some() && position_map.text_hitbox.is_hovered(window) {
                        captured_mouse_down = pending_mouse_down.take();
                        window.refresh();
                    }
                }),
                // Fire click handlers during the bubble phase.
                DispatchPhase::Bubble => editor.update(cx, |editor, cx| {
                    if let Some(mouse_down) = captured_mouse_down.take() {
                        let event = ClickEvent::Mouse(MouseClickEvent {
                            down: mouse_down,
                            up: event.clone(),
                        });
                        Self::click(editor, &event, &position_map, window, cx);
                    }
                }),
            }
        });

        window.on_mouse_event({
            let position_map = layout.position_map.clone();
            let editor = self.editor.clone();

            move |event: &MousePressureEvent, phase, window, cx| {
                if phase == DispatchPhase::Bubble {
                    editor.update(cx, |editor, cx| {
                        Self::pressure_click(editor, &event, &position_map, window, cx);
                    })
                }
            }
        });

        window.on_mouse_event({
            let position_map = layout.position_map.clone();
            let editor = self.editor.clone();
            let split_side = self.split_side;

            move |event: &MouseMoveEvent, phase, window, cx| {
                if phase == DispatchPhase::Bubble {
                    let handled_handle_drag = event.pressed_button == Some(MouseButton::Left)
                        && editor.update(cx, |editor, cx| {
                            if editor
                                .selection_handle_drag
                                .is_some_and(|drag| drag.from_mouse)
                            {
                                Self::update_selection_handle_drag(
                                    editor,
                                    event.position,
                                    &position_map,
                                    window,
                                    cx,
                                );
                                true
                            } else {
                                false
                            }
                        });
                    if handled_handle_drag {
                        cx.stop_propagation();
                        return;
                    }
                    editor.update(cx, |editor, cx| {
                        if editor.hover_state.focused(window, cx) {
                            return;
                        }
                        if event.pressed_button == Some(MouseButton::Left)
                            || event.pressed_button == Some(MouseButton::Middle)
                        {
                            Self::mouse_dragged(editor, event, &position_map, window, cx)
                        }

                        Self::mouse_moved(editor, event, &position_map, split_side, window, cx)
                    });
                }
            }
        });

        window.on_mouse_event({
            let position_map = layout.position_map.clone();
            let editor = self.editor.clone();

            move |event: &LongPressEvent, phase, window, cx| {
                if phase == DispatchPhase::Bubble {
                    Self::long_press(&editor, event, &position_map, window, cx);
                }
            }
        });

        window.on_mouse_event({
            let position_map = layout.position_map.clone();
            let editor = self.editor.clone();

            move |event: &TouchDragEvent, phase, window, cx| {
                if phase != DispatchPhase::Bubble {
                    return;
                }
                match event.phase {
                    TouchPhase::Started => {
                        if window.default_prevented() {
                            return;
                        }
                        let Some(handle) = selection_handles.hit_test(event.start_position) else {
                            return;
                        };
                        let started = editor.update(cx, |editor, cx| {
                            Self::begin_selection_handle_drag(
                                editor,
                                handle,
                                event.start_position,
                                false,
                                window,
                                cx,
                            )
                        });
                        if started {
                            window.prevent_default();
                            cx.stop_propagation();
                        }
                    }
                    TouchPhase::Moved => {
                        let is_dragging = editor
                            .read(cx)
                            .selection_handle_drag
                            .is_some_and(|drag| !drag.from_mouse);
                        if !is_dragging {
                            return;
                        }
                        editor.update(cx, |editor, cx| {
                            Self::update_selection_handle_drag(
                                editor,
                                event.position,
                                &position_map,
                                window,
                                cx,
                            );
                        });
                        window.prevent_default();
                        cx.stop_propagation();
                    }
                    TouchPhase::Ended | TouchPhase::Cancelled => {
                        let was_dragging = editor.update(cx, |editor, _| {
                            if editor
                                .selection_handle_drag
                                .is_some_and(|drag| !drag.from_mouse)
                            {
                                editor.selection_handle_drag = None;
                                true
                            } else {
                                false
                            }
                        });
                        if !was_dragging {
                            return;
                        }
                        editor.update(cx, |editor, cx| {
                            Self::end_selection_handle_drag(
                                editor,
                                event.phase == TouchPhase::Ended,
                                event.position,
                                &position_map,
                                window,
                                cx,
                            );
                        });
                        window.prevent_default();
                        cx.stop_propagation();
                    }
                }
            }
        });
    }

    fn paint_scroll_wheel_listener(
        &mut self,
        layout: &EditorLayout,
        window: &mut Window,
        cx: &mut App,
    ) {
        window.on_mouse_event({
            let position_map = layout.position_map.clone();
            let editor = self.editor.clone();
            let hitbox = layout.hitbox.clone();
            let mut delta = ScrollDelta::default();

            // Set a minimum scroll_sensitivity of 0.01 to make sure the user doesn't
            // accidentally turn off their scrolling.
            let base_scroll_sensitivity =
                EditorSettings::get_global(cx).scroll_sensitivity.max(0.01);

            // Use a minimum fast_scroll_sensitivity for same reason above
            let fast_scroll_sensitivity = EditorSettings::get_global(cx)
                .fast_scroll_sensitivity
                .max(0.01);

            move |event: &ScrollEvent, phase, window, cx| {
                if phase == DispatchPhase::Bubble && hitbox.should_handle_scroll(window) {
                    delta = delta.coalesce(event.delta);

                    if event.modifiers.secondary(cx)
                        && editor.read(cx).enable_mouse_wheel_zoom
                        && EditorSettings::get_global(cx).mouse_wheel_zoom
                    {
                        theme_settings::adjust_buffer_font_size_for_scroll(event.delta, cx);
                        cx.stop_propagation();
                    } else {
                        let scroll_sensitivity = {
                            if event.modifiers.alt {
                                fast_scroll_sensitivity
                            } else {
                                base_scroll_sensitivity
                            }
                        };

                        editor.update(cx, |editor, cx| {
                            let line_height = position_map.line_height;
                            let glyph_width = position_map.em_layout_width;
                            let delta = match delta {
                                gpui::ScrollDelta::Pixels(mut pixels) => {
                                    //Trackpad
                                    editor
                                        .scroll_manager
                                        .filter_scroll_delta(&mut pixels, event.touch_phase);
                                    pixels
                                }

                                gpui::ScrollDelta::Lines(lines) => {
                                    //Not trackpad
                                    point(lines.x * glyph_width, lines.y * line_height)
                                }
                            };

                            let current_scroll_position = position_map.snapshot.scroll_position();
                            let x = (current_scroll_position.x
                                * ScrollPixelOffset::from(glyph_width)
                                - ScrollPixelOffset::from(delta.x * scroll_sensitivity))
                                / ScrollPixelOffset::from(glyph_width);
                            let y = (current_scroll_position.y
                                * ScrollPixelOffset::from(line_height)
                                - ScrollPixelOffset::from(delta.y * scroll_sensitivity))
                                / ScrollPixelOffset::from(line_height);
                            let mut scroll_position =
                                point(x, y).clamp(&point(0., 0.), &position_map.scroll_max);
                            let forbid_vertical_scroll =
                                editor.scroll_manager.forbid_vertical_scroll();
                            if forbid_vertical_scroll {
                                scroll_position.y = current_scroll_position.y;
                            }

                            if scroll_position != current_scroll_position {
                                editor.scroll(scroll_position, window, cx);
                                cx.stop_propagation();
                            }
                        });
                    }
                }
            }
        });
    }

    fn mouse_left_down(
        editor: &mut Editor,
        event: &MouseDownEvent,
        position_map: &PositionMap,
        line_numbers: &HashMap<MultiBufferRow, LineNumberLayout>,
        window: &mut Window,
        cx: &mut Context<Editor>,
    ) {
        if window.default_prevented() {
            return;
        }
        editor.touch_selection_handles_visible = false;

        let text_hitbox = &position_map.text_hitbox;
        let gutter_hitbox = &position_map.gutter_hitbox;
        let point_for_position = position_map.point_for_position(event.position);
        let mut click_count = event.click_count;
        let mut modifiers = event.modifiers;

        if let Some(hovered_hunk) =
            position_map
                .display_hunks
                .iter()
                .find_map(|(hunk, hunk_hitbox)| match hunk {
                    DisplayDiffHunk::Folded { .. } => None,
                    DisplayDiffHunk::Unfolded {
                        multi_buffer_range, ..
                    } => hunk_hitbox
                        .as_ref()
                        .is_some_and(|hitbox| hitbox.is_hovered(window))
                        .then(|| multi_buffer_range.clone()),
                })
        {
            editor.toggle_single_diff_hunk(hovered_hunk, cx);
            cx.notify();
            return;
        } else if gutter_hitbox.is_hovered(window) {
            click_count = 3; // Simulate triple-click when clicking the gutter to select lines
        } else if !text_hitbox.is_hovered(window) {
            return;
        }

        let hint_glyph = text_hitbox
            .is_hovered(window)
            .then(|| position_map.inlay_hint_glyph_for_position(event.position))
            .flatten();
        if !event.modifiers.modified()
            && editor
                .hovered_inlay_hint_command()
                .is_some_and(|command| command.contains_glyph(&position_map.snapshot, hint_glyph))
        {
            cx.stop_propagation();
            return;
        }

        let is_singleton = editor.buffer().read(cx).is_singleton();
        let double_click_selects = is_singleton
            || EditorSettings::get_global(cx).double_click_in_multibuffer
                == DoubleClickInMultibuffer::Select;

        if click_count == 2
            && double_click_selects
            && !modifiers.modified()
            && let Some((hint, offset_in_hint)) =
                hint_glyph.and_then(|glyph| position_map.snapshot.inlay_hint_at(glyph))
            && let Some(buffer_id) = hint
                .position
                .raw_text_anchor()
                .map(|anchor| anchor.buffer_id)
        {
            let resolved = editor.is_inlay_hint_resolved(buffer_id, hint.id, cx);
            let accepting = editor.apply_inlay_hint_text_edits(
                [HintTarget {
                    buffer_id,
                    hint_id: hint.id,
                    position: hint.position,
                }]
                .into_iter(),
                Some(offset_in_hint),
                window,
                cx,
            );
            if accepting && resolved {
                cx.stop_propagation();
                return;
            }
        }

        if EditorSettings::get_global(cx)
            .drag_and_drop_selection
            .enabled
            && click_count == 1
            && !modifiers.shift
        {
            let newest_anchor = editor.selections.newest_anchor();
            let snapshot = editor.snapshot(window, cx);
            let selection = newest_anchor.map(|anchor| anchor.to_display_point(&snapshot));
            if point_for_position.intersects_selection(&selection) {
                editor.selection_drag_state = SelectionDragState::ReadyToDrag {
                    selection: *newest_anchor,
                    click_position: event.position,
                    mouse_down_time: Instant::now(),
                };
                cx.stop_propagation();
                return;
            }
        }

        if click_count == 2 && !is_singleton {
            match EditorSettings::get_global(cx).double_click_in_multibuffer {
                DoubleClickInMultibuffer::Select => {
                    // do nothing special on double click, all selection logic is below
                }
                DoubleClickInMultibuffer::Open => {
                    if modifiers.alt {
                        // if double click is made with alt, pretend it's a regular double click without opening and alt,
                        // and run the selection logic.
                        modifiers.alt = false;
                    } else {
                        let scroll_position_row = position_map.scroll_position.y;
                        let display_row = (((event.position - gutter_hitbox.bounds.origin).y
                            / position_map.line_height)
                            as f64
                            + position_map.scroll_position.y)
                            as u32;
                        let multi_buffer_row = position_map
                            .snapshot
                            .display_point_to_point(
                                DisplayPoint::new(DisplayRow(display_row), 0),
                                Bias::Right,
                            )
                            .row;
                        let line_offset_from_top = display_row - scroll_position_row as u32;
                        // if double click is made without alt, open the corresponding excerp
                        editor.open_excerpts_common(
                            Some(JumpData::MultiBufferRow {
                                row: MultiBufferRow(multi_buffer_row),
                                line_offset_from_top,
                            }),
                            false,
                            window,
                            cx,
                        );
                        return;
                    }
                }
            }
        }

        if !is_singleton {
            let display_row = (ScrollPixelOffset::from(
                (event.position - gutter_hitbox.bounds.origin).y / position_map.line_height,
            ) + position_map.scroll_position.y) as u32;
            let multi_buffer_row = position_map
                .snapshot
                .display_point_to_point(DisplayPoint::new(DisplayRow(display_row), 0), Bias::Right)
                .row;
            if line_numbers
                .get(&MultiBufferRow(multi_buffer_row))
                .is_some_and(|line_layout| {
                    line_layout.segments.iter().any(|segment| {
                        segment
                            .hitbox
                            .as_ref()
                            .is_some_and(|hitbox| hitbox.contains(&event.position))
                    })
                })
            {
                let line_offset_from_top = display_row - position_map.scroll_position.y as u32;

                editor.open_excerpts_common(
                    Some(JumpData::MultiBufferRow {
                        row: MultiBufferRow(multi_buffer_row),
                        line_offset_from_top,
                    }),
                    modifiers.alt,
                    window,
                    cx,
                );
                cx.stop_propagation();
                return;
            }
        }

        let position = point_for_position.nearest_valid;
        if let Some(mode) = Editor::columnar_selection_mode(&modifiers, cx) {
            editor.select(
                SelectPhase::BeginColumnar {
                    position,
                    reset: match mode {
                        ColumnarMode::FromMouse => true,
                        ColumnarMode::FromSelection => false,
                    },
                    mode,
                    goal_column: point_for_position.exact_unclipped.column(),
                },
                window,
                cx,
            );
        } else if modifiers.shift
            && !modifiers.control
            && !modifiers.alt
            && !modifiers.secondary(cx)
        {
            editor.select(
                SelectPhase::Extend {
                    position,
                    click_count,
                },
                window,
                cx,
            );
        } else {
            editor.select(
                SelectPhase::Begin {
                    position,
                    add: Editor::is_alt_pressed(&modifiers, cx),
                    click_count,
                },
                window,
                cx,
            );
        }
        cx.stop_propagation();
    }

    fn mouse_right_down(
        editor: &mut Editor,
        event: &MouseDownEvent,
        position_map: &PositionMap,
        window: &mut Window,
        cx: &mut Context<Editor>,
    ) {
        if position_map.gutter_hitbox.is_hovered(window) {
            let gutter_right_padding = editor.gutter_dimensions.right_padding;
            let hitbox = &position_map.gutter_hitbox;

            if event.position.x <= hitbox.bounds.right() - gutter_right_padding
                // Don't show the gutter_context_menu in collab notes
                && editor.project.is_some()
            {
                let point_for_position = position_map.point_for_position(event.position);
                editor.set_gutter_context_menu(
                    point_for_position.nearest_valid.row(),
                    None,
                    event.position,
                    window,
                    cx,
                );
            }
            return;
        }

        if !position_map.text_hitbox.is_hovered(window) {
            return;
        }

        let point_for_position = position_map.point_for_position(event.position);
        mouse_context_menu::deploy_context_menu(
            editor,
            Some(event.position),
            point_for_position.nearest_valid,
            window,
            cx,
        );
        cx.stop_propagation();
    }

    fn mouse_middle_down(
        editor: &mut Editor,
        event: &MouseDownEvent,
        position_map: &PositionMap,
        window: &mut Window,
        cx: &mut Context<Editor>,
    ) {
        if !position_map.text_hitbox.is_hovered(window) || window.default_prevented() {
            return;
        }

        let point_for_position = position_map.point_for_position(event.position);
        let position = point_for_position.nearest_valid;

        editor.select(
            SelectPhase::BeginColumnar {
                position,
                reset: true,
                mode: ColumnarMode::FromMouse,
                goal_column: point_for_position.exact_unclipped.column(),
            },
            window,
            cx,
        );
    }

    fn mouse_up(
        editor: &mut Editor,
        event: &MouseUpEvent,
        position_map: &PositionMap,
        window: &mut Window,
        cx: &mut Context<Editor>,
    ) {
        // Handle diff review drag completion
        if editor.diff_review_drag_state.is_some() {
            editor.end_diff_review_drag(window, cx);
            cx.stop_propagation();
            return;
        }

        let text_hitbox = &position_map.text_hitbox;
        let end_selection = editor.has_pending_selection();
        let pending_nonempty_selections = editor.has_pending_nonempty_selection();
        let point_for_position = position_map.point_for_position(event.position);

        match editor.selection_drag_state {
            SelectionDragState::ReadyToDrag {
                selection: _,
                ref click_position,
                mouse_down_time: _,
            } => {
                if event.position == *click_position {
                    editor.select(
                        SelectPhase::Begin {
                            position: point_for_position.nearest_valid,
                            add: false,
                            click_count: 1, // ready to drag state only occurs on click count 1
                        },
                        window,
                        cx,
                    );
                    editor.selection_drag_state = SelectionDragState::None;
                    cx.stop_propagation();
                    return;
                } else {
                    debug_panic!("drag state can never be in ready state after drag")
                }
            }
            SelectionDragState::Dragging { ref selection, .. } => {
                let snapshot = editor.snapshot(window, cx);
                let selection_display = selection.map(|anchor| anchor.to_display_point(&snapshot));
                if !point_for_position.intersects_selection(&selection_display)
                    && text_hitbox.is_hovered(window)
                {
                    let is_cut = !(cfg!(target_os = "macos") && event.modifiers.alt
                        || cfg!(not(target_os = "macos")) && event.modifiers.control);
                    editor.move_selection_on_drop(
                        &selection.clone(),
                        point_for_position.nearest_valid,
                        is_cut,
                        window,
                        cx,
                    );
                }
                editor.selection_drag_state = SelectionDragState::None;
                cx.stop_propagation();
                cx.notify();
                return;
            }
            _ => {}
        }

        if end_selection {
            editor.select(SelectPhase::End, window, cx);
        }

        if end_selection && pending_nonempty_selections {
            cx.stop_propagation();
        } else if cfg!(any(target_os = "linux", target_os = "freebsd"))
            && event.button == MouseButton::Middle
        {
            if !text_hitbox.is_hovered(window) || editor.read_only(cx) {
                return;
            }

            #[cfg(any(target_os = "linux", target_os = "freebsd"))]
            if EditorSettings::get_global(cx).middle_click_paste {
                if let Some(text) = cx.read_from_primary().and_then(|item| item.text()) {
                    let point_for_position = position_map.point_for_position(event.position);
                    let position = point_for_position.nearest_valid;

                    editor.select(
                        SelectPhase::Begin {
                            position,
                            add: false,
                            click_count: 1,
                        },
                        window,
                        cx,
                    );
                    editor.insert(&text, window, cx);
                }
                cx.stop_propagation()
            }
        }
    }

    fn click(
        editor: &mut Editor,
        event: &ClickEvent,
        position_map: &PositionMap,
        window: &mut Window,
        cx: &mut Context<Editor>,
    ) {
        let text_hitbox = &position_map.text_hitbox;
        let pending_nonempty_selections = editor.has_pending_nonempty_selection();

        let hovered_link_modifier = Editor::is_cmd_or_ctrl_pressed(&event.modifiers(), cx);
        let mouse_down_hovered_link_modifier = if let ClickEvent::Mouse(mouse_event) = event {
            Editor::is_cmd_or_ctrl_pressed(&mouse_event.down.modifiers, cx)
        } else {
            true
        };

        if let Some(mouse_position) = event.mouse_position()
            && !pending_nonempty_selections
            && text_hitbox.is_hovered(window)
            && !matches!(
                editor.selection_drag_state,
                SelectionDragState::Dragging { .. }
            )
        {
            let point = position_map.point_for_position(mouse_position);
            if let ClickEvent::Mouse(mouse_event) = event
                && mouse_event.up.click_count == 1
                && !mouse_event.down.modifiers.modified()
                && !mouse_event.up.modifiers.modified()
                && editor.activate_hovered_inlay_hint_command(
                    &position_map.snapshot,
                    position_map.inlay_hint_glyph_for_position(mouse_event.down.position),
                    position_map.inlay_hint_glyph_for_position(mouse_position),
                    cx,
                )
            {
                editor.selection_drag_state = SelectionDragState::None;
                cx.stop_propagation();
                return;
            }

            if hovered_link_modifier && mouse_down_hovered_link_modifier {
                editor.handle_click_hovered_link(point, event.modifiers(), window, cx);
                editor.selection_drag_state = SelectionDragState::None;
                cx.stop_propagation();
            }
        }
    }

    fn pressure_click(
        editor: &mut Editor,
        event: &MousePressureEvent,
        position_map: &PositionMap,
        window: &mut Window,
        cx: &mut Context<Editor>,
    ) {
        let text_hitbox = &position_map.text_hitbox;
        let force_click_possible =
            matches!(editor.prev_pressure_stage, Some(PressureStage::Normal))
                && event.stage == PressureStage::Force;

        editor.prev_pressure_stage = Some(event.stage);

        if force_click_possible && text_hitbox.is_hovered(window) {
            let point = position_map.point_for_position(event.position);
            editor.handle_click_hovered_link(point, event.modifiers, window, cx);
            editor.selection_drag_state = SelectionDragState::None;
            cx.stop_propagation();
        }
    }

    fn mouse_dragged(
        editor: &mut Editor,
        event: &MouseMoveEvent,
        position_map: &PositionMap,
        window: &mut Window,
        cx: &mut Context<Editor>,
    ) {
        if editor.has_autoscroll_request()
            || !editor.has_pending_selection()
                && matches!(editor.selection_drag_state, SelectionDragState::None)
        {
            return;
        }

        let point_for_position = position_map.point_for_position(event.position);
        let text_hitbox = &position_map.text_hitbox;
        let scroll_delta =
            Self::drag_scroll_delta(editor, event.position, position_map, window, cx);

        if !editor.has_pending_selection() {
            let drop_anchor = position_map
                .snapshot
                .display_point_to_anchor(point_for_position.nearest_valid, Bias::Left);
            match editor.selection_drag_state {
                SelectionDragState::Dragging {
                    ref mut drop_cursor,
                    ref mut hide_drop_cursor,
                    ..
                } => {
                    drop_cursor.start = drop_anchor;
                    drop_cursor.end = drop_anchor;
                    *hide_drop_cursor = !text_hitbox.is_hovered(window);
                    editor.apply_scroll_delta(scroll_delta, window, cx);
                    cx.notify();
                }
                SelectionDragState::ReadyToDrag {
                    ref selection,
                    ref click_position,
                    ref mouse_down_time,
                } => {
                    let drag_and_drop_delay = Duration::from_millis(
                        EditorSettings::get_global(cx)
                            .drag_and_drop_selection
                            .delay
                            .0,
                    );
                    if mouse_down_time.elapsed() >= drag_and_drop_delay {
                        let drop_cursor = Selection {
                            id: editor.selections.next_selection_id(),
                            start: drop_anchor,
                            end: drop_anchor,
                            reversed: false,
                            goal: SelectionGoal::None,
                        };
                        editor.selection_drag_state = SelectionDragState::Dragging {
                            selection: *selection,
                            drop_cursor,
                            hide_drop_cursor: false,
                        };
                        editor.apply_scroll_delta(scroll_delta, window, cx);
                        cx.notify();
                    } else {
                        let click_point = position_map.point_for_position(*click_position);
                        editor.selection_drag_state = SelectionDragState::None;
                        editor.select(
                            SelectPhase::Begin {
                                position: click_point.nearest_valid,
                                add: false,
                                click_count: 1,
                            },
                            window,
                            cx,
                        );
                        editor.select(
                            SelectPhase::Update {
                                position: point_for_position.nearest_valid,
                                goal_column: point_for_position.exact_unclipped.column(),
                                scroll_delta,
                            },
                            window,
                            cx,
                        );
                    }
                }
                _ => {}
            }
        } else {
            editor.select(
                SelectPhase::Update {
                    position: point_for_position.nearest_valid,
                    goal_column: point_for_position.exact_unclipped.column(),
                    scroll_delta,
                },
                window,
                cx,
            );
        }
    }

    fn drag_scroll_delta(
        editor: &Editor,
        position: gpui::Point<Pixels>,
        position_map: &PositionMap,
        window: &mut Window,
        cx: &App,
    ) -> gpui::Point<f32> {
        let text_bounds = position_map.text_hitbox.bounds;
        let mut scroll_delta = gpui::Point::<f32>::default();
        let vertical_margin = position_map.line_height.min(text_bounds.size.height / 3.0);
        let top = text_bounds.origin.y + vertical_margin;
        let bottom = text_bounds.bottom_left().y - vertical_margin;
        if position.y < top {
            scroll_delta.y = -scale_vertical_mouse_autoscroll_delta(top - position.y);
        }
        if position.y > bottom {
            scroll_delta.y = scale_vertical_mouse_autoscroll_delta(position.y - bottom);
        }

        let style = editor.style.clone().unwrap_or_default();
        let font_id = window.text_system().resolve_font(&style.text.font());
        let font_size = style.text.font_size.to_pixels(window.rem_size());
        let em_width = window
            .text_system()
            .em_width(font_id, font_size)
            .unwrap_or(font_size);

        let scroll_margin_x = EditorSettings::get_global(cx).horizontal_scroll_margin;
        let scroll_space: Pixels = scroll_margin_x * em_width;

        let left = text_bounds.origin.x + scroll_space;
        let right = text_bounds.top_right().x - scroll_space;

        if position.x < left {
            scroll_delta.x = -scale_horizontal_mouse_autoscroll_delta(left - position.x);
        }
        if position.x > right {
            scroll_delta.x = scale_horizontal_mouse_autoscroll_delta(position.x - right);
        }
        scroll_delta
    }

    fn begin_selection_handle_drag(
        editor: &mut Editor,
        handle: SelectionHandleGeometry,
        pointer_position: gpui::Point<Pixels>,
        from_mouse: bool,
        window: &mut Window,
        cx: &mut Context<Editor>,
    ) -> bool {
        let newest = *editor.selections.newest_anchor();
        if newest.start == newest.end {
            return false;
        }
        let fixed_anchor = match handle.side {
            SelectionHandleSide::Start => newest.end,
            SelectionHandleSide::End => newest.start,
        };
        let suppress_text_input = !editor.is_focused(window);
        editor.dismiss_mouse_context_menu(window, cx);
        editor.selection_drag_state = SelectionDragState::None;
        editor.touch_selection_handles_visible = true;
        editor.selection_handle_drag = Some(EditorSelectionHandleDrag {
            fixed_anchor,
            grab_offset: handle.line_center - pointer_position,
            from_mouse,
            suppress_text_input,
        });
        cx.notify();
        true
    }

    fn update_selection_handle_drag(
        editor: &mut Editor,
        pointer_position: gpui::Point<Pixels>,
        position_map: &PositionMap,
        window: &mut Window,
        cx: &mut Context<Editor>,
    ) {
        let Some(drag) = editor.selection_handle_drag else {
            return;
        };
        let target_position = pointer_position + drag.grab_offset;
        let point_for_position = position_map.point_for_position(target_position);
        let dragged_anchor = position_map
            .snapshot
            .display_point_to_anchor(point_for_position.nearest_valid, Bias::Left);
        let buffer_snapshot = position_map.snapshot.buffer_snapshot();
        let range = if dragged_anchor
            .cmp(&drag.fixed_anchor, buffer_snapshot)
            .is_lt()
        {
            dragged_anchor..drag.fixed_anchor
        } else {
            drag.fixed_anchor..dragged_anchor
        };
        editor.change_selections(SelectionEffects::no_scroll(), window, cx, |selections| {
            selections.select_anchor_ranges([range]);
        });
        let scroll_delta = Self::drag_scroll_delta(editor, target_position, position_map, window, cx);
        if scroll_delta != gpui::Point::default() {
            editor.apply_scroll_delta(scroll_delta, window, cx);
        }
    }

    fn end_selection_handle_drag(
        editor: &mut Editor,
        deploy_menu: bool,
        fallback_position: gpui::Point<Pixels>,
        position_map: &PositionMap,
        window: &mut Window,
        cx: &mut Context<Editor>,
    ) {
        cx.notify();
        if !deploy_menu {
            return;
        }
        let snapshot = editor.display_snapshot(cx);
        let selection = editor.selections.newest_display(&snapshot);
        if selection.is_empty() {
            return;
        }
        let menu_position = editor
            .display_to_pixel_point(selection.end, &position_map.snapshot, window, cx)
            .map(|point_in_editor| {
                position_map.content_origin
                    + point_in_editor
                    + point(px(0.0), position_map.line_height + px(24.0))
            })
            .unwrap_or_else(|| {
                fallback_position + point(px(0.0), position_map.line_height + px(24.0))
            });
        mouse_context_menu::deploy_context_menu(
            editor,
            Some(menu_position),
            selection.start,
            window,
            cx,
        );
    }

    fn long_press(
        editor_entity: &Entity<Editor>,
        event: &LongPressEvent,
        position_map: &PositionMap,
        window: &mut Window,
        cx: &mut App,
    ) {
        match event.phase {
            TouchPhase::Started => {
                if window.default_prevented() || !position_map.text_hitbox.is_hovered(window) {
                    return;
                }
                let point_for_position = position_map.point_for_position(event.start_position);
                editor_entity.update(cx, |editor, cx| {
                    window.focus(&editor.focus_handle, cx);
                    editor.dismiss_mouse_context_menu(window, cx);
                    editor.selection_drag_state = SelectionDragState::None;
                    editor.touch_selection_handles_visible = true;
                    editor.long_press_char_selection = false;
                    editor.select(
                        SelectPhase::Begin {
                            position: point_for_position.nearest_valid,
                            add: false,
                            click_count: 2,
                        },
                        window,
                        cx,
                    );
                });
                window.capture_long_press(editor_entity);
                window.prevent_default();
                cx.stop_propagation();
            }
            TouchPhase::Moved => {
                if !window.has_long_press_capture(editor_entity) {
                    return;
                }
                let start_point = position_map.point_for_position(event.start_position);
                let current_point = position_map.point_for_position(event.position);
                let scroll_delta = Self::drag_scroll_delta(
                    &editor_entity.read(cx),
                    event.position,
                    position_map,
                    window,
                    cx,
                );
                let moved_beyond_word_threshold =
                    (event.position - event.start_position).magnitude() > 4.0;
                editor_entity.update(cx, |editor, cx| {
                    if !editor.long_press_char_selection && moved_beyond_word_threshold {
                        editor.long_press_char_selection = true;
                        editor.select(
                            SelectPhase::Begin {
                                position: start_point.nearest_valid,
                                add: false,
                                click_count: 1,
                            },
                            window,
                            cx,
                        );
                    }
                    if editor.has_pending_selection() && !editor.has_autoscroll_request() {
                        editor.select(
                            SelectPhase::Update {
                                position: current_point.nearest_valid,
                                goal_column: current_point.exact_unclipped.column(),
                                scroll_delta,
                            },
                            window,
                            cx,
                        );
                    }
                });
                window.prevent_default();
                cx.stop_propagation();
            }
            TouchPhase::Ended | TouchPhase::Cancelled => {
                if !window.has_long_press_capture(editor_entity) {
                    return;
                }
                editor_entity.update(cx, |editor, cx| {
                    if editor.has_pending_selection() {
                        editor.select(SelectPhase::End, window, cx);
                    }
                    editor.long_press_char_selection = false;
                    if event.phase == TouchPhase::Ended {
                        let selection = editor
                            .selections
                            .newest_display(&editor.display_snapshot(cx));
                        let menu_position = event.position
                            + point(px(0.0), position_map.line_height + px(24.0));
                        mouse_context_menu::deploy_context_menu(
                            editor,
                            Some(menu_position),
                            selection.start,
                            window,
                            cx,
                        );
                    }
                });
                window.prevent_default();
                cx.stop_propagation();
            }
        }
    }

    fn update_visible_cursor(
        editor: &mut Editor,
        point: DisplayPoint,
        position_map: &PositionMap,
        window: &mut Window,
        cx: &mut Context<Editor>,
    ) {
        let snapshot = &position_map.snapshot;
        let Some(hub) = editor.collaboration_hub() else {
            return;
        };
        let start = snapshot.display_snapshot.clip_point(
            DisplayPoint::new(point.row(), point.column().saturating_sub(1)),
            Bias::Left,
        );
        let end = snapshot.display_snapshot.clip_point(
            DisplayPoint::new(
                point.row(),
                (point.column() + 1).min(snapshot.line_len(point.row())),
            ),
            Bias::Right,
        );

        let range = snapshot
            .buffer_snapshot()
            .anchor_before(start.to_point(&snapshot.display_snapshot))
            ..snapshot
                .buffer_snapshot()
                .anchor_after(end.to_point(&snapshot.display_snapshot));

        let Some(selection) = snapshot.remote_selections_in_range(&range, hub, cx).next() else {
            return;
        };
        let key = HoveredCursor {
            replica_id: selection.replica_id,
            selection_id: selection.selection.id,
        };
        editor.hovered_cursors.insert(
            key.clone(),
            cx.spawn_in(window, async move |editor, cx| {
                cx.background_executor().timer(CURSORS_VISIBLE_FOR).await;
                editor
                    .update(cx, |editor, cx| {
                        editor.hovered_cursors.remove(&key);
                        cx.notify();
                    })
                    .ok();
            }),
        );
        cx.notify()
    }
}

fn scale_vertical_mouse_autoscroll_delta(delta: Pixels) -> f32 {
    (delta.pow(1.2) / 100.0).min(px(3.0)).into()
}

fn scale_horizontal_mouse_autoscroll_delta(delta: Pixels) -> f32 {
    (delta.pow(1.2) / 300.0).into()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        SelectionEffects, editor_tests::init_test, scroll::Autoscroll,
        test::editor_test_context::EditorTestContext,
    };
    use gpui::{AppContext as _, Modifiers, TestAppContext};

    #[gpui::test]
    async fn test_mouse_drag_preserves_pending_sticky_header_autoscroll(cx: &mut TestAppContext) {
        init_test(cx, |_| {});
        let mut cx = EditorTestContext::new(cx).await;

        let line_height = cx.update_editor(|editor, window, cx| {
            editor
                .style(cx)
                .text
                .line_height_in_pixels(window.rem_size())
        });

        let buffer = indoc::indoc! {"
                ˇfn foo() {
                    let abc = 123;
                }
                struct Bar;
                impl Bar {
                    fn new() -> Self {
                        Self
                    }
                }
                fn baz() {
                }
            "};
        cx.set_state(&buffer);

        let text_origin_x = cx.update_editor(|editor, _, _| {
            editor
                .last_position_map
                .as_ref()
                .unwrap()
                .text_hitbox
                .bounds
                .origin
                .x
        });

        cx.update_editor(|editor, window, cx| {
            editor.scroll(gpui::Point { x: 0., y: 5.5 }, window, cx);
        });
        cx.run_until_parked();

        let mouse_drag_position = gpui::Point {
            x: text_origin_x,
            y: 2.25 * line_height,
        };
        cx.update_editor(|editor, window, cx| {
            let position_map = editor.last_position_map.as_ref().unwrap().clone();
            let anchor = editor
                .snapshot(window, cx)
                .display_snapshot
                .display_point_to_anchor(DisplayPoint::new(DisplayRow(5), 0), Bias::Left);

            editor.change_selections(
                SelectionEffects::scroll(Autoscroll::top_relative(1.0)),
                window,
                cx,
                |selections| {
                    selections.clear_disjoint();
                    selections
                        .set_pending_anchor_range(anchor..anchor, crate::SelectMode::Character);
                },
            );
            assert!(editor.has_autoscroll_request());

            EditorElement::mouse_dragged(
                editor,
                &MouseMoveEvent {
                    position: mouse_drag_position,
                    modifiers: Modifiers::none(),
                    pressed_button: Some(MouseButton::Left),
                },
                &position_map,
                window,
                cx,
            );
            assert!(editor.has_autoscroll_request());
        });
    }

    #[gpui::test]
    async fn test_selection_handle_touch_drag(cx: &mut TestAppContext) {
        init_test(cx, |_| {});
        let mut cx = EditorTestContext::new(cx).await;

        cx.set_state(indoc::indoc! {"
            alpha ˇbeta gamma delta
            second line
        "});
        cx.run_until_parked();

        let beta_center = cx.update_editor(|editor, window, cx| {
            let position_map = editor.last_position_map.as_ref().unwrap().clone();
            let snapshot = position_map.snapshot.clone();
            let char_width = position_map.em_advance;
            let point_in_editor = editor
                .display_to_pixel_point(DisplayPoint::new(DisplayRow(0), 7), &snapshot, window, cx)
                .unwrap();
            position_map.content_origin
                + point_in_editor
                + point(char_width * 0.5, position_map.line_height * 0.5)
        });

        let dispatch_touch =
            |cx: &mut EditorTestContext, id: u64, phase: TouchPhase, position: gpui::Point<Pixels>| {
                let window_handle = cx.window;
                cx.cx.update_window(window_handle, |_, window, cx| {
                    window.dispatch_event(
                        gpui::PlatformInput::Touch(gpui::TouchEvent {
                            id: gpui::TouchId(id),
                            phase,
                            position,
                            predicted_position: None,
                            force: None,
                        }),
                        cx,
                    );
                })
                .unwrap();
            };

        dispatch_touch(&mut cx, 1, TouchPhase::Started, beta_center);
        cx.executor().advance_clock(Duration::from_millis(550));
        cx.run_until_parked();
        dispatch_touch(&mut cx, 1, TouchPhase::Ended, beta_center);
        cx.run_until_parked();

        let (selected_after_long_press, start_handle, end_handle, char_width) =
            cx.update_editor(|editor, _window, cx| {
                let range = editor
                    .selections
                    .newest_display(&editor.display_snapshot(cx));
                let handles = editor.last_selection_handles;
                let char_width = editor.last_position_map.as_ref().unwrap().em_advance;
                (range, handles.start, handles.end, char_width)
            });
        assert_eq!(selected_after_long_press.start, DisplayPoint::new(DisplayRow(0), 6));
        assert_eq!(selected_after_long_press.end, DisplayPoint::new(DisplayRow(0), 10));
        let start_handle = start_handle.expect("expected start selection handle");
        let end_handle = end_handle.expect("expected end selection handle");

        let end_drag_start = end_handle.bulb_center;
        let end_drag_target = end_drag_start + point(char_width * 6.0, Pixels::ZERO);
        dispatch_touch(&mut cx, 2, TouchPhase::Started, end_drag_start);
        dispatch_touch(&mut cx, 2, TouchPhase::Moved, end_drag_target);
        dispatch_touch(&mut cx, 2, TouchPhase::Ended, end_drag_target);
        cx.run_until_parked();

        let (selected_after_end_drag, updated_start_handle) =
            cx.update_editor(|editor, _window, cx| {
                let range = editor
                    .selections
                    .newest_display(&editor.display_snapshot(cx));
                (range, editor.last_selection_handles.start)
            });
        assert_eq!(selected_after_end_drag.start, DisplayPoint::new(DisplayRow(0), 6));
        assert_eq!(selected_after_end_drag.end, DisplayPoint::new(DisplayRow(0), 16));

        let start_handle = updated_start_handle.unwrap_or(start_handle);
        let start_drag_start = start_handle.bulb_center;
        let start_drag_target = start_drag_start - point(char_width * 6.0, Pixels::ZERO);
        dispatch_touch(&mut cx, 3, TouchPhase::Started, start_drag_start);
        dispatch_touch(&mut cx, 3, TouchPhase::Moved, start_drag_target);
        dispatch_touch(&mut cx, 3, TouchPhase::Ended, start_drag_target);
        cx.run_until_parked();

        let (selected_after_start_drag, updated_end_handle) =
            cx.update_editor(|editor, _window, cx| {
                let range = editor
                    .selections
                    .newest_display(&editor.display_snapshot(cx));
                (range, editor.last_selection_handles.end)
            });
        assert_eq!(selected_after_start_drag.start, DisplayPoint::new(DisplayRow(0), 0));
        assert_eq!(selected_after_start_drag.end, DisplayPoint::new(DisplayRow(0), 16));

        let end_handle = updated_end_handle.expect("expected end handle after start drag");
        let cross_start = end_handle.bulb_center;
        let cross_target = cross_start - point(char_width * 13.0, Pixels::ZERO);
        dispatch_touch(&mut cx, 4, TouchPhase::Started, cross_start);
        dispatch_touch(&mut cx, 4, TouchPhase::Moved, cross_target);
        dispatch_touch(&mut cx, 4, TouchPhase::Ended, cross_target);
        cx.run_until_parked();

        let selected_after_cross = cx.update_editor(|editor, _window, cx| {
            editor
                .selections
                .newest_display(&editor.display_snapshot(cx))
        });
        assert_eq!(selected_after_cross.start, DisplayPoint::new(DisplayRow(0), 0));
        assert_eq!(selected_after_cross.end, DisplayPoint::new(DisplayRow(0), 3));
    }
}
