# 媒体依赖选择

选择独立的 RFF 模块，并关闭 H.264 的默认特性。分别检查 Linux x86_64、aarch64 的普通及构建依赖树。构建无需链接 FFmpeg、OpenH264、x264 或其他原生媒体库。工具链的系统运行时仍然存在。

- [rff-format 的 Demuxer 和 SampleIndex](https://docs.rs/rff-format/0.9.9/rff_format/) 支持按索引读取。MP4 需要区分 AVCC 存储和 Annex B 解码形式。索引也会占用内存，不能只校验输入文件字节数。
- [rff-format-mp4 源码](https://docs.rs/crate/rff-format-mp4/0.9.9/source/src/lib.rs) 描述了时间戳重排和编辑列表。B 帧的解码顺序与显示顺序不同，快速剪切的首尾取决于关键帧。可寻址输出允许直接写出媒体载荷。
- [rff-codec-h264 源码](https://docs.rs/crate/rff-codec-h264/0.3.33/source/src/lib.rs) 将多档 preset 映射为少数几档，crf 与 qp 都会设置量化参数。这里不提供原 x264 的码率控制器。
- [Symphonia](https://docs.rs/symphonia/0.6.1/symphonia/) 用于容器探测。MP4 的音频预卷和轨道编辑需要单独核对。TS 仅抽样首尾，无法保证时间戳不连续时的精确时长。
- [rustix](https://docs.rs/rustix/1.1.6/rustix/) 用来设置 Linux 亲和性和地址空间。内核配额交由部署者设置，程序不写宿主机的 cgroup 文件。
