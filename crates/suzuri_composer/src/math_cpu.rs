//! Tier-0 CPU math rasterizer: RaTeX -> SVG -> resvg pixmap.
//!
//! Uses the same RaTeX parser/layout/SVG stack as `math_render`, but with no
//! GPUI types or GPU surface. Rendered formulas are premultiplied RGBA images
//! that the host blends into the CPU framebuffer, kept in a bounded LRU cache
//! so a repaint or edit does not rasterize an unchanged formula again.

use std::collections::{HashMap, VecDeque};
use std::ops::Range;

use ratex_layout::{LayoutOptions, layout, to_display_list};
use ratex_svg::{SvgOptions, render_to_svg as ratex_render_to_svg};
use ratex_types::color::Color as RatexColor;
use ratex_types::math_style::MathStyle as RatexMathStyle;

use crate::surface::Color;

/// Most rendered formulas kept in the cache before the least recently used
/// entry is dropped.
pub const MAX_MATH_CACHE_ENTRIES: usize = 64;
/// Largest formula bitmap width rasterized on the CPU host.
pub const MAX_FORMULA_WIDTH: u32 = 4096;
/// Largest formula bitmap height rasterized on the CPU host.
pub const MAX_FORMULA_HEIGHT: u32 = 2048;

/// Whether a formula sits inline in a paragraph or stands alone as a block.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum FormulaStyle {
    Inline,
    Display,
}

/// A rasterized formula with premultiplied RGBA pixels.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RenderedFormula {
    pub width: u32,
    pub height: u32,
    /// Distance from the top of the bitmap to the formula baseline.
    pub baseline: u32,
    /// Row-major premultiplied RGBA pixels, `width * height * 4` bytes.
    pub pixels: Vec<u8>,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct CacheKey {
    source: String,
    style: FormulaStyle,
    font_px: u32,
    color: [u8; 4],
}

/// Bounded LRU cache of rasterized formulas.
pub struct MathCache {
    limit: usize,
    entries: HashMap<CacheKey, RenderedFormula>,
    order: VecDeque<CacheKey>,
    hits: u64,
    misses: u64,
}

impl Default for MathCache {
    fn default() -> Self {
        Self::new()
    }
}

impl MathCache {
    pub fn new() -> Self {
        Self::with_limit(MAX_MATH_CACHE_ENTRIES)
    }

