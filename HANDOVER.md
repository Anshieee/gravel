# Handover

Written at the end of a run so the next one can start without re-reading the
conversation. Read this first, then `scripts/parity/PARITY-CHECKLIST.md` (the
number that gets reported), then `scripts/parity/TABLE-SCROLL.md` (the table
and scrollbar work in detail).

## Where things are

- Repo `/home/t3code/.t3/projects/t3-rust`, branch `parity/theme-v1`, nothing
  pushed, no PR, local main untouched.
- App binary: `target/release/workbench-desktop`, built with
  `--features desktop --bin workbench-desktop`.
- Fixture: server `target/release/workbench serve --data-dir /tmp/popdata
  --listen 127.0.0.1:54499`; desktop `--data-dir /tmp/popdesk --url
  http://127.0.0.1:54499 --token-file /tmp/popdesk/access-token`.
- T3 reference: AppImage extracted at `/tmp/t3asar`, state fixtures under
  `/tmp/stateW`, frames in `/downloads/t3ref`.
- Capture helpers on the VM in `/tmp/t3ref`: `barcap.py` (ours, expands, prints
  the table scroll probe), `clickcap.py` (ours, expands then clicks given
  coordinates), `shot8.py` (T3: open thread, expand, scroll to the table),
  `prep8.py` (rewrite the T3 payload to the wide fixture), `ourcap.py`.

## Commits on this branch, oldest of the batch first

- `7773d24` collapsed user card with fade and "Show full message"; transcript
  moved into the composer column (`TRANSCRIPT_INSET = 55.0`).
- `688305d` server `GET /api/v1/environment` returns HOSTNAME; the app stores
  it once and the toast names it.
- `0142cf2` parity harness colour gate in `ourcap.py`.
- `01d867d` present in RGBA: vendored `vendor/egui_software_backend` with one
  line changed (`winit.rs:1112`, `ColorFieldOrder::Bgra` to `Rgba`), plus a
  colour channel test.
- `da91d84` harness notes: `scripts/parity/FIXTURES.md` and `T3-QUIRKS.md`.
- `1a43a0f` expanded message layout fixed: the expanded markdown gets a
  top-down child, and the table scrolls inside the card. Frame: `tbl4-expanded`.
- `af8f0a4` wide fixture on both sides; scrollbar requested. Frames:
  `wide-ours2`, `wide-t3-table2`.
- `ce7f978` scrollbar matched to T3 and cells wrapped. Frame: `bar7`.
- `842d8c3` `PARITY-CHECKLIST.md` added; Show less became a real widget.
- `71f8507` Show less instrumentation and the capture freshness gate.

## Verified, with the frame that proves it

- Collapsed card, clamp, fade, "Show full message": `collapse5`.
- Expanded card stacking inside the column: `less2-expanded`.
- Wide table stays inside the card and clips: `bar7` against `wide-t3-table2`.
- Horizontal scrollbar under the table matches T3's measured thumb
  (169,162,162), track (237,235,235), 7px tall, 4px inset: `bar7`.
- Cell wrapping at fixed per-column widths (110, 85, 85, 85, 60, 60, 55, 90):
  `bar7`, and with the notes column wrapping to three lines and cost showing
  the full 0.044 and 0.052 in `expand-control.png`.
- Colour order gate: `ourcap.py` refuses frames whose accent is red/blue
  swapped.

## Open

- **"Show less" click does not collapse the card.** Full detail below.
- Row hairlines: drawn, not yet verified against T3.
- Assistant message body, both footer rows (assistant left-aligned copy then
  branch then timestamp; user right-aligned timestamp then copy then link),
  the "Scroll to end" pill, code fence, and the composer as a matched element.
- Content-driven table column widths: captures at 980x720 and 1440x900 are not
  taken yet; the current widths are fixed pixels and that is a known
  divergence (T3 redistributes by content).
- Everything outside the transcript unit is uncatalogued and open in full.

## Show less: exactly what is known

The control paints in the right place and reports `hovered = true`, but
`clicked = false`, `interact_pointer_pos = None`, and the toggle never fires.
Proven negatives, each with a fresh binary confirmed by the hash gate:

