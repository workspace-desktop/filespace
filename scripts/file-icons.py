#!/usr/bin/env python3
"""Draw Cockpit's file icons into assets/files/.

They follow assets/folder.svg: two pieces with a gap between them, the back one darker, both
fading to a darker shade of their own color on the right. src/ui/file_icon.rs decides which
file gets which icon.

Letters and symbols are written as outlines, so the icons need no fonts, but this script does:
Adwaita Sans, and Phosphor from the egui-phosphor crate in Cargo's registry. Needs fontTools.

    scripts/file-icons.py [--letters AdwaitaSans-Regular.ttf]
"""
import argparse
import math
import pathlib
import re
import sys

from fontTools.pens.boundsPen import BoundsPen
from fontTools.pens.svgPathPen import SVGPathPen
from fontTools.pens.transformPen import TransformPen
from fontTools.ttLib import TTFont
from fontTools.varLib import instancer

args = argparse.ArgumentParser(description="Draw Cockpit's file icons into assets/files/.")
args.add_argument("--letters", default="/usr/share/fonts/Adwaita/AdwaitaSans-Regular.ttf")
args = args.parse_args()
phosphor = sorted(pathlib.Path.home().glob(".cargo/registry/src/*/egui-phosphor-0.14*"))
if not phosphor:
    sys.exit("egui-phosphor 0.14 is not in Cargo's registry, run `cargo fetch` first")
phosphor = phosphor[-1]

LETTERS = instancer.instantiateVariableFont(TTFont(args.letters), {"wght": 780, "opsz": 32})
FILLED = TTFont(phosphor / "res/Phosphor-Fill.ttf")
LINES = TTFont(phosphor / "res/Phosphor-Bold.ttf")
SYMBOLS = dict(
    re.findall(
        r'pub const (\w+): &str = "\\u\{(\w+)\}"',
        (phosphor / "src/variants/codepoints.rs").read_text(),
    )
)

# The front piece from left to right, then the back piece. The first nine are the folder's.
COLORS = {
    "blue": ("#48b7f6", "#005db9", "#1769c6", "#004288"),
    "teal": ("#54c2c8", "#026979", "#1b7585", "#034b57"),
    "green": ("#86c06a", "#006e25", "#197a31", "#004e18"),
    "yellow": ("#f7c948", "#b26c02", "#bf781d", "#8b5301"),
    "orange": ("#ff9e52", "#c44002", "#d24d1a", "#962f01"),
    "red": ("#fe7886", "#af0025", "#bd1d31", "#7f0018"),
    "pink": ("#fd93ab", "#b42a75", "#c23981", "#8f0158"),
    "purple": ("#c878e0", "#6f0196", "#7b1aa3", "#4a0066"),
    "slate": ("#97abb9", "#465c71", "#51677d", "#2c4154"),
    "paper": ("#eef2f6", "#aebcca", "#8fa1b3", "#5f7489"),
    "indigo": ("#8f9bff", "#3236b0", "#3f45c4", "#22257f"),
    "cyan": ("#5fd6ee", "#0580a8", "#1390b5", "#04597a"),
    "brown": ("#dba67a", "#8a4b1e", "#9a5a2c", "#633210"),
    "rust": ("#f09a6c", "#a33a10", "#b34a1d", "#74270a"),
}
BACK = 'fill="url(#back)"'
FRONT = 'fill="url(#front)"'
MARK = 'fill="#fff" fill-opacity=".9"'
INK = 'fill="#4b6075" fill-opacity=".85"'


def num(value):
    return f"{value:.2f}".rstrip("0").rstrip(".")


def mix(a, b, part):
    pairs = [(int(a[i : i + 2], 16), int(b[i : i + 2], 16)) for i in (1, 3, 5)]
    return "#" + "".join(f"{round(x * (1 - part) + y * part):02x}" for x, y in pairs)


def outline(font, text, center, width, height):
    """The path of `text`, as large as fits into width by height around `center`."""
    glyphs, names = font.getGlyphSet(), font.getBestCmap()
    x, placed = 0, []
    for char in text:
        placed.append((glyphs[names[ord(char)]], x))
        x += placed[-1][0].width
    boxes = []
    for glyph, x in placed:
        pen = BoundsPen(glyphs)
        glyph.draw(TransformPen(pen, (1, 0, 0, 1, x, 0)))
        boxes.append(pen.bounds)
    left, bottom = min(b[0] for b in boxes), min(b[1] for b in boxes)
    right, top = max(b[2] for b in boxes), max(b[3] for b in boxes)
    scale = min(width / (right - left), height / (top - bottom))
    dx = center[0] - scale * (left + right) / 2
    dy = center[1] + scale * (bottom + top) / 2
    pen = SVGPathPen(glyphs, ntos=num)
    for glyph, x in placed:
        glyph.draw(TransformPen(pen, (scale, 0, 0, -scale, dx + scale * x, dy)))
    return pen.getCommands()


