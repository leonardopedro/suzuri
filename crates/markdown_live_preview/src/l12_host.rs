//! L12 validated GPU texture block host renderer: mounts the result of a
//! validated GPU batch as a host figure block.
//!
//! The wire grammar lives in `host_protocol::l12`, shared with the Tier-0 CPU
//! host. A module sends a batch (L12 stage A); the host runs it through the GPU
//! worker and receives one response frame. The host builds a GPUI
//! `RenderImage` from the validated pixels and renders it inside the block.
//! Nothing but bytes crosses the sandbox boundary.

use std::sync::Arc;

use gpui::{AnyElement, IntoElement, ParentElement, RenderImage, Styled, px, rgb};

use super::l10_host::sanitize_ui_text;

pub use host_protocol::l12::{
    LFI_GPU_REPLAY, LFI_GPU_TEXTURE, MAX_REPLAY_BYTES, MAX_TEXTURE_PIXELS, MAX_TEXTURE_SIDE,
    REPLAY_DONE, REPLAY_VERSION, Response, RESPONSE_HEADER_BYTES, TexturePixels, decode_response,
    decode_texture, texture_from_words, L12Spec, parse_l12_info,
};

/// A validated texture block ready for the host renderer. The `image` holds
/// BGRA bytes, the order GPUI's `RenderImage` expects.
pub struct Texture {
    width: u32,
    height: u32,
    image: Arc<RenderImage>,
}

impl std::fmt::Debug for Texture {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Texture")
            .field("width", &self.width)
            .field("height", &self.height)
            .finish()
    }
}

impl Clone for Texture {
    fn clone(&self) -> Self {
        Self {
            width: self.width,
            height: self.height,
            image: Arc::clone(&self.image),
        }
    }
}

impl Texture {
    /// Checks one GPU response frame against the block's pixel size and builds
    /// the host image. The only input is frame bytes; no handle is accepted.
    pub fn from_response(frame: &[u8], width: u32, height: u32) -> Result<Self, String> {
        let texture = decode_texture(frame, width, height)?;
        Self::from_pixels(&texture)
    }

    /// Builds a texture from little-endian RGBA pixel words.
    pub fn from_words(output: &[u8], width: u32, height: u32) -> Result<Self, String> {
        let texture = texture_from_words(output, width, height)?;
        Self::from_pixels(&texture)
    }

    fn from_pixels(texture: &TexturePixels) -> Result<Self, String> {
        let buffer = image::RgbaImage::from_raw(
            texture.width,
            texture.height,
            texture.bgra.clone(),
        )
        .ok_or_else(|| format!("{LFI_GPU_TEXTURE}: the pixel buffer does not fit"))?;
        let image = Arc::new(RenderImage::new(vec![image::Frame::new(buffer)]));
        Ok(Self {
            width: texture.width,
            height: texture.height,
            image,
        })
    }

    pub fn width(&self) -> u32 {
        self.width
    }

    pub fn height(&self) -> u32 {
        self.height
    }

    /// The BGRA bytes `RenderImage` would draw.
    pub fn bgra_bytes(&self) -> Option<&[u8]> {
        self.image.as_bytes(0)
    }

    pub fn render(&self) -> AnyElement {
        gpui::img(Arc::clone(&self.image))
            .w(px(self.width as f32))
            .h(px(self.height as f32))
            .into_any_element()
    }
}

