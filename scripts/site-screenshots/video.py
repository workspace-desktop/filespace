"""A film of drifting northern lights with music. usage: video.py HOME SONG.mod"""

import os, subprocess, sys, tempfile
from concurrent.futures import ProcessPoolExecutor
from pictures import scene

W, H, FPS, HALF = 960, 540, 15, 90


def frame(i):
    lights = [("#35f0a0", 0.43, 0.75), ("#4be3c1", 0.30, 0.4)]
    return scene(
        23,
        "#040b16",
        "#0a2430",
        "#14504f",
        "#10393f",
        "#02070b",
        w=W,
        h=H,
        stars=300,
        aurora=lights,
        trees=True,
        start=0.56,
        t=i / HALF * 0.7,
    ).tobytes()


if __name__ == "__main__":
    home, song = sys.argv[1:]
    os.makedirs(home + "/Videos", exist_ok=True)
    with ProcessPoolExecutor(8) as pool:
        there = list(pool.map(frame, range(HALF)))
    with tempfile.TemporaryDirectory() as d:
        subprocess.run(["cp", song, d + "/song.mod"], check=True)
        subprocess.run(
            [
                "openmpt123",
                "--quiet",
                "--batch",
                "--render",
                "--output-type",
                "wav",
                d + "/song.mod",
            ],
            check=True,
            stdout=subprocess.DEVNULL,
        )
        seconds = 2 * HALF / FPS
        command = [
            "ffmpeg",
            "-loglevel",
            "error",
            "-y",
            "-f",
            "rawvideo",
            "-pix_fmt",
            "rgb24",
            "-s",
            f"{W}x{H}",
            "-r",
            str(FPS),
            "-i",
            "-",
            "-ss",
            "10.5",
            "-t",
            str(seconds),
            "-i",
            d + "/song.mod.wav",
            "-vf",
            "scale=1920:1080:flags=lanczos",
            "-c:v",
            "libx264",
            "-pix_fmt",
            "yuv420p",
            "-crf",
            "22",
            "-af",
            f"afade=t=in:d=1.2,afade=t=out:st={seconds - 2.5}:d=2.5",
            "-c:a",
            "aac",
            "-b:a",
            "160k",
            "-shortest",
            home + "/Videos/Aurora timelapse.mp4",
        ]
        film = subprocess.Popen(command, stdin=subprocess.PIPE)
        for picture in there + there[::-1]:
            film.stdin.write(picture)
        film.stdin.close()
        sys.exit(film.wait())
