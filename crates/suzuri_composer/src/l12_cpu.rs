//! Tier-0 CPU L12 delivered-texture block renderer.
//!
//! Decodes the same `l12` fenced declaration and GPU replayer response frame as
//! the GPUI host (`host_protocol::l12`), validates the pixel bounds, and
//! converts the little-endian RGBA words to premultiplied RGBA that the CPU
//! framebuffer blends inside the block. Only frame bytes cross the boundary;
//! no GPU or window handle is accepted.

use std::collections::BTreeMap;
use std::ops::Range;

use host_protocol::l12::{TexturePixels, decode_texture, parse_l12_info};

use crate::l10_cpu::{MAX_L10_BLOCK_HEIGHT, fenced_blocks};
use crate::math_cpu::{MathBlock, MathPlacement, RenderedFormula};
use crate::surface::{Color, CpuSurface};
use crate::l10_cpu::sanitize_text;
use crate::text::{cell_width, draw_text, TextScale};
use crate::tiles::Rect;
use crate::view::{PADDING, ViewColors};

/// One parsed `l12` texture block in the document.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct L12BlockSpec {
    pub source: Range<usize>,
    pub first_line: usize,
    pub last_line: usize,
    pub module: String,
    pub width: u32,
    pub height: u32,
}

/// Host state for one L12 block: the last accepted texture and any refusal.
#[derive(Default)]
pub struct L12BlockState {
    texture: Option<TexturePixels>,
    refusal: Option<String>,
}

/// L12 block state keyed by the opening fence byte offset.
#[derive(Default)]
pub struct L12HostState {
    blocks: BTreeMap<usize, L12BlockState>,
}

impl L12HostState {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn state(&self, key: usize) -> Option<&L12BlockState> {
        self.blocks.get(&key)
    }

    pub fn texture(&self, key: usize) -> Option<&TexturePixels> {
        self.blocks
            .get(&key)
            .and_then(|state| state.texture.as_ref())
    }

    pub fn refusal(&self, key: usize) -> Option<&str> {
        self.blocks
            .get(&key)
            .and_then(|state| state.refusal.as_deref())
    }

    pub(crate) fn retain_keys(&mut self, keys: &[usize]) {
        self.blocks.retain(|key, _| keys.contains(key));
    }

    /// Drop accepted texture pixel buffers after a memory warning. The next
    /// valid frame refills the block; refusals stay for diagnostics.
    pub fn trim_textures(&mut self) {
        for state in self.blocks.values_mut() {
            state.texture = None;
        }
    }

    fn state_mut(&mut self, key: usize) -> &mut L12BlockState {
        self.blocks.entry(key).or_default()
    }

    /// Store a transport-level refusal for the block at `key` while keeping
    /// the previous texture.
    pub fn refuse(&mut self, key: usize, message: String) {
        self.state_mut(key).refusal = Some(message);
    }
}

/// Find `l12` fenced blocks in document order.
pub fn l12_blocks_from_document(text: &str) -> Vec<L12BlockSpec> {
    fenced_blocks(text)
        .into_iter()
        .filter_map(|fenced| {
            let spec = parse_l12_info(fenced.info)?;
            Some(L12BlockSpec {
                source: fenced.source,
                first_line: fenced.first_line,
                last_line: fenced.last_line,
                module: spec.module,
                width: spec.width,
                height: spec.height,
            })
        })
        .collect()
}

/// Feed one GPU worker response frame to the block described by `spec`. A bad
/// frame stores a refusal and keeps the previously accepted texture.
pub fn feed_l12_frame(
    state: &mut L12HostState,
    spec: &L12BlockSpec,
    frame: &[u8],
) -> Result<(), String> {
    let block = state.state_mut(spec.source.start);
    match decode_texture(frame, spec.width, spec.height) {
        Ok(texture) => {
            block.texture = Some(texture);
            block.refusal = None;
            Ok(())
        }
        Err(error) => {
            block.refusal = Some(error.clone());
            Err(error)
        }
    }
}

struct ScaledTexture {
    width: u32,
    height: u32,
    /// Row-major premultiplied RGBA pixels.
    pixels: Vec<u8>,
}

fn fit_dimensions(width: u32, height: u32, max_width: u32, max_height: u32) -> (u32, u32) {
    let max_width = max_width.max(1);
    let max_height = max_height.max(1);
    if width <= max_width && height <= max_height {
        return (width.max(1), height.max(1));
    }
    if u64::from(width) * u64::from(max_height)
        >= u64::from(height) * u64::from(max_width)
    {
        let target_width = max_width;
        let target_height = (u64::from(height) * u64::from(max_width) / u64::from(width))
            .max(1) as u32;
        (target_width, target_height.min(max_height).max(1))
    } else {
        let target_height = max_height;
        let target_width = (u64::from(width) * u64::from(max_height) / u64::from(height))
            .max(1) as u32;
        (target_width.min(max_width).max(1), target_height)
    }
}

