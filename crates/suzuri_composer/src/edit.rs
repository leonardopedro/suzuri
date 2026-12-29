//! Tier-0 document editing model (`foot`/`mathed` parity).
//!
//! The canonical `.md` text lives in [`TextDocument`], which owns the cursor,
//! selection, word/line navigation, double- and triple-tap selection, and the
//! incremental search state. Everything here is host-testable and depends on
//! no GPU or Android crate.

/// A selection from an anchor to a head byte offset.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Selection {
    pub anchor: usize,
    pub head: usize,
}

/// How many edits the undo stack keeps before dropping the oldest.
pub const UNDO_LIMIT: usize = 128;

/// One reversible text edit: `removed` at `start` was replaced by `inserted`.
struct Revision {
    start: usize,
    removed: String,
    inserted: String,
    cursor_before: usize,
    anchor_before: Option<usize>,
    cursor_after: usize,
    anchor_after: Option<usize>,
}

/// The editable document text with one cursor and an optional selection.
pub struct TextDocument {
    text: String,
    cursor: usize,
    anchor: Option<usize>,
    undo_stack: Vec<Revision>,
    redo_stack: Vec<Revision>,
    revision: u64,
}

impl TextDocument {
    pub fn new(text: impl Into<String>) -> Self {
        Self {
            text: text.into(),
            cursor: 0,
            anchor: None,
            undo_stack: Vec::new(),
            redo_stack: Vec::new(),
            revision: 0,
        }
    }

    /// A counter that changes on every applied text edit, undo, or redo, so a
    /// caller can tell when the text changed without comparing strings.
    pub fn revision(&self) -> u64 {
        self.revision
    }

    pub fn text(&self) -> &str {
        &self.text
    }

    /// The cursor byte offset, always on a UTF-8 character boundary.
    pub fn cursor(&self) -> usize {
        self.cursor
    }

    /// The selection when it covers at least one character.
    pub fn selection(&self) -> Option<Selection> {
        let anchor = self.anchor?;
        if anchor == self.cursor {
            return None;
        }
        Some(Selection {
            anchor,
            head: self.cursor,
        })
    }

    /// The selected byte range in document order.
    pub fn selected_range(&self) -> Option<(usize, usize)> {
        let selection = self.selection()?;
        let start = selection.anchor.min(selection.head);
        let end = selection.anchor.max(selection.head);
        Some((start, end))
    }

    pub fn selected_text(&self) -> Option<&str> {
        let (start, end) = self.selected_range()?;
        self.text.get(start..end)
    }

    /// Move the cursor and drop any selection.
    pub fn set_cursor(&mut self, offset: usize) {
        self.cursor = floor_boundary(&self.text, offset);
        self.anchor = None;
    }

    /// Select `start..end`, with the cursor at `end`.
    pub fn select_range(&mut self, start: usize, end: usize) {
        let start = floor_boundary(&self.text, start);
        let end = floor_boundary(&self.text, end);
        self.anchor = Some(start);
        self.cursor = end;
    }

    /// Double-tap: select the word at `offset`, or a single character when
    /// `offset` is on punctuation or whitespace.
    pub fn double_tap(&mut self, offset: usize) {
        let position = floor_boundary(&self.text, offset);
        let Some(character) = self.text[position..].chars().next() else {
            self.set_cursor(position);
            return;
        };
        if !is_word_char(character) {
            self.select_range(position, position + character.len_utf8());
            return;
        }
        let mut start = position;
        while let Some(previous) = self.text[..start].chars().next_back() {
            if !is_word_char(previous) {
                break;
            }
            start -= previous.len_utf8();
        }
        let mut end = position;
        while let Some(next) = self.text[end..].chars().next() {
            if !is_word_char(next) {
                break;
            }
            end += next.len_utf8();
        }
        self.select_range(start, end);
    }

