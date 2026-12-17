#!/usr/bin/env bash
# 用独立的原版和候选程序对照 High 10 逐行 H.264。仅造样本需要带 libx264 的工具。
set -euo pipefail
cd "$(dirname "$0")/.."
root=$PWD
ref=$(cd "${1:-target/native/dist}" && pwd)
bin=$(cd "${2:-target/release}" && pwd)
temp=$(mktemp -d "$root/target/high10.XXXXXXXX")
echo "对照数据保存在 $temp"
mkdir "$temp/files"
source_bin=${SAMPLE_FFMPEG:-ffmpeg}
"$source_bin" -v error -f lavfi -i testsrc2=size=320x180:rate=24:duration=3 \
    -f lavfi -i sine=frequency=440:duration=3 -pix_fmt yuv420p10le -c:v libx264 \
    -g 24 -c:a aac "$temp/files/b.mp4"
"$source_bin" -v error -i "$temp/files/b.mp4" -c copy "$temp/files/b.mkv"
"$source_bin" -v error -f lavfi -i testsrc2=size=176x144:rate=25:duration=1 \
    -pix_fmt yuv420p10le -c:v libx264 -bf 0 -x264-params slices=2 "$temp/files/low-delay.mp4"
if [[ -n ${3:-} ]]; then cp "$3" "$temp/files/extra.mp4"; fi
cc=${CC:-cc}
"$cc" -std=c11 -O2 -I"$ref/include" tests/high10.c -L"$ref/lib" -Wl,-rpath,"$ref/lib" \
    -lavformat -lavcodec -lavutil -o "$temp/client-original"
"$cc" -std=c11 -O2 -I"$ref/include" tests/high10.c -L"$bin" -Wl,-rpath,"$bin" \
    -lffmpeg_rs -o "$temp/client-rust"
for source in "$temp"/files/*; do
    fixture=$(basename "$source")
    printf '{"name":"client-%s","args":["files/%s"]}\n' "$fixture" "$fixture" >> "$temp/client.jsonl"
    printf '{"name":"probe-%s","args":["-v","error","-select_streams","v:0","-count_frames","-show_entries","stream=pix_fmt,nb_read_frames","-of","csv=p=0","files/%s"]}\n' "$fixture" "$fixture" >> "$temp/ffprobe.jsonl"
    for fmt in yuv420p10le yuv420p; do
        printf '{"name":"raw-%s-%s","args":["-v","error","-i","files/%s","-an","-fps_mode","passthrough","-pix_fmt","%s","-f","md5","-"]}\n' \
            "$fixture" "$fmt" "$fixture" "$fmt" >> "$temp/ffmpeg.jsonl"
        "$ref/bin/ffmpeg" -v error -i "$source" -an -fps_mode passthrough -pix_fmt "$fmt" \
            -f rawvideo -y "$temp/original.raw"
        "$bin/ffmpeg" -v error -i "$source" -an -fps_mode passthrough -pix_fmt "$fmt" \
            -f rawvideo -y "$temp/converted.raw"
        cmp "$temp/original.raw" "$temp/converted.raw"
    done
    "$bin/ffmpeg" -v error -i "$source" -an -vf scale=160:-2 -c:v libx264 -pix_fmt yuv420p "$temp/$fixture.transcoded.mp4"
    probe=("$ref/bin/ffprobe" -v error -select_streams v:0 -count_frames -of csv=p=0)
    frames=$("${probe[@]}" -show_entries stream=nb_read_frames "$source")
    [[ "$frames" =~ ^[1-9][0-9]*$ ]]
    test "$("${probe[@]}" -show_entries stream=width,pix_fmt,nb_read_frames "$temp/$fixture.transcoded.mp4")" = "160,yuv420p,$frames"
done
for name in ffmpeg ffprobe client; do
    mkdir "$temp/$name"
    cp -R "$temp/files" "$temp/$name/"
    if [[ $name == client ]]; then
        original=$temp/client-original
        candidate=$temp/client-rust
    else
        original=$ref/bin/$name
        candidate=$bin/$name
    fi
    rust-anything app record "$temp/$name" --name "$name" --inputs "$temp/$name.jsonl" \
        --fresh files --no-traps --timeout 90 -- "$original"
    for c in "$temp/$name"/rust/app-cases/*.toml; do grep -q '^status.code = 0$' "$c"; done
    rust-anything app replay "$temp/$name" --build "$candidate"
done
