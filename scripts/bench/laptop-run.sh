#!/usr/bin/env bash
# One-command laptop benchmark: workbench desktop vs T3 Code desktop,
# measured with the SAME harness, protocol and techniques as the VM
# numbers (scripts/bench/bench.py: five-run medians, window-mapped +
# non-blank xwd capture for first interactive frame, PSS summed over
# the process tree from /proc/<pid>/smaps_rollup). It drives the
# existing bench.py scenarios; it does not reimplement them.
#
# Prints one short block: both first-interactive-frame medians+ranges,
# the ratio, both idle PSS values, their combined sum, and the GPU line.
# Everything happens inside one scratch dir (reported at the end);
# T3 runs with its own HOME/XDG/T3CODE_HOME inside it, no sign-in.
#
# Test overrides (not needed on the owner's laptop):
#   LAPTOP_T3_APPIMAGE_URL / LAPTOP_T3_APPIMAGE_SHA256
set -euo pipefail
cd "$(dirname "$0")/../.."

APPIMAGE_URL="${LAPTOP_T3_APPIMAGE_URL:-https://github.com/pingdotgg/t3code/releases/download/v0.1.15/T3-Code-x86_64.AppImage}"
APPIMAGE_SHA256="${LAPTOP_T3_APPIMAGE_SHA256:-ae074f49116a0312f14274bbed140e36e91fd1fb4d3ff68795970fe9c27333a9}"

export PATH="$HOME/.cargo/bin:$PATH"
missing=()
command -v cargo >/dev/null 2>&1 || missing+=("cargo — install: curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh")
command -v python3 >/dev/null 2>&1 || missing+=("python3 — install: sudo apt install python3")
command -v curl >/dev/null 2>&1 || missing+=("curl — install: sudo apt install curl")
command -v xwd >/dev/null 2>&1 || missing+=("xwd — install: sudo apt install x11-apps")
command -v xdotool >/dev/null 2>&1 || missing+=("xdotool — install: sudo apt install xdotool")
[ -n "${DISPLAY:-}" ] || missing+=("X display — run from a desktop terminal session (X11 or XWayland); pure Wayland has no root capture")
if [ "${#missing[@]}" -ne 0 ]; then
  echo "laptop-run: missing dependencies:" >&2
  printf '  - %s\n' "${missing[@]}" >&2
  exit 1
fi

SCRATCH="$(mktemp -d "${TMPDIR:-/tmp}/wb-laptop-bench.XXXXXX")"
echo "laptop-run: scratch dir $SCRATCH"
APPIMAGE="$SCRATCH/T3-Code.AppImage"
echo "laptop-run: fetching T3 Code v0.1.15 AppImage..."
curl -fsSL -o "$APPIMAGE" "$APPIMAGE_URL"
if ! echo "$APPIMAGE_SHA256  $APPIMAGE" | sha256sum -c - >/dev/null 2>&1; then
  echo "laptop-run: AppImage SHA-256 MISMATCH (expected $APPIMAGE_SHA256) — refusing to run it" >&2
  exit 1
fi
echo "laptop-run: sha256 verified"
chmod +x "$APPIMAGE"

if [ ! -x target/release/workbench-desktop ] || [ ! -x target/release/workbench ]; then
  echo "laptop-run: building release binaries (one-time, may take a few minutes)..."
  cargo build --release --locked --features desktop
fi

GPU_LINE="$(lspci 2>/dev/null | grep -iE 'vga|3d controller' | head -1 || true)"
[ -n "$GPU_LINE" ] || GPU_LINE="unknown (no lspci VGA line)"

echo "laptop-run: running harness (workbench desktop + t3 desktop, 5 runs each)..."
if ! python3 scripts/bench/bench.py --only wbdesktop,desktop \
      --t3-desktop-appimage "$APPIMAGE" \
      --out "$SCRATCH/results.json" > "$SCRATCH/bench.log" 2>&1; then
  echo "laptop-run: bench.py failed — last log lines:" >&2
  tail -20 "$SCRATCH/bench.log" >&2
  exit 1
fi

GPU_LINE="$GPU_LINE" python3 - "$SCRATCH/results.json" <<'PY'
import json, os, sys

d = json.load(open(sys.argv[1]))
wb = d["targets"]["workbench_desktop"]
t3 = d["targets"]["t3_desktop"]


def fmt(block):
    med = block["median_ms"]
    samples = block["samples_ms"]
    return f"{med:.1f} ms (range {min(samples):.1f}–{max(samples):.1f}, n={len(samples)})"


wb_ff = wb["cold_start_ms"]
t3_ff = t3["first_frame_ms"]
wb_idle = wb["pss_idle"]["pss_mb"]
t3_idle = t3["pss_idle_thread_open"]["pss_mb"]
ratio = t3_ff["median_ms"] / wb_ff["median_ms"]
print("=== laptop bench (same harness/protocol as the VM numbers) ===")
print(f"workbench first interactive frame: {fmt(wb_ff)}")
print(f"t3 first interactive frame:        {fmt(t3_ff)}")
print(f"startup ratio (t3/workbench):      {ratio:.1f}x")
print(f"workbench idle PSS:                {wb_idle:.1f} MB")
print(f"t3 desktop idle PSS:               {t3_idle:.1f} MB")
print(f"combined PSS:                      {wb_idle + t3_idle:.1f} MB")
print(f"GPU: {os.environ.get('GPU_LINE', 'unknown')}")
print("=== end ===")
PY
echo "laptop-run: full results + log in $SCRATCH"
