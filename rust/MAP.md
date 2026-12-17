# FFmpeg 9.1.git 迁移记录

基准为 FFmpeg 提交 `a969c0ca8ab42e99afa652baf1b724a241893a39`。本版实现四类本地媒体任务的常用调用。原项目没有被改写或接入生产构建。未提供上层源码、原调用参数和实际媒体样本，无法保证已有服务可以不经验证直接替换。

## 范围和证据

| 原接口或功能 | Rust 实现 | 已验证的范围 |
|---|---|---|
| libavutil 数值和内存 | [数值函数](avutil/src/port.rs)、[分配器](../src/avutil.rs)、[字典](../src/dict.rs) | 5 个函数的 1,126 条录制用例，字典转义、内存溢出、重分配失败与释放 |
| libavformat、libavcodec | [输入和包](../src/avformat.rs)、[定位](../src/avformat/seek.rs)、[解码](../src/avformat/decoder.rs) | 使用原头文件编译客户端，测试读包、索引定位、H.264 解码、排空和释放。完整名称见 [导出表](exports.txt) |
| ffmpeg | [参数](../src/options.rs)、[管线](../src/media.rs)、[视频](../src/video.rs)、[音频](../src/audio.rs)、[索引](../src/index.rs) | [命令行回归](../tests/workflows.rs)覆盖转码、剪切、音轨、非法配置、失败后保留旧输出。两条 AAC 提取命令与原版逐字节比对 |
| ffprobe | [探测](../src/probe.rs) | [对照脚本](../tests/probe_compare.py)在 10 个样本上执行 90 条常用查询 |
| 服务器配额 | [限额](../src/limits.rs)、[容器](../compose.yaml)、[服务组](../deploy/ffmpeg.slice) | [并发验证](../tests/server_limits.py)在单个 cgroup v2 内运行四个任务，检查 CPU 亲和性、地址空间、输出时长和 OOM 计数 |

## Linux ABI 基准

| 库 | 同名导出 | 基准 |
|---|---:|---:|
| libavutil | 224 | 639 |
| libavcodec | 82 | 196 |
| libavformat | 73 | 158 |
| libavfilter | 50 | 69 |
| libavdevice | 3 | 15 |
| libswresample | 14 | 23 |
| libswscale | 23 | 40 |
| 合计 | 469 | 1140 |

基准取自本次 Linux 原版动态库，包括 46 个 avpriv_ 私有符号和数据符号。不同配置的实际导出表可能不同。详见 [缺口清单](missing-exports.txt) 和 [验证边界](VALIDATION.md)。

- [封装与自定义 AVIO](../src/avformat/output.rs) 支持分配输出、建流、写头、交错写包、写尾。[AVIO](../src/avformat/avio.rs) 支持本地文件、动态内存与用户回调。
- [编解码接口](../src/avformat/decoder.rs) 包含帧、缓冲、侧数据、部分音视频编解码，以及增量解析和码流过滤。
- [像素和采样转换](../src/convert.rs) 与 [音频 FIFO](../src/audio_fifo.rs) 供原版接口调用。[视频滤镜](../src/filtergraph.rs) 共用命令行和图接口。
- [CUDA 设备](../src/gpu/device.rs)、[帧池](../src/gpu/frames.rs)、[NVENC](../src/gpu/nvenc.rs) 和 [NVDEC](../src/gpu/cuvid.rs) 的真机验收待完成。
- [文件输入](../src/source.rs) 实施落盘上限。[拼接](../src/media/concat.rs) 一次打开一个片段。[HLS](../src/media/hls.rs) 在连续片段间保留传输流计数器。

## rust-anything 记录

使用 rust-anything 3.3.0 的整项目分析。工具识别约 150 万行、3,599 个源文件和 3,566 个迁移单元，报告了 2,233 个解析错误。宏、汇编和条件编译会影响扫描，结果只能用于安排工作。

[复测脚本](../scripts/verify_migration.sh)从基准提取 av_size_mult、av_gcd、av_rescale_rnd、av_rescale 和 av_compare_mod，保留必要宏，把 AVRounding 枚举参数映射为 int。执行 bridge、record、build、diff、bench、shadow 和 gate，五个函数的 gate 已通过。生成的 shadow 对照代码只留在构建目录，未放入服务进程运行。另以 app record 和 app replay 比较 4 条 ffprobe 与 2 条 ffmpeg 命令。其余模块由独立测试覆盖，未通过整套 FFmpeg 的 gate 或 FATE。

一次本地微基准中五个函数速度比的几何平均为 1.42，av_size_mult 为 0.68，av_compare_mod 为 0.89。后两项慢于原版，单次纳秒级测量的波动较大。这个结果不能用来推算转码吞吐量。

## 切片和解码差异

- 测试样片为 160×96、12 fps 的 3 秒 H.264/AAC。读取 178 个包。解码 36 帧的 YUV 累计 FNV-1a 为 c18609af。另一段 1280×720、24 fps 的 5 秒合成样片为 120 帧，结果为 165e4a69。两次均与原版客户端一致。
- 从 0.5 秒开始重编码 1 秒，缩放后为 80×48，音视频均为 1 秒。对同一输入使用输入侧 -ss 和 -c copy，输出包含 20 个视频包和 72 个音频包。实测封装时长约 1.166016 秒，原版约 1.166667 秒。输出侧 -ss 的音频首包时间也可能相差约 12 毫秒。
- 带索引的普通 MP4 在输入侧 -ss 可以从关键帧开始读。对 2.25 秒处的半秒片段，快速定位和顺序解码得到完全相同的 Y4M 视频和 24,000 个单声道 PCM 采样，采样值最多相差一个最低有效位。复杂编辑列表和未验证的解码器保留顺序读取。
- C 调用仅支持导出表列出的函数和部分参数，按 FFmpeg 9.1.git 的 64 位布局验证。定位使用时间戳，不支持按字节或帧号定位。调用者需要在定位后刷新已打开的解码器。同一对象不能跨实现创建和释放。

## 生产验证缺口

本次使用合成样本和受限的本地 Linux 容器。实际业务文件、长时间高码率视频、4K 连续转码、多实例的总吞吐、不同码率的画质、崩溃恢复及长期内存走势尚未确认。准备上线时应在独立的工作进程组中回放真实参数和素材，核对导出符号、返回码、音画同步、分位耗时、memory.peak 和 memory.events。单个进程的内存预算不等同于整组限额。其他限制和部署方法见 [项目说明](../README.md)。
