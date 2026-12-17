# 本轮验收记录与生产差距

**当前适合隔离回放和开发验证，尚不能全量替换生产 FFmpeg。** 比较基准为 FFmpeg 9.1.git 的 `a969c0ca8ab42e99afa652baf1b724a241893a39`，使用 64 位接口与合成媒体。下文区分了静态核对、真实调用和硬件结果。

## 构建与接口

| 检查 | 本轮结果 |
|---|---|
| 依赖与构建 | Rust 1.100。macOS ARM64 和 Linux x86_64 GNU 目标通过严格 Clippy。Linux ARM64 和 x86_64 均构建 GNU 共享库与 CLI、musl 静态 CLI。GNU 运行时仍需要操作系统库，GPU 功能需要 NVIDIA 驱动。参考 FFmpeg、C 客户端和独立解码器只用于验证 |
| Rust 测试 | macOS ARM64 与 Linux ARM64 各 94 项 release 测试，包括 73 项单测、2 项拼接、10 项滤镜、1 项录制回放、8 项工作流。真机 x86_64 的独立测试构建另见下文 |
| rust-anything | [数值函数](../scripts/verify_migration.sh) 1,126/1,126，[NTSC 时间码](../scripts/verify_timecode.sh) 154/154。两者均通过 gate。另有 2 条 ffmpeg、4 条 ffprobe 和 [25 组 C 客户端](../scripts/verify_abi_migration.sh)的进程回放 |
| Linux 导出 | [原清单](linux-exports.txt) 1,140 个符号，其中 16 个为数据对象。两种架构均用 [readelf 检查](../scripts/check_elf_abi.py)对比固定 ARM64 原版基准的名称、默认版本、类型、绑定、可见性、对象大小和库别名。修复了 6 个版本字符串的长度差异 |
| 预链接程序 | [38 个 C 客户端](../scripts/check_abi.sh)在 Linux ARM64 先链接原版动态库，再切换到 Rust 库，检查依赖路径并立即解析导入。macOS 和模拟执行的 Linux x86_64 直接链接 Rust 接口。覆盖的调用见[迁移记录](MAP.md) |
| 上游示例 | [8 个原版示例](../scripts/check_examples.sh)执行成功，覆盖文件与目录、读取、解封装、解码、滤镜、元数据、重封装、缩放与重采样。示例运行成功只能验证其特定路径 |
| 并发与生命周期 | 消息队列按序传递 4,096 项，覆盖队满、错误唤醒、清空和释放。执行器测试检查回调内递交、优先顺序以及 1,552 次分片回调。另测帧与包引用、对象池、线程本地数据和分配失败 |

## 媒体和资源

- [探测差分](../tests/probe_compare.py)在 10 个样本执行 90 次对照，全部通过。自定义 IO 封装及读回为 178 个包，排空后解码 36 帧，YUV 累计 FNV-1a 为 `c18609af`。原版 `decode_filter_video` 示例未显式排空，曾观察到 30/36 帧。
- [图滤镜](../tests/filters.rs)覆盖分支、叠加、四画面拼接、时间条件、颜色与模糊、非法参数和预算拒绝。[C 图接口](../tests/abi_graph.c)覆盖分段构造、动态及定时命令、PCM 音量和排空。
- 原版 `resample_audio.c` 在本机输出 2,647,314 字节，与参考 PCM 的 SHA-256 均为 `be17c9198e42dc5d4df36ed35810262ad1641f371da4f0b50fa8a7e5cb805263`。单一样片的结果不能外推到所有滤波参数、采样格式和声道布局。
- [容器测试](../tests/containers.py)覆盖 MP4、MKV、TS、FLV、AVI、HLS、DASH、单帧图片、Ogg、FLAC、VP9 和 Opus。1 秒的混合 WebM 含 12 帧视频、51 包音频，解码为 48,000 个采样点。脉冲测试检查首、中、尾位置。FFmpeg 8.0 的 Opus 解析器对原生对照也会在文件尾报错。脚本先确认复现，再额外关闭该解析器复查。目标 9.1.git 独立解码无此诊断。
- DASH 按片写入，3 个 AAC 片段合并后 142 包的时间戳、时长和散列与源一致，尾包 640 个采样点。连续解码得到 141 帧，音频和视频的解码散列均一致。**FFmpeg 8.0 直接读取 MPD 仍只取得 136 个音频帧**，同版本原生封装取得 135 帧。不要据此认定不同播放器读取清单时均能无缝衔接。
- [稳定性回归](../tests/stability.py)通过 8 组，覆盖可变帧率、B 帧、旋转、中文章节、多种容器、4K 单帧复制、128 MiB 下拒绝超预算 4K 转码、30 分钟低帧率视频尾部定位、异常输入和并发任务。
- [cgroup v2 回归](../tests/server_limits.py)在 1 核、256 MiB、零额外交换、只读根和禁网的 Linux 容器中同时启动 4 个任务。每路输入 256×144、25 fps、100 帧，传入 `-threads 64` 后实际亲和性仍为 1 核，进程地址空间上限均为 256 MiB，输出各 4 秒。追加连续 10 轮共 40 个独立任务，组内采样峰值介于 34.4 与 40.4 MiB，`oom` 和 `oom_kill` 无增长。GPU 模式也会拒绝内存硬上限高于配置的组。这里只测了合成负载，不能当作容量承诺。

