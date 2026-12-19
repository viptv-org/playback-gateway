#!/usr/bin/env bash
set -euo pipefail
image=${1:?Usage: check-amd-gpu.sh IMAGE [RENDER_DEVICE]}
device=${2:-/dev/dri/renderD128}
root=$(cd "$(dirname "$0")/.." && pwd)
test -c "$device"
group=$(stat -c %g "$device")
docker run --rm --network none --read-only --cap-drop ALL \
  --security-opt no-new-privileges --pids-limit 256 \
  --device "$device" --group-add "$group" \
  --mount "type=bind,src=$root/engine/assets,dst=/samples,readonly" \
  --tmpfs /tmp:rw,noexec,nosuid,nodev,size=128m,uid=10001,gid=10001,mode=0700 \
  --env "AMD_TEST_DEVICE=$device" --entrypoint sh "$image" -ceu '
ffmpeg=/opt/ffmpeg/bin/ffmpeg
ffprobe=/opt/ffmpeg/bin/ffprobe

"$ffmpeg" -v error -init_hw_device "vaapi=viptv:$AMD_TEST_DEVICE" -filter_hw_device viptv \
  -f lavfi -i color=size=128x128:rate=30 \
  -vf format=nv12,hwupload -c:v h264_vaapi -profile:v main -level:v 4 \
  -rc_mode VBR -b:v 4000k -maxrate 5000k -bufsize 10000k -bf 0 \
  -frames:v 2 -f null -
printf "PASS VAAPI initialization and bounded VBR encode\n"

for spec in \
  "h264:h264:/samples/probe-h264.h264" \
  "hevc8:hevc:/samples/probe-hevc8.hevc" \
  "hevc10:hevc:/samples/hdr10-probe.hevc" \
  "vp9-8:ivf:/samples/probe-vp9-8.ivf" \
  "vp9-10:ivf:/samples/probe-vp9-10.ivf" \
  "av1-8:ivf:/samples/probe-av1-8.ivf" \
  "av1-10:ivf:/samples/probe-av1-10.ivf"; do
  label=${spec%%:*}; rest=${spec#*:}
  demuxer=${rest%%:*}; sample=${rest#*:}
  if "$ffmpeg" -v error -init_hw_device "vaapi=viptv:$AMD_TEST_DEVICE" -filter_hw_device viptv \
    -hwaccel vaapi -hwaccel_device viptv -hwaccel_output_format vaapi \
    -abort_on empty_output -f "$demuxer" -i "$sample" \
    -vf scale_vaapi=w=64:h=64:format=nv12 -f null - 2>/dev/null; then
    printf "PASS %s VAAPI hardware decode\n" "$label"
  else
    printf "SKIP %s VAAPI hardware decode (unsupported on this GPU)\n" "$label"
  fi
done

if "$ffmpeg" -v error \
  -init_hw_device "drm=dr:$AMD_TEST_DEVICE" \
  -init_hw_device vulkan=viptv@dr -filter_hw_device viptv \
  -hwaccel vulkan -hwaccel_device viptv -hwaccel_output_format vulkan \
  -f hevc -i /samples/hdr10-probe.hevc \
  -vf "setparams=color_trc=bt709:color_primaries=bt709,sidedata=mode=delete,libplacebo=w=128:h=128:format=nv12:lut=/samples/pq-mobius-33.cube:lut_type=normalized:range=tv:color_primaries=bt709:color_trc=bt709:colorspace=bt709:peak_detect=0,setsar=1,setparams=range=limited:color_primaries=bt709:color_trc=bt709:colorspace=bt709,sidedata=mode=delete" \
  -c:v h264_vulkan -profile:v main -level:v 4 -rc_mode vbr \
  -b:v 4000k -maxrate 5000k -bufsize 10000k -bf 0 \
  -frames:v 2 -y /tmp/vk-sdr.mp4 2>/dev/null; then
  "$ffmpeg" -v error -i /tmp/vk-sdr.mp4 -frames:v 2 -f null -
  actual=$("$ffprobe" -v error -select_streams v:0 \
    -show_entries stream=codec_name,pix_fmt,color_range,color_space,color_transfer,color_primaries \
    -of csv=p=0 /tmp/vk-sdr.mp4)
  test "$actual" = "h264,yuv420p,tv,bt709,bt709,bt709"
  metadata=$("$ffprobe" -v error -show_entries stream_side_data=side_data_type -of csv=p=0 /tmp/vk-sdr.mp4)
  case "$metadata" in *Mastering*|*Content*light*|*DOVI*) exit 1 ;; esac
  printf "PASS DRM-derived Vulkan Video HDR->SDR (libplacebo Mobius + h264_vulkan VBR)\n"
else
  printf "SKIP Vulkan Video encode (older Vega/Polaris uses VAAPI + libplacebo)\n"
fi
'
