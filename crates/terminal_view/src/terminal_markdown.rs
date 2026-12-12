//! Markdown rendering for terminal output.
//!
//! A run of screen rows that opens with a ``` fence and closes with another one
//! is drawn as markdown instead of as grid cells. The grid still owns the rows
//! (the block scrolls, wraps and resizes with the screen); this module only
//! turns the text between the fences into an element that the terminal paints
//! over those rows.
//!
//! Math is rendered through `math_render`, the same RaTeX path the editor's
//! markdown preview uses, so a formula in the terminal and the same formula in
//! a file look identical.

use std::collections::HashMap;
use std::sync::Arc;

use gpui::{
    AnyElement, App, AppContext as _, FontWeight, Hsla, IntoElement, ParentElement, SharedString,
    Styled, div, px, svg,
};
use math_render::{MathStyle, MathTheme};
use pulldown_cmark::{Event, Options, Parser, Tag, TagEnd};
use terminal::Content;

/// A fenced block that is fully on screen.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FencedBlock {
    /// Screen row of the opening fence.
    pub first_line: usize,
    /// Screen row of the closing fence.
    pub last_line: usize,
    /// The markdown between the fences, without them.
    pub source: String,
}

/// Screen rows as text, one string per row, without trailing padding.
///
/// The grid is the authority on what is on screen: these are the same cells the
/// renderer paints, so a block is only seen when the user can see it.
pub fn screen_rows(content: &Content) -> Vec<String> {
    let rows = content.screen_lines;
    let columns = content.columns;
    let mut cells = vec![vec![' '; columns]; rows];

    for indexed in &content.cells {
        if indexed.point.line < 0 {
            continue;
        }
        let line = indexed.point.line as usize;
        let column = indexed.point.column;
        if line >= rows || column >= columns {
            continue;
        }
        cells[line][column] = indexed.character();
    }

    cells
        .into_iter()
        .map(|row| {
            let mut text: String = row.into_iter().collect();
            let trimmed = text.trim_end().len();
            text.truncate(trimmed);
            text
        })
        .collect()
}

fn is_fence(row: &str) -> bool {
    row.trim_start().starts_with("```")
}

/// Every complete fenced block on screen, in screen order.
///
/// A block whose closing fence has scrolled off stays plain text: rendering it
/// would mean inventing the rest of the markdown. `cursor_line` is skipped so
/// the user keeps seeing (and editing) the source they are inside of.
pub fn visible_blocks(content: &Content, cursor_line: Option<i32>) -> Vec<FencedBlock> {
    fenced_blocks(&screen_rows(content), cursor_line)
}

/// [`visible_blocks`] over rows that are already text.
pub fn fenced_blocks(rows: &[String], cursor_line: Option<i32>) -> Vec<FencedBlock> {
    let mut blocks = Vec::new();
    let mut line = 0;

    while line < rows.len() {
        if !is_fence(&rows[line]) {
            line += 1;
            continue;
        }

        let Some(end) = (line + 1..rows.len()).find(|candidate| is_fence(&rows[*candidate])) else {
            break;
        };

        let cursor_inside =
            cursor_line.is_some_and(|cursor| cursor >= line as i32 && cursor <= end as i32);
        if !cursor_inside {
            let source = rows[line + 1..end].join("\n");
            blocks.push(FencedBlock {
                first_line: line,
                last_line: end,
                source,
            });
        }

        line = end + 1;
    }

    blocks
}

/// A formula written as `$...$` or `$$...$$` directly in terminal output.
///
/// Terminal rows usually hold output, not a document, so `overlay` mode leaves
/// them alone; `mathed` mode reads them as math.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RowMath {
    pub line: usize,
    /// First cell of the opening delimiter.
    pub start_column: usize,
    /// One past the last cell of the closing delimiter.
    pub end_column: usize,
    /// The LaTeX between the delimiters.
    pub source: String,
    pub style: MathStyle,
}

/// Every formula in the visible rows outside fenced blocks.
pub fn visible_row_math(content: &Content, cursor_line: Option<i32>) -> Vec<RowMath> {
    row_math(&screen_rows(content), cursor_line)
}

