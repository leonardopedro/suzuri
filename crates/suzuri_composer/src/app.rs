//! Tier-0 Composer host loop.
//!
//! The host turns decoded input into editing-model calls, paints the document
//! view into the CPU framebuffer only when something changed, and presents
//! damaged tiles to the window buffer. A host with no input and no damage
//! stays idle and submits no frame.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use host_protocol::{Message, Mount, NodeId, RingLayout};

use crate::edit::{ReadingSize, SearchState, TextDocument};
use crate::formal_cpu::formal_image_blocks;
use crate::hwc::{CompositionBackend, HwcCompositor, Placement, SurfaceId};
use crate::l10_cpu::{
    L10HostState, click_l10_button, feed_l10_bytes, feed_l10_message, feed_l10_ring,
    l10_blocks_from_document, l10_image_blocks, tier0_policy,
};
use crate::l12_cpu::{
    L12HostState, feed_l12_frame as feed_l12_frame_state, l12_blocks_from_document,
    l12_image_blocks,
};
use crate::math_cpu::{
    inline_math_blocks_from_document, math_blocks_from_document, FormulaStyle, MathBlock, MathCache,
};
use crate::pty::{PtyEvent, PtyQueue, PtySession, WakeHook};
use crate::stream::{StreamEvent, StreamQueue, StreamSession, StreamTarget};
use crate::references_cpu::{
    bibliography_labels as scan_bibliography_labels, citation_labels as scan_citation_labels,
    reference_labels as scan_reference_labels, BibliographyLabel, CitationLabel, ReferenceLabel,
};
use mathed_code_tree::{Completion, completion_at, is_run_char};
use crate::surface::{CpuSurface, PixelOrder, PresentedFrame, SurfaceError};
use crate::text::TextScale;
use crate::tiles::Rect;
use crate::terminal_region::{
    blocks_from_document, blocks_from_loro_segments, loro_rolled_up_value, RegionMode,
    TerminalBlock,
};
use crate::view::{DocumentView, Theme, ViewColors};

/// Columns used for terminal regions when the view has wrapping turned off.
const DEFAULT_REGION_COLS: usize = 40;
/// Grid rows a mounted terminal region starts with.
const DEFAULT_REGION_ROWS: usize = 8;
/// Most live stream bytes a terminal region buffers before the oldest drop.
const MAX_LIVE_STREAM_BYTES: usize = 64 * 1024;

    /// A terminal block body rectangle promoted to a host overlay plane.
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub struct OverlayPlane {
        pub key: usize,
        pub rect: Rect,
    }

    /// A key that edits text or moves the cursor. `Shift` behaviour is passed to
    /// `handle_key` separately.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Key {
    Enter,
    Backspace,
    Delete,
    Left,
    Right,
    Up,
    Down,
    WordLeft,
    WordRight,
    Home,
    End,
}

/// A shortcut with no printable character of its own.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Shortcut {
    Copy,
    Cut,
    Paste,
    Undo,
    Redo,
    SelectAll,
    OpenSearch,
    NextMatch,
    DismissSearch,
    ZoomIn,
    ZoomOut,
    ResetZoom,
}

/// Glyph scale for a reading size in points, in half-pixel steps. The
/// default 16 points gives scale 2; 32 points gives scale 4; 12 points gives
/// 1.5.
fn scale_for_points(points: u32) -> TextScale {
    let halves = points.saturating_add(2) / 4;
    TextScale::from_halves(halves.max(2))
}

/// A touch drag that scrolls a terminal block's scrollback instead of
/// selecting document text.
#[derive(Clone, Copy)]
struct TerminalDrag {
    key: usize,
    start_y: i32,
    start_offset: usize,
}

/// Bytes a host key sends to a focused PTY. Printable text goes through
/// `handle_text`; these are the control and cursor keys.
fn terminal_key_bytes(key: Key) -> &'static [u8] {
    match key {
        Key::Enter => b"\r",
        Key::Backspace => b"\x7f",
        Key::Delete => b"\x1b[3~",
        Key::Left => b"\x1b[D",
        Key::Right => b"\x1b[C",
        Key::Up => b"\x1b[A",
        Key::Down => b"\x1b[B",
        Key::WordLeft => b"\x1b[1;5D",
        Key::WordRight => b"\x1b[1;5C",
        Key::Home => b"\x1b[H",
        Key::End => b"\x1b[F",
    }
}

/// The Tier-0 host: document, view, search, reading size, CPU surface, and
/// the internal clipboard.
pub struct ComposerHost {
    document: TextDocument,
    view: DocumentView,
    search: SearchState,
    reading_size: ReadingSize,
    display_density_scale: u32,
    surface: CpuSurface,
    clipboard: String,
    pointer_anchor: Option<usize>,
    terminal_drag: Option<TerminalDrag>,
    math_cache: MathCache,
    l10_state: L10HostState,
    l12_state: L12HostState,
    completion: Option<Completion>,
    completion_dismissed: Option<(u64, usize)>,
    base_directory: Option<PathBuf>,
    loro_segments: Vec<(Range<usize>, String)>,
    loro_sidecar: Option<(PathBuf, PathBuf)>,
    terminal_streams: HashMap<usize, Vec<u8>>,
    terminal_scroll_offsets: HashMap<usize, usize>,
    attached_terminals: BTreeSet<usize>,
    focused_terminal: Option<usize>,
    terminal_ptys: BTreeMap<usize, PtySession>,
    terminal_events: PtyQueue,
    wake_hook: Option<WakeHook>,
    l10_streams: BTreeMap<usize, StreamSession>,
    l12_streams: BTreeMap<usize, StreamSession>,
    stream_events: StreamQueue,
    hwc: HwcCompositor,
    promoted_blocks: BTreeMap<usize, Rect>,
    clear_scrollback_once: bool,
    dirty: bool,
}

impl ComposerHost {
    pub fn new(text: impl Into<String>, width: u32, height: u32) -> Result<Self, SurfaceError> {
        let surface = CpuSurface::new(width, height)?;
        let reading_size = ReadingSize::default();
        let view = DocumentView::new(scale_for_points(reading_size.points()), ViewColors::default());
        Ok(Self {
            document: TextDocument::new(text),
            view,
            search: SearchState::new(),
            reading_size,
            display_density_scale: 2,
            surface,
            clipboard: String::new(),
            pointer_anchor: None,
            terminal_drag: None,
            math_cache: MathCache::new(),
            l10_state: L10HostState::new(),
            l12_state: L12HostState::new(),
            completion: None,
            completion_dismissed: None,
            base_directory: None,
            loro_segments: Vec::new(),
            loro_sidecar: None,
            terminal_streams: HashMap::new(),
            terminal_scroll_offsets: HashMap::new(),
            attached_terminals: BTreeSet::new(),
            focused_terminal: None,
            terminal_ptys: BTreeMap::new(),
            terminal_events: Arc::new(Mutex::new(Vec::new())),
            wake_hook: None,
            l10_streams: BTreeMap::new(),
            l12_streams: BTreeMap::new(),
            stream_events: Arc::new(Mutex::new(Vec::new())),
            hwc: HwcCompositor::new(CompositionBackend::NativeWindowBlit),
            promoted_blocks: BTreeMap::new(),
            clear_scrollback_once: false,
            dirty: true,
        })
    }

    pub fn document(&self) -> &TextDocument {
        &self.document
    }

    pub fn view(&self) -> &DocumentView {
        &self.view
    }

    pub fn search(&self) -> &SearchState {
        &self.search
    }

    pub fn reading_size(&self) -> ReadingSize {
        self.reading_size
    }

    /// Scale bitmap text for the device's display density so the same reading
    /// size stays legible on 1x, 1.5x, and 2x screens. The density factor is
    /// stored in half-pixel steps so 240 dpi renders at an exact 1.5x.
    pub fn set_display_density(&mut self, dpi: u32) {
        let halves = (dpi.saturating_add(40) / 80).clamp(2, 8);
        if halves != self.display_density_scale {
            self.display_density_scale = halves;
            self.view.set_scale(self.effective_scale());
            self.dirty = true;
        }
    }

    /// Switch between the light and dark colour schemes. The next paint
    /// repaints the viewport and all mounted blocks with the new palette.
    pub fn set_theme(&mut self, theme: Theme) {
        let colors = match theme {
            Theme::Light => ViewColors::light(),
            Theme::Dark => ViewColors::dark(),
        };
        if self.view.colors() != colors {
            self.view.set_colors(colors);
            self.dirty = true;
        }
    }

    pub fn theme(&self) -> Theme {
        self.view.colors().theme
    }

    pub fn clipboard(&self) -> &str {
        &self.clipboard
    }

    /// Replace the internal clipboard, for example with text read from the
    /// platform clipboard before a paste shortcut runs.
    pub fn set_clipboard(&mut self, text: String) {
        self.clipboard = text;
    }

    /// Directory that holds `\formal` verdict ledgers for this document.
    pub fn set_base_directory(&mut self, directory: impl Into<PathBuf>) {
        self.base_directory = Some(directory.into());
        self.dirty = true;
    }

    pub fn base_directory(&self) -> Option<&Path> {
        self.base_directory.as_deref()
    }

    /// Select the Android composition backend the host's plane policy uses.
    /// The default is the CPU blit backend, which never allocates a plane.
    pub fn set_composition_backend(&mut self, backend: CompositionBackend) {
        self.hwc = HwcCompositor::new(backend);
        self.promoted_blocks.clear();
        self.dirty = true;
    }

    /// Overlay planes currently held for unrolled terminal blocks.
    pub fn active_plane_count(&self) -> usize {
        self.hwc.active_plane_count()
    }

    /// Visible unrolled terminal block bodies promoted to overlay planes, in
    /// document order. Pixels come from [`CpuSurface::region_rgba`].
    pub fn overlay_planes(&self) -> Vec<OverlayPlane> {
        self.promoted_blocks
            .iter()
            .map(|(&key, &rect)| OverlayPlane { key, rect })
            .collect()
    }

    /// Load the opt-in `.loro` sidecar for `document_path` under `data_dir` and
    /// mount its `prop:terminal` marks. The sidecar only applies when its text
    /// matches the open document, so stale byte ranges never mount. Returns
    /// true when at least one terminal mark is active.
    pub fn load_loro_sidecar(
        &mut self,
        data_dir: &Path,
        document_path: &Path,
    ) -> Result<bool, String> {
        let doc = mathed_code_tree::load_sidecar(data_dir, document_path)
            .map_err(|error| error.to_string())?;
        let Some(doc) = doc else {
            let changed = !self.loro_segments.is_empty() || self.loro_sidecar.is_some();
            self.loro_segments.clear();
            self.loro_sidecar = None;
            if changed {
                self.dirty = true;
            }
            return Ok(false);
        };
        if doc.text() != self.document.text() {
            self.loro_segments.clear();
            self.loro_sidecar = None;
            self.dirty = true;
            return Err(format!(
                "composer: .loro sidecar does not match {}",
                document_path.display()
            ));
        }
        let segments = doc.terminal_segments();
        let changed = segments != self.loro_segments;
        self.loro_segments = segments;
        self.loro_sidecar = Some((data_dir.to_path_buf(), document_path.to_path_buf()));
        if changed {
            self.dirty = true;
        }
        Ok(!self.loro_segments.is_empty())
    }

    /// Persist a double-tap on a `prop:terminal` block's header tab into the
    /// `.loro` sidecar mark value and repaint. Returns false when the sidecar
    /// is gone or changed under the document.
    fn toggle_loro_rolled_up(&mut self, block: &TerminalBlock) -> bool {
        let Some((data_dir, document_path)) = self.loro_sidecar.clone() else {
            return false;
        };
        let Some(mark_range) = block.loro_mark.clone() else {
            return false;
        };
        let mut doc = match mathed_code_tree::load_sidecar(&data_dir, &document_path) {
            Ok(Some(doc)) => doc,
            Ok(None) => return false,
            Err(error) => {
                log::error!("composer: cannot reload .loro sidecar: {error}");
                return false;
            }
        };
        if doc.text() != self.document.text() {
            return false;
        }
        let Some(value) = doc
            .terminal_segments()
            .into_iter()
            .find(|(range, _)| *range == mark_range)
            .map(|(_, value)| value)
        else {
            return false;
        };
        let Some(updated) = loro_rolled_up_value(&value, !block.rolled_up) else {
            return false;
        };
        if let Err(error) = doc.mark_segment(mark_range, "prop:terminal", &updated) {
            log::error!("composer: cannot update prop:terminal mark: {error}");
            return false;
        }
        if let Err(error) = mathed_code_tree::save_sidecar(&data_dir, &document_path, &doc) {
            log::error!("composer: cannot save .loro sidecar: {error}");
            return false;
        }
        let segments = doc.terminal_segments();
        let changed = segments != self.loro_segments;
        self.loro_segments = segments;
        if changed {
            self.dirty = true;
        }
        changed
    }

    pub fn surface(&self) -> &CpuSurface {
        &self.surface
    }

    /// The pending ASCII-to-Unicode math completion, if the cursor is at the
    /// end of a run inside a `$..$` fence. Nothing is written until a
    /// non-run key commits it or the caller calls `commit_completion`.
    pub fn math_completion(&self) -> Option<&Completion> {
        self.completion.as_ref()
    }

    /// Replace the pending ASCII run with its glyph as one undoable edit.
    pub fn commit_completion(&mut self) -> bool {
        let Some(completion) = self.completion.take() else {
            return false;
        };
        self.completion_dismissed = None;
        self.edit_document(|document| {
            document.replace_range(completion.replace.clone(), &completion.with);
        })
    }

