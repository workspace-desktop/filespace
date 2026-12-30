"""The pictures of the demo home. usage: pictures.py HOME"""

import sys, os
import numpy as np
from PIL import Image, ImageDraw, ImageFilter

W, H = 1600, 1067


def rgb(h):
    return np.array([int(h[i : i + 2], 16) for i in (1, 3, 5)], float) / 255


def mix(a, b, t):
    return a + (b - a) * t


def smooth(t):
    return t * t * (3 - 2 * t)


def noise(rng, n, cells):
    """smooth 1D noise with `cells` bumps"""
    g = rng.uniform(-1, 1, cells + 3)
    x = np.linspace(0, cells, n, endpoint=False)
    i = x.astype(int)
    f = smooth(x - i)
    return g[i] * (1 - f) + g[i + 1] * f


def ridge(rng, w, cells, rough=0.5, octaves=7):
    y, a = np.zeros(w), 1.0
    for o in range(octaves):
        n = noise(rng, w, cells * 2**o)
        y += a * (1 - 2 * np.abs(n) if o < 3 else n)
        a *= rough
    return y / 2


def noise2(rng, h, w, cy, cx):
    g = rng.uniform(0, 1, (cy + 2, cx + 2))
    y = np.linspace(0, cy, h, endpoint=False)
    x = np.linspace(0, cx, w, endpoint=False)
    i, j = y.astype(int), x.astype(int)
    fy, fx = smooth(y - i)[:, None], smooth(x - j)[None]
    a = g[i][:, j] * (1 - fx) + g[i][:, j + 1] * fx
    b = g[i + 1][:, j] * (1 - fx) + g[i + 1][:, j + 1] * fx
    return a * (1 - fy) + b * fy


def clouds(rng, h, w, cy, cx, octaves=5):
    s, a, t = np.zeros((h, w)), 1.0, 0
    for o in range(octaves):
        s += a * noise2(rng, h, w, cy * 2**o, cx * 2**o)
        t += a
        a *= 0.55
    return s / t


