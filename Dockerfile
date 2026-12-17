# 只构建 Rust 命令行程序，最终镜像没有 shell、系统 FFmpeg 或动态运行库。
FROM rust:1.100-bookworm AS build
WORKDIR /build
COPY Cargo.toml Cargo.lock build.rs COPYING.LGPLv2.1 NOTICE README.md ./
COPY src/ src/
COPY rust/avutil/src/ rust/avutil/src/
COPY rust/timecode/src/ rust/timecode/src/
COPY scripts/static_cli.sh scripts/static_cli.sh
RUN arch="$(uname -m)" && rustup target add "$arch-unknown-linux-musl" \
    && scripts/static_cli.sh "$arch" && mv "target/ffmpeg-rs-linux-$arch" /release

FROM scratch
COPY --from=build /etc/ssl/certs/ca-certificates.crt /etc/ssl/certs/ca-certificates.crt
COPY --from=build /release/ /opt/ffmpeg-rs/
ENV PATH=/opt/ffmpeg-rs FFMPEG_RS_REQUIRE_CGROUP=1 FFMPEG_RS_CPU_CORES=2 FFMPEG_RS_MEMORY_MB=1024
USER 65532:65532
WORKDIR /work
ENTRYPOINT ["/opt/ffmpeg-rs/ffmpeg"]
CMD ["-version"]
