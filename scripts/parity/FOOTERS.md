# Message footers, measured off T3's frames

Measured at 1100x780 from `/tmp/t3ref/shots/f01-footer-default.png` (assistant),
`f04-user-icons-hover.png` and `wide-t3-table2.png` (user). Read this before
building either footer; the numbers are pixels, not guesses.

## Assistant footer

- Row sits directly under the assistant body, left-aligned to the transcript
  column edge: glyphs start at x=320, which is the column's left edge (the
  composer starts at 312, so the footer is 8px inside it, matching the body).
- Order: copy icon, branch glyph, timestamp.
- Runs on f01: copy 320..331 (12 wide), branch 353..362 (10 wide), timestamp
  379..425 ("5:33 PM", 47 wide). Row occupies y 562..573, so glyphs are ~12px
  tall and the row is 12px.
- Gaps: copy right edge 331 -> branch left 353 = 22px; branch right 362 ->
  timestamp left 379 = 17px.
- Colours sampled: copy icon's darkest pixel (163,156,156), branch (132,123,123),
  timestamp text (123,113,113). So the icons are lighter than the text and the
  text is the muted grey, not `pal.text`.

## User footer

- Right-aligned under the bubble, on the page background, at the bubble's right
  edge (bubble right edge 1045 in `wide-t3-table2`, footer runs 937..1035).
- Order left to right: timestamp, copy icon, link glyph. (The reverse of the
  assistant row: the assistant row leads with its actions, the user row ends
  with them.)
- Runs: timestamp 937..961, then 966..982, then 998..1009, then 1024..1035.
  Row y 585..596, i.e. the same ~12px height, ~12px below the bubble's bottom
  edge at 573.
- The collapsed card's own copy icon at (1029,464) inside the card is a
  different control (per-card copy), not part of this row.

## Icons to add

`assets/icons/` has no copy, link or branch glyph yet. The three lucide names
are `copy`, `link`, and the curved arrow T3 uses for branch/fork (the shape in
f01 is a left-pointing arrow with a hook down at its right end, i.e. lucide
`corner-up-left`). Add the SVGs to `assets/icons/` and the `pub const`s to
`src/icons.rs`, then paint with `icons::paint(painter, rect, svg, colour, width)`
like the rest of the chrome.

## Open question for the build after next

Main's steer: the toggle may fire on press, and if the layout changes while the
button is still down, the release lands on a layout the press never saw, which
is the class of bug that ate two runs on "Show less". The one-line test, bundled
into the next probe build rather than its own: disable the table's one-shot
offset reset, fire the toggle on release instead of press, and see whether the
table still jumps to its far edge on expansion. If it does not, that names the
cause. Watch the footer icons for the same symptom: if a copy or link icon
needs two clicks or does nothing on the first, the cause is live again.
