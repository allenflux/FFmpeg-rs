#!/usr/bin/env bash
# 从指定的原版源码提取纯函数。参考 C、桥接工程和录制均不打入产品。
set -euo pipefail
src=$(cd "${1:?请提供原版 FFmpeg 源码目录}" && pwd)
cd "$(dirname "$0")/.."
mkdir -p target
work=$(mktemp -d "$PWD/target/access.XXXXXXXX")
unit="$work/rust/access-rs"
{
    printf '#include <stddef.h>\n#include <string.h>\n'
    sed -n '/^int av_match_list(/,/^}/p' "$src/libavutil/avstring.c"
} > "$work/access.c"
rust-anything bridge "$work" access.c -o "$unit"
cat > "$work/inputs.jsonl" <<'CASES'
{"fn":"av_match_list","args":["file","pipe,file",44]}
{"fn":"av_match_list","args":["pipe","file",44]}
{"fn":"av_match_list","args":["file","ALL",44]}
{"fn":"av_match_list","args":["file","FILE",44]}
{"fn":"av_match_list","args":["file","-file",44]}
{"fn":"av_match_list","args":["file"," file",44]}
{"fn":"av_match_list","args":["file","file2",44]}
{"fn":"av_match_list","args":["matroska,webm","mov,webm",44]}
{"fn":"av_match_list","args":["mov,mp4,m4a,3gp,3g2,mj2","mp4",44]}
{"fn":"av_match_list","args":["mp4","m",44]}
{"fn":"av_match_list","args":["tcp","udp,,tcp,",44]}
{"fn":"av_match_list","args":["a:b:c","c:d",58]}
CASES
rust-anything record "$unit" --count 250 --inputs "$work/inputs.jsonl"
cp rust/access/src/port.rs "$unit/src/"
rust-anything build "$unit"
rust-anything diff "$unit"
rust-anything bench "$unit"
rust-anything shadow "$unit"
rust-anything gate "$unit"
