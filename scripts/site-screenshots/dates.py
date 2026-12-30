"""Gives everything in the demo home a date that fits. usage: dates.py HOME"""

import datetime, os, random, sys

root = sys.argv[1]
r = random.Random(4)
day = lambda s: datetime.datetime.strptime(s, "%Y-%m-%d %H:%M").timestamp()
start = {
    "Pictures/Iceland": "2026-10-09 17:12",
    "Pictures/Studio": "2026-11-21 14:05",
    "Pictures/City": "2026-11-02 19:40",
    "Pictures/Posters": "2026-12-06 11:20",
    "Music": "2026-12-12 21:30",
    "Documents": "2026-12-01 09:15",
    "Downloads": "2026-12-15 16:48",
    "Projects/aurora": "2026-12-18 22:10",
    "Projects/website": "2026-11-28 13:33",
    "Projects/dotfiles": "2026-08-14 10:02",
    "Videos": "2026-10-12 08:30",
    "Templates": "2026-05-03 12:00",
    "Desktop": "2026-12-17 18:25",
}
for base, date in start.items():
    t = day(date)
    for d, dirs, files in os.walk(os.path.join(root, base), topdown=False):
        for f in sorted(files):
            t += r.randint(40, 5400)
            os.utime(os.path.join(d, f), (t, t))
        os.utime(d, (t, t))
for f, date in {
    "First snow.jpg": "2026-11-16 08:41",
    "Lake at dusk.jpg": "2026-09-27 19:22",
    "Morning fog.jpg": "2026-10-31 07:58",
    "Northern lights.jpg": "2026-10-11 23:47",
    "Red evening.jpg": "2026-08-30 20:36",
}.items():
    os.utime(os.path.join(root, "Pictures", f), (day(date),) * 2)
for d in ["Pictures", "Projects"]:
    t = max(
        os.stat(os.path.join(root, d, x)).st_mtime
        for x in os.listdir(os.path.join(root, d))
    )
    os.utime(os.path.join(root, d), (t, t))
