//! In-process rectangular terminal-emulator regions (`composer.md` §3.3b).
//!
//! The VT parser and bounded `cols x rows` grid come from the MIT `fux-vt`
//! crate. The host keeps one region per paired `#mark1`..`#mark2` span and
//! reads only the grid cells and a capped scrollback ring: replies, clipboard
//! writes, notices, and titles that the emulator produces are dropped, and
//! control or bidi-format characters never reach a painted cell. A region only
//! paints its own characters inside its rectangle of the CPU framebuffer.

use std::collections::VecDeque;
use std::ops::Range;

use fux_vt::{Term, Width};

use crate::surface::{Color, CpuSurface};
use crate::text::{cell_width, draw_text, line_height, TextScale};
use crate::tiles::Rect;

/// Largest `cols` a region may request (matches `fux-vt`'s own size bound).
pub const MAX_COLS: usize = 500;
/// Largest `rows` a region may request.
pub const MAX_ROWS: usize = 256;
/// Lines kept in the scrollback ring before the oldest is dropped.
pub const DEFAULT_SCROLLBACK_LINES: usize = 256;
/// Largest `scrollback=` value a region may request. A document option must
/// not let one region grow its ring without bound on a low-RAM phone.
pub const MAX_SCROLLBACK_LINES: usize = 1024;
/// Most pending history bytes `fux-vt` may hold before the host drains them.
pub const MAX_SCROLLBACK_BYTES: usize = 64 * 1024;

/// Colours of a painted terminal region.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TerminalColors {
    pub background: Color,
    pub text: Color,
}

impl Default for TerminalColors {
    fn default() -> Self {
        Self {
            background: Color {
                r: 16,
                g: 16,
                b: 16,
                a: 255,
            },
            text: Color {
                r: 230,
                g: 230,
                b: 230,
                a: 255,
            },
        }
    }
}

/// A bounded terminal grid with a capped scrollback ring.
pub struct TerminalRegion {
    term: Term,
    scrollback: VecDeque<String>,
    scrollback_limit: usize,
    scrollback_offset: usize,
}

impl TerminalRegion {
    pub fn new(cols: usize, rows: usize) -> Self {
        Self::with_scrollback(cols, rows, DEFAULT_SCROLLBACK_LINES)
    }

    pub fn with_scrollback(cols: usize, rows: usize, scrollback_limit: usize) -> Self {
        let cols = cols.clamp(1, MAX_COLS);
        let rows = rows.clamp(1, MAX_ROWS);
        let scrollback_limit = scrollback_limit.min(MAX_SCROLLBACK_LINES);
        let mut term = Term::new(cols, rows);
        term.set_history_max(if scrollback_limit == 0 {
            0
        } else {
            MAX_SCROLLBACK_BYTES
        });
        Self {
            term,
            scrollback: VecDeque::new(),
            scrollback_limit,
            scrollback_offset: 0,
        }
    }

    pub fn cols(&self) -> usize {
        self.term.shown().cols()
    }

    pub fn rows(&self) -> usize {
        self.term.shown().rows()
    }

    /// Cursor as `(column, row)`.
    pub fn cursor(&self) -> (usize, usize) {
        let cursor = self.term.shown().cursor();
        (cursor.col(), cursor.row())
    }

    /// The character at `(column, row)`, or `None` when outside the grid.
    /// Hazardous characters and the tail half of a wide cell read as a space.
    pub fn cell(&self, column: usize, row: usize) -> Option<char> {
        if column >= self.cols() || row >= self.rows() {
            return None;
        }
        let cell = self.term.shown().cell_at(row, column)?;
        if matches!(cell.width, Width::Tail) {
            return Some(' ');
        }
        let character = cell.text.chars().next()?;
        if is_hazard(character) {
            Some(' ')
        } else {
            Some(character)
        }
    }

    /// One grid row as text, including trailing spaces.
    pub fn row_text(&self, row: usize) -> String {
        if row >= self.rows() {
            return String::new();
        }
        (0..self.cols())
            .filter_map(|column| self.cell(column, row))
            .collect()
    }

    pub fn scrollback_len(&self) -> usize {
        self.scrollback.len()
    }

    /// Lines currently scrolled back from the live grid bottom (0 = live).
    pub fn scrollback_offset(&self) -> usize {
        self.scrollback_offset
    }

    /// Scroll the view by `delta` lines (positive = older lines) within the
    /// scrollback ring. Returns true when the offset changed.
    pub fn scroll_back(&mut self, delta: isize) -> bool {
        let limit = self.scrollback.len() as isize;
        let next = (self.scrollback_offset as isize + delta).clamp(0, limit) as usize;
        let changed = next != self.scrollback_offset;
        self.scrollback_offset = next;
        changed
    }

