//! Tier-0 CPU L10 Stage C renderer.
//!
//! Decodes the same `l10` fenced declarations and L9 TLV frames as the GPUI
//! host, mounts `Kind::{Panel, Label, Button, Math}` through `host_protocol`,
//! and paints the closed tree into an RGBA bitmap that the document view
//! blends as an image block. Formulas use the Tier-0 RaTeX CPU rasterizer, so
//! this path needs no GPUI, GPU, or font files.

use std::collections::BTreeMap;
use std::ops::Range;

use host_protocol::{
    Element, Kind, L10Content, L10Stream, Message, Mount, NodeId, Policy, RingLayout, host_policy,
    parse_l10_content, parse_l10_info,
};

use crate::math_cpu::{FormulaStyle, MathBlock, MathCache, MathPlacement, RenderedFormula};
use crate::surface::{Color, CpuSurface};
use crate::text::{cell_width, draw_text, TextScale};
use crate::tiles::Rect;
use crate::terminal_region::is_hazard;
use crate::view::{PADDING, ViewColors};

/// Card fill behind a mounted L10 tree body.
pub const L10_CARD_BACKGROUND: Color = Color {
    r: 248,
    g: 248,
    b: 245,
    a: 255,
};
/// Border around the L10 card and its buttons.
pub const L10_BORDER: Color = Color {
    r: 150,
    g: 150,
    b: 145,
    a: 255,
};
/// Fill of an L10 button.
pub const L10_BUTTON_BACKGROUND: Color = Color {
    r: 228,
    g: 228,
    b: 222,
    a: 255,
};
/// Background of the inline refusal diagnostic.
pub const L10_REFUSAL_BACKGROUND: Color = Color {
    r: 227,
    g: 160,
    b: 8,
    a: 255,
};
/// Ink on the refusal diagnostic.
pub const L10_REFUSAL_TEXT: Color = Color {
    r: 26,
    g: 26,
    b: 26,
    a: 255,
};
/// Largest L10 block bitmap height; a hostile or runaway tree is clipped.
pub const MAX_L10_BLOCK_HEIGHT: u32 = 4096;

/// One parsed `l10` fenced block in the document.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct L10BlockSpec {
    pub source: Range<usize>,
    pub first_line: usize,
    pub last_line: usize,
    pub module: String,
    pub rolled_up: bool,
    pub content: L10Content,
}

/// Hit box of an L10 button inside its rendered image block, in block pixels.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct L10ButtonRect {
    pub id: NodeId,
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
}

/// Host state for one L10 block: the protocol session and the last refusal.
#[derive(Default)]
pub struct L10BlockState {
    stream: Option<L10Stream>,
    refusal: Option<String>,
    last_clicked_button: Option<NodeId>,
}

impl L10BlockState {
    fn stream_mut(&mut self) -> &mut L10Stream {
        self.stream.get_or_insert_with(L10Stream::detached)
    }
}

/// L10 blocks in document order plus the retained session state keyed by the
/// opening fence byte offset.
#[derive(Default)]
pub struct L10HostState {
    blocks: BTreeMap<usize, L10BlockState>,
}

impl L10HostState {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn state(&self, key: usize) -> Option<&L10BlockState> {
        self.blocks.get(&key)
    }

    pub fn state_mut(&mut self, key: usize) -> &mut L10BlockState {
        self.blocks.entry(key).or_default()
    }

    pub fn mount(&self, key: usize) -> Option<&Mount> {
        self.blocks.get(&key).and_then(|state| {
            state
                .stream
                .as_ref()
                .and_then(|stream| stream.mount.as_ref())
        })
    }

    pub fn refusal(&self, key: usize) -> Option<&str> {
        self.blocks
            .get(&key)
            .and_then(|state| state.refusal.as_deref())
    }

    /// Store a transport-level refusal for the block at `key` while keeping
    /// the existing mount.
    pub fn refuse(&mut self, key: usize, message: String) {
        self.state_mut(key).refusal = Some(message);
    }

    pub fn last_clicked_button(&self, key: usize) -> Option<NodeId> {
        self.blocks
            .get(&key)
            .and_then(|state| state.last_clicked_button)
    }

    /// Drop session state for blocks that no longer exist in the document.
    pub(crate) fn retain_keys(&mut self, keys: &[usize]) {
        self.blocks.retain(|key, _| keys.contains(key));
    }
}

/// One closed fenced code block found in the document.
pub(crate) struct FencedBlock<'a> {
    pub info: &'a str,
    pub body: &'a str,
    pub source: Range<usize>,
    pub first_line: usize,
    pub last_line: usize,
}

