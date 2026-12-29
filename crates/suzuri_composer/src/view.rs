//! Tier-0 document view: paints a [`TextDocument`] into the CPU framebuffer.
//!
//! One paint clears the viewport and redraws the visible rows with the
//! built-in bitmap face, so the view needs no font files. With wrap on (the
//! default), long lines split into visual rows at the right edge; with wrap
//! off, text past the right edge is clipped by the surface. The view keeps
//! only a visual-row scroll offset and reads the document, so edits stay in
//! one place.

use crate::edit::{find_matches, SearchState, TextDocument};
use crate::math_cpu::{MathBlock, MathPlacement, RenderedFormula};
use crate::references_cpu::{bibliography_labels, citation_labels, reference_labels};
use crate::surface::{Color, CpuSurface};
use crate::terminal_region::{RegionMode, TerminalBlock, TerminalColors};
use crate::text::{cell_width, draw_text, line_height, TextScale, GLYPH_HEIGHT};
use crate::tiles::Rect;

use std::cell::RefCell;
use std::ops::Range;

/// Padding around the text area in font pixels, multiplied by the scale.
pub const PADDING: u32 = 4;

/// BeOS-style yellow header tab of a mounted terminal block.
pub const BLOCK_TAB_BACKGROUND: Color = Color {
    r: 245,
    g: 213,
    b: 71,
    a: 255,
};
/// Dark ink on the yellow block header tab.
pub const BLOCK_TAB_TEXT: Color = Color {
    r: 24,
    g: 24,
    b: 24,
    a: 255,
};
/// Amber highlight behind an unresolved `\ref(...)` statement.
pub const UNRESOLVED_REFERENCE_BACKGROUND: Color = Color {
    r: 227,
    g: 160,
    b: 8,
    a: 255,
};
/// Fill of the active search query and status bar.
pub const SEARCH_BAR_BACKGROUND: Color = Color {
    r: 232,
    g: 235,
    b: 240,
    a: 255,
};

/// Light or dark colour scheme for the Tier-0 view and its mounted blocks.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Theme {
    Light,
    Dark,
}

/// The colours of a [`DocumentView`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ViewColors {
    pub theme: Theme,
    pub background: Color,
    pub text: Color,
    pub selection: Color,
    pub cursor: Color,
    pub search_match: Color,
}

impl Default for ViewColors {
    fn default() -> Self {
        Self::light()
    }
}

impl ViewColors {
    pub fn light() -> Self {
        Self {
            theme: Theme::Light,
            background: Color {
                r: 255,
                g: 255,
                b: 255,
                a: 255,
            },
            text: Color {
                r: 24,
                g: 24,
                b: 24,
                a: 255,
            },
            selection: Color {
                r: 190,
                g: 214,
                b: 240,
                a: 255,
            },
            cursor: Color {
                r: 24,
                g: 24,
                b: 24,
                a: 255,
            },
            search_match: Color {
                r: 255,
                g: 236,
                b: 160,
                a: 255,
            },
        }
    }

    pub fn dark() -> Self {
        Self {
            theme: Theme::Dark,
            background: Color {
                r: 18,
                g: 18,
                b: 20,
                a: 255,
            },
            text: Color {
                r: 232,
                g: 234,
                b: 238,
                a: 255,
            },
            selection: Color {
                r: 52,
                g: 78,
                b: 110,
                a: 255,
            },
            cursor: Color {
                r: 232,
                g: 234,
                b: 238,
                a: 255,
            },
            search_match: Color {
                r: 120,
                g: 96,
                b: 32,
                a: 255,
            },
        }
    }

    fn is_dark(&self) -> bool {
        self.theme == Theme::Dark
    }

    pub fn search_bar_background(&self) -> Color {
        if self.is_dark() {
            Color {
                r: 44,
                g: 48,
                b: 56,
                a: 255,
            }
        } else {
            SEARCH_BAR_BACKGROUND
        }
    }

    pub fn search_bar_text(&self) -> Color {
        if self.is_dark() {
            Color {
                r: 232,
                g: 236,
                b: 244,
                a: 255,
            }
        } else {
            Color {
                r: 24,
                g: 24,
                b: 24,
                a: 255,
            }
        }
    }

    pub fn unresolved_reference_text(&self) -> Color {
        Color {
            r: 24,
            g: 24,
            b: 24,
            a: 255,
        }
    }

    pub fn block_tab_background(&self) -> Color {
        BLOCK_TAB_BACKGROUND
    }

    pub fn block_tab_text(&self) -> Color {
        BLOCK_TAB_TEXT
    }

    pub fn terminal_colors(&self) -> TerminalColors {
        TerminalColors::default()
    }

    pub fn card_background(&self) -> Color {
        if self.is_dark() {
            Color {
                r: 30,
                g: 32,
                b: 36,
                a: 255,
            }
        } else {
            Color {
                r: 248,
                g: 248,
                b: 245,
                a: 255,
            }
        }
    }

    pub fn card_border(&self) -> Color {
        if self.is_dark() {
            Color {
                r: 96,
                g: 104,
                b: 116,
                a: 255,
            }
        } else {
            Color {
                r: 150,
                g: 150,
                b: 145,
                a: 255,
            }
        }
    }

    pub fn button_background(&self) -> Color {
        if self.is_dark() {
            Color {
                r: 48,
                g: 52,
                b: 60,
                a: 255,
            }
        } else {
            Color {
                r: 228,
                g: 228,
                b: 222,
                a: 255,
            }
        }
    }

    pub fn refusal_background(&self) -> Color {
        Color {
            r: 227,
            g: 160,
            b: 8,
            a: 255,
        }
    }

    pub fn refusal_text(&self) -> Color {
        Color {
            r: 26,
            g: 26,
            b: 26,
            a: 255,
        }
    }

    pub fn formal_admitted_border(&self) -> Color {
        if self.is_dark() {
            Color {
                r: 154,
                g: 170,
                b: 192,
                a: 255,
            }
        } else {
            Color {
                r: 94,
                g: 110,
                b: 132,
                a: 255,
            }
        }
    }

    pub fn formal_refused_border(&self) -> Color {
        Color {
            r: 227,
            g: 160,
            b: 8,
            a: 255,
        }
    }

    pub fn formal_bounded_border(&self) -> Color {
        if self.is_dark() {
            Color {
                r: 96,
                g: 164,
                b: 226,
                a: 255,
            }
        } else {
            Color {
                r: 46,
                g: 116,
                b: 178,
                a: 255,
            }
        }
    }
}

/// A terminal block body rectangle painted into the viewport, keyed by the
/// block's opening source byte. The Android host maps these to overlay planes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PaintedBlockRect {
    pub key: usize,
    pub rect: Rect,
}

struct Geometry {
    scale: TextScale,
    pad: i32,
    cell_width: u32,
    line_height: u32,
    visible_lines: usize,
}

impl Geometry {
    fn new(height: u32, scale: TextScale) -> Self {
        let pad = scale.pixels(PADDING);
        let line_height = line_height(scale);
        let visible_lines = if height <= pad.saturating_mul(2) {
            0
        } else {
            ((height - pad * 2) / line_height) as usize
        };
        Self {
            scale,
            pad: pad as i32,
            cell_width: cell_width(scale),
            line_height,
            visible_lines,
        }
    }
}

/// A viewport onto a [`TextDocument`] with a visual-row scroll offset.
pub struct DocumentView {
    scale: TextScale,
    scroll_line: u32,
    wrap: bool,
    colors: ViewColors,
    layout_cache: RefCell<Option<LayoutCache>>,
    block_rects: RefCell<Vec<PaintedBlockRect>>,
}

impl Default for DocumentView {
    fn default() -> Self {
        Self::new(TextScale::ONE, ViewColors::default())
    }
}

impl DocumentView {
    pub fn new(scale: TextScale, colors: ViewColors) -> Self {
        Self {
            scale,
            scroll_line: 0,
            wrap: true,
            colors,
            layout_cache: RefCell::new(None),
            block_rects: RefCell::new(Vec::new()),
        }
    }

