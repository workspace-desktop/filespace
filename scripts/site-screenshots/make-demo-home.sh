#!/bin/sh
# Builds a synthetic, non-personal demo home for screenshots.
set -e
HERE="$(cd "$(dirname "$0")" && pwd)"
REPO="$(cd "$HERE/../.." && pwd)"
H=/tmp/filespace-demo/home/demo
rm -rf /tmp/filespace-demo; mkdir -p "$H"
cd "$H"
mkdir -p Projects/website Projects/dotfiles Documents/Invoices Documents Downloads Music Pictures/Iceland Pictures/Studio Projects/aurora/src Projects/aurora/assets Templates Videos Desktop .config
# Photos: flat synthetic landscapes
python3 -I "$HERE/landscapes.py" "$H/Pictures/Iceland"
for n in 1 2 3 4; do magick -size 1200x1200 -seed $((n*13)) plasma:'#f4a261'-'#2a9d8f' -blur 0x30 -swirl $((n*60)) -quality 88 "Pictures/Studio/render-0$n.png"; done
# Audio: synthetic tones with rhythm for waveform/spectrogram
ffmpeg -loglevel error -y -f lavfi -i "sine=frequency=220:duration=30,volume='0.6+0.4*sin(2*PI*t*0.5)':eval=frame" -f lavfi -i "sine=frequency=330:duration=30" -f lavfi -i "anoisesrc=d=30:c=pink:a=0.05" -filter_complex "[0][1][2]amix=inputs=3,apulsator=hz=2" -b:a 192k "Music/Field Recording 01.mp3"
ffmpeg -loglevel error -y -f lavfi -i "sine=frequency=440:duration=20,volume='abs(sin(2*PI*t*1.5))':eval=frame" -b:a 192k "Music/Synth Sketch.mp3"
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
with open("/tmp/filespace-demo/home/demo/Projects/aurora/assets/torus.obj","w") as o:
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
mkdir -p /tmp/filespace-demo/cfg/filespace
python3 -I - "$V" <<'PY'
import json, sys
H = "/home/demo"
bm = [f"{H}/Projects/aurora", f"{H}/Projects/website", f"{H}/Projects/dotfiles", f"{H}/Pictures/Iceland", f"{H}/Pictures/Studio", f"{H}/Documents/Invoices"]
json.dump({"schema_version": int(sys.argv[1]), "bookmarks": [{"path": p, "label": None} for p in bm]}, open("/tmp/filespace-demo/cfg/filespace/userdata.json", "w"), indent=1)
PY
echo done; du -sh /tmp/filespace-demo