    /// Set the scrollback offset, clamped to the ring length.
    pub fn set_scrollback_offset(&mut self, offset: usize) -> bool {
        let next = offset.min(self.scrollback.len());
        let changed = next != self.scrollback_offset;
        self.scrollback_offset = next;
        changed
    }

    /// Drop off-screen scrollback (called when a region is rolled up or the
    /// host gets a memory warning).
    pub fn clear_scrollback(&mut self) {
        self.scrollback.clear();
        self.scrollback_offset = 0;
    }

    /// Feed terminal text into the grid. Escape sequences are interpreted by
    /// the emulator and only change the region's own cells; the host drops
    /// everything else the emulator produced.
    pub fn feed(&mut self, input: &str) {
        self.feed_bytes(input.as_bytes());
    }

    /// Feed raw terminal bytes into the grid, for example from a live PTY or
    /// sandboxed `.avm` v3 stream.
    pub fn feed_bytes(&mut self, input: &[u8]) {
        if input.is_empty() {
            return;
        }
        // A bare newline returns to column 0 so plain text segments display
        // line by line without needing `\r\n`; existing `\r\n` is unchanged.
        if has_bare_newline_bytes(input) {
            let mut normalized = Vec::with_capacity(input.len() + 8);
            let mut previous = 0u8;
            for &byte in input {
                if byte == b'\n' && previous != b'\r' {
                    normalized.push(b'\r');
                }
                normalized.push(byte);
                previous = byte;
            }
            self.term.feed(&normalized);
        } else {
            self.term.feed(input);
        }
        self.drain_history();
        self.scrollback_offset = self.scrollback_offset.min(self.scrollback.len());
    }

    /// Text of one painted row, including scrollback rows above the live grid.
    pub fn visible_row_text(&self, row: usize) -> String {
        if row >= self.rows() {
            return String::new();
        }
        let start = self.scrollback.len().saturating_sub(self.scrollback_offset);
        let virtual_index = start.saturating_add(row);
        if virtual_index < self.scrollback.len() {
            let line = self
                .scrollback
                .get(virtual_index)
                .map(String::as_str)
                .unwrap_or("");
            let mut text: String = line
                .chars()
                .map(|character| if is_hazard(character) { ' ' } else { character })
                .take(self.cols())
                .collect();
            while text.chars().count() < self.cols() {
                text.push(' ');
            }
            text
        } else {
            self.row_text(virtual_index - self.scrollback.len())
        }
    }

    /// Paint the grid into `area` of the CPU framebuffer. Cells past the
    /// right or bottom edge of `area` are not drawn, so the region stays
    /// strictly inside its rectangle. Returns true when the area had space
    /// for at least one cell.
    pub fn paint(
        &self,
        surface: &mut CpuSurface,
        area: Rect,
        scale: TextScale,
        colors: TerminalColors,
    ) -> bool {
        surface.fill_rect(area, colors.background);
        if area.width == 0 || area.height == 0 || self.cols() == 0 || self.rows() == 0 {
            return false;
        }
        let column_width = cell_width(scale);
        let row_height = line_height(scale);
        let visible_cols = ((area.width / column_width) as usize).min(self.cols());
        let visible_rows = ((area.height / row_height) as usize).min(self.rows());
        if visible_cols == 0 || visible_rows == 0 {
            return false;
        }
        for row in 0..visible_rows {
            let text: String = self
                .visible_row_text(row)
                .chars()
                .take(visible_cols)
                .collect();
            let y = i64::from(area.y) + (row as i64) * i64::from(row_height);
            let y = y.clamp(i64::from(i32::MIN), i64::from(i32::MAX)) as i32;
            draw_text(surface, area.x, y, &text, scale, colors.text);
        }
        true
    }

    /// Move pending history lines into the host's capped ring. Replies,
    /// clipboard writes, notices, titles, and bell flags stay in `Out` and
    /// are dropped: a region never answers a program or touches host chrome.
    fn drain_history(&mut self) {
        let out = self.term.take(0);
        if self.scrollback_limit == 0 {
            return;
        }
        for line in out.history.lines() {
            self.scrollback.push_back(line.to_string());
            while self.scrollback.len() > self.scrollback_limit {
                self.scrollback.pop_front();
            }
        }
    }
}

fn has_bare_newline_bytes(input: &[u8]) -> bool {
    let mut previous = 0u8;
    for &byte in input {
        if byte == b'\n' && previous != b'\r' {
            return true;
        }
        previous = byte;
    }
    false
}