    /// Terminal block body rectangles painted by the last paint pass.
    pub fn painted_block_rects(&self) -> Vec<PaintedBlockRect> {
        self.block_rects.borrow().clone()
    }

    pub fn scale(&self) -> TextScale {
        self.scale
    }

    /// Change the glyph scale. The scroll offset stays as it is; callers
    /// repaint and clamp with `scroll_to_cursor` after a resize.
    pub fn set_scale(&mut self, scale: TextScale) {
        self.scale = scale;
        *self.layout_cache.get_mut() = None;
    }

    pub fn colors(&self) -> ViewColors {
        self.colors
    }

    pub fn set_colors(&mut self, colors: ViewColors) {
        self.colors = colors;
    }

    pub fn scroll_line(&self) -> u32 {
        self.scroll_line
    }

    pub fn set_scroll_line(&mut self, line: u32) {
        self.scroll_line = line;
    }

    pub fn wrap(&self) -> bool {
        self.wrap
    }

    /// Turn soft line wrapping on or off. The caller repaints after a change.
    pub fn set_wrap(&mut self, wrap: bool) {
        self.wrap = wrap;
        *self.layout_cache.get_mut() = None;
    }

    /// How many visual rows fit in a viewport of `height` pixels at the
    /// current scale.
    pub fn visible_lines(&self, height: u32) -> usize {
        Geometry::new(height, self.scale).visible_lines
    }

    /// Columns that fit on one visual row at `width` pixels, or `None` when
    /// wrapping is off.
    pub fn columns_for_width(&self, width: u32) -> Option<usize> {
        let geometry = Geometry::new(0, self.scale);
        self.columns_per_row(width, &geometry)
    }

    /// Adjust the scroll offset so the cursor row is inside a `width` by
    /// `height` viewport.
    pub fn scroll_to_cursor(&mut self, document: &TextDocument, width: u32, height: u32) {
        self.scroll_to_cursor_with_blocks(document, width, height, &[]);
    }

    /// Adjust the scroll offset so the cursor row is inside a `width` by
    /// `height` viewport that also shows `blocks`.
    pub fn scroll_to_cursor_with_blocks(
        &mut self,
        document: &TextDocument,
        width: u32,
        height: u32,
        blocks: &[TerminalBlock],
    ) {
        self.scroll_to_cursor_with_blocks_and_math(document, width, height, blocks, &[]);
    }

    /// Adjust the scroll offset so the cursor row is inside a `width` by
    /// `height` viewport that also shows terminal blocks and math blocks.
    pub fn scroll_to_cursor_with_blocks_and_math(
        &mut self,
        document: &TextDocument,
        width: u32,
        height: u32,
        blocks: &[TerminalBlock],
        math_blocks: &[MathBlock],
    ) {
        let visible = self.visible_lines(height);
        if visible == 0 {
            return;
        }
        let geometry = Geometry::new(height, self.scale);
        let text = document.text();
        let columns = self.columns_per_row(width, &geometry);
        let row = {
            let mut cache = self.layout_cache.borrow_mut();
            let rows = layout_rows_cached(&mut cache, document, columns, blocks, math_blocks);
            match row_for_cursor(text, rows, document.cursor()) {
                Some((index, _)) => index as u32,
                None => return,
            }
        };
        if row < self.scroll_line {
            self.scroll_line = row;
        } else if row >= self.scroll_line + visible as u32 {
            self.scroll_line = row + 1 - visible as u32;
        }
    }

    /// Columns that fit on one visual row at `width` pixels, or `None` when
    /// wrapping is off.
    fn columns_per_row(&self, width: u32, geometry: &Geometry) -> Option<usize> {
        if !self.wrap {
            return None;
        }
        let usable = i64::from(width) - i64::from(geometry.pad) * 2;
        if usable <= 0 {
            return Some(1);
        }
        Some(((usable / i64::from(geometry.cell_width)) as usize).max(1))
    }

    /// Paint the visible viewport: background, selection and search-match
    /// highlights, glyphs, and terminal blocks, then the cursor on top.
    pub fn paint(
        &self,
        surface: &mut CpuSurface,
        document: &TextDocument,
        search: Option<&SearchState>,
    ) {
        self.paint_with_blocks(surface, document, search, &[]);
    }

    /// Paint the visible viewport with `blocks` mounted as whole-row terminal
    /// rectangles at their marker lines.
    pub fn paint_with_blocks(
        &self,
        surface: &mut CpuSurface,
        document: &TextDocument,
        search: Option<&SearchState>,
        blocks: &[TerminalBlock],
    ) {
        self.paint_with_blocks_and_math(surface, document, search, blocks, &[]);
    }

