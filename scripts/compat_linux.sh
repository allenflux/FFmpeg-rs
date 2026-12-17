#!/usr/bin/env bash
# 为 Linux 上已按原版链接的程序单独生成有版本的 GNU 动态库。
# 所有别名共用一份 Rust 状态，绝不能在同一进程中混用两套对象。
set -euo pipefail
cd "$(dirname "$0")/.."
src=${1:-target/release}
out=${2:-target/dist/lib}
[[ $(uname -s) == Linux && -f "$src/libffmpeg_rs.a" ]]
mkdir -p "$out"
tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT
versions=(libavformat:63 libavcodec:63 libavutil:61 libavfilter:12 libavdevice:63 libswscale:10 libswresample:7)
for spec in "${versions[@]}"; do
    lib=${spec%:*}
    echo "${lib^^}_${spec#*:} { global:"
    awk -v lib="$lib" 'NR==FNR{symbols[$1]=1;next} $1==lib && ($2 in symbols){print "  "$2";"}' rust/exports.txt rust/linux-exports.txt
    if [[ $lib == libswresample ]]; then echo 'local: *;'; fi
    echo '};'
done > "$tmp/versions.map"
"${CC:-cc}" -shared -Wl,-soname,libffmpeg_rs.so -Wl,-z,defs,-z,now,-z,relro \
    -Wl,--version-script="$tmp/versions.map" -Wl,--whole-archive "$src/libffmpeg_rs.a" \
    -Wl,--no-whole-archive -lgcc_s -lutil -lrt -lpthread -lm -ldl -lc -o "$tmp/libffmpeg_rs.so"
scripts/exports.sh "$tmp/libffmpeg_rs.so" > "$tmp/actual"
diff -u rust/exports.txt "$tmp/actual"
install -m 755 "$tmp/libffmpeg_rs.so" "$out/"
for spec in "${versions[@]}"; do
    ln -sf libffmpeg_rs.so "$out/${spec%:*}.so"
    ln -sf libffmpeg_rs.so "$out/${spec%:*}.so.${spec#*:}"
done
