//! Built-in text rasterizer for the Tier-0 CPU framebuffer.
//!
//! The default `tier0-hwc` build links no font crate and loads no font files,
//! so the host carries one 5x7 bitmap face for printable ASCII. Any character
//! without a glyph (non-ASCII, control) draws as a hollow box. Each glyph pixel
//! becomes a solid rectangle scaled by [`TextScale`], so the same face serves
//! every reading size without re-hinting.

use crate::surface::{Color, CpuSurface};
use crate::tiles::Rect;

/// Width of one glyph in font pixels.
pub const GLYPH_WIDTH: u32 = 5;
/// Height of one glyph in font pixels.
pub const GLYPH_HEIGHT: u32 = 7;
/// Horizontal distance between glyph origins in font pixels, including the
/// one-column gap.
pub const CELL_ADVANCE: u32 = GLYPH_WIDTH + 1;
/// Vertical distance between line origins in font pixels, including the
/// one-row gap.
pub const LINE_ADVANCE: u32 = GLYPH_HEIGHT + 1;

/// The box drawn for a character that has no glyph.
pub const MISSING_GLYPH: [u8; 7] = [
    0b11111, 0b10001, 0b10001, 0b10001, 0b10001, 0b10001, 0b11111,
];

/// One bitmap row per printable ASCII character from `' '` to `'~'`, top row
/// first, with the leftmost column in bit 4.
const ASCII_GLYPHS: [[u8; 7]; 95] = [
    // space
    [0b00000, 0b00000, 0b00000, 0b00000, 0b00000, 0b00000, 0b00000],
    // !
    [0b00100, 0b00100, 0b00100, 0b00100, 0b00100, 0b00000, 0b00100],
    // "
    [0b01010, 0b01010, 0b00000, 0b00000, 0b00000, 0b00000, 0b00000],
    // #
    [0b01010, 0b01010, 0b11111, 0b01010, 0b11111, 0b01010, 0b01010],
    // $
    [0b00100, 0b01111, 0b10100, 0b01110, 0b00101, 0b11110, 0b00100],
    // %
    [0b11000, 0b11001, 0b00010, 0b00100, 0b01000, 0b10011, 0b00011],
    // &
    [0b01100, 0b10010, 0b10100, 0b01000, 0b10101, 0b10010, 0b01101],
    // '
    [0b00100, 0b00100, 0b00000, 0b00000, 0b00000, 0b00000, 0b00000],
    // (
    [0b00010, 0b00100, 0b01000, 0b01000, 0b01000, 0b00100, 0b00010],
    // )
    [0b01000, 0b00100, 0b00010, 0b00010, 0b00010, 0b00100, 0b01000],
    // *
    [0b00000, 0b00100, 0b10101, 0b01110, 0b10101, 0b00100, 0b00000],
    // +
    [0b00000, 0b00100, 0b00100, 0b11111, 0b00100, 0b00100, 0b00000],
    // ,
    [0b00000, 0b00000, 0b00000, 0b00000, 0b00110, 0b00100, 0b01000],
    // -
    [0b00000, 0b00000, 0b00000, 0b11111, 0b00000, 0b00000, 0b00000],
    // .
    [0b00000, 0b00000, 0b00000, 0b00000, 0b00000, 0b00110, 0b00110],
    // /
    [0b00001, 0b00001, 0b00010, 0b00100, 0b01000, 0b10000, 0b10000],
    // 0
    [0b01110, 0b10001, 0b10011, 0b10101, 0b11001, 0b10001, 0b01110],
    // 1
    [0b00100, 0b01100, 0b00100, 0b00100, 0b00100, 0b00100, 0b01110],
    // 2
    [0b01110, 0b10001, 0b00001, 0b00010, 0b00100, 0b01000, 0b11111],
    // 3
    [0b11110, 0b00001, 0b00001, 0b01110, 0b00001, 0b00001, 0b11110],
    // 4
    [0b00010, 0b00110, 0b01010, 0b10010, 0b11111, 0b00010, 0b00010],
    // 5
    [0b11111, 0b10000, 0b11110, 0b00001, 0b00001, 0b10001, 0b01110],
    // 6
    [0b00110, 0b01000, 0b10000, 0b11110, 0b10001, 0b10001, 0b01110],
    // 7
    [0b11111, 0b00001, 0b00010, 0b00100, 0b01000, 0b01000, 0b01000],
    // 8
    [0b01110, 0b10001, 0b10001, 0b01110, 0b10001, 0b10001, 0b01110],
    // 9
    [0b01110, 0b10001, 0b10001, 0b01111, 0b00001, 0b00010, 0b01100],
    // :
    [0b00000, 0b00110, 0b00110, 0b00000, 0b00110, 0b00110, 0b00000],
    // ;
    [0b00000, 0b00110, 0b00110, 0b00000, 0b00110, 0b00100, 0b01000],
    // <
    [0b00010, 0b00100, 0b01000, 0b10000, 0b01000, 0b00100, 0b00010],
    // =
    [0b00000, 0b00000, 0b11111, 0b00000, 0b11111, 0b00000, 0b00000],
    // >
    [0b01000, 0b00100, 0b00010, 0b00001, 0b00010, 0b00100, 0b01000],
    // ?
    [0b01110, 0b10001, 0b00001, 0b00010, 0b00100, 0b00000, 0b00100],
    // @
    [0b01110, 0b10001, 0b10111, 0b10101, 0b10111, 0b10000, 0b01110],
    // A
    [0b01110, 0b10001, 0b10001, 0b11111, 0b10001, 0b10001, 0b10001],
    // B
    [0b11110, 0b10001, 0b10001, 0b11110, 0b10001, 0b10001, 0b11110],
    // C
    [0b01110, 0b10001, 0b10000, 0b10000, 0b10000, 0b10001, 0b01110],
    // D
    [0b11100, 0b10010, 0b10001, 0b10001, 0b10001, 0b10010, 0b11100],
    // E
    [0b11111, 0b10000, 0b10000, 0b11110, 0b10000, 0b10000, 0b11111],
    // F
    [0b11111, 0b10000, 0b10000, 0b11110, 0b10000, 0b10000, 0b10000],
    // G
    [0b01110, 0b10001, 0b10000, 0b10111, 0b10001, 0b10001, 0b01110],
    // H
    [0b10001, 0b10001, 0b10001, 0b11111, 0b10001, 0b10001, 0b10001],
    // I
    [0b01110, 0b00100, 0b00100, 0b00100, 0b00100, 0b00100, 0b01110],
    // J
    [0b00111, 0b00010, 0b00010, 0b00010, 0b00010, 0b10010, 0b01100],
    // K
    [0b10001, 0b10010, 0b10100, 0b11000, 0b10100, 0b10010, 0b10001],
    // L
    [0b10000, 0b10000, 0b10000, 0b10000, 0b10000, 0b10000, 0b11111],
    // M
    [0b10001, 0b11011, 0b10101, 0b10101, 0b10001, 0b10001, 0b10001],
    // N
    [0b10001, 0b11001, 0b10101, 0b10011, 0b10001, 0b10001, 0b10001],
    // O
    [0b01110, 0b10001, 0b10001, 0b10001, 0b10001, 0b10001, 0b01110],
    // P
    [0b11110, 0b10001, 0b10001, 0b11110, 0b10000, 0b10000, 0b10000],
    // Q
    [0b01110, 0b10001, 0b10001, 0b10001, 0b10101, 0b10010, 0b01101],
    // R
    [0b11110, 0b10001, 0b10001, 0b11110, 0b10100, 0b10010, 0b10001],
    // S
    [0b01111, 0b10000, 0b10000, 0b01110, 0b00001, 0b00001, 0b11110],
    // T
    [0b11111, 0b00100, 0b00100, 0b00100, 0b00100, 0b00100, 0b00100],
    // U
    [0b10001, 0b10001, 0b10001, 0b10001, 0b10001, 0b10001, 0b01110],
    // V
    [0b10001, 0b10001, 0b10001, 0b10001, 0b10001, 0b01010, 0b00100],
    // W
    [0b10001, 0b10001, 0b10001, 0b10101, 0b10101, 0b11011, 0b10001],
    // X
    [0b10001, 0b10001, 0b01010, 0b00100, 0b01010, 0b10001, 0b10001],
    // Y
    [0b10001, 0b10001, 0b01010, 0b00100, 0b00100, 0b00100, 0b00100],
    // Z
    [0b11111, 0b00001, 0b00010, 0b00100, 0b01000, 0b10000, 0b11111],
    // [
    [0b01110, 0b01000, 0b01000, 0b01000, 0b01000, 0b01000, 0b01110],
    // \
    [0b10000, 0b10000, 0b01000, 0b00100, 0b00010, 0b00001, 0b00001],
    // ]
    [0b01110, 0b00010, 0b00010, 0b00010, 0b00010, 0b00010, 0b01110],
    // ^
    [0b00100, 0b01010, 0b10001, 0b00000, 0b00000, 0b00000, 0b00000],
    // _
    [0b00000, 0b00000, 0b00000, 0b00000, 0b00000, 0b00000, 0b11111],
    // `
    [0b01000, 0b00100, 0b00000, 0b00000, 0b00000, 0b00000, 0b00000],
    // a
    [0b00000, 0b00000, 0b01110, 0b00001, 0b01111, 0b10001, 0b01111],
    // b
    [0b10000, 0b10000, 0b11110, 0b10001, 0b10001, 0b10001, 0b11110],
    // c
    [0b00000, 0b00000, 0b01110, 0b10000, 0b10000, 0b10001, 0b01110],
    // d
    [0b00001, 0b00001, 0b01111, 0b10001, 0b10001, 0b10001, 0b01111],
    // e
    [0b00000, 0b00000, 0b01110, 0b10001, 0b11111, 0b10000, 0b01110],
    // f
    [0b00110, 0b01000, 0b01000, 0b11100, 0b01000, 0b01000, 0b01000],
    // g
    [0b00000, 0b01111, 0b10001, 0b10001, 0b01111, 0b00001, 0b01110],
    // h
    [0b10000, 0b10000, 0b11110, 0b10001, 0b10001, 0b10001, 0b10001],
    // i
    [0b00100, 0b00000, 0b01100, 0b00100, 0b00100, 0b00100, 0b01110],
    // j
    [0b00010, 0b00000, 0b00110, 0b00010, 0b00010, 0b10010, 0b01100],
    // k
    [0b10000, 0b10000, 0b10010, 0b10100, 0b11000, 0b10100, 0b10010],
    // l
    [0b01100, 0b00100, 0b00100, 0b00100, 0b00100, 0b00100, 0b01110],
    // m
    [0b00000, 0b00000, 0b11010, 0b10101, 0b10101, 0b10101, 0b10101],
    // n
    [0b00000, 0b00000, 0b11110, 0b10001, 0b10001, 0b10001, 0b10001],
    // o
    [0b00000, 0b00000, 0b01110, 0b10001, 0b10001, 0b10001, 0b01110],
    // p
    [0b00000, 0b11110, 0b10001, 0b10001, 0b11110, 0b10000, 0b10000],
    // q
    [0b00000, 0b01111, 0b10001, 0b10001, 0b01111, 0b00001, 0b00001],
    // r
    [0b00000, 0b00000, 0b10110, 0b11001, 0b10000, 0b10000, 0b10000],
    // s
    [0b00000, 0b00000, 0b01111, 0b10000, 0b01110, 0b00001, 0b11110],
    // t
    [0b01000, 0b01000, 0b11100, 0b01000, 0b01000, 0b01001, 0b00110],
    // u
    [0b00000, 0b00000, 0b10001, 0b10001, 0b10001, 0b10011, 0b01101],
    // v
    [0b00000, 0b00000, 0b10001, 0b10001, 0b10001, 0b01010, 0b00100],
    // w
    [0b00000, 0b00000, 0b10001, 0b10001, 0b10101, 0b10101, 0b01010],
    // x
    [0b00000, 0b00000, 0b10001, 0b01010, 0b00100, 0b01010, 0b10001],
    // y
    [0b00000, 0b10001, 0b10001, 0b10001, 0b01111, 0b00001, 0b01110],
    // z
    [0b00000, 0b00000, 0b11111, 0b00010, 0b00100, 0b01000, 0b11111],
    // {
    [0b00010, 0b00100, 0b00100, 0b01000, 0b00100, 0b00100, 0b00010],
    // |
    [0b00100, 0b00100, 0b00100, 0b00100, 0b00100, 0b00100, 0b00100],
    // }
    [0b01000, 0b00100, 0b00100, 0b00010, 0b00100, 0b00100, 0b01000],
    // ~
    [0b00000, 0b00000, 0b01001, 0b10110, 0b00000, 0b00000, 0b00000],
];