    /// Paint the visible viewport with terminal `blocks` and rasterized display
    /// math `math_blocks` mounted at their source lines.
    pub fn paint_with_blocks_and_math(
        &self,
        surface: &mut CpuSurface,
        document: &TextDocument,
        search: Option<&SearchState>,
        blocks: &[TerminalBlock],
        math_blocks: &[MathBlock],
    ) {
        let geometry = Geometry::new(surface.height(), self.scale);
        self.block_rects.borrow_mut().clear();
        surface.fill_rect(
            Rect::new(0, 0, surface.width(), surface.height()),
            self.colors.background,
        );
        if geometry.visible_lines == 0 {
            return;
        }
        let text = document.text();
        let columns = self.columns_per_row(surface.width(), &geometry);
        let mut cache = self.layout_cache.borrow_mut();
        let rows = layout_rows_cached(&mut cache, document, columns, blocks, math_blocks);
        let selection = document.selected_range();
        let cursor_row = row_for_cursor(text, rows, document.cursor());
        let cursor = document.cursor();
        let concealed = concealed_marker_ranges(text, cursor);
        let citations = citation_labels(text);
        let mut unresolved: Vec<Range<usize>> = citations
            .iter()
            .filter(|label| !label.resolved)
            .map(|label| label.source.clone())
            .collect();
        let mut labels: Vec<(Range<usize>, String, bool)> = citations
            .into_iter()
            .map(|label| {
                let warning = !label.resolved;
                let text = label.text();
                (label.source, text, warning)
            })
            .collect();
        labels.extend(bibliography_labels(text).into_iter().map(|label| {
            let text = label.text();
            (label.source, text, false)
        }));
        let refs = reference_labels(text);
        for label in &refs {
            if label.target_range.is_none() {
                unresolved.push(label.source.clone());
            }
        }
        labels.extend(
            refs.iter()
                .filter(|label| label.target_range.is_some())
                .map(|label| {
                    let text = label.text();
                    (label.source.clone(), text, false)
                }),
        );
        let label_blanks: Vec<Range<usize>> = labels
            .iter()
            .filter(|(source, _, _)| !source.contains(&cursor))
            .map(|(source, _, _)| source.clone())
            .collect();
        let matches: Vec<Range<usize>> = match search {
            Some(search) if !search.query().is_empty() => find_matches(text, search.query()),
            _ => Vec::new(),
        };
        let first_visible = self.scroll_line as usize;
        let last_visible = first_visible.saturating_add(geometry.visible_lines);
        for (index, row) in rows.iter().enumerate() {
            if index < first_visible || index >= last_visible {
                continue;
            }
            let row_index = (index - first_visible) as i64;
            let y = i64::from(geometry.pad) + row_index * i64::from(geometry.line_height);
            let y = y.clamp(i64::from(i32::MIN), i64::from(i32::MAX)) as i32;
            if let Some((block_index, block_row)) = row.block {
                let starts_run = match rows.get(index.wrapping_sub(1)).and_then(|previous| previous.block) {
                    Some((previous_block, _)) if index > 0 => previous_block != block_index,
                    _ => true,
                };
                if starts_run {
                    if let Some(block) = blocks.get(block_index) {
                        let block_top_index = index as i64 - block_row as i64;
                        let top = i64::from(geometry.pad)
                            + (block_top_index - first_visible as i64) * i64::from(geometry.line_height);
                        let top = top.clamp(i64::from(i32::MIN), i64::from(i32::MAX)) as i32;
                        let width = block
                            .region
                            .cols()
                            .saturating_mul(geometry.cell_width as usize)
                            .min(u32::MAX as usize) as u32;
                        surface.fill_rect(
                            Rect::new(geometry.pad, top, width, geometry.line_height),
                            self.colors.block_tab_background(),
                        );
                        let label = block_label(block, block.region.cols());
                        draw_text(
                            surface,
                            geometry.pad,
                            top,
                            &label,
                            geometry.scale,
                            self.colors.block_tab_text(),
                        );
                        if !block.rolled_up {
                            let terminal_top = (i64::from(top) + i64::from(geometry.line_height))
                                .clamp(i64::from(i32::MIN), i64::from(i32::MAX))
                                as i32;
                            let height = block
                                .region
                                .rows()
                                .saturating_mul(geometry.line_height as usize)
                                .min(u32::MAX as usize)
                                as u32;
                            block.region.paint(
                                surface,
                                Rect::new(geometry.pad, terminal_top, width, height),
                                geometry.scale,
                                self.colors.terminal_colors(),
                            );
                            self.block_rects.borrow_mut().push(PaintedBlockRect {
                                key: block.source.start,
                                rect: Rect::new(geometry.pad, terminal_top, width, height),
                            });
                        }
                    }
                }
                continue;
            }
            if let Some((math_index, math_row)) = row.math {
                if math_row == 0 {
                    if let Some(math_block) = math_blocks.get(math_index) {
                        let block_top_index = index as i64 - math_row as i64;
                        let top = i64::from(geometry.pad)
                            + (block_top_index - first_visible as i64)
                                * i64::from(geometry.line_height);
                        let top = top.clamp(i64::from(i32::MIN), i64::from(i32::MAX)) as i32;
                        let usable =
                            i64::from(surface.width()) - i64::from(geometry.pad) * 2;
                        let centered =
                            (usable - i64::from(math_block.formula.width)).max(0) / 2;
                        let x = i64::from(geometry.pad) + centered;
                        let x = x.clamp(i64::from(i32::MIN), i64::from(i32::MAX)) as i32;
                        surface.blend_rgba(
                            x,
                            top,
                            math_block.formula.width,
                            math_block.formula.height,
                            &math_block.formula.pixels,
                        );
                    }
                }
                continue;
            }
            if let Some((start, end)) = selection {
                fill_span(
                    surface,
                    &geometry,
                    text,
                    row,
                    y,
                    start..end,
                    self.colors.selection,
                );
            }
            for span in &matches {
                fill_span(
                    surface,
                    &geometry,
                    text,
                    row,
                    y,
                    span.clone(),
                    self.colors.search_match,
                );
            }
            let row_inline: Vec<&MathBlock> = math_blocks
                .iter()
                .filter(|block| {
                    block.placement == MathPlacement::Inline
                        && block.source.start >= row.start
                        && block.source.end <= row.end
                        && !block.source.contains(&document.cursor())
                })
                .collect();
            if let Some(row_text) = text.get(row.start..row.end) {
                let mut blanks = concealed.clone();
                blanks.extend(label_blanks.iter().cloned());
                blanks.extend(row_inline.iter().map(|block| block.source.clone()));
                draw_row_text(
                    surface,
                    &geometry,
                    row_text,
                    row.start,
                    y,
                    self.colors.text,
                    &blanks,
                );
            }
            for warning in &unresolved {
                let start = warning.start.max(row.start);
                let end = warning.end.min(row.end);
                if start >= end {
                    continue;
                }
                let start_column = char_column(text, row.start, start);
                let end_column = char_column(text, row.start, end);
                if end_column <= start_column {
                    continue;
                }
                let x = i64::from(geometry.pad)
                    + i64::from(start_column) * i64::from(geometry.cell_width);
                let x = x.clamp(i64::from(i32::MIN), i64::from(i32::MAX)) as i32;
                let width = (end_column - start_column).saturating_mul(geometry.cell_width);
                surface.fill_rect(
                    Rect::new(x, y, width, geometry.line_height),
                    UNRESOLVED_REFERENCE_BACKGROUND,
                );
                if let Some(segment) = text.get(start..end) {
                    draw_text(
                        surface,
                        x,
                        y,
                        segment,
                        geometry.scale,
                        self.colors.unresolved_reference_text(),
                    );
                }
            }
            for block in row_inline {
                let start_column = char_column(text, row.start, block.source.start);
                let end_column = char_column(text, row.start, block.source.end);
                if end_column <= start_column {
                    continue;
                }
                let x = i64::from(geometry.pad)
                    + i64::from(start_column) * i64::from(geometry.cell_width);
                let x = x.clamp(i64::from(i32::MIN), i64::from(i32::MAX)) as i32;
                let width = (end_column - start_column)
                    .saturating_mul(geometry.cell_width);
                // Align the formula baseline with the bitmap text ascent, and
                // clip it to its source columns and line row so it never
                // overlaps the neighboring text.
                let ascent = geometry.scale.pixels(GLYPH_HEIGHT);
                let top = y
                    + ascent as i32
                    - block.formula.baseline as i32;
                let clip = Rect::new(x, y, width, geometry.line_height);
                surface.blend_rgba_clipped(
                    x,
                    top,
                    block.formula.width,
                    block.formula.height,
                    &block.formula.pixels,
                    clip,
                );
            }
            for (source, label_text, warning) in &labels {
                if source.contains(&cursor)
                    || source.start < row.start
                    || source.start > row.end
                {
                    continue;
                }
                let start_column = char_column(text, row.start, source.start);
                let available = char_column(text, row.start, row.end)
                    .saturating_sub(start_column) as usize;
                if available == 0 {
                    continue;
                }
                let visible: String = label_text.chars().take(available).collect();
                let x = i64::from(geometry.pad)
                    + i64::from(start_column) * i64::from(geometry.cell_width);
                let x = x.clamp(i64::from(i32::MIN), i64::from(i32::MAX)) as i32;
                if *warning {
                    let width = visible
                        .chars()
                        .count()
                        .saturating_mul(geometry.cell_width as usize)
                        .min(u32::MAX as usize) as u32;
                    surface.fill_rect(
                        Rect::new(x, y, width, geometry.line_height),
                        UNRESOLVED_REFERENCE_BACKGROUND,
                    );
                    draw_text(
                        surface,
                        x,
                        y,
                        &visible,
                        geometry.scale,
                        self.colors.unresolved_reference_text(),
                    );
                } else {
                    draw_text(surface, x, y, &visible, geometry.scale, self.colors.text);
                }
            }
            if let Some((cursor_index, column)) = cursor_row {
                if cursor_index == index {
                    let x = i64::from(geometry.pad)
                        + i64::from(column) * i64::from(geometry.cell_width);
                    let x = x.clamp(i64::from(i32::MIN), i64::from(i32::MAX)) as i32;
                    surface.fill_rect(
                        Rect::new(
                            x,
                            y,
                            geometry.scale.pixels(1),
                            geometry.scale.pixels(GLYPH_HEIGHT),
                        ),
                        self.colors.cursor,
                    );
                }
            }
        }
        if let Some(search) = search {
            if search.is_active() {
                paint_search_bar(surface, &geometry, search, text, self.colors);
            }
        }
    }

