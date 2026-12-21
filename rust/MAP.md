# FFmpeg 9.1.git 迁移记录

本轮验收未通过。暂不建议替换生产环境 FFmpeg。[多种长度及噪声的 4K 压测](UHD-MATRIX.md)列出单核 512 MiB 限制下的超时和内存峰值。

[压缩服务回归](SERVICE.md)覆盖输入限制、输出大小控制、HEVC 帧率、High 10、60 FPS 码率与超时清理。Java 与命令行的 10 份压缩产物校验值逐一相同。[多路高噪声 4K 实验](UHD.md)记录了编码优化、单核调度、原有 CPU 绑定和时限。

以 `df2665e` 为基准，`d36607a` 增加 211 个纯 Rust 路径的 FATE 通过项，累计 3,991 项，剩余 2,900 项。原有通过项无回退。新增单轨视频编解码、图像序列与 APNG、视频合成、lavfi 统计、音频时基与标签处理。12 秒高噪声 4K 的四路诊断单进程采样峰值降至约 236 MiB，60 秒服务限时仍未通过。GPU 暂缓。

[非硬件 FATE 实测](FATE.md)区分原生辅助程序、Rust CLI 和公开 API。已验证的目标及未覆盖部分可在[逐项报告](fate-results.tsv)中查询。

基准为 FFmpeg 提交 `a969c0ca8ab42e99afa652baf1b724a241893a39` 的一份 64 位 Linux 构建。项目提供 Rust 编写的命令行程序和动态库兼容接口。构建媒体处理程序时无需链接原版 FFmpeg。原版源码、头文件、动态库与 C 客户端只用于离线核对。

**基准的 1,140 个导出名称已全部覆盖。** 这个数字包括数据对象和 46 个以 `avpriv_` 开头的私有符号。它不衡量编解码器、滤镜、协议、结构字段或参数组合的覆盖率。已用一个 Java 调用方复验压缩流程，尚未覆盖所有上层业务与生产素材。

## Linux 动态库

| 库 | 初始同名 | 后续补齐 | 当前同名 / 基准 |
|---|---:|---:|---:|
| libavutil | 224 | 415 | 639 / 639 |
| libavcodec | 82 | 114 | 196 / 196 |
| libavformat | 73 | 85 | 158 / 158 |
| libavfilter | 50 | 19 | 69 / 69 |
| libavdevice | 3 | 12 | 15 / 15 |
| libswresample | 14 | 9 | 23 / 23 |
| libswscale | 23 | 17 | 40 / 40 |
| 合计 | 469 | 671 | 1,140 / 1,140 |

[原版清单](linux-exports.txt)按库列出名称。[Rust 清单](exports.txt)对应同一个兼容库的七个链接名称。[缺口清单](missing-exports.txt)当前为空。其他提交、主版本或编译配置可能有不同的导出表。

从仓库根目录运行以下检查。先用 `scripts/package.sh` 在 Linux 上生成 `target/dist/lib`。原版安装前缀在示例中用 `/path/to/original` 表示。

```sh
python3 scripts/abi_coverage.py --require-complete
python3 scripts/check_elf_abi.py /path/to/original/lib target/dist/lib
scripts/check_abi.sh /path/to/original/include /path/to/original/lib
scripts/check_examples.sh /path/to/FFmpeg /path/to/original/include
scripts/check_imports.sh /path/to/client
```

- [名称检查](../scripts/abi_coverage.py)比较两份仓库清单。它不打开共享库文件。
- [ELF 检查](../scripts/check_elf_abi.py)先核对原版 `lib` 目录与选定基准，再检查兼容版 `lib` 目录。脚本通过 `readelf` 检查默认符号版本、类型、绑定、可见性、数据对象大小和七个库的别名。可用环境变量 `READELF` 指定工具。此检查不执行目标文件，也无法检验函数签名和公开结构的字段偏移。
- [66 个 C 客户端](../scripts/check_abi.sh)覆盖读写、定位、帧、包、编解码、图滤镜、索引、侧数据、转换及工具函数。Linux 下传入第二个参数会先链接原版动态库，再用兼容库加载这些客户端。仅传头文件目录时直接链接兼容库。
- [8 个原版示例](../scripts/check_examples.sh)包括 `avio_list_dir`、`avio_read_callback`、`demux_decode`、`decode_filter_video`、`show_metadata`、`remux`、`scale_video` 和 `resample_audio`。脚本检查示例运行和指定输出是否非空。可设置 `REFERENCE_FFMPEG` 另行解码重封装结果。
- [客户端导入检查](../scripts/check_imports.sh)适用于拟接入的具体程序。通过后仍要用独立进程对照返回值、数据内容和生命周期。运行时动态查找的名称及插件依赖需要单独验证。

