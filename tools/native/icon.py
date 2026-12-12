#!/usr/bin/env python3
"""Draw the dbunk app icon and regenerate the icon and favicon files from it.

The icon is a side-lit database drum, shaded with a 4x4 Bayer dither, in dark
ink on a phosphor green macOS tile. Requires macOS (sips, iconutil) and cwebp.
"""
import math
from pathlib import Path
import shutil
import struct
import subprocess
import sys
import tempfile
import zlib

ROOT = Path(__file__).resolve().parents[2]
ICNS = ROOT / "backend/icons/icon.icns"
PNG = ROOT / "backend/icons/icon.png"
FAVICON_PNG = ROOT / "marketing/images/favicon.png"
FAVICON_WEBP = ROOT / "marketing/images/favicon.webp"

SIZE = 1024  # master canvas
GRID = 64  # dither cells across the tile
CELL = 13  # pixels per cell, so the tile is 832px with 96px margins
GREEN = (0xB4, 0xFF, 0x39)
INK = (0x0A, 0x0D, 0x08)
BAYER4 = [[0, 8, 2, 10], [12, 4, 14, 6], [3, 11, 1, 9], [15, 7, 13, 5]]


def tone(u, v):
    """Ink density 0..1 at a point in the unit tile; 0 is bare tile."""
    rx, ry, top, bottom, tiers, gap = 0.30, 0.085, 0.27, 0.73, 3, 0.034
    s = (u - 0.5) / rx
    if abs(s) >= 1:
        return 0.0
    curve = ry * math.sqrt(1 - s * s)
    height = (bottom - top - (tiers - 1) * gap) / tiers
    for tier in range(tiers):
        start = top + tier * (height + gap)
        if start - curve <= v <= start + height + curve:
            if v <= start + curve:
                # Top cap is solid; the sliver of each lower cap is the seam.
                return 1.0 if tier == 0 else 0.0
            return max(0.0, min(1.0, 0.95 - 0.75 * (s + 1) / 2))
    return 0.0


def cells():
    rows = []
    for y in range(GRID):
        row = []
        for x in range(GRID):
            value = tone((x + 0.5) / GRID, (y + 0.5) / GRID)
            row.append(value > 0 and value >= (BAYER4[y % 4][x % 4] + 0.5) / 16)
        rows.append(row)
    return rows


def master():
    """The 1024px RGBA icon as PNG bytes."""
    grid = cells()
    tile = GRID * CELL
    offset = (SIZE - tile) // 2
    radius = tile / 2
    rows = []
    for py in range(SIZE):
        row = bytearray([0])
        dy = abs(py + 0.5 - SIZE / 2) / radius
        gy = (py - offset) // CELL
        for px in range(SIZE):
            dx = abs(px + 0.5 - SIZE / 2) / radius
            # Superellipse tile with a one pixel antialiased edge.
            alpha = max(0.0, min(1.0, (1 - dx**5 - dy**5) * radius / 5 + 0.5))
            if alpha <= 0:
                row += b"\0\0\0\0"
                continue
            gx = (px - offset) // CELL
            inked = 0 <= gx < GRID and 0 <= gy < GRID and grid[gy][gx]
            row += bytes(INK if inked else GREEN) + bytes([round(alpha * 255)])
        rows.append(bytes(row))

    def chunk(kind, data):
        return struct.pack(">I", len(data)) + kind + data + struct.pack(">I", zlib.crc32(kind + data))

    header = struct.pack(">IIBBBBB", SIZE, SIZE, 8, 6, 0, 0, 0)
    return b"\x89PNG\r\n\x1a\n" + chunk(b"IHDR", header) + chunk(b"IDAT", zlib.compress(b"".join(rows), 9)) + chunk(b"IEND", b"")


def resize(source, pixels, destination):
    subprocess.run(
        ["/usr/bin/sips", "-z", str(pixels), str(pixels), str(source), "--out", str(destination)],
        check=True,
        stdout=subprocess.DEVNULL,
    )


def main():
    cwebp = shutil.which("cwebp")
    if sys.platform != "darwin" or cwebp is None:
        raise SystemExit("icon.py needs macOS (sips, iconutil) and cwebp on PATH")
    with tempfile.TemporaryDirectory() as scratch:
        source = Path(scratch) / "master.png"
        source.write_bytes(master())
        iconset = Path(scratch) / "dbunk.iconset"
        iconset.mkdir()
        for points in (16, 32, 128, 256, 512):
            resize(source, points, iconset / f"icon_{points}x{points}.png")
            resize(source, points * 2, iconset / f"icon_{points}x{points}@2x.png")
        subprocess.run(["/usr/bin/iconutil", "-c", "icns", str(iconset), "-o", str(ICNS)], check=True)
        shutil.copyfile(iconset / "icon_512x512.png", PNG)
        resize(source, 64, FAVICON_PNG)
        subprocess.run([cwebp, "-quiet", "-lossless", str(FAVICON_PNG), "-o", str(FAVICON_WEBP)], check=True)
    for path in (ICNS, PNG, FAVICON_PNG, FAVICON_WEBP):
        print(path.relative_to(ROOT))


if __name__ == "__main__":
    main()
