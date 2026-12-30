"""Music, a 3D model, code and documents for the demo home. Needs its pictures.

usage: files.py HOME
"""

import os, shutil, subprocess, sys, tarfile, textwrap
import glb
import numpy as np
from PIL import Image, ImageDraw, ImageFont

out = sys.argv[1]
P = lambda *a: os.path.join(out, *a)


def write(name, text):
    os.makedirs(os.path.dirname(P(name)), exist_ok=True)
    with open(P(name), "w") as file:
        file.write(textwrap.dedent(text).lstrip("\n"))


def font_file(name):
    """The file of an installed font, by a fontconfig pattern."""
    found = ["fc-match", "-f", "%{file}", name]
    return subprocess.run(found, check=True, capture_output=True, text=True).stdout


# ---- music
R = 44100


def tone(f, n, kind="saw"):
    t = np.arange(n) / R
    x = np.zeros(n)
    for h in range(1, 9):
        x += np.sin(2 * np.pi * f * h * t + h) / (h ** (1.25 if kind == "saw" else 2.4))
    return x


def track(seed, seconds, bpm, chords, plan):
    rng = np.random.default_rng(seed)
    n = seconds * R
    beat = int(R * 60 / bpm)
    mixd = np.zeros(n)
    t = np.arange(n) / R
    level = np.interp(np.linspace(0, 1, n), np.linspace(0, 1, len(plan)), plan)
    for b, start in enumerate(range(0, n, beat)):
        lev = level[min(start, n - 1)]
        m = min(beat, n - start)
        env = np.exp(-np.arange(m) / R * 9)
        if lev > 0.45 and b % 2 == 0:
            k = np.arange(m) / R
            mixd[start : start + m] += (
                1.1
                * np.sin(2 * np.pi * (48 * k + 9 * (1 - np.exp(-k * 28))))
                * np.exp(-k * 7)
                * lev
            )
        if lev > 0.55 and b % 2 == 1:
            mixd[start : start + m] += (
                0.55 * rng.normal(0, 1, m) * np.exp(-np.arange(m) / R * 22) * lev
            )
        for q in range(2):
            s = start + q * beat // 2
            m2 = min(beat // 2, max(0, n - s))
            if lev > 0.35 and m2 > 0:
                mixd[s : s + m2] += (
                    0.16 * rng.normal(0, 1, m2) * np.exp(-np.arange(m2) / R * 60) * lev
                )
        c = chords[(b // 8) % len(chords)]
        f = c[b % len(c)] * (2 if b % 3 else 4)
        mixd[start : start + m] += 0.33 * tone(f, m, "soft") * env * (0.3 + 0.7 * lev)
    bar = beat * 8
    for i, start in enumerate(range(0, n, bar)):
        m = min(bar, n - start)
        a = np.minimum(
            1, np.minimum(np.arange(m) / (R * 0.5), (m - np.arange(m)) / (R * 0.35))
        )
        for f in chords[i % len(chords)]:
            mixd[start : start + m] += (
                0.13 * tone(f, m) * a * (0.35 + 0.65 * level[start : start + m])
            )
    mixd *= 0.55 + 0.45 * level
    mixd *= np.minimum(1, np.minimum(t / 0.6, (seconds - t) / 2.5))
    return mixd / np.abs(mixd).max() * 0.93


def save_audio(x, name, *args):
    os.makedirs(P("Music"), exist_ok=True)
    raw = (np.stack([x, np.roll(x, 180)], 1) * 32767).astype("<i2").tobytes()
    subprocess.run(
        [
            "ffmpeg",
            "-loglevel",
            "error",
            "-y",
            "-f",
            "s16le",
            "-ar",
            str(R),
            "-ac",
            "2",
            "-i",
            "-",
            *args,
            P("Music", name),
        ],
        input=raw,
        check=True,
    )


am, f, c, g = (
    [110, 130.8, 164.8, 220],
    [87.3, 130.8, 174.6, 220],
    [130.8, 164.8, 196, 261.6],
    [98, 146.8, 196, 246.9],
)
meta = lambda title: [
    "-metadata",
    f"title={title}",
    "-metadata",
    "artist=Aurora Field Trip",
    "-metadata",
    "album=Demo Tapes",
]
save_audio(
    track(
        3,
        96,
        104,
        [am, f, c, g],
        [0.12, 0.2, 0.5, 0.62, 0.35, 0.8, 1, 1, 0.3, 0.45, 0.95, 1, 0.9, 0.25, 0.1],
    ),
    "Northern Line.mp3",
    "-b:a",
    "192k",
    *meta("Northern Line"),
)
save_audio(
    track(7, 41, 82, [c, am, f, g], [0.1, 0.4, 0.7, 0.4, 0.9, 0.7, 0.2]),
    "Synth Sketch.mp3",
    "-b:a",
    "192k",
    *meta("Synth Sketch"),
)
save_audio(
    track(12, 58, 120, [am, am, f, g], [0.3, 0.6, 1, 0.5, 1, 0.9, 0.3]),
    "Second Light.flac",
    *meta("Second Light"),
)
r = np.random.default_rng(1)
n = 47 * R
x = np.cumsum(r.normal(0, 1, n))
x -= np.convolve(x, np.ones(400) / 400, "same")
x *= 0.35 + np.interp(np.arange(n), np.linspace(0, n, 40), r.uniform(0, 1, 40) ** 2)
save_audio(
    x / np.abs(x).max() * 0.8,
    "Field Recording 01.ogg",
    "-c:a",
    "libvorbis",
    "-q:a",
    "5",
    *meta("Field Recording 01"),
)
write(
    "Music/Late set.m3u8",
    "#EXTM3U\nNorthern Line.mp3\nSecond Light.flac\nSynth Sketch.mp3\n",
)

# ---- a trefoil knot
u = np.linspace(0, 2 * np.pi, 320, endpoint=False)
k = lambda u: np.stack(
    [
        np.sin(u) + 2 * np.sin(2 * u),
        np.cos(u) - 2 * np.cos(2 * u),
        -1.15 * np.sin(3 * u),
    ],
    1,
)
p = k(u)
T = k(u + 1e-3) - k(u - 1e-3)
T /= np.linalg.norm(T, axis=1)[:, None]
N = np.zeros_like(T)
N[0] = np.cross(T[0], [0, 0, 1])
N[0] /= np.linalg.norm(N[0])
for i in range(1, len(u)):
    N[i] = N[i - 1] - T[i] * (N[i - 1] @ T[i])
    N[i] /= np.linalg.norm(N[i])
B = np.cross(T, N)
m = 28
a = np.linspace(0, 2 * np.pi, m, endpoint=False)
end = N[-1]
twist = np.arctan2(end @ B[0], end @ N[0])
points, faces = [], []
for i in range(len(u)):
    for w in a - twist * i / len(u):
        points.append(p[i] + 0.62 * (np.cos(w) * N[i] + np.sin(w) * B[i]))
q = lambda i, j: (i % len(u)) * m + j % m
for i in range(len(u)):
    for j in range(m):
        faces.append([q(i, j), q(i, j + 1), q(i + 1, j + 1), q(i + 1, j)])
os.makedirs(P("Projects/aurora/assets"), exist_ok=True)
glb.save(P("Projects/aurora/assets/knot.glb"), points, faces)

# ---- code
write(
    "Projects/aurora/Cargo.toml",
    """
    [package]
    name = "aurora"
    version = "0.3.0"
    edition = "2024"

    [dependencies]
    glam = "0.31"
    rayon = "1.11"
    """,
)
write(
    "Projects/aurora/README.md",
    """
    # Aurora

    Draws the northern lights as a field of drifting curtains.

    ## Try it

    1. Build it. Any recent Linux works.

       ```sh
       cargo run --release -- --frames 240
       ```

    2. Press **Space** to freeze the sky.

    ## What's inside

    - `field.rs` moves the curtains
    - `main.rs` draws 240 frames and says how long that took
    - `assets/` has the sky and a knot, just for fun
    """,
)
write(
    "Projects/aurora/src/main.rs",
    """
    use aurora::{Field, Palette};
    use std::time::Instant;

    const FRAMES: usize = 240;

    /// Draw the northern lights, one curtain at a time.
    fn main() {
        let start = Instant::now();
        let mut field = Field::new(1920, 1080);
        field.palette = Palette::NORTHERN;

        for frame in 0..FRAMES {
            field.step(frame as f32 / 60.0);
            for curtain in field.curtains_mut() {
                curtain.drift(0.4);
                curtain.glow *= 0.98;
            }
        }

        let ms = start.elapsed().as_millis();
        println!("{FRAMES} frames in {ms} ms");
    }
    """,
)
write(
    "Projects/aurora/src/field.rs",
    """
    use glam::Vec2;

    /// One ribbon of light.
    pub struct Curtain {
        pub base: Vec2,
        pub glow: f32,
    }

    impl Curtain {
        pub fn drift(&mut self, wind: f32) {
            self.base.x += wind;
        }
    }
    """,
)
write("Projects/aurora/src/lib.rs", "mod field;\npub use field::Curtain;\n")
write("Projects/aurora/.gitignore", "target\n")
write(
    "Projects/website/index.html",
    '<!doctype html>\n<title>Aurora</title>\n<link rel="stylesheet" href="styles.css">\n<h1>Aurora</h1>\n',
)
write("Projects/website/styles.css", "h1 { font: 600 3rem system-ui; }\n")
write("Projects/website/app.js", "console.log('hello');\n")
write("Projects/dotfiles/config.fish", "set -g fish_greeting\n")
write("Projects/dotfiles/init.lua", "vim.o.number = true\n")
write(
    "Projects/dotfiles/install.sh",
    '#!/bin/sh\nln -s "$PWD/config.fish" ~/.config/fish/\n',
)

# ---- documents
write(
    "Documents/budget.csv",
    "month,rent,food,trips\nOctober,820,310,120\nNovember,820,295,640\nDecember,820,340,85\n",
)
write(
    "Documents/Packing list.md",
    "# Iceland, October\n\n- [x] Tripod\n- [x] Wool socks\n- [ ] Spare batteries\n- [ ] Thermos\n",
)
write(
    "Documents/Letter to Ada.txt",
    "Dear Ada,\n\nthe pictures from the trip are ready.\n",
)
sans = font_file("Adwaita Sans")
font = lambda size: ImageFont.truetype(sans, size)
for no, who, total in [
    ("2026-041", "Lighthouse Print", "1,240.00"),
    ("2026-042", "Harbour Cafe", "310.00"),
    ("2026-043", "Field & Stone", "2,085.00"),
]:
    im = Image.new("RGB", (1240, 1754), "white")
    d = ImageDraw.Draw(im)
    d.rectangle([0, 0, 1240, 26], fill="#ea7a30")
    d.text((110, 150), "Invoice", font=font(92), fill="#1b1c20")
    d.text((110, 270), no, font=font(38), fill="#8e8c87")
    d.text((110, 420), who, font=font(46), fill="#1b1c20")
    for i in range(5):
        y = 620 + i * 96
        d.line([110, y, 1130, y], fill="#d9d7d2", width=2)
        d.rectangle([110, y + 34, 110 + 420 - i * 47, y + 56], fill="#cfcdc7")
        d.rectangle([980, y + 34, 1130, y + 56], fill="#cfcdc7")
    d.text((110, 1220), "Total", font=font(52), fill="#1b1c20")
    d.text(
        (1130 - d.textlength(total, font=font(52)), 1220),
        total,
        font=font(52),
        fill="#1b1c20",
    )
    os.makedirs(P("Documents/Invoices"), exist_ok=True)
    im.save(P("Documents/Invoices", f"Invoice {no}.pdf"), resolution=150)
# ---- downloads, desktop, templates
os.makedirs(P("Downloads"), exist_ok=True)
shutil.copy(
    font_file("Noto Serif Display:medium"),
    P("Downloads/NotoSerifDisplay-Medium.ttf"),
)
with tarfile.open(P("Downloads/photos-backup.tar.gz"), "w:gz") as t:
    t.add(P("Pictures/Iceland/DSC_045.jpg"), "photos/DSC_045.jpg")
write("Downloads/poster-kit.zip", "")
subprocess.run(
    [
        "python3",
        "-m",
        "zipfile",
        "-c",
        os.path.abspath(P("Downloads/poster-kit.zip")),
        "Pictures/Posters/shapes.png",
        "Pictures/Posters/tides.png",
    ],
    cwd=out,
    check=True,
)
write("Desktop/Ideas.md", "# Ideas\n\n- Print the aurora on fabric\n")
write("Templates/Note.md", "# \n")
write("Templates/Script.sh", "#!/bin/sh\n")
