#!/usr/bin/env bash
# 原版只用于生成对照文件和录制上层 C 客户端的行为。候选程序单独链接纯 Rust 动态库。
# 参数依次为上游源码目录、原版安装目录、候选构建目录、FATE 的 CAF Opus 样片。
set -euo pipefail
cd "$(dirname "$0")/.."
source_dir=${1:?请提供原版源码目录}
reference=$(cd "${2:-target/native/dist}" && pwd)
candidate=$(cd "${3:-target/release}" && pwd)
sample=${4:-target/fate/samples/caf/opus.caf}
work=$(mktemp -d "$PWD/target/opus-seek.XXXXXXXX")
echo "验收目录 $work"
for duration in 0 20000 100000 230000 1000000; do
    args=(-nostdin -v error -i "$sample" -c copy -page_duration "$duration" -fflags +bitexact -f ogg -y)
    "$reference/bin/ffmpeg" "${args[@]}" "$work/original.ogg"
    "$candidate/ffmpeg" "${args[@]}" "$work/candidate.ogg"
    cmp "$work/original.ogg" "$work/candidate.ogg"
done
echo "五种分页时长的输出逐字节一致"
args=(-std=c11 -O1 -I"$reference/include" "$source_dir/libavformat/tests/seek.c")
cc "${args[@]}" -L"$reference/lib" -Wl,-rpath,"$reference/lib" -lavformat -lavcodec -lavutil -lm -o "$work/original"
cc "${args[@]}" -L"$candidate" -Wl,-rpath,"$candidate" -lffmpeg_rs -lm -o "$work/candidate"
printf '#!/bin/sh\nexport DYLD_LIBRARY_PATH="%s/lib" LD_LIBRARY_PATH="%s/lib"\nexec "%s/original" "$@"\n' "$reference" "$reference" "$work" > "$work/reference"
chmod +x "$work/reference"
python3 - > "$work/inputs.jsonl" <<'PY'
import json

for i, (ts, low, high) in enumerate([
    (50_000, 0, 55_000), (320_000, 0, 1_120_000), (1_500_010, 950_000, 1_700_000),
    (2_500_000, 0, 3_500_000), (4_500_000, 4_199_000, 4_803_000), (5_000_010, 0, 5_050_000),
]):
    for use_preroll in [0, 1]:
        args = f"original.ogg -seekforw {ts} -seekmin {low} -seekmax {high} -frames 4 -duration 0".split()
        if use_preroll:
            args.extend(["-seek_flags", "preroll"])
        print(json.dumps({"name": f"opus-{i}-{use_preroll}", "args": args}))
PY
rust-anything app record "$work" --name seek --inputs "$work/inputs.jsonl" --fresh original.ogg --no-traps -- "$work/reference"
for test in "$work"/rust/app-cases/*.toml; do
    grep -q '^status.code = 0$' "$test"
    grep -q '^ret: 0 .* st: 0 ' "${test%.toml}.stdout"
done
rust-anything app replay "$work"
rust-anything app replay "$work" --build "$work/candidate"
