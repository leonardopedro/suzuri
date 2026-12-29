//! L12 validated GPU texture response grammar.
//!
//! Mirrors `../australVM/safestos/gpu/src/replayer.rs`:
//!
//! ```text
//! response = version:u8 status:i64 out_len:u32 out:[u8; out_len]
//! ```
//!
//! `out` is little-endian 32-bit pixel words in `0xAABBGGRR` byte order
//! (`R` lowest). The host turns those bytes into its own image; a cell never
//! receives a texture or device handle.

use std::fmt;

/// The response frame version, matching the upstream GPU replayer.
pub const REPLAY_VERSION: u8 = 1;
/// Response header: version, status, output length.
pub const RESPONSE_HEADER_BYTES: usize = 1 + 8 + 4;
/// The status word a worker writes for a frame it executed.
pub const REPLAY_DONE: i64 = 0;
/// The most bytes one response frame may carry (the L9 message cap).
pub const MAX_REPLAY_BYTES: usize = 64 * 1024;
/// The frame is not a GPU replayer response this grammar admits.
pub const LFI_GPU_REPLAY: &str = "LFI-7156";
/// A response whose status or texture bytes this host refuses to mount.
pub const LFI_GPU_TEXTURE: &str = "LFI-7157";
/// Longest side a texture block may declare, in pixels.
pub const MAX_TEXTURE_SIDE: u32 = 2048;
/// Most pixels a texture block may carry in one 64 KiB response frame.
pub const MAX_TEXTURE_PIXELS: u32 = (MAX_REPLAY_BYTES / 4) as u32;

/// Parsed info string of an `l12` texture fence.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct L12Spec {
    pub module: String,
    pub width: u32,
    pub height: u32,
}

/// Read a fenced block's info string as an `l12` texture declaration. `w` and
/// `h` are required positive pixel counts; any unknown or malformed option
/// leaves the fence as an ordinary code block.
pub fn parse_l12_info(info: &str) -> Option<L12Spec> {
    let mut rest = info.trim_start();
    let name_end = rest.find(char::is_whitespace).unwrap_or(rest.len());
    if &rest[..name_end] != "l12" {
        return None;
    }
    rest = &rest[name_end..];
    let mut module = String::new();
    let mut width = None;
    let mut height = None;
    for (key, value) in crate::l10::option_pairs(rest)? {
        match key {
            "module" => module = value.to_string(),
            "w" => {
                let size = value.strip_suffix("px").unwrap_or(value).parse::<u32>().ok()?;
                if size == 0 {
                    return None;
                }
                width = Some(size);
            }
            "h" => {
                let size = value.strip_suffix("px").unwrap_or(value).parse::<u32>().ok()?;
                if size == 0 {
                    return None;
                }
                height = Some(size);
            }
            _ => return None,
        }
    }
    Some(L12Spec {
        module,
        width: width?,
        height: height?,
    })
}

/// A frame decoded from the GPU worker.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Response<'a> {
    pub status: i64,
    pub output: &'a [u8],
}

/// Parses a response frame into its status and output bytes. Mirrors the
/// upstream `replayer::decode_response`: the header is length checked first,
/// the version must match, the declared length is capped before the body is
/// read, and trailing bytes are refused.
pub fn decode_response(frame: &[u8]) -> Result<Response<'_>, String> {
    if frame.len() < RESPONSE_HEADER_BYTES {
        return Err(format!(
            "{LFI_GPU_REPLAY}: a {}-byte frame is shorter than the \
             {RESPONSE_HEADER_BYTES}-byte header",
            frame.len()
        ));
    }
    if frame[0] != REPLAY_VERSION {
        return Err(format!(
            "{LFI_GPU_REPLAY}: frame version {} is not {REPLAY_VERSION}",
            frame[0]
        ));
    }
    let status = i64::from_le_bytes(
        frame[1..9]
            .try_into()
            .map_err(|_| format!("{LFI_GPU_REPLAY}: a short status field"))?,
    );
    let len = u32::from_le_bytes(
        frame[9..13]
            .try_into()
            .map_err(|_| format!("{LFI_GPU_REPLAY}: a short length field"))?,
    ) as usize;
    if len > MAX_REPLAY_BYTES {
        return Err(format!(
            "{LFI_GPU_REPLAY}: a {len}-byte response body exceeds the cap of \
             {MAX_REPLAY_BYTES}"
        ));
    }
    let remaining = frame.len() - RESPONSE_HEADER_BYTES;
    let output = frame
        .get(RESPONSE_HEADER_BYTES..RESPONSE_HEADER_BYTES + len)
        .ok_or_else(|| {
            format!(
                "{LFI_GPU_REPLAY}: a declared length of {len} byte(s) runs past the \
                 remaining {remaining}"
            )
        })?;
    if frame.len() != RESPONSE_HEADER_BYTES + len {
        return Err(format!(
            "{LFI_GPU_REPLAY}: {} trailing byte(s) after the response body",
            frame.len() - RESPONSE_HEADER_BYTES - len
        ));
    }
    Ok(Response { status, output })
}

