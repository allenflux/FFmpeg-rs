#!/usr/bin/env bash
# 只打包到项目 target/dist，不修改 PATH 或覆盖系统安装的 FFmpeg。
set -euo pipefail
cd "$(dirname "$0")/.."
case "$(uname -s)" in
    Linux) suffix=so ;;
    Darwin) suffix=dylib ;;
    *) echo "只支持 Linux 和 macOS" >&2; exit 1 ;;
esac
export CARGO_TARGET_DIR="$PWD/target"
cargo build --release --locked -j "${JOBS:-2}"
mkdir -p target/dist/{lib,bin}
cp target/release/{ffmpeg,ffprobe} target/dist/bin/
cp "target/release/libffmpeg_rs.$suffix" target/dist/lib/
cp COPYING.LGPLv2.1 NOTICE README.md target/dist/
cp src/aac-compat/LICENSE target/dist/LICENSE.aac-compat
cp src/aac-compat/NOTICE target/dist/NOTICE.aac-compat
mkdir -p target/dist/rust target/dist/scripts
cp scripts/abi_coverage.py scripts/check_elf_abi.py scripts/check_imports.sh target/dist/scripts/
cp rust/MAP.md rust/FATE.md rust/fate-results.tsv rust/VALIDATION.md rust/ENDURANCE.md rust/SERVICE.md rust/service-recheck.json rust/UHD.md rust/uhd-results.json rust/UHD-MATRIX.md rust/uhd-matrix.json rust/uhd-4k.json rust/unreferenced-client-symbols.txt rust/exports.txt rust/linux-exports.txt rust/missing-exports.txt target/dist/rust/
for name in avcodec avformat avutil avdevice avfilter swscale swresample; do
    ln -sf "libffmpeg_rs.$suffix" "target/dist/lib/lib$name.$suffix"
done
if [[ "$suffix" = so ]]; then
    scripts/compat_linux.sh
    mkdir -p target/dist/linux
    tar -czf "target/dist/linux/ffmpeg-rs-lib-linux-$(uname -m).tar.gz" \
        -C target/dist lib COPYING.LGPLv2.1 NOTICE NOTICE.aac-compat LICENSE.aac-compat README.md rust scripts
fi