    fn with_limit(limit: usize) -> Self {
        Self {
            limit: limit.max(1),
            entries: HashMap::new(),
            order: VecDeque::new(),
            hits: 0,
            misses: 0,
        }
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    pub fn hits(&self) -> u64 {
        self.hits
    }

    pub fn misses(&self) -> u64 {
        self.misses
    }

    /// Drop every cached formula (for example on a memory warning).
    pub fn trim_memory(&mut self) {
        self.entries.clear();
        self.order.clear();
    }

    /// Rasterize `source` at `font_px`, or return the cached bitmap. Invalid
    /// or oversized formulas return `None` and are not cached.
    pub fn render(
        &mut self,
        source: &str,
        style: FormulaStyle,
        font_px: u32,
        color: Color,
    ) -> Option<&RenderedFormula> {
        let key = CacheKey {
            source: source.to_string(),
            style,
            font_px: font_px.max(1),
            color: [color.r, color.g, color.b, color.a],
        };
        if self.entries.contains_key(&key) {
            self.hits += 1;
            self.touch(&key);
            return self.entries.get(&key);
        }
        self.misses += 1;
        let formula = rasterize(&key)?;
        while self.entries.len() >= self.limit {
            let Some(oldest) = self.order.pop_front() else {
                break;
            };
            self.entries.remove(&oldest);
        }
        self.order.push_back(key.clone());
        self.entries.insert(key.clone(), formula);
        self.entries.get(&key)
    }

    fn touch(&mut self, key: &CacheKey) {
        if let Some(position) = self.order.iter().position(|existing| existing == key) {
            if let Some(existing) = self.order.remove(position) {
                self.order.push_back(existing);
            }
        }
    }
}

fn rasterize(key: &CacheKey) -> Option<RenderedFormula> {
    let nodes = ratex_parser::parse(&key.source).ok()?;
    let options = LayoutOptions {
        style: match key.style {
            FormulaStyle::Inline => RatexMathStyle::Text,
            FormulaStyle::Display => RatexMathStyle::Display,
        },
        color: RatexColor {
            r: f32::from(key.color[0]) / 255.0,
            g: f32::from(key.color[1]) / 255.0,
            b: f32::from(key.color[2]) / 255.0,
            a: f32::from(key.color[3]) / 255.0,
        },
        ..Default::default()
    };
    let display_list = to_display_list(&layout(&nodes, &options));
    let svg = ratex_render_to_svg(
        &display_list,
        &SvgOptions {
            font_size: f64::from(key.font_px),
            padding: 0.0,
            embed_glyphs: true,
            ..Default::default()
        },
    );
    let tree = usvg::Tree::from_str(&svg, &usvg::Options::default()).ok()?;
    let size = tree.size();
    if size.width() <= 0.0 || size.height() <= 0.0 {
        return None;
    }
    let width = size.width().ceil() as u32;
    let height = size.height().ceil() as u32;
    if width == 0
        || height == 0
        || width > MAX_FORMULA_WIDTH
        || height > MAX_FORMULA_HEIGHT
    {
        return None;
    }
    let mut pixmap = resvg::tiny_skia::Pixmap::new(width, height)?;
    resvg::render(
        &tree,
        resvg::tiny_skia::Transform::from_scale(
            width as f32 / size.width(),
            height as f32 / size.height(),
        ),
        &mut pixmap.as_mut(),
    );
    let mut pixels = Vec::with_capacity(width as usize * height as usize * 4);
    for pixel in pixmap.pixels() {
        pixels.push(pixel.red());
        pixels.push(pixel.green());
        pixels.push(pixel.blue());
        pixels.push(pixel.alpha());
    }
    let baseline = ((display_list.height as f32 * key.font_px as f32).round() as u32).min(height);
    Some(RenderedFormula {
        width,
        height,
        baseline,
        pixels,
    })
}

/// How an image block attaches to the source lines.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MathPlacement {
    /// The bitmap replaces its source lines.
    Replace,
    /// The bitmap sits under the source line that contains its anchor.
    BelowLine,
    /// The bitmap replaces an inline `$...$` or `\(...\)` span inside a
    /// text row while the row keeps its text columns.
    Inline,
}

/// A display math block detected in the document and rasterized at the
/// current line height.
pub struct MathBlock {
    /// Byte range of the replaced source lines, or the anchor range for a
    /// derived block that sits below a line.
    pub source: Range<usize>,
    pub first_line: usize,
    pub last_line: usize,
    /// Visual rows the bitmap occupies.
    pub rows: usize,
    pub placement: MathPlacement,
    pub formula: RenderedFormula,
}

