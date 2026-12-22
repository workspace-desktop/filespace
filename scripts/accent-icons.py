#!/usr/bin/env python3
"""Write the app icon and the folder icon in each desktop accent color.

packaging/cockpit.svg becomes packaging/icons/cockpit-<accent>.svg, and assets/folder.svg
becomes assets/folders/folder-<accent>.svg. Only the two gradient colors differ. Run this
again after changing a shape. With --check, fail when a file is out of date.

The folder colors are also in src/ui/folder_icon.rs; a test there compares the two.
"""
import pathlib
import sys

# GNOME's nine accents (also used by Workspace): lighter top left, deeper bottom right.
ACCENTS = {
    "blue": ("#48b7f6", "#3970eb"),
    "teal": ("#54c2c8", "#0384a4"),
    "green": ("#86c06a", "#008b49"),
    "yellow": ("#f7c948", "#d08000"),
    "orange": ("#ff9e52", "#e64700"),
    "red": ("#fe7886", "#de0021"),
    "pink": ("#fd93ab", "#cd4ca0"),
    "purple": ("#c878e0", "#822cb7"),
    "slate": ("#97abb9", "#657890"),
}
LIGHT, DEEP = "#ff8055", "#ff1200"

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
