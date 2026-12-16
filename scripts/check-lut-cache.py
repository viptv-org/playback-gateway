#!/usr/bin/env python3
"""Check every 8-bit RGB input and varying alpha against FFmpeg's tetrahedral filter."""
import array
from pathlib import Path
import subprocess
import sys

def check(ffmpeg, cube, cache):
    command = [ffmpeg, "-v", "error", "-f", "rawvideo", "-pixel_format", "bgra",
               "-video_size", "256x256", "-i", "pipe:0", "-filter_threads", "6",
               "-vf", f"lut3d=file={cube.name}:interp=tetrahedral:bgra_cache={cache}",
               "-pix_fmt", "bgra", "-f", "hash", "-hash", "sha256", "pipe:1"]
    with subprocess.Popen(command, cwd=cube.parent, stdin=subprocess.PIPE,
                          stdout=subprocess.PIPE) as process:
        for red in range(256):
            start = (red << 24) | (red << 16)
            pixels = array.array("I", range(start, start + 65536))
            if sys.byteorder == "big":
                pixels.byteswap()
            process.stdin.write(pixels.tobytes())
        process.stdin.close()
        digest = process.stdout.read().strip()
        if process.wait() or not digest.startswith(b"SHA256="):
            raise RuntimeError("FFmpeg did not produce a valid digest")
        return digest

if __name__ == "__main__":
    ffmpeg = sys.argv[1] if len(sys.argv) == 2 else "ffmpeg"
    for transfer in ("pq", "hlg"):
        cube = Path(__file__).resolve().parents[1] / "engine" / "assets" / f"{transfer}-mobius-33.cube"
        if check(ffmpeg, cube, 0) != check(ffmpeg, cube, 1):
            raise SystemExit(f"Cache mismatch for {transfer}")
        print(f"PASS {transfer} all 16777216 RGB values")
