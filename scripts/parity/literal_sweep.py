#!/usr/bin/env python3
"""List English typed straight into the settings pages.

The catalogue check (`parity_count.py` and the i18n tests) proves that every
key a page asks for resolves in all eleven locales. It cannot see the other
failure: a sentence written as a plain Rust string literal, which renders in
English on a German page because no locale ever sees it. That is the one that
ships, so it is swept separately here.

Scope is the settings surface (`fn ui_settings_*`), because that is where the
remaining copy lives. A literal is reported when it is passed to a text or
button constructor and starts with a capital letter, which keeps out format
strings, ids and the debug probes.

Usage:
    python3 scripts/parity/literal_sweep.py            # count + list
    python3 scripts/parity/literal_sweep.py --count    # count only
"""

from __future__ import annotations

import re
import sys

SOURCE = "src/bin/workbench-desktop.rs"

# Text constructors whose argument is shown to a reader.
RENDERERS = (
    r"RichText::new\(",
    r"egui::Button::new\(",
    r"\.label\(",
    r"\.colored_label\(",
    r"ui\.checkbox\(",
    r"ui\.button\(",
    r"ui\.selectable_label\(",
    r"\.hint_text\(",
)

PATTERN = re.compile(
    r"(?:" + "|".join(RENDERERS) + r')"([A-Z][^"\\]{5,})"'
)


def settings_pages(lines: list[str]) -> list[tuple[int, str]]:
    """Lines inside any `fn ui_settings_*` body."""
    inside: list[tuple[int, str]] = []
    depth = 0
    active = False
    for number, line in enumerate(lines, start=1):
        if re.search(r"fn ui_settings_[a-z_]+\(", line):
            active = True
            depth = 0
        if active:
            inside.append((number, line))
            depth += line.count("{") - line.count("}")
            if depth <= 0 and "{" in "".join(l for _, l in inside[-3:]):
                if depth == 0 and line.strip().endswith("}"):
                    active = False
    return inside


def elsewhere(lines: list[str]) -> list[tuple[int, str]]:
    """Literals outside the settings pages: the rest of the shell."""
    inside = {number for number, _ in settings_pages(lines)}
    hits: list[tuple[int, str]] = []
    for number, line in enumerate(lines, start=1):
        if number in inside:
            continue
        match = PATTERN.search(line)
        if match:
            hits.append((number, match.group(1)))
    return hits


def main() -> int:
    lines = open(SOURCE, encoding="utf-8").read().splitlines()
    hits: list[tuple[int, str]] = []
    for number, line in settings_pages(lines):
        match = PATTERN.search(line)
        if match:
            hits.append((number, match.group(1)))

    if "--count" in sys.argv:
        print(len(hits))
        return 0

    rest = elsewhere(lines)
    if "--rest" in sys.argv:
        print(f"{len(rest)} English literals outside the settings pages of {SOURCE}")
        for number, text in rest:
            print(f"{number}\t{text}")
        return 0

    print(f"{len(hits)} English literals in the settings pages of {SOURCE}")
    for number, text in hits:
        print(f"{number}\t{text}")
    print(f"({len(rest)} more outside the settings pages; --rest lists them)")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