    /// Paint the pending ASCII-to-Unicode math completion glyph over the run
    /// it would replace. The run's ASCII columns are cleared first so the
    /// preview shows the glyph without changing the document.
    pub fn paint_completion_preview(
        &self,
        surface: &mut CpuSurface,
        document: &TextDocument,
        replace: Range<usize>,
        blocks: &[TerminalBlock],
        math_blocks: &[MathBlock],
        formula: &RenderedFormula,
    ) {
        let geometry = Geometry::new(surface.height(), self.scale);
        if geometry.visible_lines == 0 {
            return;
        }
        let text = document.text();
        let columns = self.columns_per_row(surface.width(), &geometry);
        let (index, row_start) = {
            let mut cache = self.layout_cache.borrow_mut();
            let rows = layout_rows_cached(&mut cache, document, columns, blocks, math_blocks);
            let Some((index, row)) = rows.iter().enumerate().find(|(_, row)| {
                row.block.is_none()
                    && row.math.is_none()
                    && row.start <= replace.start
                    && replace.end <= row.end
            }) else {
                return;
            };
            (index, row.start)
        };
        let first_visible = self.scroll_line as usize;
        if index < first_visible || index >= first_visible + geometry.visible_lines {
            return;
        }
        let row_index = (index - first_visible) as i64;
        let y = i64::from(geometry.pad) + row_index * i64::from(geometry.line_height);
        let y = y.clamp(i64::from(i32::MIN), i64::from(i32::MAX)) as i32;
        let start_column = char_column(text, row_start, replace.start);
        let end_column = char_column(text, row_start, replace.end);
        if end_column <= start_column {
            return;
        }
        let x = i64::from(geometry.pad)
            + i64::from(start_column) * i64::from(geometry.cell_width);
        let x = x.clamp(i64::from(i32::MIN), i64::from(i32::MAX)) as i32;
        let width = (end_column - start_column).saturating_mul(geometry.cell_width);
        surface.fill_rect(
            Rect::new(x, y, width, geometry.line_height),
            self.colors.background,
        );
        let ascent = geometry.scale.pixels(GLYPH_HEIGHT);
        let top = y + ascent as i32 - formula.baseline as i32;
        let clip = Rect::new(x, y, width, geometry.line_height);
        surface.blend_rgba_clipped(
            x,
            top,
            formula.width,
            formula.height,
            &formula.pixels,
            clip,
        );
    }

    /// Map a tap point to the document byte offset on the nearest character
    /// boundary, clamped to the visual row end. `width` is the viewport
    /// width, which sets the wrap columns.
    pub fn offset_at(&self, x: i32, y: i32, document: &TextDocument, width: u32) -> usize {
        self.offset_at_with_blocks(x, y, document, width, &[])
    }

    /// The block whose yellow header tab row contains the tap point. A tap
    /// on the terminal grid rows is not a header tap.
    pub fn block_header_at(
        &self,
        x: i32,
        y: i32,
        document: &TextDocument,
        width: u32,
        blocks: &[TerminalBlock],
        math_blocks: &[MathBlock],
    ) -> Option<usize> {
        let geometry = Geometry::new(0, self.scale);
        if x < geometry.pad {
            return None;
        }
        let row = ((i64::from(y) - i64::from(geometry.pad)) / i64::from(geometry.line_height))
            .max(0) as u32;
        let target_row = self.scroll_line.saturating_add(row) as usize;
        let columns = self.columns_per_row(width, &geometry);
        let (block_index, block_row) = {
            let mut cache = self.layout_cache.borrow_mut();
            let rows = layout_rows_cached(&mut cache, document, columns, blocks, math_blocks);
            rows.get(target_row).and_then(|row| row.block)?
        };
        if block_row != 0 {
            return None;
        }
        let block = blocks.get(block_index)?;
        let tab_width = block
            .region
            .cols()
            .saturating_mul(geometry.cell_width as usize)
            .min(i32::MAX as usize) as i32;
        if x > geometry.pad.saturating_add(tab_width) {
            return None;
        }
        Some(block_index)
    }

    /// The terminal block whose open grid rows contain the tap point. A tap
    /// on the yellow header tab is a header tap, not a grid tap.
    pub fn block_body_at(
        &self,
        x: i32,
        y: i32,
        document: &TextDocument,
        width: u32,
        blocks: &[TerminalBlock],
        math_blocks: &[MathBlock],
    ) -> Option<usize> {
        let geometry = Geometry::new(0, self.scale);
        if x < geometry.pad {
            return None;
        }
        let row = ((i64::from(y) - i64::from(geometry.pad)) / i64::from(geometry.line_height))
            .max(0) as u32;
        let target_row = self.scroll_line.saturating_add(row) as usize;
        let columns = self.columns_per_row(width, &geometry);
        let (block_index, block_row) = {
            let mut cache = self.layout_cache.borrow_mut();
            let rows = layout_rows_cached(&mut cache, document, columns, blocks, math_blocks);
            rows.get(target_row).and_then(|row| row.block)?
        };
        if block_row == 0 {
            return None;
        }
        let block = blocks.get(block_index)?;
        let body_width = block
            .region
            .cols()
            .saturating_mul(geometry.cell_width as usize)
            .min(i32::MAX as usize) as i32;
        if x > geometry.pad.saturating_add(body_width) {
            return None;
        }
        Some(block_index)
    }

    /// The image block (display math, L10 tree, or L12 texture) whose first
    /// bitmap row contains the tap point. A tap on the header row of a mounted
    /// block is a block-tab tap.
    pub fn image_block_header_at(
        &self,
        x: i32,
        y: i32,
        document: &TextDocument,
        width: u32,
        blocks: &[TerminalBlock],
        math_blocks: &[MathBlock],
    ) -> Option<usize> {
        let geometry = Geometry::new(0, self.scale);
        if x < geometry.pad {
            return None;
        }
        let row = ((i64::from(y) - i64::from(geometry.pad)) / i64::from(geometry.line_height))
            .max(0) as u32;
        let target_row = self.scroll_line.saturating_add(row) as usize;
        let columns = self.columns_per_row(width, &geometry);
        let (image_index, image_row) = {
            let mut cache = self.layout_cache.borrow_mut();
            let rows = layout_rows_cached(&mut cache, document, columns, blocks, math_blocks);
            rows.get(target_row).and_then(|row| row.math)?
        };
        if image_row != 0 {
            return None;
        }
        math_blocks.get(image_index)?;
        Some(image_index)
    }

    /// The image block under a tap point, with the point in block pixels.
    /// Returns `None` on text rows, terminal blocks, and outside the viewport.
    pub fn image_block_point_at(
        &self,
        x: i32,
        y: i32,
        document: &TextDocument,
        width: u32,
        blocks: &[TerminalBlock],
        math_blocks: &[MathBlock],
    ) -> Option<(usize, i32, i32)> {
        let geometry = Geometry::new(0, self.scale);
        if x < geometry.pad {
            return None;
        }
        let row = (i64::from(y) - i64::from(geometry.pad)) / i64::from(geometry.line_height);
        if row < 0 {
            return None;
        }
        let target_row = self.scroll_line as usize + row as usize;
        let columns = self.columns_per_row(width, &geometry);
        let (image_index, image_row) = {
            let mut cache = self.layout_cache.borrow_mut();
            let rows = layout_rows_cached(&mut cache, document, columns, blocks, math_blocks);
            rows.get(target_row).and_then(|row| row.math)?
        };
        let block = math_blocks.get(image_index)?;
        let block_start_row = target_row.saturating_sub(image_row);
        let top = i64::from(geometry.pad)
            + (block_start_row as i64 - self.scroll_line as i64) * i64::from(geometry.line_height);
        let top = top.clamp(i64::from(i32::MIN), i64::from(i32::MAX)) as i32;
        let relative_x = x.saturating_sub(geometry.pad);
        let relative_y = y.saturating_sub(top).clamp(0, i32::MAX);
        let max_y = i64::from(block.formula.height);
        if i64::from(relative_y) >= max_y {
            return None;
        }
        Some((image_index, relative_x, relative_y))
    }

    /// Map a tap point, treating a tap on a terminal block as a tap on the
    /// block's first source byte.
    pub fn offset_at_with_blocks(
        &self,
        x: i32,
        y: i32,
        document: &TextDocument,
        width: u32,
        blocks: &[TerminalBlock],
    ) -> usize {
        self.offset_at_with_blocks_and_math(x, y, document, width, blocks, &[])
    }

