// Adapted from gpui-mobile (`src/android/platform.rs` and `src/android/text_input.rs`),
// Copyright Balamurali Pandranki, licensed under Apache-2.0.

//! Pure-Rust Android helpers shared with host unit tests.

use std::{
    ops::Range,
    time::{Duration, Instant},
};

const DOUBLE_CLICK_INTERVAL: Duration = Duration::from_millis(400);
const DOUBLE_CLICK_DISTANCE_SQ: f32 = 64.0;

/// Mouse buttons tracked across Android `MotionEvent` sequences.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum PointerButton {
    Left,
    Right,
    Middle,
    Back,
    Forward,
}

impl PointerButton {
    const ALL: [Self; 5] = [
        Self::Left,
        Self::Right,
        Self::Middle,
        Self::Back,
        Self::Forward,
    ];

    fn bit(self) -> u8 {
        match self {
            Self::Left => 1 << 0,
            Self::Right => 1 << 1,
            Self::Middle => 1 << 2,
            Self::Back => 1 << 3,
            Self::Forward => 1 << 4,
        }
    }
}

/// Deduplicates Android's paired `Down`/`ButtonPress` and `ButtonRelease`/`Up`
/// mouse actions and computes multi-click counts.
#[derive(Default)]
pub(crate) struct MouseTracker {
    pressed_mask: u8,
    last_click_button: Option<PointerButton>,
    last_click_position: (f32, f32),
    last_click_time: Option<Instant>,
    click_count: usize,
}

impl MouseTracker {
    pub(crate) fn press(
        &mut self,
        button: PointerButton,
        position: (f32, f32),
        now: Instant,
    ) -> Option<usize> {
        let bit = button.bit();
        if self.pressed_mask & bit != 0 {
            return None;
        }
        self.pressed_mask |= bit;

        let within_interval = self
            .last_click_time
            .is_some_and(|previous| now.saturating_duration_since(previous) <= DOUBLE_CLICK_INTERVAL);
        let dx = position.0 - self.last_click_position.0;
        let dy = position.1 - self.last_click_position.1;
        let within_distance = dx * dx + dy * dy <= DOUBLE_CLICK_DISTANCE_SQ;

        if self.last_click_button == Some(button) && within_interval && within_distance {
            self.click_count += 1;
        } else {
            self.click_count = 1;
        }

        self.last_click_button = Some(button);
        self.last_click_position = position;
        self.last_click_time = Some(now);
        Some(self.click_count)
    }

    pub(crate) fn release(&mut self, button: PointerButton) -> Option<usize> {
        let bit = button.bit();
        if self.pressed_mask & bit == 0 {
            return None;
        }
        self.pressed_mask &= !bit;
        Some(self.click_count.max(1))
    }

    pub(crate) fn release_all(&mut self) -> Vec<(PointerButton, usize)> {
        let mut released = Vec::new();
        for button in PointerButton::ALL {
            if let Some(count) = self.release(button) {
                released.push((button, count));
            }
        }
        released
    }

    pub(crate) fn primary_pressed(&self) -> Option<PointerButton> {
        PointerButton::ALL
            .into_iter()
            .find(|button| self.pressed_mask & button.bit() != 0)
    }
}

/// Tracks whether a single-finger touch sequence stayed within tap slop.
#[derive(Default)]
pub(crate) struct TapCandidate {
    candidate: Option<(i32, (f32, f32))>,
}

impl TapCandidate {
    pub(crate) fn start(&mut self, pointer_id: i32, position: (f32, f32)) {
        if self.candidate.is_some() {
            self.candidate = None;
        } else {
            self.candidate = Some((pointer_id, position));
        }
    }

    pub(crate) fn move_pointer(
        &mut self,
        pointer_id: i32,
        position: (f32, f32),
        max_distance: f32,
    ) {
        let Some((candidate_id, start)) = self.candidate else {
            return;
        };
        if candidate_id != pointer_id || !within_distance(start, position, max_distance) {
            self.candidate = None;
        }
    }

    pub(crate) fn end(
        &mut self,
        pointer_id: i32,
        position: (f32, f32),
        max_distance: f32,
    ) -> bool {
        let Some((candidate_id, start)) = self.candidate.take() else {
            return false;
        };
        candidate_id == pointer_id && within_distance(start, position, max_distance)
    }

