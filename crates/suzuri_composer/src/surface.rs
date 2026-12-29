//! Damage-tracked CPU framebuffer for the Tier-0 host (the `ANativeWindow`
//! CPU-blit path).
//!
//! The host keeps one BGRA pixel buffer and a damage tile grid. Drawing marks
//! damage; `present_into` copies only the damaged tiles into the caller's
//! window buffer and consumes the damage, so an idle surface returns `None`
//! and submits no frame.

use crate::tiles::{DamageTiles, Rect};

/// Bytes per pixel in the host pixel buffer and window buffer (BGRA).
pub const BYTES_PER_PIXEL: usize = 4;

/// A straight-alpha colour in the order callers think in. The buffer stores
/// BGRA for the Android window.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Color {
    pub r: u8,
    pub g: u8,
    pub b: u8,
    pub a: u8,
}

/// A failure to build or present a CPU surface.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SurfaceError {
    /// The pixel buffer size would overflow the address space.
    TooLarge { width: u32, height: u32 },
    /// The window buffer cannot hold a full frame with this stride.
    BufferTooSmall { needed: usize, provided: usize },
}

/// The tiles copied into the window buffer by one presented frame.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PresentedFrame {
    pub tiles: Vec<Rect>,
}

/// Channel order the window buffer expects. The host pixel buffer is BGRA;
/// `ANativeWindow` buffers on Android expect RGBA.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PixelOrder {
    Bgra,
    Rgba,
}

/// A CPU pixel buffer with damage-tracked tile presentation.
pub struct CpuSurface {
    width: u32,
    height: u32,
    stride: usize,
    pixels: Vec<u8>,
    damage: DamageTiles,
    frames_submitted: u64,
    tiles_presented: u64,
}

impl CpuSurface {
    pub fn new(width: u32, height: u32) -> Result<Self, SurfaceError> {
        let pixels = buffer_len(width, height, width as usize * BYTES_PER_PIXEL)?;
        Ok(Self {
            width,
            height,
            stride: width as usize * BYTES_PER_PIXEL,
            pixels: vec![0; pixels],
            damage: DamageTiles::new(width, height),
            frames_submitted: 0,
            tiles_presented: 0,
        })
    }

    pub fn width(&self) -> u32 {
        self.width
    }

    pub fn height(&self) -> u32 {
        self.height
    }

    /// The row pitch of the pixel buffer and of the window buffer it expects.
    pub fn stride(&self) -> usize {
        self.stride
    }

    /// True when no draw happened since the last present.
    pub fn is_idle(&self) -> bool {
        !self.damage.has_damage()
    }

    pub fn dirty_tile_count(&self) -> usize {
        self.damage.dirty_count()
    }

    pub fn frames_submitted(&self) -> u64 {
        self.frames_submitted
    }

    pub fn tiles_presented(&self) -> u64 {
        self.tiles_presented
    }

    /// Resize the viewport and invalidate every visible tile.
    pub fn resize(&mut self, width: u32, height: u32) -> Result<(), SurfaceError> {
        if self.width == width && self.height == height {
            return Ok(());
        }
        let pixels = buffer_len(width, height, width as usize * BYTES_PER_PIXEL)?;
        self.width = width;
        self.height = height;
        self.stride = width as usize * BYTES_PER_PIXEL;
        self.pixels = vec![0; pixels];
        self.damage.resize(width, height);
        Ok(())
    }

    /// Fill a clipped rectangle and mark the tiles it covers dirty. A
    /// rectangle outside the viewport changes nothing and marks no damage.
    pub fn fill_rect(&mut self, rect: Rect, color: Color) {
        let Some(clip) = clip_rect(rect, self.width, self.height) else {
            return;
        };
        let width = self.width as usize;
        for y in clip.y as usize..(clip.y as usize + clip.height as usize) {
            let row_start = (y * width + clip.x as usize) * BYTES_PER_PIXEL;
            let row_end = row_start + clip.width as usize * BYTES_PER_PIXEL;
            let Some(row) = self.pixels.get_mut(row_start..row_end) else {
                continue;
            };
            for pixel in row.chunks_exact_mut(BYTES_PER_PIXEL) {
                pixel[0] = color.b;
                pixel[1] = color.g;
                pixel[2] = color.r;
                pixel[3] = color.a;
            }
        }
        self.damage.mark_dirty(rect);
    }