def label(text, height=None, width=68):
    height = height or {1: 32, 2: 28, 3: 23, 4: 19}[len(text)]
    return f'<path {MARK} d="{outline(LETTERS, text, (64, 83), width, height)}"/>'


def symbol(name, size, font=FILLED, center=(64, 82)):
    return f'<path {MARK} d="{outline(font, chr(int(SYMBOLS[name], 16)), center, size, size)}"/>'


def bars(rows, fill=MARK, radius=None):
    return "".join(
        f'<rect {fill} x="{x}" y="{y}" width="{w}" height="{h}" rx="{num(radius or h / 2)}"/>'
        for x, y, w, h in rows
    )


def polygon(points, radius, fill):
    """A polygon with rounded corners; `radius` is one number or one for each corner."""
    path = []
    for i, corner in enumerate(points):
        r = radius[i] if isinstance(radius, list) else radius

        def toward(other):
            length = math.dist(corner, other)
            part = min(r, length / 2) / length
            return " ".join(num(c + (o - c) * part) for c, o in zip(corner, other))

        start, end = toward(points[i - 1]), toward(points[(i + 1) % len(points)])
        path.append(f"{'L' if i else 'M'}{start}Q{num(corner[0])} {num(corner[1])} {end}")
    return f'<path {fill} d="{"".join(path)}Z"/>'


def block(x, y, right, bottom, radius, fill):
    return polygon([(x, y), (right, y), (right, bottom), (x, bottom)], radius, fill)


def fade(name, start, end, box):
    x1, y1, x2, y2 = map(num, box)
    return (
        f'<linearGradient id="{name}" gradientUnits="userSpaceOnUse" x1="{x1}" y1="{y1}" '
        f'x2="{x2}" y2="{y2}"><stop stop-color="{start}"/>'
        f'<stop offset="1" stop-color="{end}"/></linearGradient>'
    )


def document(defs, body):
    return (
        '<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 128 128" width="128" height="128">\n'
        f"  <defs>{defs}</defs>\n  {body}\n</svg>\n"
    )


def icon(color, body, box=(8, 40, 120, 80)):
    front, front_end, back, back_end = COLORS[color]
    return document(fade("back", back, back_end, box) + fade("front", front, front_end, box), body)


def sheet(color, mark=""):
    corner = polygon([(78, 10), (106, 38), (78, 38)], [3, 4, 4], BACK)
    page = [(22, 10), (71, 10), (71, 45), (106, 45), (106, 118), (22, 118)]
    page = polygon(page, [8, 3, 4, 3, 8, 8], FRONT)
    return icon(color, corner + page + mark, (22, 40, 106, 80))


def window(color, mark):
    dots = "".join(f'<circle cx="{x}" cy="30" r="3.2"/>' for x in (22, 33, 44))
    return icon(
        color,
        block(10, 20, 118, 40, [8, 8, 3, 3], BACK)
        + f'<g fill="#fff" fill-opacity=".75">{dots}</g>'
        + block(10, 48, 118, 108, [3, 3, 8, 8], FRONT)
        + mark,
    )


def box(color, mark):
    lid = block(10, 22, 118, 46, [7, 7, 3, 3], BACK)
    return icon(color, lid + block(16, 54, 112, 110, [3, 3, 8, 8], FRONT) + mark)


def film():
    holes = [(x, y, 8, 9) for x in (14, 106) for y in (29, 48.5, 70.5, 90)]
    return icon(
        "red",
        block(10, 20, 26, 108, [8, 3, 3, 8], BACK)
        + block(102, 20, 118, 108, [3, 8, 8, 3], BACK)
        + bars(holes, 'fill="#fff" fill-opacity=".75"', 2.5)
        + block(34, 20, 94, 108, 3, FRONT)
        + polygon([(52, 44), (84, 64), (52, 84)], 5, MARK),
    )