/// The bitmap rows for `character`, or `None` when it has no glyph.
pub fn glyph(character: char) -> Option<[u8; 7]> {
    let code = u32::from(character);
    if !(0x20..=0x7e).contains(&code) {
        return None;
    }
    ASCII_GLYPHS.get((code - 0x20) as usize).copied()
}

/// Surface pixels per font pixel, stored in half-pixel steps so whole scales
/// and half scales such as 1.5x render exactly.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct TextScale {
    halves: u32,
}

impl TextScale {
    /// One surface pixel per font pixel.
    pub const ONE: Self = Self { halves: 2 };

    /// Scale for `scale` whole pixels per font pixel; zero is treated as one
    /// so text never collapses to nothing.
    pub fn whole(scale: u32) -> Self {
        Self::from_halves(scale.saturating_mul(2))
    }

    /// Scale for `halves` half pixels per font pixel; below two halves is
    /// treated as one whole pixel.
    pub fn from_halves(halves: u32) -> Self {
        Self {
            halves: halves.max(2),
        }
    }

    /// Half-pixel units per font pixel.
    pub fn halves(self) -> u32 {
        self.halves
    }

    /// Surface pixels covered by `font_pixels` font pixels, rounded up so
    /// neighboring pixels never overlap or leave a gap at half scales.
    pub fn pixels(self, font_pixels: u32) -> u32 {
        let scaled = u64::from(font_pixels) * u64::from(self.halves);
        scaled.div_ceil(2).min(u64::from(u32::MAX)) as u32
    }
}