/// Find `$$...$$` and `\[...\]` display math blocks whose delimiters sit on
/// their own lines. A single line can hold the whole formula (`$$E = mc^2$$`
/// or `\[E = mc^2\]`); otherwise an opening `$$`/`\[` line and its matching
/// closing line delimit the formula. Blocks whose LaTeX does not parse stay
/// plain text so a half-typed formula remains editable.
pub fn math_blocks_from_document(
    text: &str,
    font_px: u32,
    line_height: u32,
    color: Color,
    cache: &mut MathCache,
) -> Vec<MathBlock> {
    let line_height = line_height.max(1);
    let mut blocks = Vec::new();
    let mut lines: Vec<(usize, usize, &str)> = Vec::new();
    let mut line_start = 0usize;
    for line in text.split('\n') {
        let line_end = line_start + line.len();
        lines.push((line_start, line_end, line));
        line_start = line_end + 1;
    }
    let mut index = 0usize;
    while index < lines.len() {
        let Some((start, end, line)) = lines.get(index).copied() else {
            break;
        };
        let trimmed = line.trim();
        if let Some(inner) = single_line_math(trimmed) {
            if let Some(formula) = cache.render(inner, FormulaStyle::Display, font_px, color) {
                let rows = formula.height.div_ceil(line_height).max(1) as usize;
                blocks.push(MathBlock {
                    source: start..end,
                    first_line: index,
                    last_line: index,
                    rows,
                    placement: MathPlacement::Replace,
                    formula: formula.clone(),
                });
            }
            index += 1;
            continue;
        }
        let multiline_delimiter = match trimmed {
            "$$" => Some("$$"),
            "\\[" => Some("\\]"),
            _ => None,
        };
        if let Some(closer_delimiter) = multiline_delimiter {
            let closing = (index + 1..lines.len()).find(|candidate| {
                lines.get(*candidate).is_some_and(|(_, _, candidate_line)| {
                    candidate_line.trim() == closer_delimiter
                })
            });
            if let Some(close) = closing {
                let content_start = lines.get(index + 1).map_or(end + 1, |(start, _, _)| *start);
                let content_end = lines.get(close).map_or(content_start, |(start, _, _)| *start);
                let content = text.get(content_start..content_end).unwrap_or("").trim();
                if !content.is_empty() {
                    if let Some(formula) = cache.render(content, FormulaStyle::Display, font_px, color) {
                        let rows = formula.height.div_ceil(line_height).max(1) as usize;
                        let block_end = lines.get(close).map_or(content_end, |(_, end, _)| *end);
                        blocks.push(MathBlock {
                            source: start..block_end,
                            first_line: index,
                            last_line: close,
                            rows,
                            placement: MathPlacement::Replace,
                            formula: formula.clone(),
                        });
                    }
                }
                index = close + 1;
                continue;
            }
        }
        index += 1;
    }
    blocks
}

/// Find inline `$...$` and `\(...\)` formulas on single lines. The returned
/// block's `source` covers the delimiters and formula text so the view can
/// blank those characters and paint the bitmap inside the same columns.
/// Escaped delimiters (`\$`) and display `$$` delimiters stay plain text, and
/// a formula whose LaTeX does not parse stays plain text so a half-typed
/// formula remains editable.
pub fn inline_math_blocks_from_document(
    text: &str,
    font_px: u32,
    color: Color,
    cache: &mut MathCache,
) -> Vec<MathBlock> {
    let mut blocks = Vec::new();
    let mut line_index = 0usize;
    let mut line_start = 0usize;
    for line in text.split('\n') {
        let line_end = line_start + line.len();
        let bytes = line.as_bytes();
        let mut at = 0usize;
        while at < bytes.len() {
            let (inner_start, inner_end, close_end) = if bytes.get(at) == Some(&b'$') {
                if bytes.get(at + 1) == Some(&b'$') {
                    at += 2;
                    continue;
                }
                if is_escaped(bytes, at) {
                    at += 1;
                    continue;
                }
                let mut cursor = at + 1;
                let mut closing = None;
                while cursor < bytes.len() {
                    if bytes.get(cursor) == Some(&b'$') && !is_escaped(bytes, cursor) {
                        if bytes.get(cursor + 1) == Some(&b'$') {
                            cursor += 2;
                            continue;
                        }
                        closing = Some(cursor);
                        break;
                    }
                    cursor += 1;
                }
                match closing {
                    Some(close) => (at + 1, close, close + 1),
                    None => {
                        at += 1;
                        continue;
                    }
                }
            } else if bytes.get(at) == Some(&b'\\')
                && bytes.get(at + 1) == Some(&b'(')
                && !is_escaped(bytes, at)
            {
                let mut cursor = at + 2;
                let mut closing = None;
                while cursor + 1 < bytes.len() {
                    if bytes.get(cursor) == Some(&b'\\')
                        && bytes.get(cursor + 1) == Some(&b')')
                    {
                        closing = Some(cursor);
                        break;
                    }
                    cursor += 1;
                }
                match closing {
                    Some(close) => (at + 2, close, close + 2),
                    None => {
                        at += 1;
                        continue;
                    }
                }
            } else {
                at += char_len(line, at);
                continue;
            };
            let formula_source = line
                .get(inner_start..inner_end)
                .map(str::trim)
                .unwrap_or("");
            if !formula_source.is_empty() {
                if let Some(formula) =
                    cache.render(formula_source, FormulaStyle::Inline, font_px, color)
                {
                    blocks.push(MathBlock {
                        source: line_start + at..line_start + close_end,
                        first_line: line_index,
                        last_line: line_index,
                        rows: 1,
                        placement: MathPlacement::Inline,
                        formula: formula.clone(),
                    });
                    at = close_end;
                    continue;
                }
            }
            at = close_end.max(at + 1);
        }
        line_start = line_end + 1;
        line_index += 1;
    }
    blocks
}

