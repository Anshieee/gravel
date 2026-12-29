#!/usr/bin/env python3
"""Print the functional-unit count straight out of the table.

The table in FUNCTIONAL-UNITS.md is the only count. A hand-written total in the
footer drifted from it for a week (run 46 typed 9 of 18 while the table marked
12 real, and the pointer quoted the typed line), so the number is derived here
instead of being retyped.
"""
import io, os, re, sys

PATH = os.path.join(os.path.dirname(os.path.abspath(__file__)), "FUNCTIONAL-UNITS.md")
rows = []
for line in io.open(PATH, encoding="utf-8"):
    if not re.match(r"^\| *\d+ *\|", line):
        continue
    cells = [cell.strip() for cell in line.split("|")]
    number, name, state = cells[1], cells[2], cells[4]
    rows.append((int(number), name, state))

if len(rows) != 18:
    sys.exit(f"expected 18 units in the table, found {len(rows)}")

real = [row for row in rows if row[2] == "real"]
open_units = [row for row in rows if row[2] != "real"]
print(f"{len(real)} of {len(rows)} real ({round(len(real) * 100 / len(rows))}%)")
print("real: " + ", ".join(str(row[0]) for row in real))
for number, name, state in open_units:
    print(f"open {number:>2} {name}: {state}")