## 实现范围与调用边界

| 原接口 | 实现入口 | 范围和限制 |
|---|---|---|
| libavutil | [内存](../src/avutil.rs)、[字典](../src/dict.rs)、[时间码](../src/timecode.rs)、[表达式](../src/eval.rs)、[工具函数](../src/utility.rs) | 处理对齐、长度溢出、重分配失败、字典所有权、时间换算、元数据和部分选项。内存计数只覆盖经过对应分配器的对象 |
| libavcodec | [帧与解码](../src/avformat/decoder.rs)、[音频](../src/avformat/decoder/audio.rs)、[H.264 编码](../src/avformat/decoder/encode.rs)、[码流过滤](../src/avformat/decoder/bsf.rs) | 支持部分音视频编解码、解析、侧数据和 H.264、HEVC、AAC 的常用码流转换。能查到编解码器描述不保证可打开编解码器。未启用的[平台后端](../src/avformat/decoder/platform.rs)保留空值或不支持的返回值 |
| libavformat | [输入](../src/avformat.rs)、[封装](../src/avformat/output.rs)、[自定义 AVIO](../src/avformat/avio.rs)、[扩展接口](../src/avformat/extension.rs) | 包括节目、流组、章节、流选择、MP4 索引、探测和部分 SDP 生成。私有 TS 解析器支持 188 字节包、单包内的 PAT 和 PMT 及常用 PES，最多 64 路。私有 DV 解析限 DV25 的 PAL 和 NTSC，音频限 16 位双声道 |
| libavfilter | [视频图](../src/filtergraph.rs)、[C 接口](../src/filtergraph/ffi.rs)、[音频帧](../src/filtergraph/ffi/frames/audio.rs)、[运行时命令](../src/filtergraph/ffi/commands.rs) | 视频图支持分支、叠放、拼图、几何变换、drawbox、eq 和 boxblur 等。命令行可将两路视频按时间戳汇合一次，保留单路输出。C 音频图支持交错或平面采样以及裁剪、变更时基、分帧和异步重采样的线性链。并非所有滤镜都支持运行时改参 |
| libavdevice | [注册与控制](../src/avformat/extension/device.rs)、[私有注册表测试](../tests/private_device.c) | Linux 可枚举 ALSA 与视频设备节点，设备列表和双向消息可调用已注册后端。测试使用回调，不打开硬件。未内置采集和播放驱动，未实现多流未编码帧交织。私有测试需要原工程配置头，在预链接双跑中额外执行，不计入 66 个常规客户端 |
| libswresample | [重采样](../src/convert/resample.rs)、[声道矩阵](../src/convert/resample/matrix.rs)、[音频 FIFO](../src/audio_fifo.rs) | 支持常用整数与浮点、交错与平面格式、声道重混、延迟查询和排空。原版 `resample_audio` 示例的输出已逐字节对照。特殊声道布局和其他参数组合仍须测试 |
| libswscale | [图像描述](../src/convert/image.rs)、[缩放与颜色转换](../src/convert/scale.rs)、[颜色空间](../src/convert/csp.rs) | 以常用 8 位软件像素格式为主，支持整帧和部分分片调用。像素格式有描述符不保证支持该格式的任意缩放、位深和色彩组合 |

使用原提交的 64 位头文件。同一上下文需串行使用。对象应由同一实现分配、引用和释放。传入的缓冲区大小、平面步长及回调生命周期由调用者保证。兼容 `FILE *` 的 `av_hex_dump` 与 `av_pkt_dump2` 使用系统运行时的 `fwrite`。

## 新增的可观察行为

