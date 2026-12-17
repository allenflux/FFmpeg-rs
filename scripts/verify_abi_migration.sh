#!/usr/bin/env bash
# rust-anything 不直接录制跨调用的裸指针，使用同一份 C 客户端把状态转换变为可重放输出。
# 参数依次是原版安装目录和可选的测试名列表。生成文件只写入 target。
set -euo pipefail
cd "$(dirname "$0")/.."
root=$PWD
baseline=$(cd "$1" && pwd)
shift
mkdir -p target
work=$(mktemp -d "$root/target/abi-migration.XXXXXXXX")
echo "临时对照目录 $work"
if [[ $# == 0 ]]; then
    # 新增客户端默认参加双跑。专用 H.264 编码器和无效硬件句柄拒绝测试只交给 check_abi。
    for source in tests/abi_*.c; do
        case "$source" in tests/abi_encode.c|tests/abi_hwframe.c) continue;; esac
        name=${source#tests/abi_}
        set -- "$@" "${name%.c}"
    done
fi
for test in "$@"; do
    here="$work/$test"
    mkdir -p "$here"
    cp tests/fixtures/av.mp4 "$here/in.mp4"
    source="tests/abi_$test.c"
    flags=(-O1 -std=c11 -I"$baseline/include" "$source" -pthread)
    cc "${flags[@]}" -L"$baseline/lib" -Wl,-rpath,"$baseline/lib" \
        -lavdevice -lavfilter -lavformat -lavcodec -lswscale -lswresample -lavutil -lm -o "$here/original"
    cc "${flags[@]}" -Ltarget/release -Wl,-rpath,"$root/target/release" -lffmpeg_rs -lm -o "$here/candidate"
    echo "{\"name\":\"$test\",\"args\":[\"in.mp4\"]}" >"$here/cases.jsonl"
    # macOS 的原版库安装名依赖本地路径。只在原版程序中调整查找路径。
    printf '#!/bin/sh\nexport DYLD_LIBRARY_PATH="%s/lib" LD_LIBRARY_PATH="%s/lib"\nexec "%s/original" "$@"\n' "$baseline" "$baseline" "$here" > "$here/reference"
    chmod +x "$here/reference"
    rust-anything app record "$here" --name "$test" --inputs "$here/cases.jsonl" --fresh in.mp4 --no-traps -- "$here/reference"
    for c in "$here"/rust/app-cases/*.toml; do
        if ! grep -q '^status.code = 0$' "$c"; then
            echo "原版客户端未正常退出 $test" >&2
            exit 1
        fi
    done
    rust-anything app replay "$here"
    rust-anything app replay "$here" --build "$here/candidate"
    echo "PASS $test"
done
