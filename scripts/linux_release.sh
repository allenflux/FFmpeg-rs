#!/usr/bin/env bash
# 默认打包当前 CPU。跨架构时设置 CC、NM、READELF 与 Cargo 目标链接器。
set -euo pipefail
cd "$(dirname "$0")/.."
arch=${1:-$(uname -m)}
case "$arch" in x86_64|aarch64) ;; *) exit 2;; esac
target="$arch-unknown-linux-gnu"
export CARGO_TARGET_DIR="$PWD/target"
src="target/$target/release"
dist="target/gnu-$arch"
mkdir -p "$dist"/{bin,lib,scripts,rust} target/dist/linux
cargo build --release --locked --target "$target" -j "${JOBS:-2}"
scripts/compat_linux.sh "$src" "$dist/lib"
cp "$src/ffmpeg" "$src/ffprobe" "$dist/bin/"
cp NOTICE COPYING.LGPLv2.1 README.md "$dist/"
cp src/aac-compat/LICENSE "$dist"/LICENSE.aac-compat
cp src/aac-compat/NOTICE "$dist"/NOTICE.aac-compat
cp rust/{exports.txt,linux-exports.txt,missing-exports.txt,MAP.md,FATE.md,fate-results.tsv,VALIDATION.md,ENDURANCE.md,SERVICE.md,service-recheck.json,UHD.md,uhd-results.json,UHD-MATRIX.md,uhd-matrix.json,uhd-4k.json,unreferenced-client-symbols.txt} "$dist/rust/"
cp scripts/{check_imports.sh,abi_coverage.py,check_elf_abi.py} "$dist/scripts/"
for f in "$dist"/bin/* "$dist"/lib/libffmpeg_rs.so; do
    "${READELF:-readelf}" -d "$f" > "$src/$(basename "$f").dynamic"
    if grep NEEDED "$src/$(basename "$f").dynamic" | grep -Ev 'lib(c|m|gcc_s|pthread|dl|rt)\.so\.|ld-linux-'; then
        echo "检测到额外的动态库依赖 $f" >&2; exit 1
    fi
done
tar -czf "target/dist/linux/ffmpeg-rs-lib-linux-$arch.tar.gz" -C "$dist" lib COPYING.LGPLv2.1 NOTICE NOTICE.aac-compat LICENSE.aac-compat README.md rust scripts
tar -czf "target/dist/linux/ffmpeg-rs-gnu-linux-$arch.tar.gz" -C "$dist" bin lib COPYING.LGPLv2.1 NOTICE NOTICE.aac-compat LICENSE.aac-compat README.md rust scripts
scripts/static_cli.sh "$arch"
cp "target/ffmpeg-rs-linux-$arch.tar.gz" target/dist/linux/
