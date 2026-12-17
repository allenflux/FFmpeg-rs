# 仅供开发验证的 Linux x86_64 测试包

目录内的 ffmpeg-rs-test.tar.gz 只用于短时间 NVIDIA 硬件自测。它含有合成的 75 帧 640×360 H.264 输入、Rust 单元测试程序和 SHA-256 清单。此包没有部署入口，请勿用它处理业务文件。源码位于同一提交。归档以外的说明文档仍在更新。

```sh
echo '8e49b0785424a6a75511b0e78dd8cb2ae8a5f26c1f83bf21090cf184079095ad  ffmpeg-rs-test.tar.gz' | sha256sum -c -
tar xzf ffmpeg-rs-test.tar.gz
sha256sum -c SHA256SUMS
timeout 75 env FFMPEG_RS_CPU_CORES=1 FFMPEG_RS_MEMORY_MB=512 ./check-lib --ignored cuda_ --test-threads=1 --nocapture
```

输出 a.mp4、b.mp4、c.mp4 应分别可以独立解码为 75 帧 H.264、HEVC、H.264。此处调用库接口，受限环境的 CLI 测试另见 tests/nvidia.sh。