    /// Read one pixel as `Color`, if it lies inside the surface.
    pub fn pixel(&self, x: u32, y: u32) -> Option<Color> {
        if x >= self.width || y >= self.height {
            return None;
        }
        let offset = (y as usize * self.stride) + x as usize * BYTES_PER_PIXEL;
        let pixel = self.pixels.get(offset..offset + BYTES_PER_PIXEL)?;
        Some(Color {
            b: pixel[0],
            g: pixel[1],
            r: pixel[2],
            a: pixel[3],
        })
    }

    /// Copy the whole surface as premultiplied RGBA pixels, the layout
    /// `blend_rgba` expects. Untouched pixels stay fully transparent.
    pub fn to_premultiplied_rgba(&self) -> Vec<u8> {
        let pixel_count = self.width as usize * self.height as usize;
        let mut out = Vec::with_capacity(pixel_count * BYTES_PER_PIXEL);
        for pixel in self.pixels.chunks_exact(BYTES_PER_PIXEL) {
            let alpha = pixel[3];
            let red = pixel[2];
            let green = pixel[1];
            let blue = pixel[0];
            out.push(((u32::from(red) * u32::from(alpha) + 127) / 255) as u8);
            out.push(((u32::from(green) * u32::from(alpha) + 127) / 255) as u8);
            out.push(((u32::from(blue) * u32::from(alpha) + 127) / 255) as u8);
            out.push(alpha);
        }
        out
    }

    /// Blend a premultiplied RGBA image at `(x, y)` over the surface. Pixels
    /// outside the viewport are clipped and only the visible rectangle is
    /// marked dirty. Returns `None` when nothing is visible or the image data
    /// is too short.
    pub fn blend_rgba(
        &mut self,
        x: i32,
        y: i32,
        width: u32,
        height: u32,
        pixels: &[u8],
    ) -> Option<Rect> {
        let viewport = Rect::new(0, 0, self.width, self.height);
        self.blend_rgba_clipped(x, y, width, height, pixels, viewport)
    }

    /// Like [`CpuSurface::blend_rgba`], but the image is also clipped to
    /// `clip` so a caller can keep a bitmap inside a text cell span or row.
    /// The image still must hold `width * height * 4` bytes; pixels outside
    /// the clip are ignored.
    pub fn blend_rgba_clipped(
        &mut self,
        x: i32,
        y: i32,
        width: u32,
        height: u32,
        pixels: &[u8],
        clip: Rect,
    ) -> Option<Rect> {
        if width == 0 || height == 0 || clip.width == 0 || clip.height == 0 {
            return None;
        }
        let expected = (width as usize)
            .checked_mul(height as usize)?
            .checked_mul(BYTES_PER_PIXEL)?;
        if pixels.len() < expected {
            return None;
        }
        let clip_left = i64::from(clip.x);
        let clip_top = i64::from(clip.y);
        let clip_right = clip_left + i64::from(clip.width);
        let clip_bottom = clip_top + i64::from(clip.height);
        let left = i64::from(x).max(clip_left).clamp(0, i64::from(self.width));
        let top = i64::from(y).max(clip_top).clamp(0, i64::from(self.height));
        let right = (i64::from(x) + i64::from(width))
            .min(clip_right)
            .clamp(0, i64::from(self.width));
        let bottom = (i64::from(y) + i64::from(height))
            .min(clip_bottom)
            .clamp(0, i64::from(self.height));
        if right <= left || bottom <= top {
            return None;
        }
        for target_y in top..bottom {
            let source_y = (target_y - i64::from(y)) as usize;
            for target_x in left..right {
                let source_x = (target_x - i64::from(x)) as usize;
                let source_offset = (source_y * width as usize + source_x) * BYTES_PER_PIXEL;
                let Some(source) = pixels.get(source_offset..source_offset + BYTES_PER_PIXEL) else {
                    continue;
                };
                let target_offset =
                    target_y as usize * self.stride + target_x as usize * BYTES_PER_PIXEL;
                let Some(target) = self.pixels.get_mut(target_offset..target_offset + BYTES_PER_PIXEL)
                else {
                    continue;
                };
                let alpha = u32::from(source[3]);
                let inverse = 255 - alpha;
                let blend = |source_channel: u8, target_channel: u8| -> u8 {
                    let source_premultiplied = u32::from(source_channel);
                    let target_part = u32::from(target_channel) * inverse;
                    ((source_premultiplied * 255 + target_part) / 255).min(255) as u8
                };
                // Source is premultiplied RGBA; target is opaque BGRA.
                target[0] = blend(source[2], target[0]);
                target[1] = blend(source[1], target[1]);
                target[2] = blend(source[0], target[2]);
                target[3] = blend(source[3], target[3]);
            }
        }
        let rect = Rect::new(
            left as i32,
            top as i32,
            (right - left) as u32,
            (bottom - top) as u32,
        );
        self.damage.mark_dirty(rect);
        Some(rect)
    }

