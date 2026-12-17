#!/usr/bin/env bash
# 从原版抽取纯计算函数，独立录制并核对编译后的移植结果。
set -euo pipefail
cd "$(dirname "$0")/.."
mkdir -p target
work=$(mktemp -d "$PWD/target/timecode.XXXXXXXX")
unit="$work/reference"
mkdir -p "$work/source"
sed -n '/^int av_timecode_adjust_ntsc_framenum2(/,/^}/p' "$1/libavutil/timecode.c" > "$work/source/timecode.c"
rust-anything bridge "$work/source" timecode.c -o "$unit"
rust-anything record "$unit" --count 256
cp rust/timecode/src/port.rs "$unit/src/"
for step in build diff bench shadow gate; do rust-anything "$step" "$unit"; done