    /// Drop the pending completion without editing. Returns true when there
    /// was one. A new edit or caret position lets completion resume.
    pub fn cancel_completion(&mut self) -> bool {
        let pending = self.completion.take().is_some();
        if pending {
            self.completion_dismissed =
                Some((self.document.revision(), self.document.cursor()));
            self.dirty = true;
        }
        pending
    }

    /// Recompute the pending completion against the current text and cursor.
    fn refresh_completion(&mut self) {
        let key = (self.document.revision(), self.document.cursor());
        if self
            .completion_dismissed
            .is_some_and(|dismissed| dismissed != key)
        {
            self.completion_dismissed = None;
        }
        let next = if self.search.is_active()
            || self.completion_dismissed == Some(key)
            || self.document.selection().is_some()
        {
            None
        } else {
            completion_at(self.document.text(), self.document.cursor())
        };
        if self.completion != next {
            self.completion = next;
            self.dirty = true;
        }
    }

    /// Insert typed text, or append it to the search query while the search
    /// bar is active. Returns true when the state changed.
    pub fn handle_text(&mut self, text: &str) -> bool {
        if text.is_empty() {
            return false;
        }
        if self.search.is_active() {
            let mut query = self.search.query().to_string();
            query.push_str(text);
            return self.replace_query(query);
        }
        if let Some(focused) = self.focused_terminal {
            if self.terminal_ptys.contains_key(&focused) {
                return self.write_terminal_input(text.as_bytes());
            }
            self.focused_terminal = None;
        }
        // A non-run character (`-> ` becomes `→ `) commits the pending glyph
        // before inserting itself; a run character extends the ASCII run.
        let extends_run = text.chars().next().is_some_and(is_run_char);
        let mut changed = false;
        if !extends_run {
            changed |= self.commit_completion();
        }
        changed |= self.edit_document(|document| document.insert(text));
        self.refresh_completion();
        changed
    }

    /// Apply an editing or navigation key. Returns true when the state
    /// changed.
    pub fn handle_key(&mut self, key: Key, shift: bool) -> bool {
        if self.search.is_active() {
            match key {
                Key::Backspace => return self.pop_query_char(),
                Key::Enter => return self.step_search(),
                Key::Delete => return false,
                _ => {}
            }
        }
        if let Some(focused) = self.focused_terminal {
            if self.terminal_ptys.contains_key(&focused) {
                return self.write_terminal_input(terminal_key_bytes(key));
            }
            self.focused_terminal = None;
        }
        match key {
            Key::Enter => {
                let committed = self.commit_completion();
                let inserted = self.edit_document(|document| document.insert("\n"));
                self.refresh_completion();
                committed || inserted
            }
            Key::Backspace => self.edit_document(|document| document.delete_backward()),
            Key::Delete => self.edit_document(|document| document.delete_forward()),
            Key::Left => self.edit_document(|document| document.move_left(shift)),
            Key::Right => self.edit_document(|document| document.move_right(shift)),
            Key::Up => self.edit_document(|document| document.move_line_up(shift)),
            Key::Down => self.edit_document(|document| document.move_line_down(shift)),
            Key::WordLeft => self.edit_document(|document| document.move_word_left(shift)),
            Key::WordRight => self.edit_document(|document| document.move_word_right(shift)),
            Key::Home => self.edit_document(|document| document.move_line_start(shift)),
            Key::End => self.edit_document(|document| document.move_line_end(shift)),
        }
    }

    /// Apply a shortcut. Returns true when the state changed.
    pub fn handle_shortcut(&mut self, shortcut: Shortcut) -> bool {
        if !self.search.is_active()
            && let Some(focused) = self.focused_terminal
        {
            if self.terminal_ptys.contains_key(&focused) {
                match shortcut {
                    Shortcut::Paste => {
                        let text = self.clipboard.clone();
                        if text.is_empty() {
                            return false;
                        }
                        let normalized = text.replace('\n', "\r");
                        return self.write_terminal_input(normalized.as_bytes());
                    }
                    Shortcut::DismissSearch if self.completion.is_none() => {
                        return self.write_terminal_input(b"\x1b");
                    }
                    Shortcut::Copy | Shortcut::Cut => return false,
                    _ => {}
                }
            } else {
                self.focused_terminal = None;
            }
        }
        match shortcut {
            Shortcut::Copy => match self.document.copy() {
                Some(text) => {
                    self.clipboard = text;
                    false
                }
                None => false,
            },
            Shortcut::Cut => match self.document.cut() {
                Some(text) => {
                    self.clipboard = text;
                    self.dirty = true;
                    true
                }
                None => false,
            },
            Shortcut::Paste => {
                let text = self.clipboard.clone();
                if text.is_empty() {
                    return false;
                }
                self.edit_document(|document| document.paste(&text))
            }
            Shortcut::Undo => self.edit_document(|document| {
                document.undo();
            }),
            Shortcut::Redo => self.edit_document(|document| {
                document.redo();
            }),
            Shortcut::SelectAll => {
                let before = self.document.selected_range();
                let len = self.document.text().len();
                self.document.select_range(0, len);
                let changed = self.document.selected_range() != before;
                if changed {
                    self.dirty = true;
                }
                self.refresh_completion();
                changed
            }
            Shortcut::OpenSearch => {
                if self.search.is_active() {
                    return false;
                }
                self.search.open();
                self.dirty = true;
                self.refresh_completion();
                true
            }
            Shortcut::NextMatch => self.step_search(),
            Shortcut::DismissSearch => {
                if self.cancel_completion() {
                    return true;
                }
                if !self.search.is_active() {
                    return false;
                }
                self.search.dismiss();
                self.dirty = true;
                self.refresh_completion();
                true
            }
            Shortcut::ZoomIn => self.adjust_reading_size(1),
            Shortcut::ZoomOut => self.adjust_reading_size(-1),
            Shortcut::ResetZoom => {
                let before = self.reading_size.points();
                self.reading_size.reset();
                self.apply_reading_size_change(before)
            }
        }
    }

    /// Place the cursor from a tap point and remember the drag anchor.
    /// Returns true when the state changed.
    pub fn pointer_down(&mut self, x: i32, y: i32) -> bool {
        if self.click_image_button(x, y).is_some() {
            return true;
        }
        let header_trigger = {
            let blocks = self.region_blocks();
            let math_blocks = self.math_blocks();
            let header = self.view.block_header_at(
                x,
                y,
                &self.document,
                self.surface.width(),
                &blocks,
                &math_blocks,
            );
            header.and_then(|block_index| {
                let block = blocks.get(block_index)?;
                (block.mode == RegionMode::Pty).then_some(block.source.start)
            })
        };
        if let Some(key) = header_trigger {
            // A single tap on a `mode=pty` header is the explicit user trigger
            // that attaches a live shell; passive blocks never spawn.
            if !self.attached_terminals.contains(&key) {
                match self.start_terminal_pty(key) {
                    Ok(()) => self.focused_terminal = Some(key),
                    Err(error) => {
                        log::warn!("composer: cannot start PTY for block {key}: {error}");
                    }
                }
            }
            return true;
        }
        if let Some((key, offset)) = self.terminal_body_at(x, y) {
            // A drag inside a terminal grid scrolls its scrollback; it must not
            // select or edit the hidden marker source.
            self.focused_terminal = self
                .attached_terminals
                .contains(&key)
                .then_some(key);
            self.pointer_anchor = None;
            self.terminal_drag = Some(TerminalDrag {
                key,
                start_y: y,
                start_offset: offset,
            });
            return false;
        }
        self.focused_terminal = None;
        self.terminal_drag = None;
        let offset = self.tap_offset(x, y);
        self.pointer_anchor = Some(offset);
        self.edit_document(|document| document.set_cursor(offset))
    }

    /// Opening byte offset and current scrollback offset of the terminal block
    /// whose grid rows contain a point.
    fn terminal_body_at(&mut self, x: i32, y: i32) -> Option<(usize, usize)> {
        let blocks = self.region_blocks();
        let math_blocks = self.math_blocks();
        let index = self.view.block_body_at(
            x,
            y,
            &self.document,
            self.surface.width(),
            &blocks,
            &math_blocks,
        )?;
        let block = blocks.get(index)?;
        Some((block.source.start, block.region.scrollback_offset()))
    }

    /// Hit-test a tap on a rendered L10 image block against its buttons. A hit
    /// activates the button and stops the tap from placing the caret inside
    /// the block's fence source.
    fn click_image_button(&mut self, x: i32, y: i32) -> Option<NodeId> {
        let blocks = self.region_blocks();
        let math_blocks = self.math_blocks();
        let (image_index, relative_x, relative_y) = self.view.image_block_point_at(
            x,
            y,
            &self.document,
            self.surface.width(),
            &blocks,
            &math_blocks,
        )?;
        let source = math_blocks.get(image_index)?.source.clone();
        let text = self.document.text().to_string();
        let spec = l10_blocks_from_document(&text)
            .into_iter()
            .find(|spec| spec.source == source)?;
        let scale = self.view.scale();
        let line_height = crate::text::line_height(scale);
        let colors = self.view.colors();
        let pad = scale.pixels(crate::view::PADDING).saturating_mul(2);
        let usable_width = self.surface.width().saturating_sub(pad).max(1);
        let clicked = click_l10_button(
            &mut self.l10_state,
            spec.source.start,
            &spec,
            usable_width,
            scale,
            line_height,
            colors,
            &mut self.math_cache,
            relative_x,
            relative_y,
        )?;
        self.dirty = true;
        Some(clicked)
    }

    /// Extend the selection from the last press point to a drag point, or
    /// scroll a terminal block's scrollback when the drag started on its grid.
    pub fn pointer_drag(&mut self, x: i32, y: i32) -> bool {
        if let Some(drag) = self.terminal_drag {
            let blocks = self.region_blocks();
            let Some(block) = blocks.iter().find(|block| block.source.start == drag.key) else {
                self.terminal_drag = None;
                return false;
            };
            let line_height = crate::text::line_height(self.view.scale()).max(1) as i32;
            let delta = (y - drag.start_y) / line_height;
            let limit = block.region.scrollback_len() as isize;
            let next = (drag.start_offset as isize + delta as isize).clamp(0, limit) as usize;
            if next == block.region.scrollback_offset() {
                return false;
            }
            self.terminal_scroll_offsets.insert(drag.key, next);
            self.dirty = true;
            return true;
        }
        let Some(anchor) = self.pointer_anchor else {
            return false;
        };
        let offset = self.tap_offset(x, y);
        let before_range = self.document.selected_range();
        let before_cursor = self.document.cursor();
        self.document.select_range(anchor, offset);
        let changed = self.document.selected_range() != before_range
            || self.document.cursor() != before_cursor;
        if changed {
            self.dirty = true;
        }
        self.refresh_completion();
        changed
    }

    /// End a pointer press or drag.
    pub fn pointer_up(&mut self) {
        self.pointer_anchor = None;
        self.terminal_drag = None;
    }

    /// Double-tap: toggle a terminal block's header tab, or select the word
    /// at a point.
    pub fn double_tap(&mut self, x: i32, y: i32) -> bool {
        let blocks = self.region_blocks();
        let math_blocks = self.math_blocks();
        let header = self.view.block_header_at(
            x,
            y,
            &self.document,
            self.surface.width(),
            &blocks,
            &math_blocks,
        );
        if let Some(block_index) = header {
            let Some(block) = blocks.get(block_index) else {
                return false;
            };
            if block.loro {
                return self.toggle_loro_rolled_up(block);
            }
            let toggle = crate::terminal_region::rolled_up_toggle(self.document.text(), block);
            if let Some((range, replacement)) = toggle {
                return self.edit_document(|document| {
                    document.replace_range(range, &replacement);
                });
            }
            return false;
        }
        let image_header = self.view.image_block_header_at(
            x,
            y,
            &self.document,
            self.surface.width(),
            &blocks,
            &math_blocks,
        );
        if let Some(image_index) = image_header {
            if let Some(source_start) = math_blocks
                .get(image_index)
                .map(|block| block.source.start)
            {
                if let Some(toggle) = self.l10_fence_toggle(source_start) {
                    return toggle;
                }
            }
        }
        let offset = self.tap_offset(x, y);
        self.edit_document(|document| document.double_tap(offset))
    }

    fn l10_fence_toggle(&mut self, source_start: usize) -> Option<bool> {
        let text = self.document.text();
        let spec = l10_blocks_from_document(text)
            .into_iter()
            .find(|spec| spec.source.start == source_start)?;
        let line_end = text
            .get(source_start..)?
            .find('\n')
            .map(|offset| source_start + offset)
            .unwrap_or(text.len());
        let line = text.get(source_start..line_end)?;
        let indent_len = line.len() - line.trim_start().len();
        let fence_len = line[indent_len..]
            .chars()
            .take_while(|character| *character == '`' || *character == '~')
            .count();
        let (prefix, info) = line.split_at(indent_len + fence_len);
        let replacement_info =
            host_protocol::l10::with_l10_rolled_up(info.trim_start(), !spec.rolled_up)?;
        let replacement = format!("{prefix} {replacement_info}");
        let cursor_before = self.document.cursor();
        let removed_len = line_end.saturating_sub(source_start);
        let inserted_len = replacement.len();
        let changed = self.edit_document(|document| {
            let changed = document.replace_range(source_start..line_end, &replacement);
            if changed {
                let cursor = if cursor_before <= source_start {
                    cursor_before
                } else if cursor_before >= line_end {
                    cursor_before - removed_len + inserted_len
                } else {
                    source_start + inserted_len
                };
                document.set_cursor(cursor);
            }
        });
        Some(changed)
    }