    /// Map a tap point across terminal blocks and display math blocks. A tap
    /// on either block maps to the block's first source byte so the editor can
    /// reveal its source or place the caret there.
    pub fn offset_at_with_blocks_and_math(
        &self,
        x: i32,
        y: i32,
        document: &TextDocument,
        width: u32,
        blocks: &[TerminalBlock],
        math_blocks: &[MathBlock],
    ) -> usize {
        let geometry = Geometry::new(0, self.scale);
        let row = (i64::from(y) - i64::from(geometry.pad)) / i64::from(geometry.line_height);
        let row = row.max(0) as u32;
        let target_row = self.scroll_line.saturating_add(row) as usize;
        let column = ((i64::from(x) - i64::from(geometry.pad)) / i64::from(geometry.cell_width))
            .max(0) as usize;
        let text = document.text();
        let columns = self.columns_per_row(width, &geometry);
        let (target, last_end) = {
            let mut cache = self.layout_cache.borrow_mut();
            let rows = layout_rows_cached(&mut cache, document, columns, blocks, math_blocks);
            (rows.get(target_row).copied(), last_text_end(rows))
        };
        let Some(target) = target else {
            return last_end;
        };
        if let Some((block_index, _)) = target.block {
            return blocks
                .get(block_index)
                .map_or(0, |block| block.source.start);
        }
        if let Some((math_index, _)) = target.math {
            return math_blocks
                .get(math_index)
                .map_or(0, |block| block.source.start);
        }
        let row_text = text.get(target.start..target.end).unwrap_or("");
        target.start + char_offset(row_text, column)
    }
}

/// Paint the active search query and `n/m` or `no match` status over the
/// bottom viewport row.
fn paint_search_bar(
    surface: &mut CpuSurface,
    geometry: &Geometry,
    search: &SearchState,
    text: &str,
    colors: ViewColors,
) {
    if geometry.visible_lines == 0 {
        return;
    }
    let row = geometry.visible_lines.saturating_sub(1) as i64;
    let y = i64::from(geometry.pad) + row * i64::from(geometry.line_height);
    let y = y.clamp(i64::from(i32::MIN), i64::from(i32::MAX)) as i32;
    surface.fill_rect(
        Rect::new(0, y, surface.width(), geometry.line_height),
        colors.search_bar_background(),
    );
    let label = search.label(text);
    let visible = if label.is_empty() {
        format!("/{}", search.query())
    } else {
        format!("/{}  {label}", search.query())
    };
    let columns = ((surface.width().saturating_sub(geometry.pad as u32 * 2)
        / geometry.cell_width.max(1)) as usize)
        .max(1);
    let visible: String = visible.chars().take(columns).collect();
    draw_text(
        surface,
        geometry.pad,
        y,
        &visible,
        geometry.scale,
        colors.search_bar_text(),
    );
}

fn block_label(block: &TerminalBlock, columns: usize) -> String {
    let mut label = block.title.clone();
    if block.mode == RegionMode::Pty {
        // The suffix tells the user that a tap on this header attaches a live
        // shell (or that one is already attached).
        label.push_str(if block.attached { " [live]" } else { " [run]" });
    }
    if block.rolled_up {
        label.push_str(" (rolled up)");
    }
    label.chars().take(columns).collect()
}

fn last_text_end(rows: &[VisualRow]) -> usize {
    rows.iter()
        .rev()
        .find(|row| row.block.is_none() && row.math.is_none())
        .map_or(0, |row| row.end)
}

/// One visual row: the byte range of a line chunk (excluding its newline), or
/// the block row of a terminal block or display math block.
#[derive(Clone, Copy)]
struct VisualRow {
    start: usize,
    end: usize,
    block: Option<(usize, usize)>,
    math: Option<(usize, usize)>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct BlockLayoutKey {
    first_line: usize,
    last_line: usize,
    rolled_up: bool,
    grid_rows: usize,
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct MathLayoutKey {
    first_line: usize,
    last_line: usize,
    rows: usize,
    placement: MathPlacement,
}

struct LayoutCache {
    revision: u64,
    text_len: usize,
    text_ptr: usize,
    columns: Option<usize>,
    blocks: Vec<BlockLayoutKey>,
    math_blocks: Vec<MathLayoutKey>,
    rows: Vec<VisualRow>,
}

/// Return the visual rows for the current document revision, reusing the
/// cached rows when the text, wrap width, and mounted blocks are unchanged.
/// Scrolling and cursor movement do not invalidate the cache.
fn layout_rows_cached<'a>(
    cache: &'a mut Option<LayoutCache>,
    document: &TextDocument,
    columns: Option<usize>,
    blocks: &[TerminalBlock],
    math_blocks: &[MathBlock],
) -> &'a [VisualRow] {
    let text = document.text();
    let text_ptr = text.as_ptr() as usize;
    let is_current = cache.as_ref().is_some_and(|cached| {
        cached.revision == document.revision()
            && cached.text_len == text.len()
            && cached.text_ptr == text_ptr
            && cached.columns == columns
            && cached.blocks.len() == blocks.len()
            && cached.math_blocks.len() == math_blocks.len()
            && cached.blocks.iter().zip(blocks).all(|(key, block)| {
                key.first_line == block.first_line
                    && key.last_line == block.last_line
                    && key.rolled_up == block.rolled_up
                    && key.grid_rows == block.region.rows()
            })
            && cached
                .math_blocks
                .iter()
                .zip(math_blocks)
                .all(|(key, block)| {
                    key.first_line == block.first_line
                        && key.last_line == block.last_line
                        && key.rows == block.rows
                        && key.placement == block.placement
                })
    });
    if !is_current {
        let rows = layout_rows(text, columns, blocks, math_blocks);
        let block_keys = blocks
            .iter()
            .map(|block| BlockLayoutKey {
                first_line: block.first_line,
                last_line: block.last_line,
                rolled_up: block.rolled_up,
                grid_rows: block.region.rows(),
            })
            .collect();
        let math_keys = math_blocks
            .iter()
            .map(|block| MathLayoutKey {
                first_line: block.first_line,
                last_line: block.last_line,
                rows: block.rows,
                placement: block.placement,
            })
            .collect();
        *cache = Some(LayoutCache {
            revision: document.revision(),
            text_len: text.len(),
            text_ptr,
            columns,
            blocks: block_keys,
            math_blocks: math_keys,
            rows,
        });
    }
    match cache.as_ref() {
        Some(cached) => cached.rows.as_slice(),
        None => &[],
    }
}

/// Split the document into visual rows. A line that is longer than `columns`
/// characters (when wrapping is on) becomes several rows; an empty line is
/// one empty row. Source lines covered by a terminal block become that
/// block's grid rows instead of text, and source lines covered by a display
/// math block become that block's bitmap rows.
fn layout_rows(
    text: &str,
    columns: Option<usize>,
    blocks: &[TerminalBlock],
    math_blocks: &[MathBlock],
) -> Vec<VisualRow> {
    let mut rows = Vec::new();
    let mut line_start = 0;
    for (line_index, line) in text.split('\n').enumerate() {
        if let Some(block_index) = blocks
            .iter()
            .position(|block| line_index >= block.first_line && line_index <= block.last_line)
        {
            let block = &blocks[block_index];
            if line_index == block.first_line {
                for block_row in 0..block.visual_rows() {
                    rows.push(VisualRow {
                        start: 0,
                        end: 0,
                        block: Some((block_index, block_row)),
                        math: None,
                    });
                }
            }
            line_start += line.len() + 1;
            continue;
        }
        if let Some(math_index) = math_blocks.iter().position(|block| {
            block.placement == MathPlacement::Replace
                && line_index >= block.first_line
                && line_index <= block.last_line
        }) {
            if let Some(math_block) = math_blocks.get(math_index) {
                if line_index == math_block.first_line {
                    for math_row in 0..math_block.rows {
                        rows.push(VisualRow {
                            start: 0,
                            end: 0,
                            block: None,
                            math: Some((math_index, math_row)),
                        });
                    }
                }
            }
            line_start += line.len() + 1;
            continue;
        }
        match columns {
            Some(columns) => {
                let mut chunk_start = 0;
                let mut count = 0;
                for (offset, _) in line.char_indices() {
                    if count == columns {
                        rows.push(VisualRow {
                            start: line_start + chunk_start,
                            end: line_start + offset,
                            block: None,
                            math: None,
                        });
                        chunk_start = offset;
                        count = 0;
                    }
                    count += 1;
                }
                rows.push(VisualRow {
                    start: line_start + chunk_start,
                    end: line_start + line.len(),
                    block: None,
                    math: None,
                });
            }
            None => rows.push(VisualRow {
                start: line_start,
                end: line_start + line.len(),
                block: None,
                math: None,
            }),
        }
        for (math_index, math_block) in math_blocks.iter().enumerate() {
            if math_block.placement == MathPlacement::BelowLine
                && math_block.first_line == line_index
            {
                for math_row in 0..math_block.rows {
                    rows.push(VisualRow {
                        start: 0,
                        end: 0,
                        block: None,
                        math: Some((math_index, math_row)),
                    });
                }
            }
        }
        line_start += line.len() + 1;
    }
    rows
}