/// Find every closed fenced code block in document order. An opening fence
/// inside another fence is part of that fence's body, not a new block.
pub(crate) fn fenced_blocks(text: &str) -> Vec<FencedBlock<'_>> {
    let mut blocks = Vec::new();
    let mut lines = Vec::new();
    let mut line_start = 0usize;
    for line in text.split('\n') {
        let line_end = line_start + line.len();
        lines.push((line_start, line_end, line));
        line_start = line_end + 1;
    }
    let mut index = 0usize;
    while index < lines.len() {
        let (start, _, line) = lines[index];
        let trimmed = line.trim_start();
        let Some(fence_char) = trimmed.chars().next().filter(|c| *c == '`' || *c == '~') else {
            index += 1;
            continue;
        };
        let fence_len = trimmed.chars().take_while(|c| *c == fence_char).count();
        if fence_len < 3 {
            index += 1;
            continue;
        }
        let info = trimmed[fence_len..].trim_start();
        let body_start = index + 1;
        let mut closing = body_start;
        let mut closed = false;
        while closing < lines.len() {
            if closes_fence(lines[closing].2, fence_char, fence_len) {
                closed = true;
                break;
            }
            closing += 1;
        }
        if !closed {
            index += 1;
            continue;
        }
        let end = lines
            .get(closing)
            .map(|(_, line_end, _)| *line_end)
            .unwrap_or(start);
        let body = text
            .get(lines.get(body_start).map_or(end, |(offset, _, _)| *offset)..lines[closing].0)
            .unwrap_or("");
        blocks.push(FencedBlock {
            info,
            body,
            source: start..end,
            first_line: index,
            last_line: closing,
        });
        index = closing + 1;
    }
    blocks
}

fn closes_fence(line: &str, fence_char: char, fence_len: usize) -> bool {
    let trimmed = line.trim();
    trimmed.len() >= fence_len && trimmed.chars().all(|c| c == fence_char)
}

/// Find `l10` fenced blocks in document order. Other fenced blocks are skipped
/// as a whole so an example ` ```l10 ` inside a code fence is not mounted.
pub fn l10_blocks_from_document(text: &str) -> Vec<L10BlockSpec> {
    fenced_blocks(text)
        .into_iter()
        .filter_map(|fenced| {
            let spec = parse_l10_info(fenced.info)?;
            Some(L10BlockSpec {
                source: fenced.source,
                first_line: fenced.first_line,
                last_line: fenced.last_line,
                module: spec.module,
                rolled_up: spec.rolled_up,
                content: parse_l10_content(fenced.body),
            })
        })
        .collect()
}

struct Metrics {
    scale: TextScale,
    line_height: u32,
    cell_width: u32,
    text: Color,
    math_font_px: u32,
    tab_background: Color,
    tab_text: Color,
    card_background: Color,
    card_border: Color,
    button_background: Color,
    refusal_background: Color,
    refusal_text: Color,
}

enum Op {
    Rect {
        x: i32,
        y: i32,
        width: u32,
        height: u32,
        color: Color,
    },
    Box {
        x: i32,
        y: i32,
        width: u32,
        height: u32,
        fill: Color,
        border: Color,
        thickness: u32,
    },
    Text {
        x: i32,
        y: i32,
        text: String,
        color: Color,
    },
    Formula {
        x: i32,
        y: i32,
        formula: RenderedFormula,
    },
}

/// Replace control and bidi-format characters from untrusted module text with
/// spaces. Line breaks stay because the label layout treats them as explicit
/// line breaks, not host-chrome hazards.
pub(crate) fn sanitize_text(text: &str) -> String {
    text.chars()
        .map(|character| {
            if character == '\n' || !is_hazard(character) {
                character
            } else {
                ' '
            }
        })
        .collect()
}

fn wrap_text(text: &str, columns: usize) -> Vec<String> {
    let columns = columns.max(1);
    let mut lines = Vec::new();
    for source_line in text.split('\n') {
        if source_line.is_empty() {
            lines.push(String::new());
            continue;
        }
        let mut current = String::new();
        let mut count = 0usize;
        for ch in source_line.chars() {
            if count == columns {
                lines.push(std::mem::take(&mut current));
                count = 0;
            }
            current.push(ch);
            count += 1;
        }
        if !current.is_empty() {
            lines.push(current);
        }
    }
    lines
}