/// [`visible_row_math`] over rows that are already text.
///
/// The cursor's row and every row of a complete fenced block are skipped: the
/// first is being edited and the second is already drawn as markdown.
pub fn row_math(rows: &[String], cursor_line: Option<i32>) -> Vec<RowMath> {
    let blocks = fenced_blocks(rows, cursor_line);
    let mut found = Vec::new();

    for (line, row) in rows.iter().enumerate() {
        if cursor_line == Some(line as i32) {
            continue;
        }
        if blocks
            .iter()
            .any(|block| line >= block.first_line && line <= block.last_line)
        {
            continue;
        }
        found.extend(spans_in_row(row).into_iter().map(|span| RowMath {
            line,
            start_column: span.start,
            end_column: span.end,
            source: span.source,
            style: span.style,
        }));
    }

    found
}

struct Span {
    start: usize,
    end: usize,
    source: String,
    style: MathStyle,
}

/// A `$` opens math only when something that is not a space follows it, which
/// keeps a shell prompt (`$ ls`) out of the scan. A closing `$` must be
/// preceded by something that is not a space, so `cost $5 and $6` stays prose.
fn spans_in_row(row: &str) -> Vec<Span> {
    let chars: Vec<char> = row.chars().collect();
    let mut spans = Vec::new();
    let mut index = 0;

    while index < chars.len() {
        match chars[index] {
            '\\' => index += 2,
            '$' if chars.get(index + 1) == Some(&'$') => {
                match closing(&chars, index + 2, &['$', '$']) {
                    Some(close) => {
                        let source: String = chars[index + 2..close].iter().collect();
                        if !source.trim().is_empty() {
                            spans.push(Span {
                                start: index,
                                end: close + 2,
                                source,
                                style: MathStyle::Display,
                            });
                        }
                        index = close + 2;
                    }
                    None => index += 2,
                }
            }
            '$' if matches!(chars.get(index + 1), Some(next) if !next.is_whitespace() && *next != '$') => {
                match closing_inline(&chars, index + 1) {
                    Some(close) => {
                        let source: String = chars[index + 1..close].iter().collect();
                        spans.push(Span {
                            start: index,
                            end: close + 1,
                            source,
                            style: MathStyle::Inline,
                        });
                        index = close + 1;
                    }
                    None => index += 1,
                }
            }
            _ => index += 1,
        }
    }

    spans
}

fn closing(chars: &[char], from: usize, delimiter: &[char]) -> Option<usize> {
    let mut index = from;
    while index < chars.len() {
        if chars[index] == '\\' {
            index += 2;
            continue;
        }
        if index + delimiter.len() <= chars.len()
            && chars[index..index + delimiter.len()] == *delimiter
        {
            return Some(index);
        }
        index += 1;
    }
    None
}

/// A candidate that is itself the first half of `$$` closes nothing, so the
/// display delimiter is not mistaken for the end of inline math.
fn closing_inline(chars: &[char], from: usize) -> Option<usize> {
    let mut index = from;
    while index < chars.len() {
        if chars[index] == '\\' {
            index += 2;
            continue;
        }
        if chars[index] == '$'
            && index > 0
            && !chars[index - 1].is_whitespace()
            && chars.get(index + 1) != Some(&'$')
        {
            return Some(index);
        }
        index += 1;
    }
    None
}

/// Theming for a rendered block, taken from the terminal's own style so the
/// markdown does not look like a foreign widget dropped into the grid.
#[derive(Clone)]
pub struct BlockStyle {
    pub font_family: SharedString,
    pub mono_family: SharedString,
    pub font_size: f32,
    pub text: Hsla,
    pub muted: Hsla,
    pub accent: Hsla,
    pub code_background: Hsla,
    pub background: Hsla,
}

/// One styled run of inline content.
#[derive(Clone, Debug)]
struct InlineNode {
    text: SharedString,
    bold: bool,
    italic: bool,
    strikethrough: bool,
    code: bool,
    link: bool,
    math: Option<MathStyle>,
}

impl InlineNode {
    fn plain(text: impl Into<SharedString>) -> Self {
        Self {
            text: text.into(),
            bold: false,
            italic: false,
            strikethrough: false,
            code: false,
            link: false,
            math: None,
        }
    }

