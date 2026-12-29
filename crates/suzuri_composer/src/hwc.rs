//! Host-owned Android composition policy (Tier 0 base).
//!
//! The trusted host owns every `ASurfaceControl` and `ANativeWindow` handle
//! and decides where a block surface is placed. This module does not call
//! Android directly. The platform layer resolves the symbols and passes the
//! probe result in, so the policy stays testable on the host.

/// The first API level that provides `ASurfaceControl` and
/// `ASurfaceTransaction`.
pub const SURFACE_CONTROL_API: u32 = 29;
/// The overlay plane budget. SurfaceFlinger promotes only a few planes without
/// falling back to GPU composition, so the host bounds its own count.
pub const MAX_ACTIVE_PLANES: usize = 4;

/// Which path the host uses to put a block surface on the screen.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CompositionBackend {
    /// API >= 29 with resolved surface-control symbols: recycled screen-tall
    /// document tiles plus bounded block overlay planes.
    SurfaceControl,
    /// API 26-28, a missing symbol, or an exhausted plane budget: the host
    /// blits CPU tiles into the window buffer.
    NativeWindowBlit,
}

/// Identifies a block figure surface held by the compositor.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct SurfaceId(pub u64);

/// Where a block surface is drawn.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Placement {
    /// The block has its own HWC overlay plane.
    OverlayPlane,
    /// The block is drawn by the host CPU tile blit.
    CpuBlit,
}

/// Surface geometry snapped to even pixels for hardware buffer alignment.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SnappedGeometry {
    pub y: i32,
    pub height: i32,
    pub scroll_y: i32,
}

/// Rounds a non-negative coordinate down to an even pixel.
pub fn snap_even(value: i32) -> i32 {
    value & !1
}

pub fn snap_geometry(y: i32, height: i32, scroll_y: i32) -> SnappedGeometry {
    SnappedGeometry {
        y: snap_even(y),
        height: snap_even(height),
        scroll_y: snap_even(scroll_y),
    }
}

/// Runtime backend probe. `symbols_resolved` is the result of looking up
/// `ASurfaceControl_createFromWindow` and `ASurfaceTransaction_*` in
/// `libandroid.so`.
pub fn select_backend(api_level: u32, symbols_resolved: bool) -> CompositionBackend {
    if api_level >= SURFACE_CONTROL_API && symbols_resolved {
        CompositionBackend::SurfaceControl
    } else {
        CompositionBackend::NativeWindowBlit
    }
}

/// Tracks the host's overlay plane budget across block surfaces.
pub struct HwcCompositor {
    backend: CompositionBackend,
    planes: Vec<SurfaceId>,
}

impl HwcCompositor {
    pub fn new(backend: CompositionBackend) -> Self {
        Self {
            backend,
            planes: Vec::new(),
        }
    }

    pub fn backend(&self) -> CompositionBackend {
        self.backend
    }

    pub fn active_plane_count(&self) -> usize {
        self.planes.len()
    }

    pub fn plane_budget(&self) -> usize {
        MAX_ACTIVE_PLANES
    }

    /// Places a block surface. An overlay plane is used while the budget has
    /// room; past the budget, or on the blit backend, the block is blitted.
    pub fn place(&mut self, surface: SurfaceId) -> Placement {
        if self.backend != CompositionBackend::SurfaceControl {
            return Placement::CpuBlit;
        }
        if self.planes.contains(&surface) {
            return Placement::OverlayPlane;
        }
        if self.planes.len() >= MAX_ACTIVE_PLANES {
            return Placement::CpuBlit;
        }
        self.planes.push(surface);
        Placement::OverlayPlane
    }

    /// Roll-up hides the block surface and releases its plane back to the
    /// budget. Returns true when a plane was reclaimed.
    pub fn roll_up(&mut self, surface: SurfaceId) -> bool {
        let Some(index) = self.planes.iter().position(|&plane| plane == surface) else {
            return false;
        };
        self.planes.swap_remove(index);
        true
    }

    pub fn release_all(&mut self) {
        self.planes.clear();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn api_below_29_falls_back_to_cpu_blit() {
        assert_eq!(
            select_backend(26, true),
            CompositionBackend::NativeWindowBlit
        );
        assert_eq!(
            select_backend(28, true),
            CompositionBackend::NativeWindowBlit
        );
    }

    #[test]
    fn api_29_needs_the_resolved_symbols() {
        assert_eq!(select_backend(29, true), CompositionBackend::SurfaceControl);
        assert_eq!(
            select_backend(29, false),
            CompositionBackend::NativeWindowBlit
        );
        assert_eq!(
            select_backend(34, false),
            CompositionBackend::NativeWindowBlit
        );
    }

    #[test]
    fn plane_budget_bounds_and_blits_the_rest() {
        let mut compositor = HwcCompositor::new(CompositionBackend::SurfaceControl);
        for id in 0..MAX_ACTIVE_PLANES as u64 {
            assert_eq!(compositor.place(SurfaceId(id)), Placement::OverlayPlane);
        }
        assert_eq!(compositor.active_plane_count(), MAX_ACTIVE_PLANES);
        assert_eq!(
            compositor.place(SurfaceId(MAX_ACTIVE_PLANES as u64)),
            Placement::CpuBlit
        );
        assert_eq!(compositor.active_plane_count(), MAX_ACTIVE_PLANES);
    }

    #[test]
    fn roll_up_reclaims_a_plane_for_the_next_block() {
        let mut compositor = HwcCompositor::new(CompositionBackend::SurfaceControl);
        for id in 0..MAX_ACTIVE_PLANES as u64 {
            compositor.place(SurfaceId(id));
        }
        assert!(compositor.roll_up(SurfaceId(0)));
        assert!(!compositor.roll_up(SurfaceId(0)));
        assert_eq!(compositor.active_plane_count(), MAX_ACTIVE_PLANES - 1);
        assert_eq!(
            compositor.place(SurfaceId(99)),
            Placement::OverlayPlane
        );
    }

    #[test]
    fn placing_the_same_surface_twice_keeps_one_plane() {
        let mut compositor = HwcCompositor::new(CompositionBackend::SurfaceControl);
        assert_eq!(compositor.place(SurfaceId(7)), Placement::OverlayPlane);
        assert_eq!(compositor.place(SurfaceId(7)), Placement::OverlayPlane);
        assert_eq!(compositor.active_plane_count(), 1);
    }

    #[test]
    fn blit_backend_never_allocates_a_plane() {
        let mut compositor = HwcCompositor::new(CompositionBackend::NativeWindowBlit);
        assert_eq!(compositor.place(SurfaceId(1)), Placement::CpuBlit);
        assert_eq!(compositor.active_plane_count(), 0);
    }

    #[test]
    fn geometry_snaps_to_even_pixels() {
        assert_eq!(snap_even(0), 0);
        assert_eq!(snap_even(1), 0);
        assert_eq!(snap_even(3), 2);
        assert_eq!(snap_even(4), 4);
        let geometry = snap_geometry(101, 63, 17);
        assert_eq!(
            geometry,
            SnappedGeometry {
                y: 100,
                height: 62,
                scroll_y: 16,
            }
        );
    }
}