fn layout_node(
    mount: &Mount,
    node_id: NodeId,
    content: &L10Content,
    x: i32,
    y: i32,
    width: u32,
    metrics: &Metrics,
    cache: &mut MathCache,
    buttons: &mut Vec<L10ButtonRect>,
    depth: usize,
) -> (u32, Vec<Op>) {
    let Some(node) = mount.get(node_id) else {
        return (0, Vec::new());
    };
    if depth > 64 {
        return (0, Vec::new());
    }
    let width = width.max(metrics.cell_width);
    match node.kind {
        Kind::Panel => {
            let padding_units = node.style.get("padding").copied().unwrap_or(4);
            let gap_units = node.style.get("gap").copied().unwrap_or(4);
            let pad = (padding_units.saturating_mul(metrics.scale.halves()) / 4)
                .min(width / 4)
                .max(1);
            let gap = (gap_units.saturating_mul(metrics.scale.halves()) / 4)
                .min(metrics.line_height);
            let inner_x = x.saturating_add(pad as i32);
            let inner_width = width.saturating_sub(pad * 2).max(metrics.cell_width);
            let start_y = y.saturating_add(pad as i32);
            let mut cursor_y = start_y;
            let mut child_ops = Vec::new();
            let mut laid_out = false;
            for child in &node.children {
                if laid_out {
                    cursor_y = cursor_y.saturating_add(gap as i32);
                }
                let (child_height, ops) = layout_node(
                    mount,
                    *child,
                    content,
                    inner_x,
                    cursor_y,
                    inner_width,
                    metrics,
                    cache,
                    buttons,
                    depth + 1,
                );
                if child_height > 0 {
                    laid_out = true;
                    cursor_y = cursor_y.saturating_add(child_height as i32);
                    child_ops.extend(ops);
                }
            }
            let total = cursor_y.saturating_sub(y) as u32 + pad;
            let mut ops = vec![Op::Box {
                x,
                y,
                width,
                height: total,
                fill: metrics.card_background,
                border: metrics.card_border,
                thickness: 1,
            }];
            ops.extend(child_ops);
            (total.max(metrics.line_height), ops)
        }
        Kind::Label => {
            let content_id = node.style.get("content").copied().unwrap_or(0);
            let text = sanitize_text(content.label(content_id));
            if text.is_empty() {
                return (0, Vec::new());
            }
            let columns = (width / metrics.cell_width).max(1) as usize;
            let lines = wrap_text(&text, columns);
            let mut ops = Vec::with_capacity(lines.len());
            for (index, line) in lines.iter().enumerate() {
                ops.push(Op::Text {
                    x,
                    y: y.saturating_add((index as u32 * metrics.line_height) as i32),
                    text: line.clone(),
                    color: metrics.text,
                });
            }
            (lines.len() as u32 * metrics.line_height, ops)
        }
        Kind::Button => {
            let content_id = node.style.get("content").copied().unwrap_or(0);
            let text = sanitize_text(content.label(content_id));
            let pad_x = metrics.cell_width;
            let pad_y = metrics.scale.pixels(2).min(metrics.line_height / 2);
            let text_width = text.chars().count() as u32 * metrics.cell_width;
            let button_width = text_width
                .saturating_add(pad_x * 2)
                .min(width)
                .max(metrics.cell_width * 2);
            let columns = (button_width.saturating_sub(pad_x * 2) / metrics.cell_width)
                .max(1) as usize;
            let lines = wrap_text(&text, columns);
            let height = lines.len().max(1) as u32 * metrics.line_height + pad_y * 2;
            buttons.push(L10ButtonRect {
                id: node_id,
                x,
                y,
                width: button_width,
                height,
            });
            let mut ops = vec![Op::Box {
                x,
                y,
                width: button_width,
                height,
                fill: metrics.button_background,
                border: metrics.card_border,
                thickness: 1,
            }];
            for (index, line) in lines.iter().enumerate() {
                ops.push(Op::Text {
                    x: x.saturating_add(pad_x as i32),
                    y: y
                        .saturating_add(pad_y as i32)
                        .saturating_add((index as u32 * metrics.line_height) as i32),
                    text: line.clone(),
                    color: metrics.text,
                });
            }
            (height, ops)
        }
        Kind::Math => {
            let content_id = node.style.get("content").copied().unwrap_or(0);
            let source = sanitize_text(content.math(content_id));
            if source.is_empty() {
                return (0, Vec::new());
            }
            if let Some(formula) = cache
                .render(&source, FormulaStyle::Display, metrics.math_font_px, metrics.text)
                .cloned()
            {
                let rows = formula.height.div_ceil(metrics.line_height).max(1);
                let height = rows * metrics.line_height;
                (
                    height,
                    vec![Op::Formula {
                        x,
                        y,
                        formula,
                    }],
                )
            } else {
                let columns = (width / metrics.cell_width).max(1) as usize;
                let lines = wrap_text(&source, columns);
                let mut ops = Vec::with_capacity(lines.len());
                for (index, line) in lines.iter().enumerate() {
                    ops.push(Op::Text {
                        x,
                        y: y.saturating_add((index as u32 * metrics.line_height) as i32),
                        text: line.clone(),
                        color: metrics.text,
                    });
                }
                (lines.len() as u32 * metrics.line_height, ops)
            }
        }
    }
}

