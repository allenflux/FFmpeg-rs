#!/usr/bin/env bash
# 仅用于开发期差分。C 参考源码和 rust-anything 生成的胶水都只写到 target。
set -euo pipefail
cd "$(dirname "$0")/.."
root=$PWD
source_dir=${1:?请提供原 FFmpeg 源码根目录}
bin_dir=${2:?请提供原版 ffmpeg 和 ffprobe 所在的 bin 目录}
source_dir=$(cd "$source_dir" && pwd)
bin_dir=$(cd "$bin_dir" && pwd)
cargo build --locked --release
work=$(mktemp -d "$root/target/compare.XXXXXXXX")
echo "临时对照目录 $work"
ref="$work/reference"
unit="$ref/rust/avutil-rs"
mkdir -p "$ref"
# 只保留目标函数所用的宏，避免引入不相关的配置头和平台汇编。
cat > "$ref/util.c" <<'HEADER'
#include <stddef.h>
#include <stdint.h>
#include <errno.h>
#include <limits.h>
#define AVERROR(e) (-(e))
#define AV_GCC_VERSION_AT_LEAST(x,y) 1
#define AV_HAS_BUILTIN(x) 1
#define FFMIN(a,b) ((a) < (b) ? (a) : (b))
#define FFMAX(a,b) ((a) > (b) ? (a) : (b))
#define ff_ctzll __builtin_ctzll
#define FFSWAP(T,a,b) do { T tmp=a; a=b; b=tmp; } while(0)
#define AV_ROUND_PASS_MINMAX 8192
#define AV_ROUND_NEAR_INF 5
#define AV_ROUND_DOWN 2
#define av_assert2(x)
#include <stdlib.h>
HEADER
sed -n '/^static int size_mult(/,/^}/p; /^int av_size_mult(/,/^}/p' "$source_dir/libavutil/mem.c" >> "$ref/util.c"
sed -n '/^int64_t av_gcd(/,/^}/p; /^int64_t av_rescale_rnd(/,/^}/p; /^int64_t av_rescale(/,/^}/p; /^int64_t av_compare_mod(/,/^}/p' "$source_dir/libavutil/mathematics.c" | sed 's/enum AVRounding rnd/int rnd/' >> "$ref/util.c"
# 两个入口都使用原版 fast-clz 配置，零参数先与 1 做按位或。
sed -n '/define ff_log2(x)/p; /define ff_log2_16bit av_log2/p' "$source_dir/libavutil/intmath.h" >> "$ref/util.c"
sed -n '/^int av_log2(/,/^}/p; /^int av_log2_16bit(/,/^}/p' "$source_dir/libavutil/intmath.c" >> "$ref/util.c"
rust-anything bridge "$ref" util.c -o "$unit"
rust-anything record "$unit" --count 220
cp rust/avutil/src/port.rs "$unit/src/"
rust-anything build "$unit"
rust-anything diff "$unit"
rust-anything bench "$unit"
rust-anything shadow "$unit"
rust-anything gate "$unit"
for program in ffmpeg ffprobe; do
    here="$work/$program"
    mkdir -p "$here"
    cp tests/fixtures/av.mp4 "$here/in.mp4"
    rust-anything app record "$here" --name "$program" --inputs "$root/rust/playback/$program.jsonl" --fresh in.mp4 --no-traps -- "$bin_dir/$program"
    # 如果录制时没找到测试文件，失败结果也可能对得上，必须检查成功状态。
    for c in "$here"/rust/app-cases/*.toml; do grep -q '^status.code = 0$' "$c"; done
    rust-anything app replay "$here"
    rust-anything app replay "$here" --build "$root/target/release/$program"
done
