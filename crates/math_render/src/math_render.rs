//! Crate for rendering LaTeX math strings to SVG strings.
//!
//! The entrypoint to this crate is [`render_to_svg`]. It mirrors the shape of
//! [`mermaid_render`](../../mermaid_render), the fork's other "embedded
//! technical content" renderer, so both feed the same `usvg`/`resvg`
//! rasterization path in `gpui`.
//!
//! Rendering goes through [RaTeX](https://github.com/erweixin/RaTeX), a
//! KaTeX-compatible math engine written in Rust: `ratex-parser` parses the
//! LaTeX, `ratex-layout` lays it out into a display list, and `ratex-svg`
//! exports that list to SVG.
//!
//! Two properties of the emitted SVG matter to callers:
//!
//! 1. Glyphs are emitted as `<path>` outlines rather than `<text>` elements
//!    (via [`ratex_svg::SvgOptions::embed_glyphs`] plus the `embed-fonts`
//!    feature). `usvg` therefore needs no font database to rasterize the
//!    result, and output does not shift with the user's installed fonts.
//! 2. The returned [`RenderedMath`] carries `width_em`, `height_em` and
//!    `depth_em` alongside the SVG, so a caller can size and place the element
//!    without rasterizing first. Inline math has to sit on the surrounding
//!    text's baseline, and an SVG alone cannot say where within its box that
//!    baseline falls; callers offset by `depth_em` to align it.
//! 3. Glyph outlines are stroked as well as filled, by [`GLYPH_WEIGHT_EM`], to
//!    make up the weight a coverage-only rasterizer loses against a browser's
//!    gamma-corrected text blending.
//!
//! Keeping the engine behind this crate boundary is deliberate: `math_render`
//! is the only place that names RaTeX, so swapping engines does not reach into
//! the editor.

use std::borrow::Cow;
use std::sync::Arc;

use ab_glyph::{Font as _, FontRef, OutlineCurve};
use anyhow::{Context as _, Result};
use gpui::{
    App, Bounds, Element, ElementId, FillOptions, FillRule, FontStyle, FontWeight, GlobalElementId,
    GlyphId, Hsla, InspectorElementId, LayoutId, LineCap, LineJoin, Path, PathBuilder, PathStyle,
    Pixels, Point, Rgba, StrokeOptions, Window,
};
use ratex_layout::{LayoutOptions, layout, to_display_list};
use ratex_svg::{SvgOptions, render_to_svg as ratex_render_to_svg};
use ratex_types::color::Color as RatexColor;
use ratex_types::display_item::{DisplayItem, DisplayList};
use ratex_types::math_style::MathStyle as RatexMathStyle;
use ratex_types::path_command::PathCommand;

/// Whether a formula was written inline in a paragraph or as its own block.
///
/// This selects TeX's math style, which is not merely cosmetic: display style
/// sets limits above and below large operators and uses full-size fractions,
/// while text style tucks limits beside the operator and shrinks fractions so
/// the formula fits within a line of prose.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum MathStyle {
    /// `$...$` — sized to sit within a line of prose.
    #[default]
    Inline,
    /// `$$...$$` — sized to stand alone on its own lines.
    Display,
}

impl From<MathStyle> for RatexMathStyle {
    fn from(style: MathStyle) -> Self {
        match style {
            MathStyle::Inline => RatexMathStyle::Text,
            MathStyle::Display => RatexMathStyle::Display,
        }
    }
}

/// Theme and sizing inputs for a single formula.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct MathTheme {
    /// Color of the rendered glyphs, normally the editor's foreground color.
    ///
    /// A caller that paints the result through an alpha mask (as `gpui`'s
    /// `svg()` element does) never sees this, because the mask keeps only
    /// coverage.
    pub text_color: Hsla,
    /// Em size in SVG user units — the coordinate scale the document is laid
    /// out in. The outlines are vectors, so the value does not bound the
    /// quality of any later rasterization; it only sets the precision of the
    /// emitted coordinates, and the scale [`GLYPH_WEIGHT_EM`] is measured in.
    pub font_size: f32,
}

impl Default for MathTheme {
    fn default() -> Self {
        Self {
            text_color: gpui::black(),
            font_size: 40.0,
        }
    }
}

/// A rendered formula, plus the metrics needed to place it.
#[derive(Debug, Clone, PartialEq)]
pub struct RenderedMath {
    /// A standalone SVG document with glyphs as `<path>` outlines.
    pub svg: String,
    /// Width of the formula, in em. Callers size the element with this rather
    /// than rasterizing first to read the image's aspect ratio.
    pub width_em: f32,
    /// Distance from the baseline to the top of the formula, in em.
    pub height_em: f32,
    /// Distance from the baseline to the bottom of the formula, in em.
    ///
    /// Zero for a formula that sits entirely on the baseline (`E = mc^2`);
    /// positive when something descends below it (`\frac{a}{b}`).
    pub depth_em: f32,
}

impl RenderedMath {
    /// The fraction of the image's total height that sits below the baseline.
    ///
    /// Callers position inline math by shifting it down by this fraction of
    /// the image height, which puts the formula's baseline on the text's.
    pub fn baseline_fraction(&self) -> f32 {
        let total = self.height_em + self.depth_em;
        if total > 0.0 {
            self.depth_em / total
        } else {
            0.0
        }
    }
}

/// Sentinel color passed into RaTeX layout to distinguish the formula's
/// default foreground color from an explicit `\color{black}{...}`.
///
/// `ratex_types::color::Color::parse` always produces channels in `[0.0, 1.0]`,
/// so negative channels can never collide with an explicit user color.
const DEFAULT_COLOR_SENTINEL: RatexColor = RatexColor::new(-1.0, -1.0, -1.0, -1.0);

/// Reference em size used to build cached vector paths once; [`MathElement`]
/// scales them to the requested draw size at paint time.
const PATH_REFERENCE_EM: f32 = 64.0;

/// Sides at or below this thickness (in em) are treated as hairline rules or
/// borders and clamped to at least 1 logical pixel when painted.
const HAIRLINE_THRESHOLD_EM: f32 = 0.08;

/// Error returned when `ratex_parser::parse` rejects LaTeX syntax.
///
/// Callers use [`is_parse_error`] to avoid running a redundant SVG fallback on
/// syntax errors that would fail the parser the exact same way.
#[derive(Debug, Clone)]
pub struct MathParseError(pub String);

impl std::fmt::Display for MathParseError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for MathParseError {}

/// Returns `true` when `error` originated from LaTeX syntax parsing.
pub fn is_parse_error(error: &anyhow::Error) -> bool {
    error.downcast_ref::<MathParseError>().is_some()
}

/// One glyph in a compiled formula, in em units.
#[derive(Clone, Debug)]
pub struct CachedGlyph {
    pub font_id: gpui::FontId,
    pub glyph_id: GlyphId,
    pub x_em: f32,
    pub y_em: f32,
    pub scale: f32,
    pub color: Option<Hsla>,
    pub is_emoji: bool,
}

/// One rectangular paint item in a compiled formula, in em units.
#[derive(Clone, Copy, Debug)]
pub struct CachedQuad {
    pub x_em: f32,
    pub y_em: f32,
    pub w_em: f32,
    pub h_em: f32,
    pub min_width_px: f32,
    pub min_height_px: f32,
    pub color: Option<Hsla>,
}

impl CachedQuad {
    pub fn width_px(&self, font_size: f32) -> f32 {
        (self.w_em * font_size).max(self.min_width_px)
    }

    pub fn height_px(&self, font_size: f32) -> f32 {
        (self.h_em * font_size).max(self.min_height_px)
    }
}

/// One pre-built GPUI path in a compiled formula, built at
/// [`PreparedMath::built_at_font_size`].
#[derive(Clone, Debug)]
pub struct CachedPath {
    pub path: Path,
    pub color: Option<Hsla>,
}

