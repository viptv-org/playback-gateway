#!/usr/bin/env bash
set -euo pipefail
tag=${1:-playback-gateway:gpu}
root=$(cd "$(dirname "$0")/.." && pwd)
docker build \
  --build-arg MEDIA_BASE=ubuntu:26.04 \
  --build-arg VULKAN=1 \
  --build-arg INTEL_OPENCL=1 \
  --build-arg 'MEDIA_PACKAGES=libx264-165 libxml2-16 intel-media-va-driver-non-free libmfx-gen1.2' \
  -t "$tag" "$root"