    fn same_style(&self, other: &Self) -> bool {
        self.bold == other.bold
            && self.italic == other.italic
            && self.strikethrough == other.strikethrough
            && self.code == other.code
            && self.link == other.link
            && self.math == other.math
    }
}

/// One block-level markdown node.
#[derive(Clone, Debug)]
enum BlockNode {
    Paragraph(Vec<InlineNode>),
    Heading {
        level: u8,
        inline: Vec<InlineNode>,
    },
    ListItem {
        marker: SharedString,
        depth: usize,
        inline: Vec<InlineNode>,
    },
    Code(String),
    Rule,
}

/// Collapses the source into a small tree of blocks with styled inline runs.
///
/// Deliberately flatter than markdown: nested quotes and tables keep their text
/// and lose their layout, because a terminal row is a line of prose, not a page.
fn parse_blocks(source: &str) -> Vec<BlockNode> {
    let mut options = Options::empty();
    options.insert(
        Options::ENABLE_STRIKETHROUGH
            | Options::ENABLE_TASKLISTS
            | Options::ENABLE_MATH
            | Options::ENABLE_TABLES,
    );

    let mut blocks = Vec::new();
    let mut inline = Vec::new();
    let mut code: Option<String> = None;
    let mut heading: Option<u8> = None;
    let mut item: Option<(String, usize)> = None;
    let mut bold = 0usize;
    let mut italic = 0usize;
    let mut strikethrough = 0usize;
    let mut link = 0usize;
    let mut quote_depth = 0usize;
    let mut lists: Vec<Option<u64>> = Vec::new();

    let style_of = |bold: usize,
                    italic: usize,
                    strikethrough: usize,
                    link: usize|
     -> InlineNode {
        let mut node = InlineNode::plain("");
        node.bold = bold > 0;
        node.italic = italic > 0;
        node.strikethrough = strikethrough > 0;
        node.link = link > 0;
        node
    };


    for event in Parser::new_ext(source, options) {
        match event {
            Event::Start(tag) => match tag {
                Tag::Paragraph => {}
                Tag::Heading { level, .. } => heading = Some(level as u8),
                Tag::CodeBlock(_) => code = Some(String::new()),
                Tag::List(start) => lists.push(start),
                Tag::Item => {
                    let depth = lists.len().saturating_sub(1);
                    let marker = match lists.last_mut() {
                        Some(Some(next)) => {
                            let marker = format!("{next}.");
                            *next += 1;
                            marker
                        }
                        _ => "•".to_string(),
                    };
                    item = Some((marker, depth));
                }
                Tag::Emphasis => italic += 1,
                Tag::Strong => bold += 1,
                Tag::Strikethrough => strikethrough += 1,
                Tag::Link { .. } => link += 1,
                Tag::BlockQuote(_) => quote_depth += 1,
                _ => {}
            },
            Event::End(tag) => match tag {
                TagEnd::Paragraph => {
                    flush(&mut blocks, &mut inline, &mut heading, &mut item);
                }
                TagEnd::Heading(_) => {
                    flush(&mut blocks, &mut inline, &mut heading, &mut item);
                }
                TagEnd::CodeBlock => {
                    if let Some(text) = code.take() {
                        blocks.push(BlockNode::Code(text));
                    }
                }
                TagEnd::List(_) => {
                    lists.pop();
                }
                TagEnd::Item => {
                    let marker = item.take().map(|(marker, _)| marker).unwrap_or_default();
                    if !inline.is_empty() {
                        blocks.push(BlockNode::ListItem {
                            marker: marker.into(),
                            depth: 0,
                            inline: std::mem::take(&mut inline),
                        });
                    }
                }
                TagEnd::Emphasis => italic = italic.saturating_sub(1),
                TagEnd::Strong => bold = bold.saturating_sub(1),
                TagEnd::Strikethrough => strikethrough = strikethrough.saturating_sub(1),
                TagEnd::Link => link = link.saturating_sub(1),
                TagEnd::BlockQuote(_) => quote_depth = quote_depth.saturating_sub(1),
                _ => {}
            },
            Event::Text(text) => {
                let mut node = style_of(bold, italic, strikethrough, link);
                node.text = text.to_string().into();
                if let Some(code) = code.as_mut() {
                    code.push_str(&text);
                } else {
                    push_inline(node, &mut inline, quote_depth);
                }
            }
            Event::Code(text) => {
                let mut node = style_of(bold, italic, strikethrough, link);
                node.code = true;
                node.text = text.to_string().into();
                push_inline(node, &mut inline, quote_depth);
            }
            Event::InlineMath(text) => {
                let mut node = style_of(bold, italic, strikethrough, link);
                node.math = Some(MathStyle::Inline);
                node.text = text.to_string().into();
                push_inline(node, &mut inline, quote_depth);
            }
            Event::DisplayMath(text) => {
                let mut node = InlineNode::plain(text.to_string());
                node.math = Some(MathStyle::Display);
                inline.push(node);
                flush(&mut blocks, &mut inline, &mut heading, &mut item);
            }
            Event::SoftBreak | Event::HardBreak => {
                if let Some(code) = code.as_mut() {
                    code.push('\n');
                } else {
                    push_inline(InlineNode::plain(" "), &mut inline, quote_depth);
                }
            }
            Event::Rule => blocks.push(BlockNode::Rule),
            Event::Html(text) | Event::InlineHtml(text) => {
                if let Some(code) = code.as_mut() {
                    code.push_str(&text);
                }
            }
            _ => {}
        }
    }

    flush(&mut blocks, &mut inline, &mut heading, &mut item);
    blocks
}