/// Renders the inline fail-closed diagnostic for a refused L12 frame, so a bad
/// response stays inside its block and leaves host chrome untouched.
pub fn render_refusal(error: &str) -> AnyElement {
    let ink: gpui::Hsla = rgb(0x1A1A1A).into();
    gpui::div()
        .px(px(8.0))
        .py(px(4.0))
        .rounded_md()
        .bg(rgb(0xE3A008))
        .text_color(ink)
        .child(format!("L12 refused: {}", sanitize_ui_text(error)))
        .into_any_element()
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui::InteractiveElement as _;

    fn response_frame(status: i64, output: &[u8]) -> Vec<u8> {
        let mut frame = Vec::with_capacity(RESPONSE_HEADER_BYTES + output.len());
        frame.push(REPLAY_VERSION);
        frame.extend_from_slice(&status.to_le_bytes());
        frame.extend_from_slice(&(output.len() as u32).to_le_bytes());
        frame.extend_from_slice(output);
        frame
    }

    #[test]
    fn response_frames_match_the_upstream_replayer_layout() {
        let frame = response_frame(REPLAY_DONE, &[1, 2, 3, 4]);
        assert_eq!(frame[0], 1);
        assert_eq!(&frame[1..9], &0i64.to_le_bytes());
        assert_eq!(&frame[9..13], &4u32.to_le_bytes());
        assert_eq!(&frame[13..], &[1, 2, 3, 4]);
        let decoded = decode_response(&frame).expect("a valid frame");
        assert_eq!(decoded.status, REPLAY_DONE);
        assert_eq!(decoded.output, &[1, 2, 3, 4]);

        let lost = response_frame(-9, &[]);
        assert_eq!(decode_response(&lost).expect("a status frame").status, -9);

        let short = &frame[..RESPONSE_HEADER_BYTES - 1];
        assert!(
            decode_response(short)
                .expect_err("a short frame")
                .starts_with(LFI_GPU_REPLAY)
        );

        let mut wrong_version = frame.clone();
        wrong_version[0] = 2;
        assert!(
            decode_response(&wrong_version)
                .expect_err("a foreign version")
                .starts_with(LFI_GPU_REPLAY)
        );

        let mut trailing = frame.clone();
        trailing.push(0);
        assert!(
            decode_response(&trailing)
                .expect_err("trailing bytes")
                .starts_with(LFI_GPU_REPLAY)
        );

        let mut over_cap = vec![REPLAY_VERSION];
        over_cap.extend_from_slice(&0i64.to_le_bytes());
        over_cap.extend_from_slice(&((MAX_REPLAY_BYTES + 1) as u32).to_le_bytes());
        assert!(
            decode_response(&over_cap)
                .expect_err("a body past the cap")
                .starts_with(LFI_GPU_REPLAY)
        );
    }

    #[test]
    fn a_validated_texture_becomes_a_render_image() {
        // 2x1 pixels: RGBA (1,2,3,4) and (5,6,7,8), packed little-endian.
        let words = [
            1u32 | (2 << 8) | (3 << 16) | (4 << 24),
            5u32 | (6 << 8) | (7 << 16) | (8 << 24),
        ];
        let mut output = Vec::new();
        for word in words {
            output.extend_from_slice(&word.to_le_bytes());
        }
        let frame = response_frame(REPLAY_DONE, &output);
        let texture = Texture::from_response(&frame, 2, 1).expect("a validated texture");
        assert_eq!((texture.width(), texture.height()), (2, 1));
        assert_eq!(
            texture.bgra_bytes().expect("one frame"),
            &[3, 2, 1, 4, 7, 6, 5, 8],
            "RenderImage takes BGRA bytes"
        );
    }

    #[test]
    fn bad_status_and_texture_bounds_are_refused() {
        let output = [0u8; 16];
        let failed = response_frame(-9, &output);
        let error =
            Texture::from_response(&failed, 2, 2).expect_err("a device-lost response is refused");
        assert!(error.starts_with(LFI_GPU_TEXTURE), "{error}");

        let frame = response_frame(REPLAY_DONE, &output);
        let short = Texture::from_response(&frame, 3, 2).expect_err("too few bytes");
        assert!(short.starts_with(LFI_GPU_TEXTURE), "{short}");

        let zero = Texture::from_response(&frame, 0, 4).expect_err("zero pixels");
        assert!(zero.starts_with(LFI_GPU_TEXTURE), "{zero}");

        let side = Texture::from_response(&frame, MAX_TEXTURE_SIDE + 1, 1)
            .expect_err("a side past the cap");
        assert!(side.starts_with(LFI_GPU_TEXTURE), "{side}");

        let big_output = vec![0u8; MAX_REPLAY_BYTES];
        let big = response_frame(REPLAY_DONE, &big_output);
        let pixels = MAX_TEXTURE_PIXELS + 1;
        let area = Texture::from_response(&big, pixels, 1).expect_err("too many pixels");
        assert!(area.starts_with(LFI_GPU_TEXTURE), "{area}");
    }

    #[gpui::test]
    fn a_texture_and_a_refusal_paint_inside_a_window(cx: &mut gpui::TestAppContext) {
        crate::tests::init_test(cx);
        let frame = response_frame(REPLAY_DONE, &[0u8; 2 * 2 * 4]);
        let texture = Texture::from_response(&frame, 2, 2).expect("a validated texture");
        let refusal = format!("{LFI_GPU_TEXTURE} status -9 is not REPLAY_DONE (0)");

        struct L12Probe {
            texture: Texture,
            refusal: String,
        }
        impl gpui::Render for L12Probe {
            fn render(
                &mut self,
                _window: &mut gpui::Window,
                _cx: &mut gpui::Context<Self>,
            ) -> impl IntoElement {
                gpui::div()
                    .flex()
                    .flex_col()
                    .child(
                        gpui::div()
                            .debug_selector(|| "l12-texture".into())
                            .child(self.texture.render()),
                    )
                    .child(
                        gpui::div()
                            .debug_selector(|| "l12-refusal".into())
                            .child(render_refusal(&self.refusal)),
                    )
            }
        }

        let (view, cx) = cx.add_window_view(|_, _| L12Probe { texture, refusal });
        cx.simulate_resize(gpui::size(gpui::px(360.), gpui::px(800.)));
        cx.run_until_parked();
        cx.draw(
            gpui::point(gpui::px(0.), gpui::px(0.)),
            gpui::size(gpui::px(360.), gpui::px(800.)),
            |_window, _cx| view.clone().into_any_element(),
        );
        cx.run_until_parked();
        assert!(
            cx.debug_bounds("l12-texture")
                .is_some_and(|bounds| bounds.size.height > px(0.)),
            "the validated texture paints"
        );
        assert!(
            cx.debug_bounds("l12-refusal")
                .is_some_and(|bounds| bounds.size.height > px(0.)),
            "the refusal diagnostic paints"
        );
    }
}