    /// Triple-tap: select the line at `offset`, excluding the line break.
    pub fn triple_tap(&mut self, offset: usize) {
        let position = floor_boundary(&self.text, offset);
        let start = line_start(&self.text, position);
        let end = line_end(&self.text, position);
        self.select_range(start, end);
    }

    pub fn move_left(&mut self, extend: bool) {
        if !extend {
            if let Some((start, _)) = self.selected_range() {
                self.set_cursor(start);
                return;
            }
        }
        let target = prev_boundary(&self.text, self.cursor);
        self.move_cursor(target, extend);
    }

    pub fn move_right(&mut self, extend: bool) {
        if !extend {
            if let Some((_, end)) = self.selected_range() {
                self.set_cursor(end);
                return;
            }
        }
        let target = next_boundary(&self.text, self.cursor);
        self.move_cursor(target, extend);
    }

    pub fn move_word_left(&mut self, extend: bool) {
        if !extend {
            if let Some((start, _)) = self.selected_range() {
                self.set_cursor(start);
                return;
            }
        }
        let target = word_left(&self.text, self.cursor);
        self.move_cursor(target, extend);
    }

    pub fn move_word_right(&mut self, extend: bool) {
        if !extend {
            if let Some((_, end)) = self.selected_range() {
                self.set_cursor(end);
                return;
            }
        }
        let target = word_right(&self.text, self.cursor);
        self.move_cursor(target, extend);
    }

    pub fn move_line_start(&mut self, extend: bool) {
        let target = line_start(&self.text, self.cursor);
        self.move_cursor(target, extend);
    }

    pub fn move_line_end(&mut self, extend: bool) {
        let target = line_end(&self.text, self.cursor);
        self.move_cursor(target, extend);
    }

    /// Move to the previous line keeping the character column.
    pub fn move_line_up(&mut self, extend: bool) {
        let start = line_start(&self.text, self.cursor);
        if start == 0 {
            self.move_line_start(extend);
            return;
        }
        let column = self.text[start..self.cursor].chars().count();
        let previous_start = line_start(&self.text, start - 1);
        let target = column_offset(&self.text, previous_start, column);
        self.move_cursor(target, extend);
    }

    /// Move to the next line keeping the character column.
    pub fn move_line_down(&mut self, extend: bool) {
        let end = line_end(&self.text, self.cursor);
        if end >= self.text.len() {
            self.move_line_end(extend);
            return;
        }
        let start = line_start(&self.text, self.cursor);
        let column = self.text[start..self.cursor].chars().count();
        let next_start = end + 1;
        let target = column_offset(&self.text, next_start, column);
        self.move_cursor(target, extend);
    }

    /// Replace the selected text (or insert at the cursor) and place the
    /// cursor after the inserted text.
    pub fn insert(&mut self, inserted: &str) {
        let range = self.selected_range();
        let (start, end) = range.unwrap_or((self.cursor, self.cursor));
        let Some(removed) = self.text.get(start..end).map(str::to_string) else {
            return;
        };
        if removed.is_empty() && inserted.is_empty() {
            return;
        }
        if !self.replace_span(start, end, inserted) {
            return;
        }
        let cursor_before = self.cursor;
        let anchor_before = self.anchor;
        self.cursor = start + inserted.len();
        self.anchor = None;
        self.push_revision(Revision {
            start,
            removed,
            inserted: inserted.to_string(),
            cursor_before,
            anchor_before,
            cursor_after: self.cursor,
            anchor_after: self.anchor,
        });
    }

    /// Replace `range` with `replacement` as one undoable edit. Returns false
    /// when the range is invalid or unchanged.
    pub fn replace_range(&mut self, range: std::ops::Range<usize>, replacement: &str) -> bool {
        let Some(removed) = self.text.get(range.clone()).map(str::to_string) else {
            return false;
        };
        if removed == replacement {
            return false;
        }
        let cursor_before = self.cursor;
        let anchor_before = self.anchor;
        if !self.replace_span(range.start, range.end, replacement) {
            return false;
        }
        self.cursor = range.start + replacement.len();
        self.anchor = None;
        self.push_revision(Revision {
            start: range.start,
            removed,
            inserted: replacement.to_string(),
            cursor_before,
            anchor_before,
            cursor_after: self.cursor,
            anchor_after: self.anchor,
        });
        true
    }