- [灰度转换](../src/convert/scale/gray.rs)在滤镜图与 sws_scale_frame 间共用色度重建和舍入逻辑。自动与标量分派均对照原版。
- [双路视频](../src/filtergraph/dual.rs)在两路汇合前分别执行 select、setpts 和几何变换。overlay 可选择重复末帧、结束或让主画面通过。拼接支持按较短输入结束。
- [VP9](../src/video/vp9.rs)校验每个子帧的尺寸。原始位深限不经变换的裸视频或校验输出。输入 trim 限单路 VP9 的 PTS 边界和预卷，超级帧拆并用于流复制。
- [音频滤镜](../src/filtergraph/ffi/frames/audio/graph.rs)复用 C 入口的图实现。单输入、单输出、最多 8 声道。64 帧的队列已满且无法满足固定采样数读取时，返回 ENOMEM 并保留数据，允许缩小读取请求。暂不支持 amix。
- [FLAC](../src/avformat/decoder/audio/flac.rs)按帧编码交错 S16，常量或原样子帧。STREAMINFO 的总采样数与 MD5 未回填。解码无 STREAMINFO 的独立帧需要头内提供位深，当前限 8、12、16 位。另补充 [AMR](../src/avformat/decoder/parser/amr.rs)、[VC-1](../src/avformat/decoder/parser/vc1.rs) 解析和 [HEVC](../src/avformat/decoder/bsf/hevc.rs) 参数集排序与去重。
- [裸输入](../src/media/raw.rs)按显式参数分包，拒绝残缺的末帧。[校验输出](../src/media/checksum.rs)只保留每轨状态。AAC 在 AArch64 上使用[本地纯 Rust 解码子包](../src/aac-compat/NOTICE)，其余架构沿用上游实现。

## 命令行与媒体样本

[参数解析](../src/options.rs)与[媒体管线](../src/media.rs)覆盖转码、复制剪切、音轨提取、混流和多输出。[文件输入](../src/source.rs)限制网络与管道输入的临时文件大小，[拼接](../src/media/concat.rs)按顺序打开片段，[HLS](../src/media/hls.rs)在连续片段间保留传输流计数器。[探测查询](../src/probe.rs)在 [10 个样本上完成 90 条对照](../tests/probe_compare.py)。查询字段和输出格式仅覆盖常见组合。

### 时长与定位

- 3 秒 H.264/AAC 样片为 160×96、12 fps。客户端读出 178 包，解码 36 帧的 YUV 累计 FNV-1a 为 `c18609af`。另一段 1280×720、24 fps 的 5 秒合成样片为 120 帧，结果为 `165e4a69`。两次均与原版客户端一致。
- 从 0.5 秒处重编码 1 秒，缩放后为 80×48，音视频均为 1 秒。同一输入使用输入侧 `-ss` 和 `-c copy` 得到 20 个视频包和 72 个音频包。[媒体回放](../tests/media_behavior.py)按轨比对输入侧、输出侧定位后的包内容、时间戳、时长和编辑列表效果。
- [带索引的 MP4](../src/index.rs)可从关键帧开始读。截取 2.25 秒处的半秒片段，快速定位和顺序解码得到相同的 Y4M 视频和 24,000 个单声道 PCM 采样，采样值最多相差一个最低有效位。复杂编辑列表和未验证的解码器保留顺序读取。C 接口采用时间戳定位，调用者需刷新已打开的解码器。

### 分片与音频

- [静态 DASH](../src/media/mux/dash.rs)按轨道写出 fMP4 分片和初始化段。每轨最多缓存当前分片，合计受预算限制。视频在关键帧切分。3 秒样片的 AAC 结尾保留 640 个采样点，四段展示时长合计 144,000 个采样点。按清单连续合并每轨分片后，音频有 142 包和 141 个解码帧，包时间戳及散列与源文件相同，末包另含 384 个填充采样，音视频解码散列也相同。FFmpeg 8.0 直接读取两份清单均得到 135 个音频帧。依赖清单直接播放的业务仍需验证尾段。
- [WebM 与 MKV 的 Opus 编码](../src/audio.rs)按当前编码器的 120 个采样点延迟填写 `OpusHead` 和 `CodecDelay`，结束时送入尾部补偿并标记填充量。1 秒 VP9 与 Opus 样片在原版 9.1.git 上解码为 12 个视频帧、51 个音频包和 48,000 个采样点。FFmpeg 8.0 对 Rust 输出和原生对照均可能报告 Opus 包头错误。[独立容器测试](../tests/containers.py)先验证该诊断能否在原生对照复现，再通过关闭解析器的额外解码检查和首中尾脉冲比对验证音频。该路径的原生对照需要可用的 `libopus` 编码器。