    /// Triple-tap: select the line at a point.
    pub fn triple_tap(&mut self, x: i32, y: i32) -> bool {
        let offset = self.tap_offset(x, y);
        self.edit_document(|document| document.triple_tap(offset))
    }

    fn tap_offset(&mut self, x: i32, y: i32) -> usize {
        let blocks = self.region_blocks();
        let math_blocks = self.math_blocks();
        self.view.offset_at_with_blocks_and_math(
            x,
            y,
            &self.document,
            self.surface.width(),
            &blocks,
            &math_blocks,
        )
    }

    /// Repaint the view when something changed. Returns true when a paint
    /// happened.
    pub fn render(&mut self) -> bool {
        if !self.dirty {
            return false;
        }
        let blocks = self.region_blocks();
        let math_blocks = self.math_blocks();
        self.view.scroll_to_cursor_with_blocks_and_math(
            &self.document,
            self.surface.width(),
            self.surface.height(),
            &blocks,
            &math_blocks,
        );
        self.view.paint_with_blocks_and_math(
            &mut self.surface,
            &self.document,
            Some(&self.search),
            &blocks,
            &math_blocks,
        );
        if let Some(completion) = self.completion.clone() {
            let scale = self.view.scale();
            let line_height = crate::text::line_height(scale);
            let color = self.view.colors().text;
            let preview = self
                .math_cache
                .render(&completion.with, FormulaStyle::Inline, line_height.max(1), color)
                .cloned();
            if let Some(formula) = preview {
                self.view.paint_completion_preview(
                    &mut self.surface,
                    &self.document,
                    completion.replace.clone(),
                    &blocks,
                    &math_blocks,
                    &formula,
                );
            }
        }
        self.sync_block_planes();
        self.dirty = false;
        true
    }

    /// Promote visible unrolled terminal block bodies into the bounded overlay
    /// plane budget. Blocks that scroll out, roll up, or leave the document
    /// release their plane.
    fn sync_block_planes(&mut self) {
        let width = self.surface.width();
        let height = self.surface.height();
        let mut candidates: Vec<(usize, Rect)> = self
            .view
            .painted_block_rects()
            .into_iter()
            .filter(|painted| {
                let rect = painted.rect;
                rect.width > 0
                    && rect.height > 0
                    && rect.x >= 0
                    && rect.y >= 0
                    && (rect.x as u32).saturating_add(rect.width) <= width
                    && (rect.y as u32).saturating_add(rect.height) <= height
            })
            .map(|painted| (painted.key, painted.rect))
            .collect();
        candidates.sort_by_key(|(key, _)| *key);
        let stale: Vec<usize> = self
            .promoted_blocks
            .keys()
            .copied()
            .filter(|key| !candidates.iter().any(|(candidate, _)| candidate == key))
            .collect();
        for key in stale {
            self.hwc.roll_up(SurfaceId(key as u64));
            self.promoted_blocks.remove(&key);
        }
        for (key, rect) in candidates {
            if self.hwc.place(SurfaceId(key as u64)) == Placement::OverlayPlane {
                self.promoted_blocks.insert(key, rect);
            }
        }
    }

    /// Terminal blocks for the current document and viewport width. The
    /// blocks are rebuilt from the text on each repaint so edits never leave a
    /// stale region behind, then any attached live stream feeds on top.
    fn region_blocks(&mut self) -> Vec<TerminalBlock> {
        let cols = self
            .view
            .columns_for_width(self.surface.width())
            .unwrap_or(DEFAULT_REGION_COLS);
        let text = self.document.text().to_string();
        let mut blocks = blocks_from_document(&text, cols, DEFAULT_REGION_ROWS);
        let loro_blocks =
            blocks_from_loro_segments(&text, &self.loro_segments, cols, DEFAULT_REGION_ROWS);
        for loro in loro_blocks {
            // Canonical `.md` marker spans and sidecar marks must not mount the
            // same text twice; the marker block wins when they overlap.
            let overlaps = blocks.iter().any(|block| {
                block.source.start < loro.source.end && loro.source.start < block.source.end
            });
            if !overlaps {
                blocks.push(loro);
            }
        }
        blocks.sort_by_key(|block| block.source.start);
        let mut present = Vec::with_capacity(blocks.len());
        for block in &mut blocks {
            present.push(block.source.start);
            let key = block.source.start;
            block.attached = self.attached_terminals.contains(&key);
            if block.rolled_up {
                // A rolled-up block pauses redraws and drops its stream bytes
                // so the plane and scrollback memory go back to the host.
                self.terminal_streams.remove(&key);
                self.terminal_scroll_offsets.remove(&key);
                continue;
            }
            if let Some(bytes) = self.terminal_streams.get(&key) {
                block.region.feed_bytes(bytes);
            }
            if let Some(offset) = self.terminal_scroll_offsets.get(&key) {
                block.region.set_scrollback_offset(*offset);
            }
            if self.clear_scrollback_once {
                block.region.clear_scrollback();
            }
        }
        if self.clear_scrollback_once {
            self.clear_scrollback_once = false;
            self.terminal_scroll_offsets.clear();
        }
        self.terminal_streams
            .retain(|key, _| present.contains(key));
        self.terminal_scroll_offsets
            .retain(|key, _| present.contains(key));
        let stale: Vec<usize> = self
            .terminal_ptys
            .keys()
            .copied()
            .filter(|key| !present.contains(key))
            .collect();
        for key in stale {
            self.stop_terminal_pty(key);
        }
        blocks
    }

    /// Numbered citation labels for the document, in document order.
    pub fn citation_labels(&self) -> Vec<CitationLabel> {
        scan_citation_labels(self.document.text())
    }

    /// Cross-reference labels for the document, in document order.
    pub fn reference_labels(&self) -> Vec<ReferenceLabel> {
        scan_reference_labels(self.document.text())
    }

    /// Bibliography statement labels for the document, in document order.
    pub fn bibliography_labels(&self) -> Vec<BibliographyLabel> {
        scan_bibliography_labels(self.document.text())
    }

    /// Opening byte offsets of the terminal blocks in the document.
    pub fn terminal_keys(&mut self) -> Vec<usize> {
        self.region_blocks()
            .into_iter()
            .map(|block| block.source.start)
            .collect()
    }

    /// Feed live bytes to the terminal block at `key`. Only blocks that declare
    /// `mode=pty` or `mode=l9` accept a stream; passive blocks keep their static
    /// document bytes and need no subprocess. Returns an error when no block
    /// starts at `key` or the block is passive.
    pub fn feed_terminal_output(&mut self, key: usize, bytes: &[u8]) -> Result<(), String> {
        let blocks = self.region_blocks();
        let Some(block) = blocks.iter().find(|block| block.source.start == key) else {
            return Err(format!("composer: no terminal block starts at byte {key}"));
        };
        if block.mode == RegionMode::Passive {
            return Err(format!(
                "composer: terminal block at byte {key} is passive; set mode=pty or mode=l9 to attach a stream"
            ));
        }
        let stream = self.terminal_streams.entry(key).or_default();
        stream.extend_from_slice(bytes);
        if stream.len() > MAX_LIVE_STREAM_BYTES {
            let excess = stream.len() - MAX_LIVE_STREAM_BYTES;
            stream.drain(..excess);
        }
        self.dirty = true;
        Ok(())
    }

    /// Install the callback a background reader thread calls after it queues
    /// output, so the platform loop wakes from `poll_events` to paint it.
    pub fn set_wake_hook(&mut self, hook: Option<WakeHook>) {
        self.wake_hook = hook;
    }

    /// Attach a live shell to the `mode=pty` block at `key`. This is the
    /// explicit user-triggered step: bytes then arrive through the PTY reader
    /// thread and typed input routes to the shell while the block has focus.
    pub fn start_terminal_pty(&mut self, key: usize) -> Result<(), String> {
        if self.terminal_ptys.contains_key(&key) {
            return Ok(());
        }
        let blocks = self.region_blocks();
        let Some(block) = blocks.iter().find(|block| block.source.start == key) else {
            return Err(format!("composer: no terminal block starts at byte {key}"));
        };
        if block.mode != RegionMode::Pty {
            return Err(format!(
                "composer: terminal block at byte {key} does not declare mode=pty"
            ));
        }
        let cols = block.region.cols();
        let rows = block.region.rows();
        let session = PtySession::spawn(
            key,
            cols,
            rows,
            crate::pty::shell_path(),
            self.terminal_events.clone(),
            self.wake_hook.clone(),
        )?;
        self.terminal_ptys.insert(key, session);
        self.attached_terminals.insert(key);
        self.dirty = true;
        Ok(())
    }

    /// End the live PTY attached to the block at `key`, if any, and clear its
    /// focus.
    pub fn stop_terminal_pty(&mut self, key: usize) {
        let removed = self.terminal_ptys.remove(&key).is_some();
        let detached = self.attached_terminals.remove(&key);
        if self.focused_terminal == Some(key) {
            self.focused_terminal = None;
        }
        if removed || detached {
            self.dirty = true;
        }
    }

    /// Stop every attached PTY and stream, for example when the activity is
    /// destroyed.
    pub fn shutdown_terminals(&mut self) {
        let keys: Vec<usize> = self.terminal_ptys.keys().copied().collect();
        for key in keys {
            self.stop_terminal_pty(key);
        }
        self.attached_terminals.clear();
        self.focused_terminal = None;
        self.shutdown_streams();
    }

    /// Drain PTY output and exit events into the terminal blocks and repaint.
    /// Output for rolled-up blocks is dropped so they stay paused and silent.
    /// Returns true when the view or attachment state changed.
    pub fn pump_terminal_output(&mut self) -> bool {
        let events = match self.terminal_events.lock() {
            Ok(mut queued) => std::mem::take(&mut *queued),
            Err(_) => {
                log::error!("composer: the terminal event queue is poisoned");
                return false;
            }
        };
        if events.is_empty() {
            return false;
        }
        let states: BTreeMap<usize, bool> = self
            .region_blocks()
            .into_iter()
            .map(|block| (block.source.start, block.rolled_up))
            .collect();
        let mut changed = false;
        for event in events {
            match event {
                PtyEvent::Output { key, bytes } => {
                    match states.get(&key) {
                        Some(true) => continue,
                        Some(false) => match self.feed_terminal_output(key, &bytes) {
                            Ok(()) => changed = true,
                            Err(error) => {
                                log::debug!("composer: dropping PTY output for block {key}: {error}");
                                self.stop_terminal_pty(key);
                            }
                        },
                        None => self.stop_terminal_pty(key),
                    }
                }
                PtyEvent::Exited { key } => {
                    let removed = self.terminal_ptys.remove(&key).is_some();
                    self.attached_terminals.remove(&key);
                    if self.focused_terminal == Some(key) {
                        self.focused_terminal = None;
                    }
                    if removed {
                        self.dirty = true;
                        changed = true;
                    }
                }
            }
        }
        changed
    }

    /// True when a live PTY is attached to the block at `key`.
    pub fn terminal_pty_attached(&self, key: usize) -> bool {
        self.attached_terminals.contains(&key)
    }

    /// The terminal block that currently receives keyboard input, if any.
    pub fn focused_terminal(&self) -> Option<usize> {
        self.focused_terminal
    }

    fn write_terminal_input(&mut self, bytes: &[u8]) -> bool {
        let Some(key) = self.focused_terminal else {
            return false;
        };
        let Some(session) = self.terminal_ptys.get_mut(&key) else {
            self.focused_terminal = None;
            return false;
        };
        match session.write_input(bytes) {
            Ok(written) => written > 0,
            Err(error) => {
                log::warn!("composer: terminal input failed for block {key}: {error}");
                self.stop_terminal_pty(key);
                false
            }
        }
    }

    /// Scrollback lines a terminal block currently holds, including live
    /// stream output, or `None` when no block starts at `key`.
    pub fn terminal_scrollback_len(&mut self, key: usize) -> Option<usize> {
        self.region_blocks()
            .into_iter()
            .find(|block| block.source.start == key)
            .map(|block| block.region.scrollback_len())
    }

    /// Scroll a terminal block's view by `delta` lines (positive = older) and
    /// repaint when the offset changes. Returns false when clamped at an edge.
    pub fn scroll_terminal(&mut self, key: usize, delta: isize) -> Result<bool, String> {
        let blocks = self.region_blocks();
        let Some(block) = blocks.iter().find(|block| block.source.start == key) else {
            return Err(format!("composer: no terminal block starts at byte {key}"));
        };
        let current = block.region.scrollback_offset();
        let limit = block.region.scrollback_len() as isize;
        let next = (current as isize + delta).clamp(0, limit) as usize;
        if next == current {
            return Ok(false);
        }
        self.terminal_scroll_offsets.insert(key, next);
        self.dirty = true;
        Ok(true)
    }

    /// Current scrollback offset of the terminal block at `key`.
    pub fn terminal_scrollback_offset(&mut self, key: usize) -> Option<usize> {
        self.region_blocks()
            .into_iter()
            .find(|block| block.source.start == key)
            .map(|block| block.region.scrollback_offset())
    }

    /// Text of one visible grid row of the terminal block at `key`.
    pub fn terminal_visible_row(&mut self, key: usize, row: usize) -> Option<String> {
        self.region_blocks()
            .into_iter()
            .find(|block| block.source.start == key)
            .map(|block| block.region.visible_row_text(row))
    }