pub(crate) fn is_hazard(character: char) -> bool {
    character.is_control()
        || matches!(
            character,
            '\u{061c}'
                | '\u{200e}'
                | '\u{200f}'
                | '\u{2028}'
                | '\u{2029}'
                | '\u{202a}'..='\u{202e}'
                | '\u{2066}'..='\u{2069}'
        )
}

/// Byte ranges of one paired `#mark1`..`#mark2` region: the two marker tokens
/// and the content between them.
pub struct RegionMarkers {
    pub start_marker: Range<usize>,
    pub content: Range<usize>,
    pub end_marker: Range<usize>,
}

/// Every paired `#mark1`..`#mark2` region in `text`, in document order. An
/// unpaired `#mark1` or a stray `#mark2` produces no region.
pub fn marker_pairs(text: &str) -> Vec<RegionMarkers> {
    let bytes = text.as_bytes();
    let mut pairs = Vec::new();
    let mut open_start: Option<(usize, usize)> = None;
    let mut at = 0usize;
    while at < bytes.len() {
        if bytes.get(at) == Some(&b'#') {
            let mut end = at + 1;
            while let Some(&byte) = bytes.get(end) {
                if !byte.is_ascii_alphanumeric() {
                    break;
                }
                end += 1;
            }
            let id = text.get(at + 1..end).unwrap_or("");
            match id {
                "mark1" => open_start = Some((at, end)),
                "mark2" => {
                    if let Some((start_at, start_end)) = open_start.take() {
                        if start_end <= at {
                            pairs.push(RegionMarkers {
                                start_marker: start_at..start_end,
                                content: start_end..at,
                                end_marker: at..end,
                            });
                        }
                    }
                }
                _ => {}
            }
            at = if end > at { end } else { at + 1 };
        } else {
            let length = text
                .get(at..)
                .and_then(|rest| rest.chars().next())
                .map_or(1, char::len_utf8);
            at += length;
        }
    }
    pairs
}

/// Byte spans of paired `#mark1`..`#mark2` tokens in `text`. The span covers
/// the bytes between the two markers; the markers stay outside it.
pub fn marker_region_spans(text: &str) -> Vec<Range<usize>> {
    marker_pairs(text)
        .into_iter()
        .map(|markers| markers.content)
        .collect()
}

/// How a terminal region expects to get new bytes. Passive regions show only
/// the bytes already in the document; live modes need an explicit trigger.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RegionMode {
    Passive,
    Pty,
    L9,
}

/// Parsed options from an opening marker line such as
/// `#mark1 cols=12 rows=4 title=build rolled_up`, or from a `prop:terminal`
/// mark value with `;` or whitespace separators. Unknown tokens keep the
/// segment as plain text.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RegionOptions {
    pub cols: Option<usize>,
    pub rows: Option<usize>,
    pub scrollback: Option<usize>,
    pub rolled_up: bool,
    pub title: Option<String>,
    pub mode: Option<RegionMode>,
}

/// A terminal region mounted as a block that replaces whole document lines.
pub struct TerminalBlock {
    /// Byte range of the replaced source lines, from the first line start to
    /// the last line end (the newline after the last line stays outside).
    pub source: Range<usize>,
    /// First and last 0-based source line numbers the block replaces.
    pub first_line: usize,
    pub last_line: usize,
    pub region: TerminalRegion,
    /// True when the block is collapsed to its yellow header tab.
    pub rolled_up: bool,
    /// Header tab label, from the opening marker line's `title=` option.
    pub title: String,
    /// True when the block came from a `prop:terminal` sidecar mark, so its
    /// `rolled_up` state does not live in the `.md` marker line.
    pub loro: bool,
    /// Byte range of the `prop:terminal` mark when `loro` is true.
    pub loro_mark: Option<Range<usize>>,
    /// Declared stream mode. A live stream attaches only to `Pty` or `L9`.
    pub mode: RegionMode,
    /// True when a live PTY is attached to this block, so the header shows
    /// its live state instead of the attach affordance.
    pub attached: bool,
}

impl TerminalBlock {
    /// Rows the block takes in the document flow: the header tab row plus the
    /// terminal grid rows when it is open, or just the tab row when rolled up.
    pub fn visual_rows(&self) -> usize {
        if self.rolled_up {
            1
        } else {
            1 + self.region.rows()
        }
    }
}

