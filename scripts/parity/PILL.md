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

## Not yet built

Nothing in our build draws it. Both states still need capturing:
hidden (scrolled to the end) and visible (scrolled up), on the same binary.