    /// Image blocks for the current document and reading size: rasterized
    /// display math and mounted L10 trees. A block that contains the cursor
    /// stays as raw source so the caret reveals its text (cursor-touch
    /// concealment).
    pub(crate) fn math_blocks(&mut self) -> Vec<MathBlock> {
        let scale = self.view.scale();
        let line_height = crate::text::line_height(scale);
        let font_px = line_height.saturating_mul(2);
        let colors = self.view.colors();
        let text = self.document.text();
        let l10_specs = l10_blocks_from_document(text);
        let l10_keys: Vec<usize> = l10_specs.iter().map(|spec| spec.source.start).collect();
        self.l10_state.retain_keys(&l10_keys);
        let l12_specs = l12_blocks_from_document(text);
        let l12_keys: Vec<usize> = l12_specs
            .iter()
            .map(|spec| spec.source.start)
            .collect();
        self.l12_state.retain_keys(&l12_keys);
        // A stream whose fence was edited away ends with its block.
        self.l10_streams.retain(|key, _| l10_keys.contains(key));
        self.l12_streams.retain(|key, _| l12_keys.contains(key));
        let cursor = self.document.cursor();
        let mut blocks: Vec<MathBlock> = math_blocks_from_document(
            text,
            font_px,
            line_height,
            colors.text,
            &mut self.math_cache,
        )
        .into_iter()
        .filter(|block| !block.source.contains(&cursor))
        .collect();
        let inline_blocks = inline_math_blocks_from_document(
            text,
            line_height.max(1),
            colors.text,
            &mut self.math_cache,
        );
        blocks.extend(
            inline_blocks
                .into_iter()
                .filter(|block| !block.source.contains(&cursor)),
        );
        let pad = scale.pixels(crate::view::PADDING).saturating_mul(2);
        let usable_width = self.surface.width().saturating_sub(pad).max(1);
        let l10_blocks = l10_image_blocks(
            text,
            &self.l10_state,
            usable_width,
            scale,
            line_height,
            colors,
            &mut self.math_cache,
        );
        blocks.extend(
            l10_blocks
                .into_iter()
                .filter(|block| !block.source.contains(&cursor)),
        );
        let l12_blocks = l12_image_blocks(
            text,
            &self.l12_state,
            usable_width,
            scale,
            line_height,
            colors,
        );
        blocks.extend(
            l12_blocks
                .into_iter()
                .filter(|block| !block.source.contains(&cursor)),
        );
        blocks.extend(formal_image_blocks(
            text,
            self.base_directory.as_deref(),
            usable_width,
            scale,
            line_height,
            colors,
        ));
        blocks.sort_by_key(|block| block.source.start);
        blocks
    }

    /// Opening byte offsets of the `l12` fenced blocks in the document.
    pub fn l12_keys(&self) -> Vec<usize> {
        l12_blocks_from_document(self.document.text())
            .into_iter()
            .map(|spec| spec.source.start)
            .collect()
    }

    /// Pixel size of the accepted L12 texture for the block at `key`.
    pub fn l12_texture_dims(&self, key: usize) -> Option<(u32, u32)> {
        self.l12_state
            .texture(key)
            .map(|texture| (texture.width, texture.height))
    }

    /// The last L12 refusal for the block at `key`.
    pub fn l12_refusal(&self, key: usize) -> Option<&str> {
        self.l12_state.refusal(key)
    }

    /// Feed one GPU worker response frame to the L12 block at `key` and
    /// repaint. A bad frame stores a refusal and keeps the previous texture.
    pub fn feed_l12_frame(&mut self, key: usize, frame: &[u8]) -> Result<(), String> {
        let text = self.document.text();
        let Some(spec) = l12_blocks_from_document(text)
            .into_iter()
            .find(|spec| spec.source.start == key)
        else {
            return Err(format!("LFI-7156: no l12 fence starts at byte {key}"));
        };
        let result = feed_l12_frame_state(&mut self.l12_state, &spec, frame);
        self.dirty = true;
        result
    }

    /// Attach the read end of a pipe or socket as a framed stream feeding the
    /// `l10` fence at `key`. The host owns `read_fd` once this function is
    /// called and closes it on every path. Returns an error when no `l10`
    /// fence starts at `key`.
    pub fn attach_l10_stream(
        &mut self,
        key: usize,
        read_fd: std::os::fd::RawFd,
    ) -> Result<(), String> {
        if !self.l10_keys().contains(&key) {
            crate::stream::close_descriptor(read_fd);
            return Err(format!("composer: no l10 fence starts at byte {key}"));
        }
        self.attach_stream(StreamTarget::L10, key, read_fd)
    }

    /// Attach the read end of a pipe or socket as a framed stream feeding the
    /// `l12` fence at `key`. The host owns `read_fd` once this function is
    /// called and closes it on every path. Returns an error when no `l12`
    /// fence starts at `key`.
    pub fn attach_l12_stream(
        &mut self,
        key: usize,
        read_fd: std::os::fd::RawFd,
    ) -> Result<(), String> {
        if !self.l12_keys().contains(&key) {
            crate::stream::close_descriptor(read_fd);
            return Err(format!("composer: no l12 fence starts at byte {key}"));
        }
        self.attach_stream(StreamTarget::L12, key, read_fd)
    }

    fn attach_stream(
        &mut self,
        target: StreamTarget,
        key: usize,
        read_fd: std::os::fd::RawFd,
    ) -> Result<(), String> {
        let session = StreamSession::spawn(
            target,
            key,
            read_fd,
            self.stream_events.clone(),
            self.wake_hook.clone(),
        )?;
        // Replacing a live stream drops its session, which stops the old
        // reader before the new one is recorded.
        match target {
            StreamTarget::L10 => {
                self.l10_streams.insert(key, session);
            }
            StreamTarget::L12 => {
                self.l12_streams.insert(key, session);
            }
        }
        self.dirty = true;
        Ok(())
    }

    /// True when a live stream is attached to the block at `key`.
    pub fn stream_attached(&self, target: StreamTarget, key: usize) -> bool {
        match target {
            StreamTarget::L10 => self.l10_streams.contains_key(&key),
            StreamTarget::L12 => self.l12_streams.contains_key(&key),
        }
    }

    /// Stop every attached stream, for example when the activity is destroyed.
    pub fn shutdown_streams(&mut self) {
        self.l10_streams.clear();
        self.l12_streams.clear();
    }

    /// Drain stream reader events into the L10 and L12 blocks and repaint. A
    /// closed stream with an error stores a refusal in its block and keeps the
    /// previous mount or texture. Returns true when block state changed.
    pub fn pump_stream_output(&mut self) -> bool {
        let events = match self.stream_events.lock() {
            Ok(mut queued) => std::mem::take(&mut *queued),
            Err(_) => {
                log::error!("composer: the stream event queue is poisoned");
                return false;
            }
        };
        if events.is_empty() {
            return false;
        }
        let mut changed = false;
        for event in events {
            match event {
                StreamEvent::Frame {
                    target,
                    key,
                    payload,
                } => {
                    let result = match target {
                        StreamTarget::L10 => self.feed_l10_bytes(key, &payload),
                        StreamTarget::L12 => self.feed_l12_frame(key, &payload),
                    };
                    if let Err(error) = result {
                        log::debug!(
                            "composer: refusing stream frame for block {key}: {error}"
                        );
                    }
                    changed = true;
                }
                StreamEvent::Closed {
                    target,
                    key,
                    error,
                } => {
                    let removed = match target {
                        StreamTarget::L10 => self.l10_streams.remove(&key).is_some(),
                        StreamTarget::L12 => self.l12_streams.remove(&key).is_some(),
                    };
                    if let Some(message) = error {
                        log::warn!(
                            "composer: stream for block {key} closed with an error: {message}"
                        );
                        match target {
                            StreamTarget::L10 => self.l10_state.refuse(key, message),
                            StreamTarget::L12 => self.l12_state.refuse(key, message),
                        }
                        changed = true;
                    }
                    if removed {
                        changed = true;
                    }
                }
            }
        }
        changed
    }

    /// Scale of the current reading size, in surface pixels per bitmap font
    /// pixel.
    pub fn view_scale(&self) -> TextScale {
        self.view.scale()
    }

    /// Opening byte offsets of the `l10` fenced blocks in the document.
    pub fn l10_keys(&self) -> Vec<usize> {
        l10_blocks_from_document(self.document.text())
            .into_iter()
            .map(|spec| spec.source.start)
            .collect()
    }

    /// The current mounted L10 tree for the block at `key`.
    pub fn l10_mount(&self, key: usize) -> Option<Mount> {
        self.l10_state.mount(key).cloned()
    }

    /// The last L10 refusal for the block at `key`.
    pub fn l10_refusal(&self, key: usize) -> Option<&str> {
        self.l10_state.refusal(key)
    }

    /// The last clicked L10 button node id for the block at `key`.
    pub fn l10_last_clicked_button(&self, key: usize) -> Option<NodeId> {
        self.l10_state.last_clicked_button(key)
    }

    /// Feed one decoded L10 frame to the block at `key` and repaint.
    pub fn feed_l10_message(&mut self, key: usize, message: &Message) -> Result<(), String> {
        let result = feed_l10_message(&mut self.l10_state, key, message, &tier0_policy());
        self.dirty = true;
        result
    }

    /// Feed one framed L9 TLV payload to the block at `key` and repaint.
    pub fn feed_l10_bytes(&mut self, key: usize, bytes: &[u8]) -> Result<(), String> {
        let result = feed_l10_bytes(&mut self.l10_state, key, bytes, &tier0_policy());
        self.dirty = true;
        result
    }

    /// Drain the Mode A ring page into the block at `key` and repaint.
    pub fn feed_l10_ring(
        &mut self,
        key: usize,
        arena: &mut [u8],
        layout: RingLayout,
        generation: u64,
    ) -> Result<usize, String> {
        let result = feed_l10_ring(
            &mut self.l10_state,
            key,
            arena,
            layout,
            generation,
            &tier0_policy(),
        );
        self.dirty = true;
        result
    }

    /// Render if needed, then copy damaged tiles into `window`. Returns
    /// `None` when idle.
    pub fn present(&mut self, window: &mut [u8]) -> Result<Option<PresentedFrame>, SurfaceError> {
        self.render();
        self.surface.present_into(window)
    }

    /// Render if needed, then copy damaged tiles into a window buffer with an
    /// explicit row pitch and channel order (`ANativeWindow` uses RGBA).
    pub fn present_with(
        &mut self,
        window: &mut [u8],
        stride: usize,
        order: PixelOrder,
    ) -> Result<Option<PresentedFrame>, SurfaceError> {
        self.render();
        self.surface.present_into_with(window, stride, order)
    }

    /// Mark the whole view for repaint, for example when a new window surface
    /// arrives and the previous presented damage is gone.
    pub fn invalidate(&mut self) {
        self.dirty = true;
    }

    /// Drop retained formula bitmaps when the platform reports memory
    /// pressure. The surface keeps its last frame; the next edit re-rasterizes
    /// only the formulas it needs.
    pub fn trim_memory(&mut self) {
        self.math_cache.trim_memory();
        self.l12_state.trim_textures();
        self.clear_scrollback_once = true;
        // Release overlay planes; the next repaint re-promotes visible blocks.
        self.hwc.release_all();
        self.promoted_blocks.clear();
    }

    /// Number of rendered formulas currently cached.
    pub fn cached_formula_count(&self) -> usize {
        self.math_cache.len()
    }

    /// Resize the viewport and mark the view dirty.
    pub fn resize(&mut self, width: u32, height: u32) -> Result<(), SurfaceError> {
        self.surface.resize(width, height)?;
        self.dirty = true;
        Ok(())
    }

    fn edit_document(&mut self, action: impl FnOnce(&mut TextDocument)) -> bool {
        let revision = self.document.revision();
        let cursor = self.document.cursor();
        let anchor = self.document.selection().map(|selection| selection.anchor);
        action(&mut self.document);
        let changed = self.document.revision() != revision
            || self.document.cursor() != cursor
            || self.document.selection().map(|selection| selection.anchor) != anchor;
        if changed {
            self.dirty = true;
        }
        self.refresh_completion();
        changed
    }

    fn replace_query(&mut self, query: String) -> bool {
        if self.search.query() == query {
            return false;
        }
        let before_cursor = self.document.cursor();
        let from = before_cursor;
        self.search.set_query(self.document.text(), &query, from);
        if let Some((start, _)) = self.search.current_match(self.document.text()) {
            if start != before_cursor {
                self.document.set_cursor(start);
            }
        }
        self.dirty = true;
        true
    }

    fn pop_query_char(&mut self) -> bool {
        let Some((index, _)) = self.search.query().char_indices().next_back() else {
            return false;
        };
        let shortened = self.search.query()[..index].to_string();
        self.replace_query(shortened)
    }

    fn step_search(&mut self) -> bool {
        let Some((start, _)) = self.search.step(self.document.text(), true) else {
            return false;
        };
        let moved = self.document.cursor() != start;
        if moved {
            self.document.set_cursor(start);
        }
        if moved {
            self.dirty = true;
        }
        moved
    }

    fn adjust_reading_size(&mut self, delta: i32) -> bool {
        let before = self.reading_size.points();
        self.reading_size.adjust(delta);
        self.apply_reading_size_change(before)
    }

    fn apply_reading_size_change(&mut self, before_points: u32) -> bool {
        let changed = self.reading_size.points() != before_points;
        if changed {
            self.view.set_scale(self.effective_scale());
            self.dirty = true;
        }
        changed
    }