/// Build one region per paired `#mark1`..`#mark2` pair whose markers each sit
/// alone on their line. The opening marker line may carry region options
/// (`cols=`, `rows=`, `scrollback=`, `title=`, `rolled_up`). The markers' lines
/// are replaced by the region block; markers shared with other text stay plain
/// text.
pub fn blocks_from_document(text: &str, cols: usize, rows: usize) -> Vec<TerminalBlock> {
    let mut blocks = Vec::new();
    for markers in marker_pairs(text) {
        let Some((first_line, first_start, options)) =
            marker_line(text, &markers.start_marker, true)
        else {
            continue;
        };
        let Some((last_line, _, _)) = marker_line(text, &markers.end_marker, false) else {
            continue;
        };
        if last_line <= first_line {
            continue;
        }
        // Options live on the opening marker line, after the marker token, so
        // the content starts after that whole line.
        let opening_line_end = line_end_at(text, markers.start_marker.end);
        let content_start = if opening_line_end < markers.content.end {
            opening_line_end + 1
        } else {
            markers.content.start
        };
        let Some(content) = text.get(content_start..markers.content.end) else {
            continue;
        };
        let end = line_end_at(text, markers.end_marker.end);
        let cols = options.cols.unwrap_or(cols);
        let rows = options.rows.unwrap_or(rows);
        let mut region = match options.scrollback {
            Some(scrollback) => TerminalRegion::with_scrollback(cols, rows, scrollback),
            None => TerminalRegion::new(cols, rows),
        };
        region.feed(trim_block_content(content));
        blocks.push(TerminalBlock {
            source: first_start..end,
            first_line,
            last_line,
            region,
            rolled_up: options.rolled_up,
            title: options.title.unwrap_or_else(|| "terminal".to_string()),
            loro: false,
            loro_mark: None,
            mode: options.mode.unwrap_or(RegionMode::Passive),
            attached: false,
        });
    }
    blocks
}

/// Build one region per `prop:terminal` mark from a `.loro` sidecar. A mark
/// mounts only when it covers whole lines (only whitespace may sit before or
/// after it on the first and last marked lines) and its option value parses;
/// otherwise the segment stays plain text. Existing bytes are fed with no
/// subprocess, the same as marker regions.
pub fn blocks_from_loro_segments(
    text: &str,
    segments: &[(Range<usize>, String)],
    cols: usize,
    rows: usize,
) -> Vec<TerminalBlock> {
    let mut blocks = Vec::new();
    for (range, value) in segments {
        if range.is_empty()
            || range.start >= range.end
            || range.end > text.len()
            || !text.is_char_boundary(range.start)
            || !text.is_char_boundary(range.end)
        {
            continue;
        }
        let last_byte = range.end - 1;
        let end_line = line_index_at(text, last_byte);
        let line_end = line_end_at(text, last_byte);
        let first_start = line_start_at(text, range.start);
        let Some(before) = text.get(first_start..range.start) else {
            continue;
        };
        if !before.chars().all(|character| character == ' ' || character == '\t') {
            continue;
        }
        if range.end < line_end {
            let Some(after) = text.get(range.end..line_end) else {
                continue;
            };
            if !after.chars().all(|character| character == ' ' || character == '\t') {
                continue;
            }
        }
        let Some(options) = parse_region_options(value) else {
            continue;
        };
        let content_end = range.end.min(line_end);
        let Some(content) = text.get(range.start..content_end) else {
            continue;
        };
        let region_cols = options.cols.unwrap_or(cols);
        let region_rows = options.rows.unwrap_or(rows);
        let mut region = match options.scrollback {
            Some(scrollback) => TerminalRegion::with_scrollback(region_cols, region_rows, scrollback),
            None => TerminalRegion::new(region_cols, region_rows),
        };
        region.feed(trim_block_content(content));
        blocks.push(TerminalBlock {
            source: first_start..line_end,
            first_line: line_index_at(text, range.start),
            last_line: end_line,
            region,
            rolled_up: options.rolled_up,
            title: options.title.unwrap_or_else(|| "terminal".to_string()),
            loro: true,
            loro_mark: Some(range.clone()),
            mode: options.mode.unwrap_or(RegionMode::Passive),
            attached: false,
        });
    }
    blocks
}

/// The replacement text for a block's opening marker line that flips its
/// `rolled_up` option while keeping the other options.
/// Returns `(line_range, replacement)`.
pub fn rolled_up_toggle(text: &str, block: &TerminalBlock) -> Option<(Range<usize>, String)> {
    if block.loro {
        return None;
    }
    let line_end = text
        .get(block.source.start..block.source.end)?
        .find('\n')
        .map_or(block.source.end, |newline| block.source.start + newline);
    let line = text.get(block.source.start..line_end)?;
    let mut tokens: Vec<&str> = line
        .split_whitespace()
        .filter(|token| !is_rolled_up_token(token))
        .collect();
    if !block.rolled_up {
        tokens.push("rolled_up");
    }
    Some((block.source.start..line_end, tokens.join(" ")))
}