    /// Copy a viewport rectangle as RGBA bytes in row-major order. Returns
    /// `None` when the rectangle is empty, leaves the surface, or the size
    /// overflows.
    pub fn region_rgba(&self, rect: Rect) -> Option<Vec<u8>> {
        if rect.width == 0 || rect.height == 0 || rect.x < 0 || rect.y < 0 {
            return None;
        }
        let left = rect.x as u32;
        let top = rect.y as u32;
        let right = left.checked_add(rect.width)?;
        let bottom = top.checked_add(rect.height)?;
        if right > self.width || bottom > self.height {
            return None;
        }
        let row_bytes = rect.width as usize * BYTES_PER_PIXEL;
        let mut out = Vec::with_capacity(row_bytes.checked_mul(rect.height as usize)?);
        for y in top..bottom {
            let start = y as usize * self.stride + left as usize * BYTES_PER_PIXEL;
            let row = self.pixels.get(start..start + row_bytes)?;
            for pixel in row.chunks_exact(BYTES_PER_PIXEL) {
                out.extend_from_slice(&[pixel[2], pixel[1], pixel[0], pixel[3]]);
            }
        }
        Some(out)
    }

    /// Copy the damaged tiles into `window`, a BGRA buffer with the same
    /// stride. Returns `None` without touching `window` when idle.
    pub fn present_into(&mut self, window: &mut [u8]) -> Result<Option<PresentedFrame>, SurfaceError> {
        self.present_into_with(window, self.stride, PixelOrder::Bgra)
    }

    /// Copy the damaged tiles into `window` with an explicit row pitch and
    /// channel order. Returns `None` without touching `window` when idle.
    pub fn present_into_with(
        &mut self,
        window: &mut [u8],
        stride: usize,
        order: PixelOrder,
    ) -> Result<Option<PresentedFrame>, SurfaceError> {
        let needed = buffer_len(
            self.width,
            self.height,
            stride,
        )
        .map_err(|_| SurfaceError::TooLarge {
            width: self.width,
            height: self.height,
        })?;
        if stride < self.stride {
            return Err(SurfaceError::BufferTooSmall {
                needed: self.stride,
                provided: stride,
            });
        }
        if window.len() < needed {
            return Err(SurfaceError::BufferTooSmall {
                needed,
                provided: window.len(),
            });
        }
        if !self.damage.has_damage() {
            return Ok(None);
        }
        let damage = self.damage.take_damage();
        let mut tiles = Vec::with_capacity(damage.len());
        for index in damage {
            let Some(rect) = self.damage.tile_rect(index) else {
                continue;
            };
            copy_tile(
                &self.pixels,
                self.stride,
                window,
                stride,
                rect,
                order,
            );
            tiles.push(rect);
            self.tiles_presented += 1;
        }
        if tiles.is_empty() {
            return Ok(None);
        }
        self.frames_submitted += 1;
        Ok(Some(PresentedFrame { tiles }))
    }
}

fn buffer_len(width: u32, height: u32, stride: usize) -> Result<usize, SurfaceError> {
    if width == 0 || height == 0 {
        return Ok(0);
    }
    stride
        .checked_mul(height as usize)
        .ok_or(SurfaceError::TooLarge { width, height })
}

/// Clips `rect` to the viewport. Returns `None` when the result has no area.
fn clip_rect(rect: Rect, width: u32, height: u32) -> Option<Rect> {
    let left = i64::from(rect.x).max(0);
    let top = i64::from(rect.y).max(0);
    let right = (i64::from(rect.x) + i64::from(rect.width)).min(i64::from(width));
    let bottom = (i64::from(rect.y) + i64::from(rect.height)).min(i64::from(height));
    if right <= left || bottom <= top {
        return None;
    }
    Some(Rect::new(
        left as i32,
        top as i32,
        (right - left) as u32,
        (bottom - top) as u32,
    ))
}