/// One paint item in a compiled formula, stored in exact painter's order.
#[derive(Clone, Debug)]
pub enum PreparedItem {
    Glyph(CachedGlyph),
    Quad(CachedQuad),
    Path(CachedPath),
}

/// A formula compiled once into size- and color-independent GPUI paint items.
///
/// Geometry stays in em units, default-colored items store `None` so they take
/// the caller's live `text_color`, and vector paths are built once at
/// [`PATH_REFERENCE_EM`] and transformed to the requested size at paint time.
#[derive(Clone, Debug)]
pub struct PreparedMath {
    pub items: Vec<PreparedItem>,
    pub width_em: f32,
    /// Distance from the baseline to the top, in em.
    pub height_em: f32,
    /// Distance from the baseline to the bottom, in em.
    pub depth_em: f32,
    pub built_at_font_size: f32,
}

impl PreparedMath {
    /// Compiles `source` once into size- and color-independent GPUI paint items.
    pub fn compile(
        source: &str,
        style: MathStyle,
        text_system: &gpui::TextSystem,
    ) -> Result<Self> {
        let nodes = ratex_parser::parse(source)
            .map_err(|error| anyhow::Error::new(MathParseError(error.message)))
            .context("parsing LaTeX math")?;
        let options = LayoutOptions {
            style: style.into(),
            color: DEFAULT_COLOR_SENTINEL,
            ..Default::default()
        };
        let display_list = to_display_list(&layout(&nodes, &options));
        Self::from_display_list(&display_list, text_system)
    }

    /// Compiles `source` using [`Self::compile`] after validating `theme.font_size`.
    pub fn prepare(
        source: &str,
        style: MathStyle,
        theme: &MathTheme,
        text_system: &gpui::TextSystem,
    ) -> Result<Self> {
        if !theme.font_size.is_finite() || theme.font_size <= 0.0 {
            anyhow::bail!("math font size must be positive and finite");
        }
        Self::compile(source, style, text_system)
    }

    fn from_display_list(
        display_list: &DisplayList,
        text_system: &gpui::TextSystem,
    ) -> Result<Self> {
        let needed_fonts = display_list
            .items
            .iter()
            .filter_map(|item| match item {
                DisplayItem::GlyphPath { font, .. } => Some(
                    ratex_font::FontId::parse(font)
                        .unwrap_or(ratex_font::FontId::MainRegular),
                ),
                _ => None,
            })
            .collect::<Vec<_>>();
        ensure_katex_fonts(text_system, &needed_fonts)?;

        let mut items = Vec::with_capacity(display_list.items.len());

        for item in &display_list.items {
            match item {
                DisplayItem::GlyphPath {
                    x,
                    y,
                    scale,
                    font,
                    char_code,
                    color,
                } => {
                    let ratex_font_id = ratex_font::FontId::parse(font)
                        .unwrap_or(ratex_font::FontId::MainRegular);
                    let glyph_char = ratex_font::katex_ttf_glyph_char(ratex_font_id, *char_code);
                    let cached_color = optional_item_color(*color);

                    if matches!(
                        ratex_font_id,
                        ratex_font::FontId::CjkRegular
                            | ratex_font::FontId::CjkFallback
                            | ratex_font::FontId::EmojiFallback
                    ) {
                        if let Some((font_id, glyph_id, is_emoji)) =
                            text_system.resolve_fallback_glyph(&gpui::Font::default(), glyph_char)
                        {
                            items.push(PreparedItem::Glyph(CachedGlyph {
                                font_id,
                                glyph_id,
                                x_em: *x as f32,
                                y_em: *y as f32,
                                scale: *scale as f32,
                                color: cached_color,
                                is_emoji,
                            }));
                        }
                        continue;
                    }

                    let resolved_glyph = katex_gpui_face(ratex_font_id).and_then(
                        |(family, weight, font_style)| {
                            let gpui_font = gpui::Font {
                                family: family.into(),
                                weight,
                                style: font_style,
                                ..Default::default()
                            };
                            let font_id = text_system.resolve_font_exact(&gpui_font)?;
                            let glyph_id = text_system
                                .glyph_for_char(font_id, glyph_char)
                                .filter(|glyph_id| glyph_id.0 != 0)?;
                            Some((font_id, glyph_id))
                        },
                    );
                    if let Some((font_id, glyph_id)) = resolved_glyph {
                        items.push(PreparedItem::Glyph(CachedGlyph {
                            font_id,
                            glyph_id,
                            x_em: *x as f32,
                            y_em: *y as f32,
                            scale: *scale as f32,
                            color: cached_color,
                            is_emoji: false,
                        }));
                    } else if let Some(path) = glyph_outline_path(
                        ratex_font_id,
                        glyph_char,
                        *x,
                        *y,
                        *scale,
                        PATH_REFERENCE_EM,
                    )? {
                        items.push(PreparedItem::Path(CachedPath {
                            path,
                            color: cached_color,
                        }));
                    } else if let Some((font_id, glyph_id, is_emoji)) =
                        text_system.resolve_fallback_glyph(&gpui::Font::default(), glyph_char)
                    {
                        items.push(PreparedItem::Glyph(CachedGlyph {
                            font_id,
                            glyph_id,
                            x_em: *x as f32,
                            y_em: *y as f32,
                            scale: *scale as f32,
                            color: cached_color,
                            is_emoji,
                        }));
                    }
                }
                DisplayItem::Line {
                    x,
                    y,
                    width,
                    thickness,
                    color,
                    dashed,
                } => {
                    push_line_items(&mut items, *x, *y, *width, *thickness, *dashed, *color);
                }
                DisplayItem::Rect {
                    x,
                    y,
                    width,
                    height,
                    color,
                } => {
                    let w_em = *width as f32;
                    let h_em = *height as f32;
                    let min_width_px = if w_em > 0.0 && w_em <= HAIRLINE_THRESHOLD_EM {
                        1.0
                    } else {
                        0.0
                    };
                    let min_height_px = if h_em > 0.0 && h_em <= HAIRLINE_THRESHOLD_EM {
                        1.0
                    } else {
                        0.0
                    };
                    items.push(PreparedItem::Quad(CachedQuad {
                        x_em: *x as f32,
                        y_em: *y as f32,
                        w_em,
                        h_em,
                        min_width_px,
                        min_height_px,
                        color: optional_item_color(*color),
                    }));
                }
                DisplayItem::Path {
                    x,
                    y,
                    commands,
                    fill,
                    color,
                } => {
                    if let Some(path) =
                        build_path_item(*x, *y, commands, *fill, PATH_REFERENCE_EM)?
                    {
                        items.push(PreparedItem::Path(CachedPath {
                            path,
                            color: optional_item_color(*color),
                        }));
                    }
                }
            }
        }

        Ok(Self {
            items,
            width_em: display_list.width as f32,
            height_em: display_list.height as f32,
            depth_em: display_list.depth as f32,
            built_at_font_size: PATH_REFERENCE_EM,
        })
    }

    pub fn glyphs(&self) -> impl Iterator<Item = &CachedGlyph> {
        self.items.iter().filter_map(|item| match item {
            PreparedItem::Glyph(glyph) => Some(glyph),
            _ => None,
        })
    }

    pub fn quads(&self) -> impl Iterator<Item = &CachedQuad> {
        self.items.iter().filter_map(|item| match item {
            PreparedItem::Quad(quad) => Some(quad),
            _ => None,
        })
    }

    pub fn paths(&self) -> impl Iterator<Item = &CachedPath> {
        self.items.iter().filter_map(|item| match item {
            PreparedItem::Path(path) => Some(path),
            _ => None,
        })
    }

    pub fn total_height_em(&self) -> f32 {
        self.height_em + self.depth_em
    }

    /// Distance from the top of the formula to its baseline, in pixels.
    pub fn baseline_offset(&self, font_size: f32) -> Pixels {
        gpui::px(self.height_em * font_size)
    }
}

