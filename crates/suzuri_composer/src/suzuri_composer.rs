//! Tier-0 Composer host core.
//!
//! This crate is the slim entry described in `composer.md`. The default
//! `tier0-hwc` feature links no GPU, Wayland, or full editor crates, and
//! carries the host-owned composition policy ([`hwc`]), damage-tracked CPU
//! tile bookkeeping ([`tiles`]), the damage-tracked CPU framebuffer
//! ([`surface`]), the built-in bitmap text rasterizer ([`text`]), the
//! `foot`/`mathed`-parity editing model ([`edit`]), the document view that
//! paints it ([`view`]), the host loop that wires input to it ([`app`]), and
//! the in-process terminal regions ([`terminal_region`]).
//! Higher tiers opt in with `tier1-gpu`, `tier2-wayland`, and `tier3-ide`.

pub mod android_host;
#[cfg(target_os = "android")]
pub mod android;
pub mod app;
pub mod edit;
pub mod formal_cpu;
pub mod hwc;
pub mod l10_cpu;
pub mod l12_cpu;
pub mod math_cpu;
pub mod pty;
pub mod references_cpu;
pub mod stream;
pub mod surface;
pub mod terminal_region;
pub mod text;
pub mod tiles;
pub mod view;

/// The Composer capability tier compiled into the host.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Tier {
    Tier0,
    Tier1,
    Tier2,
    Tier3,
}

/// The highest tier whose feature is enabled.
pub const fn active_tier() -> Tier {
    if cfg!(feature = "tier3-ide") {
        Tier::Tier3
    } else if cfg!(feature = "tier2-wayland") {
        Tier::Tier2
    } else if cfg!(feature = "tier1-gpu") {
        Tier::Tier1
    } else {
        Tier::Tier0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn active_tier_follows_the_enabled_features() {
        let expected = if cfg!(feature = "tier3-ide") {
            Tier::Tier3
        } else if cfg!(feature = "tier2-wayland") {
            Tier::Tier2
        } else if cfg!(feature = "tier1-gpu") {
            Tier::Tier1
        } else {
            Tier::Tier0
        };
        assert_eq!(active_tier(), expected);
    }

    #[cfg(not(any(
        feature = "tier1-gpu",
        feature = "tier2-wayland",
        feature = "tier3-ide"
    )))]
    #[test]
    fn default_build_is_tier_zero() {
        assert_eq!(active_tier(), Tier::Tier0);
    }
}
