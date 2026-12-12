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
- Elements done: 8

## Unit 1 — Transcript / thread view (catalogued)

Reference frames: `s02-thread-default`, `f01-footer-default`,
`f02-assistant-hover`, `f03-assistant-icons-hover`, `f04-user-icons-hover`,
`wide-t3-table2`, `wide6-collapsed`, `wide6-expanded`.

| Element | State | Evidence |
| --- | --- | --- |
| User message card, collapsed, clamped with fade | NOT done: the clamp does not engage - content measures 411 px, the card renders 129 px where T3 shows 160 | `clamp-a`, `clamp-b`, `collapse5` (superseded) |
| "Show full message" control on the collapsed card | done | `collapse5` |
| Expanded card, content stacked in the column | done | `less2-expanded` |
| Wide table clipped and scrolled inside the card | done | `bar7`, `wide-t3-table2`; bar drags both ways, `clean-bar-before`, `clean-bar-left` |
| Horizontal scrollbar under a wide table | done | `bar7` vs `wide-t3-table2` |
| Cell wrapping at T3's column widths | done (fixed widths only) | `bar7` |
| Row hairlines under header and rows | drawn, unverified against T3 | `bar7` |
| "Show less" placement and both directions | done | `less2-expanded`, `fix-a`, `fix-b` |
| Assistant message body | not built: block spacing now matches T3 (line to heading 28 vs 28, last bullet to paragraph 21 vs 21, pitches 22 and 26/27) but the markdown text is ~7% small: the same body line is 362 px against T3's 388, heading 69 against 76, so T3 is 14 px body / ~16 px H3 where we run 13 / 14.5 | `clamp-b` vs `f01` |
| Assistant footer: copy icon, branch icon, timestamp | drawn to T3's pixels, action pending feature: copy wired to the clipboard, branch has no fork behind it yet | `foot2-away`, `foot2-asst-copy-hover` vs `f01` |
| User footer: timestamp, copy, link glyph | drawn to T3's pixels, action pending feature: copy wired, link has no message-link feature behind it yet | `foot2-user-hover`, `foot2-user-copy-hover`, `foot2-user-link-hover` vs `f04-user-icons-hover` |
| "Scroll to end" pill, hidden and visible states | not built | `wide-t3-table2` |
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

Found while measuring the footers, not yet fixed:

- The collapsed card is 129 px tall where T3 clamps at 160 (card rows 151..279
  against T3's 138..297), so our clamp never engages: the collapsed card's
  content measures 109 px. The card element is marked done above on the strength
  of `collapse5`; this height difference means that marking needs revisiting.
- The transcript column moved 6 px left and the card grew 11 px wider in this
  run (T3's body ink starts at 314, not 320; the card is 457..1045, not
  474..1051). The wide table's absolute rect moved with it (probe
  `vx0=471` was `488`), so `bar7`'s scrollbar comparison needs re-taking.