    pub(crate) fn cancel(&mut self) {
        self.candidate = None;
    }
}

fn within_distance(start: (f32, f32), end: (f32, f32), max_distance: f32) -> bool {
    let delta_x = end.0 - start.0;
    let delta_y = end.1 - start.1;
    delta_x * delta_x + delta_y * delta_y <= max_distance * max_distance
}

/// Converts Android physical pixel insets `[left, top, right, bottom]` into
/// logical pixels clamped to non-negative values.
pub(crate) fn scale_insets(raw: [i32; 4], scale_factor: f32) -> [f32; 4] {
    let divisor = scale_factor.max(f32::EPSILON);
    raw.map(|edge| edge.max(0) as f32 / divisor)
}

/// Returns whether a TrueType/OpenType font file contains a `CBDT` table, the
/// bitmap emoji format that `swash` can rasterize.
///
/// Android 13+ ships a `COLR` v1 `NotoColorEmoji.ttf` that `swash` cannot render,
/// so checking the table directory lets the loader fall back to a bundled CBDT font.
pub(crate) fn font_has_cbdt_tables(data: &[u8]) -> bool {
    let Some(header) = data.get(..12) else {
        return false;
    };
    let num_tables = u16::from_be_bytes([header[4], header[5]]) as usize;
    let Some(records_bytes) = num_tables.checked_mul(16) else {
        return false;
    };
    let Some(table_dir_end) = 12usize.checked_add(records_bytes) else {
        return false;
    };
    if data.len() < table_dir_end {
        return false;
    }
    for index in 0..num_tables {
        let offset = 12 + index * 16;
        if data.get(offset..offset + 4) == Some(b"CBDT".as_slice()) {
            return true;
        }
    }
    false
}

/// Computes a bounded UTF-16 query window around `selection` so surrounding
/// deletions do not read the entire document buffer.
pub(crate) fn local_deletion_window(
    selection: Range<usize>,
    before: usize,
    after: usize,
    code_points: bool,
) -> Range<usize> {
    // Non-BMP characters take two UTF-16 code units, so multiplying code-point
    // counts by 2 covers the worst case; UTF-16 counts only need +1 to round
    // outward across an adjacent surrogate pair.
    let margin_before = if code_points {
        before.saturating_mul(2)
    } else {
        before.saturating_add(1)
    };
    let margin_after = if code_points {
        after.saturating_mul(2)
    } else {
        after.saturating_add(1)
    };
    selection.start.saturating_sub(margin_before)..selection.end.saturating_add(margin_after)
}

/// Converts Android's `deleteSurroundingText` (UTF-16 units) or
/// `deleteSurroundingTextInCodePoints` (Unicode scalar values) into a UTF-16
/// range within `text`, rounding outward so a surrogate pair is never split.
pub(crate) fn deletion_range(
    text: &str,
    selection: Range<usize>,
    before: usize,
    after: usize,
    code_points: bool,
) -> Range<usize> {
    let mut boundaries = vec![0usize];
    for character in text.chars() {
        let previous = boundaries.last().copied().unwrap_or(0);
        boundaries.push(previous.saturating_add(character.len_utf16()));
    }
    let length = boundaries.last().copied().unwrap_or(0);
    let selection_start = selection.start.min(length);
    let selection_end = selection.end.min(length);

    if code_points {
        let start_index = boundaries.partition_point(|offset| *offset < selection_start);
        let end_index = boundaries.partition_point(|offset| *offset < selection_end);
        let range_start = boundaries
            .get(start_index.saturating_sub(before))
            .copied()
            .unwrap_or(0);
        let last_index = boundaries.len().saturating_sub(1);
        let range_end = boundaries
            .get(end_index.saturating_add(after).min(last_index))
            .copied()
            .unwrap_or(length);
        range_start..range_end
    } else {
        let start = selection_start.saturating_sub(before);
        let end = selection_end.saturating_add(after).min(length);
        let start_index = boundaries
            .partition_point(|offset| *offset <= start)
            .saturating_sub(1);
        let end_index = boundaries.partition_point(|offset| *offset < end);
        let range_start = boundaries.get(start_index).copied().unwrap_or(0);
        let range_end = boundaries.get(end_index).copied().unwrap_or(length);
        range_start..range_end
    }
}

