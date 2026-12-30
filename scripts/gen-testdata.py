#!/usr/bin/env python3
"""Generate a synthetic tree for Filespace performance/behavior testing (design doc §9).

usage: gen-testdata.py DEST [--flat N] [--deep N]
Creates DEST/flat (N files in one folder), DEST/deep (nested tree with duplicate names),
DEST/mixed (text, images, unicode names, hidden files, symlinks incl. a cycle, unreadable dir).
Never touches anything outside DEST.
"""
import argparse, os, random, struct, zlib

def png(path, w, h, rgb):
    raw = b"".join(b"\x00" + bytes(rgb) * w for _ in range(h))
    def chunk(t, d):
        return struct.pack(">I", len(d)) + t + d + struct.pack(">I", zlib.crc32(t + d) & 0xffffffff)
    data = b"\x89PNG\r\n\x1a\n" + chunk(b"IHDR", struct.pack(">IIBBBBB", w, h, 8, 2, 0, 0, 0)) \
        + chunk(b"IDAT", zlib.compress(raw)) + chunk(b"IEND", b"")
    open(path, "wb").write(data)

def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("dest")
    ap.add_argument("--flat", type=int, default=100_000)
    ap.add_argument("--deep", type=int, default=20_000)
    a = ap.parse_args()
    random.seed(1)
    flat = os.path.join(a.dest, "flat"); os.makedirs(flat, exist_ok=True)
    exts = ["txt", "rs", "png", "md", "json", "log", ""]
    for i in range(a.flat):
        e = random.choice(exts)
        open(os.path.join(flat, f"file{i}" + (f".{e}" if e else "")), "w").close()
    deep = os.path.join(a.dest, "deep")
    n = 0
    while n < a.deep:
        d = os.path.join(deep, *[f"level{j}" for j in range(random.randint(1, 12))], f"branch{random.randint(0, 30)}")
        os.makedirs(d, exist_ok=True)
        for k in range(10):
            open(os.path.join(d, f"README{'' if k == 0 else k}.md"), "w").write("x" * random.randint(0, 5000))
            n += 1
    mixed = os.path.join(a.dest, "mixed"); os.makedirs(mixed, exist_ok=True)
    for i, c in enumerate([(200, 40, 40), (40, 160, 90), (30, 90, 200)]):
        png(os.path.join(mixed, f"image{i}.png"), 640 + i * 100, 400, c)
    open(os.path.join(mixed, "notes.txt"), "w").write("\n".join(f"line {i}" for i in range(5000)))
    open(os.path.join(mixed, "mac.txt"), "wb").write(b"old\rmac\rline endings\r")
    open(os.path.join(mixed, "Ünïcödé 日本語 файл.txt"), "w").write("unicode")
    open(os.path.join(mixed, ".hidden"), "w").write("hidden")
    open(os.path.join(mixed, "binary.bin"), "wb").write(bytes(range(256)) * 64)
    for name, target in [("link-to-notes", "notes.txt"), ("dangling", "missing"), ("loop", ".")]:
        p = os.path.join(mixed, name)
        if not os.path.lexists(p):
            os.symlink(target, p)
    locked = os.path.join(mixed, "no-access"); os.makedirs(locked, exist_ok=True); os.chmod(locked, 0)
    print(f"generated in {a.dest}")

if __name__ == "__main__":
    main()
