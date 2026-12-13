# Parity checklist

The number Main reports to the owner is **done elements over catalogued
elements**, with the per-unit split underneath so a number moving backwards is
visible. An element is `done` only when both states have been captured and
verified against T3 — drawn is not done, and wired-but-unverified is not done.

**Coverage caveat:** only the units below that are marked *catalogued* have their
elements listed. Units marked *not catalogued* are open in full and are **not**
in the denominator, so the percentage is over catalogued elements only. The
coverage line is the honest companion number: it says how much of the screen set
this percentage actually speaks for.

Units: the 17 reference screens plus the shared chrome they sit on. Frame names
in `/downloads/t3ref` map onto them; a few screens have two frames (for example
`11-browser` / `11-palette`, `12-devices` / `12-local-folder`, `14-projects` /
`14-after-add`, `16-worktrees` / `16-after-send`), which is why the frame count
is larger than the unit count.

## Coverage

- Units catalogued: 1 of 18
- Elements catalogued: 14
- Elements done: 10

## Unit 1 — Transcript / thread view (catalogued)

Reference frames: `s02-thread-default`, `f01-footer-default`,
`f02-assistant-hover`, `f03-assistant-icons-hover`, `f04-user-icons-hover`,
`wide-t3-table2`, `wide6-collapsed`, `wide6-expanded`.

| Element | State | Evidence |
| --- | --- | --- |
| User message card, collapsed, clamped with fade | REOPENED: the geometry is now T3's but the clamp height is not. Run 8 rebuilt it off the label's rect: the content is clipped where the fade ends (not at the card's bottom), the fade is 14 px ending on that clip edge, and the label box sits 17 px above the card's bottom and 19 px inside its right edge. Measured on `type4-collapsed`: label ink rows 231..242 with the card ending at 260, i.e. ink bottom 18 px above the edge against T3's 18, ink right 1026 against T3's 1025, clip at y 216 = label box top - 12. Two things keep it open: (a) with the eight-column fixture our 160 px clamp cuts in a row gap, so there is no washed row to see, where T3's own card with the same fixture is 230 px tall and cuts mid-row (`t3w8-1100x780`); (b) the clamp height itself is therefore wrong for this content - T3's collapsed card is 160 px on f01's two-column fixture and 230 px on the eight-column one at the same 1100x780 window, so the clamp is content-dependent and 160 is not the rule |
| "Show full message" control on the collapsed card | done | `collapse5` |
| Expanded card, content stacked in the column | done | `less2-expanded` |
| Wide table clipped and scrolled inside the card | done | `bar7`, `wide-t3-table2`; bar drags both ways, `clean-bar-before`, `clean-bar-left` |
| Horizontal scrollbar under a wide table | done | `bar7` vs `wide-t3-table2` |
| Cell wrapping at T3's column widths | done (fixed widths only) | `bar7` |
| Row hairlines under header and rows | drawn, unverified against T3 | `bar7` |
| "Show less" placement and both directions | done | `less2-expanded`, `fix-a`, `fix-b` |
| Assistant message body | done | `type1-collapsed` vs `f01`: the same body line is 389 px against T3's 388, "What I did" 77 against 75, paragraph pitch 22, bullet pitch 26/27. Body is 14 px and H3 16 px |
| Assistant footer: copy icon, branch icon, timestamp | drawn to T3's pixels, action pending feature: copy wired to the clipboard, branch has no fork behind it yet | `foot2-away`, `foot2-asst-copy-hover` vs `f01` |
| User footer: timestamp, copy, link glyph | drawn to T3's pixels, action pending feature: copy wired, link has no message-link feature behind it yet | `foot2-user-hover`, `foot2-user-copy-hover`, `foot2-user-link-hover` vs `f04-user-icons-hover` |
| "Scroll to end" pill, hidden and visible states | done | `pill2-hidden` (at the end, pill absent), `pill2-visible` (scrolled up, pill drawn), `pill2-afterclick` (clicking it scrolls to the end: offset 0.0 -> 200.4 and the pill hides) vs `wide-t3-table2`; 107 x 22 px, centred on the column at 980, 1100 and 1440 (`pill980-visible`, `pill2-visible`, `pill1440-visible`), bottom edge 22-23 px above the composer |
| Code fence rendering in the transcript | not built | `s01-fence`, `s11-fence-bottom` |
| Composer inside the transcript screen | not built as a matched unit | `s05-composer-focus` |

## Unit 2 — Shared chrome (not catalogued)

Window controls, top bar with project breadcrumb and the four right-hand
actions, sidebar rail and thread list. Frames exist (`our-header`, `our-sidebar`,
`s02-thread-default`) but the elements have not been catalogued or verified.

## Units 3-18 (not catalogued)

`00-onboarding`, `01-main-empty`, `02-settings-general`, `03-appearance`,
`04-chat`, `05-diffs`, `06-keybindings`, `07-voice`, `08-snapshots`,
`09-providers`, `10-threads`, `11-browser`, `11-palette`, `12-devices`,
`12-local-folder`, `13-scheduled-tasks`, `14-projects`, `14-after-add`,
`15-source-control`, `16-worktrees`, `16-after-send`, `21-thread`,
`30-codefence`.

Each is open in full. They are not in the denominator until catalogued, so the
percentage understates the work rather than overstating it.

## Interaction checks (not elements, not in the count)

- Table horizontal scrollbar drags with the mouse: done, offset 140.7 -> 0.0
  under a real mouse drag (`clean-bar-before`, `clean-bar-left`).
- Transcript wheel-scrolls after `scroll_source.drag = false`: done, offset
  144.4 -> 0.0 (`clean-wheel-before`, `clean-wheel-after`). egui implements no
  keyboard scrolling in ScrollArea, so Page_Up is not a check.
- Footer rows: both roles render at T3's measured ink positions, the user
  row appears only while the pointer is over the message or the row itself, and
  only the hovered icon darkens (196,191,191 -> 123,113,113). The copy icon is
  wired to the clipboard; the branch and link icons are drawn and hoverable but
  their actions are not wired (no fork or message-link feature yet).
- The expanded card's table opens at offset 0 on every collapsed -> expanded
  transition (one-shot reset keyed per message), so the table starts where
  T3 starts. The cause of the jump that made it start at the far edge is
  still unnamed; see HANDOVER.md run 3.

## Known divergences we are choosing, not missing

Tracked in `T3-QUIRKS.md`: the collapsed card's bleed past the card edge (we
match it on purpose), and the fixed-width table columns (a divergence from T3's
content-driven layout until the three-width captures are done).

