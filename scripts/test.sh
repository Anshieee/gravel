#!/usr/bin/env bash
# The suite: both halves of it.
#
# `cargo test --lib --bins --tests` does not compile the desktop binary at
# all, because `gravel` needs the `desktop` feature, so its tests (the
# workbench-desktop.rs module) sat outside the gate while a plain cargo test
# reported green. Run this, not the first half alone.
set -euo pipefail
cd "$(dirname "$0")/.."
# Bounded test threads. The tests that spawn stub binaries (provider stubs,
# the fake `gh`) fail intermittently when the whole suite runs one thread per
# core on a loaded box: the spawn itself fails, and the same test passes alone
# and in a quieter run. Four threads keeps the suite fast (8s against 14s) and
# stops the collision. Override with T3_TEST_THREADS.
THREADS=${T3_TEST_THREADS:-4}
cargo test --offline --profile dev-fast --lib --bins --tests "$@" -- --test-threads="$THREADS"
cargo test --offline --profile dev-fast --features desktop --bin gravel "$@" -- --test-threads="$THREADS"
