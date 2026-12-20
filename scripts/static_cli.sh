#!/usr/bin/env bash
# Linux CLI 静态发行包。目标标准库由 rustup 预装，链接使用 Rust 自带的 LLD。
set -euo pipefail
cd "$(dirname "$0")/.."
export CARGO_TARGET_DIR="$PWD/target"
for arch in "$@"; do
    case "$arch" in
        aarch64|x86_64) ;;
        *) echo "只支持 aarch64 和 x86_64" >&2; exit 1 ;;
    esac
    target="$arch-unknown-linux-musl"
    export CARGO_TARGET_X86_64_UNKNOWN_LINUX_MUSL_LINKER=rust-lld
    export CARGO_TARGET_AARCH64_UNKNOWN_LINUX_MUSL_LINKER=rust-lld
    cargo build --locked --release --target "$target" -j "${JOBS:-2}" --bins
    dir="target/ffmpeg-rs-linux-$arch"
    mkdir -p "$dir"
    cp "target/$target/release/ffmpeg" "target/$target/release/ffprobe" COPYING.LGPLv2.1 "$dir/"
    for file in README.md NOTICE; do if test -f "$file"; then cp "$file" "$dir/"; fi; done
    cp src/aac-compat/LICENSE "$dir"/LICENSE.aac-compat
    cp src/aac-compat/NOTICE "$dir"/NOTICE.aac-compat
    if test -f rust/MAP.md; then
        mkdir -p "$dir/rust"
        cp rust/MAP.md rust/FATE.md rust/fate-results.tsv rust/VALIDATION.md rust/ENDURANCE.md rust/SERVICE.md rust/service-recheck.json rust/UHD.md rust/uhd-results.json rust/UHD-MATRIX.md rust/uhd-matrix.json rust/uhd-4k.json rust/unreferenced-client-symbols.txt rust/exports.txt "$dir/rust/"
    fi
    tar -czf "$dir.tar.gz" -C target "ffmpeg-rs-linux-$arch"
done
