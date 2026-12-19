# Intel Quick Sync Container Profile

Quick Sync processing runs in the gateway, not in a browser. FFmpeg's oneVPL
dispatcher also needs a hardware runtime. Pre-Xe platforms such as Coffee Lake
use Intel Media SDK's `libmfxhw64.so.1`; installing `libvpl2` alone is insufficient.
See [Intel's runtime guidance](https://github.com/intel/libvpl/blob/main/INSTALL.md)
and the [Media SDK hardware matrix](https://github.com/Intel-Media-SDK/MediaSDK).

`Dockerfile.intel-legacy` is an optional amd64 overlay on the normal gateway
image. It adds Debian bookworm's pinned Media SDK runtime and Debian trixie's
full-feature Intel media driver. The runtime files and copyright notices are
copied without replacing the gateway image's libc, libva, FFmpeg or dispatcher.
The default generic image and its software fallback are unchanged.

The free-kernel Intel driver can initialize VAAPI while refusing VBR encoding
on older hardware. Do not qualify our bounded encoder with only a CQP smoke test.
The optional full-feature driver comes from Debian's signed non-free component;
its notices remain installed under `/usr/share/doc`. Intel Media SDK is a legacy
dependency, not a promise of support for newer GPU generations.

```sh
docker build -t playback-gateway:local .
docker build -f Dockerfile.intel-legacy \
  --build-arg BASE_IMAGE=playback-gateway:local \
  -t playback-gateway:intel-legacy .
bash scripts/check-intel-qsv.sh playback-gateway:intel-legacy
```

The hardware check is non-root, network-isolated, read-only and uses only
generated media in a bounded tmpfs. It requires a real render device and checks
Quick Sync VBR encoding, H.264 and HEVC Main10 hardware decoding, QSV scaling,
and software decoding of the resulting output. It does not qualify real sources,
HDR tone mapping, playback-control operations, or production deployment.

For the service, map the specific render node and add its numeric host group:
`--device /dev/dri/renderD128 --group-add "$(stat -c %g /dev/dri/renderD128)"`.
Set `QSV_DEVICE=/dev/dri/renderD128`; optionally set `VAAPI_DEVICE` to the same
node for separately qualified fallback/tone-mapping paths. Keep the non-root
user, read-only root, dropped capabilities, private data volume and API scopes.
Do not mount all devices, run privileged, or make the node world-writable.

After enabling the profile, inspect an actual conversion's selected encoder and
hardware decoder and decode its output. Mere `/ready` health or the presence of
`h264_qsv` in FFmpeg's codec list is not proof of hardware execution. Copy/remux
still avoids conversion. HDR presentation can retain CPU tone mapping even when
the encoder is Quick Sync; report that distinction and measured CPU use honestly.

When the preferred VAAPI HDR path fails, the bounded fallback ladder retains a
successfully probed Quick Sync encoder before trying software encoding. This
does not claim GPU HDR tone mapping: that retry can still decode and tone-map on
the CPU. Without a qualified Quick Sync device, the previous software fallback
remains unchanged. Conversion attempts retain the same source and reservation.

## HDR Output Metadata

GPU HDR conversion applies limited-range BT.709 metadata with `setparams` in the
frame filter chain and removes the source HDR side data there. It does not pass
encoder-side color options that can make FFmpeg request a software-format
conversion after VAAPI hardware frames. Software conversion retains its existing
encoder color options. Both paths must produce correctly tagged SDR, not merely
an output that opens.

The VPP scaler explicitly produces limited-range pixels before the metadata is
tagged, so a full-range input is not merely relabeled as limited-range output.

The VPP capability probe uses the same metadata filter as runtime conversion.
This correction does not add OpenCL support or qualify HLG/Dolby Vision paths.
Direct/copy delivery remains unchanged and must not lose original HDR metadata.

## Gen12+ Intel Graphics (UHD 770 / i5-12500, N100/N150, Arc, Core Ultra)

Build the unified GPU image on Ubuntu 26.04 for the full iHD driver, oneVPL GPU
runtime (`libmfx-gen1.2`), OpenCL NEO (`intel-opencl-icd`), and `libplacebo`.
Keep this image separate from legacy pre-Xe Intel. See
[HARDWARE_ACCELERATION.md](HARDWARE_ACCELERATION.md) for host HuC verification,
Compose overrides, and the i5-12500 qualification checklist.

```sh
bash scripts/build-gpu-image.sh playback-gateway:gpu
bash scripts/check-intel-qsv.sh playback-gateway:gpu
bash scripts/check-intel-hdr.sh playback-gateway:gpu
```

Set `QSV_DEVICE=/dev/dri/renderD128` on the Intel render node. Startup probing
verifies bounded VBR encoding, per-codec hardware decoding (`h264`, `hevc`,
`vp9`, `av1`), hardware deinterlacing (`vpp_qsv=deinterlace=2`), and zero-copy
OpenCL Mobius HDR→SDR automatically without requiring `QSV_PROFILE=b50` (the
`b50` value remains accepted as a backwards-compatible alias). Interlaced HDR
and unsupported formats keep CPU filters and GPU encoding. PQ and HLG each use
their own Mobius LUT. Copy stays first. A decoder failure retries with CPU
decode and QSV encode. The final software path uses libx264 with runtime CPU
dispatch. Omit both devices for a CPU-only installation. No host-specific CPU
instruction set is required by the binary.

The B50 startup probe decodes real HDR10 video, shares the resulting
Quick Sync surfaces with OpenCL and encodes the result. On a successful
probe, compatible 10-bit PQ and HLG input uses QSV scaling followed by
the gateway's OpenCL kernel. It converts P010 to RGB, applies tetrahedral
interpolation in the matching 33-point Mobius table and writes limited-range
BT.709 NV12 directly to the encoder surface. The frames stay on the GPU.
Inspect the playback trace for `QsvOpenCl` and `OpenCl`.

A missing extension or a failed startup attempt uses the QSV download path.
When available, libplacebo applies the normalized LUT through Vulkan.
Without the LUT or libplacebo, the fallback uses zscale and CPU Mobius.
Subsequent retry stages keep GPU encoding before trying software.

The build uses the signed FFmpeg 9.0.2 archive and the changes in
`scripts/media`. The container includes both the archive and the patch
sources under `/usr/share/doc/playback-gateway/`. The OpenCL build option
is specific to the modern Intel image. The two LUTs are embedded in the
media binary at build time. Rebuild it when either curve changes.

For qualification, compare decoded frames with software Mobius. Include
saturated color boundaries, a grayscale ramp, full and limited PQ and HLG.
Inspect the output for BT.709 tags, no HDR side data, correct crop and
independently decodable HLS segments. Do not infer working tone mapping
from the presence of an FFmpeg filter or from its speed.

## Core i5-9500 and UHD 630

Use the legacy Intel image, map the render device and set
`QSV_PROFILE=uhd630`. PQ retains Quick Sync scaling to BGRA and CPU
tetrahedral interpolation. For HLG, Quick Sync scales to the destination
size and the CPU converts the downloaded frame through the HLG LUT to
limited-range BT.709 NV12. Both paths encode with Quick Sync. Unset the
profile to keep generic HLG processing. Generate the HLG cube with
`python3 scripts/generate-hlg-lut.py` using FFmpeg with zscale and tonemap.

The bundled FFmpeg adds an optional BGRA cache to the tetrahedral LUT
filter. UHD 630 uses it after a successful filter probe. Each active
conversion reserves up to 64 MiB for a per-filter table. Only encountered
colors need interpolation. Alpha passes through unchanged. Older FFmpeg
binaries retain uncached interpolation. To compare all 24-bit input
colors with both tables, run `python3 scripts/check-lut-cache.py /path/to/ffmpeg`
with the patched binary.