fn scale_texture(
    texture: &TexturePixels,
    max_width: u32,
    max_height: u32,
) -> ScaledTexture {
    let (width, height) = fit_dimensions(texture.width, texture.height, max_width, max_height);
    let source_width = texture.width.max(1);
    let source_height = texture.height.max(1);
    let mut pixels = Vec::with_capacity(width as usize * height as usize * 4);
    for target_y in 0..height {
        let source_y = ((u64::from(target_y) * u64::from(source_height))
            / u64::from(height)) as u32;
        let source_y = source_y.min(source_height - 1);
        for target_x in 0..width {
            let source_x = ((u64::from(target_x) * u64::from(source_width))
                / u64::from(width)) as u32;
            let source_x = source_x.min(source_width - 1);
            let offset = ((source_y * source_width + source_x) * 4) as usize;
            let Some(pixel) = texture.bgra.get(offset..offset + 4) else {
                pixels.extend_from_slice(&[0, 0, 0, 0]);
                continue;
            };
            let blue = u32::from(pixel[0]);
            let green = u32::from(pixel[1]);
            let red = u32::from(pixel[2]);
            let alpha = pixel[3];
            let factor = u32::from(alpha);
            pixels.push(((red * factor + 127) / 255) as u8);
            pixels.push(((green * factor + 127) / 255) as u8);
            pixels.push(((blue * factor + 127) / 255) as u8);
            pixels.push(alpha);
        }
    }
    ScaledTexture {
        width,
        height,
        pixels,
    }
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

fn draw_box(
    surface: &mut CpuSurface,
    x: i32,
    y: i32,
    width: u32,
    height: u32,
    fill: Color,
    border: Color,
) {
    surface.fill_rect(Rect::new(x, y, width, height), fill);
    let thick = 1u32;
    surface.fill_rect(Rect::new(x, y, width, thick), border);
    surface.fill_rect(
        Rect::new(x, y.saturating_add(height.saturating_sub(thick) as i32), width, thick),
        border,
    );
    surface.fill_rect(Rect::new(x, y, thick, height), border);
    surface.fill_rect(
        Rect::new(x.saturating_add(width.saturating_sub(thick) as i32), y, thick, height),
        border,
    );
}

fn heading(module: &str) -> String {
    if module.is_empty() {
        "L12 module".to_string()
    } else {
        format!("L12 - {}", sanitize_text(module))
    }
}

/// Render one L12 block to an image block of `usable_width` pixels. Returns
/// `None` when the temp surface cannot be allocated.
pub fn render_l12_image(
    spec: &L12BlockSpec,
    state: Option<&L12BlockState>,
    usable_width: u32,
    scale: TextScale,
    line_height: u32,
    colors: ViewColors,
) -> Option<MathBlock> {
    let width = usable_width.max(1);
    let line_height = line_height.max(1);
    let cell_width = cell_width(scale);
    let pad = scale.pixels(PADDING).max(1) as i32;
    let body_pad = scale.pixels(2).min(width / 4).max(1);
    let body_columns = (width / cell_width).max(1) as usize;
    let refusal = state.and_then(|state| state.refusal.as_deref());
    let refusal_lines = refusal
        .map(|error| wrap_text(&format!("L12 refused: {error}"), body_columns))
        .unwrap_or_default();
    let refusal_height = refusal_lines.len() as u32 * line_height;
    let refusal_part = refusal_height
        .saturating_add(if refusal_height > 0 { body_pad } else { 0 });
    let texture = state.and_then(|state| state.texture.as_ref());
    let max_texture_width = width.saturating_sub(body_pad * 2).max(1);
    let reserved = line_height.saturating_add(refusal_part).saturating_add(body_pad * 2);
    let max_texture_height = MAX_L10_BLOCK_HEIGHT.saturating_sub(reserved).max(1);
    let scaled = texture.map(|texture| {
        scale_texture(texture, max_texture_width, max_texture_height)
    });
    let waiting_lines = if scaled.is_none() && refusal.is_none() {
        wrap_text("Waiting for the module's L12 frame", body_columns)
    } else {
        Vec::new()
    };
    let waiting_height = waiting_lines.len() as u32 * line_height;
    let content_height = match &scaled {
        Some(scaled) => scaled.height.saturating_add(body_pad),
        None if waiting_height > 0 => waiting_height.saturating_add(body_pad * 2),
        None => body_pad * 2,
    };
    let body_height = refusal_part
        .saturating_add(content_height)
        .max(line_height)
        .min(MAX_L10_BLOCK_HEIGHT.saturating_sub(line_height));
    let total_height = line_height.saturating_add(body_height);
    let mut surface = CpuSurface::new(width, total_height).ok()?;

    let header_height = line_height;
    surface.fill_rect(
        Rect::new(0, 0, width, header_height),
        colors.block_tab_background(),
    );
    let title_columns = (width / cell_width).max(1) as usize;
    let title = heading(&spec.module)
        .chars()
        .take(title_columns)
        .collect::<String>();
    draw_text(
        &mut surface,
        pad,
        0,
        &title,
        scale,
        colors.block_tab_text(),
    );

    let body_top = header_height as i32;
    draw_box(
        &mut surface,
        0,
        body_top,
        width,
        body_height,
        colors.card_background(),
        colors.card_border(),
    );
    let mut cursor_y = body_top;
    if !refusal_lines.is_empty() {
        surface.fill_rect(
            Rect::new(1, body_top + 1, width.saturating_sub(2), refusal_height.saturating_sub(1)),
            colors.refusal_background(),
        );
        for (index, line) in refusal_lines.iter().enumerate() {
            draw_text(
                &mut surface,
                pad,
                body_top
                    .saturating_add(1)
                    .saturating_add((index as u32 * line_height) as i32),
                line,
                scale,
                colors.refusal_text(),
            );
        }
        cursor_y = cursor_y.saturating_add(refusal_part as i32);
    }
    cursor_y = cursor_y.saturating_add(body_pad as i32);
    if let Some(scaled) = &scaled {
        let x = ((width.saturating_sub(scaled.width)) / 2).min(width) as i32;
        surface.blend_rgba(
            x,
            cursor_y.min(MAX_L10_BLOCK_HEIGHT as i32),
            scaled.width,
            scaled.height,
            &scaled.pixels,
        );
    } else if !waiting_lines.is_empty() {
        for (index, line) in waiting_lines.iter().enumerate() {
            draw_text(
                &mut surface,
                pad,
                cursor_y.saturating_add((index as u32 * line_height) as i32),
                line,
                scale,
                colors.text,
            );
        }
    }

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

/// Build image blocks for every `l12` fence in `text`.
#[allow(clippy::too_many_arguments)]
pub fn l12_image_blocks(
    text: &str,
    state: &L12HostState,
    usable_width: u32,
    scale: TextScale,
    line_height: u32,
    colors: ViewColors,
) -> Vec<MathBlock> {
    l12_blocks_from_document(text)
        .into_iter()
        .filter_map(|spec| {
            let block_state = state.state(spec.source.start);
            render_l12_image(&spec, block_state, usable_width, scale, line_height, colors)
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::view::BLOCK_TAB_BACKGROUND;
    use crate::l10_cpu::L10_REFUSAL_BACKGROUND;
    use host_protocol::l12::{LFI_GPU_TEXTURE, MAX_TEXTURE_SIDE, REPLAY_DONE, REPLAY_VERSION};

    fn response_frame(status: i64, output: &[u8]) -> Vec<u8> {
        let mut frame = Vec::with_capacity(13 + output.len());
        frame.push(REPLAY_VERSION);
        frame.extend_from_slice(&status.to_le_bytes());
        frame.extend_from_slice(&(output.len() as u32).to_le_bytes());
        frame.extend_from_slice(output);
        frame
    }

    fn solid_frame(rgba: [u8; 4], width: u32, height: u32) -> Vec<u8> {
        let mut output = Vec::new();
        for _ in 0..width * height {
            output.extend_from_slice(&rgba);
        }
        response_frame(REPLAY_DONE, &output)
    }

    fn window_for(host: &crate::app::ComposerHost) -> Vec<u8> {
        vec![0u8; host.surface().stride() * host.surface().height() as usize]
    }

    #[test]
    fn l12_fences_require_positive_dimensions_and_skip_code_examples() {
        let specs = l12_blocks_from_document(
            "intro\n```l12 module=\"plot\" w=4 h=3\n```\ndone",
        );
        assert_eq!(specs.len(), 1);
        let spec = specs.first().expect("l12 fence");
        assert_eq!(spec.module, "plot");
        assert_eq!((spec.width, spec.height), (4, 3));
        assert_eq!(spec.first_line, 1);
        assert_eq!(spec.last_line, 2);

        assert!(l12_blocks_from_document("```l12 module=\"plot\" w=0 h=3\n```\n").is_empty());
        assert!(l12_blocks_from_document("```l12 module=\"plot\" w=4\n```\n").is_empty());
        assert!(
            l12_blocks_from_document("```md\n```l12 module=\"plot\" w=4 h=3\n```\n").is_empty()
        );
    }

    #[test]
    fn l12_mounts_a_validated_texture_and_refuses_a_bad_frame() {
        let text = "intro\n```l12 module=\"plot\" w=2 h=2\n```\ndone";
        let mut host = crate::app::ComposerHost::new(text, 320, 240).expect("host");
        let key = text.find("```l12").expect("opening fence");
        host.feed_l12_frame(key, &solid_frame([255, 0, 0, 255], 2, 2))
            .expect("a validated texture");
        assert_eq!(host.l12_texture_dims(key), Some((2, 2)));

        let mut window = window_for(&host);
        assert!(host.present(&mut window).expect("present").is_some());
        let blocks = host.math_blocks();
        assert_eq!(blocks.len(), 1);
        let block = blocks.first().expect("L12 block");
        assert!(block.rows >= 2, "header and texture rows: {}", block.rows);

        // Header row starts after the "intro" line: pad 8 + line 16.
        let header_y = 8 + 16;
        assert_eq!(
            host.surface().pixel(20, header_y + 2),
            Some(BLOCK_TAB_BACKGROUND)
        );
        // The 2x2 red texture sits centred under the header and paints red.
        let block_formula = &block.formula;
        let red = block_formula
            .pixels
            .chunks_exact(4)
            .any(|pixel| pixel == [255, 0, 0, 255]);
        assert!(red, "the texture's red pixels must be in the block bitmap");

        // A bad response keeps the old texture and paints a refusal strip.
        let bad = response_frame(-9, &[0u8; 16]);
        let error = host
            .feed_l12_frame(key, &bad)
            .expect_err("device lost");
        assert!(error.starts_with(LFI_GPU_TEXTURE));
        assert_eq!(host.l12_texture_dims(key), Some((2, 2)));
        assert!(host.l12_refusal(key).is_some());
        assert!(host.render());
        let blocks = host.math_blocks();
        let block = blocks.first().expect("L12 block after refusal");
        assert!(block
            .formula
            .pixels
            .chunks_exact(4)
            .any(|pixel| pixel == [255, 0, 0, 255]));
        let refusal_y = (header_y + 16 + 1..header_y + 16 + 18)
            .flat_map(|y| (2..30).map(move |x| (x, y)))
            .any(|(x, y)| host.surface().pixel(x, y) == Some(L10_REFUSAL_BACKGROUND));
        assert!(refusal_y, "the refusal strip should paint yellow");

        // Tapping the block puts the cursor into the fence and reveals source.
        assert!(host.pointer_down(20, header_y as i32 + 4));
        assert!(host.document().cursor() >= key && host.document().cursor() <= block.source.end);
        assert!(host.render());
        assert!(host.math_blocks().is_empty());
    }

    #[test]
    fn l12_trim_memory_drops_accepted_textures() {
        let text = "intro\n```l12 module=\"plot\" w=2 h=2\n```\ndone";
        let mut host = crate::app::ComposerHost::new(text, 320, 240).expect("host");
        let key = text.find("```l12").expect("opening fence");
        host.feed_l12_frame(key, &solid_frame([0, 255, 0, 255], 2, 2))
            .expect("a validated texture");
        assert_eq!(host.l12_texture_dims(key), Some((2, 2)));
        host.trim_memory();
        assert_eq!(host.l12_texture_dims(key), None);
        // A later valid frame mounts again after trimming.
        host.feed_l12_frame(key, &solid_frame([0, 255, 0, 255], 2, 2))
            .expect("refilled texture");
        assert_eq!(host.l12_texture_dims(key), Some((2, 2)));
    }

    #[test]
    fn l12_refuses_oversized_and_missing_textures_before_mounting() {
        let text = "```l12 module=\"plot\" w=2 h=2\n```\ndone";
        let mut host = crate::app::ComposerHost::new(text, 320, 240).expect("host");
        let key = text.find("```l12").expect("opening fence");
        let bad = response_frame(REPLAY_DONE, &[0u8; 4]);
        assert!(host.feed_l12_frame(key, &bad).is_err());
        assert!(host.l12_texture_dims(key).is_none());
        assert!(host.l12_refusal(key).is_some());

        let huge = vec![0u8; 16];
        let big_frame = response_frame(REPLAY_DONE, &huge);
        let mut state = L12HostState::new();
        let spec = L12BlockSpec {
            source: 0..10,
            first_line: 0,
            last_line: 1,
            module: "plot".to_string(),
            width: MAX_TEXTURE_SIDE + 1,
            height: 1,
        };
        assert!(feed_l12_frame(&mut state, &spec, &big_frame).is_err());

        // Cursor movement off the fence (already after "done" via End on line 0
        // is still inside; tap the "done" line instead) lets the waiting card
        // paint.
        assert!(host.pointer_down(20, 8 + 16 * 3 + 4));
        assert!(host.render());
        let blocks = host.math_blocks();
        assert_eq!(blocks.len(), 1);
        assert!(blocks
            .first()
            .is_some_and(|block| block.rows >= 2));
    }
}