fn copy_tile(
    source: &[u8],
    source_stride: usize,
    target: &mut [u8],
    target_stride: usize,
    rect: Rect,
    order: PixelOrder,
) {
    let row_bytes = rect.width as usize * BYTES_PER_PIXEL;
    for row in 0..rect.height as usize {
        let y = rect.y as usize + row;
        let source_start = y * source_stride + rect.x as usize * BYTES_PER_PIXEL;
        let target_start = y * target_stride + rect.x as usize * BYTES_PER_PIXEL;
        let Some(source_row) = source.get(source_start..source_start + row_bytes) else {
            continue;
        };
        let Some(target_row) = target.get_mut(target_start..target_start + row_bytes) else {
            continue;
        };
        match order {
            PixelOrder::Bgra => target_row.copy_from_slice(source_row),
            PixelOrder::Rgba => {
                for (target_pixel, source_pixel) in target_row
                    .chunks_exact_mut(BYTES_PER_PIXEL)
                    .zip(source_row.chunks_exact(BYTES_PER_PIXEL))
                {
                    target_pixel[0] = source_pixel[2];
                    target_pixel[1] = source_pixel[1];
                    target_pixel[2] = source_pixel[0];
                    target_pixel[3] = source_pixel[3];
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tiles::TILE_SIZE;

    const RED: Color = Color {
        r: 255,
        g: 0,
        b: 0,
        a: 255,
    };
    const BLUE: Color = Color {
        r: 0,
        g: 0,
        b: 255,
        a: 255,
    };

    #[test]
    fn blend_rgba_composites_and_clips_to_the_viewport() {
        let mut surface = CpuSurface::new(64, 64).expect("surface");
        surface.fill_rect(Rect::new(0, 0, 64, 64), Color { r: 255, g: 255, b: 255, a: 255 });
        // One half-transparent black pixel (premultiplied RGBA).
        let image = [0u8, 0, 0, 128];
        let rect = surface
            .blend_rgba(-1, -1, 2, 2, &image.repeat(4))
            .expect("visible blend");
        assert_eq!(rect, Rect::new(0, 0, 1, 1));
        // 255 * (255 - 128) / 255 = 127.
        assert_eq!(
            surface.pixel(0, 0),
            Some(Color { r: 127, g: 127, b: 127, a: 255 })
        );
        // Off-screen images mark nothing.
        assert_eq!(surface.blend_rgba(100, 100, 2, 2, &[0u8; 16]), None);
        assert_eq!(surface.blend_rgba(0, 0, 2, 2, &[0u8; 3]), None);
    }

    #[test]
    fn rgba_present_swaps_channels_and_honors_a_larger_window_stride() {
        let mut surface = CpuSurface::new(64, 64).expect("surface");
        surface.fill_rect(Rect::new(0, 0, 64, 64), RED);
        // A window buffer with 8 bytes of row padding.
        let stride = surface.stride() + 8;
        let mut window = vec![0u8; stride * 64];
        assert!(surface
            .present_into_with(&mut window, stride, PixelOrder::Rgba)
            .expect("present")
            .is_some());
        // RED is (r=255,g=0,b=0,a=255), so RGBA bytes are FF 00 00 FF.
        assert_eq!(&window[0..4], &[255, 0, 0, 255]);
        // The padding bytes stay untouched.
        assert_eq!(&window[surface.stride()..stride], &[0u8; 8]);
        // The next row starts at the padded stride.
        assert_eq!(&window[stride..stride + 4], &[255, 0, 0, 255]);
    }

    #[test]
    fn first_present_submits_every_tile_then_idles() {
        let mut surface = CpuSurface::new(512, 300).expect("surface");
        let mut window = vec![0u8; surface.stride() * 300];
        let frame = surface
            .present_into(&mut window)
            .expect("present")
            .expect("first frame is not idle");
        assert_eq!(frame.tiles.len(), 4);
        assert_eq!(surface.frames_submitted(), 1);
        assert_eq!(surface.tiles_presented(), 4);
        assert!(surface.is_idle());
        assert_eq!(surface.present_into(&mut window).expect("present"), None);
        assert_eq!(surface.frames_submitted(), 1);
    }

    #[test]
    fn fill_stores_bgra_and_marks_only_covering_tiles() {
        let mut surface = CpuSurface::new(600, 600).expect("surface");
        let mut window = vec![0u8; surface.stride() * 600];
        surface.present_into(&mut window).expect("present");

        surface.fill_rect(Rect::new(260, 260, 10, 10), BLUE);
        assert_eq!(surface.pixel(260, 260), Some(BLUE));
        assert_eq!(surface.pixel(269, 269), Some(BLUE));
        assert_eq!(surface.pixel(270, 270), Some(Color { r: 0, g: 0, b: 0, a: 0 }));
        assert_eq!(surface.pixel(700, 700), None);
        assert_eq!(surface.dirty_tile_count(), 1);

        let frame = surface
            .present_into(&mut window)
            .expect("present")
            .expect("one tile");
        assert_eq!(frame.tiles, vec![Rect::new(256, 256, 256, 256)]);
        let offset = 260 * surface.stride() + 260 * BYTES_PER_PIXEL;
        assert_eq!(&window[offset..offset + 4], &[255, 0, 0, 255]);
    }

    #[test]
    fn burst_fills_between_frames_coalesce() {
        let mut surface = CpuSurface::new(800, 800).expect("surface");
        let mut window = vec![0u8; surface.stride() * 800];
        surface.present_into(&mut window).expect("present");

        surface.fill_rect(Rect::new(10, 20, 30, 40), RED);
        surface.fill_rect(Rect::new(100, 100, 50, 50), BLUE);
        surface.fill_rect(Rect::new(300, 300, 10, 10), RED);
        let frame = surface
            .present_into(&mut window)
            .expect("present")
            .expect("damaged");
        assert_eq!(frame.tiles.len(), 2);
        assert_eq!(surface.frames_submitted(), 2);
    }

    #[test]
    fn fill_clips_to_the_viewport_without_marking_outside_damage() {
        let mut surface = CpuSurface::new(300, 300).expect("surface");
        let mut window = vec![0u8; surface.stride() * 300];
        surface.present_into(&mut window).expect("present");

        surface.fill_rect(Rect::new(-4, -4, 2, 2), RED);
        surface.fill_rect(Rect::new(400, 0, 10, 10), RED);
        assert!(surface.is_idle());

        surface.fill_rect(Rect::new(-4, 290, 10, 10), RED);
        assert_eq!(surface.dirty_tile_count(), 1);
        assert_eq!(surface.pixel(0, 290), Some(RED));
        assert_eq!(surface.pixel(5, 290), Some(RED));
        assert_eq!(surface.pixel(6, 290), Some(Color { r: 0, g: 0, b: 0, a: 0 }));
    }

    #[test]
    fn resize_reallocates_and_invalidates() {
        let mut surface = CpuSurface::new(512, 512).expect("surface");
        let mut window = vec![0u8; surface.stride() * 512];
        surface.present_into(&mut window).expect("present");
        surface.resize(512, 512).expect("resize");
        assert!(surface.is_idle());

        surface.resize(300, 300).expect("resize");
        assert_eq!(surface.width(), 300);
        assert_eq!(surface.height(), 300);
        assert_eq!(surface.dirty_tile_count(), 4);
        let mut small = vec![0u8; surface.stride() * 300];
        let frame = surface
            .present_into(&mut small)
            .expect("present")
            .expect("resized frame");
        assert_eq!(frame.tiles.len(), 4);
    }

    #[test]
    fn small_window_buffer_is_refused_without_consuming_damage() {
        let mut surface = CpuSurface::new(256, 256).expect("surface");
        let mut window = vec![0u8; 16];
        let error = surface.present_into(&mut window).expect_err("buffer too small");
        assert_eq!(
            error,
            SurfaceError::BufferTooSmall {
                needed: 256 * 256 * BYTES_PER_PIXEL,
                provided: 16,
            }
        );
        assert_eq!(surface.frames_submitted(), 0);
        assert_eq!(surface.dirty_tile_count(), 1);
    }

    #[test]
    fn tile_size_is_a_whole_number_of_pixels() {
        assert_eq!(TILE_SIZE % 4, 0);
    }
}
