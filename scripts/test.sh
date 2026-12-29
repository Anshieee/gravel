#!/usr/bin/env bash
# The suite: both halves of it.
#
# `cargo test --lib --bins --tests` does not compile the desktop binary at
# all, because `gravel` needs the `desktop` feature, so its tests (the
# workbench-desktop.rs module) sat outside the gate while a plain cargo test
# reported green. Run this, not the first half alone.
set -euo pipefail
cd "$(dirname "$0")/.."
cargo test --offline --profile dev-fast --lib --bins --tests "$@"
cargo test --offline --profile dev-fast --features desktop --bin gravel "$@"