fn push_inline(node: InlineNode, inline: &mut Vec<InlineNode>, quote_depth: usize) {
    if quote_depth > 0 && inline.is_empty() {
        let mut prefix = InlineNode::plain("│ ");
        prefix.link = true;
        inline.push(prefix);
    }
    if let Some(last) = inline.last_mut()
        && last.same_style(&node)
    {
        last.text = format!("{}{}", last.text, node.text).into();
        return;
    }
    inline.push(node);
}

fn flush(
    blocks: &mut Vec<BlockNode>,
    inline: &mut Vec<InlineNode>,
    heading: &mut Option<u8>,
    item: &mut Option<(String, usize)>,
) {
    if inline.is_empty() {
        return;
    }
    let inline = std::mem::take(inline);
    match (heading.take(), item.take()) {
        (Some(level), _) => blocks.push(BlockNode::Heading { level, inline }),
        (None, Some((marker, depth))) => blocks.push(BlockNode::ListItem {
            marker: marker.into(),
            depth,
            inline,
        }),
        (None, None) => blocks.push(BlockNode::Paragraph(inline)),
    }
}

/// A rasterized formula, kept as SVG so gpui can draw it at any size.
struct MathImage {
    svg: Arc<[u8]>,
    width_em: f32,
    total_height_em: f32,
    depth_em: f32,
}

/// Where a formula is in the render pipeline.
#[derive(Clone)]
enum MathEntry {
    /// RaTeX is running on a background thread; the source is shown instead.
    Pending,
    Ready(Arc<MathImage>),
    Failed,
}

#[derive(Default)]
struct MathCache {
    images: HashMap<(SharedString, MathStyle), MathEntry>,
    /// Parsed sources, so a terminal that repaints for a blinking cursor does
    /// not re-parse every visible block each frame.
    blocks: HashMap<SharedString, Arc<Vec<BlockNode>>>,
}

impl gpui::Global for MathCache {}

/// KaTeX's own stylesheet sizes inline math at 1.21em; at 1:1 the math fonts
/// read as shrunken next to the terminal's monospace text.
const MATH_FONT_SCALE: f32 = 1.21;

/// Returns a finished formula, starting its render the first time it is seen.
///
/// Parsing and typesetting a formula is far too slow to do while laying out a
/// frame, and the terminal repaints continuously, so the work happens on the
/// background executor and the source is drawn until it lands.
fn math_image(source: &SharedString, style: MathStyle, cx: &mut App) -> Option<Arc<MathImage>> {
    let key = (source.clone(), style);
    let cached = cx
        .try_global::<MathCache>()
        .and_then(|cache| cache.images.get(&key).cloned());

    match cached {
        Some(MathEntry::Ready(image)) => Some(image),
        Some(MathEntry::Pending) | Some(MathEntry::Failed) => None,
        None => {
            request_math_render(key, cx);
            None
        }
    }
}