fn is_escaped(bytes: &[u8], at: usize) -> bool {
    let mut backslashes = 0usize;
    let mut cursor = at;
    while cursor > 0 && bytes.get(cursor - 1) == Some(&b'\\') {
        backslashes += 1;
        cursor -= 1;
    }
    backslashes % 2 == 1
}

fn char_len(text: &str, at: usize) -> usize {
    text.get(at..)
        .and_then(|rest| rest.chars().next())
        .map_or(1, char::len_utf8)
}

fn single_line_math(trimmed: &str) -> Option<&str> {
    let inner = if let Some(inner) = trimmed.strip_prefix("$$").and_then(|rest| rest.strip_suffix("$$")) {
        if inner.contains("$$") {
            return None;
        }
        inner
    } else if let Some(inner) = trimmed
        .strip_prefix("\\[")
        .and_then(|rest| rest.strip_suffix("\\]"))
    {
        if inner.contains("\\]") {
            return None;
        }
        inner
    } else {
        return None;
    };
    if inner.trim().is_empty() {
        return None;
    }
    Some(inner.trim())
}

#[cfg(test)]
mod tests {
    use super::*;

    const INK: Color = Color {
        r: 24,
        g: 24,
        b: 24,
        a: 255,
    };

    #[test]
    fn display_math_blocks_cover_single_and_multi_line_formulas() {
        let mut cache = MathCache::new();
        let text = "before\n$$E = mc^2$$\n$$\nx^2 + y^2 = z^2\n$$\n$$\n\\frac{\n$$\nafter";
        let blocks = math_blocks_from_document(text, 20, 10, INK, &mut cache);
        assert_eq!(blocks.len(), 2);
        // The canonical `\[...\]` delimiters mount the same display blocks,
        // while a mismatched delimiter pair stays plain text.
        let bracket = "before\n\\[\nx^2 + y^2 = z^2\n\\]\n\\[E = mc^2\\]\nafter";
        let bracket_blocks = math_blocks_from_document(bracket, 20, 10, INK, &mut cache);

        assert_eq!(bracket_blocks.len(), 2);
        assert_eq!(bracket_blocks[0].first_line, 1);
        assert_eq!(bracket_blocks[0].last_line, 3);
        assert_eq!(bracket_blocks[1].first_line, 4);
        assert_eq!(bracket_blocks[1].last_line, 4);
        let mismatched = "before\n\\[\nx^2\n$$\nafter";
        assert!(math_blocks_from_document(mismatched, 20, 10, INK, &mut cache).is_empty());
        let first = blocks.first().expect("single line block");
        assert_eq!((first.first_line, first.last_line), (1, 1));
        assert_eq!(text.get(first.source.clone()), Some("$$E = mc^2$$"));
        assert!(first.rows >= 1);
        let second = blocks.get(1).expect("multi line block");
        assert_eq!((second.first_line, second.last_line), (2, 4));
        assert_eq!(
            text.get(second.source.clone()),
            Some("$$\nx^2 + y^2 = z^2\n$$")
        );
        // The unparsable `\frac{` block at lines 5..7 stays plain text.
        assert!(blocks.iter().all(|block| block.first_line != 5));
        assert_eq!(cache.len(), 2);
    }