    /// Delete the selection, or one character before the cursor.
    pub fn delete_backward(&mut self) {
        let (start, end) = match self.selected_range() {
            Some(range) => range,
            None => {
                let start = prev_boundary(&self.text, self.cursor);
                if start == self.cursor {
                    return;
                }
                (start, self.cursor)
            }
        };
        self.delete_span(start, end);
    }

    /// Delete the selection, or one character after the cursor.
    pub fn delete_forward(&mut self) {
        let (start, end) = match self.selected_range() {
            Some(range) => range,
            None => {
                let end = next_boundary(&self.text, self.cursor);
                if end == self.cursor {
                    return;
                }
                (self.cursor, end)
            }
        };
        self.delete_span(start, end);
    }

    /// Copy the selected text. Returns `None` when nothing is selected.
    pub fn copy(&self) -> Option<String> {
        self.selected_text().map(str::to_string)
    }

    /// Cut the selected text out of the document and return it.
    pub fn cut(&mut self) -> Option<String> {
        let (start, end) = self.selected_range()?;
        let removed = self.text.get(start..end)?.to_string();
        self.delete_span(start, end);
        Some(removed)
    }

    /// Paste `text`, replacing the selection. Line endings are normalized to
    /// `\n` so pasted text stays canonical with the `.md` buffer.
    pub fn paste(&mut self, text: &str) {
        let normalized = text.replace("\r\n", "\n").replace('\r', "\n");
        self.insert(&normalized);
    }

    fn delete_span(&mut self, start: usize, end: usize) {
        let Some(removed) = self.text.get(start..end).map(str::to_string) else {
            return;
        };
        if removed.is_empty() {
            return;
        }
        let cursor_before = self.cursor;
        let anchor_before = self.anchor;
        if !self.replace_span(start, end, "") {
            return;
        }
        self.cursor = start;
        self.anchor = None;
        self.push_revision(Revision {
            start,
            removed,
            inserted: String::new(),
            cursor_before,
            anchor_before,
            cursor_after: self.cursor,
            anchor_after: self.anchor,
        });
    }

    /// Replace `start..end` with `replacement`. Returns false when the range
    /// is outside the text or not on character boundaries.
    fn replace_span(&mut self, start: usize, end: usize, replacement: &str) -> bool {
        let Some(before) = self.text.get(..start) else {
            return false;
        };
        let Some(after) = self.text.get(end..) else {
            return false;
        };
        let mut text =
            String::with_capacity(self.text.len() - (end - start) + replacement.len());
        text.push_str(before);
        text.push_str(replacement);
        text.push_str(after);
        self.text = text;
        true
    }

    fn push_revision(&mut self, revision: Revision) {
        if self.undo_stack.len() == UNDO_LIMIT {
            self.undo_stack.remove(0);
        }
        self.undo_stack.push(revision);
        self.redo_stack.clear();
        self.revision = self.revision.saturating_add(1);
    }

    pub fn can_undo(&self) -> bool {
        !self.undo_stack.is_empty()
    }

    pub fn can_redo(&self) -> bool {
        !self.redo_stack.is_empty()
    }

    /// Undo the last edit. Returns false when nothing is left to undo.
    pub fn undo(&mut self) -> bool {
        let Some(revision) = self.undo_stack.pop() else {
            return false;
        };
        if !self.apply_revision(&revision, false) {
            self.undo_stack.push(revision);
            return false;
        }
        self.revision = self.revision.saturating_add(1);
        self.redo_stack.push(revision);
        true
    }