def scene(
    seed,
    top,
    mid,
    horizon,
    far,
    near,
    w=W,
    h=H,
    sun=None,
    stars=0,
    aurora=None,
    lake=False,
    layers=6,
    cloud=None,
    start=0.46,
    trees=False,
    t=0.0,
):
    rng = np.random.default_rng(seed)
    yy = np.linspace(0, 1, h)[:, None, None]
    xx = np.linspace(0, 1, w)[None, :, None]
    top, mid, horizon, far, near = map(rgb, (top, mid, horizon, far, near))
    sky = np.where(
        yy < 0.35,
        mix(top, mid, smooth(np.clip(yy / 0.35, 0, 1))),
        mix(mid, horizon, smooth(np.clip((yy - 0.35) / 0.32, 0, 1))),
    )
    img = np.broadcast_to(sky, (h, w, 3)).copy()
    if stars:
        for _ in range(stars):
            y, x, b = (
                int(rng.uniform(0, 0.55) * h),
                int(rng.uniform(0, w - 2)),
                rng.uniform(0.15, 0.9) ** 2,
            )
            img[y : y + (2 if b > 0.45 else 1), x : x + (2 if b > 0.45 else 1)] += b * (
                1 - y / h / 0.6
            )
    if aurora:
        x = np.linspace(0, 1, w)
        for k, (color, y0, s) in enumerate(aurora):
            line = (
                y0
                + 0.07 * np.sin(2 * np.pi * (x * (0.9 + 0.3 * k) + 0.13 * k + t))
                + 0.035 * noise(rng, w, 9)
            )
            rays = 0.55 + 0.45 * np.clip(
                noise(rng, w, 90) * 0.6 + noise(rng, w, 28) * 0.7 + 0.3, 0, 1
            )
            d = line[None] - np.linspace(0, 1, h)[:, None]
            glow = (
                np.where(d > 0, np.exp(-d / 0.13), np.exp(d / 0.012))
                * rays[None]
                * (0.35 + 0.65 * np.sin(np.pi * np.clip(x * 1.1 - 0.05, 0, 1)))[None]
            )
            img += (glow * s)[..., None] * mix(
                rgb(color), rgb("#8a5cff"), np.clip(d / 0.42, 0, 0.75)[..., None]
            )
    if cloud:
        c = np.clip((clouds(rng, h, w, 5, 4) - 0.5) * 3.2, 0, 1)[..., None] * np.clip(
            1.25 - yy / 0.5, 0, 1
        )
        img = mix(img, rgb(cloud), c * 0.75)
    if sun:
        x, y, r, color, glow = sun
        d = np.hypot((xx[..., 0] - x) * w / h, yy[..., 0] - y)
        img += (np.exp(-((d / glow) ** 1.1)) * 0.55)[..., None] * rgb(color)
        disc = np.clip((r - d) * h / 1.5 + 0.5, 0, 1)[..., None]
        img = mix(img, np.minimum(rgb(color) * 1.12 + 0.1, 1), disc)
    shore = 0.72 if lake else 1.0
    xs = np.arange(w)
    for k in range(layers):
        t = k / (layers - 1)
        base = start + (shore - 0.03 - start if lake else 0.46) * t**1.15
        amp = mix(0.055, 0.12 if not lake else 0.03, t)
        y = base - amp * ridge(rng, w, 3 + k, 0.46 if k < layers - 1 else 0.42)
        if trees and k >= layers - 2:
            n = 260 - 90 * (layers - 1 - k)
            cx = np.sort(rng.uniform(0, w, n))
            size = rng.uniform(0.35, 1, n) * (0.05 if k == layers - 1 else 0.026)
            tree = np.zeros(w)
            for c, s in zip(cx, size):
                half = s * h * 0.2
                d = np.abs(xs - c)
                tree = np.maximum(
                    tree,
                    np.where(
                        d < half,
                        s * (1 - d / half) * (0.88 + 0.12 * np.cos(d * 1.7)),
                        0,
                    ),
                )
            y = y - tree
        color = mix(far, near, t**0.85)
        edge = np.clip((yy[..., 0] - y[None]) * h + 0.5, 0, 1)[..., None]
        depth = np.clip((yy[..., 0] - y[None]) / 0.3, 0, 1)[..., None]
        mist = mix(color, mix(horizon, color, 0.35 + 0.5 * t), depth * (0.85 - 0.7 * t))
        img = mix(img, mist, edge)
    if lake:
        img = np.clip(img, 0, 1)
        s = int(shore * h)
        n = h - s
        ripple = (np.sin(np.arange(n) ** 0.72 * 2.4) * np.linspace(0.5, 5, n)).astype(
            int
        )
        for i in range(n):
            src = max(0, s - 1 - int(i * 1.35))
            row = np.roll(img[src], ripple[i], axis=0)
            img[s + i] = (
                mix(
                    row * mix(np.ones(3), horizon, 0.75) * 0.88,
                    near,
                    0.12 + 0.4 * (i / n) ** 1.5,
                )
                + 0.035 * max(0, np.sin(i**0.8 * 1.9)) * horizon
            )
        img[s - 1 : s + 1] = mix(img[s - 1 : s + 1], horizon, 0.12)
    v = 1 - 0.16 * ((xx[..., 0] - 0.5) ** 2 + (yy[..., 0] - 0.5) ** 2)[..., None] * 2
    img = img * v + rng.normal(0, 0.008, (h, w, 1))
    return Image.fromarray((np.clip(img, 0, 1) * 255).astype(np.uint8))