## rust-anything 记录

整项目扫描曾用 rust-anything 3.3.0 识别约 150 万行、3,599 个源文件和 3,566 个迁移单元，同时报告 2,233 个解析错误。宏、汇编与条件编译都会影响结果。扫描统计只用于安排工作。

| 检查 | 结果 | 范围 |
|---|---|---|
| [数值函数 gate](../scripts/verify_migration.sh) | 1,160/1,160 | [7 个函数](avutil/src/port.rs)包括 `av_size_mult`、`av_gcd`、`av_rescale_rnd`、`av_rescale`、`av_compare_mod`、`av_log2` 和 `av_log2_16bit` |
| [时间码 gate](../scripts/verify_timecode.sh) | 154/154 | [NTSC 丢帧校正](timecode/src/port.rs)仅覆盖 `av_timecode_adjust_ntsc_framenum2` |
| [C 客户端回放](../scripts/verify_abi_migration.sh) | 64 组 | 使用同一份客户端源码分别链接原版与 Rust 版，比较进程退出状态和录制输出。跨调用的裸指针状态由客户端转换为可观察结果 |
| [校验输出](../scripts/verify_checksums.py) | 30 组 | 单轨和双轨、奇数宽高的像素转换、图像裁剪、摘要算法及版本 |
| [音频效果](../scripts/verify_audio_effects.py) | 36 组 | 淡化曲线、延时、尾部样本和多种单输入滤镜链 |
| [裸流解码](../tests/annexb_compare.py) | 12 组 | 访问单元边界、帧序、裁剪和高位深输出 |
| [命令行回放](playback) | 6 条 | 4 条 ffprobe 和 2 条 ffmpeg 命令 |

函数级检查执行 bridge、record、build、diff、bench、shadow 和 gate。生成的对照代码仅在构建目录中使用。其余模块没有通过整套 FFmpeg 的逐函数 gate 或 FATE 验收。以下命令需要 rust-anything、原版源码和安装前缀。最后一项使用本项目 `target/release` 中的动态库。

```sh
cargo build --locked --release
scripts/verify_migration.sh /path/to/FFmpeg /path/to/original/bin
scripts/verify_timecode.sh /path/to/FFmpeg
scripts/verify_abi_migration.sh /path/to/original
```

## 部署和设备验证

[资源限额](../src/limits.rs)分别处理 Linux CLI 的 CPU 亲和性、地址空间和 cgroup v2 硬限额检查。动态库保留宿主进程的亲和性与地址空间设置。[并发验证](../tests/server_limits.py)在同一 cgroup 中运行四个任务并检查 CPU、内存和 OOM 计数。部署仍需为所有工作进程设置共同上限，参见 [Compose](../compose.yaml) 和 [systemd 服务组](../deploy/ffmpeg.slice)。

RTX 5090 上使用独立测试构建，4 路并发完成 3,535 次 [CUDA 设备](../src/gpu/device.rs)与 [NV12 帧池](../src/gpu/frames.rs)的上传和下载往返。测试环境只开放 `compute` 和 `utility`，未开放 `video`。[NVDEC](../src/gpu/cuvid.rs) 初始化返回 100，[NVENC](../src/gpu/nvenc.rs) 初始化返回 2，独立 libavcodec 对照返回相同错误码。完整硬件转码仍需在具有视频能力的机器上通过[实机验收](../tests/nvidia.sh)。

当前样本无法说明长时间高码率视频、连续 4K 转码、生产并发吞吐、画质、崩溃恢复和长期内存走势。建议用实际业务参数和素材回放，核对返回码、音画同步、分位耗时、`memory.peak` 和 `memory.events`。具体负载见[并发压测记录](ENDURANCE.md)。详细结果和剩余限制见[验证记录](VALIDATION.md)及[项目说明](../README.md)。