/// Pixel width of one character cell at `scale`.
pub fn cell_width(scale: TextScale) -> u32 {
    scale.pixels(CELL_ADVANCE)
}

/// Pixel height of one line at `scale`.
pub fn line_height(scale: TextScale) -> u32 {
    scale.pixels(LINE_ADVANCE)
}

/// Draw one line of text with its top-left at `(x, y)`. Text outside the
/// surface is clipped without marking damage there.
pub fn draw_text(
    surface: &mut CpuSurface,
    x: i32,
    y: i32,
    text: &str,
    scale: TextScale,
    color: Color,
) {
    let mut caret = x;
    for character in text.chars() {
        let rows = glyph(character).unwrap_or(MISSING_GLYPH);
        draw_glyph(surface, caret, y, &rows, scale, color);
        caret = caret.saturating_add(cell_width(scale) as i32);
    }
}

fn draw_glyph(
    surface: &mut CpuSurface,
    x: i32,
    y: i32,
    rows: &[u8; 7],
    scale: TextScale,
    color: Color,
) {
    for (row_index, bits) in rows.iter().enumerate() {
        let top_font = row_index as u32;
        let top = y.saturating_add(scale.pixels(top_font) as i32);
        let height = scale
            .pixels(top_font + 1)
            .saturating_sub(scale.pixels(top_font))
            .max(1);
        for column in 0..GLYPH_WIDTH {
            if bits & (1 << (GLYPH_WIDTH - 1 - column)) == 0 {
                continue;
            }
            let left = x.saturating_add(scale.pixels(column) as i32);
            let width = scale
                .pixels(column + 1)
                .saturating_sub(scale.pixels(column))
                .max(1);
            surface.fill_rect(Rect::new(left, top, width, height), color);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const WHITE: Color = Color {
        r: 255,
        g: 255,
        b: 255,
        a: 255,
    };

    #[test]
    fn ascii_glyphs_cover_only_the_printable_range() {
        assert_eq!(glyph(' '), Some([0; 7]));
        assert_eq!(
            glyph('A'),
            Some([0b01110, 0b10001, 0b10001, 0b11111, 0b10001, 0b10001, 0b10001])
        );
        assert_eq!(glyph('~').map(|rows| rows[2]), Some(0b01001));
        assert_eq!(glyph('\n'), None);
        assert_eq!(glyph('é'), None);
    }

    #[test]
    fn draw_text_advances_by_cell_width_and_leaves_gaps_empty() {
        let mut surface = CpuSurface::new(64, 16).expect("surface");
        draw_text(&mut surface, 0, 0, "I A", TextScale::ONE, WHITE);
        // 'I' row 0 is 01110: columns 1..=3 are lit at y = 0.
        assert_eq!(surface.pixel(0, 0), Some(Color { r: 0, g: 0, b: 0, a: 0 }));
        assert_eq!(surface.pixel(1, 0), Some(WHITE));
        assert_eq!(surface.pixel(3, 0), Some(WHITE));
        assert_eq!(surface.pixel(4, 0), Some(Color { r: 0, g: 0, b: 0, a: 0 }));
        // Space occupies cell 1 (x = 6..11) and stays empty.
        assert_eq!(surface.pixel(6, 0), Some(Color { r: 0, g: 0, b: 0, a: 0 }));
        // 'A' starts at x = 12; its top row is 01110.
        assert_eq!(surface.pixel(12, 0), Some(Color { r: 0, g: 0, b: 0, a: 0 }));
        assert_eq!(surface.pixel(13, 0), Some(WHITE));
    }

    #[test]
    fn scale_multiplies_each_font_pixel() {
        let mut surface = CpuSurface::new(64, 32).expect("surface");
        draw_text(&mut surface, 0, 0, "I", TextScale::whole(2), WHITE);
        // Top row columns 1..=3 cover x = 2..7 and y = 0..1.
        assert_eq!(surface.pixel(2, 0), Some(WHITE));
        assert_eq!(surface.pixel(5, 1), Some(WHITE));
        assert_eq!(surface.pixel(6, 1), Some(WHITE));
        assert_eq!(surface.pixel(8, 1), Some(Color { r: 0, g: 0, b: 0, a: 0 }));
        // Row 1 has only the middle column lit at x = 4..5, y = 2..3.
        assert_eq!(surface.pixel(4, 2), Some(WHITE));
        assert_eq!(surface.pixel(2, 2), Some(Color { r: 0, g: 0, b: 0, a: 0 }));
        assert_eq!(cell_width(TextScale::whole(2)), 12);
        assert_eq!(line_height(TextScale::whole(2)), 16);
        assert_eq!(cell_width(TextScale::whole(0)), CELL_ADVANCE);
    }

    #[test]
    fn half_scale_renders_exact_one_point_five_pixels() {
        let scale = TextScale::from_halves(3);
        assert_eq!(cell_width(scale), 9);
        assert_eq!(line_height(scale), 12);
        assert_eq!(scale.pixels(GLYPH_HEIGHT), 11);
        let mut surface = CpuSurface::new(64, 32).expect("surface");
        draw_text(&mut surface, 0, 0, "I", scale, WHITE);
        // Font column 1 spans x = 2..3, column 2 spans x = 3..5, and column 3
        // spans x = 5..6. Row 0 spans y = 0..2.
        assert_eq!(surface.pixel(2, 0), Some(WHITE));
        assert_eq!(surface.pixel(3, 0), Some(WHITE));
        assert_eq!(surface.pixel(4, 1), Some(WHITE));
        assert_eq!(surface.pixel(5, 1), Some(WHITE));
        assert_eq!(surface.pixel(6, 1), Some(Color { r: 0, g: 0, b: 0, a: 0 }));
        // Row 1 spans y = 2..3 and lights only font column 2 (x = 3..5).
        assert_eq!(surface.pixel(3, 2), Some(WHITE));
        assert_eq!(surface.pixel(4, 2), Some(WHITE));
        assert_eq!(surface.pixel(2, 2), Some(Color { r: 0, g: 0, b: 0, a: 0 }));
        assert_eq!(surface.pixel(3, 3), Some(WHITE));
    }

    #[test]
    fn missing_glyph_draws_a_hollow_box() {
        let mut surface = CpuSurface::new(64, 16).expect("surface");
        draw_text(&mut surface, 0, 0, "é", TextScale::ONE, WHITE);
        assert_eq!(surface.pixel(0, 0), Some(WHITE));
        assert_eq!(surface.pixel(2, 0), Some(WHITE));
        assert_eq!(surface.pixel(2, 2), Some(Color { r: 0, g: 0, b: 0, a: 0 }));
        assert_eq!(surface.pixel(4, 6), Some(WHITE));
    }

    #[test]
    fn text_outside_the_surface_marks_no_damage() {
        let mut surface = CpuSurface::new(256, 32).expect("surface");
        let mut window = vec![0u8; surface.stride() * 32];
        surface.present_into(&mut window).expect("present");
        draw_text(&mut surface, 400, 0, "offscreen", TextScale::ONE, WHITE);
        assert!(surface.is_idle());
        draw_text(&mut surface, -100, 0, "x", TextScale::ONE, WHITE);
        assert!(surface.is_idle());
        draw_text(&mut surface, 0, 0, "A", TextScale::ONE, WHITE);
        assert!(!surface.is_idle());
    }
}