fn request_math_render(key: (SharedString, MathStyle), cx: &mut App) {
    cx.default_global::<MathCache>()
        .images
        .insert(key.clone(), MathEntry::Pending);

    // `svg()` paints through an alpha mask and takes its color from the
    // element's style, so the fill baked into the document never shows: one
    // render serves every theme.
    let theme = MathTheme {
        text_color: gpui::black(),
        font_size: 64.0,
    };
    cx.spawn(async move |cx| {
        let rendered = cx
            .background_spawn({
                let key = key.clone();
                async move { math_render::render_to_svg(&key.0, key.1, &theme) }
            })
            .await;

        cx.update(|cx| {
            let entry = match rendered {
                Ok(rendered) => MathEntry::Ready(Arc::new(MathImage {
                    svg: Arc::from(rendered.svg.into_bytes()),
                    width_em: rendered.width_em,
                    total_height_em: rendered.height_em + rendered.depth_em,
                    depth_em: rendered.depth_em,
                })),
                Err(error) => {
                    log::debug!(
                        "terminal markdown: formula {:?} did not render: {error:#}",
                        key.0
                    );
                    MathEntry::Failed
                }
            };
            cx.global_mut::<MathCache>().images.insert(key, entry);
            // The overlays read the cache while laying out, so every window
            // showing the terminal needs a repaint to pick the image up.
            cx.refresh_windows();
        });
    })
    .detach();
}

/// Builds the element for one block. The caller lays it out over the block's
/// rows and paints it instead of the cells underneath.
pub fn overlay(block: &FencedBlock, style: &BlockStyle, cx: &mut App) -> AnyElement {
    let mut container = div()
        .flex()
        .flex_col()
        .gap_1()
        .p_2()
        .size_full()
        .overflow_hidden()
        .bg(style.background)
        .text_color(style.text)
        .font_family(style.font_family.clone())
        .text_size(px(style.font_size));

    let source = SharedString::from(block.source.clone());
    let blocks = match cx.default_global::<MathCache>().blocks.get(&source) {
        Some(blocks) => blocks.clone(),
        None => {
            let blocks = Arc::new(parse_blocks(&source));
            cx.default_global::<MathCache>()
                .blocks
                .insert(source, blocks.clone());
            blocks
        }
    };

    for node in blocks.iter() {
        container = container.child(render_block(node, style, cx));
    }

    container.into_any_element()
}

fn render_block(node: &BlockNode, style: &BlockStyle, cx: &mut App) -> AnyElement {
    match node {
        BlockNode::Paragraph(inline) => inline_row(inline, style, cx),
        BlockNode::Heading { level, inline } => {
            let scale = match level {
                1 => 1.6,
                2 => 1.4,
                3 => 1.2,
                _ => 1.0,
            };
            let mut heading_style = style.clone();
            heading_style.font_size = style.font_size * scale;
            div()
                .mb_1()
                .child(inline_row_bold(inline, &heading_style, cx))
                .into_any_element()
        }
        BlockNode::ListItem {
            marker,
            depth,
            inline,
        } => div()
            .flex()
            .flex_wrap()
            .items_baseline()
            .pl(px(*depth as f32 * style.font_size))
            .child(div().text_color(style.muted).child(marker.clone()))
            .child(div().child(inline_row(inline, style, cx)))
            .into_any_element(),
        BlockNode::Code(text) => div()
            .p_1()
            .rounded_sm()
            .bg(style.code_background)
            .font_family(style.mono_family.clone())
            .child(SharedString::from(text.clone()))
            .into_any_element(),
        BlockNode::Rule => div()
            .h(px(1.0))
            .w_full()
            .bg(style.muted)
            .into_any_element(),
    }
}

fn inline_row(inline: &[InlineNode], style: &BlockStyle, cx: &mut App) -> AnyElement {
    inline_row_with(inline, style, cx, false)
}

fn inline_row_bold(inline: &[InlineNode], style: &BlockStyle, cx: &mut App) -> AnyElement {
    inline_row_with(inline, style, cx, true)
}