fn is_rolled_up_token(token: &str) -> bool {
    token == "rolled_up"
        || token
            .strip_prefix("rolled_up=")
            .is_some_and(|value| matches!(value, "0" | "1" | "true" | "false"))
}

/// Rewrite a `prop:terminal` mark value so it sets or clears `rolled_up` and
/// keeps every other option. Returns `None` when the value does not parse.
pub fn loro_rolled_up_value(value: &str, rolled_up: bool) -> Option<String> {
    parse_region_options(value)?;
    let mut tokens: Vec<&str> = value
        .split(|character: char| character.is_whitespace() || character == ';')
        .filter(|token| !token.is_empty() && !is_rolled_up_token(token))
        .collect();
    if rolled_up {
        tokens.push("rolled_up");
    }
    Some(tokens.join(";"))
}

/// Build one region per paired `#mark1`..`#mark2` span in `text`, fed with the
/// span's existing bytes and no subprocess.
pub fn regions_from_markers(text: &str, cols: usize, rows: usize) -> Vec<TerminalRegion> {
    marker_region_spans(text)
        .into_iter()
        .filter_map(|span| {
            let content = text.get(span)?;
            let mut region = TerminalRegion::new(cols, rows);
            region.feed(content);
            Some(region)
        })
        .collect()
}

fn line_index_at(text: &str, offset: usize) -> usize {
    text.get(..offset)
        .map_or(0, |prefix| prefix.matches('\n').count())
}

fn line_start_at(text: &str, offset: usize) -> usize {
    match text.get(..offset).and_then(|prefix| prefix.rfind('\n')) {
        Some(newline) => newline + 1,
        None => 0,
    }
}

fn line_end_at(text: &str, offset: usize) -> usize {
    match text.get(offset..).and_then(|rest| rest.find('\n')) {
        Some(newline) => offset + newline,
        None => text.len(),
    }
}

/// The `(line_index, line_start, options)` of a marker that starts a marker
/// line on its own. Whitespace may follow; the opening marker line may also
/// carry `cols=`, `rows=`, `scrollback=`, `title=`, and `rolled_up` options.
/// A plain closing marker line accepts only whitespace.
fn marker_line(text: &str, marker: &Range<usize>, allow_options: bool) -> Option<(usize, usize, RegionOptions)> {
    if marker.start > marker.end || marker.end > text.len() {
        return None;
    }
    let line_start = line_start_at(text, marker.start);
    let line_end = line_end_at(text, marker.end);
    let before = text.get(line_start..marker.start)?;
    let after = text.get(marker.end..line_end)?;
    let blank = |part: &str| part.chars().all(|character| character == ' ' || character == '\t');
    if !blank(before) {
        return None;
    }
    let options = if allow_options {
        parse_region_options(after)?
    } else if blank(after) {
        RegionOptions::default()
    } else {
        return None;
    };
    Some((line_index_at(text, marker.start), line_start, options))
}

fn parse_region_options(tokens: &str) -> Option<RegionOptions> {
    let mut options = RegionOptions::default();
    for token in tokens.split(|character: char| character.is_whitespace() || character == ';') {
        if token.is_empty() {
            continue;
        }
        if token == "rolled_up" {
            options.rolled_up = true;
        } else if let Some(value) = token.strip_prefix("rolled_up=") {
            options.rolled_up = match value {
                "1" | "true" => true,
                "0" | "false" => false,
                _ => return None,
            };
        } else if let Some(value) = token.strip_prefix("cols=") {
            options.cols = Some(value.parse::<usize>().ok()?);
        } else if let Some(value) = token.strip_prefix("rows=") {
            options.rows = Some(value.parse::<usize>().ok()?);
        } else if let Some(value) = token.strip_prefix("scrollback=") {
            options.scrollback = Some(value.parse::<usize>().ok()?);
        } else if let Some(value) = token.strip_prefix("title=") {
            let title: String = value
                .chars()
                .filter(|character| character.is_ascii_alphanumeric() || matches!(character, '_' | '-' | '.'))
                .take(24)
                .collect();
            if title.is_empty() {
                return None;
            }
            if !value.chars().all(|character| character.is_ascii_alphanumeric() || matches!(character, '_' | '-' | '.')) {
                return None;
            }
            options.title = Some(title);
        } else if let Some(value) = token.strip_prefix("mode=") {
            options.mode = Some(match value {
                "passive" => RegionMode::Passive,
                "pty" => RegionMode::Pty,
                "l9" => RegionMode::L9,
                _ => return None,
            });
        } else {
            return None;
        }
    }
    Some(options)
}

