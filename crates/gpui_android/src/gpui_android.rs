//! Native Android platform support for GPUI.
//!
//! This crate connects GPUI to `android-activity`, the NDK, and the shared
//! `gpui_wgpu` renderer. It owns Android application lifecycle, the `ALooper`
//! run loop, surface creation and teardown across activity recreation, native
//! touch and key delivery, and the platform geometry (safe areas, IME insets).
//!
//! Call [`install_app`] from your `android_main` entry point before building a
//! GPUI application, then hand `gpui_platform::application()` to
//! [`gpui::Application::run`].

#[cfg(any(target_os = "android", test))]
mod android_helpers;
#[cfg(any(target_os = "android", test))]
mod frame_pacer;

#[cfg(target_os = "android")]
mod android;

#[cfg(target_os = "android")]
pub use android::*;

/// The foreground color used by the Android status bar.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum StatusBarContentStyle {
    /// Light status-bar content for dark backgrounds.
    Light,
    /// Dark status-bar content for light backgrounds.
    #[default]
    Dark,
}
