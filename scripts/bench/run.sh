#!/usr/bin/env bash
# Release build + benchmark run (PARITY batch 23). Build first, probe second;
# see bench.py's header for the axis definitions.
set -euo pipefail
cd "$(dirname "$0")/../.."
export PATH="$HOME/.cargo/bin:$PATH"
cargo build --release --locked --features desktop
exec python3 scripts/bench/bench.py "$@"
