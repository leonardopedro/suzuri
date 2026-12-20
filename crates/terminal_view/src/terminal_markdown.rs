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
    AnyElement, App, AppContext as _, FontWeight, Hsla, IntoElement, ParentElement, Pixels,
    SharedString, Styled, div, px, svg,
};
use math_render::{MathElement, MathStyle, MathTheme, PreparedMath};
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
/// `overlay` mode reads inline formulas out of plain rows; `mathed` mode also
/// reads display formulas, which take over a whole line.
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

/// The formulas of [`visible_row_math`] that replace only their own cells.
///
/// `overlay` mode draws inline formulas where they sit, but a display formula
/// owns its line; rendering that one is the extra `mathed` mode exists for.
pub fn visible_inline_math(content: &Content, cursor_line: Option<i32>) -> Vec<RowMath> {
    inline_math(&screen_rows(content), cursor_line)
}

/// [`visible_inline_math`] over rows that are already text.
pub fn inline_math(rows: &[String], cursor_line: Option<i32>) -> Vec<RowMath> {
    let mut math = row_math(rows, cursor_line);
    math.retain(|formula| formula.style == MathStyle::Inline);
    math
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
    /// Marks LaTeX that failed to render.
    pub error: Hsla,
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
    /// Keys of a bracketed citation group, with `text` holding the group as
    /// written for the fallback when a key does not resolve.
    citation: Option<Vec<SharedString>>,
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
            citation: None,
        }
    }

    fn same_style(&self, other: &Self) -> bool {
        self.bold == other.bold
            && self.italic == other.italic
            && self.strikethrough == other.strikethrough
            && self.code == other.code
            && self.link == other.link
            && self.math == other.math
            && self.citation.is_some() == other.citation.is_some()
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
/// Expands a mathed code tree into Markdown for display. A source that fails
/// to expand is shown raw, so a malformed directive never hides text.
fn expand_markdown(source: &str) -> String {
    if !source.contains('\\') && !source.contains('@') {
        return source.to_string();
    }
    match mathed_code_tree::expand(source, &mathed_code_tree::ExpandContext::default()) {
        Ok(trees) => trees.markdown_document().to_string(),
        Err(_) => source.to_string(),
    }
}

fn parse_blocks(source: &str) -> Vec<BlockNode> {
    let source = expand_markdown(source);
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


    for event in Parser::new_ext(&source, options) {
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
    for block in blocks.iter_mut() {
        let inline = match block {
            BlockNode::Paragraph(inline)
            | BlockNode::Heading { inline, .. }
            | BlockNode::ListItem { inline, .. } => inline,
            BlockNode::Code(_) | BlockNode::Rule => continue,
        };
        let mut split = Vec::new();
        for node in inline.drain(..) {
            split_inline_citations(node, &mut split);
        }
        *inline = split;
    }
    blocks
}

/// Parses a bracketed citation group `[@key]` or `[@a; @b]` into its keys.
/// Returns `None` for any bracketed text that is not a citation group, so
/// ordinary prose stays unchanged.
fn parse_citation_group(text: &str) -> Option<Vec<String>> {
    let inner = text.strip_prefix('[')?.strip_suffix(']')?;
    let mut keys = Vec::new();
    for part in inner.split(';') {
        let part = part.trim();
        let rest = part.strip_prefix("-@").or_else(|| part.strip_prefix('@'))?;
        let key_end = rest
            .find(|character: char| character.is_whitespace() || character == ',')
            .unwrap_or(rest.len());
        let key = rest[..key_end].trim_end_matches([
            ':', '.', '#', '$', '%', '&', '+', '?', '<', '>', '~', '/', '-',
        ]);
        let remainder = rest[key_end..].trim();
        if key.is_empty()
            || (!remainder.is_empty() && !remainder.starts_with(','))
            || !key.chars().all(|character| {
                character.is_ascii_alphanumeric()
                    || matches!(
                        character,
                        '_' | ':' | '.' | '#' | '$' | '%' | '&' | '-' | '+' | '?' | '<' | '>'
                            | '~' | '/'
                    )
            })
        {
            return None;
        }
        keys.push(key.to_string());
    }
    if keys.is_empty() { None } else { Some(keys) }
}

/// Splits one parsed text run around bracketed citation groups, so each group
/// can be formatted against the bibliography while the rest stays ordinary
/// text. Runs are already merged by style, which also joins a group that the
/// markdown parser emitted as several text events.
fn split_inline_citations(node: InlineNode, out: &mut Vec<InlineNode>) {
    if node.citation.is_some() || node.math.is_some() {
        out.push(node);
        return;
    }
    let text = node.text.to_string();
    let mut plain_start = 0usize;
    let mut search = 0usize;
    while let Some(open_rel) = text[search..].find('[') {
        let open = search + open_rel;
        let Some(close_rel) = text[open..].find(']') else {
            break;
        };
        let close = open + close_rel;
        let candidate = &text[open..=close];
        let Some(keys) = parse_citation_group(candidate) else {
            search = open + 1;
            continue;
        };
        if open > plain_start {
            let mut plain = node.clone();
            plain.text = SharedString::from(text[plain_start..open].to_string());
            out.push(plain);
        }
        let mut citation = node.clone();
        citation.text = SharedString::from(candidate.to_string());
        citation.citation = Some(keys.into_iter().map(SharedString::from).collect());
        out.push(citation);
        plain_start = close + 1;
        search = plain_start;
    }
    if plain_start < text.len() {
        let mut plain = node;
        plain.text = SharedString::from(text[plain_start..].to_string());
        out.push(plain);
    }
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

#[derive(Clone, PartialEq, Eq, Hash)]
struct PreparedMathKey {
    source: SharedString,
    style: MathStyle,
    font_size_bits: u32,
    color_bits: [u32; 4],
}

impl PreparedMathKey {
    fn new(source: SharedString, style: MathStyle, font_size: f32, color: Hsla) -> Self {
        Self {
            source,
            style,
            font_size_bits: font_size.to_bits(),
            color_bits: [
                color.h.to_bits(),
                color.s.to_bits(),
                color.l.to_bits(),
                color.a.to_bits(),
            ],
        }
    }
}

enum PreparedMathEntry {
    Pending,
    Ready(Arc<PreparedMath>),
    Failed,
}

#[derive(Default)]
struct MathCache {
    images: HashMap<(SharedString, MathStyle), MathEntry>,
    prepared: HashMap<PreparedMathKey, PreparedMathEntry>,
    /// Parsed sources, so a terminal that repaints for a blinking cursor does
    /// not re-parse every visible block each frame.
    blocks: HashMap<SharedString, Arc<Vec<BlockNode>>>,
    /// Formatted citations, keyed by the bracketed group as written. Only
    /// resolved groups are cached, so a library that finishes loading later
    /// still gets picked up on the next frame.
    citations: HashMap<SharedString, SharedString>,
}

impl gpui::Global for MathCache {}

fn prepared_math(
    source: &SharedString,
    style: MathStyle,
    font_size: f32,
    color: Hsla,
    cx: &mut App,
) -> Option<Arc<PreparedMath>> {
    let key = PreparedMathKey::new(source.clone(), style, font_size, color);
    let cached = cx.try_global::<MathCache>().and_then(|cache| {
        cache.prepared.get(&key).map(|entry| match entry {
            PreparedMathEntry::Ready(prepared) => Some(prepared.clone()),
            PreparedMathEntry::Pending | PreparedMathEntry::Failed => None,
        })
    });
    if let Some(cached) = cached {
        return cached;
    }
    if cx
        .try_global::<MathCache>()
        .is_some_and(|cache| cache.prepared.contains_key(&key))
    {
        return None;
    }
    cx.default_global::<MathCache>()
        .prepared
        .insert(key.clone(), PreparedMathEntry::Pending);
    let source_for_spawn = source.clone();
    let source_for_fallback = source.clone();
    let text_system = cx.text_system().clone();
    cx.spawn(async move |cx| {
        let theme = MathTheme {
            text_color: color,
            font_size,
        };
        let prepared = cx
            .background_spawn(async move {
                PreparedMath::prepare(&source_for_spawn, style, &theme, &text_system)
            })
            .await;
        cx.update(move |cx| {
            match prepared {
                Ok(prepared) => {
                    cx.global_mut::<MathCache>()
                        .prepared
                        .insert(key, PreparedMathEntry::Ready(Arc::new(prepared)));
                }
                Err(error) => {
                    log::debug!("terminal markdown: prepared math did not compile: {error:#}");
                    cx.global_mut::<MathCache>()
                        .prepared
                        .insert(key, PreparedMathEntry::Failed);
                    // SVG is the fallback for a formula the GPUI path cannot
                    // compile, so it is only requested when preparation fails.
                    request_math_render((source_for_fallback, style), cx);
                }
            }
            cx.refresh_windows();
        });
    })
    .detach();
    None
}

#[cfg(test)]
pub(crate) fn math_cache_initialized(cx: &App) -> bool {
    cx.try_global::<MathCache>().is_some()
}

/// KaTeX's own stylesheet sizes inline math at 1.21em; at 1:1 the math fonts
/// read as shrunken next to the terminal's monospace text.
const MATH_FONT_SCALE: f32 = 1.21;

/// Space a formula keeps from the rows around it, in ems of the terminal font.
/// A fraction that just fits the line would otherwise paint edge to edge
/// against its neighbours.
const ROW_MATH_CLEARANCE_EM: f32 = 0.1;

/// Where a formula's SVG fallback stands, without starting a render.
fn cached_math_entry(source: &SharedString, style: MathStyle, cx: &App) -> MathEntry {
    cx.try_global::<MathCache>()
        .and_then(|cache| cache.images.get(&(source.clone(), style)).cloned())
        .unwrap_or(MathEntry::Pending)
}

/// Where a formula's render stands, starting it the first time it is seen.
///
/// Parsing and typesetting a formula is far too slow to do while laying out a
/// frame, and the terminal repaints continuously, so the work happens on the
/// background executor and the source is drawn until it lands.
#[cfg(test)]
fn math_entry(source: &SharedString, style: MathStyle, cx: &mut App) -> MathEntry {
    let key = (source.clone(), style);
    let cached = cx
        .try_global::<MathCache>()
        .and_then(|cache| cache.images.get(&key).cloned());

    match cached {
        Some(entry) => entry,
        None => {
            request_math_render(key, cx);
            MathEntry::Pending
        }
    }
}

/// The LaTeX source drawn where its formula is still rendering or cannot be.
///
/// A failure is underlined in the error color: left as plain text it reads as
/// a formula that silently did not render, with no hint that the LaTeX is
/// wrong.
fn source_fallback(source: SharedString, entry: &MathEntry, style: &BlockStyle) -> AnyElement {
    let text = div().child(source);
    match entry {
        MathEntry::Failed => text
            .text_color(style.error)
            .text_decoration_1()
            .text_decoration_wavy(),
        _ => text.text_color(style.muted),
    }
    .into_any_element()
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

/// Builds the element for one block, at the height its content needs.
///
/// The caller lays it out to learn that height, since markdown wraps and a
/// formula is taller than a line: the rows the block is drawn over only know
/// how many lines the source was. It then paints the block over as many rows
/// as the content asked for, instead of the cells underneath.
pub fn block_content(block: &FencedBlock, style: &BlockStyle, cx: &mut App) -> AnyElement {
    let mut container = div()
        .flex()
        .flex_col()
        .gap_1()
        .p_2()
        .w_full()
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
        if let Some(keys) = &node.citation {
            row = row.child(render_citation(&node.text, keys, style, cx));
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

/// Formats one bracketed citation group against the workspace bibliography,
/// caching the result once every key resolves. An unresolved group keeps its
/// source text, matching the way unresolved formulas keep their LaTeX.
fn render_citation(
    source: &SharedString,
    keys: &[SharedString],
    style: &BlockStyle,
    cx: &mut App,
) -> AnyElement {
    let cached = cx
        .try_global::<MathCache>()
        .and_then(|cache| cache.citations.get(source).cloned());
    let text = match cached {
        Some(text) => text,
        None => match format_citation(keys, cx) {
            Some(text) => {
                cx.default_global::<MathCache>()
                    .citations
                    .insert(source.clone(), text.clone());
                text
            }
            None => source.clone(),
        },
    };
    div()
        .child(text)
        .text_color(style.text)
        .into_any_element()
}

fn format_citation(keys: &[SharedString], cx: &mut App) -> Option<SharedString> {
    let bibliography = citations::Bibliography::global(cx);
    let (csl_style, _) = citations::style_or_default(citations::DEFAULT_STYLE)?;
    let bibliography_ref = bibliography.read(cx);
    let items = keys
        .iter()
        .map(|key| {
            Some(citations::CiteItem {
                entry: bibliography_ref.entry_for_rendering(key)?,
                locator: None,
                form: citations::CiteForm::Normal,
            })
        })
        .collect::<Option<Vec<_>>>()?;
    let mut rendered = citations::render_document(std::slice::from_ref(&items), &csl_style);
    rendered.citations.pop().map(SharedString::from)
}

fn render_math(
    source: &SharedString,
    math_style: MathStyle,
    style: &BlockStyle,
    cx: &mut App,
) -> AnyElement {
    let em = style.font_size * MATH_FONT_SCALE;
    if let Some(prepared) = prepared_math(source, math_style, em, style.text, cx) {
        let width = px(prepared.width_em * em);
        let height = px(prepared.total_height_em() * em);
        let depth = prepared.depth_em * em;
        let mut formula = div().h(height).w(width).relative();
        // Inline math is laid out in a baseline-aligned text row, and the
        // formula's box is the whole ascent+descent, so shifting it down by
        // its depth puts the formula's own baseline on the row's. A display
        // formula is a line of its own with no baseline to meet: the shift
        // would only carry its bottom `depth` past its box and over the block
        // below. (The offset does not affect layout, so that overflow is
        // drawn, not clipped.)
        if matches!(math_style, MathStyle::Inline) {
            formula = formula.top(px(depth));
        }
        return formula
            .child(MathElement::new(prepared, em, style.text).into_any_element())
            .into_any_element();
    }

    let entry = cached_math_entry(source, math_style, cx);
    let image = match &entry {
        MathEntry::Ready(image) => image,
        _ => return source_fallback(source.clone(), &entry, style),
    };

    let width = px(image.width_em * em);
    let height = px(image.total_height_em * em);
    let depth = image.depth_em * em;
    let mut formula = div().h(height).w(width).relative();
    if matches!(math_style, MathStyle::Inline) {
        formula = formula.top(px(depth));
    }
    formula
        .child(
            svg()
                .data(&image.svg)
                .w(width)
                .h(height)
                .text_color(style.text)
                .into_any_element(),
        )
        .into_any_element()
}

/// Extra height, in pixels, each visible row needs beyond one line.
///
/// A formula is drawn at its natural size, so a fraction or a matrix is taller
/// than the line it sits on. Only a formula that has finished rendering can be
/// measured; one still rendering or failed draws as text and fits its row.
/// Formulas wider than their source are scaled down, which shortens them too.
pub fn row_growth(
    math: &[RowMath],
    line_height: Pixels,
    font_size: f32,
    cell_width: Pixels,
    screen_lines: usize,
    cx: &App,
) -> Vec<f32> {
    let mut growth = vec![0.0; screen_lines];
    let Some(cache) = cx.try_global::<MathCache>() else {
        return growth;
    };

    for formula in math {
        let source = SharedString::from(formula.source.clone());
        let key = (source.clone(), formula.style);
        let prepared = cache.prepared.iter().find_map(|(prepared_key, entry)| {
            if prepared_key.source == source && prepared_key.style == formula.style {
                match entry {
                    PreparedMathEntry::Ready(prepared) => {
                        Some((prepared.width_em, prepared.total_height_em()))
                    }
                    PreparedMathEntry::Pending | PreparedMathEntry::Failed => None,
                }
            } else {
                None
            }
        });
        let metrics = prepared.or_else(|| match cache.images.get(&key) {
            Some(MathEntry::Ready(image)) => Some((image.width_em, image.total_height_em)),
            _ => None,
        });
        let Some((width_em, total_height_em)) = metrics else {
            continue;
        };
        let mut em = font_size * MATH_FONT_SCALE;
        let span_width = f32::from(cell_width) * (formula.end_column - formula.start_column) as f32;
        if width_em > 0.0 && width_em * em > span_width {
            em = span_width / width_em;
        }
        let needed = total_height_em * em + font_size * ROW_MATH_CLEARANCE_EM;
        if let Some(slot) = growth.get_mut(formula.line) {
            *slot = slot.max(needed - f32::from(line_height));
        }
    }

    growth
}

/// Extra height, in pixels, a fenced block needs beyond the rows it covers.
///
/// The rows come from the grid, one per source line, but the rendered markdown
/// is taller when a paragraph wraps or a formula takes more than a line, so a
/// block can need more room than its source's rows give it.
pub fn block_growth(content_height: Pixels, spanned_rows: usize, line_height: Pixels) -> f32 {
    (f32::from(content_height) - spanned_rows as f32 * f32::from(line_height)).max(0.0)
}

/// Whether a selection over these rows shows the source they hold.
///
/// A block or formula is drawn over the rows its source occupies, which would
/// hide both the text and the selection highlight. Selecting those rows gives
/// the source back, the same way the cursor's own row stays raw.
pub fn selection_reveals(
    selection_lines: Option<(i32, i32)>,
    first_line: i32,
    last_line: i32,
) -> bool {
    selection_lines.is_some_and(|(start, end)| start <= last_line && first_line <= end)
}

/// Where each screen row is painted.
///
/// A row is one line high unless a formula on it is taller. The extra height is
/// taken from the rows above: everything before a grown row moves up, so the
/// rows below keep their place and the bottom of the terminal stays where the
/// grid puts it. The top row is clipped by however much the visible rows grew
/// in total.
#[derive(Clone, Debug, Default)]
pub struct RowTops {
    /// Top of the first screen row before any growth, in window coordinates.
    origin: Pixels,
    line_height: Pixels,
    /// Extra height per screen row, from [`row_growth`].
    growth: Vec<f32>,
    total: Pixels,
}

impl RowTops {
    pub fn new(origin: Pixels, line_height: Pixels, growth: Vec<f32>) -> Self {
        let total = px(growth.iter().sum::<f32>());
        Self {
            origin,
            line_height,
            growth,
            total,
        }
    }

    pub fn line_height(&self) -> Pixels {
        self.line_height
    }

    pub fn is_uniform(&self) -> bool {
        self.growth.iter().all(|extra| *extra <= 0.0)
    }

    fn extra(&self, line: i32) -> f32 {
        usize::try_from(line)
            .ok()
            .and_then(|line| self.growth.get(line))
            .copied()
            .unwrap_or(0.0)
    }

    fn extra_before(&self, line: i32) -> f32 {
        let end = usize::try_from(line).unwrap_or(0).min(self.growth.len());
        self.growth[..end].iter().sum()
    }

    /// Top of the row itself, which is its text box minus half its growth.
    pub fn top_offset(&self, line: i32) -> Pixels {
        px(line as f32 * f32::from(self.line_height)) - self.total + px(self.extra_before(line))
    }

    /// Top of the row's text box. Text stays one line high and is centered in
    /// the extra space a formula made.
    pub fn text_offset(&self, line: i32) -> Pixels {
        self.top_offset(line) + px(self.extra(line) / 2.0)
    }

    pub fn height(&self, line: i32) -> Pixels {
        self.line_height + px(self.extra(line))
    }

    /// The same vertical position expressed on the uniform row grid, which is
    /// how the terminal core maps a pointer position to a cell.
    pub fn uniform_y(&self, y: Pixels) -> Pixels {
        if self.is_uniform() {
            return y;
        }

        let mut top = self.origin - self.total;
        for (line, extra) in self.growth.iter().enumerate() {
            let height = self.line_height + px(*extra);
            if y < top + height {
                // A tall row's extra space has no row of its own, so the
                // position inside it is scaled onto the row's one-line box.
                let within = (y - top).max(px(0.)) * (self.line_height / height);
                return self.origin + px(line as f32 * f32::from(self.line_height)) + within;
            }
            top += height;
        }

        self.origin + px(self.growth.len() as f32 * f32::from(self.line_height))
    }
}

/// Draws one plain-row formula inside the cells its source occupied.
///
/// `row_height` is the row's full height, which a tall formula grows, and
/// `baseline` is the text baseline inside it. An inline formula is shifted so
/// its own baseline lands there, otherwise it would sit a few pixels above the
/// prose around it. A display formula owns its line, so it is centered in the
/// row instead.
pub fn row_math_overlay(
    math: &RowMath,
    style: &BlockStyle,
    width: Pixels,
    row_height: Pixels,
    baseline: Pixels,
    cx: &mut App,
) -> AnyElement {
    let source = SharedString::from(math.source.clone());
    let natural_em = style.font_size * MATH_FONT_SCALE;
    let natural_prepared = prepared_math(&source, math.style, natural_em, style.text, cx);
    let entry = cached_math_entry(&source, math.style, cx);
    let metrics = natural_prepared
        .as_ref()
        .map(|prepared| {
            (
                prepared.width_em,
                prepared.total_height_em(),
                prepared.depth_em,
            )
        })
        .or_else(|| match &entry {
            MathEntry::Ready(image) => {
                Some((image.width_em, image.total_height_em, image.depth_em))
            }
            _ => None,
        });
    let source_fallback_formula = || {
        div()
            .absolute()
            .top_0()
            .left_0()
            .child(source_fallback(source.clone(), &entry, style))
            .into_any_element()
    };
    let formula = match metrics {
        Some((width_em, total_height_em, depth_em)) => {
            let mut em = natural_em;
            if width_em > 0.0 && width_em * em > f32::from(width) {
                // At its natural size the formula would paint over the cells
                // after the source it replaces.
                em = f32::from(width) / width_em;
            }
            let height = total_height_em * em;
            let depth = depth_em * em;
            let prepared = if (em - natural_em).abs() < f32::EPSILON {
                natural_prepared
            } else {
                prepared_math(&source, math.style, em, style.text, cx)
            };
            let top = match math.style {
                MathStyle::Inline => {
                    let baseline_offset = match &prepared {
                        Some(prepared) => prepared.baseline_offset(em),
                        None => px(height - depth),
                    };
                    baseline - baseline_offset
                }
                MathStyle::Display => (row_height - px(height)) / 2.0,
            };
            let content = match (prepared, &entry) {
                (Some(prepared), _) => {
                    MathElement::new(prepared, em, style.text).into_any_element()
                }
                (None, MathEntry::Ready(image)) => svg()
                    .data(&image.svg)
                    .w(px(width_em * em))
                    .h(px(height))
                    .text_color(style.text)
                    .into_any_element(),
                (None, _) => return source_fallback_formula(),
            };
            div()
                .absolute()
                .top(top)
                .left_0()
                .h(px(height))
                .w(px(width_em * em))
                .child(content)
                .into_any_element()
        }
        None => source_fallback_formula(),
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

/// How many commands the list shows at once.
const MATH_COMPLETION_LIMIT: usize = 8;

/// The command being typed at the cursor, and what could finish it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MathCompletion {
    /// The partial command as typed, backslash included.
    pub fragment: String,
    /// Commands that start with it.
    pub candidates: Vec<&'static str>,
}

impl MathCompletion {
    /// What accepting `candidate` has to type into the prompt.
    pub fn remainder<'a>(&self, candidate: &'a str) -> Option<&'a str> {
        candidate.strip_prefix(&self.fragment)
    }
}

/// What a formula being typed at `cursor` could become.
///
/// A command only completes inside `$…$` on the cursor's own row: outside math
/// a backslash belongs to the shell, which completes paths of its own.
pub fn math_completion(rows: &[String], cursor: (i32, usize)) -> Option<MathCompletion> {
    let (line, column) = cursor;
    let line = usize::try_from(line).ok()?;
    let typed: String = rows.get(line)?.chars().take(column).collect();

    let fragment = typed.get(typed.rfind('\\')?..)?;
    let name = fragment.strip_prefix('\\')?;
    if name.is_empty() || name.len() > 16 || !name.chars().all(|c| c.is_ascii_alphabetic()) {
        return None;
    }
    // The whole row is scanned, fragment included: an opening `$` is only an
    // opener because of what was typed after it.
    if !inside_math(&typed) {
        return None;
    }

    let candidates: Vec<&'static str> = mathed_code_tree::LATEX_COMMANDS
        .iter()
        .copied()
        .filter(|command| command.len() > fragment.len() && command.starts_with(fragment))
        .take(MATH_COMPLETION_LIMIT)
        .collect();
    if candidates.is_empty() {
        return None;
    }

    Some(MathCompletion {
        fragment: fragment.to_owned(),
        candidates,
    })
}

/// Whether `typed` ends inside a formula.
///
/// Opening uses the renderer's rule: a `$` only opens math when something that
/// is not a space follows it, which keeps a shell prompt's `$` out of the
/// count. `$$` opens display math as one delimiter rather than two.
fn inside_math(typed: &str) -> bool {
    let characters: Vec<char> = typed.chars().collect();
    let mut open = false;
    let mut index = 0;

    while index < characters.len() {
        match characters[index] {
            '\\' => index += 2,
            '$' => {
                let next = if characters.get(index + 1) == Some(&'$') {
                    index + 2
                } else {
                    index + 1
                };
                open = if open {
                    false
                } else {
                    characters
                        .get(next)
                        .is_some_and(|character| !character.is_whitespace())
                };
                index = next;
            }
            _ => index += 1,
        }
    }

    open
}

/// The commands a formula being typed could become, drawn beside the cursor
/// with `selected` highlighted.
pub fn completion_popup(
    completion: &MathCompletion,
    selected: usize,
    style: &BlockStyle,
) -> AnyElement {
    let mut list = div()
        .flex()
        .flex_col()
        .p_1()
        .rounded_sm()
        .border_1()
        .border_color(style.muted)
        .bg(style.code_background)
        .font_family(style.mono_family.clone())
        .text_size(px(style.font_size))
        .text_color(style.text);

    for (index, command) in completion.candidates.iter().enumerate() {
        let mut row = div().px_1().child(SharedString::from(*command));
        if index == selected {
            row = row.bg(style.accent).text_color(style.background);
        }
        list = list.child(row);
    }

    list.into_any_element()
}

/// A pending ASCII-to-Unicode completion at the cursor.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MathGlyphPreview {
    /// Cursor row and column the preview was computed for.
    pub cursor: (i32, usize),
    /// How many cells the typed ASCII run covers.
    pub run_columns: usize,
    /// The glyph committed by Tab or Space.
    pub glyph: String,
    /// The ASCII run that the commit replaces.
    pub ascii: String,
}

/// The glyph a run being typed inside math would commit to.
///
/// Uses the terminal's own opening rule so a shell prompt's `$` does not
/// count as math.
pub fn math_glyph_preview(
    rows: &[String],
    cursor: (i32, usize),
) -> Option<MathGlyphPreview> {
    let (line, column) = cursor;
    let line = usize::try_from(line).ok()?;
    let typed: String = rows.get(line)?.chars().take(column).collect();
    if !inside_math(&typed) {
        return None;
    }
    let bytes = typed.as_bytes();
    let mut start = bytes.len();
    while start > 0 && mathed_code_tree::is_run_char(bytes[start - 1] as char) {
        start -= 1;
    }
    let run = &typed[start..];
    if run.is_empty() {
        return None;
    }
    let entry = mathed_code_tree::completion_entry_for_run(run)?;
    Some(MathGlyphPreview {
        cursor,
        run_columns: run.chars().count(),
        glyph: entry.glyph.to_string(),
        ascii: run.to_string(),
    })
}

/// The IME-style underlined preview drawn at the cursor.
pub fn glyph_preview(preview: &MathGlyphPreview, style: &BlockStyle) -> AnyElement {
    div()
        .underline()
        .font_family(style.mono_family.clone())
        .text_size(px(style.font_size))
        .text_color(style.text)
        .child(SharedString::from(preview.glyph.clone()))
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
    fn a_mathed_block_renders_expanded_markdown() {
        let blocks = parse_blocks(r"\def{name}{Suzuri}\var{name}");

        let BlockNode::Paragraph(inline) = &blocks[0] else {
            panic!("expected a paragraph");
        };
        assert_eq!(inline.len(), 1);
        assert_eq!(inline[0].text.as_ref(), "Suzuri");
    }

    #[test]
    fn a_mathed_block_that_fails_to_expand_stays_raw() {
        let blocks = parse_blocks(r"\var{missing}");

        let BlockNode::Paragraph(inline) = &blocks[0] else {
            panic!("expected a paragraph");
        };
        assert_eq!(inline[0].text.as_ref(), r"\var{missing}");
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
            cx.update(|cx| matches!(
                math_entry(&source, MathStyle::Inline, cx),
                MathEntry::Pending
            )),
            "the first draw must not wait for RaTeX"
        );
        cx.run_until_parked();
        assert!(
            cx.update(|cx| matches!(
                math_entry(&source, MathStyle::Inline, cx),
                MathEntry::Ready(_)
            )),
            "the background render must be cached for the next frame"
        );
    }

    #[gpui::test]
    fn prepared_math_is_cached_in_the_background(cx: &mut gpui::TestAppContext) {
        let source = SharedString::from("\\frac{1}{2}");
        let color = gpui::black();
        let font_size = 16.0;
        cx.update(|cx| {
            assert!(
                prepared_math(&source, MathStyle::Inline, font_size, color, cx).is_none(),
                "the first request must not block on compile"
            );
        });
        cx.run_until_parked();
        cx.update(|cx| {
            let key = PreparedMathKey::new(source.clone(), MathStyle::Inline, font_size, color);
            let cache = cx.global::<MathCache>();
            let Some(PreparedMathEntry::Ready(prepared)) = cache.prepared.get(&key) else {
                panic!("prepared math should be cached after the background compile");
            };
            assert!(!prepared.quads.is_empty(), "fraction bar should be cached");
            assert_eq!(
                prepared.baseline_offset(font_size),
                gpui::px(prepared.height_em * font_size)
            );
            let first = prepared_math(&source, MathStyle::Inline, font_size, color, cx)
                .expect("a ready entry should be returned");
            let second = prepared_math(&source, MathStyle::Inline, font_size, color, cx)
                .expect("a cache hit should be returned");
            assert!(Arc::ptr_eq(&first, &second), "prepared math should be reused");
            assert!(
                cx.global::<MathCache>().images.is_empty(),
                "a formula that prepared must not also render SVG"
            );
        });
    }

    #[gpui::test]
    fn row_growth_uses_prepared_math_without_svg(cx: &mut gpui::TestAppContext) {
        let source = SharedString::from("\\frac{a}{b}");
        let color = gpui::black();
        let font_size = 14.0;
        cx.update(|cx| {
            prepared_math(
                &source,
                MathStyle::Display,
                font_size * MATH_FONT_SCALE,
                color,
                cx,
            );
        });
        cx.run_until_parked();
        cx.update(|cx| {
            assert!(
                cx.global::<MathCache>().images.is_empty(),
                "a prepared formula must not need an SVG entry to grow its row"
            );
            let math = vec![RowMath {
                line: 0,
                start_column: 0,
                end_column: 10,
                source: source.to_string(),
                style: MathStyle::Display,
            }];
            let growth = row_growth(&math, px(20.0), font_size, px(8.0), 2, cx);
            assert!(growth[0] > 0.0, "a prepared fraction must grow its row");
            assert_eq!(growth[1], 0.0);
        });
    }

    #[gpui::test]
    fn a_formula_that_cannot_render_is_reported(cx: &mut gpui::TestAppContext) {
        let source = SharedString::from("\\notacommand{x}");
        cx.update(|cx| {
            math_entry(&source, MathStyle::Inline, cx);
        });
        cx.run_until_parked();
        assert!(
            cx.update(|cx| matches!(
                math_entry(&source, MathStyle::Inline, cx),
                MathEntry::Failed
            )),
            "a formula RaTeX rejects must be distinguished from one still rendering"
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

    #[gpui::test]
    fn a_tall_formula_grows_its_row(cx: &mut gpui::TestAppContext) {
        let source = "\\frac{a}{b}";
        cx.update(|cx| {
            cx.default_global::<MathCache>().images.insert(
                (SharedString::from(source), MathStyle::Display),
                MathEntry::Ready(Arc::new(MathImage {
                    svg: Arc::from(&b""[..]),
                    width_em: 2.0,
                    total_height_em: 3.0,
                    depth_em: 0.5,
                })),
            );
        });

        let rows = rows(&["$$\\frac{a}{b}$$", "plain"]);
        let math = row_math(&rows, None);
        let growth = cx.update(|cx| row_growth(&math, px(20.0), 14.0, px(8.0), 2, cx));

        let needed = 3.0 * 14.0 * MATH_FONT_SCALE + 14.0 * ROW_MATH_CLEARANCE_EM - 20.0;
        assert!((growth[0] - needed).abs() < 0.01);
        assert_eq!(growth[1], 0.0);
    }

    #[test]
    fn completes_a_command_inside_a_formula() {
        // The prompt's own `$` is followed by a space, so it opens nothing.
        let rows = rows(&["~ $ echo \"$\\fra", "no math here"]);
        let column = rows[0].chars().count();

        let completion = math_completion(&rows, (0, column)).expect("a partial command completes");
        assert_eq!(completion.fragment, "\\fra");
        assert!(completion.candidates.contains(&"\\frac"));
        assert_eq!(completion.remainder("\\frac"), Some("c"));
    }

    #[test]
    fn a_backslash_outside_math_belongs_to_the_shell() {
        let rows = rows(&["ls \\fra", "$x$ then \\fra", "\\$x\\$ \\fra"]);
        let column = rows[0].chars().count();

        assert!(math_completion(&rows, (0, column)).is_none());
        assert!(math_completion(&rows, (1, column)).is_none());
        assert!(math_completion(&rows, (2, column)).is_none());
    }

    #[test]
    fn display_math_completes_too() {
        let rows = rows(&["typing $$\\fra"]);
        let column = rows[0].chars().count();

        let completion = math_completion(&rows, (0, column)).expect("display math completes");
        assert_eq!(completion.fragment, "\\fra");
    }

    #[test]
    fn an_unknown_command_offers_nothing() {
        let rows = rows(&["$\\zzz"]);
        let column = rows[0].chars().count();
        assert!(math_completion(&rows, (0, column)).is_none());
    }

    #[test]
    fn glyph_preview_fires_only_inside_math() {
        let rows = rows(&["~ $ echo \"$->", "ls ->", "$-"]);
        let column = rows[0].chars().count();
        let preview = math_glyph_preview(&rows, (0, column)).expect("arrow completes");
        assert_eq!(preview.ascii, "->");
        assert_eq!(preview.glyph, "→");
        assert_eq!(preview.run_columns, 2);

        let shell = rows[1].chars().count();
        assert!(math_glyph_preview(&rows, (1, shell)).is_none());
        let open = rows[2].chars().count();
        assert!(math_glyph_preview(&rows, (2, open)).is_none());
    }

    #[test]
    fn glyph_preview_rejects_ambiguous_and_unknown_runs() {
        let rows = rows(&["$ \\subs", "$ \\alphabet", "$ #"]);
        for (line, row) in rows.iter().enumerate() {
            let column = row.chars().count();
            assert!(math_glyph_preview(&rows, (line as i32, column)).is_none());
        }
    }

    #[test]
    fn a_complete_command_is_not_offered_again() {
        let rows = rows(&["$\\frac"]);
        let column = rows[0].chars().count();
        assert!(math_completion(&rows, (0, column)).is_none());
    }

    #[test]
    fn a_block_taller_than_its_rows_asks_for_the_difference() {
        assert_eq!(block_growth(px(100.0), 3, px(20.0)), 40.0);
        assert_eq!(block_growth(px(40.0), 3, px(20.0)), 0.0);
    }

    #[test]
    fn rows_above_a_grown_row_move_up() {
        let rows = RowTops::new(px(100.0), px(20.0), vec![0.0, 10.0, 0.0]);

        // The extra height is taken from above: the first row clips by the
        // total growth and the last row keeps the place the grid gives it.
        assert_eq!(rows.top_offset(0), px(-10.0));
        assert_eq!(rows.top_offset(1), px(10.0));
        assert_eq!(rows.text_offset(1), px(15.0));
        assert_eq!(rows.height(1), px(30.0));
        assert_eq!(rows.top_offset(2), px(40.0));
        assert_eq!(rows.top_offset(2) + rows.height(2), px(60.0));
    }

    #[test]
    fn a_painted_position_maps_back_to_its_row() {
        let rows = RowTops::new(px(100.0), px(20.0), vec![0.0, 10.0, 0.0]);

        // The tall row's extra space has no row of its own: a position inside
        // it is scaled back onto the row's one-line box.
        assert_eq!(rows.uniform_y(px(110.0)), px(120.0));
        assert_eq!(rows.uniform_y(px(125.0)), px(130.0));
        assert_eq!(rows.uniform_y(px(145.0)), px(145.0));
        assert_eq!(rows.uniform_y(px(100.0)), px(110.0));
    }

    #[test]
    fn overlay_mode_reads_only_inline_math() {
        let rows = rows(&["energy $E=mc^2$ here", "  $$x^2$$"]);
        let math = inline_math(&rows, None);
        assert_eq!(math.len(), 1);
        assert_eq!(math[0].source, "E=mc^2");
        assert_eq!(math[0].style, MathStyle::Inline);

        // `mathed` also takes the display formula on the second row.
        assert_eq!(row_math(&rows, None).len(), 2);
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

    #[test]
    fn recognizes_citation_groups_in_inline_text() {
        let blocks = parse_blocks("see [@smith2020] and [@a; @b], not [prose] or [@bad key]");
        let BlockNode::Paragraph(inline) = &blocks[0] else {
            panic!("expected a paragraph");
        };
        let citations: Vec<(String, Vec<String>)> = inline
            .iter()
            .filter_map(|node| {
                let keys = node.citation.as_ref()?;
                Some((
                    node.text.to_string(),
                    keys.iter().map(|key| key.to_string()).collect(),
                ))
            })
            .collect();
        assert_eq!(citations.len(), 2, "{citations:?}");
        assert_eq!(citations[0], ("[@smith2020]".to_string(), vec!["smith2020".to_string()]));
        assert_eq!(
            citations[1],
            (
                "[@a; @b]".to_string(),
                vec!["a".to_string(), "b".to_string()]
            )
        );
        assert!(
            inline
                .iter()
                .any(|node| !node.citation.is_some() && node.text.contains("[prose]")),
            "text that is not a citation group stays plain"
        );
    }

    #[gpui::test]
    async fn formats_a_citation_group_from_the_bibliography(cx: &mut gpui::TestAppContext) {
        use project::{FakeFs, Project};
        use serde_json::json;
        use settings::SettingsStore;

        cx.update(|cx| {
            let settings = SettingsStore::test(cx);
            cx.set_global(settings);
        });
        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(
            "/vault",
            json!({
                "refs": {
                    "refs.bib": "@article{smith2020,\n  title = {A Study},\n  author = {Smith, Jane},\n  date = {2020},\n}\n"
                }
            }),
        )
        .await;
        let project = Project::test(fs, ["/vault".as_ref()], cx).await;
        cx.update(|cx| {
            let bibliography = citations::Bibliography::global(cx);
            citations::Bibliography::ensure_project(&bibliography, &project, cx);
        });
        cx.run_until_parked();

        let formatted = cx
            .update(|cx| format_citation(&[SharedString::from("smith2020")], cx))
            .expect("a known key formats through hayagriva");
        assert!(formatted.contains("Smith"), "formatted citation: {formatted}");
        assert!(formatted.contains("2020"), "formatted citation: {formatted}");
        assert!(
            cx.update(|cx| format_citation(&[SharedString::from("missing2020")], cx))
                .is_none(),
            "an unknown key keeps its source text"
        );
    }

    #[test]
    fn a_selection_reveals_the_rows_it_covers() {
        // Rows 5 to 6 of a formula that sits on row 5 alone.
        assert!(selection_reveals(Some((5, 6)), 5, 5));
        // A block that opens above the selection still shows its source.
        assert!(selection_reveals(Some((4, 4)), 2, 6));
        // Rows the selection misses keep their overlay.
        assert!(!selection_reveals(Some((0, 1)), 2, 6));
        // A click leaves no selection, so nothing is uncovered.
        assert!(!selection_reveals(None, 2, 6));
    }
}
