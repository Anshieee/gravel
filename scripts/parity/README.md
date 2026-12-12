# Parity capture harness

`ourcap.py` launches the desktop binary against the fixture server, captures the
frame, and runs the colour gate before writing the PNG.

The gate exists because a red/blue swap hid behind a near-neutral palette for
every comparison we called clean: the palette accent #d84e1b arrived as #1b4ed8
and the hairline #e7e4e4 as #e4e4e7. It counts pixels equal to the accent and
pixels equal to the swapped accent, and fails the capture when only the swapped
form is present. Pre-fix frame: 0 accent, 2060 swapped. Post-fix: 2060 accent,
0 swapped.

Any new visual fixture must carry saturated colour - at least the accent, a red,
a green and a blue - so this class cannot hide again.