/// Paints a [`PreparedMath`] directly through GPUI's glyph, quad, and path primitives.
#[derive(Clone)]
pub struct MathElement {
    prepared: Arc<PreparedMath>,
    font_size: f32,
    text_color: Hsla,
}

impl MathElement {
    pub fn new(prepared: Arc<PreparedMath>, font_size: f32, text_color: Hsla) -> Self {
        Self {
            prepared,
            font_size,
            text_color,
        }
    }
}

impl Element for MathElement {
    type RequestLayoutState = ();
    type PrepaintState = ();

    fn id(&self) -> Option<ElementId> {
        None
    }

    fn source_location(&self) -> Option<&'static core::panic::Location<'static>> {
        None
    }

    fn request_layout(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        window: &mut Window,
        cx: &mut App,
    ) -> (LayoutId, ()) {
        let mut style = gpui::Style::default();
        style.size.width = gpui::px((self.prepared.width_em * self.font_size).max(0.0)).into();
        style.size.height = gpui::px((self.prepared.total_height_em() * self.font_size).max(0.0)).into();
        (window.request_layout(style, [], cx), ())
    }

    fn prepaint(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        _bounds: Bounds<Pixels>,
        _request_layout: &mut (),
        _window: &mut Window,
        _cx: &mut App,
    ) {
    }

    fn paint(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        _request_layout: &mut (),
        _prepaint: &mut (),
        window: &mut Window,
        _cx: &mut App,
    ) {
        let origin = bounds.origin;
        let font_size = self.font_size;
        let fallback_color = self.text_color;
        let path_scale = if self.prepared.built_at_font_size.is_finite()
            && self.prepared.built_at_font_size > 0.0
        {
            font_size / self.prepared.built_at_font_size
        } else {
            0.0
        };

        for item in &self.prepared.items {
            match item {
                PreparedItem::Quad(quad) => {
                    let raw_width = quad.w_em * font_size;
                    let raw_height = quad.h_em * font_size;
                    let width = quad.width_px(font_size);
                    let height = quad.height_px(font_size);
                    if !width.is_finite() || !height.is_finite() || width <= 0.0 || height <= 0.0 {
                        continue;
                    }
                    let left = origin.x + gpui::px(quad.x_em * font_size)
                        - gpui::px((width - raw_width) / 2.0);
                    let top = origin.y + gpui::px(quad.y_em * font_size)
                        - gpui::px((height - raw_height) / 2.0);
                    let quad_bounds = Bounds {
                        origin: Point::new(left, top),
                        size: gpui::size(gpui::px(width), gpui::px(height)),
                    };
                    let color = quad
                        .color
                        .map(|color| adjust_explicit_color_for_theme(color, fallback_color))
                        .unwrap_or(fallback_color);
                    window.paint_quad(gpui::fill(quad_bounds, color));
                }
                PreparedItem::Glyph(glyph) => {
                    let glyph_size = font_size * glyph.scale;
                    if !glyph_size.is_finite() || glyph_size <= 0.0 {
                        continue;
                    }
                    let glyph_origin = Point::new(
                        origin.x + gpui::px(glyph.x_em * font_size),
                        origin.y + gpui::px(glyph.y_em * font_size),
                    );
                    let result = if glyph.is_emoji {
                        window.paint_emoji(
                            glyph_origin,
                            glyph.font_id,
                            glyph.glyph_id,
                            gpui::px(glyph_size),
                        )
                    } else {
                        let color = glyph
                            .color
                            .map(|color| adjust_explicit_color_for_theme(color, fallback_color))
                            .unwrap_or(fallback_color);
                        window.paint_glyph(
                            glyph_origin,
                            glyph.font_id,
                            glyph.glyph_id,
                            gpui::px(glyph_size),
                            color,
                        )
                    };
                    if let Err(error) = result {
                        log::debug!("math_render: glyph paint failed: {error:#}");
                    }
                }
                PreparedItem::Path(cached_path) => {
                    if cached_path.path.is_empty() || path_scale <= 0.0 {
                        continue;
                    }
                    let path = cached_path.path.transformed(path_scale, origin);
                    let color = cached_path
                        .color
                        .map(|color| adjust_explicit_color_for_theme(color, fallback_color))
                        .unwrap_or(fallback_color);
                    window.paint_path(path, color);
                }
            }
        }
    }
}

fn ensure_katex_fonts(
    text_system: &gpui::TextSystem,
    needed_fonts: &[ratex_font::FontId],
) -> Result<()> {
    let mut missing_files = Vec::new();
    for &font_id in needed_fonts {
        let Some((family, weight, style)) = katex_gpui_face(font_id) else {
            continue;
        };
        let descriptor = gpui::Font {
            family: family.into(),
            weight,
            style,
            ..Default::default()
        };
        if text_system.resolve_font_exact(&descriptor).is_none()
            && let Some(filename) = ratex_ttf_filename(font_id)
            && !missing_files.contains(&filename)
        {
            missing_files.push(filename);
        }
    }
    if missing_files.is_empty() {
        return Ok(());
    }
    let mut fonts = Vec::with_capacity(missing_files.len());
    for filename in missing_files {
        let bytes = ratex_katex_fonts::ttf_bytes(filename)
            .with_context(|| format!("embedded KaTeX font {filename} is missing"))?;
        fonts.push(Cow::Owned(bytes.into_owned()));
    }
    text_system
        .add_fonts(fonts)
        .context("registering embedded KaTeX fonts")
}

fn katex_gpui_face(
    font_id: ratex_font::FontId,
) -> Option<(&'static str, FontWeight, FontStyle)> {
    use FontStyle::{Italic, Normal};
    let normal = FontWeight::NORMAL;
    let bold = FontWeight::BOLD;
    match font_id {
        ratex_font::FontId::MainRegular => Some(("KaTeX_Main", normal, Normal)),
        ratex_font::FontId::MainBold => Some(("KaTeX_Main", bold, Normal)),
        ratex_font::FontId::MainItalic => Some(("KaTeX_Main", normal, Italic)),
        ratex_font::FontId::MainBoldItalic => Some(("KaTeX_Main", bold, Italic)),
        ratex_font::FontId::MathItalic => Some(("KaTeX_Math", normal, Italic)),
        ratex_font::FontId::MathBoldItalic => Some(("KaTeX_Math", bold, Italic)),
        ratex_font::FontId::AmsRegular => Some(("KaTeX_AMS", normal, Normal)),
        ratex_font::FontId::CaligraphicRegular => Some(("KaTeX_Caligraphic", normal, Normal)),
        ratex_font::FontId::FrakturRegular => Some(("KaTeX_Fraktur", normal, Normal)),
        ratex_font::FontId::FrakturBold => Some(("KaTeX_Fraktur", bold, Normal)),
        ratex_font::FontId::SansSerifRegular => Some(("KaTeX_SansSerif", normal, Normal)),
        ratex_font::FontId::SansSerifBold => Some(("KaTeX_SansSerif", bold, Normal)),
        ratex_font::FontId::SansSerifItalic => Some(("KaTeX_SansSerif", normal, Italic)),
        ratex_font::FontId::ScriptRegular => Some(("KaTeX_Script", normal, Normal)),
        ratex_font::FontId::TypewriterRegular => Some(("KaTeX_Typewriter", normal, Normal)),
        ratex_font::FontId::Size1Regular => Some(("KaTeX_Size1", normal, Normal)),
        ratex_font::FontId::Size2Regular => Some(("KaTeX_Size2", normal, Normal)),
        ratex_font::FontId::Size3Regular => Some(("KaTeX_Size3", normal, Normal)),
        ratex_font::FontId::Size4Regular => Some(("KaTeX_Size4", normal, Normal)),
        ratex_font::FontId::CjkRegular
        | ratex_font::FontId::CjkFallback
        | ratex_font::FontId::EmojiFallback => None,
    }
}