    /// Redo the last undone edit. Returns false when nothing is left to redo.
    pub fn redo(&mut self) -> bool {
        let Some(revision) = self.redo_stack.pop() else {
            return false;
        };
        if !self.apply_revision(&revision, true) {
            self.redo_stack.push(revision);
            return false;
        }
        self.revision = self.revision.saturating_add(1);
        self.undo_stack.push(revision);
        true
    }

    fn apply_revision(&mut self, revision: &Revision, forward: bool) -> bool {
        if forward {
            let end = revision.start + revision.removed.len();
            if self.replace_span(revision.start, end, &revision.inserted) {
                self.cursor = revision.cursor_after;
                self.anchor = revision.anchor_after;
                return true;
            }
        } else {
            let end = revision.start + revision.inserted.len();
            if self.replace_span(revision.start, end, &revision.removed) {
                self.cursor = revision.cursor_before;
                self.anchor = revision.anchor_before;
                return true;
            }
        }
        false
    }

    fn move_cursor(&mut self, target: usize, extend: bool) {
        if extend {
            if self.anchor.is_none() {
                self.anchor = Some(self.cursor);
            }
        } else {
            self.anchor = None;
        }
        self.cursor = target;
    }
}

/// The incremental search state. The query survives a dismiss so `F3` keeps
/// stepping through the last search.
pub struct SearchState {
    query: String,
    active: bool,
    current: Option<usize>,
}

/// The search status shown in the query bar.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SearchStatus {
    Idle,
    NoMatch,
    Match { current: usize, total: usize },
}

impl SearchState {
    pub fn new() -> Self {
        Self {
            query: String::new(),
            active: false,
            current: None,
        }
    }

    pub fn query(&self) -> &str {
        &self.query
    }

    pub fn is_active(&self) -> bool {
        self.active
    }

    pub fn open(&mut self) {
        self.active = true;
    }

    pub fn dismiss(&mut self) {
        self.active = false;
    }

    /// Set the query typed in the bar and jump to the first match at or after
    /// `from`, wrapping to the first match when none follows.
    pub fn set_query(&mut self, text: &str, query: &str, from: usize) {
        self.query = query.to_string();
        self.active = true;
        let matches = find_matches(text, &self.query);
        let offset = matches
            .iter()
            .find(|range| range.start >= from)
            .or_else(|| matches.first())
            .map(|range| range.start);
        self.current = offset;
    }

    /// Step to the next or previous match, wrapping at the ends.
    pub fn step(&mut self, text: &str, forward: bool) -> Option<(usize, usize)> {
        let matches = find_matches(text, &self.query);
        if matches.is_empty() {
            self.current = None;
            return None;
        }
        let current_index = self
            .current
            .and_then(|offset| matches.iter().position(|range| range.start == offset));
        let index = match (current_index, forward) {
            (Some(index), true) => (index + 1) % matches.len(),
            (Some(index), false) => (index + matches.len() - 1) % matches.len(),
            (None, true) => 0,
            (None, false) => matches.len() - 1,
        };
        let range = matches[index].clone();
        self.current = Some(range.start);
        Some((range.start, range.end))
    }

    pub fn current_match(&self, text: &str) -> Option<(usize, usize)> {
        let offset = self.current?;
        find_matches(text, &self.query)
            .into_iter()
            .find(|range| range.start == offset)
            .map(|range| (range.start, range.end))
    }

    pub fn status(&self, text: &str) -> SearchStatus {
        if self.query.is_empty() {
            return SearchStatus::Idle;
        }
        let matches = find_matches(text, &self.query);
        if matches.is_empty() {
            return SearchStatus::NoMatch;
        }
        let index = self
            .current
            .and_then(|offset| matches.iter().position(|range| range.start == offset))
            .unwrap_or(0);
        SearchStatus::Match {
            current: index + 1,
            total: matches.len(),
        }
    }

    /// The query bar label: empty when idle, `no match`, or `n/m`.
    pub fn label(&self, text: &str) -> String {
        match self.status(text) {
            SearchStatus::Idle => String::new(),
            SearchStatus::NoMatch => "no match".to_string(),
            SearchStatus::Match { current, total } => format!("{current}/{total}"),
        }
    }
}