    fn effective_scale(&self) -> TextScale {
        let reading_halves = scale_for_points(self.reading_size.points()).halves();
        let combined = reading_halves
            .saturating_mul(self.display_density_scale)
            .saturating_add(1)
            / 2;
        TextScale::from_halves(combined)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn window_for(host: &ComposerHost) -> Vec<u8> {
        vec![0u8; host.surface().stride() * host.surface().height() as usize]
    }

    /// Counts allocations on the measuring thread only, so the parallel test
    /// harness and other tests do not pollute the idle-redraw gate.
    mod test_allocator {
        use std::alloc::{GlobalAlloc, Layout, System};
        use std::cell::Cell;

        thread_local! {
            static COUNTING: Cell<bool> = const { Cell::new(false) };
            static ALLOCATION_COUNT: Cell<usize> = const { Cell::new(0) };
        }

        pub struct GateAllocator;

        fn record() {
            COUNTING.with(|counting| {
                if counting.get() {
                    ALLOCATION_COUNT.with(|count| count.set(count.get() + 1));
                }
            });
        }

        // SAFETY: every method forwards to `System` unchanged; the TLS cells
        // have const initializers, so `record` never allocates.
        unsafe impl GlobalAlloc for GateAllocator {
            unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
                record();
                unsafe { System.alloc(layout) }
            }

            unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
                record();
                unsafe { System.alloc_zeroed(layout) }
            }

            unsafe fn dealloc(&self, pointer: *mut u8, layout: Layout) {
                unsafe { System.dealloc(pointer, layout) }
            }

            unsafe fn realloc(&self, pointer: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
                record();
                unsafe { System.realloc(pointer, layout, new_size) }
            }
        }

        #[global_allocator]
        static ALLOCATOR: GateAllocator = GateAllocator;

        struct Probe {
            active: bool,
        }

        impl Drop for Probe {
            fn drop(&mut self) {
                if self.active {
                    COUNTING.with(|counting| counting.set(false));
                }
            }
        }