/// The visual row and character column that owns the cursor. At a wrap
/// boundary the cursor belongs to the start of the next row; at a line end it
/// belongs to the end of the line's last row. Terminal block rows hold no
/// cursor.
fn row_for_cursor(text: &str, rows: &[VisualRow], cursor: usize) -> Option<(usize, u32)> {
    let mut found = None;
    for (index, row) in rows.iter().enumerate() {
        if row.block.is_some() || row.math.is_some() {
            continue;
        }
        if cursor < row.start || cursor > row.end {
            continue;
        }
        found = Some((index, char_column(text, row.start, cursor)));
        if cursor < row.end {
            break;
        }
        if let Some(next) = rows.get(index + 1) {
            if next.block.is_none()
                && next.math.is_none()
                && next.start == cursor
                && next.end > cursor
            {
                continue;
            }
        }
        break;
    }
    found
}

fn char_column(text: &str, row_start: usize, offset: usize) -> u32 {
    text.get(row_start..offset)
        .map_or(0, |span| span.chars().count() as u32)
}

fn char_offset(line: &str, column: usize) -> usize {
    match line.char_indices().nth(column) {
        Some((offset, _)) => offset,
        None => line.len(),
    }
}

fn draw_row_text(
    surface: &mut CpuSurface,
    geometry: &Geometry,
    row_text: &str,
    row_start: usize,
    y: i32,
    color: Color,
    concealed: &[Range<usize>],
) {
    if concealed.is_empty() {
        draw_text(surface, geometry.pad, y, row_text, geometry.scale, color);
        return;
    }
    let mut visible = String::with_capacity(row_text.len());
    for (offset, character) in row_text.char_indices() {
        let at = row_start + offset;
        if concealed.iter().any(|range| range.contains(&at)) {
            visible.push(' ');
        } else {
            visible.push(character);
        }
    }
    draw_text(surface, geometry.pad, y, &visible, geometry.scale, color);
}

/// Byte ranges of `#id` marker tokens: `#` followed by ASCII alphanumerics.
fn id_marker_ranges(text: &str) -> Vec<Range<usize>> {
    let bytes = text.as_bytes();
    let mut markers = Vec::new();
    let mut at = 0usize;
    while at < bytes.len() {
        if bytes.get(at) == Some(&b'#') {
            let mut end = at + 1;
            while bytes.get(end).is_some_and(u8::is_ascii_alphanumeric) {
                end += 1;
            }
            if end > at + 1 {
                markers.push(at..end);
                at = end;
                continue;
            }
        }
        at += 1;
    }
    markers
}

/// Marker ranges to conceal: those the cursor is not inside.
fn concealed_marker_ranges(text: &str, cursor: usize) -> Vec<Range<usize>> {
    id_marker_ranges(text)
        .into_iter()
        .filter(|range| !range.contains(&cursor))
        .collect()
}

