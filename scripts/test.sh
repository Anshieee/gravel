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
# Four was still too many: in run 54 forge::tests::issues_via_fake_gh failed to
# start its fake `gh` under a four-thread run and passed alone in 0.01s. Two
# cores, two threads - the same reasoning the http half already follows.
THREADS=${T3_TEST_THREADS:-2}
# The integration tests are the ones that talk over websockets and spawn
# shells, and on this 2-core host four of them at once starve each other:
# terminal_multiple_ids_run_isolated_shells_over_websocket failed on its 30s
# deadline in run 54 and passed alone in 1.07s (1 passed, 141 filtered).
# Two threads - one per core - is the honest cap for that half. Override with
# T3_TEST_THREADS_TESTS.
TESTS_THREADS=${T3_TEST_THREADS_TESTS:-2}
# `--tests` on its own would re-run the lib and bin test targets as well, so
# the integration half is named file by file.
cargo test --offline --profile dev-fast --lib --bins --test i18n --test desktop_local --test licenses_manifest "$@" -- --test-threads="$THREADS"
cargo test --offline --profile dev-fast --test http "$@" -- --test-threads="$TESTS_THREADS"
cargo test --offline --profile dev-fast --features desktop --bin gravel "$@" -- --test-threads="$THREADS"
