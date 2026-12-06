//! Android display handling.
//!
//! Android exposes one logical display per activity. Its size and density come
//! from the native window and the current [`Configuration`], so a display is a
//! snapshot rather than a live handle.

use anyhow::Result;
use gpui::{Bounds, DevicePixels, DisplayId, Pixels, PlatformDisplay, Size, px, size};
use std::time::Duration;
use uuid::Uuid;

#[derive(Debug)]
pub struct AndroidDisplay {
    bounds: Bounds<Pixels>,
    scale_factor: f32,
}

impl AndroidDisplay {
    pub(super) fn new(drawable_size: Size<DevicePixels>, scale_factor: f32) -> Self {
        let scale_factor = if scale_factor > 0.0 { scale_factor } else { 1.0 };
        Self {
            bounds: Bounds {
                origin: Default::default(),
                size: size(
                    px(drawable_size.width.0 as f32 / scale_factor),
                    px(drawable_size.height.0 as f32 / scale_factor),
                ),
            },
            scale_factor,
        }
    }
}

impl PlatformDisplay for AndroidDisplay {
    fn id(&self) -> DisplayId {
        // Android reports no stable display identifier to the NDK, and the
        // activity owns a single display.
        DisplayId::new(0)
    }

    fn uuid(&self) -> Result<Uuid> {
        let bytes = format!(
            "android-display-{}-{}-{}",
            f32::from(self.bounds.size.width) as u32,
            f32::from(self.bounds.size.height) as u32,
            (self.scale_factor * 100.0) as u32
        );
        Ok(Uuid::new_v5(&Uuid::NAMESPACE_OID, bytes.as_bytes()))
    }

    fn bounds(&self) -> Bounds<Pixels> {
        self.bounds
    }

    fn refresh_interval(&self) -> Option<Duration> {
        // The NDK does not report the panel refresh rate.
        gpui::refresh_interval_from_hz(60.0)
    }
}