impl Default for SearchState {
    fn default() -> Self {
        Self::new()
    }
}

/// All non-overlapping matches of `query` in `text`, left to right.
pub fn find_matches(text: &str, query: &str) -> Vec<std::ops::Range<usize>> {
    if query.is_empty() {
        return Vec::new();
    }
    let mut matches = Vec::new();
    let mut from = 0;
    while from <= text.len() {
        let Some(index) = text[from..].find(query) else {
            break;
        };
        let start = from + index;
        let end = start + query.len();
        matches.push(start..end);
        from = end;
    }
    matches
}

/// The lowest reading size in points (`Ctrl+-` stops here).
pub const MIN_READING_SIZE_POINTS: u32 = 10;
/// The highest reading size in points (`Ctrl++` stops here).
pub const MAX_READING_SIZE_POINTS: u32 = 32;
/// The reading size a document opens with.
pub const DEFAULT_READING_SIZE_POINTS: u32 = 16;

/// The reflowing reading size shared by `foot`/`mathed` (`Ctrl++`/`Ctrl+-`/
/// `Ctrl+0`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ReadingSize {
    points: u32,
}

impl ReadingSize {
    pub fn new(points: u32) -> Self {
        Self {
            points: points.clamp(MIN_READING_SIZE_POINTS, MAX_READING_SIZE_POINTS),
        }
    }

    pub fn points(&self) -> u32 {
        self.points
    }

    pub fn adjust(&mut self, delta: i32) {
        let points = i64::from(self.points) + i64::from(delta);
        self.points = points.clamp(
            i64::from(MIN_READING_SIZE_POINTS),
            i64::from(MAX_READING_SIZE_POINTS),
        ) as u32;
    }

    pub fn reset(&mut self) {
        self.points = DEFAULT_READING_SIZE_POINTS;
    }
}

impl Default for ReadingSize {
    fn default() -> Self {
        Self::new(DEFAULT_READING_SIZE_POINTS)
    }
}

fn is_word_char(character: char) -> bool {
    character.is_alphanumeric() || character == '_'
}

fn floor_boundary(text: &str, offset: usize) -> usize {
    let mut offset = offset.min(text.len());
    while offset > 0 && !text.is_char_boundary(offset) {
        offset -= 1;
    }
    offset
}

fn prev_boundary(text: &str, offset: usize) -> usize {
    let mut offset = floor_boundary(text, offset);
    if offset == 0 {
        return 0;
    }
    offset -= 1;
    while offset > 0 && !text.is_char_boundary(offset) {
        offset -= 1;
    }
    offset
}

fn next_boundary(text: &str, offset: usize) -> usize {
    let mut offset = floor_boundary(text, offset);
    if offset >= text.len() {
        return text.len();
    }
    offset += 1;
    while offset < text.len() && !text.is_char_boundary(offset) {
        offset += 1;
    }
    offset
}

fn line_start(text: &str, offset: usize) -> usize {
    text[..offset].rfind('\n').map_or(0, |index| index + 1)
}

fn line_end(text: &str, offset: usize) -> usize {
    text[offset..]
        .find('\n')
        .map_or(text.len(), |index| offset + index)
}

/// The byte offset of `column` characters into the line at `start`, clamped
/// to the line end so short lines keep a shorter cursor.
fn column_offset(text: &str, start: usize, column: usize) -> usize {
    let end = line_end(text, start);
    for (index, (byte, _)) in text[start..end].char_indices().enumerate() {
        if index == column {
            return start + byte;
        }
    }
    end
}

