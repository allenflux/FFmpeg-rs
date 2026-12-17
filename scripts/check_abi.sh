#!/usr/bin/env bash
# 第一参数是原版安装头目录，第二参数可传原版动态库目录，验证预链接的客户端。
set -euo pipefail
cd "$(dirname "$0")/.."
include=${1:?请提供原版 make install 安装的 include 目录}
lib=${LIBDIR:-"$PWD/target/dist/lib"}
linkdir=${2:-$lib}
flags=(-O1)
case "$(uname -s)" in
    Linux) suffix=so; flags+=("-Wl,-rpath-link,$linkdir") ;;
    Darwin) suffix=dylib; test "$linkdir" = "$lib" || exit 2 ;;
esac
scripts/exports.sh "$lib/libffmpeg_rs.$suffix" > target/abi_exports.txt
diff -u rust/exports.txt target/abi_exports.txt
python3 scripts/abi_coverage.py --require-complete
if [[ "$suffix" == so && "$linkdir" != "$lib" ]]; then
    python3 scripts/check_elf_abi.py "$linkdir" "$lib"
fi
for source in tests/abi_*.c; do
    test="target/$(basename "$source" .c)"
    echo "$test"
    "${CC:-cc}" -pthread -std=c11 -I"$include" "$source" -L"$linkdir" -Wl,-rpath,"$linkdir" "${flags[@]}" \
        -lavdevice -lavfilter -lavformat -lavcodec -lswscale -lswresample -lavutil -lm -o "$test"
    if [[ "$suffix" == so && "$linkdir" != "$lib" && -z ${LOADER:-} ]]; then
        # 如果某个别名缺失，不能让加载器无声回落到原版库。
        LD_LIBRARY_PATH="$lib" ldd "$test" > "$test.ldd"
        awk -v dir="$lib/" '/lib(av|sw).*\.so/ && index($3,dir)!=1 {print; exit 1}' "$test.ldd"
    fi
    if [[ -n ${LOADER:-} ]]; then
        run=("$LOADER" --library-path "$lib:$(dirname "$LOADER")" "$test")
    else
        run=("$test")
    fi
    LD_BIND_NOW=1 LD_LIBRARY_PATH="$lib" "${run[@]}" tests/fixtures/av.mp4
    if [[ "$source" == tests/abi_mux.c ]]; then
        LD_BIND_NOW=1 LD_LIBRARY_PATH="$lib" "${run[@]}" tests/fixtures/av.mp4 --small-pipe
    fi
done