- The rect is exactly on the text and inside the ui's clip rect.
- Moving the interaction from the vertical child to the frame ui: no change.
- A stable id keyed on the message id instead of a ui-derived id: no change.
- `scroll_source` with `drag: false` on the transcript scroll area: no change.
- Synthetic click with explicit mousedown, 150 ms hold, then mouseup: no change.
- A Button widget instead of a hand-interacted rect: the patch was never
  compiled, so this test is still owed.

The decisive measurement: `pointer.any_pressed()` logged inside the expanded
card was **false on every frame across 2000+ frames spanning both clicks**,
while the click that expanded the card demonstrably worked. A stolen press is
still a press, so this argues against theft by another widget: egui never
received a button press at all on those frames. Hover arrives (cursor motion),
presses do not.

**Next test, in this order, one build:**

1. Log raw `winit::event::WindowEvent::MouseInput` in the backend event loop,
   and `pointer.any_pressed()` at the top of the app's `ui()` rather than
   inside the card. If no button events arrive at the loop, the thief is the
   input path between winit and egui, i.e. our vendored software backend
   (`vendor/egui_software_backend/src/winit.rs`), which would also explain why
   this is the first control in the app that has ever needed a click.
2. Only if presses do arrive at the top, test the layout hypothesis: build once
   with the table's horizontal ScrollArea removed and click Show less.

Related bug, recorded whether or not it is the same one: the table's
horizontal ScrollArea reported an **inverted viewport rect**
`[[488.0 148.0] - [1038.0 134.0]]` (bottom above top, height -14) with
`content = [930.3, 138.0]`. An inverted or empty rect makes hit testing lie
wherever it is used, so it needs fixing on its own account. A bounded
`.max_height()` was tried as a probe but is not committed.

## Facts that cost time to learn, do not re-derive

- egui paints the scroll handle from `visuals.widgets.inactive.fg_stroke.color`
  unless `ScrollStyle.foreground_color` is false, in which case it uses
  `bg_fill`. The trough is `visuals.extreme_bg_color`. Our theme had both the
  page colour, which is why the bar was invisible.
- Inside a horizontal layout egui defaults labels to `TextWrapMode::Extend`,
  which discards any wrap width set on the job. Cells need
  `wrap_mode(TextWrapMode::Wrap)` plus a bounded width.
- **Layout inheritance rule:** the bubble frame is created inside
  `ui.horizontal`, so its content ui inherits a horizontal layout. Nothing may
  be drawn on that frame ui directly. This has caused three separate bugs: the
  expanded markdown laying out sideways, the "Show less" row landing beside the
  column and widening the card, and a hand-allocated row that painted correctly
  but reported no click.
- T3 fixture gotchas: it reads `orchestration_events.payload_json` plus an
  IndexedDB cache, so delete `<profile>/cfg/t3code-v2/IndexedDB` after editing
  or the old text still shows. The projection tables do nothing. Kill stale T3
  processes first, or a second launch reuses the old window.
- The collapsed card's bleed past the card edge is matched on purpose. See
  `T3-QUIRKS.md`.

## Harness rules that must survive

- **Freshness gate:** `barcap.py` and `clickcap.py` compare the running binary's
  hash against `/tmp/cap/bin.sha` and refuse to capture on a mismatch. Write
  that file only after a build reports `Finished`. A capture that cannot prove
  it is looking at the new build is not evidence.
- **Build pattern:** `setsid nohup cargo build ... > /tmp/buildX.log 2>&1 <
  /dev/null &` then sleep 12 before the ssh session closes, then poll in a
  later call. No tmux or screen on that VM. A bin build is ~2 minutes and dies
  with the session perhaps a third of the time; two cores, no lld or mold.
- Edit `src/bin/workbench-desktop.rs` by reading the block first and replacing
  exact text. Two blind anchor-based patches this run broke the file's braces.

## Reporting

Every report to Main carries a percentage stated in the same line as what it is
a fraction of: done over catalogued elements, with the coverage line (units
catalogued of 18: 17 screens plus shared chrome) beside it, and uncatalogued
units kept out of the denominator. Update `PARITY-CHECKLIST.md` in the same
commit as the work.
