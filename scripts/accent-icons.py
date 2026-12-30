#!/usr/bin/env python3
"""Write the app icon and the folder icon in each desktop accent color.

packaging/filespace.svg becomes packaging/icons/filespace-<accent>.svg, and assets/folder.svg
becomes assets/folders/folder-<accent>.svg. Only the four gradient colors differ. Run this
again after changing a shape. With --check, fail when a file is out of date.

The folder colors are also in src/ui/folder_icon.rs; a test there compares the two.
"""
import pathlib
import sys

# GNOME's nine accents (also used by Workspace): the front panel from left to right, then
# the darker back panel. Each fades to a darker shade of its own color.
ACCENTS = {
    "blue": ("#48b7f6", "#005db9", "#1769c6", "#004288"),
    "teal": ("#54c2c8", "#026979", "#1b7585", "#034b57"),
    "green": ("#86c06a", "#006e25", "#197a31", "#004e18"),
    "yellow": ("#f7c948", "#b26c02", "#bf781d", "#8b5301"),
    "orange": ("#ff9e52", "#c44002", "#d24d1a", "#962f01"),
    "red": ("#fe7886", "#af0025", "#bd1d31", "#7f0018"),
    "pink": ("#fd93ab", "#b42a75", "#c23981", "#8f0158"),
    "purple": ("#c878e0", "#6f0196", "#7b1aa3", "#4a0066"),
    "slate": ("#97abb9", "#465c71", "#51677d", "#2c4154"),
}
# The colors in the two drawings, in the same order.
DRAWN = ("#ff8055", "#d21c01", "#e13019", "#a11200")

root = pathlib.Path(__file__).resolve().parent.parent
stale = []
for source, variants in [
    ("packaging/filespace.svg", "packaging/icons/filespace-{}.svg"),
    ("assets/folder.svg", "assets/folders/folder-{}.svg"),
]:
    icon = (root / source).read_text()
    if any(icon.count(color) != 1 for color in DRAWN):
        sys.exit(f"{source} no longer has the four expected gradient colors")
    for name, colors in ACCENTS.items():
        path = root / variants.format(name)
        text = icon
        for drawn, color in zip(DRAWN, colors):
            text = text.replace(drawn, color)
        if path.exists() and path.read_text() == text:
            continue
        stale.append(path.name)
        if "--check" not in sys.argv:
            path.parent.mkdir(exist_ok=True)
            path.write_text(text)
if stale and "--check" in sys.argv:
    sys.exit("out of date, run scripts/accent-icons.py: " + ", ".join(stale))