/// Maps an ASCII GPUI key name to its character representation when typed without
/// hardware shortcut modifiers.
pub(crate) fn ascii_key_character(key: &str, shift: bool, capslock_on: bool) -> Option<String> {
    if key == "space" {
        return Some(" ".to_string());
    }
    let mut characters = key.chars();
    let character = characters.next()?;
    if characters.next().is_some() {
        return None;
    }
    let uppercase = shift ^ capslock_on;
    match character {
        'a'..='z' => Some(if uppercase {
            character.to_ascii_uppercase().to_string()
        } else {
            character.to_string()
        }),
        '0'..='9' if !shift => Some(character.to_string()),
        _ => None,
    }
}

/// Returns the typed character for a key forwarded by `InputProxy`, suppressing
/// `key_char` when shortcut modifiers are active so keymap dispatch matches
/// the exact key combination.
pub(crate) fn ime_key_character(
    key: &str,
    control: bool,
    alt: bool,
    platform: bool,
    shift: bool,
    capslock_on: bool,
) -> Option<String> {
    if control || alt || platform {
        return None;
    }
    ascii_key_character(key, shift, capslock_on)
}

#[cfg(test)]
mod tests {
    use super::{
        MouseTracker, PointerButton, TapCandidate, deletion_range, font_has_cbdt_tables,
        ime_key_character, local_deletion_window, scale_insets,
    };
    use std::time::{Duration, Instant};

    #[test]
    fn deletion_preserves_surrogate_pairs() {
        assert_eq!(deletion_range("你😀好", 3..3, 1, 0, false), 1..3);
        assert_eq!(deletion_range("你😀好", 1..1, 0, 1, false), 1..3);
        assert_eq!(deletion_range("你😀好", 3..3, 2, 0, true), 0..3);
        assert_eq!(deletion_range("你😀好", 1..1, 0, 2, true), 1..4);
        assert_eq!(deletion_range("你😀好", 0..0, 99, 99, true), 0..4);
        assert_eq!(deletion_range("你😀好", 99..99, 1, 0, true), 3..4);

        let window = local_deletion_window(10..10, 2, 1, true);
        assert_eq!(window, 6..12);
    }

    #[test]
    fn cbdt_table_detection() {
        assert!(!font_has_cbdt_tables(&[]));
        assert!(!font_has_cbdt_tables(&[0; 11]));

        let mut with_cbdt = vec![0u8; 12 + 2 * 16];
        with_cbdt[4..6].copy_from_slice(&2u16.to_be_bytes());
        with_cbdt[12..16].copy_from_slice(b"cmap");
        with_cbdt[28..32].copy_from_slice(b"CBDT");
        assert!(font_has_cbdt_tables(&with_cbdt));

        let mut colr_only = vec![0u8; 12 + 2 * 16];
        colr_only[4..6].copy_from_slice(&2u16.to_be_bytes());
        colr_only[12..16].copy_from_slice(b"COLR");
        colr_only[28..32].copy_from_slice(b"CPAL");
        assert!(!font_has_cbdt_tables(&colr_only));

        // Truncated table directory returns false cleanly.
        assert!(!font_has_cbdt_tables(&with_cbdt[..20]));
    }

    #[test]
    fn mouse_tracker_deduplicates_down_and_button_press() {
        let mut tracker = MouseTracker::default();
        let start = Instant::now();

        assert_eq!(tracker.press(PointerButton::Left, (10.0, 20.0), start), Some(1));
        assert_eq!(tracker.press(PointerButton::Left, (10.0, 20.0), start), None);
        assert_eq!(tracker.primary_pressed(), Some(PointerButton::Left));

        assert_eq!(tracker.release(PointerButton::Left), Some(1));
        assert_eq!(tracker.release(PointerButton::Left), None);
        assert_eq!(tracker.primary_pressed(), None);
    }