fn ratex_ttf_filename(font_id: ratex_font::FontId) -> Option<&'static str> {
    match font_id {
        ratex_font::FontId::AmsRegular => Some("KaTeX_AMS-Regular.ttf"),
        ratex_font::FontId::CaligraphicRegular => Some("KaTeX_Caligraphic-Regular.ttf"),
        ratex_font::FontId::FrakturRegular => Some("KaTeX_Fraktur-Regular.ttf"),
        ratex_font::FontId::FrakturBold => Some("KaTeX_Fraktur-Bold.ttf"),
        ratex_font::FontId::MainBold => Some("KaTeX_Main-Bold.ttf"),
        ratex_font::FontId::MainBoldItalic => Some("KaTeX_Main-BoldItalic.ttf"),
        ratex_font::FontId::MainItalic => Some("KaTeX_Main-Italic.ttf"),
        ratex_font::FontId::MainRegular => Some("KaTeX_Main-Regular.ttf"),
        ratex_font::FontId::MathBoldItalic => Some("KaTeX_Math-BoldItalic.ttf"),
        ratex_font::FontId::MathItalic => Some("KaTeX_Math-Italic.ttf"),
        ratex_font::FontId::SansSerifBold => Some("KaTeX_SansSerif-Bold.ttf"),
        ratex_font::FontId::SansSerifItalic => Some("KaTeX_SansSerif-Italic.ttf"),
        ratex_font::FontId::SansSerifRegular => Some("KaTeX_SansSerif-Regular.ttf"),
        ratex_font::FontId::ScriptRegular => Some("KaTeX_Script-Regular.ttf"),
        ratex_font::FontId::Size1Regular => Some("KaTeX_Size1-Regular.ttf"),
        ratex_font::FontId::Size2Regular => Some("KaTeX_Size2-Regular.ttf"),
        ratex_font::FontId::Size3Regular => Some("KaTeX_Size3-Regular.ttf"),
        ratex_font::FontId::Size4Regular => Some("KaTeX_Size4-Regular.ttf"),
        ratex_font::FontId::TypewriterRegular => Some("KaTeX_Typewriter-Regular.ttf"),
        ratex_font::FontId::CjkRegular
        | ratex_font::FontId::CjkFallback
        | ratex_font::FontId::EmojiFallback => None,
    }
}

fn optional_item_color(color: RatexColor) -> Option<Hsla> {
    if color == DEFAULT_COLOR_SENTINEL {
        None
    } else {
        Some(Hsla::from(Rgba {
            r: color.r,
            g: color.g,
            b: color.b,
            a: color.a,
        }))
    }
}

fn linearize_srgb(channel: f32) -> f32 {
    if channel <= 0.03928 {
        channel / 12.92
    } else {
        ((channel + 0.055) / 1.055).powf(2.4)
    }
}

fn relative_luminance(color: Hsla) -> f32 {
    let rgba = Rgba::from(color);
    0.2126 * linearize_srgb(rgba.r)
        + 0.7152 * linearize_srgb(rgba.g)
        + 0.0722 * linearize_srgb(rgba.b)
}

fn wcag_contrast(a: f32, b: f32) -> f32 {
    (a.max(b) + 0.05) / (a.min(b) + 0.05)
}

/// Ensures explicit dark LaTeX colors (such as `\color{blue}{y}`) remain
/// legible against a dark editor surface without altering light themes or
/// already-legible colors.
fn adjust_explicit_color_for_theme(color: Hsla, fallback_color: Hsla) -> Hsla {
    const DARK_SURFACE_HEX: u32 = 0x1E1E1E;
    const MIN_CONTRAST: f32 = 4.5;
    const MAX_LIGHTNESS: f32 = 0.78;

    if fallback_color.l <= 0.65 || color.a <= 0.0 {
        return color;
    }
    let lum = relative_luminance(color);
    if lum >= 0.22 {
        return color;
    }
    let dark_surface_lum = relative_luminance(Hsla::from(gpui::rgb(DARK_SURFACE_HEX)));
    if wcag_contrast(lum, dark_surface_lum) >= MIN_CONTRAST {
        return color;
    }
    let mut adjusted = color;
    while adjusted.l < MAX_LIGHTNESS {
        adjusted.l = (adjusted.l + 0.02).min(MAX_LIGHTNESS);
        if wcag_contrast(relative_luminance(adjusted), dark_surface_lum) >= MIN_CONTRAST {
            break;
        }
    }
    adjusted
}

fn push_line_items(
    items: &mut Vec<PreparedItem>,
    x: f64,
    y: f64,
    width: f64,
    thickness: f64,
    dashed: bool,
    color: RatexColor,
) {
    if width <= 0.0 || thickness <= 0.0 {
        return;
    }
    let x = x as f32;
    let y = y as f32;
    let width = width as f32;
    let thickness = thickness as f32;
    let top = y - thickness / 2.0;
    let cached_color = optional_item_color(color);
    if !dashed {
        items.push(PreparedItem::Quad(CachedQuad {
            x_em: x,
            y_em: top,
            w_em: width,
            h_em: thickness,
            min_width_px: 0.0,
            min_height_px: 1.0,
            color: cached_color,
        }));
        return;
    }
    let dash = thickness * 3.0;
    if !dash.is_finite() || dash <= 0.0 {
        return;
    }
    let period = dash * 2.0;
    let mut offset = 0.0f32;
    let mut count = 0usize;
    while offset < width && count < 10_000 {
        let dash_width = (width - offset).min(dash);
        if dash_width > 0.0 {
            items.push(PreparedItem::Quad(CachedQuad {
                x_em: x + offset,
                y_em: top,
                w_em: dash_width,
                h_em: thickness,
                min_width_px: 0.0,
                min_height_px: 1.0,
                color: cached_color,
            }));
        }
        offset += period;
        count += 1;
    }
}

fn build_path_item(
    x: f64,
    y: f64,
    commands: &[PathCommand],
    fill: bool,
    font_size: f32,
) -> Result<Option<Path>> {
    if commands.is_empty() {
        return Ok(None);
    }
    let mut builder = if fill {
        PathBuilder::fill().with_style(PathStyle::Fill(FillOptions {
            fill_rule: FillRule::NonZero,
        }))
    } else {
        PathBuilder::default().with_style(PathStyle::Stroke(StrokeOptions {
            line_width: STROKE_WIDTH_EM * font_size,
            line_cap: LineCap::Round,
            line_join: LineJoin::Round,
            ..Default::default()
        }))
    };
    let em = font_size as f64;
    let map = |px_x: f64, px_y: f64| {
        gpui::point(
            gpui::px(((x + px_x) * em) as f32),
            gpui::px(((y + px_y) * em) as f32),
        )
    };
    for command in commands {
        match *command {
            PathCommand::MoveTo { x: cx, y: cy } => builder.move_to(map(cx, cy)),
            PathCommand::LineTo { x: cx, y: cy } => builder.line_to(map(cx, cy)),
            PathCommand::QuadTo { x1, y1, x, y } => {
                builder.curve_to(map(x, y), map(x1, y1));
            }
            PathCommand::CubicTo {
                x1,
                y1,
                x2,
                y2,
                x,
                y,
            } => {
                builder.cubic_bezier_to(map(x, y), map(x1, y1), map(x2, y2));
            }
            PathCommand::Close => builder.close(),
        }
    }
    let path = builder.build().context("building RaTeX path")?;
    if path.is_empty() {
        Ok(None)
    } else {
        Ok(Some(path))
    }
}

/// RaTeX SVG's default stroke is 1.5 user units at a 40-unit em.
const STROKE_WIDTH_EM: f32 = 1.5 / 40.0;