def database():
    def slab(y, height, fill):
        low = y + height
        return (
            f'<path {fill} d="M18 {y}V{low}C18 {low + 18} 110 {low + 18} 110 {low}V{y}'
            f'C110 {y + 18} 18 {y + 18} 18 {y}Z"/>'
        )

    top = f'<ellipse {FRONT} cx="64" cy="26" rx="46" ry="15"/>'
    return icon("orange", top + slab(38, 17, BACK) + slab(67, 14, FRONT) + slab(93, 8, BACK))


def cube_and_ball():
    """The ball stands in front of the cube, with the usual gap cut out around it."""
    front, front_end, back, back_end = COLORS["purple"]
    x, y, side = 54, 54, 44
    dx, dy = side * math.cos(math.pi / 6), side / 2

    def face(points, name):
        middle = [sum(axis) / 4 for axis in zip(*points)]
        points = [[m + (p - m) * 0.88 for p, m in zip(point, middle)] for point in points]
        return polygon(points, 4, f'fill="url(#{name})"')

    center, left, right = (x, y), (x - dx, y - dy), (x + dx, y - dy)
    low_left, low_right, low = (x - dx, y + dy), (x + dx, y + dy), (x, y + side)
    cube = (
        face([(x, y - side), right, center, left], "top")
        + face([left, center, low, low_left], "left")
        + face([center, right, low_right, low], "right")
    )
    shine, ball, ball_end = "#ffd2a8", *COLORS["orange"][:2]
    defs = (
        fade("top", mix(front, "#ffffff", 0.4), front, (x - dx, y - dy, x + dx, y - dy))
        + fade("left", front, mix(front, front_end, 0.75), (x - dx, y, x, y))
        + fade("right", mix(back, front_end, 0.3), back_end, (x, y, x + dx, y))
        + '<radialGradient id="ball" gradientUnits="userSpaceOnUse" cx="82" cy="70" r="46">'
        + f'<stop stop-color="{shine}"/><stop offset=".45" stop-color="{ball}"/>'
        + f'<stop offset="1" stop-color="{ball_end}"/></radialGradient>'
        + '<mask id="gap"><rect width="128" height="128" fill="#fff"/>'
        + '<circle cx="90" cy="86" r="34"/></mask>'
    )
    ball = '<circle fill="url(#ball)" cx="90" cy="86" r="28"/>'
    return document(defs, f'<g mask="url(#gap)">{cube}</g>{ball}')


def stroke(path, width):
    return (
        f'<path fill="none" stroke="#fff" stroke-opacity=".9" stroke-width="{width}" '
        f'stroke-linecap="round" stroke-linejoin="round" d="{path}"/>'
    )


