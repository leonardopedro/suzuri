//! Read-only version history preview and restore modal for the mathed sidecar.
//!
//! Selecting an entry only reads a forked history version. Restoring commits
//! that version as a new forward change, so older versions stay reachable.

use chrono::{DateTime, Utc};
use editor::Editor;
use gpui::{
    AnyElement, App, Context, DismissEvent, Entity, EventEmitter, FocusHandle, Focusable,
    FontWeight, IntoElement, Render, Subscription, WeakEntity, Window,
};
use mathed_code_tree::{HistoryEntry, HistoryPreview, HistoryStatus};
use settings::Settings as _;
use ui::prelude::*;
use ui::{ListItem, ListItemSpacing, Modal, ModalFooter, ModalHeader, Section, SectionHeader};
use workspace::ModalView;

use crate::{ShowMathedHistory, mathed_bridge};

pub(crate) fn register(editor: &mut Editor, cx: &mut Context<Editor>) -> Subscription {
    let weak_editor = cx.weak_entity();
    editor.register_action(move |_: &ShowMathedHistory, window, cx| {
        open(&weak_editor, window, cx);
    })
}

fn open(editor: &WeakEntity<Editor>, window: &mut Window, cx: &mut App) {
    let workspace = editor
        .update(cx, |editor, _| editor.workspace())
        .ok()
        .flatten();
    let Some(workspace) = workspace else {
        return;
    };
    let Some(editor) = editor.upgrade() else {
        return;
    };
    workspace.update(cx, |workspace, cx| {
        workspace.toggle_modal(window, cx, move |_window, cx| {
            MathedHistoryModal::new(editor, cx)
        });
    });
}

pub struct MathedHistoryModal {
    editor: Entity<Editor>,
    entries: Vec<HistoryEntry>,
    selected: usize,
    preview: Option<Result<HistoryPreview, HistoryStatus>>,
    error: Option<SharedString>,
    focus_handle: FocusHandle,
}

impl MathedHistoryModal {
    fn new(editor: Entity<Editor>, cx: &mut Context<Self>) -> Self {
        let (entries, error) = match mathed_bridge::history_entries(&editor, cx) {
            Ok(mut entries) => {
                entries.reverse();
                (entries, None)
            }
            Err(error) => (Vec::new(), Some(SharedString::from(error.to_string()))),
        };
        let mut this = Self {
            editor,
            entries,
            selected: 0,
            preview: None,
            error,
            focus_handle: cx.focus_handle(),
        };
        this.load_preview(cx);
        this
    }

    fn load_preview(&mut self, cx: &mut Context<Self>) {
        let Some(entry) = self.entries.get(self.selected) else {
            self.preview = None;
            return;
        };
        let preview = mathed_bridge::preview_version(&self.editor, &entry.version, cx);
        self.preview = Some(preview);
    }

    fn select(&mut self, index: usize, cx: &mut Context<Self>) {
        if index >= self.entries.len() || index == self.selected {
            return;
        }
        self.selected = index;
        self.error = None;
        self.load_preview(cx);
        cx.notify();
    }

    fn select_next(&mut self, _: &menu::SelectNext, _: &mut Window, cx: &mut Context<Self>) {
        if self.entries.is_empty() {
            return;
        }
        let next = (self.selected + 1) % self.entries.len();
        self.select(next, cx);
    }

    fn select_previous(
        &mut self,
        _: &menu::SelectPrevious,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.entries.is_empty() {
            return;
        }
        let previous = (self.selected + self.entries.len() - 1) % self.entries.len();
        self.select(previous, cx);
    }

    fn select_first(&mut self, _: &menu::SelectFirst, _: &mut Window, cx: &mut Context<Self>) {
        self.select(0, cx);
    }

    fn select_last(&mut self, _: &menu::SelectLast, _: &mut Window, cx: &mut Context<Self>) {
        if let Some(last) = self.entries.len().checked_sub(1) {
            self.select(last, cx);
        }
    }

    fn confirm(&mut self, _: &menu::Confirm, _: &mut Window, cx: &mut Context<Self>) {
        self.restore_selected(cx);
    }

    fn cancel(&mut self, _: &menu::Cancel, _: &mut Window, cx: &mut Context<Self>) {
        cx.emit(DismissEvent);
    }

    fn restore_selected(&mut self, cx: &mut Context<Self>) {
        let Some(entry) = self.entries.get(self.selected).cloned() else {
            return;
        };
        if entry.is_current {
            return;
        }
        match mathed_bridge::restore_version(&self.editor, &entry.version, cx) {
            Ok(_) => cx.emit(DismissEvent),
            Err(error) => {
                self.error = Some(SharedString::from(format!(
                    "Could not restore version {}: {error}",
                    entry.seq
                )));
                cx.notify();
            }
        }
    }

