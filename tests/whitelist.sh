#!/usr/bin/env bash
# 复用 rust-anything 的 CLI 录制与重放，基准库仅供验证。
set -euo pipefail
cd "$(dirname "$0")/.."
ref=$(cd "${1:-target/native/dist}" && pwd)
candidate=$(cd "${2:-target/release}" && pwd)
work=$(mktemp -d "$PWD/target/whitelist.XXXXXXXX")
echo "工作目录 $work"
cp tests/fixtures/av.mp4 "$work/in.mp4"
DYLD_LIBRARY_PATH="$ref/lib" LD_LIBRARY_PATH="$ref/lib" "$ref/bin/ffmpeg" \
    -v error -nostdin -i "$work/in.mp4" -c copy -hls_time 4 -f hls "$work/index.m3u8"
cc -std=c11 -O1 -I"$ref/include" tests/whitelist.c -L"$ref/lib" -Wl,-rpath,"$ref/lib" -lavformat -lavutil -o "$work/original"
cc -std=c11 -O1 -I"$ref/include" tests/whitelist.c -L"$candidate" -Wl,-rpath,"$candidate" -lffmpeg_rs -o "$work/candidate"
printf '#!/bin/sh\nexport DYLD_LIBRARY_PATH="%s/lib" LD_LIBRARY_PATH="%s/lib"\nexec "%s/original" "$@"\n' "$ref" "$ref" "$work" > "$work/reference"
chmod +x "$work/reference"
echo '{"name":"whitelist","args":["in.mp4"]}' > "$work/cases.jsonl"
rust-anything app record "$work" --name whitelist --inputs "$work/cases.jsonl" --fresh in.mp4 --fresh index.m3u8 --fresh index0.ts --no-traps -- "$work/reference"
grep -q '^status.code = 0$' "$work"/rust/app-cases/*.toml
rust-anything app replay "$work"
rust-anything app replay "$work" --build "$work/candidate"