fn paint_ops(surface: &mut CpuSurface, ops: &[Op], metrics: &Metrics) {
    for op in ops {
        match op {
            Op::Rect {
                x,
                y,
                width,
                height,
                color,
            } => {
                surface.fill_rect(Rect::new(*x, *y, *width, *height), *color);
            }
            Op::Box {
                x,
                y,
                width,
                height,
                fill,
                border,
                thickness,
            } => {
                let x = *x;
                let y = *y;
                surface.fill_rect(Rect::new(x, y, *width, *height), *fill);
                let thick = (*thickness).min(metrics.scale.pixels(1)).max(1);
                surface.fill_rect(Rect::new(x, y, *width, thick), *border);
                surface.fill_rect(
                    Rect::new(x, y.saturating_add(height.saturating_sub(thick) as i32), *width, thick),
                    *border,
                );
                surface.fill_rect(Rect::new(x, y, thick, *height), *border);
                surface.fill_rect(
                    Rect::new(x.saturating_add(width.saturating_sub(thick) as i32), y, thick, *height),
                    *border,
                );
            }
            Op::Text {
                x,
                y,
                text,
                color,
            } => {
                draw_text(surface, *x, *y, text, metrics.scale, *color);
            }
            Op::Formula { x, y, formula } => {
                surface.blend_rgba(
                    *x,
                    *y,
                    formula.width,
                    formula.height,
                    &formula.pixels,
                );
            }
        }
    }
}

fn heading(module: &str) -> String {
    if module.is_empty() {
        "L10 module".to_string()
    } else {
        format!("L10 - {module}")
    }
}

fn metrics_for(scale: TextScale, line_height: u32, colors: ViewColors) -> Metrics {
    Metrics {
        scale,
        line_height,
        cell_width: cell_width(scale),
        text: colors.text,
        math_font_px: line_height.saturating_mul(2),
        tab_background: colors.block_tab_background(),
        tab_text: colors.block_tab_text(),
        card_background: colors.card_background(),
        card_border: colors.card_border(),
        button_background: colors.button_background(),
        refusal_background: colors.refusal_background(),
        refusal_text: colors.refusal_text(),
    }
}

