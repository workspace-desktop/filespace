#!/bin/sh
# Builds a synthetic, non-personal demo home for screenshots.
set -e
HERE="$(cd "$(dirname "$0")" && pwd)"
REPO="$(cd "$HERE/../.." && pwd)"
H=/tmp/cockpit-demo/home/demo
rm -rf /tmp/cockpit-demo; mkdir -p "$H"
cd "$H"
mkdir -p Projects/website Projects/dotfiles Documents/Invoices Documents Downloads Music Pictures/Iceland Pictures/Studio Projects/aurora/src Projects/aurora/assets Templates Videos Desktop .config
# Photos: flat synthetic landscapes
python3 -I "$HERE/landscapes.py" "$H/Pictures/Iceland"
for n in 1 2 3 4; do magick -size 1200x1200 -seed $((n*13)) plasma:'#f4a261'-'#2a9d8f' -blur 0x30 -swirl $((n*60)) -quality 88 "Pictures/Studio/render-0$n.png"; done
# Audio: synthetic tones with rhythm for waveform/spectrogram
ffmpeg -loglevel error -y -f lavfi -i "sine=frequency=220:duration=30,volume='0.6+0.4*sin(2*PI*t*0.5)':eval=frame" -f lavfi -i "sine=frequency=330:duration=30" -f lavfi -i "anoisesrc=d=30:c=pink:a=0.05" -filter_complex "[0][1][2]amix=inputs=3,apulsator=hz=2" -b:a 192k "Music/Field Recording 01.mp3"
ffmpeg -loglevel error -y -f lavfi -i "sine=frequency=440:duration=20,volume='abs(sin(2*PI*t*1.5))':eval=frame" -b:a 192k "Music/Synth Sketch.mp3"
# Tracker module: synthetic 4-channel ProTracker MOD for pattern-view screenshots
python3 -I - <<'PY'
import math, struct
buf = bytearray(1084 + 64 * 4 * 4 + 256)
buf[0:12] = b"Aurora Intro"
# 31 sample headers: give sample 1 a 256-byte saw/sine wave and descriptive names
names = ["Lead Saw", "Warm Bass", "Arp Bell", "Soft Kick", "Crisp Hat", "Pad Chord"]
for i, name in enumerate(names):
    off = 20 + i * 30
    b = name.encode("ascii")[:22]
    buf[off:off+len(b)] = b
    if i == 0:
        struct.pack_into(">H", buf, off + 22, 128)  # length in words (256 bytes)
        buf[off + 25] = 64  # volume
        struct.pack_into(">H", buf, off + 26, 0)    # loop start
        struct.pack_into(">H", buf, off + 28, 128)  # loop length