        pub fn measure<R>(body: impl FnOnce() -> R) -> (R, usize) {
            ALLOCATION_COUNT.with(|count| count.set(0));
            COUNTING.with(|counting| counting.set(true));
            let probe = Probe { active: true };
            let result = body();
            drop(probe);
            let allocations = ALLOCATION_COUNT.with(|count| count.get());
            (result, allocations)
        }
    }

    #[test]
    fn idle_redraws_submit_no_frames_and_allocate_nothing() {
        let mut host = ComposerHost::new("steady $x^2$ state\nsecond line", 256, 128)
            .expect("host");
        let mut window = window_for(&host);
        assert!(host.present(&mut window).expect("present").is_some());
        assert!(host.present(&mut window).expect("present").is_none());

        let (frames_submitted, allocations) = test_allocator::measure(|| {
            let mut frames_submitted = 0usize;
            for _ in 0..64 {
                assert!(!host.render());
                match host.present(&mut window) {
                    Ok(Some(_)) => frames_submitted += 1,
                    Ok(None) => {}
                    Err(error) => panic!("idle present failed: {error:?}"),
                }
                assert!(!host.handle_text(""));
            }
            frames_submitted
        });
        assert_eq!(frames_submitted, 0, "an idle host must not submit frames");
        assert_eq!(
            allocations, 0,
            "an idle redraw must not allocate (saw {allocations} allocations)"
        );
    }

    #[test]
    fn tier_zero_passes_the_documented_foot_and_mathed_parity_check() {
        // Incremental search: type a query, step through matches with Enter
        // and wrap, then dismiss and edit the document again.
        let mut search = ComposerHost::new("alpha\nbeta\nalpha", 256, 128).expect("host");
        assert!(search.handle_shortcut(Shortcut::OpenSearch));
        assert!(search.handle_text("alpha"));
        assert_eq!(search.search().label(search.document().text()), "1/2");
        assert_eq!(search.document().cursor(), 0);
        assert!(search.handle_key(Key::Enter, false));
        assert_eq!(search.document().cursor(), 11);
        assert_eq!(search.search().label(search.document().text()), "2/2");
        assert!(search.handle_key(Key::Enter, false));
        assert_eq!(search.document().cursor(), 0);
        assert!(search.handle_shortcut(Shortcut::DismissSearch));
        assert!(!search.search().is_active());
        assert_eq!(search.document().text(), "alpha\nbeta\nalpha");

        // Word navigation and selection keep the mathed word boundaries.
        let mut words = ComposerHost::new("one two\nthree", 256, 128).expect("host");
        assert!(words.handle_key(Key::End, false));
        assert!(words.handle_key(Key::WordLeft, false));
        assert_eq!(words.document().cursor(), 4);
        assert!(words.handle_key(Key::WordLeft, true));
        assert_eq!(words.document().selected_text(), Some("one "));
        assert!(words.handle_key(Key::WordRight, false));
        assert_eq!(words.document().cursor(), 4);

        // Selection and clipboard: select all, copy, cut, paste, and undo/redo
        // keep newlines and restore the same bytes.
        let mut clipboard = ComposerHost::new("first\nsecond", 256, 128).expect("host");
        assert!(clipboard.handle_shortcut(Shortcut::SelectAll));
        assert!(!clipboard.handle_shortcut(Shortcut::Copy));
        assert_eq!(clipboard.clipboard(), "first\nsecond");
        assert!(clipboard.handle_shortcut(Shortcut::Cut));
        assert_eq!(clipboard.document().text(), "");
        assert!(clipboard.handle_shortcut(Shortcut::Paste));
        assert_eq!(clipboard.document().text(), "first\nsecond");
        assert!(clipboard.handle_shortcut(Shortcut::Undo));
        assert_eq!(clipboard.document().text(), "");
        assert!(clipboard.handle_shortcut(Shortcut::Redo));
        assert_eq!(clipboard.document().text(), "first\nsecond");

        // Zoom changes the reading size and reflows without editing text.
        let mut zoom = ComposerHost::new("zoom $x^2$", 256, 128).expect("host");
        assert!(zoom.handle_shortcut(Shortcut::ZoomIn));
        assert_eq!(zoom.reading_size().points(), 17);
        assert!(zoom.handle_shortcut(Shortcut::ResetZoom));
        assert_eq!(zoom.reading_size().points(), 16);
        assert_eq!(zoom.view().scale(), TextScale::whole(2));
        assert_eq!(zoom.document().text(), "zoom $x^2$");

        // RaTeX math: inline and display formulas mount as image blocks away
        // from the cursor and reveal their source when the cursor enters.
        let math_text = "A $x^2$ B\n$$\nE = mc^2\n$$";
        let mut math = ComposerHost::new(math_text, 320, 240).expect("host");
        let mut window = window_for(&math);
        assert!(math.present(&mut window).expect("present").is_some());
        let blocks = math.math_blocks();
        assert_eq!(blocks.len(), 2);
        assert!(blocks
            .iter()
            .any(|block| math_text.get(block.source.clone()) == Some("$x^2$")));
        assert!(blocks
            .iter()
            .any(|block| math_text.get(block.source.clone()) == Some("$$\nE = mc^2\n$$")));
        assert!(blocks.iter().all(|block| block.formula.width > 0));
        let inline_start = math_text.find("$x^2$").expect("inline formula");
        assert!(math.pointer_down(8 + 2 * 12 + 4, 10));
        assert_eq!(math.document().cursor(), inline_start);
        assert!(math.render());
        assert_eq!(math.math_blocks().len(), 1, "the inline source is revealed");
    }

    #[test]
    fn typed_text_presents_one_frame_then_idles() {
        let mut host = ComposerHost::new("", 128, 64).expect("host");
        let mut window = window_for(&host);

        assert!(host.present(&mut window).expect("present").is_some());
        assert!(host.present(&mut window).expect("present").is_none());

        assert!(host.handle_text("Hi"));
        assert_eq!(host.document().text(), "Hi");
        assert_eq!(host.document().cursor(), 2);
        assert!(host.present(&mut window).expect("present").is_some());
        assert!(host.present(&mut window).expect("present").is_none());

        // Empty input and a no-op key leave the host idle.
        assert!(!host.handle_text(""));
        assert!(!host.handle_key(Key::Delete, false));
        assert!(!host.render());
        assert!(host.present(&mut window).expect("present").is_none());
    }

    #[test]
    fn navigation_and_shift_selection_work_through_the_host() {
        let mut host = ComposerHost::new("abc\ndef", 128, 64).expect("host");

        assert!(host.handle_key(Key::End, false));
        assert_eq!(host.document().cursor(), 3);
        assert!(host.handle_key(Key::Left, true));
        assert_eq!(host.document().selected_text(), Some("c"));
        assert!(host.handle_key(Key::Down, true));
        assert_eq!(host.document().selected_text(), Some("\nde"));
        assert_eq!(host.document().cursor(), 6);
        // A plain move collapses the selection without extending it.
        assert!(host.handle_key(Key::Right, false));
        assert_eq!(host.document().selected_text(), None);
        assert_eq!(host.document().cursor(), 6);
    }

    #[test]
    fn clipboard_shortcuts_cut_paste_and_undo_redo() {
        let mut host = ComposerHost::new("abc", 128, 64).expect("host");

        assert!(host.handle_shortcut(Shortcut::SelectAll));
        assert!(host.handle_shortcut(Shortcut::Cut));
        assert_eq!(host.document().text(), "");
        assert_eq!(host.clipboard(), "abc");

        assert!(host.handle_shortcut(Shortcut::Paste));
        assert_eq!(host.document().text(), "abc");
        assert_eq!(host.document().cursor(), 3);

        assert!(host.handle_shortcut(Shortcut::Undo));
        assert_eq!(host.document().text(), "");
        assert!(host.handle_shortcut(Shortcut::Redo));
        assert_eq!(host.document().text(), "abc");

        // Copy without a selection keeps the old clipboard.
        assert!(!host.handle_shortcut(Shortcut::Copy));
        assert_eq!(host.clipboard(), "abc");
    }

    #[test]
    fn search_query_steers_the_cursor_and_then_edits_again() {
        let mut host = ComposerHost::new("aa\nbb\nbb", 128, 64).expect("host");

        assert!(host.handle_shortcut(Shortcut::OpenSearch));
        assert!(host.handle_text("bb"));
        assert_eq!(host.search().query(), "bb");
        // Typing goes to the search bar, not the document.
        assert_eq!(host.document().text(), "aa\nbb\nbb");
        assert_eq!(host.document().cursor(), 3);
        assert_eq!(host.search().label(host.document().text()), "1/2");

        assert!(host.handle_key(Key::Enter, false));
        assert_eq!(host.document().cursor(), 6);
        assert_eq!(host.search().label(host.document().text()), "2/2");

        assert!(host.handle_key(Key::Backspace, false));
        assert_eq!(host.search().query(), "b");

        assert!(host.handle_shortcut(Shortcut::DismissSearch));
        assert!(!host.search().is_active());
        assert!(host.handle_text("!"));
        assert_eq!(host.document().text(), "aa\nbb\n!bb");
    }

    #[test]
    fn display_density_scales_the_view_and_keeps_zoom_relative() {
        let mut host = ComposerHost::new("", 128, 64).expect("host");
        assert_eq!(host.view().scale(), TextScale::whole(2));
        host.set_display_density(240);
        assert_eq!(host.view().scale(), TextScale::from_halves(6));
        assert_eq!(crate::text::line_height(host.view().scale()), 24);
        host.set_display_density(270);
        assert_eq!(host.view().scale(), TextScale::from_halves(6));
        for _ in 0..8 {
            assert!(host.handle_shortcut(Shortcut::ZoomIn));
        }
        assert_eq!(host.reading_size().points(), 24);
        assert_eq!(host.view().scale(), TextScale::from_halves(9));
        host.set_display_density(160);
        assert_eq!(host.view().scale(), TextScale::whole(3));
        host.set_display_density(120);
        assert_eq!(host.view().scale(), TextScale::whole(3));
    }

    #[test]
    fn dark_theme_repaints_the_viewport_and_text_with_the_dark_palette() {
        let mut host = ComposerHost::new("A", 128, 64).expect("host");
        let mut window = window_for(&host);
        assert_eq!(host.theme(), Theme::Light);
        assert!(host.present(&mut window).expect("present").is_some());
        assert_eq!(host.surface().pixel(0, 0), Some(ViewColors::light().background));

        host.set_theme(Theme::Dark);
        assert_eq!(host.theme(), Theme::Dark);
        assert!(host.render());
        assert_eq!(host.surface().pixel(0, 0), Some(ViewColors::dark().background));
        let text_pixels = (0..host.surface().width())
            .flat_map(|x| (0..host.surface().height()).map(move |y| (x, y)))
            .filter(|&(x, y)| host.surface().pixel(x, y) == Some(ViewColors::dark().text))
            .count();
        assert!(text_pixels > 0, "dark theme must paint text with the dark ink");

        // Setting the same theme again does not mark the host dirty.
        host.set_theme(Theme::Dark);
        assert!(!host.render());
    }

    #[test]
    fn zoom_changes_the_reading_size_and_view_scale() {
        let mut host = ComposerHost::new("", 128, 64).expect("host");
        assert_eq!(host.reading_size().points(), 16);
        assert_eq!(host.view().scale(), TextScale::whole(2));

        for _ in 0..8 {
            assert!(host.handle_shortcut(Shortcut::ZoomIn));
        }
        assert_eq!(host.reading_size().points(), 24);
        assert_eq!(host.view().scale(), TextScale::whole(3));

        assert!(host.handle_shortcut(Shortcut::ResetZoom));
        assert_eq!(host.reading_size().points(), 16);
        assert_eq!(host.view().scale(), TextScale::whole(2));
        assert!(!host.handle_shortcut(Shortcut::ResetZoom));
    }

    #[test]
    fn tap_sets_the_cursor_and_drag_selects_a_byte_range() {
        // Scale 2: padding 8, cell width 12, line height 16.
        let mut host = ComposerHost::new("abc\ndef", 128, 64).expect("host");
        assert!(host.pointer_down(34, 9));
        assert_eq!(host.document().cursor(), 2);
        assert!(host.pointer_down(8, 9));
        assert_eq!(host.document().cursor(), 0);
        assert!(host.pointer_drag(34, 9));
        assert_eq!(host.document().selected_text(), Some("ab"));
        assert_eq!(host.document().cursor(), 2);
        host.pointer_up();
        assert!(!host.pointer_drag(8, 9));
    }

    #[test]
    fn double_and_triple_tap_select_a_word_and_a_line() {
        let mut host = ComposerHost::new("hello world\nsecond", 128, 64).expect("host");
        // Column 6 (x = 8 + 6 * 12) on the first row (y = 8).
        assert!(host.double_tap(82, 8));
        assert_eq!(host.document().selected_text(), Some("world"));
        assert!(!host.double_tap(82, 8));
        assert!(host.triple_tap(82, 8));
        assert_eq!(host.document().selected_text(), Some("hello world"));
        assert_eq!(host.document().cursor(), 11);
    }

    #[test]
    fn marker_block_is_mounted_in_the_host_render() {
        let mut host =
            ComposerHost::new("#mark1\nA B\n#mark2\nhello", 128, 128).expect("host");
        let mut window = window_for(&host);
        assert!(host.present(&mut window).expect("present").is_some());

        let terminal = crate::terminal_region::TerminalColors::default();
        // The marker lines are replaced by the block: a yellow header tab at
        // y = 8..24, then the terminal grid. Cell 0 row 0 is 'A' (01110) at
        // scale 2: x = 10 is ink on the grid row starting y = 24.
        assert_eq!(
            host.surface().pixel(8, 8),
            Some(crate::view::BLOCK_TAB_BACKGROUND)
        );
        assert_eq!(host.surface().pixel(8, 24), Some(terminal.background));
        assert_eq!(host.surface().pixel(10, 24), Some(terminal.text));
        // The page background outside the padding is still the document's.
        assert_eq!(host.surface().pixel(0, 0), Some(ViewColors::default().background));
    }

    #[test]
    fn live_terminal_streams_require_a_declared_mode_and_trim_scrollback() {
        let text = "#mark1 mode=pty cols=8 rows=2 title=build\ninit\n#mark2\n#mark1 mode=passive cols=8 rows=2\nquiet\n#mark2\nhello";
        let mut host = ComposerHost::new(text, 160, 200).expect("host");
        let keys = host.terminal_keys();
        assert_eq!(keys.len(), 2);
        let live_key = keys[0];
        let passive_key = keys[1];
        let mut window = window_for(&host);
        assert!(host.present(&mut window).expect("present").is_some());

        // A passive block rejects a stream and stays static.
        assert!(host.feed_terminal_output(passive_key, b"nope").is_err());
        assert!(host.feed_terminal_output(9999, b"nope").is_err());

        // The declared PTY block accepts bytes, scrolls into its bounded
        // scrollback, and repaints on the next frame.
        host.feed_terminal_output(live_key, b"one\ntwo\nthree")
            .expect("feed");
        assert!(host.render());
        assert!(host.terminal_scrollback_len(live_key).expect("scrollback") > 0);
        // Grid row 1 is inside the terminal rectangle at y = 40.
        let terminal = crate::terminal_region::TerminalColors::default();
        assert_eq!(host.surface().pixel(100, 40), Some(terminal.background));

        // A memory trim drops scrollback but keeps the last frame silent.
        host.trim_memory();
        assert_eq!(host.terminal_scrollback_len(live_key), Some(0));

        // Rolling up the block drops its stream and pauses redraws.
        assert!(host.double_tap(30, 12));
        assert_eq!(
            host.document().text(),
            "#mark1 mode=pty cols=8 rows=2 title=build rolled_up\ninit\n#mark2\n#mark1 mode=passive cols=8 rows=2\nquiet\n#mark2\nhello"
        );
        assert_eq!(host.terminal_scrollback_len(live_key), Some(0));
        assert!(host.feed_terminal_output(live_key, b"late").is_ok());
        assert_eq!(host.terminal_scrollback_len(live_key), Some(0));
    }

    #[test]
    fn terminal_header_only_offers_a_pty_for_mode_pty_blocks() {
        let passive = "#mark1 cols=8 rows=2 title=build\ninit\n#mark2\nhello";
        let mut host = ComposerHost::new(passive, 160, 128).expect("host");
        let key = passive.find("#mark1").expect("marker");
        host.render();
        // A passive header tap is not a PTY trigger and spawns nothing.
        host.pointer_down(12, 14);
        assert!(!host.terminal_pty_attached(key));
        assert!(host.terminal_ptys.is_empty());
        assert!(host.start_terminal_pty(key).is_err());

        let l9 = "#mark1 mode=l9 cols=8 rows=2\ninit\n#mark2\n";
        let mut host = ComposerHost::new(l9, 160, 128).expect("host");
        assert!(host.start_terminal_pty(0).is_err());
        assert!(host.terminal_ptys.is_empty());
    }

    #[test]
    fn terminal_key_bytes_map_control_and_cursor_keys() {
        assert_eq!(terminal_key_bytes(Key::Enter), b"\r");
        assert_eq!(terminal_key_bytes(Key::Backspace), b"\x7f");
        assert_eq!(terminal_key_bytes(Key::Delete), b"\x1b[3~");
        assert_eq!(terminal_key_bytes(Key::Up), b"\x1b[A");
        assert_eq!(terminal_key_bytes(Key::Down), b"\x1b[B");
        assert_eq!(terminal_key_bytes(Key::Left), b"\x1b[D");
        assert_eq!(terminal_key_bytes(Key::Right), b"\x1b[C");
        assert_eq!(terminal_key_bytes(Key::Home), b"\x1b[H");
        assert_eq!(terminal_key_bytes(Key::End), b"\x1b[F");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn pty_header_tap_attaches_a_live_shell_and_routes_input() {
        use std::time::{Duration, Instant};

        let text = "#mark1 mode=pty cols=20 rows=4 title=build\n#mark2\n";
        let mut host = ComposerHost::new(text, 256, 160).expect("host");
        let key = text.find("#mark1").expect("marker");
        host.render();
        // Scale 2: pad 8, line height 16; the header tab is y = 8..24.
        assert!(host.pointer_down(12, 14));
        assert!(host.terminal_pty_attached(key));
        assert_eq!(host.focused_terminal(), Some(key));

        // Typed text and Enter reach the shell through the host input path.
        assert!(host.handle_text("echo SUZURI_$((40+2))"));
        assert!(host.handle_key(Key::Enter, false));
        let deadline = Instant::now() + Duration::from_secs(5);
        let mut saw_output = false;
        while Instant::now() < deadline {
            host.pump_terminal_output();
            let rows = host
                .terminal_visible_row(key, 0)
                .map(|_| 4)
                .unwrap_or_default();
            if (0..rows).any(|row| {
                host.terminal_visible_row(key, row)
                    .is_some_and(|text| text.contains("SUZURI_42"))
            }) {
                saw_output = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(saw_output, "the shell should print the computed marker");

        // Leaving the shell ends the stream and clears the attached state.
        assert!(host.handle_text("exit"));
        assert!(host.handle_key(Key::Enter, false));
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline && host.terminal_pty_attached(key) {
            host.pump_terminal_output();
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(!host.terminal_pty_attached(key));
        assert_eq!(host.focused_terminal(), None);
    }

    #[test]
    fn terminal_blocks_promote_and_release_overlay_planes() {
        use crate::hwc::MAX_ACTIVE_PLANES;

        let text = "#mark1 mode=pty cols=8 rows=2 title=build\ninit\n#mark2\nhello";
        let mut host = ComposerHost::new(text, 160, 128).expect("host");
        host.set_composition_backend(CompositionBackend::SurfaceControl);
        let key = text.find("#mark1").expect("marker");
        let mut window = window_for(&host);
        assert!(host.present(&mut window).expect("present").is_some());
        assert_eq!(host.active_plane_count(), 1);

        // The plane rect is the terminal grid below the yellow header tab.
        let planes = host.overlay_planes();
        assert_eq!(planes.len(), 1);
        assert_eq!(planes[0].key, key);
        assert_eq!(planes[0].rect, Rect::new(8, 24, 96, 32));
        let pixels = host
            .surface()
            .region_rgba(planes[0].rect)
            .expect("plane pixels");
        assert_eq!(pixels.len(), 96 * 32 * 4);

        // A live stream repaints in place and keeps its plane.
        host.feed_terminal_output(key, b"x").expect("feed");
        assert!(host.render());
        assert_eq!(host.active_plane_count(), 1);

        // Trim releases the plane; the next repaint promotes it again.
        host.trim_memory();
        assert_eq!(host.active_plane_count(), 0);
        host.invalidate();
        assert!(host.render());
        assert_eq!(host.active_plane_count(), 1);

        // Roll-up releases its plane.
        assert!(host.double_tap(30, 12));
        assert!(host.render());
        assert_eq!(host.active_plane_count(), 0);

        // A block that scrolls out of the viewport releases its plane too.
        let mut clipped = ComposerHost::new(
            "#mark1 mode=pty cols=8 rows=4\ninit\n#mark2\nhello",
            160, 64,
        )
        .expect("clipped host");
        clipped.set_composition_backend(CompositionBackend::SurfaceControl);
        assert!(clipped.render());
        assert_eq!(clipped.active_plane_count(), 0);

        // The blit backend never allocates a plane.
        let mut blit = ComposerHost::new("#mark1 mode=pty cols=8 rows=2\n#mark2\n", 160, 128)
            .expect("blit host");
        blit.set_composition_backend(CompositionBackend::NativeWindowBlit);
        blit.feed_terminal_output(0, b"x").expect("feed");
        assert!(blit.render());
        assert_eq!(blit.active_plane_count(), 0);

        // More blocks than planes keeps the active count bounded.
        let mut many = String::new();
        for index in 0..=MAX_ACTIVE_PLANES {
            many.push_str(&format!("#mark1 mode=pty cols=4 rows=1 title=s{index}\n#mark2\n"));
        }
        let mut bounded = ComposerHost::new(many, 160, 320).expect("bounded host");
        bounded.set_composition_backend(CompositionBackend::SurfaceControl);
        assert!(bounded.render());
        assert_eq!(bounded.active_plane_count(), MAX_ACTIVE_PLANES);
    }

    #[test]
    fn terminal_scrollback_scrolls_and_resets_on_trim() {
        let text = "#mark1 mode=pty cols=5 rows=1\n#mark2\nhello";
        let mut host = ComposerHost::new(text, 160, 128).expect("host");
        let key = text.find("#mark1").expect("marker");
        let mut window = window_for(&host);
        assert!(host.present(&mut window).expect("present").is_some());
        host.feed_terminal_output(key, b"one\ntwo\nthree")
            .expect("feed");
        assert!(host.render());
        let live_row = host
            .terminal_visible_row(key, 0)
            .expect("visible row");
        assert_eq!(live_row.trim_end(), "three");

        // Scrolling up shows the previous line in the same rectangle.
        assert!(host.scroll_terminal(key, 1).expect("scroll"));
        assert_eq!(host.terminal_scrollback_offset(key), Some(1));
        assert!(host.render());
        let older_row = host
            .terminal_visible_row(key, 0)
            .expect("visible row");
        assert_eq!(older_row.trim_end(), "two");
        // Over-scrolling clamps and then returns false at the edge.
        host.scroll_terminal(key, 99).expect("scroll to edge");
        assert!(!host.scroll_terminal(key, 99).expect("clamped"));
        assert!(host.scroll_terminal(key, -999).expect("clamped back"));
        assert_eq!(host.terminal_scrollback_offset(key), Some(0));
        // Unknown keys fail closed.
        assert!(host.scroll_terminal(9999, 1).is_err());

        // A memory trim drops scrollback and the view offset together.
        host.scroll_terminal(key, 1).expect("scroll");
        host.trim_memory();
        assert_eq!(host.terminal_scrollback_offset(key), Some(0));
    }

    #[test]
    fn dragging_inside_a_terminal_block_scrolls_its_scrollback() {
        let text = "#mark1 mode=pty cols=5 rows=1\n#mark2\nhello";
        let mut host = ComposerHost::new(text, 160, 128).expect("host");
        let key = text.find("#mark1").expect("marker");
        let mut window = window_for(&host);
        assert!(host.present(&mut window).expect("present").is_some());
        host.feed_terminal_output(key, b"one\ntwo\nthree")
            .expect("feed");
        assert!(host.render());
        let scrollback = host.terminal_scrollback_len(key).expect("scrollback");
        assert!(scrollback >= 2, "needs scrollback lines: {scrollback}");

        // Scale 2: pad 8, line height 16; the grid row is y = 24..40.
        assert!(!host.pointer_down(10, 30));
        assert!(host.document().selected_range().is_none());
        // Drag one row down: the grid shows the older line above.
        assert!(host.pointer_drag(10, 46));
        assert_eq!(host.terminal_scrollback_offset(key), Some(1));
        assert_eq!(host.terminal_visible_row(key, 0).expect("row").trim_end(), "two");
        // Dragging far past the ring clamps at the oldest line.
        assert!(host.pointer_drag(10, 300));
        assert_eq!(host.terminal_scrollback_offset(key), Some(scrollback));
        // Dragging back up returns to the live row.
        assert!(host.pointer_drag(10, 0));
        assert_eq!(host.terminal_scrollback_offset(key), Some(0));
        host.pointer_up();

        // A drag after pointer_up selects document text again.
        assert!(host.pointer_down(10, 46));
        assert!(host.pointer_drag(58, 46));
        assert!(host.document().selected_range().is_some());
        host.pointer_up();
    }

    #[test]
    fn double_tap_on_a_block_tab_persists_rolled_up_in_the_markdown() {
        let mut host = ComposerHost::new("#mark1\nA B\n#mark2\nhello", 128, 128).expect("host");
        let mut window = window_for(&host);
        assert!(host.present(&mut window).expect("present").is_some());

        // Scale 2: pad 8, line height 16; the header tab is y = 8..24.
        assert!(host.double_tap(30, 12));
        assert_eq!(
            host.document().text(),
            "#mark1 rolled_up\nA B\n#mark2\nhello"
        );
        assert!(host.render());
        // The tab is 8 columns wide (96 px); the row below the glyphs stays
        // yellow, and "hello" is one row below the collapsed tab (y = 24).
        assert_eq!(
            host.surface().pixel(60, 22),
            Some(crate::view::BLOCK_TAB_BACKGROUND)
        );
        assert_eq!(host.surface().pixel(8, 24), Some(ViewColors::default().text));

        // A second double-tap removes the rolled_up option again.
        assert!(host.double_tap(30, 12));
        assert_eq!(host.document().text(), "#mark1\nA B\n#mark2\nhello");
    }

    #[test]
    fn loro_sidecar_mounts_prop_terminal_ranges_and_rejects_stale_text() {
        let text = "intro\nA B\nbye";
        let directory = std::env::temp_dir().join(format!(
            "suzuri-composer-loro-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |duration| duration.as_nanos())
        ));
        let data_dir = directory.join("data");
        let document_path = directory.join("demo.md");
        let mut doc = mathed_code_tree::MathDoc::with_text(text).expect("doc");
        let start = text.find("A B").expect("terminal range");
        doc.mark_segment(
            start..start + 3,
            "prop:terminal",
            "cols=4;rows=2;title=loro",
        )
        .expect("mark");
        mathed_code_tree::save_sidecar(&data_dir, &document_path, &doc).expect("sidecar");

        let mut host = ComposerHost::new(text, 160, 128).expect("host");
        assert!(host
            .load_loro_sidecar(&data_dir, &document_path)
            .expect("load sidecar"));
        let mut window = window_for(&host);
        assert!(host.present(&mut window).expect("present").is_some());

        // Row 0 is "intro" at y = 8; the block header tab is row 1 at y = 24
        // and the terminal grid starts one row lower at y = 40.
        assert_eq!(
            host.surface().pixel(8, 24),
            Some(crate::view::BLOCK_TAB_BACKGROUND)
        );
        let terminal = crate::terminal_region::TerminalColors::default();
        assert_eq!(host.surface().pixel(8, 40), Some(terminal.background));
        assert_eq!(host.surface().pixel(10, 40), Some(terminal.text));

        // Double-tapping the tab persists rolled_up in the sidecar mark value
        // and collapses the block.
        assert!(host.double_tap(30, 28));
        let saved = mathed_code_tree::load_sidecar(&data_dir, &document_path)
            .expect("load sidecar")
            .expect("sidecar exists");
        assert_eq!(
            saved.terminal_segments(),
            vec![(start..start + 3, "cols=4;rows=2;title=loro;rolled_up".to_string())]
        );
        assert!(host.render());
        // With the block collapsed to one tab row, "bye" moves up to y = 40.
        assert_eq!(
            host.surface().pixel(8, 40),
            Some(ViewColors::default().text)
        );
        // A second double-tap clears rolled_up again.
        assert!(host.double_tap(30, 28));
        let saved = mathed_code_tree::load_sidecar(&data_dir, &document_path)
            .expect("load sidecar")
            .expect("sidecar exists");
        assert_eq!(
            saved.terminal_segments(),
            vec![(start..start + 3, "cols=4;rows=2;title=loro".to_string())]
        );

        // A sidecar from different text fails closed and mounts nothing.
        let mut stale = ComposerHost::new("changed\nA B\nbye", 160, 128).expect("stale host");
        assert!(stale
            .load_loro_sidecar(&data_dir, &document_path)
            .is_err());
        let mut stale_window = window_for(&stale);
        assert!(stale.present(&mut stale_window).expect("present").is_some());
        assert_eq!(
            stale.surface().pixel(8, 24),
            Some(ViewColors::default().background)
        );
        // Without a sidecar file the host has no terminal segments.
        let missing_path = directory.join("missing.md");
        assert!(!host
            .load_loro_sidecar(&data_dir, &missing_path)
            .expect("missing sidecar"));
        std::fs::remove_dir_all(&directory).expect("cleanup");
    }

    #[test]
    fn display_math_mounts_away_from_the_cursor_and_reveals_under_it() {
        let text = "intro\n$$\nE = mc^2\n$$\nhello";
        let mut host = ComposerHost::new(text, 320, 240).expect("host");
        let mut window = window_for(&host);
        assert!(host.present(&mut window).expect("present").is_some());
        let blocks = host.math_blocks();
        assert_eq!(blocks.len(), 1);
        let block = blocks.first().expect("math block");
        let background = ViewColors::default().background;
        // Scale 2: pad 8, line height 16; "intro" is row 0 and the formula
        // bitmap starts on row 1.
        let top = 8 + 16;
        let bottom = top + block.rows as i32 * 16;
        let mut ink = 0usize;
        for y in top..bottom.min(240) {
            for x in 8..312 {
                if host.surface().pixel(x as u32, y as u32) != Some(background) {
                    ink += 1;
                }
            }
        }
        assert!(ink > 0, "the formula bitmap should paint pixels");

        // Tapping the formula puts the cursor into its source range; the next
        // paint reveals the raw `$$` source instead of the bitmap.
        assert!(host.pointer_down(40, top + 4));
        let source_start = text.find("$$").expect("opening delimiter");
        assert_eq!(host.document().cursor(), source_start);
        assert!(host.render());
        assert!(host.math_blocks().is_empty());
        let raw_ink = (top..(top + 14).min(240))
            .flat_map(|y| (8..80).map(move |x| (x as u32, y as u32)))
            .filter(|&(x, y)| host.surface().pixel(x, y) == Some(ViewColors::default().text))
            .count();
        assert!(raw_ink > 0, "the raw $$ line should be drawn as text");
    }

    #[test]
    fn inline_math_mounts_in_place_and_reveals_under_the_cursor() {
        let text = "A $x^2$ B";
        let mut host = ComposerHost::new(text, 160, 64).expect("host");
        let mut window = window_for(&host);
        assert!(host.present(&mut window).expect("present").is_some());
        let blocks = host.math_blocks();
        assert_eq!(blocks.len(), 1);
        let block = blocks.first().expect("inline block");
        assert_eq!(block.placement, crate::math_cpu::MathPlacement::Inline);
        assert_eq!(text.get(block.source.clone()), Some("$x^2$"));
        // Scale 2: pad 8, cell width 12, row height 16. The source columns
        // 2..7 cover x = 32..92.
        let mut ink = 0usize;
        for y in 8..24 {
            for x in 32..92 {
                if host.surface().pixel(x, y)
                    != Some(ViewColors::default().background)
                {
                    ink += 1;
                }
            }
        }
        assert!(ink > 0, "the inline formula should paint ink");
        // Tapping inside the formula puts the cursor into its source range and
        // reveals the raw text on the next paint.
        let source_start = text.find("$x^2$").expect("formula");
        assert!(host.pointer_down(8 + 3 * 12 + 2, 10));
        assert_eq!(host.document().cursor(), source_start + 1);
        assert!(host.render());
        assert!(host.math_blocks().is_empty());
    }

    #[test]
    fn trim_memory_drops_cached_formulas_without_repainting() {
        let text = "intro\n$$\nE = mc^2\n$$";
        let mut host = ComposerHost::new(text, 320, 240).expect("host");
        let mut window = window_for(&host);
        assert!(host.present(&mut window).expect("present").is_some());
        assert_eq!(host.cached_formula_count(), 1);
        host.trim_memory();
        assert_eq!(host.cached_formula_count(), 0);
        // Trimming does not dirty the view, so an idle host stays idle.
        assert!(host.present(&mut window).expect("present").is_none());
        // The next edit repaints and re-caches the formula.
        assert!(host.handle_text("x"));
        assert!(host.render());
        assert_eq!(host.cached_formula_count(), 1);
    }

    #[test]
    fn platform_clipboard_text_can_be_pasted_through_the_host() {
        let mut host = ComposerHost::new("", 128, 64).expect("host");
        host.set_clipboard("from system".to_string());
        assert!(host.handle_shortcut(Shortcut::Paste));
        assert_eq!(host.document().text(), "from system");
        // Copy writes the selection back to the internal clipboard the host
        // exposes to the platform hook.
        host.set_clipboard(String::new());
        assert!(host.handle_shortcut(Shortcut::SelectAll));
        assert!(!host.handle_shortcut(Shortcut::Copy));
        assert_eq!(host.clipboard(), "from system");
    }

    #[test]
    fn id_markers_conceal_in_the_host_until_the_cursor_touches_them() {
        let text = "start #ab end";
        let mut host = ComposerHost::new(text, 160, 64).expect("host");
        let mut window = window_for(&host);
        assert!(host.present(&mut window).expect("present").is_some());
        let cell_has_ink = |host: &ComposerHost, column: usize| {
            let left = 8 + column as u32 * 12;
            (8..22).any(|y| {
                (left..left + 12).any(|x| {
                    host.surface().pixel(x, y) != Some(ViewColors::default().background)
                })
            })
        };
        assert!(cell_has_ink(&host, 2));
        assert!(!cell_has_ink(&host, 6));
        assert!(!cell_has_ink(&host, 7));
        assert!(!cell_has_ink(&host, 8));

        // Scale 2: pad 8, cell width 12, line height 16. Tap column 6 (#).
        assert!(host.pointer_down(8 + 6 * 12 + 2, 10));
        assert_eq!(host.document().cursor(), 6);
        assert!(host.render());
        assert!(cell_has_ink(&host, 7));
        assert!(cell_has_ink(&host, 8));
    }

    #[test]
    fn numbered_citations_render_in_place_and_reveal_at_the_cursor() {
        let text = "#a x #b \\cite(#a,#b)\n";
        let mut host = ComposerHost::new(text, 640, 64).expect("host");
        let mut window = window_for(&host);
        assert!(host.present(&mut window).expect("present").is_some());
        let labels = host.citation_labels();
        assert_eq!(labels.len(), 1);
        assert_eq!(labels[0].numbers, vec![1]);
        assert_eq!(labels[0].text(), "[1]");
        let statement = text.find("\\cite").expect("citation");
        assert_eq!(labels[0].source.start, statement);
        assert_eq!(host.document().text(), text);

        let cell_has_ink = |host: &ComposerHost, column: usize| {
            let left = 8 + column as u32 * 12;
            (8..22).any(|y| {
                (left..left + 12).any(|x| {
                    host.surface().pixel(x, y) != Some(ViewColors::default().background)
                })
            })
        };
        // The statement starts at column 8. Its label paints there while the
        // hidden `\cite(...)` token leaves the rest of its columns blank.
        assert!(cell_has_ink(&host, 8));
        assert!(!cell_has_ink(&host, 11));
        assert!(!cell_has_ink(&host, 12));

        // A tap inside the statement reveals the raw token for editing.
        assert!(host.pointer_down(8 + 10 * 12 + 2, 10));
        assert!(host.render());
        assert!(cell_has_ink(&host, 11));
        assert_eq!(host.document().text(), text);
    }

    #[test]
    fn cross_references_render_their_target_and_leave_unresolved_ones_raw() {
        let text = "#a note #b see \\ref(#a) and \\ref(#missing)\n";
        let mut host = ComposerHost::new(text, 640, 64).expect("host");
        let mut window = window_for(&host);
        assert!(host.present(&mut window).expect("present").is_some());
        let labels = host.reference_labels();
        assert_eq!(labels.len(), 2);
        assert_eq!(labels[0].target, "a");
        assert_eq!(labels[0].text(), "#a");
        assert!(labels[0].target_range.is_some());
        assert_eq!(labels[1].target, "missing");
        assert!(labels[1].target_range.is_none());
        assert_eq!(host.document().text(), text);

        let cell_has_ink = |host: &ComposerHost, column: usize| {
            let left = 8 + column as u32 * 12;
            (8..22).any(|y| {
                (left..left + 12).any(|x| {
                    host.surface().pixel(x, y) != Some(ViewColors::default().background)
                })
            })
        };
        // The resolved `\ref(#a)` starts at column 15 and paints `#a`; the
        // hidden token leaves its later columns blank. The unresolved
        // `\ref(#missing)` stays raw at column 28.
        assert!(cell_has_ink(&host, 15));
        assert!(!cell_has_ink(&host, 17));
        assert!(cell_has_ink(&host, 28));
        assert!(cell_has_ink(&host, 30));

        // A tap inside the resolved statement reveals its raw token.
        assert!(host.pointer_down(8 + 19 * 12 + 2, 10));
        assert!(host.render());
        assert!(cell_has_ink(&host, 17));
        assert_eq!(host.document().text(), text);
    }

    #[test]
    fn unresolved_references_carry_an_amber_warning() {
        let text = "#a note #b \\ref(#a) \\ref(#missing)\n";
        let mut host = ComposerHost::new(text, 640, 64).expect("host");
        let mut window = window_for(&host);
        assert!(host.present(&mut window).expect("present").is_some());
        let start = text.find("\\ref(#missing)").expect("unresolved ref");
        let column = text
            .get(..start)
            .map_or(0, |prefix| prefix.chars().count()) as u32;
        let left = 8 + column * 12;
        let has_amber = (left..left + 12).any(|x| {
            (8..24).any(|y| {
                host.surface().pixel(x, y) == Some(crate::view::UNRESOLVED_REFERENCE_BACKGROUND)
            })
        });
        assert!(has_amber, "the unresolved reference should carry an amber warning");
    }

    #[test]
    fn unresolved_citation_keys_carry_an_amber_warning() {
        let text = "#s@article{known, title={K}}#e\n\\bibliography(#s,#e, refs)\n\\cite(#s,#e) \\cite(\"unknown\")\n";
        let mut host = ComposerHost::new(text, 640, 128).expect("host");
        let mut window = window_for(&host);
        assert!(host.present(&mut window).expect("present").is_some());
        let labels = host.citation_labels();
        assert_eq!(labels.len(), 2);
        assert!(labels[0].resolved);
        assert!(!labels[1].resolved);
        assert_eq!(labels[1].missing_keys, vec!["unknown"]);
        let second_line = 13usize;
        let left = 8 + second_line as u32 * 12;
        let has_amber = (left..left + 12).any(|x| {
            (40..56).any(|y| {
                host.surface().pixel(x, y)
                    == Some(crate::view::UNRESOLVED_REFERENCE_BACKGROUND)
            })
        });
        assert!(has_amber, "the unresolved citation should carry an amber warning");
    }

    #[test]
    fn bibliography_statement_paints_its_label_and_reveals_at_the_cursor() {
        let text = "#s@article{x}#e\n\\bibliography(#s,#e, refs)\n";
        let mut host = ComposerHost::new(text, 640, 128).expect("host");
        let mut window = window_for(&host);
        assert!(host.present(&mut window).expect("present").is_some());
        let labels = host.bibliography_labels();
        assert_eq!(labels.len(), 1);
        assert_eq!(labels[0].text(), "[bibliography: refs]");
        assert_eq!(host.document().text(), text);

        let cell_has_ink = |host: &ComposerHost, column: usize| {
            let left = 8 + column as u32 * 12;
            (24..40).any(|y| {
                (left..left + 12).any(|x| {
                    host.surface().pixel(x, y) != Some(ViewColors::default().background)
                })
            })
        };
        // The statement is on line 1 and labels columns 0..20. Its hidden
        // source beyond the label leaves columns 21.. blank.
        assert!(cell_has_ink(&host, 0));
        assert!(!cell_has_ink(&host, 21));

        // A tap inside the statement on line 1 reveals the raw token.
        assert!(host.pointer_down(8 + 10 * 12 + 2, 26));
        assert!(host.render());
        assert!(cell_has_ink(&host, 21));
        assert_eq!(host.document().text(), text);
    }

    #[test]
    fn formal_ledger_mounts_a_derived_card_and_refuses_a_bad_ledger() {
        // Keep the formal statement on one visual row (width 640 at scale 2
        // fits 52 columns), so the card starts on row 1 at y = 24.
        let text = "#a C #b \\formal(#a,#b, \"C\", proof: \"Demo\")\nhello";
        let directory = std::env::temp_dir().join(format!(
            "suzuri-composer-formal-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |duration| duration.as_nanos())
        ));
        std::fs::create_dir_all(&directory).expect("temp dir");
        let ledger_path = directory.join("Demo.verdict.axioms");
        std::fs::write(
            &ledger_path,
            "schema = 1\nmodule = Demo\noutcome = proved\nsolver = why3\n\
             machine_profile = android_tier0_low_ram\n\
             machine_profile_sha256 = b8da51ea9c2fcc2a3574fff9cce19c8432e91245685ccb4feba850603f0a111a\n\
             machine_profile_provenance = per-space\n\
             edge = ul5.pass_emission | pass_emission\n\
             axiom = liquid.contract.f.requires | origin=proved\n",
        )
        .expect("ledger");
        let mut host = ComposerHost::new(text, 640, 240).expect("host");
        host.set_base_directory(directory.clone());
        assert_eq!(host.base_directory(), Some(directory.as_path()));
        let mut window = window_for(&host);
        assert!(host.present(&mut window).expect("present").is_some());

        let blocks = host.math_blocks();
        let block = blocks
            .iter()
            .find(|block| block.placement == crate::math_cpu::MathPlacement::BelowLine)
            .expect("derived formal card");
        assert_eq!(block.first_line, 0);
        assert!(block.source.is_empty());
        assert!(block.rows >= 4, "heading, detail, and profile provenance rows");
        // Scale 2: pad 8, line height 16. The source line sits at y = 8..24;
        // the card starts on row 1 with its border at y = 24.
        assert_eq!(
            host.surface().pixel(8, 24),
            Some(crate::formal_cpu::FORMAL_ADMITTED_BORDER)
        );
        assert_eq!(
            host.surface().pixel(16, 30),
            Some(crate::formal_cpu::FORMAL_CARD_BACKGROUND)
        );

        // A bounded EX7c verdict keeps admission but must not look proved.
        std::fs::write(
            &ledger_path,
            "schema = 1\nmodule = Demo\noutcome = admitted\nverdict_class = bounded\nsolver = hardware-gate\n",
        )
        .expect("bounded ledger");
        host.invalidate();
        assert!(host.render());
        assert_eq!(
            host.surface().pixel(8, 24),
            Some(crate::formal_cpu::FORMAL_BOUNDED_BORDER)
        );

        // A malformed ledger fails closed and swaps the border to amber.
        std::fs::write(
            &ledger_path,
            "schema = 1\nmodule = Demo\noutcome = guessed\nsolver = why3\n",
        )
        .expect("broken ledger");
        host.invalidate();
        assert!(host.render());
        assert_eq!(
            host.surface().pixel(8, 24),
            Some(crate::formal_cpu::FORMAL_REFUSED_BORDER)
        );
        std::fs::remove_dir_all(&directory).expect("cleanup");
    }

    #[test]
    fn math_runs_preview_and_commit_unicode_glyphs_inside_math_only() {
        let mut host = ComposerHost::new("$ x ->", 160, 64).expect("host");
        host.handle_key(Key::End, false);
        let completion = host.math_completion().expect("pending arrow");
        assert_eq!(completion.preview, "→");
        assert_eq!(completion.replace, 4..6);
        let mut window = window_for(&host);
        assert!(host.present(&mut window).expect("present").is_some());
        assert!(
            host.cached_formula_count() > 0,
            "the preview glyph is rasterized for paint"
        );

        // A delimiter commits the glyph before inserting itself.
        assert!(host.handle_text(" "));
        assert_eq!(host.document().text(), "$ x → ");
        assert_eq!(host.document().cursor(), "$ x → ".len());
        assert!(host.math_completion().is_none());

        // A run character extends the ASCII run instead of committing early.
        let mut extended = ComposerHost::new("$ \\al", 160, 64).expect("host");
        extended.handle_key(Key::End, false);
        assert_eq!(extended.math_completion().expect("alpha").preview, "α");
        assert!(extended.handle_text("p"));
        assert_eq!(extended.document().text(), "$ \\alp");
        assert_eq!(
            extended.math_completion().expect("still alpha").preview,
            "α"
        );

        // Enter is a non-run key too: commit, then insert the newline.
        let mut newline = ComposerHost::new("$ ->", 160, 64).expect("host");
        newline.handle_key(Key::End, false);
        assert!(newline.handle_key(Key::Enter, false));
        assert_eq!(newline.document().text(), "$ →\n");

        // Plain prose stays prose.
        let mut prose = ComposerHost::new("x ->", 160, 64).expect("host");
        prose.handle_key(Key::End, false);
        assert!(prose.math_completion().is_none());
    }

    #[test]
    fn escaped_completion_cancels_without_editing_and_resumes_on_a_new_cursor() {
        let mut host = ComposerHost::new("$ \\alpha", 160, 64).expect("host");
        host.handle_key(Key::End, false);
        assert!(host.math_completion().is_some());
        // Escape goes through DismissSearch and cancels the innermost state.
        assert!(host.handle_shortcut(Shortcut::DismissSearch));
        assert!(host.math_completion().is_none());
        assert_eq!(host.document().text(), "$ \\alpha");
        assert!(!host.handle_shortcut(Shortcut::DismissSearch));

        // A repaint does not resurrect the dismissed preview.
        host.invalidate();
        assert!(host.render());
        assert!(host.math_completion().is_none());

        // A new cursor position lets completion resume, and the public commit
        // path makes one undoable edit.
        host.handle_key(Key::Home, false);
        host.handle_key(Key::End, false);
        assert_eq!(host.math_completion().expect("resumed").preview, "α");
        assert!(host.commit_completion());
        assert_eq!(host.document().text(), "$ α");
        assert!(host.handle_shortcut(Shortcut::Undo));
        assert_eq!(host.document().text(), "$ \\alpha");
    }

    #[test]
    fn resize_marks_the_host_dirty_again() {
        let mut host = ComposerHost::new("hello", 128, 64).expect("host");
        let mut window = window_for(&host);
        assert!(host.present(&mut window).expect("present").is_some());
        assert!(host.present(&mut window).expect("present").is_none());

        host.resize(96, 48).expect("resize");
        let mut smaller = window_for(&host);
        assert!(host.present(&mut smaller).expect("present").is_some());
        assert!(host.present(&mut smaller).expect("present").is_none());
    }

    #[cfg(unix)]
    #[test]
    fn live_streams_feed_l10_and_l12_blocks_and_fail_closed_on_oversize() {
        use crate::l10_cpu::sample_tree;
        use crate::stream::{MAX_STREAM_FRAME_BYTES, StreamTarget, encode_frame};
        use std::os::fd::IntoRawFd;
        use std::os::unix::net::UnixStream;
        use std::time::{Duration, Instant};

        let text = "intro\n```l10 module=\"plot\"\nlabel 1=Status\n```\n```l12 module=\"plot\" w=2 h=2\n```\ndone";
        let mut host = ComposerHost::new(text, 320, 240).expect("host");
        let l10_key = host.l10_keys().first().copied().expect("l10 key");
        let l12_key = host.l12_keys().first().copied().expect("l12 key");

        // Invalid fence keys are refused and the descriptor is closed.
        let (bad_reader, _bad_writer) = UnixStream::pair().expect("bad pair");
        assert!(host.attach_l10_stream(9999, bad_reader.into_raw_fd()).is_err());
        assert!(!host.stream_attached(StreamTarget::L10, 9999));

        let (l10_reader, mut l10_writer) = UnixStream::pair().expect("l10 pair");
        let (l12_reader, mut l12_writer) = UnixStream::pair().expect("l12 pair");
        host.attach_l10_stream(l10_key, l10_reader.into_raw_fd())
            .expect("attach l10");
        host.attach_l12_stream(l12_key, l12_reader.into_raw_fd())
            .expect("attach l12");
        assert!(host.stream_attached(StreamTarget::L10, l10_key));
        assert!(host.stream_attached(StreamTarget::L12, l12_key));

        // A framed L10 description and a framed L12 texture arrive through
        // real descriptors and mount into their blocks.
        let describe = host_protocol::describe_message(&sample_tree())
            .encode()
            .expect("framed description");
        let l10_frame = encode_frame(&describe).expect("l10 frame");
        let mut pixels = Vec::new();
        for _ in 0..4 {
            pixels.extend_from_slice(&[255, 0, 0, 255]);
        }
        let mut response = Vec::new();
        response.push(host_protocol::l12::REPLAY_VERSION);
        response.extend_from_slice(&host_protocol::l12::REPLAY_DONE.to_le_bytes());
        response.extend_from_slice(&(pixels.len() as u32).to_le_bytes());
        response.extend_from_slice(&pixels);
        let l12_frame = encode_frame(&response).expect("l12 frame");
        use std::io::Write;
        l10_writer.write_all(&l10_frame).expect("write l10");
        l12_writer.write_all(&l12_frame).expect("write l12");
        let deadline = Instant::now() + Duration::from_secs(5);
        let mut mounted = false;
        while Instant::now() < deadline {
            host.pump_stream_output();
            if host.l10_mount(l10_key).is_some()
                && host.l12_texture_dims(l12_key) == Some((2, 2))
            {
                mounted = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(mounted, "both streams should mount their blocks");
        assert!(host.l10_refusal(l10_key).is_none());
        assert!(host.l12_refusal(l12_key).is_none());

        // A length prefix over the cap fails closed: the L12 stream ends, the
        // block keeps its texture, and the refusal is stored on the block.
        let oversized = (MAX_STREAM_FRAME_BYTES as u32 + 1).to_be_bytes();
        l12_writer.write_all(&oversized).expect("write oversized");
        let deadline = Instant::now() + Duration::from_secs(5);
        let mut refused = false;
        while Instant::now() < deadline {
            host.pump_stream_output();
            if !host.stream_attached(StreamTarget::L12, l12_key)
                && host
                    .l12_refusal(l12_key)
                    .is_some_and(|refusal| refusal.contains("exceeds the"))
            {
                refused = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(refused, "an oversized frame should close the stream with a refusal");
        assert_eq!(host.l12_texture_dims(l12_key), Some((2, 2)));
        // The sibling L10 stream and its mount are untouched.
        assert!(host.stream_attached(StreamTarget::L10, l10_key));
        assert!(host.l10_mount(l10_key).is_some());

        // Closing the writer ends the L10 stream without a refusal.
        drop(l10_writer);
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline && host.stream_attached(StreamTarget::L10, l10_key) {
            host.pump_stream_output();
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(!host.stream_attached(StreamTarget::L10, l10_key));
        assert!(host.l10_refusal(l10_key).is_none());
        assert!(host.l10_mount(l10_key).is_some());
    }
}