ICONS = {
    "file": sheet("paper"),
    "text": sheet("paper", bars([(36, 60, 56, 7), (36, 75, 56, 7), (36, 90, 36, 7)], INK)),
    "markdown": sheet(
        "slate",
        f'<path {MARK} d="M36 96V70h8l8 11 8-11h8v26h-8V83l-8 10-8-10v13Z'
        'M78 70h8v12h7L82 97 71 82h7Z"/>',
    ),
    "document": sheet(
        "blue", bars([(36, 58, 30, 9), (36, 76, 56, 6), (36, 88, 56, 6), (36, 100, 38, 6)])
    ),
    "pdf": sheet("red", label("PDF", 25, 66)),
    "ebook": icon(
        "indigo",
        block(20, 12, 36, 116, [8, 3, 3, 8], BACK)
        + block(44, 12, 108, 116, [3, 8, 8, 3], FRONT)
        + f'<path {MARK} d="M78 12h16v36l-8-7-8 7z"/>',
    ),
    "spreadsheet": sheet(
        "green", bars([(x, y, 25, 12) for y in (57, 75, 93) for x in (36, 67)], radius=3)
    ),
    "presentation": icon(
        "orange",
        block(10, 14, 118, 30, [7, 7, 3, 3], BACK)
        + block(16, 38, 112, 92, [3, 3, 7, 7], FRONT)
        + bars([(38, 66, 12, 16), (58, 56, 12, 26), (78, 48, 12, 34)], radius=2)
        + '<path fill="none" stroke="url(#back)" stroke-width="8" stroke-linecap="round" '
        'd="M50 104L44 116M78 104L84 116"/>',
    ),
    "mail": icon(
        "blue",
        f'<path {BACK} d="M18 22H110A8 8 0 0 1 117 28L67 62Q64 64 61 62L11 28A8 8 0 0 1 18 22Z"/>'
        f'<path {FRONT} d="M10 38L58 70.5Q64 74.5 70 70.5L118 38V98A8 8 0 0 1 110 106H18'
        'A8 8 0 0 1 10 98Z"/>',
    ),
    "font": sheet("purple", label("Aa", 34, 60)),
    "key": sheet("yellow", symbol("KEY", 46)),
    "config": sheet("slate", symbol("SLIDERS_HORIZONTAL", 52, LINES)),
    "image": icon(
        "purple",
        f'<path {BACK} d="M18 20H110A8 8 0 0 1 118 28V69L95 47Q91 43.5 87 47L59 73L47 62'
        'Q43 58.5 39 62L10 88V28A8 8 0 0 1 18 20Z"/>'
        f'<path {FRONT} d="M10 99L40 72.5Q43 70 46 72.5L58 84L88 57Q91 54.5 94 57L118 80V100'
        'A8 8 0 0 1 110 108H18A8 8 0 0 1 10 100Z"/>'
        f'<circle {MARK} cx="38" cy="40" r="9"/>',
    ),
    "video": film(),
    "audio": sheet("pink", symbol("MUSIC_NOTES", 48)),
    "playlist": sheet("pink", symbol("PLAYLIST", 54, LINES)),
    "model": cube_and_ball(),
    "archive": box("yellow", bars([(46, 66, 36, 10)])),
    "package": box("brown", f'<path {MARK} d="M56 54h16v26l-8-6-8 6z"/>'),
    "disk": icon(
        "slate",
        f'<path {BACK} fill-rule="evenodd" d="M64 10A54 54 0 1 0 64 118A54 54 0 1 0 64 10Z'
        'M64 22A42 42 0 1 1 64 106A42 42 0 1 1 64 22Z"/>'
        f'<path {FRONT} fill-rule="evenodd" d="M64 29A35 35 0 1 0 64 99A35 35 0 1 0 64 29Z'
        'M64 53A11 11 0 1 1 64 75A11 11 0 1 1 64 53Z"/>',
    ),
    "app": window("green", symbol("GEAR_SIX", 42, center=(64, 78))),
    "database": database(),
    "shell": window("slate", stroke("M34 66L47 78L34 90M57 91H76", 7)),
    "diff": sheet("green", stroke("M64 56V80M52 68H76M52 98H76", 8)),
    "json": sheet("slate", symbol("BRACKETS_CURLY", 50, LINES)),
    "code": sheet("teal", symbol("CODE", 58, LINES)),
}
# Languages and formats that go by their name.
for name, color, text in [
    ("asm", "slate", "ASM"),
    ("c", "indigo", "C"),
    ("cpp", "indigo", "C++"),
    ("cs", "purple", "C#"),
    ("css", "purple", "CSS"),
    ("csv", "green", "CSV"),
    ("dart", "teal", "DART"),
    ("ex", "purple", "EX"),
    ("glsl", "teal", "GLSL"),
    ("go", "cyan", "GO"),
    ("h", "indigo", "H"),
    ("hs", "purple", "HS"),
    ("html", "orange", "HTML"),
    ("ipynb", "orange", "NB"),
    ("java", "orange", "JAVA"),
    ("jl", "purple", "JL"),
    ("js", "yellow", "JS"),
    ("jsx", "cyan", "JSX"),
    ("kt", "purple", "KT"),
    ("lua", "indigo", "LUA"),
    ("php", "indigo", "PHP"),
    ("ps1", "blue", "PS"),
    ("py", "blue", "PY"),
    ("r", "blue", "R"),
    ("rb", "red", "RB"),
    ("rs", "rust", "RS"),
    ("scala", "red", "SC"),
    ("scss", "pink", "SCSS"),
    ("sql", "teal", "SQL"),
    ("svelte", "orange", "SV"),
    ("svg", "purple", "SVG"),
    ("swift", "orange", "SW"),
    ("toml", "slate", "TOML"),
    ("ts", "blue", "TS"),
    ("tsx", "blue", "TSX"),
    ("vue", "green", "VUE"),
    ("wasm", "indigo", "WASM"),
    ("xml", "slate", "XML"),
    ("yaml", "slate", "YML"),
    ("zig", "yellow", "ZIG"),
]:
    ICONS[name] = sheet(color, label(text))

out = pathlib.Path(__file__).resolve().parent.parent / "assets/files"
out.mkdir(exist_ok=True)
for name, svg in ICONS.items():
    (out / f"{name}.svg").write_text(svg)
unknown = sorted(p.name for p in out.glob("*.svg") if p.stem not in ICONS)
print(f"{len(ICONS)} icons in {out}" + (f", not drawn here: {', '.join(unknown)}" if unknown else ""))
