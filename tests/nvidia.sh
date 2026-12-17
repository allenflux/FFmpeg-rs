#!/usr/bin/env bash
# 实机验收。需在具备 CPU、内存硬上限的 NVIDIA 工作容器中执行。
# 参考解码器仅用于独立验收，部署镜像无需安装它。
set -euo pipefail
cd "$(dirname "$0")/.."
candidate=${CANDIDATE:-"$PWD/target/release/ffmpeg"}
reference=${REFERENCE_FFMPEG:?请指定独立 FFmpeg 解码器的绝对路径}
probe=${REFERENCE_FFPROBE:?请指定独立 ffprobe 的绝对路径}
[[ $(uname -sm) == "Linux x86_64" && ! "$candidate" -ef "$reference" && -x "$probe" ]]
export FFMPEG_RS_GPU=1 FFMPEG_RS_REQUIRE_CGROUP=1
d=$(mktemp -d)
trap 'rm -rf "$d"' EXIT
"$candidate" -hwaccels | grep -Fx cuda
"$reference" -v error -f lavfi -i testsrc2=size=640x360:rate=25 -frames:v 75 -threads 1 -c:v libx264 -pix_fmt yuv420p "$d/src.mp4"
# 按显示顺序核对每个时间戳，同时拒绝零帧、提前结束和解码器错误。
check_video() {
    timeout 60 "$reference" -v error -xerror -threads 1 -i "$1" -f null -
    timeout 60 "$probe" -v error -select_streams v:0 -show_entries stream=codec_name,width,height,duration:frame=best_effort_timestamp_time \
        -of json "$1" >"$d/frames.json"
    python3 - "$d/frames.json" "$2" <<'PY'
import json, sys
with open(sys.argv[1]) as source:
    result = json.load(source)
stream, = result["streams"]
if (stream["codec_name"], stream["width"], stream["height"]) != (sys.argv[2], 640, 360):
    raise SystemExit("视频格式与预期不符")
times = [float(f["best_effort_timestamp_time"]) for f in result["frames"]]
if not (abs(float(stream["duration"]) - 3) < 0.0001 and len(times) == 75
        and all(abs(t - i / 25) < 0.0001 for i, t in enumerate(times))):
    raise SystemExit("视频时长、帧数或时间戳与预期不符")
PY
}
check_video "$d/src.mp4" h264
timeout 90 "$candidate" -hwaccel auto -i "$d/src.mp4" -an -threads 1 -c:v libx264 "$d/auto.mp4"
check_video "$d/auto.mp4" h264
cargo test --locked --release --lib cuda_nv12_round_trip -- --ignored --test-threads=1 | tee "$d/transfer.log"
grep -q 'test result: ok. 1 passed' "$d/transfer.log"
input="$d/src.mp4"
index=0
for codec in h264 hevc h264; do
    index=$((index + 1))
    out="$d/$index-$codec.mp4"
    timeout 90 "$candidate" -hwaccel cuda -hwaccel_device 0 -i "$input" -an -c:v "${codec}_nvenc" -b:v 2M -g 25 -preset p4 "$out"
    check_video "$out" "$codec"
    input="$out"
done
