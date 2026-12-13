#!/usr/bin/env python3
"""Rebuild every raster form of the GlitcherZ app icon from the 1024px master.

Source of truth is `glitcherz-icon.svg` (vector) and `glitcherz-icon-1024.png`
(its rasterisation). Everything else here is generated — edit the SVG, re-export
the 1024 master, then run this script from any directory:

    python build_icons.py

Outputs
  png/glitcherz-<size>.png   Linux hicolor / docs / web
  glitcherz.ico              Windows (16-256)
  glitcherz.icns             macOS (16-1024)
  window-icon-64.rgba        raw straight-alpha RGBA for eframe's IconData
"""

import os
import struct

from PIL import Image

HERE = os.path.dirname(os.path.abspath(__file__))
MASTER = os.path.join(HERE, "glitcherz-icon-1024.png")
# Rasterisation of `glitcherz-icon-small.svg` (the 24-grid redraw). Used for the
# sizes where the full-detail art turns to mush: 16/24/32.
SMALL = os.path.join(HERE, "glitcherz-icon-small-768.png")
PNG_SIZES = (16, 24, 32, 48, 64, 128, 256, 512)
ICO_SIZES = (16, 24, 32, 48, 64, 128, 256)
ICNS_TYPES = ("icp4", "icp5", "icp6", "ic07", "ic08", "ic09", "ic10")
ICNS_SIZES = (16, 32, 64, 128, 256, 512, 1024)
SMALL_MAX = 32
WINDOW_ICON = 64


def main() -> None:
    master = Image.open(MASTER).convert("RGBA")
    if master.size != (1024, 1024):
        raise SystemExit(f"master must be 1024x1024, got {master.size}")
    small = Image.open(SMALL).convert("RGBA") if os.path.exists(SMALL) else None

    def frame(size: int) -> Image.Image:
        if small is not None and size <= SMALL_MAX:
            return small.resize((size, size), Image.LANCZOS)
        return master if size == 1024 else master.resize((size, size), Image.LANCZOS)

    os.makedirs(os.path.join(HERE, "png"), exist_ok=True)
    frames = {}
    for size in sorted(set(PNG_SIZES) | set(ICO_SIZES) | set(ICNS_SIZES)):
        img = frame(size)
        frames[size] = img
        if size in PNG_SIZES:
            img.save(os.path.join(HERE, "png", f"glitcherz-{size}.png"))

    frames[256].save(os.path.join(HERE, "glitcherz.ico"),
                     format="ICO", sizes=[(s, s) for s in ICO_SIZES])

    # .icns container: magic + total length, then (type, length, PNG payload).
    entries = b""
    for kind, size in zip(ICNS_TYPES, (16, 32, 64, 128, 256, 512, 1024)):
        buf = os.path.join(HERE, "png", f".icns-{size}.png")
        frames[size].save(buf, format="PNG")
        with open(buf, "rb") as fh:
            data = fh.read()
        os.remove(buf)
        entries += kind.encode("ascii") + struct.pack(">I", len(data) + 8) + data
    with open(os.path.join(HERE, "glitcherz.icns"), "wb") as fh:
        fh.write(b"icns" + struct.pack(">I", len(entries) + 8) + entries)

    raw = frames[WINDOW_ICON].tobytes()
    with open(os.path.join(HERE, "window-icon-64.rgba"), "wb") as fh:
        fh.write(raw)
    assert len(raw) == WINDOW_ICON * WINDOW_ICON * 4

    print(f"ico {os.path.getsize(os.path.join(HERE, 'glitcherz.ico'))} B, "
          f"icns {os.path.getsize(os.path.join(HERE, 'glitcherz.icns'))} B, "
          f"rgba {len(raw)} B")


if __name__ == "__main__":
    main()