    #[test]
    fn display_formula_rasterizes_to_ink_and_rejects_bad_latex() {
        let mut cache = MathCache::new();
        let formula = cache
            .render("E = mc^2", FormulaStyle::Display, 24, INK)
            .expect("formula");
        assert!(formula.width > 0 && formula.height > 0);
        assert_eq!(
            formula.pixels.len(),
            formula.width as usize * formula.height as usize * 4
        );
        assert!(formula.pixels.chunks_exact(4).any(|pixel| pixel[3] > 0));
        assert!(formula.baseline <= formula.height);

        assert!(cache
            .render("\\frac{", FormulaStyle::Inline, 24, INK)
            .is_none());
        assert_eq!(cache.len(), 1);
        assert_eq!(cache.misses(), 2);
    }

    #[test]
    fn inline_math_finds_single_line_formulas_and_skips_display_and_escapes() {
        let mut cache = MathCache::new();
        let text = "a $x^2$ b \\(y\\) c $\\frac{1}{2}$ and \\$5 and $$E$$\nnext $z$ and $$E$$ and $w$";
        let blocks = inline_math_blocks_from_document(text, 8, INK, &mut cache);
        assert_eq!(blocks.len(), 5);
        let first = blocks.first().expect("first inline");
        assert_eq!(text.get(first.source.clone()), Some("$x^2$"));
        assert_eq!(first.placement, MathPlacement::Inline);
        let second = blocks.get(1).expect("second inline");
        assert_eq!(text.get(second.source.clone()), Some("\\(y\\)"));
        let third = blocks.get(2).expect("third inline");
        assert_eq!(text.get(third.source.clone()), Some("$\\frac{1}{2}$"));
        let fourth = blocks.get(3).expect("fourth inline");
        assert_eq!(text.get(fourth.source.clone()), Some("$z$"));
        assert_eq!(fourth.first_line, 1);
        let fifth = blocks.get(4).expect("fifth inline");
        assert_eq!(text.get(fifth.source.clone()), Some("$w$"));
        assert_eq!(fifth.first_line, 1);

        // Invalid LaTeX and unclosed delimiters stay plain text.
        let bad = inline_math_blocks_from_document("a $\\frac{$ b", 8, INK, &mut cache);
        assert!(bad.is_empty());
        let unclosed = inline_math_blocks_from_document("a $x^2 and \\(y", 8, INK, &mut cache);
        assert!(unclosed.is_empty());
        let empty = inline_math_blocks_from_document("a $ $ b", 8, INK, &mut cache);
        assert!(empty.is_empty());
    }

    #[test]
    fn cache_hits_and_evicts_the_least_recently_used_formula() {
        let mut cache = MathCache::with_limit(2);
        assert!(cache
            .render("x", FormulaStyle::Inline, 16, INK)
            .is_some());
        assert!(cache
            .render("y", FormulaStyle::Inline, 16, INK)
            .is_some());
        assert!(cache
            .render("x", FormulaStyle::Inline, 16, INK)
            .is_some());
        assert_eq!(cache.hits(), 1);
        assert_eq!(cache.misses(), 2);

        // `y` is now the least recently used, so `z` evicts it.
        assert!(cache
            .render("z", FormulaStyle::Inline, 16, INK)
            .is_some());
        assert_eq!(cache.len(), 2);
        assert!(cache
            .render("x", FormulaStyle::Inline, 16, INK)
            .is_some());
        assert_eq!(cache.hits(), 2);
        cache.trim_memory();
        assert!(cache.is_empty());
    }
}
