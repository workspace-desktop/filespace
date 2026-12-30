"""A tracker module, written note by note. usage: module.py OUT.mod"""

import sys
import numpy as np

RATE = 8287  # samples per second at C-2
NOTES = ["C-", "C#", "D-", "D#", "E-", "F-", "F#", "G-", "G#", "A-", "A#", "B-"]


def period(note):
    """The Amiga period of a note such as "A-2"."""
    step = NOTES.index(note[:2]) + 12 * (int(note[2]) - 2)
    return round(428 / 2 ** (step / 12))


def loop(shape, n=64):
    return shape(np.arange(n) / n), True


def hit(shape, seconds):
    return shape(np.arange(int(RATE * seconds)) / RATE), False


noise = np.random.default_rng(5).uniform(-1, 1, RATE)
SAMPLES = [
    (
        "bass",
        60,
        loop(lambda t: 0.7 * np.sin(2 * np.pi * t) + 0.4 * np.sin(4 * np.pi * t + 1)),
    ),
    (
        "glass",
        38,
        loop(lambda t: np.sin(2 * np.pi * t) * 0.6 + 0.35 * np.sin(6 * np.pi * t)),
    ),
    ("lead", 44, loop(lambda t: np.interp(t, [0, 0.2, 0.7, 1], [0, 1, -0.6, 0]))),
    (
        "kick",
        64,
        hit(
            lambda t: (
                np.sin(2 * np.pi * (45 * t - 9 * np.exp(-t * 30))) * np.exp(-t * 14)
            ),
            0.3,
        ),
    ),
    ("hat", 26, hit(lambda t: noise[: len(t)] * np.exp(-t * 60), 0.08)),
    (
        "snare",
        48,
        hit(
            lambda t: (
                (0.7 * noise[: len(t)] + 0.5 * np.sin(2 * np.pi * 190 * t))
                * np.exp(-t * 24)
            ),
            0.2,
        ),
    ),
]
MESSAGE = [
    "",
    "northern lights",
    "over a sleeping town",
    "",
    "made for the pictures",
    "on our website",
]

CHORDS = [
    ("A-1", ["A-2", "C-3", "E-3"]),
    ("F-1", ["F-2", "A-2", "C-3"]),
    ("C-2", ["G-2", "C-3", "E-3"]),
    ("G-1", ["G-2", "B-2", "D-3"]),
]
MELODY = {
    0: "E-3",
    6: "D-3",
    8: "C-3",
    14: "A-2",
    16: "A-2",
    22: "C-3",
    24: "F-3",
    28: "E-3",
    32: "G-3",
    38: "E-3",
    40: "C-3",
    46: "D-3",
    48: "D-3",
    52: "B-2",
    56: "G-2",
    60: "B-2",
}


def pattern(lead, drums):
    """64 rows of four channels: (note, sample, effect, parameter)."""
    rows = [[None] * 4 for _ in range(64)]
    for row in range(64):
        root, chord = CHORDS[row // 16]
        if row % 16 in (0, 3, 6, 10, 12):
            rows[row][0] = (root, 1, 0xC, 0x30 if row % 16 else 0x40)
        elif row % 16 == 14:
            rows[row][0] = (None, 0, 0xA, 0x04)
        if row % 2 == 0:
            rows[row][1] = (chord[row // 2 % 3], 2, 0xC, 0x26 - 6 * (row // 2 % 3))
        if lead and row in MELODY:
            rows[row][2] = (MELODY[row], 3, 0x4, 0x42)
        elif lead and row - 2 in MELODY:
            rows[row][2] = (None, 0, 0xA, 0x02)
        if drums:
            rows[row][3] = {
                0: ("C-2", 4, 0, 0),
                4: ("C-2", 6, 0, 0),
                6: ("C-3", 5, 0xC, 0x12),
            }.get(row % 8) or (("C-3", 5, 0, 0) if row % 2 == 0 else None)
    return rows


def module(title, patterns, order):
    data = bytearray(title.encode().ljust(20, b"\0"))
    waves = []
    for i in range(31):
        name, volume, (wave, looped) = (
            SAMPLES[i]
            if i < len(SAMPLES)
            else (
                MESSAGE[i - 6] if i - 6 < len(MESSAGE) else "",
                0,
                (np.zeros(0), False),
            )
        )
        wave = (np.clip(wave, -1, 1) * 120).astype(np.int8)
        wave = wave[: len(wave) // 2 * 2]
        waves.append(wave.tobytes())
        words = len(wave) // 2
        data += (
            name.encode().ljust(22, b"\0")
            + words.to_bytes(2, "big")
            + bytes([0, volume])
        )
        data += (0).to_bytes(2, "big") + (words if looped else 1).to_bytes(2, "big")
    data += bytes([len(order), 127]) + bytes(order).ljust(128, b"\0") + b"M.K."
    for rows in patterns:
        for row in rows:
            for cell in row:
                note, sample, effect, parameter = cell or (None, 0, 0, 0)
                pitch = period(note) if note else 0
                data += bytes(
                    [
                        (sample & 0xF0) | pitch >> 8,
                        pitch & 0xFF,
                        (sample & 0xF) << 4 | effect,
                        parameter,
                    ]
                )
    return bytes(data) + b"".join(waves)


if __name__ == "__main__":
    patterns = [
        pattern(False, False),
        pattern(True, False),
        pattern(True, True),
        pattern(False, True),
    ]
    open(sys.argv[1], "wb").write(
        module("Polar Night", patterns, [0, 1, 2, 2, 3, 2, 1, 0])
    )