/// Lay out the header, body, refusal strip, and tree of one L10 block into
/// paint operations and button hit boxes.
fn layout_l10(
    spec: &L10BlockSpec,
    mount: Option<&Mount>,
    refusal: Option<&str>,
    width: u32,
    metrics: &Metrics,
    cache: &mut MathCache,
) -> (u32, Vec<Op>, Vec<L10ButtonRect>) {
    let scale = metrics.scale;
    let line_height = metrics.line_height;
    let pad = scale.pixels(PADDING).max(1) as i32;
    let mut buttons = Vec::new();

    let title = heading(&spec.module);
    let title_columns = (width / metrics.cell_width).max(1) as usize;
    let title = title.chars().take(title_columns).collect::<String>();
    let header_height = line_height;
    let mut ops = vec![
        Op::Rect {
            x: 0,
            y: 0,
            width,
            height: header_height,
            color: metrics.tab_background,
        },
        Op::Text {
            x: pad,
            y: 0,
            text: title,
            color: metrics.tab_text,
        },
    ];

    let mut total_height = header_height;

    if !spec.rolled_up {
        let body_top = header_height as i32;
        let body_columns = (width / metrics.cell_width).max(1) as usize;
        let refusal_lines = refusal
            .map(|error| wrap_text(&format!("L10 refused: {error}"), body_columns))
            .unwrap_or_default();
        let refusal_height = refusal_lines.len() as u32 * line_height;
        let body_pad = scale.pixels(2).min(width / 4).max(1);
        let inner_width = width.saturating_sub(body_pad * 2).max(metrics.cell_width);
        let tree_top = body_top
            .saturating_add(refusal_height as i32)
            .saturating_add(body_pad as i32);
        let (tree_height, tree_ops) = match mount {
            Some(mount) if mount.root().is_some() => {
                let root_id = mount.root().map(|root| root.id).unwrap_or(0);
                layout_node(
                    mount,
                    root_id,
                    &spec.content,
                    body_pad as i32,
                    tree_top,
                    inner_width,
                    metrics,
                    cache,
                    &mut buttons,
                    0,
                )
            }
            _ => (0, Vec::new()),
        };
        let waiting_lines = if mount.is_none() && refusal.is_none() {
            wrap_text("Waiting for the module's L10 frame", body_columns)
        } else {
            Vec::new()
        };
        let waiting_height = waiting_lines.len() as u32 * line_height;
        let content_height = if tree_height > 0 {
            tree_height + body_pad
        } else if waiting_height > 0 {
            waiting_height + body_pad * 2
        } else {
            0
        };
        let raw_body_height = refusal_height
            .saturating_add(content_height)
            .saturating_add(if refusal_height > 0 { body_pad } else { 0 });
        let body_height = raw_body_height
            .max(line_height)
            .min(MAX_L10_BLOCK_HEIGHT.saturating_sub(header_height));
        total_height = header_height.saturating_add(body_height);
        ops.push(Op::Box {
            x: 0,
            y: body_top,
            width,
            height: body_height,
            fill: metrics.card_background,
            border: metrics.card_border,
            thickness: 1,
        });
        if refusal_height > 0 {
            ops.push(Op::Rect {
                x: 1,
                y: body_top + 1,
                width: width.saturating_sub(2),
                height: refusal_height.saturating_sub(1),
                color: metrics.refusal_background,
            });
            for (index, line) in refusal_lines.iter().enumerate() {
                ops.push(Op::Text {
                    x: pad,
                    y: body_top
                        .saturating_add(1)
                        .saturating_add((index as u32 * line_height) as i32),
                    text: line.clone(),
                    color: metrics.refusal_text,
                });
            }
        }
        if tree_height > 0 {
            ops.extend(tree_ops);
        } else if waiting_height > 0 {
            for (index, line) in waiting_lines.iter().enumerate() {
                ops.push(Op::Text {
                    x: pad,
                    y: tree_top
                        .saturating_add((index as u32 * line_height) as i32),
                    text: line.clone(),
                    color: metrics.text,
                });
            }
        }
    }

    (total_height, ops, buttons)
}

/// Render one mounted L10 block into an image block sized to `usable_width`.
/// Returns `None` when the surface width cannot hold any pixels.
pub fn render_l10_image(
    spec: &L10BlockSpec,
    state: Option<&L10BlockState>,
    usable_width: u32,
    scale: TextScale,
    line_height: u32,
    colors: ViewColors,
    cache: &mut MathCache,
) -> Option<MathBlock> {
    let width = usable_width.max(1);
    let line_height = line_height.max(1);
    let metrics = metrics_for(scale, line_height, colors);
    let mount = state.and_then(|state| {
        state
            .stream
            .as_ref()
            .and_then(|stream| stream.mount.as_ref())
    });
    let refusal = state.and_then(|state| state.refusal.as_deref());
    let (total_height, ops, _buttons) = layout_l10(spec, mount, refusal, width, &metrics, cache);
    let mut surface = CpuSurface::new(width, total_height).ok()?;
    paint_ops(&mut surface, &ops, &metrics);
    let formula = RenderedFormula {
        width,
        height: total_height,
        baseline: line_height,
        pixels: surface.to_premultiplied_rgba(),
    };
    Some(MathBlock {
        source: spec.source.clone(),
        first_line: spec.first_line,
        last_line: spec.last_line,
        rows: total_height.div_ceil(line_height).max(1) as usize,
        placement: MathPlacement::Replace,
        formula,
    })
}

/// Hit-test a tap in block pixels against the L10 buttons of the block at
/// `key`. On a hit, records the button as the last clicked button and returns
/// its node id.
pub fn click_l10_button(
    state: &mut L10HostState,
    key: usize,
    spec: &L10BlockSpec,
    usable_width: u32,
    scale: TextScale,
    line_height: u32,
    colors: ViewColors,
    cache: &mut MathCache,
    x: i32,
    y: i32,
) -> Option<NodeId> {
    if spec.rolled_up {
        return None;
    }
    let width = usable_width.max(1);
    let metrics = metrics_for(scale, line_height.max(1), colors);
    let hit = {
        let mount = state.mount(key)?;
        let refusal = state.refusal(key);
        let (_, _, buttons) = layout_l10(spec, Some(mount), refusal, width, &metrics, cache);
        buttons
            .into_iter()
            .rev()
            .find(|button| {
                let left = i64::from(button.x);
                let top = i64::from(button.y);
                let right = left + i64::from(button.width);
                let bottom = top + i64::from(button.height);
                let point_x = i64::from(x);
                let point_y = i64::from(y);
                point_x >= left && point_x < right && point_y >= top && point_y < bottom
            })?
            .id
    };
    state.state_mut(key).last_clicked_button = Some(hit);
    Some(hit)
}