fn fill_span(
    surface: &mut CpuSurface,
    geometry: &Geometry,
    text: &str,
    row: &VisualRow,
    y: i32,
    range: Range<usize>,
    color: Color,
) {
    let start = range.start.max(row.start);
    let end = range.end.min(row.end);
    if start >= end {
        return;
    }
    let start_column = char_column(text, row.start, start);
    let end_column = char_column(text, row.start, end);
    if end_column <= start_column {
        return;
    }
    let x = i64::from(geometry.pad)
        + i64::from(start_column) * i64::from(geometry.cell_width);
    let width = (end_column - start_column).saturating_mul(geometry.cell_width);
    surface.fill_rect(
        Rect::new(x as i32, y, width, geometry.line_height),
        color,
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    const BACKGROUND: Color = Color {
        r: 255,
        g: 255,
        b: 255,
        a: 255,
    };
    const INK: Color = Color {
        r: 24,
        g: 24,
        b: 24,
        a: 255,
    };
    const SELECTION: Color = Color {
        r: 190,
        g: 214,
        b: 240,
        a: 255,
    };
    const MATCH: Color = Color {
        r: 255,
        g: 236,
        b: 160,
        a: 255,
    };

    fn colors() -> ViewColors {
        ViewColors {
            theme: Theme::Light,
            background: BACKGROUND,
            text: INK,
            selection: SELECTION,
            cursor: INK,
            search_match: MATCH,
        }
    }

    #[test]
    fn paint_draws_text_selection_and_cursor() {
        let mut surface = CpuSurface::new(128, 64).expect("surface");
        let mut document = TextDocument::new("AB\nCD");
        document.select_range(1, 2);
        let view = DocumentView::new(TextScale::ONE, colors());

        view.paint(&mut surface, &document, None);

        // Background clears the whole viewport.
        assert_eq!(surface.pixel(0, 0), Some(BACKGROUND));
        assert_eq!(surface.pixel(127, 63), Some(BACKGROUND));
        // 'A' starts at padding x = 4; its top row 01110 lights x = 5.
        assert_eq!(surface.pixel(4, 4), Some(BACKGROUND));
        assert_eq!(surface.pixel(5, 4), Some(INK));
        // 'B' cell x = 10..16: row 0 11110 lights x = 10..14, x = 14 keeps the
        // selection highlight.
        assert_eq!(surface.pixel(10, 4), Some(INK));
        assert_eq!(surface.pixel(14, 4), Some(SELECTION));
        // Cursor sits at column 2 (x = 16) on line 0 and is 7 pixels tall.
        assert_eq!(surface.pixel(16, 4), Some(INK));
        assert_eq!(surface.pixel(16, 10), Some(INK));
        assert_eq!(surface.pixel(16, 11), Some(BACKGROUND));
        // Second line is 8 pixels lower; 'C' top row 01110 lights x = 5.
        assert_eq!(surface.pixel(5, 12), Some(INK));
    }

    #[test]
    fn search_matches_get_a_highlight_behind_glyphs() {
        let mut surface = CpuSurface::new(128, 64).expect("surface");
        let document = TextDocument::new("aaa\nbbb");
        let mut search = SearchState::new();
        search.set_query(document.text(), "bb", 0);
        let view = DocumentView::new(TextScale::ONE, colors());

        view.paint(&mut surface, &document, Some(&search));

        // "bb" covers line 1 columns 0..2 (x = 4..16, y = 12..20).
        // 'b' row 0 is 10000: x = 4 is ink, the empty cell end x = 8 keeps the
        // match highlight.
        assert_eq!(surface.pixel(4, 12), Some(INK));
        assert_eq!(surface.pixel(8, 12), Some(MATCH));
        // The unmatched line stays on the background.
        assert_eq!(surface.pixel(8, 4), Some(BACKGROUND));
        // Outside the highlight, after the third 'b' cell (x = 16..22), the
        // background shows again.
        assert_eq!(surface.pixel(22, 12), Some(BACKGROUND));
    }

    #[test]
    fn active_search_paints_its_query_and_status_bar() {
        let mut surface = CpuSurface::new(128, 64).expect("surface");
        let document = TextDocument::new("aaa\nbbb");
        let mut search = SearchState::new();
        search.set_query(document.text(), "bb", 0);
        let view = DocumentView::new(TextScale::ONE, colors());

        view.paint(&mut surface, &document, Some(&search));

        // scale 1: pad 4, line height 8, 7 rows; the bar covers the last row
        // (y = 52..60).
        assert_eq!(surface.pixel(0, 52), Some(SEARCH_BAR_BACKGROUND));
        let has_ink = (4..100).any(|x| {
            (52..60).any(|y| {
                surface.pixel(x, y) != Some(SEARCH_BAR_BACKGROUND)
                    && surface.pixel(x, y) != Some(BACKGROUND)
            })
        });
        assert!(has_ink, "the search query should paint its status text");

        search.dismiss();
        view.paint(&mut surface, &document, Some(&search));
        assert_eq!(surface.pixel(0, 52), Some(BACKGROUND));
    }

    #[test]
    fn scroll_to_cursor_keeps_the_cursor_line_visible() {
        let mut surface = CpuSurface::new(128, 32).expect("surface");
        let text = "L0\nL1\nL2\nL3\nL4\nL5\nL6\nL7\nL8\nL9";
        let mut document = TextDocument::new(text);
        let mut view = DocumentView::new(TextScale::ONE, colors());
        // 32 - 2 * 4 = 24 pixels of text area, 8 pixels per line.
        assert_eq!(view.visible_lines(32), 3);
        assert_eq!(view.visible_lines(4), 0);

        let line_eight = text.find("L8").expect("L8");
        document.set_cursor(line_eight);
        view.scroll_to_cursor(&document, 128, 32);
        assert_eq!(view.scroll_line(), 6);

        document.set_cursor(0);
        view.scroll_to_cursor(&document, 128, 32);
        assert_eq!(view.scroll_line(), 0);

        // Painting a scrolled view draws the lines in view.
        document.set_cursor(line_eight);
        view.scroll_to_cursor(&document, 128, 32);
        view.paint(&mut surface, &document, None);
        // The view scrolls to lines 6..=8; line 6 is at the top (y = 4),
        // line 8 is two rows lower (y = 20).
        assert_eq!(surface.pixel(4, 4), Some(INK));
        assert_eq!(surface.pixel(4, 20), Some(INK));
        assert_eq!(surface.pixel(4, 27), Some(BACKGROUND));
    }

    #[test]
    fn offset_at_maps_a_tap_to_a_byte_offset() {
        let text = "AB\nCD";
        let document = TextDocument::new(text);
        let view = DocumentView::new(TextScale::ONE, colors());
        // x = 4..10 is column 0, x = 10..16 is column 1, x = 16.. is the end.
        assert_eq!(view.offset_at(4, 4, &document, 128), 0);
        assert_eq!(view.offset_at(12, 4, &document, 128), 1);
        assert_eq!(view.offset_at(60, 4, &document, 128), 2);
        // Second line starts at y = 12; its start is byte 3.
        assert_eq!(view.offset_at(4, 13, &document, 128), 3);
        assert_eq!(view.offset_at(60, 60, &document, 128), 5);
        // Taps above the text clamp to the first line.
        assert_eq!(view.offset_at(12, -10, &document, 128), 1);
    }

    #[test]
    fn long_lines_wrap_into_visual_rows() {
        // Width 32 at scale 1 leaves 32 - 2 * 4 = 24 pixels, so 4 columns.
        let mut surface = CpuSurface::new(32, 64).expect("surface");
        let text = "ABCDEFGHIJ\nXYZ";
        let document = TextDocument::new(text);
        let mut view = DocumentView::new(TextScale::ONE, colors());

        view.paint(&mut surface, &document, None);

        // Row 0 is "ABCD" (y = 4), row 1 is "EFGH" (y = 12), row 2 is "IJ"
        // (y = 20), and row 3 is the next line "XYZ" (y = 28).
        // 'A' row 0 01110 lights x = 5; 'E' row 0 is 11111 and lights x = 4;
        // 'I' row 0 01110 lights x = 5; 'X' row 0 10001 lights x = 4.
        assert_eq!(surface.pixel(5, 4), Some(INK));
        assert_eq!(surface.pixel(4, 12), Some(INK));
        assert_eq!(surface.pixel(5, 20), Some(INK));
        assert_eq!(surface.pixel(4, 28), Some(INK));

        // Taps map to the wrapped rows.
        assert_eq!(view.offset_at(4, 13, &document, 32), 4);
        assert_eq!(view.offset_at(16, 21, &document, 32), 10);
        assert_eq!(view.offset_at(4, 29, &document, 32), 11);

        // The cursor at offset 6 sits on row 1, column 2 (x = 16, y = 12).
        let mut document = TextDocument::new(text);
        document.set_cursor(6);
        view.scroll_to_cursor(&document, 32, 32);
        assert_eq!(view.scroll_line(), 0);
        view.paint(&mut surface, &document, None);
        assert_eq!(surface.pixel(16, 12), Some(INK));
        assert_eq!(surface.pixel(16, 20), Some(BACKGROUND));
    }

    #[test]
    fn scroll_to_cursor_follows_wrapped_rows() {
        let text = "ABCDEFGHIJ";
        let mut document = TextDocument::new(text);
        let mut view = DocumentView::new(TextScale::ONE, colors());
        // Width 32 wraps to 4 columns: rows at 0, 4, 8. Height 24 shows 2 rows.
        document.set_cursor(9);
        view.scroll_to_cursor(&document, 32, 24);
        assert_eq!(view.scroll_line(), 1);
        document.set_cursor(0);
        view.scroll_to_cursor(&document, 32, 24);
        assert_eq!(view.scroll_line(), 0);
    }

    #[test]
    fn terminal_block_replaces_marker_lines_and_keeps_rows_aligned() {
        let text = "#mark1\nA B\n#mark2\nhello";
        let mut surface = CpuSurface::new(128, 64).expect("surface");
        let document = TextDocument::new(text);
        let view = DocumentView::new(TextScale::ONE, colors());
        let blocks = crate::terminal_region::blocks_from_document(text, 8, 2);
        view.paint_with_blocks(&mut surface, &document, None, &blocks);

        let terminal = TerminalColors::default();
        // Row 0 (y = 4) is the yellow header tab. The terminal grid starts on
        // row 1 (y = 12); cell 'A' row 0 01110 lights x = 5.
        assert_eq!(surface.pixel(4, 4), Some(BLOCK_TAB_BACKGROUND));
        assert_eq!(surface.pixel(4, 12), Some(terminal.background));
        assert_eq!(surface.pixel(5, 12), Some(terminal.text));
        // "hello" follows the block on row 3 (y = 28): 'h' 10000 lights x = 4.
        assert_eq!(surface.pixel(4, 28), Some(INK));
        // Taps on the block map to its first source byte; the text row below
        // maps into "hello" (byte 18).
        assert_eq!(view.offset_at_with_blocks(4, 5, &document, 128, &blocks), 0);
        assert_eq!(view.offset_at_with_blocks(4, 13, &document, 128, &blocks), 0);
        assert_eq!(view.offset_at_with_blocks(4, 29, &document, 128, &blocks), 18);
        assert_eq!(view.block_header_at(4, 5, &document, 128, &blocks, &[]), Some(0));
        assert_eq!(view.block_header_at(4, 13, &document, 128, &blocks, &[]), None);
    }

    #[test]
    fn block_options_and_rolled_up_header_are_painted() {
        let text = "#mark1 cols=8 rows=2 title=build rolled_up\nA B\n#mark2\nhello";
        let mut surface = CpuSurface::new(128, 64).expect("surface");
        let document = TextDocument::new(text);
        let view = DocumentView::new(TextScale::ONE, colors());
        let blocks = crate::terminal_region::blocks_from_document(text, 4, 3);
        assert_eq!(blocks.len(), 1);
        let block = blocks.first().expect("block");
        assert_eq!(block.region.cols(), 8);
        assert_eq!(block.region.rows(), 2);
        assert!(block.rolled_up);
        assert_eq!(block.title, "build");
        assert_eq!(block.visual_rows(), 1);

        view.paint_with_blocks(&mut surface, &document, None, &blocks);
        // The tab is 8 columns wide (48 px at scale 1); past the 5-letter
        // title the tab stays yellow.
        assert_eq!(surface.pixel(40, 4), Some(BLOCK_TAB_BACKGROUND));
        // Collapsed blocks take one row, so "hello" is on row 1 (y = 12) and
        // no terminal background is painted below the tab.
        let terminal = TerminalColors::default();
        assert_ne!(surface.pixel(4, 12), Some(terminal.background));
        assert_eq!(surface.pixel(4, 12), Some(INK));
        assert_eq!(view.offset_at_with_blocks(4, 13, &document, 128, &blocks), 54);
        assert_eq!(view.block_header_at(30, 5, &document, 128, &blocks, &[]), Some(0));
    }

    #[test]
    fn display_math_block_paints_a_bitmap_and_maps_taps_to_its_source() {
        let text = "introduction\n$$\nE = mc^2\n$$\nhello";
        let mut surface = CpuSurface::new(256, 128).expect("surface");
        let document = TextDocument::new(text);
        let view = DocumentView::new(TextScale::ONE, colors());
        let mut cache = crate::math_cpu::MathCache::new();
        let math = crate::math_cpu::math_blocks_from_document(text, 20, 8, INK, &mut cache);
        assert_eq!(math.len(), 1);
        let block = math.first().expect("math block");
        view.paint_with_blocks_and_math(&mut surface, &document, None, &[], &math);

        // The formula rows start after the "introduction" row (row 1, y = 12).
        let top = 4 + 8;
        let bottom = top + (block.rows as i32) * 8;
        let mut ink = 0usize;
        for y in top..bottom.min(128) {
            for x in 4..252 {
                if surface.pixel(x as u32, y as u32) == Some(INK) {
                    ink += 1;
                }
            }
        }
        assert!(ink > 0, "the formula bitmap should paint ink");
        // "hello" follows the formula rows.
        let hello_y = 4 + (1 + block.rows as i32) * 8;
        assert_eq!(surface.pixel(4, hello_y as u32), Some(INK));
        // A tap on a formula row maps to the block's first source byte.
        let source_start = text.find("$$").expect("opening delimiter");
        assert_eq!(
            view.offset_at_with_blocks_and_math(20, top + 1, &document, 256, &[], &math),
            source_start
        );
    }

    #[test]
    fn inline_math_paints_inside_its_column_span_and_reveals_under_the_cursor() {
        let text = "A $x^2$ B";
        let mut document = TextDocument::new(text);
        let view = DocumentView::new(TextScale::ONE, colors());
        let mut cache = crate::math_cpu::MathCache::new();
        let inline =
            crate::math_cpu::inline_math_blocks_from_document(text, 8, INK, &mut cache);
        assert_eq!(inline.len(), 1);
        let mut raw = CpuSurface::new(128, 32).expect("surface");
        view.paint_with_blocks_and_math(&mut raw, &document, None, &[], &[]);
        let mut painted = CpuSurface::new(128, 32).expect("surface");
        view.paint_with_blocks_and_math(&mut painted, &document, None, &[], &inline);
        // The formula replaces the source characters inside their cell span
        // (columns 2..7 at x = 16..46) and leaves the text after it alone.
        let mut diff = 0usize;
        for y in 4..12 {
            for x in 16..46 {
                if raw.pixel(x, y) != painted.pixel(x, y) {
                    diff += 1;
                }
            }
        }
        assert!(diff > 0, "the inline formula should paint inside its source span");
        for y in 4..12 {
            for x in 4 + 8 * 6..4 + 12 * 6 {
                assert_eq!(raw.pixel(x, y), painted.pixel(x, y));
            }
        }
        // With the cursor inside the formula, the raw source is painted again.
        let start = text.find("$x^2$").expect("formula");
        document.set_cursor(start + 1);
        let mut raw = CpuSurface::new(128, 32).expect("surface");
        view.paint_with_blocks_and_math(&mut raw, &document, None, &[], &[]);
        let mut revealed = CpuSurface::new(128, 32).expect("surface");
        view.paint_with_blocks_and_math(&mut revealed, &document, None, &[], &inline);
        for y in 0..32 {
            for x in 0..128 {
                assert_eq!(revealed.pixel(x, y), raw.pixel(x, y));
            }
        }
    }

    #[test]
    fn id_markers_conceal_until_the_cursor_touches_them() {
        let text = "#a hello #b";
        let mut surface = CpuSurface::new(128, 32).expect("surface");
        let mut document = TextDocument::new(text);
        let view = DocumentView::new(TextScale::ONE, colors());
        let cell_has_ink = |surface: &CpuSurface, column: usize| {
            let left = 4 + column as u32 * 6;
            (4..11).any(|y| (left..left + 5).any(|x| surface.pixel(x, y) != Some(BACKGROUND)))
        };

        document.set_cursor(text.len());
        view.paint(&mut surface, &document, None);
        assert!(!cell_has_ink(&surface, 0));
        assert!(!cell_has_ink(&surface, 1));
        assert!(cell_has_ink(&surface, 3));
        assert!(!cell_has_ink(&surface, 9));
        assert!(!cell_has_ink(&surface, 10));

        document.set_cursor(text.find("#b").expect("second marker"));
        view.paint(&mut surface, &document, None);
        assert!(!cell_has_ink(&surface, 0));
        assert!(!cell_has_ink(&surface, 1));
        assert!(cell_has_ink(&surface, 10));
    }

    #[test]
    fn layout_cache_reuses_rows_until_the_document_or_columns_change() {
        let mut surface = CpuSurface::new(400, 120).expect("surface");
        let mut document = TextDocument::new("first line\nsecond line\nthird line");
        let mut view = DocumentView::new(TextScale::ONE, colors());

        view.paint(&mut surface, &document, None);
        let (first_ptr, first_revision) = {
            let cache = view.layout_cache.borrow();
            let cached = cache.as_ref().expect("layout cache");
            assert_eq!(cached.revision, document.revision());
            assert_eq!(cached.columns, Some(65));
            (cached.rows.as_ptr() as usize, cached.revision)
        };

        // Scrolling, cursor movement, and a repaint keep the same row buffer.
        view.set_scroll_line(1);
        document.set_cursor(2);
        view.paint(&mut surface, &document, None);
        let scroll_ptr = {
            let cache = view.layout_cache.borrow();
            let cached = cache.as_ref().expect("layout cache");
            assert_eq!(cached.revision, first_revision);
            cached.rows.as_ptr() as usize
        };
        assert_eq!(first_ptr, scroll_ptr);

        // An edit bumps the revision and rebuilds the rows.
        document.insert("x");
        view.paint(&mut surface, &document, None);
        let edited_ptr = {
            let cache = view.layout_cache.borrow();
            let cached = cache.as_ref().expect("layout cache");
            assert_eq!(cached.revision, document.revision());
            assert_ne!(cached.revision, first_revision);
            cached.rows.as_ptr() as usize
        };
        assert_ne!(first_ptr, edited_ptr);

        // Turning wrapping off changes the column key.
        view.set_wrap(false);
        assert!(view.layout_cache.borrow().is_none());
        view.paint(&mut surface, &document, None);
        let cache = view.layout_cache.borrow();
        let cached = cache.as_ref().expect("layout cache");
        assert_eq!(cached.columns, None);
    }

    #[test]
    fn wrap_off_clips_at_the_right_edge() {
        let mut surface = CpuSurface::new(32, 32).expect("surface");
        let text = "ABCDEFGHIJ\nXYZ";
        let document = TextDocument::new(text);
        let mut view = DocumentView::new(TextScale::ONE, colors());
        view.set_wrap(false);
        assert!(!view.wrap());

        view.paint(&mut surface, &document, None);

        // One row holds the whole line; taps far right clamp to its end.
        assert_eq!(surface.pixel(5, 4), Some(INK));
        assert_eq!(view.offset_at(4, 4, &document, 32), 0);
        assert_eq!(view.offset_at(200, 4, &document, 32), 10);
        // The next line is the next row because nothing wrapped.
        assert_eq!(view.offset_at(4, 13, &document, 32), 11);
    }
}