fn word_left(text: &str, offset: usize) -> usize {
    let mut position = floor_boundary(text, offset);
    while position > 0 {
        let Some(previous) = text[..position].chars().next_back() else {
            break;
        };
        if is_word_char(previous) {
            break;
        }
        position -= previous.len_utf8();
    }
    while position > 0 {
        let Some(previous) = text[..position].chars().next_back() else {
            break;
        };
        if !is_word_char(previous) {
            break;
        }
        position -= previous.len_utf8();
    }
    position
}

fn word_right(text: &str, offset: usize) -> usize {
    let mut position = floor_boundary(text, offset);
    while let Some(character) = text[position..].chars().next() {
        if is_word_char(character) {
            break;
        }
        position += character.len_utf8();
    }
    while let Some(character) = text[position..].chars().next() {
        if !is_word_char(character) {
            break;
        }
        position += character.len_utf8();
    }
    position
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn word_navigation_stops_at_word_boundaries() {
        let mut document = TextDocument::new("alpha beta_gamma delta");
        document.move_word_right(false);
        assert_eq!(document.cursor(), 5);
        document.move_word_right(false);
        assert_eq!(document.cursor(), 16);
        document.move_word_left(false);
        assert_eq!(document.cursor(), 6);
        document.move_word_left(false);
        assert_eq!(document.cursor(), 0);
    }

    #[test]
    fn shift_word_navigation_extends_the_selection() {
        let mut document = TextDocument::new("alpha beta gamma");
        document.move_word_right(false);
        document.move_word_right(true);
        assert_eq!(document.selected_text(), Some(" beta"));
        document.move_word_left(true);
        assert_eq!(document.selected_text(), Some(" "));
        assert_eq!(document.cursor(), 6);
        document.move_left(false);
        assert_eq!(document.cursor(), 5);
        assert_eq!(document.selection(), None);
    }

    #[test]
    fn plain_movement_collapses_a_selection() {
        let mut document = TextDocument::new("alpha beta gamma");
        document.select_range(6, 10);
        assert_eq!(document.selected_text(), Some("beta"));
        document.move_right(false);
        assert_eq!(document.cursor(), 10);
        assert_eq!(document.selection(), None);

        document.select_range(6, 10);
        document.move_left(false);
        assert_eq!(document.cursor(), 6);
        assert_eq!(document.selection(), None);
    }

    #[test]
    fn line_navigation_clamps_to_the_line() {
        let mut document = TextDocument::new("first line\nsecond line\nthird");
        document.set_cursor(14);
        document.move_line_start(false);
        assert_eq!(document.cursor(), 11);
        document.move_line_end(false);
        assert_eq!(document.cursor(), 22);
        document.move_line_end(true);
        assert_eq!(document.cursor(), 22);
        document.set_cursor(14);
        document.move_line_end(true);
        assert_eq!(document.selected_text(), Some("ond line"));
    }

    #[test]
    fn double_tap_selects_a_word_and_triple_tap_a_line() {
        let mut document = TextDocument::new("one two three\nfour");
        document.double_tap(6);
        assert_eq!(document.selected_text(), Some("two"));
        document.triple_tap(2);
        assert_eq!(document.selected_text(), Some("one two three"));
        document.double_tap(0);
        assert_eq!(document.selected_text(), Some("one"));
    }

    #[test]
    fn double_tap_on_whitespace_selects_one_character() {
        let mut document = TextDocument::new("a b");
        document.double_tap(1);
        assert_eq!(document.selected_text(), Some(" "));
        document.double_tap(3);
        assert_eq!(document.selection(), None);
        assert_eq!(document.cursor(), 3);
    }

    #[test]
    fn multibyte_text_keeps_cursor_on_boundaries() {
        let mut document = TextDocument::new("éé x");
        document.set_cursor(1);
        assert_eq!(document.cursor(), 0);
        document.move_right(false);
        assert_eq!(document.cursor(), 2);
        document.move_right(false);
        assert_eq!(document.cursor(), 4);
        document.move_word_right(false);
        assert_eq!(document.cursor(), 6);
        document.move_word_left(false);
        assert_eq!(document.cursor(), 5);
        document.move_left(false);
        assert_eq!(document.cursor(), 4);
    }

    #[test]
    fn double_tap_selects_a_multibyte_word() {
        let mut document = TextDocument::new("naïve café");
        document.double_tap(7);
        assert_eq!(document.selected_text(), Some("café"));
    }

    #[test]
    fn insert_replaces_the_selection_and_cursor_follows() {
        let mut document = TextDocument::new("alpha beta");
        document.double_tap(7);
        document.insert("gamma");
        assert_eq!(document.text(), "alpha gamma");
        assert_eq!(document.cursor(), 11);
        assert_eq!(document.selection(), None);
        document.set_cursor(0);
        document.insert("> ");
        assert_eq!(document.text(), "> alpha gamma");
    }

    #[test]
    fn delete_backward_and_forward_handle_selection_and_edges() {
        let mut document = TextDocument::new("abc");
        document.set_cursor(0);
        document.delete_backward();
        assert_eq!(document.text(), "abc");
        document.set_cursor(3);
        document.delete_forward();
        assert_eq!(document.text(), "abc");
        document.delete_backward();
        assert_eq!(document.text(), "ab");
        document.select_range(0, 1);
        document.delete_forward();
        assert_eq!(document.text(), "b");
        assert_eq!(document.cursor(), 0);
    }

    #[test]
    fn incremental_search_reports_n_of_m_and_no_match() {
        let text = "alpha beta gamma beta";
        let mut search = SearchState::new();
        assert_eq!(search.status(text), SearchStatus::Idle);
        search.set_query(text, "beta", 0);
        assert!(search.is_active());
        assert_eq!(search.label(text), "1/2");
        assert_eq!(search.current_match(text), Some((6, 10)));

        search.set_query(text, "beta", 11);
        assert_eq!(search.label(text), "2/2");
        assert_eq!(search.current_match(text), Some((17, 21)));

        search.set_query(text, "beta", 100);
        assert_eq!(search.label(text), "1/2");

        search.set_query(text, "ztz", 0);
        assert_eq!(search.status(text), SearchStatus::NoMatch);
        assert_eq!(search.label(text), "no match");
        assert_eq!(search.current_match(text), None);
    }

    #[test]
    fn f3_steps_matches_and_wraps_after_dismiss() {
        let text = "x foo x foo x foo";
        let mut search = SearchState::new();
        search.set_query(text, "foo", 0);
        assert_eq!(search.step(text, true), Some((8, 11)));
        assert_eq!(search.label(text), "2/3");
        search.dismiss();
        assert!(!search.is_active());
        assert_eq!(search.query(), "foo");
        assert_eq!(search.step(text, true), Some((14, 17)));
        assert_eq!(search.step(text, true), Some((2, 5)));
        assert_eq!(search.step(text, false), Some((14, 17)));
    }

    #[test]
    fn empty_query_has_no_matches() {
        let text = "text";
        let search = SearchState::new();
        assert!(find_matches(text, "").is_empty());
        assert_eq!(search.label(text), "");
    }

    #[test]
    fn reading_size_clamps_and_resets() {
        let mut size = ReadingSize::default();
        assert_eq!(size.points(), DEFAULT_READING_SIZE_POINTS);
        size.adjust(100);
        assert_eq!(size.points(), MAX_READING_SIZE_POINTS);
        size.adjust(-100);
        assert_eq!(size.points(), MIN_READING_SIZE_POINTS);
        size.reset();
        assert_eq!(size.points(), DEFAULT_READING_SIZE_POINTS);
        assert_eq!(ReadingSize::new(5).points(), MIN_READING_SIZE_POINTS);
        assert_eq!(ReadingSize::new(99).points(), MAX_READING_SIZE_POINTS);
    }

    #[test]
    fn line_up_and_down_keep_the_column_and_clamp_short_lines() {
        let mut document = TextDocument::new("abcdef\nab\nabcdef");
        document.set_cursor(4);
        document.move_line_down(false);
        assert_eq!(document.cursor(), 9);
        document.move_line_down(false);
        assert_eq!(document.cursor(), 12);
        document.move_line_up(false);
        assert_eq!(document.cursor(), 9);
        document.set_cursor(5);
        document.move_line_up(false);
        assert_eq!(document.cursor(), 0);
        document.set_cursor(4);
        document.move_line_down(true);
        assert_eq!(document.selected_text(), Some("ef\nab"));
        assert_eq!(document.cursor(), 9);
        document.set_cursor(12);
        document.move_line_down(false);
        assert_eq!(document.cursor(), 16);
    }

    #[test]
    fn undo_and_redo_restore_text_and_cursor() {
        let mut document = TextDocument::new("alpha beta");
        assert!(!document.can_undo());
        assert!(!document.undo());
        document.set_cursor(5);
        document.insert(" gamma");
        document.double_tap(7);
        document.insert("delta");
        assert_eq!(document.text(), "alpha delta beta");

        assert!(document.undo());
        assert_eq!(document.text(), "alpha gamma beta");
        assert_eq!(document.cursor(), 11);
        assert!(document.undo());
        assert_eq!(document.text(), "alpha beta");
        assert_eq!(document.cursor(), 5);
        assert!(!document.can_undo());

        assert!(document.redo());
        assert_eq!(document.text(), "alpha gamma beta");
        assert_eq!(document.cursor(), 11);
        assert!(document.redo());
        assert_eq!(document.text(), "alpha delta beta");
        assert_eq!(document.selection(), None);
        assert!(!document.can_redo());
    }

    #[test]
    fn undo_restores_deleted_text_and_clears_redo_on_new_edit() {
        let mut document = TextDocument::new("one two");
        document.select_range(4, 7);
        document.delete_backward();
        assert_eq!(document.text(), "one ");
        assert_eq!(document.cursor(), 4);
        assert!(document.undo());
        assert_eq!(document.text(), "one two");
        assert_eq!(document.selected_text(), Some("two"));
        assert!(document.can_redo());

        document.insert("three");
        assert_eq!(document.text(), "one three");
        assert!(!document.can_redo());
        assert!(!document.redo());
    }

    #[test]
    fn copy_cut_and_paste_rewrite_the_selection_and_cut_is_undoable() {
        let mut document = TextDocument::new("alpha beta gamma");
        assert_eq!(document.copy(), None);
        assert_eq!(document.cut(), None);
        document.select_range(6, 10);
        assert_eq!(document.copy().as_deref(), Some("beta"));
        assert_eq!(document.cut().as_deref(), Some("beta"));
        assert_eq!(document.text(), "alpha  gamma");
        assert_eq!(document.cursor(), 6);

        document.paste("one\r\ntwo");
        assert_eq!(document.text(), "alpha one\ntwo gamma");
        assert!(document.undo());
        assert_eq!(document.text(), "alpha  gamma");
        assert!(document.undo());
        assert_eq!(document.text(), "alpha beta gamma");
        assert_eq!(document.selected_text(), Some("beta"));
    }

    #[test]
    fn paste_replaces_the_selection_and_places_the_cursor_after_it() {
        let mut document = TextDocument::new("hi world");
        document.select_range(0, 2);
        document.paste("hello");
        assert_eq!(document.text(), "hello world");
        assert_eq!(document.cursor(), 5);
        assert_eq!(document.selection(), None);
    }

    #[test]
    fn undo_stack_drops_the_oldest_edit_at_the_limit() {
        let mut document = TextDocument::new("");
        for _ in 0..UNDO_LIMIT + 4 {
            document.insert("x");
        }
        assert_eq!(document.text().len(), UNDO_LIMIT + 4);
        let mut undone = 0;
        while document.undo() {
            undone += 1;
        }
        assert_eq!(undone, UNDO_LIMIT);
        assert_eq!(document.text().len(), 4);
    }
}