buf[950] = 4  # song length (4 orders)
buf[951] = 127
buf[952:956] = bytes([0, 0, 0, 0])
buf[1080:1084] = b"M.K."
# Pattern 0: musical arpeggio notes across 4 channels
periods = [428, 381, 320, 285, 214, 254, 320, 381]  # C-2..C-3 Amiga periods
for row in range(64):
    for ch in range(4):
        if (row + ch * 2) % 4 == 0:
            per = periods[(row // 2 + ch) % len(periods)]
            inst = 1 if ch == 0 else ((ch % 3) + 1)
            eff = 0xC if row % 8 == 0 else 0x0
            param = 0x38 if eff == 0xC else 0x00
            o = 1084 + (row * 4 + ch) * 4
            buf[o] = (inst & 0xF0) | ((per >> 8) & 0x0F)
            buf[o + 1] = per & 0xFF
            buf[o + 2] = ((inst & 0x0F) << 4) | (eff & 0x0F)
            buf[o + 3] = param
# Sample 1 PCM data (signed 8-bit sine)
pcm_off = 1084 + 64 * 4 * 4
for i in range(256):
    v = int(96 * math.sin(2 * math.pi * i / 32.0))
    buf[pcm_off + i] = v & 0xFF
open("/tmp/cockpit-demo/home/demo/Music/Aurora Intro.mod", "wb").write(buf)
PY
# Video: synthetic test pattern
ffmpeg -loglevel error -y -f lavfi -i "mandelbrot=size=1280x720:rate=30" -t 6 -pix_fmt yuv420p "Videos/mandelbrot.mp4"
# 3D mesh: torus OBJ
python3 -I - <<'PY'
import math
R, r, N, M = 1.0, 0.38, 48, 24
v, f = [], []
for i in range(N):
    for j in range(M):
        u, w = 2*math.pi*i/N, 2*math.pi*j/M
        v.append(((R+r*math.cos(w))*math.cos(u), (R+r*math.cos(w))*math.sin(u), r*math.sin(w)))
for i in range(N):
    for j in range(M):
        a=i*M+j; b=((i+1)%N)*M+j; c=((i+1)%N)*M+(j+1)%M; d=i*M+(j+1)%M
        f.append((a+1,b+1,c+1)); f.append((a+1,c+1,d+1))
with open("/tmp/cockpit-demo/home/demo/Projects/aurora/assets/torus.obj","w") as o:
    o.write("# synthetic torus\n")
    o.writelines(f"v {x:.5f} {y:.5f} {z:.5f}\n" for x,y,z in v)
    o.writelines(f"f {a} {b} {c}\n" for a,b,c in f)
PY
# Code and docs
cat > Projects/aurora/src/main.rs <<'RS'
use std::time::Instant;

/// Render one frame of the aurora field.
fn main() {
    let start = Instant::now();
    let field = aurora::Field::new(1920, 1080);
    for frame in 0..240 {
        field.step(frame as f32 / 60.0);
    }
    println!("rendered 240 frames in {:?}", start.elapsed());
}
RS
printf '[package]\nname = "aurora"\nversion = "0.3.0"\nedition = "2024"\n' > Projects/aurora/Cargo.toml
printf '# Aurora\n\nA tiny procedural sky renderer.\n\n- 240 frames per run\n- 1920x1080 output\n' > Projects/aurora/README.md
cp "Pictures/Studio/render-01.png" Projects/aurora/assets/sky.png
printf 'Meeting notes\n\n- Pick the cover photo\n- Export the album\n- Send the invoice\n' > Documents/notes.txt
printf 'Quarter,Revenue,Costs\nQ1,1200,800\nQ2,1500,900\nQ3,1700,950\n' > Documents/budget.csv
magick -size 1240x1754 xc:white -fill '#222' -pointsize 64 -annotate +120+260 'Trip Itinerary' -pointsize 30 -annotate +120+360 'Day 1  Reykjavik\nDay 2  Golden Circle\nDay 3  Vik' Documents/itinerary.pdf
(cd Downloads && tar czf photos-backup.tar.gz -C ../Pictures Iceland)
fc=$(fc-match -f '%{file}' 'DejaVu Sans'); [ -f "$fc" ] && cp "$fc" Downloads/
printf 'demo\n' > Desktop/todo.txt
touch -d '2 hours ago' Pictures/Iceland/*; touch -d '3 days ago' Documents/*
# Bookmarks push the sidebar's Drives section (real mounts) below the fold.
V=$(grep -oE 'const SCHEMA_VERSION: u32 = [0-9]+' "$REPO/src/config.rs" | grep -oE '[0-9]+$')
mkdir -p /tmp/cockpit-demo/cfg/cockpit
python3 -I - "$V" <<'PY'
import json, sys
H = "/home/demo"
bm = [f"{H}/Projects/aurora", f"{H}/Projects/website", f"{H}/Projects/dotfiles", f"{H}/Pictures/Iceland", f"{H}/Pictures/Studio", f"{H}/Documents/Invoices"]
json.dump({"schema_version": int(sys.argv[1]), "bookmarks": [{"path": p, "label": None} for p in bm]}, open("/tmp/cockpit-demo/cfg/cockpit/userdata.json", "w"), indent=1)
PY
echo done; du -sh /tmp/cockpit-demo