/// A validated texture block: BGRA pixels the host can upload or blend.
#[derive(Clone, PartialEq, Eq)]
pub struct TexturePixels {
    pub width: u32,
    pub height: u32,
    /// Row-major BGRA bytes, `width * height * 4` long.
    pub bgra: Vec<u8>,
}

impl fmt::Debug for TexturePixels {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TexturePixels")
            .field("width", &self.width)
            .field("height", &self.height)
            .finish()
    }
}

/// Checks one GPU response frame against the block's pixel size and converts
/// its little-endian RGBA words to BGRA bytes. The only input is frame bytes;
/// no handle is accepted.
pub fn decode_texture(frame: &[u8], width: u32, height: u32) -> Result<TexturePixels, String> {
    let response = decode_response(frame)?;
    if response.status != REPLAY_DONE {
        return Err(format!(
            "{LFI_GPU_TEXTURE}: status {} is not REPLAY_DONE ({REPLAY_DONE})",
            response.status
        ));
    }
    texture_from_words(response.output, width, height)
}

/// Builds validated BGRA pixels from little-endian RGBA pixel words.
pub fn texture_from_words(
    output: &[u8],
    width: u32,
    height: u32,
) -> Result<TexturePixels, String> {
    if width == 0 || height == 0 {
        return Err(format!(
            "{LFI_GPU_TEXTURE}: a {width}x{height} texture has no pixels"
        ));
    }
    if width > MAX_TEXTURE_SIDE || height > MAX_TEXTURE_SIDE {
        return Err(format!(
            "{LFI_GPU_TEXTURE}: a {width}x{height} texture exceeds the \
             {MAX_TEXTURE_SIDE}-pixel side cap"
        ));
    }
    let pixels = width.checked_mul(height).ok_or_else(|| {
        format!("{LFI_GPU_TEXTURE}: a {width}x{height} texture overflows its pixel count")
    })?;
    if pixels > MAX_TEXTURE_PIXELS {
        return Err(format!(
            "{LFI_GPU_TEXTURE}: a {width}x{height} texture has {pixels} pixel(s), past the \
             cap of {MAX_TEXTURE_PIXELS}"
        ));
    }
    let expected = pixels as usize * 4;
    if output.len() != expected {
        return Err(format!(
            "{LFI_GPU_TEXTURE}: a {width}x{height} texture needs {expected} byte(s), got {}",
            output.len()
        ));
    }
    let mut bgra = Vec::with_capacity(expected);
    for pixel in output.chunks_exact(4) {
        bgra.extend_from_slice(&[pixel[2], pixel[1], pixel[0], pixel[3]]);
    }
    Ok(TexturePixels {
        width,
        height,
        bgra,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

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
    }

    #[test]
    fn texture_words_convert_to_bgra_and_bad_bounds_are_refused() {
        let words = [
            1u32 | (2 << 8) | (3 << 16) | (4 << 24),
            5u32 | (6 << 8) | (7 << 16) | (8 << 24),
        ];
        let mut output = Vec::new();
        for word in words {
            output.extend_from_slice(&word.to_le_bytes());
        }
        let texture = texture_from_words(&output, 2, 1).expect("a valid texture");
        assert_eq!((texture.width, texture.height), (2, 1));
        assert_eq!(texture.bgra, [3, 2, 1, 4, 7, 6, 5, 8]);

        let frame = response_frame(REPLAY_DONE, &[0u8; 16]);
        assert!(
            decode_texture(&response_frame(-9, &[0u8; 16]), 2, 2)
                .expect_err("device lost")
                .starts_with(LFI_GPU_TEXTURE)
        );
        assert!(decode_texture(&frame, 3, 2)
            .expect_err("too few bytes")
            .starts_with(LFI_GPU_TEXTURE));
        assert!(decode_texture(&frame, 0, 4)
            .expect_err("zero pixels")
            .starts_with(LFI_GPU_TEXTURE));
        assert!(decode_texture(&frame, MAX_TEXTURE_SIDE + 1, 1)
            .expect_err("side cap")
            .starts_with(LFI_GPU_TEXTURE));
    }
}