/// Build image blocks for every `l10` fence in `text`, using the host state
/// keyed by the fence's opening byte offset.
pub fn l10_image_blocks(
    text: &str,
    state: &L10HostState,
    usable_width: u32,
    scale: TextScale,
    line_height: u32,
    colors: ViewColors,
    cache: &mut MathCache,
) -> Vec<MathBlock> {
    l10_blocks_from_document(text)
        .into_iter()
        .filter_map(|spec| {
            let block_state = state.state(spec.source.start);
            render_l10_image(&spec, block_state, usable_width, scale, line_height, colors, cache)
        })
        .collect()
}

/// Feed one decoded L10 frame to the block at `key`. Mirrors the GPUI host:
/// a bad frame stores a refusal and leaves the existing mount untouched.
pub fn feed_l10_message(
    state: &mut L10HostState,
    key: usize,
    message: &Message,
    policy: &Policy,
) -> Result<(), String> {
    let block = state.state_mut(key);
    let stream = block.stream_mut();
    match stream.accept(message, policy) {
        Ok(_) => {
            block.refusal = None;
            Ok(())
        }
        Err(error) => {
            block.refusal = Some(error.clone());
            Err(error)
        }
    }
}

/// Feed one framed TLV payload to the block at `key`.
pub fn feed_l10_bytes(
    state: &mut L10HostState,
    key: usize,
    bytes: &[u8],
    policy: &Policy,
) -> Result<(), String> {
    let message = Message::decode(bytes)?;
    feed_l10_message(state, key, &message, policy)
}

/// Drain every frame from a Mode A ring page into the block at `key`.
pub fn feed_l10_ring(
    state: &mut L10HostState,
    key: usize,
    arena: &mut [u8],
    layout: RingLayout,
    generation: u64,
    policy: &Policy,
) -> Result<usize, String> {
    let block = state.state_mut(key);
    let stream = block
        .stream
        .get_or_insert_with(|| L10Stream::new(layout, generation));
    match stream.drain_ring(arena, policy) {
        Ok(applied) => {
            block.refusal = None;
            Ok(applied.len())
        }
        Err(error) => {
            block.refusal = Some(error.clone());
            Err(error)
        }
    }
}

/// Build a simple tree for host tests and module fixtures.
pub fn sample_tree() -> Element {
    Element::new(Kind::Panel)
        .set("gap", 8)
        .set("padding", 8)
        .child(Element::new(Kind::Label).set("content", 1))
        .child(Element::new(Kind::Math).set("content", 2))
        .child(Element::new(Kind::Button).set("content", 3))
}