def spheres(seed, back, floor, balls):
    rng = np.random.default_rng(seed)
    y, x = np.mgrid[0:H, 0:W]
    u, v = (x - W / 2) / H, y / H
    g = np.exp(-((u + 0.25) ** 2 + (v - 0.2) ** 2) / 0.5)[..., None]
    line = smooth(np.clip((v - 0.6) / 0.16, 0, 1))[..., None]
    img = mix(
        rgb(back) * (0.72 + 0.42 * g),
        rgb(floor)
        * (0.78 + 0.35 * np.exp(-((u + 0.1) ** 2 + (v - 0.86) ** 2) / 0.22)[..., None]),
        line,
    )
    for bx, r, color, ground in balls:
        d = np.hypot((u - bx - r * 0.55) / (r * 1.5), (v - ground - 0.012) / (r * 0.24))
        img *= 1 - 0.5 * np.exp(-(d**2) * 1.5)[..., None]
    L = np.array([-0.52, -0.66, 0.55])
    L /= np.linalg.norm(L)
    for bx, r, color, ground in balls:
        cy = ground - r
        nx, ny = (u - bx) / r, (v - cy) / r
        q = nx**2 + ny**2
        inside = np.clip((1 - np.sqrt(q)) * r * H + 0.5, 0, 1)[..., None]
        nz = np.sqrt(np.clip(1 - q, 0, 1))
        lam = np.clip(nx * L[0] + ny * L[1] + nz * L[2], 0, 1)
        spec = np.clip(2 * lam * nz - L[2], 0, 1) ** 38
        rim = np.clip(ny, 0, 1) ** 2 * (1 - nz)
        c = (
            rgb(color) * (0.2 + 0.95 * lam)[..., None]
            + spec[..., None] * 0.6
            + rim[..., None] * rgb(floor) * 0.55
        )
        img = mix(img, c, inside)
    return Image.fromarray(
        (np.clip(img + rng.normal(0, 0.007, (H, W, 1)), 0, 1) * 255).astype(np.uint8)
    )