    fn render_entries(&self, cx: &mut Context<Self>) -> AnyElement {
        if self.entries.is_empty() {
            return v_flex()
                .py_2()
                .child(
                    Label::new("No retained versions are available for this note.")
                        .size(LabelSize::Small)
                        .color(Color::Muted),
                )
                .into_any_element();
        }
        v_flex()
            .id("mathed-history-list")
            .max_h(rems(16.))
            .overflow_y_scroll()
            .children(self.entries.iter().enumerate().map(|(index, entry)| {
                let selected = index == self.selected;
                let timestamp = format_timestamp(entry.timestamp);
                let seq = format!("#{}", entry.seq);
                let owner = entry.owner.clone();
                let mut item = ListItem::new(index)
                    .inset(true)
                    .spacing(ListItemSpacing::Sparse)
                    .toggle_state(selected)
                    .on_click(cx.listener(move |this, _, _, cx| this.select(index, cx)))
                    .child(
                        h_flex()
                            .w_full()
                            .gap_2()
                            .child(Label::new(seq).weight(FontWeight::SEMIBOLD))
                            .child(Label::new(owner).color(Color::Muted))
                            .child(
                                Label::new(timestamp)
                                    .size(LabelSize::Small)
                                    .color(Color::Muted),
                            ),
                    );
                if entry.is_current {
                    item = item.end_slot(
                        Label::new("Current")
                            .size(LabelSize::Small)
                            .color(Color::Muted),
                    );
                }
                item
            }))
            .into_any_element()
    }

    fn render_preview(&self, cx: &App) -> AnyElement {
        let Some(preview) = self.preview.as_ref() else {
            return v_flex()
                .child(Label::new("Select a version to preview it.").color(Color::Muted))
                .into_any_element();
        };
        match preview {
            Ok(preview) => {
                let metadata = format!(
                    "Version #{} · {} · {}",
                    preview.seq,
                    preview.owner,
                    format_timestamp(preview.timestamp)
                );
                let digest = format!(
                    "Digest {} · {} marks",
                    &preview.content_digest[..preview.content_digest.len().min(12)],
                    preview.marks.len()
                );
                let text = if preview.text.is_empty() {
                    " ".to_owned()
                } else {
                    preview.text.clone()
                };
                v_flex()
                    .gap_1()
                    .child(Label::new(metadata).size(LabelSize::Small))
                    .child(
                        Label::new(digest)
                            .size(LabelSize::Small)
                            .color(Color::Muted),
                    )
                    .child(
                        v_flex()
                            .id("mathed-history-preview-scroll")
                            .max_h(rems(24.))
                            .overflow_y_scroll()
                            .gap_0p5()
                            .font_family(
                                theme_settings::ThemeSettings::get_global(cx)
                                    .buffer_font
                                    .family
                                    .clone(),
                            )
                            .text_size(
                                theme_settings::ThemeSettings::get_global(cx).buffer_font_size(cx),
                            )
                            .children(text.split('\n').map(|line| {
                                Label::new(if line.is_empty() { " " } else { line }.to_owned())
                            })),
                    )
                    .into_any_element()
            }
            Err(HistoryStatus::Unavailable { reason }) => v_flex()
                .child(Label::new(reason.clone()).color(Color::Warning))
                .into_any_element(),
            Err(HistoryStatus::Available) => v_flex()
                .child(Label::new("No preview is available.").color(Color::Muted))
                .into_any_element(),
        }
    }
}

fn format_timestamp(timestamp: i64) -> String {
    DateTime::<Utc>::from_timestamp(timestamp, 0)
        .map(|time| time.format("%Y-%m-%d %H:%M UTC").to_string())
        .unwrap_or_else(|| format!("{timestamp}"))
}

impl EventEmitter<DismissEvent> for MathedHistoryModal {}

impl ModalView for MathedHistoryModal {}

impl Focusable for MathedHistoryModal {
    fn focus_handle(&self, _cx: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl Render for MathedHistoryModal {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let can_restore = self
            .entries
            .get(self.selected)
            .is_some_and(|entry| !entry.is_current);
        v_flex()
            .key_context("MathedHistoryModal menu")
            .track_focus(&self.focus_handle)
            .on_action(cx.listener(Self::cancel))
            .on_action(cx.listener(Self::confirm))
            .on_action(cx.listener(Self::select_next))
            .on_action(cx.listener(Self::select_previous))
            .on_action(cx.listener(Self::select_first))
            .on_action(cx.listener(Self::select_last))
            .elevation_3(cx)
            .w(rems(64.))
            .max_h(rems(46.))
            .child(
                Modal::new("mathed-history-modal", None)
                    .header(
                        ModalHeader::new().headline("Version History").description(
                            "Preview a retained version, or restore it as a new commit.",
                        ),
                    )
                    .section(
                        Section::new()
                            .header(SectionHeader::new("Retained versions"))
                            .child(self.render_entries(cx)),
                    )
                    .section(
                        Section::new()
                            .header(SectionHeader::new("Read-only preview"))
                            .child(self.render_preview(cx)),
                    )
                    .footer(
                        ModalFooter::new().end_slot(
                            h_flex()
                                .gap_1()
                                .when_some(self.error.clone(), |this, error| {
                                    this.child(
                                        Label::new(error)
                                            .size(LabelSize::Small)
                                            .color(Color::Error),
                                    )
                                })
                                .child(
                                    Button::new("mathed-history-cancel", "Close")
                                        .on_click(cx.listener(|_, _, _, cx| cx.emit(DismissEvent))),
                                )
                                .child(
                                    Button::new("mathed-history-restore", "Restore version…")
                                        .disabled(!can_restore)
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            this.restore_selected(cx);
                                        })),
                                ),
                        ),
                    ),
            )
    }
}
