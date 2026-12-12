# egui_software_backend 0.0.3: sub-pixel edge rows resolve differently from the GPU path

Report prepared for upstream. Not filed: this repository has no GitHub credential and
posting to a third-party repository from the user's account is his decision, not ours.

## Summary

At non-integer scale factors, and at one integer window size, edges that fall off the
device pixel grid resolve one row differently from egui's GPU (glow) renderer. The
disagreement goes in both directions:

- **dropped**: a 1 device-pixel horizontal rule is not drawn at all
- **added**: a filled highlight box is drawn one row taller

Content, colour and widget state are identical in both builds; the difference is only
whether a partially covered edge row counts.

## Environment

- `egui_software_backend` 0.0.3, `egui` 0.34.3, `eframe` not used (the crate's own host)
- X11, Xvfb 1920x1200x24, no window manager, software Mesa absent (no GL context at all)
- Reference: the same application built against the same `egui` 0.34.3 with eframe's
  glow backend, captured from the same X display, same data directory, pointer parked

## Case 1: 1 px rule dropped at 800x600 (scale 1.0)

Reproduction: launch the application at window size 800x600, open a thread, look at the
composer area.

- Missing: one horizontal rule, `y = 493`, `x = 320..799` (480 pixels)
- Software backend: `(27,27,27)` for the whole run, i.e. background
- Glow: `(60,60,60)`, i.e. the rule

Crops (3x): `docs/upstream-repro/800x600-software.png`, `docs/upstream-repro/800x600-glow.png`

The same rule is present at 1024x768, 1280x800, 1440x900, 1600x900 and 1920x1080, so it
is specific to this size.

## Case 2: four rules dropped and one highlight row added at scale 1.5

Reproduction: same application, `WINIT_X11_SCALE_FACTOR=1.5`, window 1280x800, populated
thread.

Dropped rules (each one device row, not drawn at all):

- `y = 32`, full width (1,279 px)
- `y = 499`, width 775
- `y = 568`, width 455
- `y = 698`, width 455

Added row: the selection highlight behind the provider row text `(unavailable)` has bbox
`(492,378)-(673,639)` in glow and `(492,378)-(673,640)` in the software backend. Row
`y = 640` is drawn as highlight `(13,59,77)` by the software backend and as background
`(52,52,52)` by glow.

Crops (5x): `docs/upstream-repro/scale1.5-software.png`, `docs/upstream-repro/scale1.5-glow.png`

At scale 1.0 and 1.25 the software backend is clean: 0 to 11 pixels of 1,024,000 exceed a
2/255 per-channel tolerance across a populated frame, six window sizes and three locales.

## What does not fix it

`convert_tris_to_rects = false` changes nothing (43,944 differing pixels before, 43,960
after), so the triangle-to-rectangle fast path is not involved.

Patching the degenerate case in `draw_rect_impl` (`src/raster/rect.rs`), where bounds are
computed with `(tri_min.x + 0.5) as i64` and a rect that rounds to zero covered rows is
dropped, also changes nothing: the numbers are byte-identical with the patch applied. The
primitives that fail here do not reach that path.

## Suggested fix

Snap thin edges to integer device-pixel boundaries one layer up, in layout or
tessellation, before the rasteriser sees the primitive, so that a 1 px rule always
covers at least one device row and a filled box's edge row is decided identically by both
renderers. That addresses the dropped rules and the added highlight row with one rule,
and it leaves the rasteriser's coverage logic and its zero-difference parity at integer
scales untouched.

## Measurement method

Both builds were captured through the same X11 meter (window map and first non-blank
frame), at the same window size, with the same application data directory so that no text
content differed, and compared per channel against a 2/255 tolerance. The full pixel
comparison scripts live in `scripts/bench/`.
