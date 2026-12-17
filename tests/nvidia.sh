#!/usr/bin/env bash
# 实机验收。需在具备 CPU、内存硬上限的 NVIDIA 工作容器中执行。
# 参考解码器仅用于独立验收，部署镜像无需安装它。
set -euo pipefail
cd "$(dirname "$0")/.."
candidate=${CANDIDATE:-"$PWD/target/release/ffmpeg"}
reference=${REFERENCE_FFMPEG:?请指定独立 FFmpeg 解码器的绝对路径}
probe=${REFERENCE_FFPROBE:?请指定独立 ffprobe 的绝对路径}
[[ $(uname -sm) == "Linux x86_64" && ! "$candidate" -ef "$reference" ]]
export FFMPEG_RS_GPU=1 FFMPEG_RS_REQUIRE_CGROUP=1
d=$(mktemp -d)
trap 'rm -rf "$d"' EXIT
"$candidate" -hwaccels | grep -Fx cuda
"$reference" -v error -f lavfi -i testsrc2=size=640x360:rate=25 -frames:v 75 -threads 1 -c:v libx264 -pix_fmt yuv420p "$d/src.mp4"
input="$d/src.mp4"
for codec in h264 hevc h264; do
    out="$d/$codec-$RANDOM.mp4"
    timeout 90 "$candidate" -hwaccel cuda -hwaccel_device 0 -i "$input" -an -c:v "${codec}_nvenc" -b:v 2M -g 25 -preset p4 "$out"
    "$reference" -v error -xerror -threads 1 -i "$out" -f null -
    test "$("$probe" -v error -select_streams v:0 -count_frames -show_entries stream=codec_name,nb_read_frames -of csv=p=0 "$out")" = "$codec,75"
    input="$out"
done
cargo test --locked --release --lib cuda_nv12_round_trip -- --ignored
