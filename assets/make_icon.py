#!/usr/bin/env python3
"""Generates the app icon: assets/icon.svg, icon.png (256 px) and icon.ico.

A white C with an orange dot in its centre, the dot of "complot." in the
banner. The PNG is the window icon, compiled into the binary; the ICO is the
file icon of the Windows executable (see build.rs). Needs rsvg-convert
(librsvg). Run it from anywhere:

    python3 assets/make_icon.py
"""

import math
import struct
import subprocess
import tempfile
from pathlib import Path

DIR = Path(__file__).parent
INK, ORANGE = "#f2f2f2", "#f28e2b"
# Sizes in the ICO; Windows picks the nearest for each view.
ICO_SIZES = [16, 24, 32, 48, 64, 128, 256]


def svg():
  """The icon on a 256 px canvas: dark rounded square, C open to the right, dot."""
  cx = cy = 128
  r, gap = 76, math.radians(42)
  x, dy = cx + r * math.cos(gap), r * math.sin(gap)
  return (
    '<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 256 256" width="256" height="256">'
    '<defs><linearGradient id="bg" x1="0" y1="0" x2="1" y2="1">'
    '<stop offset="0" stop-color="#0f1115"/><stop offset="1" stop-color="#1b1e24"/>'
    '</linearGradient></defs>'
    '<rect width="256" height="256" rx="56" fill="url(#bg)"/>'
    f'<path d="M{x:.1f},{cy - dy:.1f} A{r},{r} 0 1 0 {x:.1f},{cy + dy:.1f}" fill="none" '
    f'stroke="{INK}" stroke-width="32" stroke-linecap="round"/>'
    f'<circle cx="{cx}" cy="{cy}" r="30" fill="{ORANGE}"/>'
    '</svg>\n'
  )


def render(source, size, out):
  subprocess.run(["rsvg-convert", "-w", str(size), "-h", str(size), str(source), "-o", str(out)],
                 check=True)


def ico(pngs):
  """An ICO holding the PNG images `pngs` [(size, bytes)], as Windows Vista and later read it."""
  header = struct.pack("<HHH", 0, 1, len(pngs))
  offset = len(header) + 16 * len(pngs)
  entries, data = b"", b""
  for size, png in pngs:
    # A size of 256 is written as 0.
    entries += struct.pack("<BBBBHHII", size % 256, size % 256, 0, 0, 1, 32, len(png), offset)
    offset += len(png)
    data += png
  return header + entries + data


def main():
  source = DIR / "icon.svg"
  source.write_text(svg())
  render(source, 256, DIR / "icon.png")
  with tempfile.TemporaryDirectory() as tmp:
    pngs = []
    for size in ICO_SIZES:
      out = Path(tmp) / f"{size}.png"
      render(source, size, out)
      pngs.append((size, out.read_bytes()))
  (DIR / "icon.ico").write_bytes(ico(pngs))


if __name__ == "__main__":
  main()
