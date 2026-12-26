"""Draw the wallpapers beside this file: three sets, each for a light and a dark desktop.

    python3 make.py [folder]

It needs numpy. The pictures are the same each time.
"""

import struct
import sys
import zlib
from pathlib import Path

import numpy as np

WIDTH, HEIGHT = 3840, 2160
# A length of 1 is the height of the picture.
X, Y = np.meshgrid(np.linspace(0, WIDTH / HEIGHT, WIDTH), np.linspace(0, 1, HEIGHT))


def inside(distance):
    """How much of a pixel is inside an edge that is `distance` away."""
    return np.clip(0.5 - distance * HEIGHT / 1.2, 0, 1)


def waves(dark):
    """Broad sheets that lie over one another, each with a soft shadow at its edge."""
    grey = np.full_like(X, 0.075 if dark else 0.97)
    for i in range(6):
        edge = 0.16 + 0.15 * i + 0.10 * np.sin(1.9 * X + 0.75 * i + 0.4)
        below = Y - edge - 0.045 * np.sin(3.7 * X - 1.1 * i)
        shadow = np.exp(np.minimum(below, 0) / 0.055) * (below < 0)
        grey *= 1 - shadow * (0.55 if dark else 0.11)
        depth = np.maximum(below, 0)
        sheet = 0.085 + 0.028 * i if dark else 0.955 - 0.035 * i
        sheet = sheet + (0.05 if dark else 0.03) * np.exp(-depth / 0.10)
        sheet -= (0.02 if dark else 0.03) * np.minimum(depth, 1)
        part = inside(-below)
        grey = grey * (1 - part) + sheet * part
    return grey


# Of each cube: where its middle is, its side, how far it is turned, and how clear it is to see.
CUBES = [
    (1.30, 0.62, 0.36, 0.32, 1.0),
    (1.02, 0.30, 0.27, -0.42, 0.9),
    (1.62, 0.22, 0.24, 0.72, 0.8),
    (0.74, 0.74, 0.21, 0.95, 0.7),
    (1.72, 0.86, 0.22, -0.18, 0.7),
    (0.46, 0.42, 0.12, 0.25, 0.5),
]


def ice_cubes(dark):
    """Ice in a glass from far too near: tilted squares that the light comes through."""
    grey = (0.085 if dark else 0.93) + (0.03 if dark else 0.04) * (1 - Y)
    for x, y, side, turn, clear in CUBES:
        cos, sin = np.cos(turn), np.sin(turn)
        across = (X - x) * cos + (Y - y) * sin
        down = (Y - y) * cos - (X - x) * sin
        corner = side / 6
        out_x, out_y = (np.abs(it) - side / 2 + corner for it in (across, down))
        outside = np.hypot(np.maximum(out_x, 0), np.maximum(out_y, 0)) - corner
        outside += np.minimum(np.maximum(out_x, out_y), 0)
        lit = 0.5 - 0.5 * (across + down) / side
        face = np.clip(lit, 0, 1)
        face = 0.03 + 0.075 * face if dark else 0.05 * face - 0.035
        rim = (0.13 if dark else 0.10) * np.clip(lit + 0.15, 0, 1)
        grey += inside(outside) * clear * face
        grey += inside(np.abs(outside) - 0.0009) * clear * rim
        if not dark:
            grey -= np.exp(-np.maximum(outside, 0) / 0.05) * (outside > 0) * 0.03 * clear
    return grey


def ripples(dark):
    """A drop has fallen into the tea."""
    across, down = X - 1.24, (Y - 0.60) * 1.9
    away = np.maximum(np.hypot(across, down), 1e-4)
    phase = 2 * np.pi * (away / 0.105 - 0.15)
    height = np.exp(-away / 0.55) * np.minimum(away / 0.05, 1)
    light = np.cos(phase) * height * (-0.55 * across - 0.85 * down) / away
    grey = (0.10 if dark else 0.925) - (0.035 if dark else 0.06) * (Y - 0.3)
    grey += (0.085 if dark else 0.06) * light
    return grey + (0.02 if dark else 0.012) * np.sin(phase) * height


def save(path, grey):
    """Write a PNG with one byte a pixel."""

    def chunk(kind, data):
        check = zlib.crc32(kind + data)
        return struct.pack(">I", len(data)) + kind + data + struct.pack(">I", check)

    head = struct.pack(">IIBBBBB", WIDTH, HEIGHT, 8, 0, 0, 0, 0)
    # Each row says first how it is filtered, which is not at all: that is the smallest with noise.
    rows = np.pad(grey, ((0, 0), (1, 0))).tobytes()
    parts = [(b"IHDR", head), (b"IDAT", zlib.compress(rows, 9)), (b"IEND", b"")]
    path.write_bytes(b"\x89PNG\r\n\x1a\n" + b"".join(chunk(*part) for part in parts))


def main():
    folder = Path(sys.argv[1]) if len(sys.argv) > 1 else Path(__file__).parent
    for draw in (waves, ice_cubes, ripples):
        for mode in ("light", "dark"):
            # Which of the two next greys a pixel gets is left to chance, or there would be bands.
            chance = np.random.default_rng(7).random(X.shape)
            grey = np.clip(draw(mode == "dark") * 255 + chance, 0, 255).astype(np.uint8)
            name = f"{draw.__name__.replace('_', '-')}-{mode}.png"
            save(folder / name, grey)


main()