/// Drop the whitespace-only first and last lines that markers alone on their
/// lines leave inside the content range.
fn trim_block_content(content: &str) -> &str {
    let mut content = content;
    if let Some(newline) = content.find('\n') {
        let first = content.get(..newline).unwrap_or("");
        if first
            .trim_end_matches('\r')
            .chars()
            .all(|character| character == ' ' || character == '\t')
        {
            content = content.get(newline + 1..).unwrap_or("");
        }
    }
    if let Some(newline) = content.rfind('\n') {
        let last = content.get(newline + 1..).unwrap_or("");
        if last
            .chars()
            .all(|character| character == ' ' || character == '\t')
        {
            content = content.get(..newline).unwrap_or("");
        }
    }
    content
}

#[cfg(test)]
mod tests {
    use super::*;

    const BACKGROUND: Color = Color {
        r: 10,
        g: 20,
        b: 30,
        a: 255,
    };
    const TEXT: Color = Color {
        r: 200,
        g: 210,
        b: 220,
        a: 255,
    };

    #[test]
    fn printable_text_fills_the_grid_and_wraps() {
        let mut region = TerminalRegion::new(4, 2);
        region.feed("abcd");
        assert_eq!(region.row_text(0), "abcd");

        region.feed("e");
        assert_eq!(region.row_text(0), "abcd");
        assert_eq!(region.row_text(1), "e   ");
        assert_eq!(region.cursor(), (1, 1));

        // A line feed on the bottom row scrolls the top row into scrollback.
        region.feed("\nfg");
        assert_eq!(region.scrollback_len(), 1);
        assert_eq!(region.row_text(0), "e   ");
        assert_eq!(region.row_text(1), "fg  ");

        // Carriage return rewrites from column 0.
        region.feed("\rhi");
        assert_eq!(region.row_text(1), "hi  ");
    }

    #[test]
    fn scrollback_view_paints_history_and_clamps_the_offset() {
        let mut region = TerminalRegion::new(4, 1);
        region.feed("aa\nbb\ncc");
        assert_eq!(region.scrollback_len(), 2);
        assert_eq!(region.visible_row_text(0).trim_end(), "cc");
        assert_eq!(region.scrollback_offset(), 0);

        assert!(region.scroll_back(1));
        assert_eq!(region.scrollback_offset(), 1);
        assert_eq!(region.visible_row_text(0).trim_end(), "bb");
        // Over-scrolling clamps to the oldest retained line.
        assert!(region.scroll_back(5));
        assert_eq!(region.scrollback_offset(), 2);
        assert_eq!(region.visible_row_text(0).trim_end(), "aa");
        assert!(!region.scroll_back(1));
        assert!(region.scroll_back(-1));
        assert_eq!(region.visible_row_text(0).trim_end(), "bb");

        // Clearing scrollback returns to the live grid.
        region.clear_scrollback();
        assert_eq!(region.scrollback_offset(), 0);
        assert_eq!(region.visible_row_text(0).trim_end(), "cc");
        // Hazardous characters in history rows still paint as spaces.
        let mut hostile = TerminalRegion::new(8, 1);
        hostile.feed("a\u{202e}b\nnext");
        assert!(!hostile.visible_row_text(1).contains('\u{202e}'));
    }

    #[test]
    fn raw_stream_bytes_feed_the_grid_with_bare_newlines_normalized() {
        let mut region = TerminalRegion::new(8, 2);
        region.feed_bytes(b"ab\ncd\x1b[31m!");
        assert_eq!(region.row_text(0), "ab      ");
        assert_eq!(region.row_text(1), "cd!     ");
        // Invalid UTF-8 bytes never become host text or panics.
        region.feed_bytes(&[0xff, 0xfe]);
        assert!(region.row_text(1).chars().all(|c| !is_hazard(c)));
    }