## 对应上游实现与调用边界

- [像素转换](../src/convert/pixels.rs)与[重采样](../src/filtergraph/scale.rs)对照 libavfilter/vsrc_testsrc.c、libswscale 的 input.c、output.c、swscale.c、swscale_unscaled.c 和 yuv2rgb.c。测试源只生成一次静态图，帧时间戳单独递增。转换复用描述表，色度尺寸向上取整，水平核按行缓存。[裸图像差分](../tests/pixel_compare.py)使用两帧不同数据检查尾行、大小端、位移、透明度及失败状态。
- [Annex B 拆包](../src/media/annexb.rs)按访问单元读入。[H.264 解码](../src/video/avc.rs)使用 Rust 的 OxideAV，容器内逐行 4:2:0 High 10 及启用严格错误处理的部分 AVC 流也使用该后端。裸码流缺少容器显示时间戳，暂不支持流复制和动态分辨率切换。输入侧定位、单色扩展为 4:2:0 等仍与原版有差别。
- [音频图](../src/filtergraph/ffi/frames/audio/plan.rs)增加 afade、asetrate、aselect、apad、pan、crystalizer、extrastereo、dcshift、earwax、adelay、aecho。单入单出，apad 要求有限补齐。多路 amix 和多输出 aselect 尚未实现。[混音矩阵](../src/convert/resample/matrix.rs)支持自定义映射，当前音频转换主路径最多 8 声道。
- [查询与预卷](../src/probe/scan/input.rs)增加裸 PCM、裸图像、CAF、ADTS、Matroska 多帧块与 Ogg 定位。TS Opus 的专用处理限单轨、每个 PES 一个访问单元。
- [选项深复制](../src/filtergraph/ffi/options/generic.rs)在分配前分离浅拷贝的所有动态字段，避免中途失败时清理源对象。另校验 PAL8 与单色图像平面、加密信息首次追加、极小浮点数和 HEVC MIME 字符串。截断的 hvcC 记录仍有接受条件和错误码差异。

## 本轮行为核验

- [预链接程序](../tests/prelinked.py)检查 Linux 动态库解析路径、退出码、标准输出和错误输出，仅将日志前缀中的地址归一化。加上设备注册用例后共 65 组，直接引用 1,128 个名称。见[未直接引用的名称](unreferenced-client-symbols.txt)。
- [媒体回放](../tests/media_behavior.py)包含 15 组 215 个场景，另有 30 组 PCM 数值对照。覆盖复制剪切、音轨提取、输出帧数限制、AAC 首尾、DASH 分段及索引。
- [解码](../tests/abi_decode_behavior.c)、[定位](../tests/abi_seek_behavior.c)、[自定义 IO](../tests/abi_io_behavior.c)和[资源释放](../tests/abi_ownership.c)核对实际数据及调用状态。
- [像素描述及布局](../tests/abi_pixels.c)覆盖 270 个条目，表由[离线脚本](../scripts/pixel_table.py)生成。描述符可用并不意味着可以在该格式上执行任意滤镜。
- [浮点变换](../tests/abi_transform_behavior.c)、[定点变换](../tests/abi_transform_fixed.c)、[摘要](../tests/abi_digests.c)及[分组密码](../tests/abi_integrity.c)使用相同参数与基准生成可比输出。
- [图和队列](../tests/abi_routing.c)、[选项读写](../tests/abi_option_behavior.c)、[节目复制](../tests/abi_programs.c)和[播放调用](../tests/abi_playback.c)纳入同一套对照。
- [可变参数日志](../tests/abi_logging.c)、[私有时间戳及文件接口](../tests/abi_format_private.c)、[DSP、字形与切片线程](../tests/abi_math_private.c)核对完整回调内容、指针数组、文件读写和时间基转换。临时文件仍设置 `CLOEXEC`，避免服务器子进程继承文件描述符。
- [AAC/WAV 写入](../tests/abi_wav_aac.c)通过 AVIO 写入单轨 AAC，测试文件、内存缓冲区、不可定位输出、声道掩码、RIFF 长度回填和输入参数错误。