fn glyph_outline_path(
    font_id: ratex_font::FontId,
    ch: char,
    x_em: f64,
    y_em: f64,
    glyph_scale: f64,
    font_size: f32,
) -> Result<Option<Path>> {
    let Some(filename) = ratex_ttf_filename(font_id) else {
        return Ok(None);
    };
    let Some(bytes) = ratex_katex_fonts::ttf_bytes(filename) else {
        return Ok(None);
    };
    let Ok(font) = FontRef::try_from_slice(bytes.as_ref()) else {
        return Ok(None);
    };
    let glyph_id = font.glyph_id(ch);
    if glyph_id.0 == 0 {
        return Ok(None);
    }
    let Some(curves) = ratex_font_loader::outline_cache::get_or_compute_outline(font_id, &font, glyph_id)
    else {
        return Ok(None);
    };
    let units_per_em = font.units_per_em().unwrap_or(1000.0);
    let em = font_size;
    let scale = glyph_scale as f32 * em / units_per_em;
    let origin_x = x_em as f32 * em;
    let origin_y = y_em as f32 * em;
    let map = |p: ab_glyph::Point| {
        gpui::point(
            gpui::px(origin_x + p.x * scale),
            gpui::px(origin_y - p.y * scale),
        )
    };
    let mut builder = PathBuilder::fill().with_style(PathStyle::Fill(FillOptions {
        fill_rule: FillRule::NonZero,
    }));
    let mut last_end: Option<(f32, f32)> = None;
    for curve in curves.iter() {
        let (start, end) = match *curve {
            OutlineCurve::Line(p0, p1) => ((p0.x, p0.y), (p1.x, p1.y)),
            OutlineCurve::Quad(p0, _, p2) => ((p0.x, p0.y), (p2.x, p2.y)),
            OutlineCurve::Cubic(p0, _, _, p3) => ((p0.x, p0.y), (p3.x, p3.y)),
        };
        let start_x = origin_x + start.0 * scale;
        let start_y = origin_y - start.1 * scale;
        let need_move = match last_end {
            None => true,
            Some((last_x, last_y)) => {
                (last_x - start_x).abs() > 0.01 || (last_y - start_y).abs() > 0.01
            }
        };
        if need_move {
            if last_end.is_some() {
                builder.close();
            }
            builder.move_to(gpui::point(gpui::px(start_x), gpui::px(start_y)));
        }
        match *curve {
            OutlineCurve::Line(_, p1) => builder.line_to(map(p1)),
            OutlineCurve::Quad(_, p1, p2) => builder.curve_to(map(p2), map(p1)),
            OutlineCurve::Cubic(_, p1, p2, p3) => builder.cubic_bezier_to(map(p3), map(p1), map(p2)),
        }
        last_end = Some((origin_x + end.0 * scale, origin_y - end.1 * scale));
    }
    if last_end.is_none() {
        return Ok(None);
    }
    builder.close();
    builder
        .build()
        .map(Some)
        .context("building math glyph outline")
}

/// Renders a LaTeX math string to SVG.
///
/// `source` is the formula body *without* its `$` delimiters. Errors are
/// returned rather than panicking, because callers re-render on every
/// keystroke and a half-typed formula is the common case, not the exception.
pub fn render_to_svg(source: &str, style: MathStyle, theme: &MathTheme) -> Result<RenderedMath> {
    render_weighted(source, style, theme, GLYPH_WEIGHT_EM)
}

/// [`render_to_svg`] with the outline thickening left open, so a test can
/// measure what the compensation is worth against the raw engine output.
fn render_weighted(
    source: &str,
    style: MathStyle,
    theme: &MathTheme,
    weight_em: f64,
) -> Result<RenderedMath> {
    let nodes = ratex_parser::parse(source)
        .map_err(|error| anyhow::anyhow!("{}", error.message))
        .context("parsing LaTeX math")?;

    let options = LayoutOptions {
        style: style.into(),
        color: hsla_to_ratex_color(theme.text_color),
        ..Default::default()
    };

    let display_list = to_display_list(&layout(&nodes, &options));

    let svg = ratex_render_to_svg(
        &display_list,
        &SvgOptions {
            font_size: theme.font_size as f64,
            // Padding would be baked into the raster and offset the baseline;
            // callers add spacing with layout instead.
            padding: 0.0,
            embed_glyphs: true,
            ..Default::default()
        },
    );

    Ok(RenderedMath {
        svg: thicken_outlines(&svg, weight_em * theme.font_size as f64),
        width_em: display_list.width as f32,
        height_em: display_list.height as f32,
        depth_em: display_list.depth as f32,
    })
}

/// Extra outline width, as a fraction of an em, added to every glyph.
///
/// `resvg` antialiases by coverage alone, while a browser's text rasterizer
/// blends in a gamma-corrected space that darkens partial coverage. Rendering
/// the same formula both ways at the same size and measuring ink per unit
/// area puts KaTeX-in-Chrome 19% heavier than the plain coverage raster, which
/// is why formulas read as washed out beside the prose around them. Stroking
/// each outline by this much restores the missing weight (measured at +20%);
/// `outline_thickening_restores_browser_glyph_weight` pins the ratio.
const GLYPH_WEIGHT_EM: f64 = 0.012;

/// Strokes every filled glyph outline in its own fill colour, widening it by
/// `stroke_width` user units.
///
/// Each outline carries its colour in its own `fill`, so the stroke is taken
/// from the element rather than re-derived from the theme — the two must match
/// exactly or the stroke shows up as a halo.
fn thicken_outlines(svg: &str, stroke_width: f64) -> String {
    if stroke_width <= 0.0 {
        return svg.to_string();
    }
    const STROKE_NONE: &str = r#"stroke="none""#;
    let mut out = String::with_capacity(svg.len() + svg.len() / 4);
    let mut rest = svg;
    while let Some(element_start) = rest.find("<path ") {
        let after_tag = element_start + "<path ".len();
        let element_end = rest[after_tag..]
            .find('>')
            .map_or(rest.len(), |offset| after_tag + offset);
        let element = &rest[after_tag..element_end];

        match fill_paint(element).filter(|_| element.contains(STROKE_NONE)) {
            Some(paint) => {
                out.push_str(&rest[..after_tag]);
                out.push_str(&element.replace(
                    STROKE_NONE,
                    &format!(
                        r#"stroke="{paint}" stroke-width="{stroke_width}" stroke-linejoin="round""#
                    ),
                ));
            }
            None => out.push_str(&rest[..element_end]),
        }
        rest = &rest[element_end..];
    }
    out.push_str(rest);
    out
}

