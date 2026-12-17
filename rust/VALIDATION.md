# 本轮验证与生产差距

目标为 FFmpeg 9.1.git 的 64 位接口，基准提交 a969c0ca8ab42e99afa652baf1b724a241893a39。本轮使用 macOS ARM64、Docker Desktop 的 Linux ARM64 虚拟机和 x86_64 兼容执行环境。未连接业务服务器，未使用真实用户素材。参考 FFmpeg 和 C 客户端只用于离线验证。

## 测试结果

| 检查 | 结果及证据 |
|---|---|
| 构建 | Rust 1.100。macOS 和 x86_64 GNU 目标通过 Clippy 严格检查。Linux ARM64 与 x86_64 分别构建 GNU 动态库及 CLI、musl 静态 CLI。GNU 动态库只依赖系统加载器与运行时 |
| Rust 测试 | macOS 和 Linux ARM64 的 release 测试各 74 项，含 57 项单测、2 项拼接、6 项滤镜、1 项录制回放和 8 项工作流。已将共享分配计数的 GPU 测试纳入隔离，macOS 单测连续运行 30 次通过 |
| rust-anything | [验证脚本](../scripts/verify_migration.sh) 对 5 个数值函数的 1,126 组录制结果全部一致。命令回放为 2 条 ffmpeg、4 条 ffprobe。只覆盖所列用例 |
| 二进制兼容 | [12 个客户端](../scripts/check_abi.sh) 覆盖读包、定位、音视频编解码、内存复用与回调、解析、码流过滤、转换、音频 FIFO、图滤镜和工具函数。ARM64 Linux 上先链接原版动态库，再切到 Rust 库，检查动态依赖路径并立即解析导入。x86_64 在模拟环境直接链接 Rust 兼容库 |
| 上游示例 | [8 个原版示例](../scripts/check_examples.sh) 从原工程直接编译运行，包括 avio_list_dir、avio_read_callback、demux_decode、decode_filter_video、show_metadata、remux、scale_video、resample_audio。示例成功运行不代表输出完全等价 |
| 逐包和逐帧 | MP4 自定义 IO 封装和读回均为 178 包，排空后解码 36 帧，YUV 累计 FNV-1a 为 c18609af。音频队列验证扩容、回绕、窥视与清空 |
| 时长及探测 | [探测差分](../tests/probe_compare.py) 10 个合成样本各 9 条查询，90/90 通过 |
| 封装 | [独立读取测试](../tests/containers.py) 15 个文件，包括 MP4、MKV、TS、FLV、AVI、HLS、DASH、4 种单帧图片、Ogg、FLAC 和纯视频 VP9 WebM。检查独立解码器错误与帧数，音频仅检查能解码，不保证逐采样等价 |
| 边界条件 | [稳定性回归](../tests/stability.py) 8 组通过，包括 VFR、B 帧、旋转、中文章节、MKV 与 TS、4K 单帧复制、128 MiB 预算提前拒绝 4K 转码、30 分钟低帧率视频尾部剪切、5 个异常输入和双任务并发 |
| Linux 限额 | [并发脚本](../tests/server_limits.py) 在 1 核、256 MiB、零额外交换、只读根和禁网容器中同时启动 4 个任务。每个任务输入 256×144、25 fps、100 帧，传入 -threads 64。亲和性均为 1 核，地址空间软硬上限均为 256 MiB，输出各 4 秒。一次采样的组内峰值 34.5 MiB，OOM 与 oom_kill 无增长。该峰值只适用于这一轮输入 |
| 无显卡检查 | x86_64 GNU 构建列出 cuda。缺少驱动时显式硬解失败。GPU 模式请求 128 MiB 上限时拒绝实际为 256 MiB 的组。校验了无效设备引用、负步长和 CPU 路径拒绝显存指针 |

## 已知差异和未验证项

- [Linux 导出表](linux-exports.txt) 中 469/1,140 个符号有同名导出，仍缺 [671 个](missing-exports.txt)。此比例不是行为覆盖率。libavdevice 只提供版本和构建信息。未实现完整设备采集、任意 AVOption、全部滤镜、协议、编码器和公开结构语义。不能用来覆盖其他主版本。
- 未排空的 resample_audio 示例输出比参考结果少 13 个三声道采样帧。decode_filter_video 示例没有显式排空解码器，实测渲染 30/36 帧。独立的 abi_decode 客户端执行排空后取得 36 帧。
- 样片上，原版读取 VP9 与 Opus 混合 WebM 时报告 Opus 包头错误，即使进程返回成功也不能认定通过。15 项封装回归中的 WebM 只验证视频。实验性 DASH 经绝对路径打开可以完整读出 36 帧视频，音频读到 136 帧，普通 MP4 对照为 141 帧。尚未确认分片边界、预卷和尾部的跨播放器兼容性。建议保留原生产路径。
- H.264 编码实现与 x264 存在差异，未建立画质、码率、吞吐等价基线。流复制的边界与原版存在毫秒级差异。TS 的时长估算、复杂编辑列表和损坏码流需要实际样本验证。
- 当前环境没有可用 NVIDIA 显卡，未验证真实 NVENC、NVDEC、显存稳定性或并发会话。[实机脚本](../tests/nvidia.sh) 要求受限 Linux x86_64 GNU 工作进程、驱动、Rust 工具链和独立参考解码器。
- 未做完整 FATE、持续模糊测试、生产网络协议互通、真实业务回放、原生 x86_64 多小时压力测试与故障恢复演练。通过本轮测试允许作为开发版本公开，不能作为全量切换依据。

## 复测资源限制

在构建了 target/release 两个程序的专用 Linux 测试容器内运行以下命令。容器需设置 1 CPU、256 MiB 内存和零额外交换。脚本检查实际的 /proc 与 cgroup v2 文件。

```sh
python3 tests/server_limits.py
```

在独立的 NVIDIA 测试环境中按服务器预算设置 FFMPEG_RS_CPU_CORES 与 FFMPEG_RS_MEMORY_MB。CPU 和内存硬上限不能超过这两个值。

```sh
REFERENCE_FFMPEG=/opt/reference/bin/ffmpeg REFERENCE_FFPROBE=/opt/reference/bin/ffprobe tests/nvidia.sh
```