    #[test]
    fn escapes_are_confined_and_host_channels_stay_dropped() {
        let mut region = TerminalRegion::new(20, 1);
        region.feed("\x1b[31mred\x1b[0m ok");
        region.feed("\x1b]52;c;c2VjcmV0\x07");
        region.feed("done");
        region.feed("\x1b]0;title\x1b\\");
        region.feed("\x1bPdcs-payload\x1b\\");
        region.feed("\x1b(Bend");
        assert_eq!(region.row_text(0).trim_end(), "red okdoneend");
        assert!(!region.row_text(0).contains('\u{1b}'));
        // The clipboard payload and title never become cells.
        assert!(!region.row_text(0).contains("c2VjcmV0"));
        assert!(!region.row_text(0).contains("title"));
        assert!(!region.row_text(0).contains("dcs-payload"));

        // Cursor and erase sequences only change this region's own cells.
        let mut erased = TerminalRegion::new(8, 1);
        erased.feed("abc\x1b[2J\x1b[Hxy");
        assert_eq!(erased.row_text(0).trim_end(), "xy");
    }

    #[test]
    fn control_and_bidi_characters_never_reach_painted_cells() {
        let mut region = TerminalRegion::new(8, 1);
        region.feed("a\u{202e}b\u{0007}c\u{2028}d\u{009b}e\u{200f}f");
        let row = region.row_text(0);
        for character in row.chars() {
            assert!(!is_hazard(character), "hazard in row: {character:?}");
        }
        let letters: String = row.chars().filter(|c| c.is_ascii_alphabetic()).collect();
        assert_eq!(letters, "abcdef");
        assert_eq!(region.cell(8, 0), None);
        assert_eq!(region.cell(0, 1), None);
    }

    #[test]
    fn scrollback_option_is_clamped_to_the_host_bound() {
        let mut region = TerminalRegion::with_scrollback(4, 2, usize::MAX);
        let mut input = String::new();
        for index in 0..(MAX_SCROLLBACK_LINES + 200) {
            input.push_str(&format!("{index}\r\n"));
        }
        region.feed(&input);
        assert_eq!(region.scrollback_len(), MAX_SCROLLBACK_LINES);
        let text = "#mark1 scrollback=1000000\nline\n#mark2\n";
        let mut blocks = blocks_from_document(&text, 4, 2);
        assert_eq!(blocks.len(), 1);
        let mut input = String::new();
        for index in 0..(MAX_SCROLLBACK_LINES + 200) {
            input.push_str(&format!("{index}\r\n"));
        }
        blocks[0].region.feed(&input);
        assert!(blocks[0].region.scrollback_len() <= MAX_SCROLLBACK_LINES);
    }

    #[test]
    fn scrollback_is_bounded_and_can_be_cleared() {
        let mut region = TerminalRegion::with_scrollback(2, 1, 2);
        region.feed("aa\nbb\ncc\ndd");
        assert_eq!(region.scrollback_len(), 2);
        assert_eq!(region.row_text(0), "dd");

        region.clear_scrollback();
        assert_eq!(region.scrollback_len(), 0);
        // A zero scrollback limit keeps the grid working without a ring.
        let mut plain = TerminalRegion::with_scrollback(2, 1, 0);
        plain.feed("aa\nbb");
        assert_eq!(plain.scrollback_len(), 0);
        assert_eq!(plain.row_text(0), "bb");
    }

    #[test]
    fn regions_from_markers_pairs_mark1_and_mark2() {
        let document = "intro #mark1 A\x1b[31mB #mark2 out #mark2 #mark1 orphan";
        let spans = marker_region_spans(document);
        assert_eq!(spans.len(), 1);
        assert_eq!(document.get(spans[0].clone()), Some(" A\x1b[31mB "));

        let regions = regions_from_markers(document, 8, 1);
        assert_eq!(regions.len(), 1);
        assert_eq!(regions[0].row_text(0).trim_end(), " AB");
    }

    #[test]
    fn blocks_from_document_replaces_whole_marker_lines() {
        let text = "intro\n#mark1\nA B\n#mark2\nhello";
        let blocks = blocks_from_document(text, 8, 2);
        assert_eq!(blocks.len(), 1);
        let block = blocks.first().expect("block");
        assert_eq!(block.first_line, 1);
        assert_eq!(block.last_line, 3);
        assert_eq!(block.region.row_text(0).trim_end(), "A B");
        assert_eq!(
            text.get(block.source.clone()),
            Some("#mark1\nA B\n#mark2")
        );
        // Inline markers stay plain text and mount no block.
        let inline = "intro #mark1 A B #mark2 out";
        assert!(blocks_from_document(inline, 8, 2).is_empty());
        assert_eq!(marker_region_spans(inline).len(), 1);
    }