    #[test]
    fn mouse_tracker_counts_multi_clicks_within_threshold() {
        let mut tracker = MouseTracker::default();
        let start = Instant::now();

        assert_eq!(tracker.press(PointerButton::Left, (50.0, 50.0), start), Some(1));
        assert_eq!(tracker.release(PointerButton::Left), Some(1));

        let second = start + Duration::from_millis(150);
        assert_eq!(tracker.press(PointerButton::Left, (53.0, 54.0), second), Some(2));
        assert_eq!(tracker.release(PointerButton::Left), Some(2));

        // Too far resets click count.
        let third = second + Duration::from_millis(100);
        assert_eq!(tracker.press(PointerButton::Left, (80.0, 50.0), third), Some(1));
        assert_eq!(tracker.release(PointerButton::Left), Some(1));

        // Too slow resets click count.
        let fourth = third + Duration::from_millis(500);
        assert_eq!(tracker.press(PointerButton::Left, (80.0, 50.0), fourth), Some(1));
    }

    #[test]
    fn mouse_tracker_supports_right_click_and_chords() {
        let mut tracker = MouseTracker::default();
        let start = Instant::now();

        assert_eq!(tracker.press(PointerButton::Right, (10.0, 10.0), start), Some(1));
        assert_eq!(tracker.primary_pressed(), Some(PointerButton::Right));
        assert_eq!(tracker.press(PointerButton::Left, (10.0, 10.0), start), Some(1));
        assert_eq!(tracker.primary_pressed(), Some(PointerButton::Left));
    }

    #[test]
    fn mouse_tracker_releases_all_on_up_or_cancel() {
        let mut tracker = MouseTracker::default();
        let start = Instant::now();

        tracker.press(PointerButton::Left, (0.0, 0.0), start);
        tracker.press(PointerButton::Middle, (0.0, 0.0), start);

        assert_eq!(
            tracker.release_all(),
            vec![(PointerButton::Left, 1), (PointerButton::Middle, 1)]
        );
        assert!(tracker.release_all().is_empty());
        assert_eq!(tracker.primary_pressed(), None);
    }

    #[test]
    fn tap_candidate_tracks_single_finger_within_slop() {
        let mut candidate = TapCandidate::default();

        candidate.start(0, (100.0, 200.0));
        candidate.move_pointer(0, (105.0, 204.0), 8.0);
        assert!(candidate.end(0, (106.0, 204.0), 8.0));

        // Moving past slop cancels the tap even if release returns near start.
        candidate.start(0, (100.0, 200.0));
        candidate.move_pointer(0, (120.0, 200.0), 8.0);
        assert!(!candidate.end(0, (100.0, 200.0), 8.0));

        // Releasing past slop without a prior move also fails.
        candidate.start(0, (100.0, 200.0));
        assert!(!candidate.end(0, (109.0, 200.0), 8.0));

        // A second finger invalidates the candidate.
        candidate.start(0, (100.0, 200.0));
        candidate.start(1, (150.0, 200.0));
        assert!(!candidate.end(0, (100.0, 200.0), 8.0));

        // Cancellation clears the active candidate.
        candidate.start(0, (100.0, 200.0));
        candidate.cancel();
        assert!(!candidate.end(0, (100.0, 200.0), 8.0));
    }

    #[test]
    fn scale_insets_clamps_negatives_and_scales_by_density() {
        assert_eq!(scale_insets([0, 48, -12, 95], 2.0), [0.0, 24.0, 0.0, 47.5]);
        assert_eq!(scale_insets([10, 20, 30, 40], 1.0), [10.0, 20.0, 30.0, 40.0]);
        assert_eq!(scale_insets([0, 0, -5, 0], 0.0), [0.0, 0.0, 0.0, 0.0]);
    }

    #[test]
    fn ime_key_character_omits_shortcut_modifiers() {
        assert_eq!(ime_key_character("c", true, false, false, true, false), None);
        assert_eq!(ime_key_character("c", true, false, false, false, false), None);
        assert_eq!(ime_key_character("c", false, true, false, false, false), None);
        assert_eq!(ime_key_character("c", false, false, true, false, false), None);
        assert_eq!(
            ime_key_character("c", false, false, false, true, false),
            Some("C".to_string())
        );
        assert_eq!(
            ime_key_character("c", false, false, false, false, false),
            Some("c".to_string())
        );
    }
}