Found while measuring, still open (numbers, not impressions):

- Closed by run 7: the assistant body's block gaps. Body ink to heading ink is
  now 29 against T3's 29 and heading ink to first bullet 21 against 21, from
  +2 px above the heading and -3 px below it (`type2-collapsed` vs `f01`).
- Closed by run 7: the bullet marker. The bullet takes a 4 px leading space
  with the 4 px returned as one more space after the glyph, and the pair now
  matches T3 exactly: marker ink 318..322 in both, item text starting at 334
  against T3's 335 (`type3-collapsed` vs `f01`). Ordered markers were not
  measured and keep their 8 px.
- The timestamp font metric: T3's "5:33 PM" is 47 px in the assistant row and
  48 in the user row, ours 44..46 at Inter 12 px. Under 2 px, unresolved.
- The collapsed card's clamp height is not a fixed 160 and not yet explained.
  Three measured points with the card collapsed: 160 px on f01 (two-column
  fixture, 1100x780), 230 px on the eight-column fixture at 1100x780
  (`t3w8-1100x780`: card 76..305, label ink 277..288, content cut mid-row at
  230), and 160 px on the eight-column fixture at 980x720 (`t3w8e-980x720`:
  card 138..297, label ink to 280). So the same content gives 230 at 1100x780
  and 160 at 980x720, which points at the window, while the same window gives
  160 and 230 for two different fixtures, which points at the content. Neither a
  fixed height, nor 40 % of the content, nor 30 vh fits all three. Next: take
  1100x720 and 980x780 to separate width from height, and expand the card with
  the eight-column fixture at 1100x780 to get its natural height, which says
  whether 230 is a clamp at all. Until this is settled the fade cannot be judged
  against a matched frame: at 160 px with this fixture our cut lands in a table
  row gap, so there is nothing for the fade to wash even though the geometry is
  now T3's.

Closed by run 7: the transcript column is now derived from the window instead
of being a fixed 733 px, so at 980x720 the card sits at 383..971 inside the
window and the body wraps instead of being clipped (`col-980b` against the
broken `col-980`). Also closed by run 7: the "Scroll to end" pill, built and
verified in both states plus its click.

Closed by run 6: the collapsed card's clamp (160 px, was 129) and the markdown
type size (14 px body, 16 px H3). `bar7`'s scrollbar comparison was re-taken
after the column moved 17 px left: `bar9-bar-before`, `bar9-bar-right`,
`bar9-bar-left`, offset 0.0 -> 146.8 -> 0.0, `vx0=471`, zero
RECT-INVARIANT-FAIL.