    #[test]
    fn marker_options_configure_the_block_and_toggle_rolled_up() {
        let text = "#mark1 cols=4 rows=2 scrollback=1 title=build\nA B\n#mark2\nhello";
        let blocks = blocks_from_document(text, 8, 4);
        assert_eq!(blocks.len(), 1);
        let block = blocks.first().expect("block");
        assert_eq!(block.region.cols(), 4);
        assert_eq!(block.region.rows(), 2);
        assert_eq!(block.region.row_text(0).trim_end(), "A B");
        assert_eq!(block.title, "build");
        assert!(!block.rolled_up);
        assert_eq!(block.visual_rows(), 3);

        let (range, replacement) =
            rolled_up_toggle(text, block).expect("toggle");
        assert_eq!(replacement, "#mark1 cols=4 rows=2 scrollback=1 title=build rolled_up");
        let rolled = format!("{}{}{}", &text[..range.start], replacement, &text[range.end..]);
        let rolled_blocks = blocks_from_document(&rolled, 8, 4);
        let rolled_block = rolled_blocks.first().expect("rolled block");
        assert!(rolled_block.rolled_up);
        assert_eq!(rolled_block.visual_rows(), 1);
        assert_eq!(rolled_block.title, "build");

        let (_range, replacement) = rolled_up_toggle(&rolled, rolled_block).expect("untoggle");
        assert_eq!(replacement, "#mark1 cols=4 rows=2 scrollback=1 title=build");

        // Unknown option tokens leave the markers as plain text.
        let unknown = "#mark1 bogus\nA B\n#mark2";
        assert!(blocks_from_document(unknown, 8, 2).is_empty());
    }

    #[test]
    fn loro_marks_mount_whole_line_blocks_and_parse_options() {
        let text = "intro\nA B\nbye";
        let segments = vec![(
            6..9,
            "cols=6;rows=2;title=log;rolled_up;mode=passive".to_string(),
        )];
        let blocks = blocks_from_loro_segments(text, &segments, 8, 4);
        assert_eq!(blocks.len(), 1);
        let block = blocks.first().expect("loro block");
        assert!(block.loro);
        assert_eq!(block.first_line, 1);
        assert_eq!(block.last_line, 1);
        assert_eq!(block.region.row_text(0).trim_end(), "A B");
        assert!(block.rolled_up);
        assert_eq!(block.title, "log");
        // A sidecar mark has no marker line in the .md file to rewrite.
        assert!(rolled_up_toggle(text, block).is_none());
        assert!(block.loro_mark.is_some());
        let value = "cols=6;rows=2;title=log;rolled_up;mode=passive";
        assert_eq!(
            loro_rolled_up_value(value, false).as_deref(),
            Some("cols=6;rows=2;title=log;mode=passive")
        );
        assert_eq!(
            loro_rolled_up_value("cols=6;rows=2", true).as_deref(),
            Some("cols=6;rows=2;rolled_up")
        );

        // A mark mid-line or an unknown option stays plain text.
        let mid_line = vec![(1..3, "cols=4".to_string())];
        assert!(blocks_from_loro_segments(text, &mid_line, 8, 4).is_empty());
        let unknown = vec![(6..9, "bogus".to_string())];
        assert!(blocks_from_loro_segments(text, &unknown, 8, 4).is_empty());
        let out_of_bounds = vec![(100..120, String::new())];
        assert!(blocks_from_loro_segments(text, &out_of_bounds, 8, 4).is_empty());
    }

    #[test]
    fn paint_stays_inside_the_region_rectangle() {
        let mut region = TerminalRegion::new(4, 2);
        region.feed("Hcde");
        let mut surface = CpuSurface::new(64, 32).expect("surface");
        let colors = TerminalColors {
            background: BACKGROUND,
            text: TEXT,
        };
        // Area is 20 pixels wide, which fits 3 columns at scale 1 (cell 6).
        let area = Rect::new(8, 8, 20, 16);
        assert!(region.paint(&mut surface, area, TextScale::ONE, colors));

        // 'H' row 0 is 10001: x = 8 is ink and x = 9 stays background.
        assert_eq!(surface.pixel(8, 8), Some(TEXT));
        assert_eq!(surface.pixel(9, 8), Some(BACKGROUND));
        // The fourth column 'e' would start at x = 26; it is clipped.
        assert_eq!(surface.pixel(26, 8), Some(BACKGROUND));
        // Outside the area the surface keeps its default zero pixels.
        assert_eq!(surface.pixel(0, 0), Some(Color { r: 0, g: 0, b: 0, a: 0 }));
        assert_eq!(surface.pixel(28, 8), Some(Color { r: 0, g: 0, b: 0, a: 0 }));
        // The second row is 8 pixels lower.
        assert_eq!(surface.pixel(8, 16), Some(BACKGROUND));
    }
}