## RTX 5090 独立实测

使用 Linux x86_64、驱动 580.105.08、640×360、25 fps、75 帧 H.264 合成输入。测试容器没有 CPU 硬配额。单独调用 Rust 库测试，使用单核亲和性、低优先级、内部预算与超时。没有放宽生产 CLI 的 cgroup 要求。

| 项目 | 结果 |
|---|---|
| 常规单测 | [实机测试构建](https://github.com/allenflux/FFmpeg-rs/commit/2f646818cf35b5afcc6bfac78b8a8e3377b2ac5c) 74 项通过，另 4 项硬件相关测试单独执行。后续补充的 LZO 截断测试不在该二进制中 |
| CUDA NV12 | 64×32 帧上传、引用转移、释放原引用、下载和逐行字节核对。连续 10 次通过，测试前后整卡显存均为 748 MiB，结束时编码会话为 0 |
| 自动回退 | `-hwaccel auto` 在能力查询失败时改用软件解码，Rust H.264 编码。单核、256 MiB 内部预算下连续 12 个独立进程共 900 帧，输出 SHA-256 全部一致。PyAV 19.1.0 检查每个 PTS 和损坏标记，单片 3 秒。子进程最大 RSS 为 114,636 KiB，整组约 8.67 秒，包含独立解码时间 |
| NVENC 与 NVDEC | **两项正向验收未通过**。显式硬编返回 `NV_ENC_ERR_UNSUPPORTED_DEVICE (2)`，硬解预检返回 `CUDA_ERROR_NO_DEVICE (100)`。独立 libavcodec 也无法打开 H.264 和 HEVC 硬件会话。失败未发布半成品。容器只列出 `compute,utility`，缺少 [NVIDIA 视频能力](https://docs.nvidia.com/datacenter/cloud-native/container-toolkit/latest/docker-specialized.html)。还需在已启用视频引擎的机器复验 |

## 生产替换前仍需验证

1. 动态库别名共用一个 SONAME。导出表无法验证函数参数、结构字段偏移、对象所有权、可变参数、插件和行为。其他主版本、构建选项和实际调用方都要独立核对。不要跨实现释放对象或覆盖全局库。
2. 未覆盖全部滤镜、输入协议、设备采集、编码后端、字幕渲染、10 位滤镜图和任意多路动态输入。转码质量、码率控制和速度不能等同于 x264。流复制剪切边界仍有毫秒级差异。部分固定点变换、步长和取整尚未逐位等价。
3. 线程数受预算约束。消息队列即使没有析构回调也会清空并通知写端。LZO 末尾标志缺失时明确报错，不把补零当作有效数据。在 20,000 个随机短输入中，2 个截断输入被原版按零填充接受，Rust 返回输入耗尽。两类名称匹配函数另各比对 116,281 组，结果一致。
4. GPU 图仍在主机和设备间搬运帧。帧池预算不能限制驱动所有显存。尚未完成硬件编码、硬解码与并发会话正向验收。未做完整 FATE、持续模糊测试、真实业务回放、高码率长时间并发、故障恢复和画质验收。

## 复测

在带实际硬限制的独立工作容器内执行。首项要求 1 核和 256 MiB。GPU 项要求 Linux x86_64 GNU、NVIDIA 视频驱动、Rust 工具链、Python 3 和独立参考解码器。按容器实际限额配置 `FFMPEG_RS_CPU_CORES` 与 `FFMPEG_RS_MEMORY_MB`。

```sh
python3 tests/server_limits.py
REFERENCE_FFMPEG=/opt/reference/bin/ffmpeg REFERENCE_FFPROBE=/opt/reference/bin/ffprobe tests/nvidia.sh
```

完整构建、探测和 ABI 验证命令见[项目说明](../README.md)及[迁移记录](MAP.md)。
