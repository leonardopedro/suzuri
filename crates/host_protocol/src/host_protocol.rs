//! Shared host wire grammars for sandboxed UI and GPU blocks.
//!
//! `l10` carries the retained-tree UI grammar and the L9 TLV / Mode A ring
//! transport consumed by both the Tier-0 CPU host and the Tier-1 GPUI host.
//! `l12` carries the validated GPU replayer response grammar: only bytes cross
//! the sandbox boundary, never a GPU or window handle.

pub mod l10;
pub mod l12;

pub use l10::*;
