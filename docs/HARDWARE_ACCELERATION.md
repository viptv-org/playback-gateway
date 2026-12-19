# Hardware Acceleration Guide

The gateway probes the mapped render device at startup and selects pipelines
from verified capabilities rather than relying on model-specific profile names.
Direct copy/remux always takes precedence over transcoding.

## Container Images

| Image | Build Command | Hardware Covered |
|---|---|---|
| `playback-gateway:latest` | `docker build -t playback-gateway:latest .` | CPU-only (`libx264` + `libdav1d`), basic VAAPI |
| `playback-gateway:gpu` | `bash scripts/build-gpu-image.sh` | Intel Gen12+ (Core i5-12500 / UHD 770, UHD 730, N100/N150/N305, 11th–14th Gen, Arc A/B-series, Core Ultra) and all AMD Radeon dGPUs & Ryzen APUs |
| `playback-gateway:intel-legacy` | See [INTEL_QUICK_SYNC.md](INTEL_QUICK_SYNC.md) | Pre-Xe Intel Gen8–11 (Core i5-9500 / UHD 630, 6th–10th Gen, J4125, N5105/N6005) |

With Docker Compose on any modern Intel or AMD GPU:

```sh
export GPU_RENDER_DEVICE=/dev/dri/renderD128
export GPU_RENDER_GID="$(stat -c %g "$GPU_RENDER_DEVICE")"
docker compose -f compose.yaml -f compose.gpu.yaml up --build
```

## Intel Gen12+ (Core i5-12500 / UHD 770, N100/N150, Arc, Core Ultra)

1. Verify host HuC firmware (required for VDENC bounded VBR on Gen12+):
   ```sh
   dmesg | grep -iE "guc|huc"
   ```
   Modern Linux 6.2+ kernels with `linux-firmware` load HuC automatically. On
   older kernels where HuC is not authenticated, add `i915.enable_guc=3` to the
   kernel command line and reboot. Startup probing verifies bounded VBR
   (`4000k/5000k`, `bf=0`), so a host without HuC falls back cleanly to software
   instead of failing mid-stream.
2. Build and qualify the GPU image:
   ```sh
   bash scripts/build-gpu-image.sh playback-gateway:gpu
   bash scripts/check-intel-qsv.sh playback-gateway:gpu /dev/dri/renderD128
   ```
3. Configure `QSV_DEVICE=/dev/dri/renderD128` (no `QSV_PROFILE` required).

At startup the gateway concurrently probes:
- Bounded VBR `h264_qsv` encode (Main 4.0)
- Per-codec hardware decode (`h264`, `hevc8`, `hevc10`, `vp9-8`, `vp9-10`, `av1-8`, `av1-10`)
- Zero-copy `QsvOpenCl` Mobius HDR→SDR (10-bit P010 PQ & HLG with 8×8 Bayer dithering)
- Fallback `libplacebo` normalized Mobius LUT and `lut3d=bgra_cache=1`
- Hardware deinterlacing (`vpp_qsv=deinterlace=2`) for explicitly interlaced streams

Modern QSV uses `scale_mode=hq` for SDR scaling and `-preset medium` for H.264
encoding while keeping `scale_mode=low_power` (SFC) ahead of OpenCL HDR to avoid
EU contention.

### Core i5-12500 (UHD 770) Qualification Checklist

Before moving production traffic onto a new i5-12500 host:
1. Confirm `dmesg | grep -iE "guc|huc"` shows HuC authenticated.
2. Run `bash scripts/check-intel-qsv.sh playback-gateway:gpu /dev/dri/renderD128`
   and verify `PASS` on VBR, H.264, HEVC10, VP9, AV1, deinterlacing, and OpenCL HDR.
3. Verify decoded HDR frames (PQ & HLG, limited & full range, grayscale ramp,
   saturated colors, cropped `3840x1606`) against software Mobius, confirm BT.709
   tags with no HDR side data, and run a 1–5 concurrent 4K30 HDR → 1080p SDR
   sustained test to size `MAX_VIDEO_ENCODES`.

## Intel Legacy (Gen8–11: Core i5-9500 / UHD 630, J4125, N5105)

Use `Dockerfile.intel-legacy` with `QSV_DEVICE=/dev/dri/renderD128` and
`QSV_PROFILE=uhd630`. Per-codec startup decode probes automatically skip codecs
absent from older silicon (for example HEVC 10-bit on 6th-gen Skylake) and
enable supported codecs such as VP9 on UHD 630. See [INTEL_QUICK_SYNC.md](INTEL_QUICK_SYNC.md).

## AMD Radeon dGPUs & Ryzen APUs (RDNA 2/3/4, Vega, Polaris)

Use `playback-gateway:gpu` with `VAAPI_DEVICE=/dev/dri/renderD128` (no
`VAAPI_PROFILE` required). Qualify with:

```sh
bash scripts/check-amd-gpu.sh playback-gateway:gpu /dev/dri/renderD128
```

The gateway derives Vulkan strictly from the mapped DRM render node
(`drm=dr:<VAAPI_DEVICE>` → `vulkan=viptv@dr`) and probes:
- Bounded VBR `h264_vaapi` encode and per-codec VAAPI decode (`h264`, `hevc8`,
  `hevc10`, `vp9`, `av1`)
- DRM-derived Vulkan Video HDR (`hevc`/`av1` decode → `libplacebo` Mobius LUT →
  `h264_vulkan` VBR)
- Hardware deinterlacing (`deinterlace_vaapi=mode=motion_adaptive`)

RDNA 2/3/4 dGPUs and Ryzen 6000/7000/8000G/AI 300 APUs automatically select
zero-copy Vulkan Video HDR; Vega and Polaris fail the Vulkan encode probe cleanly
and use VAAPI + `libplacebo`. Optional `VAAPI_PROFILE` overrides:
- `VAAPI_PROFILE=throughput` (alias `rx7900xt-throughput`): 12 CPU HEVC decode
  threads feeding GPU Vulkan Mobius + `h264_vulkan` on hosts with spare CPU.
- `VAAPI_PROFILE=vaapi`: force VAAPI + `libplacebo` instead of Vulkan Video.
