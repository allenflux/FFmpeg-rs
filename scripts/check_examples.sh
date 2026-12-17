#!/usr/bin/env bash
# 直接构建原工程示例，不改动其参数、头文件或源码。仅在开发机执行。
set -euo pipefail
cd "$(dirname "$0")/.."
src=${1:?需要 FFmpeg 源码根目录}
include=${2:?需要原版的安装头文件}
lib=${LIBDIR:-"$PWD/target/dist/lib"}
work=$(mktemp -d "$PWD/target/examples.XXXXXXXX")
input=tests/fixtures/av.mp4
for example in avio_list_dir avio_read_callback demux_decode decode_filter_video show_metadata remux scale_video resample_audio; do
    cc -std=c11 -D_DEFAULT_SOURCE -I"$include" "$src/doc/examples/$example.c" -L"$lib" -Wl,-rpath,"$lib" \
        -lavfilter -lavformat -lavcodec -lswscale -lswresample -lavutil -lm -o "$work/$example"
done
"$work/avio_list_dir" tests/fixtures
"$work/avio_read_callback" "$input"
"$work/demux_decode" "$input" "$work/video.yuv" "$work/audio.pcm" > "$work/demux.log"
"$work/decode_filter_video" "$input" > "$work/filter.log"
"$work/show_metadata" "$input"
"$work/remux" "$input" "$work/remux.mp4" > "$work/remux.log"
"$work/scale_video" "$work/scaled.rgb" 128x72
"$work/resample_audio" "$work/resampled.pcm" 2>"$work/resampled.log"
for file in video.yuv audio.pcm remux.mp4 scaled.rgb resampled.pcm filter.log; do test -s "$work/$file"; done
if [[ -n ${REFERENCE_FFMPEG:-} ]]; then
    "$REFERENCE_FFMPEG" -v error -xerror -threads 1 -i "$work/remux.mp4" -f null -
fi
echo "8 个原版示例执行成功，输出在 $work"