/// The value of an element's `fill` attribute, unless it paints nothing.
fn fill_paint(element: &str) -> Option<&str> {
    let after = element.split_once(r#"fill=""#)?.1;
    let paint = after.split_once('"')?.0;
    (paint != "none").then_some(paint)
}

fn hsla_to_ratex_color(color: Hsla) -> ratex_types::color::Color {
    let Rgba { r, g, b, a } = Rgba::from(color);
    ratex_types::color::Color { r, g, b, a }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The rasterizer is given no font database, so any `<text>` element would
    /// silently render as nothing. Everything must be outlines.
    #[test]
    fn glyphs_are_outlines_not_text_elements() {
        for source in [
            r"E = mc^2",
            r"\int_0^\infty e^{-x^2}\,dx",
            r"\begin{pmatrix} a & b \\ c & d \end{pmatrix}",
            r"\sqrt{\frac{1}{1 + \sqrt{x}}}",
        ] {
            let rendered = render_to_svg(source, MathStyle::Display, &MathTheme::default())
                .expect("formula should render");
            assert!(
                !rendered.svg.contains("<text"),
                "{source:?} emitted a <text> element, which needs font resolution"
            );
            assert!(
                rendered.svg.contains("<path"),
                "{source:?} emitted no glyph outlines"
            );
        }
    }

    /// Pins the property the whole pipeline depends on: `usvg` can parse the
    /// output with a default (empty) font database.
    #[test]
    fn output_parses_with_usvg_and_no_fontdb() {
        let rendered = render_to_svg(
            r"\sum_{i=1}^{n} i = \frac{n(n+1)}{2}",
            MathStyle::Display,
            &MathTheme::default(),
        )
        .expect("formula should render");

        let tree = usvg::Tree::from_str(&rendered.svg, &usvg::Options::default())
            .expect("usvg should parse the SVG without a font database");
        assert!(tree.size().width() > 0.0 && tree.size().height() > 0.0);
    }

    /// Rasterizes at `scale` and returns mean coverage per pixel — the "ink"
    /// measure that distinguishes heavier strokes from a bigger formula.
    fn ink_density(svg: &str, scale: f32) -> f32 {
        let tree = usvg::Tree::from_str(svg, &usvg::Options::default())
            .expect("usvg should parse the SVG");
        let size = tree.size();
        let (width, height) = (
            (size.width() * scale).ceil() as u32,
            (size.height() * scale).ceil() as u32,
        );
        let mut pixmap = resvg::tiny_skia::Pixmap::new(width, height).expect("non-empty pixmap");
        resvg::render(
            &tree,
            resvg::tiny_skia::Transform::from_scale(
                width as f32 / size.width(),
                height as f32 / size.height(),
            ),
            &mut pixmap.as_mut(),
        );
        let ink: f32 = pixmap
            .pixels()
            .iter()
            .map(|pixel| pixel.alpha() as f32 / 255.0)
            .sum();
        ink / (width * height) as f32
    }

    /// The reason [`GLYPH_WEIGHT_EM`] exists. Measured against KaTeX rendered
    /// in Chrome at the same size, a plain coverage raster is 19% light; this
    /// pins the compensation to that neighbourhood, so a future engine change
    /// that already emits heavier outlines shows up as a failure here rather
    /// than as visibly bold math.
    #[test]
    fn outline_thickening_restores_browser_glyph_weight() {
        let source = r"E(S) = \sum_{i=1}^{c} -p_i \log_2 p_i";
        let theme = MathTheme::default();
        let thickened = render_weighted(source, MathStyle::Display, &theme, GLYPH_WEIGHT_EM)
            .expect("formula should render")
            .svg;
        let plain = render_weighted(source, MathStyle::Display, &theme, 0.0)
            .expect("formula should render")
            .svg;
        assert!(
            plain.contains(r#"stroke="none""#) && !thickened.contains(r#"stroke="none""#),
            "thickening should replace the engine's own `stroke=\"none\"`"
        );

        let ratio = ink_density(&thickened, 1.0) / ink_density(&plain, 1.0);
        assert!(
            (1.1..=1.3).contains(&ratio),
            "thickening changed ink by {ratio:.3}x, expected roughly 1.2x"
        );
    }

    /// The element is sized from `width_em` without rasterizing, so it has to
    /// agree with the SVG the same call returns, or formulas get letterboxed.
    #[test]
    fn width_em_matches_the_svg_aspect_ratio() {
        for source in [
            r"E = mc^2",
            r"\sum_{i=1}^{n} i = \frac{n(n+1)}{2}",
            r"\begin{pmatrix} a & b \\ c & d \end{pmatrix}",
        ] {
            let rendered = render_to_svg(source, MathStyle::Display, &MathTheme::default())
                .expect("formula should render");
            let tree = usvg::Tree::from_str(&rendered.svg, &usvg::Options::default())
                .expect("usvg should parse the SVG");
            let svg_aspect = tree.size().width() / tree.size().height();
            let metric_aspect = rendered.width_em / (rendered.height_em + rendered.depth_em);
            assert!(
                (svg_aspect - metric_aspect).abs() / svg_aspect < 0.02,
                "{source:?}: metrics say {metric_aspect:.4}, SVG says {svg_aspect:.4}"
            );
        }
    }

    #[test]
    fn depth_distinguishes_descending_formulas() {
        let flat = render_to_svg("E = mc^2", MathStyle::Inline, &MathTheme::default())
            .expect("formula should render");
        let descending = render_to_svg(r"\frac{a}{b}", MathStyle::Inline, &MathTheme::default())
            .expect("formula should render");

        assert_eq!(flat.depth_em, 0.0);
        assert!(descending.depth_em > 0.0);
        assert!(descending.baseline_fraction() > flat.baseline_fraction());
    }

    /// Inline style must be visibly more compact than display style, otherwise
    /// formulas in prose blow up the line height.
    #[test]
    fn inline_style_is_more_compact_than_display() {
        let source = r"\sum_{i=1}^{n} i";
        let inline = render_to_svg(source, MathStyle::Inline, &MathTheme::default())
            .expect("formula should render");
        let display = render_to_svg(source, MathStyle::Display, &MathTheme::default())
            .expect("formula should render");

        let inline_total = inline.height_em + inline.depth_em;
        let display_total = display.height_em + display.depth_em;
        assert!(
            inline_total < display_total,
            "inline {inline_total} should be shorter than display {display_total}"
        );
    }

    #[test]
    fn every_completion_glyph_renders() {
        let theme = MathTheme::default();
        let failed: Vec<_> = mathed_code_tree::COMPLETIONS
            .iter()
            .filter(|entry| render_to_svg(entry.glyph, MathStyle::Inline, &theme).is_err())
            .map(|entry| (entry.ascii, entry.glyph))
            .collect();
        assert!(failed.is_empty(), "RaTeX rejected completion glyphs: {failed:?}");
    }

    fn test_text_system() -> gpui::TextSystem {
        gpui::TextSystem::new(Arc::new(gpui::NoopTextSystem))
    }

    struct RecordingTextSystem {
        added_fonts: std::sync::Mutex<Vec<Vec<u8>>>,
    }

    impl RecordingTextSystem {
        fn new() -> Self {
            Self {
                added_fonts: std::sync::Mutex::new(Vec::new()),
            }
        }

        fn take_added_fonts(&self) -> Vec<Vec<u8>> {
            std::mem::take(&mut *self.added_fonts.lock().expect("font recording lock"))
        }
    }

    impl gpui::PlatformTextSystem for RecordingTextSystem {
        fn add_fonts(&self, fonts: Vec<Cow<'static, [u8]>>) -> Result<()> {
            self.added_fonts
                .lock()
                .expect("font recording lock")
                .extend(fonts.into_iter().map(|font| font.into_owned()));
            Ok(())
        }

        fn all_font_names(&self) -> Vec<String> {
            Vec::new()
        }

        fn font_id(&self, _descriptor: &gpui::Font) -> Result<gpui::FontId> {
            anyhow::bail!("no fonts registered")
        }

        fn font_metrics(&self, font_id: gpui::FontId) -> gpui::FontMetrics {
            gpui::PlatformTextSystem::font_metrics(&gpui::NoopTextSystem::new(), font_id)
        }

        fn typographic_bounds(
            &self,
            font_id: gpui::FontId,
            glyph_id: gpui::GlyphId,
        ) -> Result<gpui::Bounds<f32>> {
            gpui::PlatformTextSystem::typographic_bounds(
                &gpui::NoopTextSystem::new(),
                font_id,
                glyph_id,
            )
        }

        fn advance(
            &self,
            font_id: gpui::FontId,
            glyph_id: gpui::GlyphId,
        ) -> Result<gpui::Size<f32>> {
            gpui::PlatformTextSystem::advance(
                &gpui::NoopTextSystem::new(),
                font_id,
                glyph_id,
            )
        }

        fn glyph_for_char(&self, font_id: gpui::FontId, ch: char) -> Option<gpui::GlyphId> {
            gpui::PlatformTextSystem::glyph_for_char(&gpui::NoopTextSystem::new(), font_id, ch)
        }

        fn glyph_raster_bounds(
            &self,
            params: &gpui::RenderGlyphParams,
        ) -> Result<gpui::Bounds<gpui::DevicePixels>> {
            gpui::PlatformTextSystem::glyph_raster_bounds(&gpui::NoopTextSystem::new(), params)
        }

        fn rasterize_glyph(
            &self,
            params: &gpui::RenderGlyphParams,
            raster_bounds: gpui::Bounds<gpui::DevicePixels>,
        ) -> Result<(gpui::Size<gpui::DevicePixels>, Vec<u8>)> {
            gpui::PlatformTextSystem::rasterize_glyph(
                &gpui::NoopTextSystem::new(),
                params,
                raster_bounds,
            )
        }

        fn layout_line(
            &self,
            text: &str,
            font_size: gpui::Pixels,
            runs: &[gpui::FontRun],
        ) -> gpui::LineLayout {
            gpui::PlatformTextSystem::layout_line(
                &gpui::NoopTextSystem::new(),
                text,
                font_size,
                runs,
            )
        }

        fn recommended_rendering_mode(
            &self,
            font_id: gpui::FontId,
            font_size: gpui::Pixels,
        ) -> gpui::TextRenderingMode {
            gpui::PlatformTextSystem::recommended_rendering_mode(
                &gpui::NoopTextSystem::new(),
                font_id,
                font_size,
            )
        }
    }

    #[test]
    fn prepared_math_registers_only_needed_katex_fonts() {
        let platform = Arc::new(RecordingTextSystem::new());
        let text_system = gpui::TextSystem::new(platform.clone());
        PreparedMath::compile("x", MathStyle::Inline, &text_system)
            .expect("x should compile without registered fonts");
        let expected = ratex_katex_fonts::ttf_bytes("KaTeX_Math-Italic.ttf")
            .expect("KaTeX Math Italic should be embedded")
            .into_owned();
        assert_eq!(platform.take_added_fonts(), vec![expected]);

        let platform = Arc::new(RecordingTextSystem::new());
        let text_system = gpui::TextSystem::new(platform.clone());
        PreparedMath::compile(r"\mathcal{A}", MathStyle::Inline, &text_system)
            .expect("calligraphic A should compile without registered fonts");
        let expected = ratex_katex_fonts::ttf_bytes("KaTeX_Caligraphic-Regular.ttf")
            .expect("KaTeX Caligraphic should be embedded")
            .into_owned();
        assert_eq!(platform.take_added_fonts(), vec![expected]);
    }

    #[test]
    fn prepared_math_caches_glyphs_quads_and_paths() {
        let text_system = test_text_system();
        let fraction = PreparedMath::compile(r"\frac{a}{b}", MathStyle::Display, &text_system)
            .expect("fraction should prepare");
        assert!(fraction.glyphs().next().is_some(), "fraction should have glyphs");
        assert!(fraction.quads().next().is_some(), "fraction bar should be a quad");

        let braced = PreparedMath::compile(r"\overbrace{a+b}", MathStyle::Display, &text_system)
            .expect("brace should prepare");
        assert!(braced.paths().next().is_some(), "brace should build a GPUI path");

        let matrix = PreparedMath::compile(
            r"\begin{pmatrix} a & b \\ c & d \end{pmatrix}",
            MathStyle::Display,
            &text_system,
        )
        .expect("matrix should prepare");
        assert!(
            matrix.glyphs().count() >= 4,
            "matrix should have glyphs for its entries, got {}",
            matrix.glyphs().count()
        );
        assert!(matrix.width_em > 0.0 && matrix.total_height_em() > 0.0);

        let colored = PreparedMath::compile(r"\color{red}{x}", MathStyle::Inline, &text_system)
            .expect("colored formula should prepare");
        assert!(
            colored.glyphs().any(|glyph| glyph.color.is_some()),
            "an explicit color should be cached"
        );

        let dashed = PreparedMath::compile(
            r"\begin{array}{c} a \\ \hdashline b \end{array}",
            MathStyle::Display,
            &text_system,
        )
        .expect("dashed rule should prepare");
        assert!(
            dashed.quads().filter(|quad| quad.min_height_px > 0.0).count() >= 2,
            "a dashed rule should become several quads"
        );
    }

    #[test]
    fn prepared_math_distinguishes_default_and_explicit_black_color() {
        let text_system = test_text_system();
        let default_x = PreparedMath::compile("x", MathStyle::Inline, &text_system)
            .expect("default x should compile");
        let black_x = PreparedMath::compile(r"\color{black}{x}", MathStyle::Inline, &text_system)
            .expect("explicit black x should compile");

        assert!(
            default_x.glyphs().all(|glyph| glyph.color.is_none()),
            "default-colored glyphs must inherit the live theme text color"
        );
        let explicit_color = black_x
            .glyphs()
            .find_map(|glyph| glyph.color)
            .expect("explicit \\color{{black}} must be preserved as Some(black)");
        assert_eq!(explicit_color, gpui::black());
    }

    #[test]
    fn prepared_math_preserves_painters_order() {
        let text_system = test_text_system();
        let colorbox = PreparedMath::compile(r"\colorbox{yellow}{x}", MathStyle::Inline, &text_system)
            .expect("colorbox should compile");
        let first_quad = colorbox
            .items
            .iter()
            .position(|item| matches!(item, PreparedItem::Quad(_)))
            .expect("colorbox should emit background quad");
        let first_glyph = colorbox
            .items
            .iter()
            .position(|item| matches!(item, PreparedItem::Glyph(_)))
            .expect("colorbox should emit glyph");
        assert!(
            first_quad < first_glyph,
            "colorbox background quad must paint before its glyph"
        );

        let canceled = PreparedMath::compile(r"\cancel{x}", MathStyle::Inline, &text_system)
            .expect("cancel should compile");
        let nodes = ratex_parser::parse(r"\cancel{x}").expect("cancel should parse");
        let display_list = to_display_list(&layout(
            &nodes,
            &LayoutOptions {
                style: MathStyle::Inline.into(),
                color: DEFAULT_COLOR_SENTINEL,
                ..Default::default()
            },
        ));
        assert_eq!(canceled.items.len(), display_list.items.len());
        for (prepared_item, raw_item) in canceled.items.iter().zip(&display_list.items) {
            match (prepared_item, raw_item) {
                (PreparedItem::Path(_), DisplayItem::Path { .. })
                | (PreparedItem::Glyph(_), DisplayItem::GlyphPath { .. })
                | (PreparedItem::Quad(_), DisplayItem::Line { .. } | DisplayItem::Rect { .. }) => {}
                _ => panic!("item order diverged: {prepared_item:?} vs {raw_item:?}"),
            }
        }
    }

    #[test]
    fn prepared_math_hairline_rects_clamp_both_axes_without_clamping_fills() {
        let text_system = test_text_system();
        let boxed = PreparedMath::compile(r"\boxed{x}", MathStyle::Display, &text_system)
            .expect("boxed should compile");
        assert!(
            boxed.quads().any(|quad| quad.min_width_px == 1.0),
            "vertical box border should keep at least 1 px width"
        );
        assert!(
            boxed.quads().any(|quad| quad.min_height_px == 1.0),
            "horizontal box border should keep at least 1 px height"
        );

        let colorbox = PreparedMath::compile(r"\colorbox{yellow}{x}", MathStyle::Inline, &text_system)
            .expect("colorbox should compile");
        let bg = colorbox
            .quads()
            .next()
            .expect("colorbox should emit background rect");
        assert_eq!(bg.min_width_px, 0.0);
        assert_eq!(bg.min_height_px, 0.0);
    }

    #[test]
    fn prepared_math_stroked_and_empty_paths_behave_cleanly() {
        let empty = build_path_item(0.0, 0.0, &[], true, PATH_REFERENCE_EM)
            .expect("empty path should not error");
        assert!(empty.is_none());

        let text_system = test_text_system();
        let cancel = PreparedMath::compile(r"\cancel{x}", MathStyle::Inline, &text_system)
            .expect("cancel should compile");
        assert!(cancel.paths().all(|path| !path.path.is_empty()));
        assert!(cancel.paths().next().is_some());
    }

    #[test]
    fn prepared_math_resolves_cjk_fallback_glyphs() {
        let text_system = test_text_system();
        let cjk = PreparedMath::compile(r"\text{你好}", MathStyle::Inline, &text_system)
            .expect("CJK text should compile");
        assert!(
            cjk.glyphs().count() >= 2,
            "CJK characters should resolve through fallback glyphs, got {}",
            cjk.glyphs().count()
        );
    }

    #[test]
    fn parse_error_helper_classifies_syntax_errors() {
        let text_system = test_text_system();
        let err = PreparedMath::compile(r"\frac{a}{", MathStyle::Inline, &text_system)
            .expect_err("incomplete fraction should fail");
        assert!(is_parse_error(&err));
        let other = anyhow::anyhow!("unrelated error");
        assert!(!is_parse_error(&other));
    }

    #[test]
    fn prepared_math_hairline_quads_keep_one_pixel() {
        let text_system = test_text_system();
        let theme = MathTheme {
            text_color: gpui::black(),
            font_size: 0.1,
        };
        let prepared = PreparedMath::prepare(
            r"\frac{a}{b}",
            MathStyle::Display,
            &theme,
            &text_system,
        )
        .expect("fraction should prepare");
        let hairline = prepared
            .quads()
            .find(|quad| quad.min_height_px > 0.0)
            .expect("fraction bar should have a minimum height");
        assert_eq!(hairline.min_height_px, 1.0);
        assert!(hairline.height_px(theme.font_size) >= 1.0);
    }

    #[test]
    fn prepared_math_baseline_offset_matches_height_em() {
        let text_system = test_text_system();
        let theme = MathTheme {
            text_color: gpui::black(),
            font_size: 20.0,
        };
        let prepared = PreparedMath::prepare(
            r"\frac{a}{b}",
            MathStyle::Inline,
            &theme,
            &text_system,
        )
        .expect("fraction should prepare");
        let font_size = 20.0;
        assert_eq!(
            prepared.baseline_offset(font_size),
            gpui::px(prepared.height_em * font_size)
        );
        let rendered = render_to_svg(r"\frac{a}{b}", MathStyle::Inline, &theme)
            .expect("fraction should render as SVG");
        assert!((prepared.height_em - rendered.height_em).abs() < 1e-3);
        assert!((prepared.depth_em - rendered.depth_em).abs() < 1e-3);
    }

    #[test]
    fn prepared_math_is_size_and_color_independent() {
        let text_system = test_text_system();
        let small = MathTheme {
            text_color: gpui::black(),
            font_size: 16.0,
        };
        let large = MathTheme {
            text_color: gpui::red(),
            font_size: 32.0,
        };
        let first = PreparedMath::prepare(r"\sqrt{x} + \overbrace{a+b}", MathStyle::Display, &small, &text_system)
            .expect("small formula should prepare");
        let second = PreparedMath::prepare(r"\sqrt{x} + \overbrace{a+b}", MathStyle::Display, &large, &text_system)
            .expect("large formula should prepare");
        assert_eq!(first.built_at_font_size, PATH_REFERENCE_EM);
        assert_eq!(second.built_at_font_size, PATH_REFERENCE_EM);
        assert_eq!(first.glyphs().count(), second.glyphs().count());
        assert_eq!(first.quads().count(), second.quads().count());
        assert_eq!(first.paths().count(), second.paths().count());
        assert!(first.paths().next().is_some());
        for path in first.paths() {
            let scaled = path.path.transformed(16.0 / first.built_at_font_size, gpui::point(gpui::px(4.0), gpui::px(8.0)));
            assert!(!scaled.is_empty());
        }
    }

    #[test]
    fn glyph_outline_fallback_builds_a_path() {
        let path = glyph_outline_path(
            ratex_font::FontId::MainRegular,
            'x',
            0.0,
            0.0,
            1.0,
            20.0,
        )
        .expect("outline lookup should not error")
        .expect("x should have an outline");
        drop(path);
    }

    /// Timing check for the repaint path: compile once, then reuse the cached
    /// geometry. Run in release with `--ignored --nocapture` to compare it
    /// with re-rendering the SVG per frame.
    #[test]
    #[ignore]
    fn prepared_math_repaint_reuse_timing_check() {
        use std::hint::black_box;
        use std::time::Instant;

        let text_system = test_text_system();
        let theme = MathTheme {
            text_color: gpui::black(),
            font_size: 20.0,
        };
        let source = r"\frac{a}{b} + \sqrt{c}";

        let started = Instant::now();
        let prepared = Arc::new(
            PreparedMath::prepare(source, MathStyle::Display, &theme, &text_system)
                .expect("formula should prepare"),
        );
        let compile = started.elapsed();

        let iterations = 100_000u32;
        let started = Instant::now();
        for _ in 0..iterations {
            let element = MathElement::new(prepared.clone(), 20.0, gpui::black());
            black_box(element);
            black_box(prepared.baseline_offset(20.0));
            black_box(prepared.total_height_em());
        }
        let repaint = started.elapsed();

        let svg_iterations = 10u32;
        let started = Instant::now();
        for _ in 0..svg_iterations {
            black_box(
                render_to_svg(source, MathStyle::Display, &theme)
                    .expect("formula should render as SVG"),
            );
        }
        let svg = started.elapsed();

        let per_repaint = repaint / iterations;
        let per_svg = svg / svg_iterations;
        println!("prepared_math compile: {compile:?}");
        println!("cached repaint kit x{iterations}: {repaint:?} ({per_repaint:?}/iter)");
        println!("render_to_svg x{svg_iterations}: {svg:?} ({per_svg:?}/iter)");
        assert!(
            per_repaint < compile && per_repaint < per_svg,
            "cached repaint ({per_repaint:?}/iter) must be cheaper than compiling ({compile:?}) or rendering SVG ({per_svg:?}/iter)"
        );
    }

    /// Live preview re-renders on every keystroke, so partial input arrives
    /// constantly. It must produce an error, never a panic.
    #[test]
    fn malformed_input_errors_without_panicking() {
        for source in [
            r"\frac{a}{",
            r"\begin{pmatrix} a",
            r"\nosuchcommand{x}",
            "",
            "^",
        ] {
            let result = render_to_svg(source, MathStyle::Inline, &MathTheme::default());
            // Either outcome is fine; not unwinding is the point.
            drop(result);
        }
    }

    #[test]
    fn explicit_dark_blue_lifts_on_dark_theme_and_stays_exact_on_light_theme() {
        let pure_blue: Hsla = gpui::rgb(0x0000FF).into();
        let dark_fg: Hsla = gpui::rgb(0xD4D4D4).into();
        let light_fg: Hsla = gpui::rgb(0x1A1A1A).into();
        let dark_surface_lum = relative_luminance(Hsla::from(gpui::rgb(0x1E1E1E)));

        let on_dark = adjust_explicit_color_for_theme(pure_blue, dark_fg);
        let contrast = wcag_contrast(relative_luminance(on_dark), dark_surface_lum);
        assert!(
            contrast >= 4.5,
            "expected lifted dark-theme blue contrast >= 4.5, got {contrast:.2}"
        );
        assert_eq!(on_dark.h, pure_blue.h);
        assert_eq!(on_dark.a, pure_blue.a);

        let on_light = adjust_explicit_color_for_theme(pure_blue, light_fg);
        assert_eq!(on_light, pure_blue);

        let bright_red: Hsla = gpui::rgb(0xFF6B6B).into();
        assert_eq!(adjust_explicit_color_for_theme(bright_red, dark_fg), bright_red);
    }
}
