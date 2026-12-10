#!/usr/bin/env python3
"""ppm2png.py IN.ppm OUT.png: convert the compositor's screenshots (stdlib only)."""
import struct, sys, zlib

data = open(sys.argv[1], "rb").read()
parts = data.split(b"\n", 3)
assert parts[0] == b"P6", "not a binary PPM"
w, h = map(int, parts[1].split())
px = parts[3]
raw = b"".join(b"\0" + px[y * w * 3:(y + 1) * w * 3] for y in range(h))
def chunk(t, d):
    c = t + d
    return struct.pack(">I", len(d)) + c + struct.pack(">I", zlib.crc32(c) & 0xFFFFFFFF)
png = b"\x89PNG\r\n\x1a\n" + chunk(b"IHDR", struct.pack(">IIBBBBB", w, h, 8, 2, 0, 0, 0)) + chunk(b"IDAT", zlib.compress(raw, 6)) + chunk(b"IEND", b"")
open(sys.argv[2], "wb").write(png)
