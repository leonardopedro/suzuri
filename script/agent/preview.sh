#!/usr/bin/env bash
# Headless preview of a markdown note: one compact JSON line on stdout.
#
#   script/agent/preview.sh note.md [--semantic] [--png DIR]
#   script/agent/preview.sh --diff a.md b.md
#
# Build output and errors go to stderr so stdout stays machine-readable.
set -euo pipefail

HERE="$(cd "$(dirname "$(readlink -f "$0")")" && pwd)"
REPO="$(cd "$HERE/../.." && pwd)"

cargo build --quiet --offline --manifest-path "$REPO/Cargo.toml" \
  -p mathed_code_tree --features cli --bin mathed-preview >&2

TARGET="${CARGO_TARGET_DIR:-$REPO/target}"
exec "$TARGET/debug/mathed-preview" "$@"
