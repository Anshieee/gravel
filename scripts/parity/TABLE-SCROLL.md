# Wide table inside a message card: the isolated repro

## The bug
The expanded user bubble laid its markdown out **horizontally**. `t3_message`
builds the bubble as `ui.horizontal(|ui| { add_space(pad); Frame::show(...) })`,
so the frame's content ui inherits a horizontal layout. The collapsed path
never showed it because it draws into `ui.new_child(... Layout::top_down(LEFT))`
with an explicit rect; the expanded path called `t3_markdown(ui, text)` straight
on the frame's ui. Symptom: a wide table (and the paragraph after it) ran off the
card to the right and the transcript column widened past the window.

## How it was found
`examples/table_scroll.rs` (in the crate, so it builds against the same egui
0.34 and the same software backend in ~2s once deps are warm):

    cargo build --release --features desktop --example table_scroll
    DISPLAY=:192 python3 /tmp/t3ref/excap.py <variant> [fix] /tmp/cap/out.png

It reproduces the app's nesting (sidebar, transcript ScrollArea, bubble as
`horizontal -> add_space -> Frame -> set_width -> markdown`) with six candidate
containers, each printing the frame's right edge and the transcript column width
against a 1000px window. `excap.py` grabs the window the way `ourcap.py` does.

Measurements with the horizontal content ui (the bug), window 1000px:

| variant | frame right edge |
| --- | --- |
| 0 inline ScrollArea + max_width | 963.5 |
| 1 same + auto_shrink([false,true]) | 963.5 |
| 2 allocate_ui_with_layout + max_width | 1014.7 |
| 3 allocate_ui + min/max width | 1014.7 |
| 4 frame set_max_width + ScrollArea | 1065.8 |
| 5 frame set_max_width, no ScrollArea | 1275.3 |

Every container overflows, so the container was never the problem: the content
was being laid out horizontally. Wrapping the expanded markdown in
`allocate_ui_with_layout(vec2(w, 0.0), Layout::top_down(LEFT), ...)` with
`set_max_width(w)` fixed the card width and the stacking.

## What is in the app now
- Expanded markdown gets the same top-down child the collapsed path has.
- The table is wrapped in `ScrollArea::horizontal().auto_shrink([false, true])`
  bounded by `ui.available_width()`, matching T3's scroll-in-card answer for a
  wide table (see T3-QUIRKS.md for the collapsed bleed that is *not* this).

## Still open
- The fixture table's cells are short (110px columns), so the scroll path is
  wired but not yet exercised. Needs a fixture whose table is genuinely wider
  than the column, captured on both sides.
- The expanded card currently has no way back to the collapsed state; T3's
  "Show less" control has to be rebuilt.

## Wide fixture, both sides (captured 2:48am)
The fixture message now carries an 8-column table (environment, provider,
model, region, latency p50, latency p95, cost per run, notes) so the wide case
is real on both sides. T3 reference: /downloads/t3ref/wide-t3-table2.png, ours:
/downloads/t3ref/wide-ours2.png. Same content, same window (1100x780).

What T3 does: the table stays inside the card, columns past the card edge are
clipped, and a **visible horizontal scrollbar** is drawn under the table. Cell
text wraps inside narrow columns. "Show less" sits bottom-right of the card,
the user message's footer row is right-aligned (timestamp, then copy, then
link), and a "Scroll to end" pill floats above the composer while the
transcript is scrolled up.

What ours does now: the table stays inside the card and clips the same way,
which is the behaviour that mattered. Missing: the visible scrollbar
(`ScrollBarVisibility::AlwaysVisible` is set on the table's ScrollArea but no
bar is drawn yet, so the theme's scrollbar visuals are the next thing to
check), per-cell wrapping, the row hairlines, "Show less", the footer row and
the "Scroll to end" pill.

## Bar rect proof, then the bar (3:08am)
Main's order was to prove the rect exists before touching theme values, so the
table's scroll area now prints its geometry when WB_TABLE_BAR_DEBUG is set:
viewport, content size, the scroll area's outer height and the height of the
strip below the viewport. The strip measured 14px, so the bar was laid out and
the theme was the reason it was invisible.

Two theme facts found on the way:
- egui paints the scroll handle from `visuals.widgets.inactive.fg_stroke.color`
  when `ScrollStyle.foreground_color` is true (the default). Our fg_stroke is
  the text colour, which is why the first bar we drew came out near-black.
  `foreground_color: false` switches it to `bg_fill`.
- The trough is `visuals.extreme_bg_color`; ours was the page colour, so the
  track showed as near-white against the card.

Measured off T3's frame (wide-t3-table2.png, y 444-450): thumb (169,162,162),
track (237,235,235), 7px tall. Ours now renders exactly those two values at
7px, inset 4px, with the same rounded ends.

Cell wrapping: inside a horizontal layout egui defaults labels to Extend, which
throws away any wrap width, so the cells never wrapped and our table's natural
width (and therefore the scroll distance) was wrong. Setting the label's wrap
mode to Wrap with a per-column max width fixed it: ans-homelab-staging and the
latency headers now wrap to two lines like T3's, and the thumb length changed
accordingly. Per-column text widths used: 110, 85, 85, 85, 60, 60, 55, 90.

## Show less click: what the instrumentation says (3:32am)
`WB_SHOWLESS_DEBUG=1` logs the control's rect, its clip rect, hovered, clicked
and `interact_pointer_pos` every frame, and logs every toggle that fires.

    show less frame: hovered=true clicked=false
      rect=[[979.6 381.0] - [1038.0 396.0]]
      clip=[[256.0 97.0] - [1100.0 655.6]]
      interact_pos=None
    (no "toggle fired" line at all)

So: the rect is where the text is, the clip rect contains it, the pointer is
over it, the press never reaches the widget (`interact_pos` stays None) and the
toggle never fires. It is not a two-writer problem and it is not clipping. Some
other widget is claiming the press before this control sees it, most likely
inside the transcript's own scroll area, since the same code shape works for
the collapsed card's "Show full message".

Capture scripts now refuse to capture unless the binary's hash matches the one
recorded after the build (`/tmp/cap/bin.sha`), so a stale binary can no longer
produce evidence.
