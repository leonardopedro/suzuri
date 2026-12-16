# Attribution notice

Parts of `crates/mathed_code_tree` (for example `src/semantic.rs` and
`src/completion.rs`) are ports of Typst-free logic from
`../velysterm/crates/mathed_core`, which is licensed under
`MIT OR Apache-2.0`.

The upstream files are kept out of a direct dependency because
`mathed_core` depends on Typst unconditionally. This crate keeps only
the pure Rust logic and does not depend on any Typst crate.

Upstream sources:
- `crates/mathed_core/src/semantics.rs`
- `crates/mathed_core/src/completion.rs`
- `crates/mathed_core/src/tables.rs`
- `crates/mathed_core/src/markers.rs`
- `crates/mathed_core/src/rfc1751.rs`
- `crates/mathed_core/src/doc.rs`
- `crates/mathed_core/src/sync.rs`