/// Inline runs are laid out as words so a formula can sit between them: an
/// element cannot be embedded inside a shaped line, but flex items wrap.
fn inline_row_with(
    inline: &[InlineNode],
    style: &BlockStyle,
    cx: &mut App,
    force_bold: bool,
) -> AnyElement {
    let mut row = div().flex().flex_wrap().items_baseline().w_full();

    for node in inline {
        if let Some(math_style) = node.math {
            row = row.child(render_math(&node.text, math_style, style, cx));
            continue;
        }

        for word in node.text.split_inclusive(' ') {
            let mut text = div().child(SharedString::from(word.to_string()));
            if node.bold || force_bold {
                text = text.font_weight(FontWeight::BOLD);
            }
            if node.italic {
                text = text.italic();
            }
            if node.strikethrough {
                text = text.line_through();
            }
            if node.code {
                text = text.bg(style.code_background).text_color(style.text);
            }
            if node.link {
                text = text.text_color(style.accent);
            }
            row = row.child(text);
        }
    }

    row.into_any_element()
}

fn render_math(
    source: &SharedString,
    math_style: MathStyle,
    style: &BlockStyle,
    cx: &mut App,
) -> AnyElement {
    let Some(image) = math_image(source, math_style, cx) else {
        return div()
            .text_color(style.muted)
            .child(source.clone())
            .into_any_element();
    };

    let em = style.font_size * MATH_FONT_SCALE;
    let width = px(image.width_em * em);
    let height = px(image.total_height_em * em);
    let depth = image.depth_em * em;

    let mut formula = div().h(height).w(width).relative();
    // Inline math is laid out in a baseline-aligned text row, and the image's
    // box is the whole ascent+descent, so shifting it down by its depth puts
    // the formula's own baseline on the row's. A display formula is a line of
    // its own with no baseline to meet: the shift would only carry its bottom
    // `depth` past its box and over the block below. (The offset does not
    // affect layout, so that overflow is drawn, not clipped.)
    if matches!(math_style, MathStyle::Inline) {
        formula = formula.top(px(depth));
    }

    formula
        .child(
            svg()
                .data(&image.svg)
                .w(width)
                .h(height)
                .text_color(style.text),
        )
        .into_any_element()
}