/// The host policy used by the Tier-0 L10 renderer.
pub fn tier0_policy() -> Policy {
    host_policy()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::view::BLOCK_TAB_BACKGROUND;
    use host_protocol::{Patch, describe_message, patch_message};

    fn window_for(host: &crate::app::ComposerHost) -> Vec<u8> {
        vec![0u8; host.surface().stride() * host.surface().height() as usize]
    }

    fn sample_document() -> &'static str {
        "intro\n```l10 module=\"plot\"\nlabel 1=Status\nmath 2=E = mc^2\nlabel 3=Run\n```\ndone"
    }

    #[test]
    fn l10_text_sanitizes_control_and_bidi_hazards() {
        assert_eq!(
            sanitize_text("ok\u{202e}x\u{001b}\nline"),
            "ok x \nline"
        );
    }

    #[test]
    fn l10_fences_parse_content_and_skip_other_code_fences() {
        let specs = l10_blocks_from_document(sample_document());
        assert_eq!(specs.len(), 1);
        let spec = specs.first().expect("l10 block");
        assert_eq!(spec.module, "plot");
        assert!(!spec.rolled_up);
        assert_eq!(spec.content.label(1), "Status");
        assert_eq!(spec.content.math(2), "E = mc^2");
        assert_eq!(spec.content.label(3), "Run");
        assert_eq!(spec.first_line, 1);
        assert_eq!(spec.last_line, 5);
        assert_eq!(spec.source.start, "intro\n".len());

        let inside_code = "```md\n```l10 module=\"plot\"\n```\n";
        assert!(l10_blocks_from_document(inside_code).is_empty());

        let shaded = "```l10 module=\"plot\" rolled_up=true\n```\n";
        let spec = l10_blocks_from_document(shaded)
            .into_iter()
            .next()
            .expect("shaded l10 block");
        assert!(spec.rolled_up);
        assert_eq!(spec.module, "plot");
    }

    #[test]
    fn l10_mounts_labels_math_and_buttons_into_the_cpu_bitmap() {
        let text = sample_document();
        let mut host = crate::app::ComposerHost::new(text, 320, 240).expect("host");
        let key = text.find("```l10").expect("opening fence");
        let bytes = describe_message(&sample_tree())
            .encode()
            .expect("framed description");
        host.feed_l10_bytes(key, &bytes).expect("a mounted tree");
        assert!(host.l10_mount(key).is_some());
        assert_eq!(
            host.l10_mount(key).map(|mount| mount.nodes().len()),
            Some(4)
        );
        let mut window = window_for(&host);
        assert!(host.present(&mut window).expect("present").is_some());

        // Header tab is yellow and covers the block's top row.
        let pad = host.view_scale().pixels(PADDING);
        let line = crate::text::line_height(host.view_scale());
        let header_y = pad + line;
        assert_eq!(
            host.surface().pixel(pad + 200, header_y + 2),
            Some(BLOCK_TAB_BACKGROUND)
        );
        // The body card starts below the header and is not the document
        // background.
        let body = &host.math_blocks();
        assert_eq!(body.len(), 1);
        let block = body.first().expect("L10 image block");
        assert!(block.rows >= 5, "label, math, and button rows: {}", block.rows);

        // Feed a valid patch and a refused patch; the mount stays and the
        // refusal strip paints inside the block.
        let patch = Patch {
            id: 1,
            set: vec![("content".to_string(), 2)],
        };
        host.feed_l10_message(key, &patch_message(&patch))
            .expect("a valid patch");
        assert_eq!(
            host.l10_mount(key)
                .and_then(|mount| mount.get(1).and_then(|node| node.style.get("content").copied())),
            Some(2)
        );
        let bad = Patch {
            id: 999,
            set: vec![("content".to_string(), 1)],
        };
        let error = host
            .feed_l10_message(key, &patch_message(&bad))
            .expect_err("an unknown node");
        assert!(error.starts_with(host_protocol::LFI_UI_NODE));
        assert!(host
            .l10_refusal(key)
            .is_some_and(|refusal| refusal.starts_with(host_protocol::LFI_UI_NODE)));
        assert!(host.render());
        let refusal_band = (header_y + line + 1..header_y + line + line)
            .flat_map(|y| (pad + 2..pad + 40).map(move |x| (x, y)))
            .any(|(x, y)| host.surface().pixel(x, y) == Some(L10_REFUSAL_BACKGROUND));
        assert!(refusal_band, "the refusal strip should paint yellow");

        // Tapping inside the L10 block places the cursor in its fence source;
        // the next paint reveals the raw fence lines instead of the bitmap.
        let block_top = pad + line;
        assert!(host.pointer_down(pad as i32 + 20, block_top as i32 + line as i32 * 2));
        assert!(host.document().cursor() >= key && host.document().cursor() <= block.source.end);
        assert!(host.render());
        assert!(host.math_blocks().is_empty());
    }

    #[test]
    fn l10_button_tap_activates_the_button_without_revealing_source() {
        let text = sample_document();
        let mut host = crate::app::ComposerHost::new(text, 320, 240).expect("host");
        let key = text.find("```l10").expect("opening fence");
        let bytes = describe_message(&sample_tree())
            .encode()
            .expect("framed description");
        host.feed_l10_bytes(key, &bytes).expect("a mounted tree");
        let button_id = host
            .l10_mount(key)
            .and_then(|mount| {
                mount
                    .nodes()
                    .iter()
                    .find(|node| node.kind == Kind::Button)
                    .map(|node| node.id)
            })
            .expect("button node");
        let mut window = window_for(&host);
        assert!(host.present(&mut window).expect("present").is_some());

        let surface = host.surface();
        let mut point = None;
        for y in 0..surface.height() {
            for x in 0..surface.width() {
                if surface.pixel(x, y) == Some(L10_BUTTON_BACKGROUND) {
                    point = Some((x, y));
                    break;
                }
            }
            if point.is_some() {
                break;
            }
        }
        let (x, y) = point.expect("rendered button");
        let cursor_before = host.document().cursor();
        assert!(host.pointer_down(x as i32, y as i32));
        assert_eq!(host.l10_last_clicked_button(key), Some(button_id));
        assert_eq!(host.document().cursor(), cursor_before);
        assert!(host.render());
        assert_eq!(host.math_blocks().len(), 1);
    }

    #[test]
    fn l10_rolled_up_and_unmounted_blocks_paint_a_smaller_card() {
        let text = "```l10 module=\"plot\" rolled_up=true\n```\nafter";
        let mut host = crate::app::ComposerHost::new(text, 320, 240).expect("host");
        for _ in 0..4 {
            host.handle_key(crate::app::Key::Down, false);
        }
        host.handle_key(crate::app::Key::End, false);
        let mut window = window_for(&host);
        assert!(host.present(&mut window).expect("present").is_some());
        let blocks = host.math_blocks();
        assert_eq!(blocks.len(), 1);
        assert_eq!(blocks.first().expect("block").rows, 1);
        assert_eq!(
            host.surface().pixel(20, 8),
            Some(BLOCK_TAB_BACKGROUND)
        );

        let expanded = "```l10 module=\"plot\"\n```\nafter";
        let mut host = crate::app::ComposerHost::new(expanded, 320, 240).expect("host");
        for _ in 0..4 {
            host.handle_key(crate::app::Key::Down, false);
        }
        host.handle_key(crate::app::Key::End, false);
        let mut window = window_for(&host);
        assert!(host.present(&mut window).expect("present").is_some());
        let blocks = host.math_blocks();
        let rows = blocks.first().expect("block").rows;
        assert!(rows >= 2, "waiting card should have a body: {rows}");
        assert_eq!(
            host.surface().pixel(20, 26),
            Some(L10_CARD_BACKGROUND)
        );
    }

    #[test]
    fn double_tap_on_an_l10_header_persists_rolled_up_and_collapses_the_block() {
        let text = "intro\n```l10 module=\"plot\"\nlabel 1=Status\n```\ndone";
        let mut host = crate::app::ComposerHost::new(text, 320, 240).expect("host");
        let mut window = window_for(&host);
        assert!(host.present(&mut window).expect("present").is_some());
        let rows_before = host
            .math_blocks()
            .first()
            .expect("L10 block")
            .rows;
        assert!(rows_before >= 3, "expanded block rows: {rows_before}");

        // Header row starts after the "intro" line: pad 8 + line 16.
        let header_y = 8 + 16 + 4;
        assert!(host.double_tap(20, header_y));
        assert!(host
            .document()
            .text()
            .contains("l10 module=\"plot\" rolled_up=true"));
        assert!(host.render());
        assert_eq!(host.math_blocks().first().expect("L10 block").rows, 1);
        assert_eq!(
            host.surface().pixel(20, 8 + 16 + 2),
            Some(BLOCK_TAB_BACKGROUND)
        );

        assert!(host.double_tap(20, header_y));
        assert!(host
            .document()
            .text()
            .contains("l10 module=\"plot\" rolled_up=false"));
        assert!(host.render());
        assert!(host.math_blocks().first().expect("L10 block").rows >= 3);
    }

    #[test]
    fn l10_bytes_patches_and_ring_frames_follow_the_protocol() {
        let mut state = L10HostState::new();
        let policy = tier0_policy();
        let mut message = Patch {
            id: 0,
            set: vec![("content".to_string(), 1)],
        };
        let error = feed_l10_message(&mut state, 10, &patch_message(&message), &policy)
            .expect_err("a patch before a description");
        assert!(error.starts_with(host_protocol::LFI_UI_FRAME));
        assert!(state.mount(10).is_none());

        let describe = describe_message(&sample_tree()).encode().expect("framed");
        feed_l10_bytes(&mut state, 10, &describe, &policy).expect("describe");
        message.id = 2;
        feed_l10_message(&mut state, 10, &patch_message(&message), &policy).expect("patch");
        assert_eq!(
            state
                .mount(10)
                .and_then(|mount| mount.get(2).and_then(|node| node.style.get("content").copied())),
            Some(1)
        );

        let layout = RingLayout::new(2, 4096);
        let mut arena = vec![0u8; layout.span()];
        host_protocol::ring_init(&mut arena, layout, 5).expect("ring page");
        let describe_tree = describe_message(&Element::new(Kind::Label).set("content", 1));
        host_protocol::ring_push(&mut arena, layout, &describe_tree).expect("push describe");
        let applied = feed_l10_ring(&mut state, 20, &mut arena, layout, 5, &policy)
            .expect("drain ring");
        assert_eq!(applied, 1);
        assert_eq!(state.mount(20).map(|mount| mount.nodes().len()), Some(1));
    }
}
