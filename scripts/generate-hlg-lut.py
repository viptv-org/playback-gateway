#!/usr/bin/env python3
"""Generate the gateway's 33-point HLG to SDR Mobius color transform."""
import array
import subprocess

size = 33
count = size**3
rgb = array.array("f", ((i // stride % size) / (size-1)
                       for stride in [size, size*size, 1] for i in range(count)))
fmt = ["-f", "rawvideo", "-pix_fmt", "gbrpf32le"]
vf = ("zscale=matrixin=gbr:primariesin=bt2020:transferin=arib-std-b67:rangein=full:"
      "transfer=linear:npl=100:primaries=bt709,format=gbrpf32le,"
      "tonemap=tonemap=mobius:desat=2,zscale=transfer=bt709:range=full,format=gbrpf32le")
data = subprocess.check_output(["ffmpeg", "-v", "error", *fmt, "-s", f"{size*size}x{size}",
                                "-i", "pipe:0", "-vf", vf, *fmt, "pipe:1"], input=rgb.tobytes())
out = array.array("f", data)
assert len(out) == count * 3
print('TITLE "VIPTV HLG to BT.709 Mobius"')
print(f"LUT_3D_SIZE {size}")
for i in range(count):
    print(*(f"{min(1., max(0., out[i+c*count])):.6f}" for c in (2, 0, 1)))