def skyline(seed, top, bottom, dark, lights):
    rng = np.random.default_rng(seed)
    yy = np.linspace(0, 1, H)[:, None, None]
    im = Image.fromarray(
        (
            np.broadcast_to(
                mix(rgb(top), rgb(bottom), smooth(np.clip(yy / 0.8, 0, 1))), (H, W, 3)
            )
            * 255
        ).astype(np.uint8)
    )
    d = ImageDraw.Draw(im)
    for layer in range(4):
        t = layer / 3
        x = -20
        color = mix(mix(rgb(bottom), rgb(dark), 0.35), rgb(dark), t)
        while x < W:
            bw, bh = (
                int(rng.uniform(55, 130) * (0.8 + 0.5 * t)),
                int(rng.uniform(0.18, 0.5) * H * (1.12 - 0.42 * t)),
            )
            y = int(H - bh)
            d.rectangle([x, y, x + bw, H], fill=tuple(int(c * 255) for c in color))
            if rng.uniform() < 0.3:
                d.rectangle(
                    [x + bw // 2 - 2, y - int(bh * 0.13), x + bw // 2 + 1, y],
                    fill=tuple(int(c * 255) for c in color),
                )
            if layer:
                for wy in range(y + 14, H, 17 + layer):
                    for wx in range(x + 8, x + bw - 9, 13 + layer):
                        if rng.uniform() < 0.33:
                            c = (
                                rgb(lights[rng.integers(len(lights))])
                                * rng.uniform(0.45, 1.0)
                                * (0.55 + 0.45 * t)
                            )
                            d.rectangle(
                                [wx, wy, wx + 5 + layer, wy + 8 + layer],
                                fill=tuple(int(v * 255) for v in c),
                            )
            x += bw + int(rng.uniform(-6, 12))
    glow = im.filter(ImageFilter.GaussianBlur(14))
    a, b = np.asarray(im, float) / 255, np.asarray(glow, float) / 255
    return Image.fromarray(
        (np.clip(a + b * 0.45 + rng.normal(0, 0.008, (H, W, 1)), 0, 1) * 255).astype(
            np.uint8
        )
    )


def poster(kind, paper, colors):
    w, h, k = 1200, 1600, 2
    im = Image.new("RGB", (w * k, h * k), paper)
    d = ImageDraw.Draw(im)
    e = lambda x, y, r, c: d.ellipse(
        [(x - r) * k, (y - r) * k, (x + r) * k, (y + r) * k], fill=c
    )
    if kind == 0:
        for i, c in enumerate(colors * 2):
            e(600, 760, 520 - i * 88, c)
        d.rectangle([0, 760 * k, w * k, h * k], fill=paper)
        for i in range(9):
            d.rectangle(
                [80 * k, (820 + i * 74) * k, 1120 * k, (820 + i * 74 + 40 - i * 4) * k],
                fill=colors[0],
            )
    elif kind == 1:
        for y in range(4):
            for x in range(3):
                a, b, c = (
                    x * 340 + 120,
                    y * 340 + 130,
                    colors[(x * 2 + y * 3) % len(colors)],
                )
                box = [a * k, b * k, (a + 300) * k, (b + 300) * k]
                q = (x + 2 * y) % 4
                if q == 0:
                    d.pieslice(
                        [a * k, b * k, (a + 600) * k, (b + 600) * k], 180, 270, fill=c
                    )
                elif q == 1:
                    d.ellipse(box, fill=c)
                elif q == 2:
                    d.polygon(
                        [
                            (a * k, (b + 300) * k),
                            ((a + 300) * k, (b + 300) * k),
                            ((a + 300) * k, b * k),
                        ],
                        fill=c,
                    )
                else:
                    d.pieslice(
                        [(a - 300) * k, (b - 300) * k, (a + 300) * k, (b + 300) * k],
                        0,
                        90,
                        fill=c,
                    )
    else:
        for i in range(26):
            y = 120 + i * 54
            a = 90 + 420 * np.sin(i * 0.26) ** 2
            d.rounded_rectangle(
                [a * k, y * k, (w - 520 + a) * k, (y + 30) * k],
                radius=15 * k,
                fill=colors[i % len(colors)],
            )
    return im.resize((w, h), Image.LANCZOS)


if __name__ == "__main__":

    def save(im, name):
        p = os.path.join(sys.argv[1], name)
        os.makedirs(os.path.dirname(p), exist_ok=True)
        im.save(p, quality=90) if p.endswith("jpg") else im.save(p)

    ICELAND = [
        (
            "041",
            dict(
                seed=11,
                top="#2b2f63",
                mid="#b0597a",
                horizon="#ffb27a",
                far="#a4607f",
                near="#1c1430",
                sun=(0.68, 0.40, 0.035, "#ffe2b0", 0.17),
                start=0.5,
            ),
        ),
        (
            "042",
            dict(
                seed=5,
                top="#3f7fae",
                mid="#8fc3dc",
                horizon="#e8f3f4",
                far="#9fc4d3",
                near="#123446",
                sun=(0.3, 0.3, 0.02, "#ffffff", 0.2),
                cloud="#f4fafc",
                start=0.45,
            ),
        ),
        (
            "043",
            dict(
                seed=23,
                top="#040b16",
                mid="#0a2430",
                horizon="#14504f",
                far="#10393f",
                near="#02070b",
                stars=900,
                aurora=[("#35f0a0", 0.43, 0.75), ("#4be3c1", 0.30, 0.4)],
                trees=True,
                start=0.56,
            ),
        ),
        (
            "044",
            dict(
                seed=31,
                top="#264a72",
                mid="#e08a56",
                horizon="#ffd58c",
                far="#c47a55",
                near="#24140f",
                sun=(0.42, 0.44, 0.045, "#fff0c4", 0.2),
                lake=True,
                start=0.52,
            ),
        ),
        (
            "045",
            dict(
                seed=8,
                top="#8d99a3",
                mid="#b9c1c6",
                horizon="#dfe3e4",
                far="#b4bdc2",
                near="#2a3339",
                cloud="#e9ecee",
                trees=True,
                start=0.42,
            ),
        ),
        (
            "046",
            dict(
                seed=17,
                top="#0d1030",
                mid="#3b2f6b",
                horizon="#a06a9c",
                far="#5a4680",
                near="#0b0a1c",
                stars=500,
                sun=(0.74, 0.2, 0.022, "#f6f0ff", 0.09),
                start=0.5,
            ),
        ),
        (
            "047",
            dict(
                seed=42,
                top="#2c6fb0",
                mid="#7fb8dd",
                horizon="#dcefe9",
                far="#8fb9a5",
                near="#173a22",
                cloud="#ffffff",
                trees=True,
                start=0.5,
            ),
        ),
        (
            "048",
            dict(
                seed=77,
                top="#2a0f2e",
                mid="#a32a45",
                horizon="#ff8a5c",
                far="#8d2f4c",
                near="#170812",
                sun=(0.24, 0.47, 0.05, "#ffc58a", 0.15),
                start=0.52,
            ),
        ),
        (
            "049",
            dict(
                seed=58,
                top="#16324a",
                mid="#4f8f9c",
                horizon="#f2d5b0",
                far="#6d97a0",
                near="#0d2029",
                lake=True,
                trees=True,
                start=0.5,
            ),
        ),
    ]
    for n, kw in ICELAND:
        save(scene(**kw), f"Pictures/Iceland/DSC_{n}.jpg")
    save(
        spheres(
            1,
            "#d9825b",
            "#f0c9a8",
            [
                (-0.28, 0.17, "#f6efe6", 0.86),
                (0.08, 0.25, "#d14b32", 0.9),
                (0.42, 0.11, "#2c5f6b", 0.84),
            ],
        ),
        "Pictures/Studio/still 01.jpg",
    )
    save(
        spheres(
            2,
            "#5b6fa8",
            "#aab6dc",
            [
                (-0.34, 0.12, "#f2c14e", 0.85),
                (-0.02, 0.21, "#eef0f7", 0.88),
                (0.36, 0.16, "#27335c", 0.87),
            ],
        ),
        "Pictures/Studio/still 02.jpg",
    )
    save(
        spheres(
            3,
            "#3e6b5a",
            "#a9cdb6",
            [
                (-0.2, 0.24, "#e9e3d2", 0.9),
                (0.24, 0.14, "#ef8354", 0.86),
                (0.48, 0.09, "#1f3d33", 0.83),
            ],
        ),
        "Pictures/Studio/still 03.jpg",
    )
    save(
        skyline(4, "#0b1030", "#8b4a6b", "#0a0a16", ["#ffd38a", "#ffe9c4", "#9fd4ff"]),
        "Pictures/City/harbour, night.jpg",
    )
    save(
        skyline(9, "#173a55", "#f0a36b", "#141a2c", ["#ffdca0", "#ffc070"]),
        "Pictures/City/from the roof.jpg",
    )
    save(
        skyline(15, "#1d1436", "#3f6fa6", "#080914", ["#bfe3ff", "#ffe2ad", "#ff9fb2"]),
        "Pictures/City/blue hour.jpg",
    )
    save(
        poster(0, "#f3e9d8", ["#d8432f", "#f2a93b", "#1f4e5f"]),
        "Pictures/Posters/sunrise.png",
    )
    save(
        poster(1, "#f4efe6", ["#1d3557", "#e63946", "#f1a208", "#2a9d8f"]),
        "Pictures/Posters/shapes.png",
    )
    save(
        poster(2, "#16202b", ["#ff7a59", "#ffd166", "#06a77d", "#e8eef2"]),
        "Pictures/Posters/tides.png",
    )
    save(scene(**dict(ICELAND[2][1], w=1024, h=512)), "Projects/aurora/assets/sky.png")
    save(
        scene(
            seed=64,
            top="#122a45",
            mid="#4d7f96",
            horizon="#ffcf9e",
            far="#7a8f9c",
            near="#0b1a24",
            sun=(0.6, 0.45, 0.03, "#fff1d0", 0.16),
            lake=True,
            trees=True,
            start=0.5,
        ),
        "Pictures/Lake at dusk.jpg",
    )
    save(
        scene(
            seed=90,
            top="#050a1a",
            mid="#0d2036",
            horizon="#1d4a5c",
            far="#163c4a",
            near="#03080d",
            stars=900,
            aurora=[("#5cf2b0", 0.4, 0.8), ("#7a6bff", 0.26, 0.35)],
            lake=True,
            start=0.55,
        ),
        "Pictures/Northern lights.jpg",
    )
    save(
        scene(
            seed=36,
            top="#4f86b5",
            mid="#a9d0e4",
            horizon="#f6f7f3",
            far="#b9d3dd",
            near="#24485a",
            cloud="#ffffff",
            start=0.48,
            trees=True,
        ),
        "Pictures/First snow.jpg",
    )
    save(
        scene(
            seed=81,
            top="#3a1c4d",
            mid="#c04a5b",
            horizon="#ffb37d",
            far="#a34a5c",
            near="#1d0d1c",
            sun=(0.35, 0.42, 0.04, "#ffe0b0", 0.17),
            start=0.5,
        ),
        "Pictures/Red evening.jpg",
    )
    save(
        scene(
            seed=28,
            top="#7f98a8",
            mid="#c3cfd3",
            horizon="#efe9dc",
            far="#b9c0bd",
            near="#2f3d3a",
            cloud="#f2f2ef",
            trees=True,
            start=0.4,
        ),
        "Pictures/Morning fog.jpg",
    )
