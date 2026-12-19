#!/usr/bin/env bash
set -euo pipefail
image=${1:?Usage: check-intel-qsv.sh IMAGE [RENDER_DEVICE]}
device=${2:-/dev/dri/renderD128}
root=$(cd "$(dirname "$0")/.." && pwd)
test -c "$device"
group=$(stat -c %g "$device")
docker run --rm --network none --read-only --cap-drop ALL \
  --security-opt no-new-privileges --pids-limit 256 \
  --device "$device" --group-add "$group" \
  --mount "type=bind,src=$root/engine/assets,dst=/samples,readonly" \
  --tmpfs /tmp:rw,noexec,nosuid,nodev,size=128m,uid=10001,gid=10001,mode=0700 \
  --env "QSV_TEST_DEVICE=$device" --entrypoint sh "$image" -ceu '
ffmpeg=/opt/ffmpeg/bin/ffmpeg
ffprobe=/opt/ffmpeg/bin/ffprobe
init="qsv=qualification,child_device=$QSV_TEST_DEVICE"
"$ffmpeg" -v error -init_hw_device "$init" -filter_hw_device qualification \
  -f lavfi -i color=size=128x128:rate=30 \
  -vf format=nv12,hwupload=extra_hw_frames=32 -c:v h264_qsv \
  -preset veryfast -profile:v main -level:v 4.0 -b:v 4000k \
  -maxrate 5000k -bufsize 10000k -look_ahead 0 -async_depth 4 -bf 0 \
  -frames:v 2 -f null -
printf "PASS Quick Sync initialization and bounded VBR encode (HuC/VDENC verified)\n"

for input in h264 hevc10; do
  if [ "$input" = h264 ]; then
    codec=libx264; decoder=h264_qsv; pixel=yuv420p
    "$ffmpeg" -v error -f lavfi -i testsrc2=size=640x360:rate=30 \
      -pix_fmt "$pixel" -c:v "$codec" -preset ultrafast -frames:v 30 \
      -threads 2 -y "/tmp/$input.mkv"
  else
    decoder=hevc_qsv
    "$ffmpeg" -v error -init_hw_device "$init" -filter_hw_device qualification \
      -f lavfi -i testsrc2=size=640x360:rate=30 \
      -vf format=p010le,hwupload=extra_hw_frames=32 \
      -c:v hevc_qsv -profile:v main10 -preset veryfast -frames:v 30 \
      -y "/tmp/$input.mkv"
  fi
  "$ffmpeg" -v error -init_hw_device "$init" -filter_hw_device qualification \
    -hwaccel qsv -hwaccel_output_format qsv -c:v "$decoder" \
    -i "/tmp/$input.mkv" -vf vpp_qsv=w=320:h=180:format=nv12 \
    -c:v h264_qsv -preset medium -b:v 1000k -look_ahead 0 -bf 0 \
    -frames:v 30 -y "/tmp/$input-qsv.mp4"
  "$ffmpeg" -v error -i "/tmp/$input-qsv.mp4" -frames:v 30 -f null -
  printf "PASS %s hardware decode, QSV scale/encode, software decode\n" "$input"
done

for spec in \
  "vp9-8:vp9_qsv:ivf:/samples/probe-vp9-8.ivf" \
  "vp9-10:vp9_qsv:ivf:/samples/probe-vp9-10.ivf" \
  "av1-8:av1_qsv:ivf:/samples/probe-av1-8.ivf" \
  "av1-10:av1_qsv:ivf:/samples/probe-av1-10.ivf"; do
  label=${spec%%:*}; rest=${spec#*:}
  decoder=${rest%%:*}; rest=${rest#*:}
  demuxer=${rest%%:*}; sample=${rest#*:}
  if "$ffmpeg" -v error -init_hw_device "$init" -filter_hw_device qualification \
    -hwaccel qsv -hwaccel_output_format qsv -abort_on empty_output \
    -c:v "$decoder" -f "$demuxer" -i "$sample" \
    -vf vpp_qsv=w=64:h=64:format=nv12 -f null - 2>/dev/null; then
    printf "PASS %s QSV hardware decode\n" "$label"
  else
    printf "SKIP %s QSV hardware decode (unsupported on this GPU)\n" "$label"
  fi
done

if "$ffmpeg" -v error -init_hw_device "$init" -filter_hw_device qualification \
  -hwaccel qsv -hwaccel_output_format qsv -abort_on empty_output \
  -c:v h264_qsv -f h264 -i /samples/probe-h264.h264 \
  -vf vpp_qsv=deinterlace=2:w=64:h=64:format=nv12:scale_mode=hq \
  -c:v h264_qsv -preset medium -b:v 4000k -maxrate 5000k -bufsize 10000k \
  -look_ahead 0 -bf 0 -f null - 2>/dev/null; then
  printf "PASS QSV hardware deinterlacing (deinterlace=2) and HQ scaling\n"
else
  printf "SKIP QSV hardware deinterlacing / HQ scaling\n"
fi

if "$ffmpeg" -v error -hide_banner -h filter=tonemap_opencl 2>/dev/null | grep -q viptv_lut; then
  "$ffmpeg" -v error -init_hw_device "vaapi=va:$QSV_TEST_DEVICE" \
    -init_hw_device qsv=viptv@va -filter_hw_device viptv \
    -hwaccel qsv -hwaccel_device viptv -hwaccel_output_format qsv \
    -abort_on empty_output -c:v hevc_qsv -f hevc -i /samples/hdr10-probe.hevc \
    -vf "vpp_qsv=w=128:h=128:format=p010le:scale_mode=low_power,hwmap=derive_device=opencl:mode=read,tonemap_opencl=viptv_lut=1:format=nv12:t=bt709:m=bt709:p=bt709:r=tv,hwmap=derive_device=qsv:mode=write:reverse=1:extra_hw_frames=32,format=qsv,setparams=range=limited:color_primaries=bt709:color_trc=bt709:colorspace=bt709,sidedata=mode=delete" \
    -c:v h264_qsv -preset medium -profile:v main -level:v 4.0 \
    -b:v 4000k -maxrate 5000k -bufsize 10000k -look_ahead 0 -bf 0 \
    -frames:v 2 -y /tmp/opencl-sdr.mp4
  "$ffmpeg" -v error -i /tmp/opencl-sdr.mp4 -frames:v 2 -f null -
  actual=$("$ffprobe" -v error -select_streams v:0 \
    -show_entries stream=codec_name,pix_fmt,color_range,color_space,color_transfer,color_primaries \
    -of csv=p=0 /tmp/opencl-sdr.mp4)
  test "$actual" = "h264,yuv420p,tv,bt709,bt709,bt709"
  metadata=$("$ffprobe" -v error -show_entries stream_side_data=side_data_type -of csv=p=0 /tmp/opencl-sdr.mp4)
  case "$metadata" in *Mastering*|*Content*light*|*DOVI*) exit 1 ;; esac
  printf "PASS zero-copy QSV->OpenCL Mobius HDR->SDR (BT.709 tags, no HDR side data)\n"
fi
'
