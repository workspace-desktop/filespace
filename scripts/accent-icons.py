#!/usr/bin/env python3
"""Write the app icon and the folder icon in each desktop accent color.

packaging/cockpit.svg becomes packaging/icons/cockpit-<accent>.svg, and assets/folder.svg
becomes assets/folders/folder-<accent>.svg. Only the two gradient colors differ. Run this
again after changing a shape. With --check, fail when a file is out of date.

The folder colors are also in src/ui/folder_icon.rs; a test there compares the two.
"""
import pathlib
import sys

# GNOME's nine accents (also used by Workspace): lighter top left, and a clearly
# darker shade of the same color bottom right.
ACCENTS = {
    "blue": ("#48b7f6", "#005db9"),
    "teal": ("#54c2c8", "#026979"),
    "green": ("#86c06a", "#006e25"),
    "yellow": ("#f7c948", "#b26c02"),
    "orange": ("#ff9e52", "#c44002"),
    "red": ("#fe7886", "#af0025"),
    "pink": ("#fd93ab", "#b42a75"),
    "purple": ("#c878e0", "#6f0196"),
    "slate": ("#97abb9", "#465c71"),
}
LIGHT, DEEP = "#ff8055", "#d21c01"

root = pathlib.Path(__file__).resolve().parent.parent
stale = []
for source, variants in [
    ("packaging/cockpit.svg", "packaging/icons/cockpit-{}.svg"),
    ("assets/folder.svg", "assets/folders/folder-{}.svg"),
]:
    icon = (root / source).read_text()
    if icon.count(LIGHT) != 1 or icon.count(DEEP) != 1:
        sys.exit(f"{source} no longer has the two expected gradient colors")
    for name, (light, deep) in ACCENTS.items():
        path = root / variants.format(name)
        text = icon.replace(LIGHT, light).replace(DEEP, deep)
        if path.exists() and path.read_text() == text:
            continue
        stale.append(path.name)
        if "--check" not in sys.argv:
            path.parent.mkdir(exist_ok=True)
            path.write_text(text)
if stale and "--check" in sys.argv:
    sys.exit("out of date, run scripts/accent-icons.py: " + ", ".join(stale))
