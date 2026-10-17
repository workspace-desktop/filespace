# Synthetic landscape "photos" for demo screenshots (pure Python + ImageMagick).
import random, subprocess, sys, os
W, H = 1600, 1067
out = sys.argv[1]
os.makedirs(out, exist_ok=True)
palettes = [
  ("#f6c28b", "#e98a6a", ["#7b5a7a", "#4f3f63", "#2e2a45", "#1b1a2e"], "#fff1d6"),
  ("#9fd3e6", "#e8f3f5", ["#8fa9b8", "#647f91", "#3e5568", "#22323f"], "#ffffff"),
  ("#0d1b2a", "#1b4d3e", ["#16302b", "#10231f", "#0b1815", "#060d0b"], "#b8f5d0"),
  ("#ffd29d", "#ff9e6d", ["#c0654f", "#8a4040", "#552b37", "#2c1a26"], "#fff4e0"),
  ("#c9d6df", "#f0e6d8", ["#a8b5bd", "#7e8f99", "#55666f", "#2f3b42"], "#fffaf0"),
  ("#24304f", "#d9a1a0", ["#5d5a7a", "#3f3d5c", "#282842", "#15152a"], "#ffe9d9"),
  ("#a3c9e2", "#fdf3e1", ["#6e8f6a", "#4f6e50", "#34503a", "#1c3122"], "#ffffff"),
  ("#2b1d3a", "#e9706a", ["#6b3d5c", "#4a2a47", "#2e1b31", "#170e1b"], "#ffd3b0"),
]
def ridge(seed, base, rough):
    rnd = random.Random(seed); n = 129; pts = [0.0]*n
    pts[0], pts[-1] = rnd.uniform(-1,1), rnd.uniform(-1,1); step, amp = n-1, 1.0
    while step > 1:
        h = step//2
        for i in range(h, n, step):
            pts[i] = (pts[i-h]+pts[i+h])/2 + rnd.uniform(-amp, amp)
        step, amp = h, amp*rough
    return [(int(i*W/(n-1)), int(base - p*H*0.12)) for i, p in enumerate(pts)]
for k, (top, bottom, layers, sun) in enumerate(palettes):
    f = f"{out}/DSC_0{41+k}.jpg"
    draw = []
    sx, sy = random.Random(k).randint(300, 1300), random.Random(k+9).randint(250, 480)
    draw += ["-fill", sun + "cc", "-draw", f"circle {sx},{sy} {sx+46},{sy}"]
    for li, col in enumerate(layers):
        base = H*(0.50 + li*0.11)
        pts = ridge(k*31+li, base, 0.55 - li*0.04)
        poly = " ".join(f"{x},{y}" for x, y in pts) + f" {W},{H} 0,{H}"
        draw += ["-fill", col, "-draw", f"polygon {poly}"]
        if li < len(layers)-1:
            draw += ["(", "-size", f"{W}x{H}", f"gradient:{bottom}00-{bottom}22", ")", "-composite"]
    cmd = ["magick", "-size", f"{W}x{H}", f"gradient:{top}-{bottom}"] + draw + ["-blur", "0x1.2", "-attenuate", "0.35", "+noise", "Gaussian", "-quality", "88", f]
    subprocess.run(cmd, check=True)
print("ok")