/// Draws one plain-row formula inside the cells its source occupied.
///
/// `baseline` is the row's text baseline; an inline formula is shifted so its
/// own baseline lands there, otherwise it would sit a few pixels above the
/// prose around it. A display formula owns its line, so it is centered
/// instead.
pub fn row_math_overlay(
    math: &RowMath,
    style: &BlockStyle,
    width: gpui::Pixels,
    line_height: gpui::Pixels,
    baseline: gpui::Pixels,
    cx: &mut App,
) -> AnyElement {
    let source = SharedString::from(math.source.clone());
    let formula = match math_image(&source, math.style, cx) {
        Some(image) => {
            let mut em = style.font_size * MATH_FONT_SCALE;
            if image.width_em > 0.0 && image.width_em * em > f32::from(width) {
                // At its natural size the formula would paint over the cells
                // after the source it replaces.
                em = f32::from(width) / image.width_em;
            }
            let height = image.total_height_em * em;
            let depth = image.depth_em * em;
            let top = match math.style {
                MathStyle::Inline => baseline - px(height - depth),
                MathStyle::Display => (line_height - px(height)) / 2.0,
            };
            div()
                .absolute()
                .top(top)
                .left_0()
                .h(px(height))
                .w(px(image.width_em * em))
                .child(
                    svg()
                        .data(&image.svg)
                        .w(px(image.width_em * em))
                        .h(px(height))
                        .text_color(style.text),
                )
                .into_any_element()
        }
        None => div()
            .absolute()
            .top_0()
            .left_0()
            .text_color(style.muted)
            .child(source)
            .into_any_element(),
    };

    div()
        .relative()
        .size_full()
        .overflow_hidden()
        .bg(style.background)
        .font_family(style.font_family.clone())
        .text_size(px(style.font_size))
        .child(formula)
        .into_any_element()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rows(rows: &[&str]) -> Vec<String> {
        rows.iter().map(|row| row.to_string()).collect()
    }

    #[test]
    fn finds_a_block_between_its_fences() {
        let rows = rows(&["before", "```", "# Title", "text $x^2$", "```", "after"]);
        let blocks = fenced_blocks(&rows, None);
        assert_eq!(blocks.len(), 1);
        assert_eq!(blocks[0].first_line, 1);
        assert_eq!(blocks[0].last_line, 4);
        assert_eq!(blocks[0].source, "# Title\ntext $x^2$");
    }

    #[test]
    fn ignores_an_unclosed_fence() {
        let rows = rows(&["```", "still going", "text"]);
        assert!(fenced_blocks(&rows, None).is_empty());
    }

    #[test]
    fn ignores_the_block_the_cursor_is_in() {
        let rows = rows(&["```", "text", "```"]);
        assert!(fenced_blocks(&rows, Some(1)).is_empty());
        assert_eq!(fenced_blocks(&rows, Some(9)).len(), 1);
    }

    #[test]
    fn parses_blocks_into_headings_lists_and_math() {
        let blocks = parse_blocks("# Title\n\n- one\n- two\n\n$E = mc^2$");

        assert!(matches!(blocks[0], BlockNode::Heading { level: 1, .. }));
        assert!(matches!(blocks[1], BlockNode::ListItem { .. }));
        assert!(matches!(blocks[2], BlockNode::ListItem { .. }));
        assert!(matches!(blocks[3], BlockNode::Paragraph(_)));
    }

    #[gpui::test]
    fn formulas_render_off_the_main_thread(cx: &mut gpui::TestAppContext) {
        let source = SharedString::from("\\frac{1}{2}");
        assert!(
            cx.update(|cx| math_image(&source, MathStyle::Inline, cx).is_none()),
            "the first draw must not wait for RaTeX"
        );
        cx.run_until_parked();
        assert!(
            cx.update(|cx| math_image(&source, MathStyle::Inline, cx).is_some()),
            "the background render must be cached for the next frame"
        );
    }

    #[test]
    fn finds_inline_math_in_a_plain_row() {
        let rows = rows(&["energy $E=mc^2$ here"]);
        let math = row_math(&rows, None);

        assert_eq!(math.len(), 1);
        assert_eq!(math[0].line, 0);
        assert_eq!(math[0].start_column, 7);
        assert_eq!(math[0].end_column, 15);
        assert_eq!(math[0].source, "E=mc^2");
        assert_eq!(math[0].style, MathStyle::Inline);
    }

    #[test]
    fn finds_display_math_in_a_plain_row() {
        let rows = rows(&["  $$x^2$$  "]);
        let math = row_math(&rows, None);

        assert_eq!(math.len(), 1);
        assert_eq!(math[0].source, "x^2");
        assert_eq!(math[0].style, MathStyle::Display);
        assert_eq!(math[0].start_column, 2);
        assert_eq!(math[0].end_column, 9);
    }

    #[test]
    fn leaves_prose_that_merely_spends_money_alone() {
        let rows = rows(&["$ cargo build", "cost $5 and $6", "a \\$x\\$ b"]);
        assert!(row_math(&rows, None).is_empty());
    }

    #[test]
    fn ignores_the_cursor_row_and_fenced_rows() {
        let rows = rows(&["```", "$x$", "```", "total $y$"]);
        let math = row_math(&rows, Some(3));
        assert!(math.is_empty());

        let math = row_math(&rows, None);
        assert_eq!(math.len(), 1);
        assert_eq!(math[0].line, 3);
        assert_eq!(math[0].source, "y");
    }

    #[test]
    fn ignores_an_unclosed_dollar() {
        let rows = rows(&["$x + 1", "2 * $3"]);
        assert!(row_math(&rows, None).is_empty());
    }

    #[test]
    fn inline_styles_survive_parsing() {
        let blocks = parse_blocks("a **b** *c* `d` $e$");
        let BlockNode::Paragraph(inline) = &blocks[0] else {
            panic!("expected a paragraph");
        };
        assert!(inline.iter().any(|node| node.bold));
        assert!(inline.iter().any(|node| node.italic));
        assert!(inline.iter().any(|node| node.code));
        assert!(inline.iter().any(|node| node.math == Some(MathStyle::Inline)));
    }
}
