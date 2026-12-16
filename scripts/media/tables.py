# SPDX-License-Identifier: LGPL-2.1-or-later
import pathlib
import sys

for name in ("pq", "hlg"):
    lines = (pathlib.Path(sys.argv[1]) / f"{name}-mobius-33.cube").read_text().splitlines()
    if lines[1] != "LUT_3D_SIZE 33" or len(lines) != 33**3 + 2:
        raise ValueError("Expected a 33 by 33 by 33 RGB table")
    print(f"static const cl_ushort {name}_lut[][4] = {{")
    for line in lines[2:]:
        rgb = [float(v) for v in line.split()]
        if len(rgb) != 3 or not all(0 <= v <= 1 for v in rgb):
            raise ValueError("Invalid RGB triplet")
        print("{%d,%d,%d,65535}," % tuple(round(v * 65535) for v in rgb))
    print("};")
