# "Scroll to end" pill, measured off T3's frame

Measured at 1100x780 from `/tmp/cap/wide-t3-table2.png`, where the transcript is
scrolled up and the pill is visible. Read this before building it; the numbers
are pixels off the frame, not estimates.

## Geometry

- Pill box: x 624..731, y 605..626. That is **107 x 22 px**, corner radius ~11
  (fully rounded ends).
- It is **centred on the transcript column**: pill centre x = 677.5, column
  264..1092 centre = 678.
- Its bottom edge is **22 px above the composer's top edge** (pill bottom 626,
  composer top 648), so it floats just over the transcript's bottom edge rather
  than over the composer.
- Content: a chevron-down glyph then the label "Scroll to end". Label ink runs
  y 613..621 (9 px cap height, i.e. the same 12 px medium face as "Show less"
  and "Show full message"), ink x 635..720, so the glyph is the leftmost ~10 px
  of that run.

## Colours

- Fill is the page background (252,252,252) - the pill is not filled white
  against a grey page; it reads as white because of the border and shadow.
- Border hairline samples (240,238,238); there is a soft shadow below it
  (249,249,249 to 251,251,251 a few px under the border).
- Label ink is the normal text colour, (27,24,24) at its darkest, not the muted
  grey the footer uses.

## Visibility rule to implement

T3 shows the pill exactly while the transcript is scrolled away from the end;
it is absent in `f01-footer-default` (scrolled to the bottom) and present in
`wide-t3-table2` (scrolled up). The `WB_SCROLL_DEBUG` transcript probe already
prints `off=` and `content=` every frame, so the condition is
`offset.y < content_height - viewport_height - 1`.

## Built and verified (run 7, binary `8a64421b33ce`)

Drawn from this file, and verified on the fresh binary:

- `pill2-hidden` - transcript at the end, pill absent (`pill probe: off=200.4
  max=200.4 show=false`).
- `pill2-visible` - scrolled up, pill drawn (`off=0.0 max=200.4 show=true`),
  border row centred at x=679.0 against the column's 679.5, bottom edge 642
  with the composer top at 665, i.e. a 23 px gap.
- `pill2-afterclick` - a click on it lands: `off` goes 0.0 -> 200.4 and the
  pill disappears.
- `pill980-visible` and `pill1440-visible` - centred on the column at both
  other widths too (980: centre 642.0, column 313..971 centre 642.0; 1440:
  centre 679.0, column 313..1046 centre 679.5).

Implementation notes: the column's left edge and width are computed outside the
transcript's scroll closure so the pill can centre on them; the click stores the
frame's maximum offset in `ui.data` and the scroll area consumes it on the next
frame with `vertical_scroll_offset`, because the click is only known after the
scroll area has been laid out. The composer's rect is published to `ui.data` in
`ui_composer` (read a frame later) because the composer is laid out after the
transcript.
