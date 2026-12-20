# 本轮验收记录与生产差距

[最新多路 4K 压测](UHD-MATRIX.md)另列不同长度、噪声、60 秒超时和独立解码结果。下文保留原批次记录。

**当前适合隔离回放和开发验证，尚不能全量替换生产 FFmpeg。** 比较基准为 FFmpeg 9.1.git 的 `a969c0ca8ab42e99afa652baf1b724a241893a39`，使用 64 位接口、合成媒体和上游测试样本。下文区分了静态核对、真实调用和硬件结果。

[原版 FATE](FATE.md) 已对全部 6,891 个非硬件目标进行验收。候选构建未通过。普通项目回归、导出清单及下列局部对照均不能替代这项验收。

[本轮压缩服务验收](SERVICE.md)另含协议与格式限制、High 10、按包限制大小及解码异常退出对照。

## 构建与接口

| 检查 | 本轮结果 |
|---|---|
| 依赖与构建 | Rust 1.100。macOS ARM64 通过严格 Clippy。Linux ARM64 和 x86_64 均复验 GNU 共享库与 CLI。x86_64 使用 Rosetta 模拟执行。两个架构的 musl 静态 CLI 均通过[服务样片复验](SERVICE.md)。Linux x86_64 严格 Clippy 为早期构建记录。GNU 运行时仍需要操作系统库，GPU 功能需要 NVIDIA 驱动。参考 FFmpeg、C 客户端和独立解码器只用于验证 |
| Rust 测试 | macOS ARM64 与 Linux ARM64 各 187 项 release 测试，包括 148 项单测、4 项校验输出、2 项拼接、6 项双输入、10 项滤镜、4 项文件大小、4 项输入限制、1 项录制回放、8 项工作流。真机 x86_64 的独立测试构建另见下文 |
| rust-anything | [数值函数](../scripts/verify_migration.sh) 1,160/1,160，[NTSC 时间码](../scripts/verify_timecode.sh) 154/154。两者均通过 gate。另有 2 条 ffmpeg、4 条 ffprobe、30 组逐帧或逐流校验、36 组音频效果、12 组裸流和 [64 组 C 客户端](../scripts/verify_abi_migration.sh)的进程回放 |
| Linux 导出 | [原清单](linux-exports.txt) 1,140 个符号，其中 16 个为数据对象。两种架构均用 [readelf 检查](../scripts/check_elf_abi.py)对比固定 ARM64 原版基准的名称、默认版本、类型、绑定、可见性、对象大小和库别名。修复了 6 个版本字符串的长度差异 |
| 预链接程序 | [66 个 C 客户端](../scripts/check_abi.sh)在 Linux ARM64 先链接原版动态库，再切换到 Rust 库，检查依赖路径并立即解析导入。macOS 和模拟执行的 Linux x86_64 直接链接 Rust 接口。覆盖的调用见[迁移记录](MAP.md) |
| 上游示例 | [8 个原版示例](../scripts/check_examples.sh)执行成功，覆盖文件与目录、读取、解封装、解码、滤镜、元数据、重封装、缩放与重采样。示例运行成功只能验证其特定路径 |
| 并发与生命周期 | 消息队列按序传递 4,096 项，覆盖队满、错误唤醒、清空和释放。执行器测试检查回调内递交、优先顺序以及 1,552 次分片回调。另测帧与包引用、对象池、线程本地数据和分配失败 |

### 同一程序切换运行库

[双跑脚本](../tests/prelinked.py)只用原版头文件和动态库编译链接一次，在 Linux ARM64 上给同一份 ELF 切换加载路径。检查加载目标、退出码、标准输出和标准错误。日志前缀只去掉 ASLR 引起的地址差异。编码器专用测试和故意传入无效设备句柄的测试单独在本项目运行，不对原版重复。

在通过双跑的 64 个常规客户端与 1 个私有设备客户端中，`nm -D` 共检出 1,128 个不同的原版符号。[余下 12 个名称](unreferenced-client-symbols.txt)都依赖硬件设备或帧池，尚未被这些客户端直接引用。导入统计包括数据对象，也可能包含条件分支，无法证明每个入口或参数组合的行为。

| 场景 | 对照内容 |
|---|---|
| 读包与解码 | [双轨样片](../tests/abi_decode_behavior.c)的 178 包、时间戳、侧数据、排空和刷新。36 帧视频逐平面校验，141 帧 AAC 共 144,000 个采样点，修复首尾多出 1,408 个采样点的问题。macOS ARM64 的浮点输出也通过逐字节对照 |
| 内存与队列 | [重分配失败](../tests/abi_memory.c)、[引用所有权](../tests/abi_ownership.c)、[音频平面](../tests/abi_samples_behavior.c)、[IO 回调](../tests/abi_io_behavior.c)、消息队列无析构函数时保留队内对象。滤镜图共用进程内存预算的 1/4 作为排队上限。帧数限制逻辑最多暂存预算的 1/32 且不超过 16 MiB |
| 格式与选项 | [270 个像素描述](../tests/abi_pixels.c)逐项比较。软件格式另检查行距、奇数尺寸、平面地址及复制结果。核对像素格式名称、递归选项查找、节目表复制和采样率转换。转换器和滤镜只实现其中一部分格式 |
| 数值接口 | [定点变换](../tests/abi_transform_fixed.c)校验 Q31 输出，[浮点变换](../tests/abi_transform_behavior.c)量化到 10⁻⁶ 后校验。[摘要](../tests/abi_digests.c)检查调用者按导出长度分配的内存及边界标记，[分组密码](../tests/abi_integrity.c)核对上下文大小、原位处理与分块结果 |

### 新增的接口行为对照

- [裸视频测试](../tests/pixel_compare.py)启用 `--extended --strict-exit`，550 组有效输入共 639,302 字节完全一致，其中 448 组为奇数输出高度。8 组无效输入同时核对退出状态。空输入、完整帧后跟残片及 32 MiB 边界也通过。测试覆盖特定有序抖动和 CPU 分派，未对齐全部像素格式和滤镜参数。
- [Annex B 裸流](../tests/annexb_compare.py)通过 12 组原版录制、原版和 Rust 双回放。随后对齐状态机版 `h264_mp4toannexb`、CLI `hevc_mp4toannexb` 与 `aac_adtstoasc`（自动/显式 `-bsf`/`-bsf:a`）、裸 Annex-B 流复制进 MP4/MOV 与校验输出、全局 `-y`/`-n` 及末尾截断 ADTS 读取，并进一步补齐 MOV/MP4 多 `stsd` + `stsc` 解析、头阶段首样本 `extradata` 提升、读包及定位后 `AV_PKT_DATA_NEW_EXTRADATA` 发射、CLI 运行期 `avcC`/`hvcC` 热重载与裸 Annex-B `extract_extradata`/B 片重排延迟对齐，接着补齐软件 H.264 同格式中途分辨率切换、MOV/MP4 多 `stsd` 解码端热重载与首样本 SPS 尺寸/SAR 同步、无滤镜/`null` 路径自动双三次缩放与 `-sws_flags`（含 `+accurate_rnd+bitexact`）以及 HEVC SPS VUI 表 E-1 标准 `aspect_ratio_idc` SAR 解析，累计新增通过 `fate-h264-bsf-mp4toannexb`、`fate-hevc-bsf-mp4toannexb`、`fate-h264_mp4toannexb_ticket5927`、`fate-h264_mp4toannexb_ticket5927_2`、`fate-h264-bsf-mp4toannexb-new-extradata`、`fate-hevc-bsf-mp4toannexb-new-extradata`、`fate-h264-extradata-reload` 与 `fate-hevc-extradata-reload`，定向 194 项 FATE、261 项 Rust 测试、`1,140/1,140` 符号（0 差异）、[码流回放](../tests/coded.py) 20 组、12 组 Annex B 对照、66 个 C ABI 客户端及 `bsf`/`decode_behavior` 迁移回放全部通过；复杂滤镜图动态重配、高位深中途缩放与裸流输入侧定位仍不完整。HEVC MIME 标识测试中，额外的 2,757 个对照有 29 个边界差异，包括非空指针配零长度和截断的 hvcC 数组头。
- [音频滤镜](../scripts/verify_audio_effects.py)通过 36 组双回放，包含淡入淡出曲线、延时和尾部采样。[公开矩阵](../src/convert/resample/matrix.rs)包含 22.2 等声道布局。音频帧的端到端重采样仍限 8 声道。随后在 `libavfilter` C ABI 与命令行 `-filter_complex amix` 实现多路音频混音（支持 1–16 路 `abuffer`、`longest`/`shortest`/`first`、`dropout_transition`、`weights`/`normalize` 运行时命令及每路独立 `-ss`/`-max_size`），上游 `fate-filter-amix-pts`、`fate-filter-amix-simple`、`fate-filter-amix-first` 与 `fate-filter-amix-transition` 4 项 FATE、定向 188 项 FATE 复跑、66 个 C ABI 客户端及 `filter`/`audio_graph`/`graph`/`routing` 迁移回放全部通过。
- 在原版公开客户端中，修复 PAL8 和单色帧缓冲区布局、加密初始化数据首次追加、极小浮点数的 errno 及选项浅拷贝后的释放问题。另对 253 种软件格式做了 1,518 组帧分配、写时复制和裁剪对照。随后补齐 `AVOption` 的像素/采样格式、时长解析与格式化、命名视频尺寸、64 位整数端点舍入、`av_opt_show2`、选项串日志及通用对象的声道布局/采样格式读写，上游 `fate-opt` 与其余 177 项既有 API/`cli_api` FATE 目标（共 178 项）全部通过；接着对齐 MP4/MOV 的 DTS 索引定位、`stbl/sdtp` 一次性包标志与 1 秒偏移优先交错，新增通过 `fate-seek-test-iibbibb-mp4`、`fate-seek-test-iibbibb-neg-ctts-mp4` 与 `fate-preroll-aac-mov-seek-video`，全部 181 项 API/`cli_api` FATE 目标、66 个 C ABI 客户端、8 个上游示例及 `seek_behavior`/`decode_behavior` 迁移回放均通过；随后扩展单轨与链式 Ogg（Opus、FLAC、Vorbis）的 VorbisComment/OpusTags 解析、链式时间戳连续性、`AVStream.metadata`/`AVSTREAM_EVENT_FLAG_METADATA_UPDATED`、`AV_PKT_DATA_STRINGS_METADATA`/`AV_PKT_DATA_NEW_EXTRADATA` 解码透传与热重载，以及 CLI `-c copy -f ogg` 多逻辑链路封装，新增通过 `fate-ogg-opus-chained-meta`、`fate-ogg-opus-copy-chained-meta`、`fate-ogg-flac-chained-meta`、`fate-ogg-flac-copy-chained-meta`、`fate-ogg-vorbis-chained-meta` 与 `fate-ogg-vorbis-copy-chained-meta` 共 6 项 FATE，定向 200 项 FATE、263 项 Rust 测试、`1,140/1,140` 符号（0 差异）、66 个 C ABI 客户端、`decode_behavior`/`seek_behavior` 迁移回放、[容器测试](../tests/containers.py) 及 [Opus 分页定位对照](../tests/opus_seek.sh) 全部通过（跨页大包链式定位与多轨 Ogg 仍交由通用流式解复用路径），详见[非硬件 FATE](FATE.md)。

### 专项差异复测

- [严格对照](../tests/replacement_report.py)比较 WAV/AAC 格式查询与写头返回码、两组 84 点 Q31 逆 MDCT 的每个输出值，以及 384 组 BT.709 限幅灰度斜坡的 462,336 个像素。三项均已修复，`--strict` 在出现任何差异时返回失败。
- [定点变换扩展对照](../tests/verify_mdct.py)按 278 种 MDCT 长度及对应半长 FFT 测试缩放、步幅、正逆变换及完整逆变换模式。对比 4,448 组 MDCT、5,560 组逆 MDCT、1,112 组 FFT 和 1,112 组逆 FFT 的输出及步幅间隙，共 12,232 组。
- [AAC/WAV 文件写出](../tests/abi_wav_aac.c)另测元数据、不可定位输出、缺少解码参数和 PCM 回归。开发期间对 12 对 AAC/WAV 产物做了逐字节比较，完整 142 包的文件为 36,600 字节。
- [奇数高度灰度](../tests/gray_compare.py)在 macOS 和 Linux ARM64 分别测试默认分派和强制标量。每种模式比较 9,932 组 YUV420P 到 GRAY8，共 3,675,306 个像素。其中 8,972 组为奇数高度，包含之前 362 组不一致的 1,440 组回归集。滤镜图和 sws_scale_frame 逐字节一致。结论限已测矩阵、色度位置、范围、尺寸、步长和架构。
- [AAC 对照](../tests/aac_compare.py)在 macOS ARM64 对 7 份样片的 S16、F32 和 framecrc 做完整比较，520,200 个采样值均一致。x86_64 仍使用原上游 AAC 解码器，未做该逐字节验证。另有 30 组 PCM 转换共 1,282,070 个采样，最大绝对误差为 1。
- [音频图客户端](../tests/abi_audio_graph.c)检查 31 条链路的帧长、时间戳和样本摘要。ARM64 反相声道混合按基准编译器的舍入路径分别核验。[FLAC 客户端](../tests/abi_flac.c)检查三组声道及采样率、短末帧、跨 127 帧序号、回读与排空前的 EAGAIN。上游 FLAC 接口测试另覆盖 16 组，每组 200 帧。Linux 两个架构写出的双声道 FLAC 文件相同，原版独立解码后每声道 599,051 个采样均匹配。

- [短并发测试](../tests/server_limits.py)使用本轮最终的 Linux ARM64 构建，在只读、断网、1 核、256 MiB 且无额外交换空间的容器中执行。30 轮各 4 个转码作业，120 个全部通过，核对进程亲和性、地址空间、输出时长和组内存事件。各轮采样峰值最高 40.1 MiB，内核 memory.peak 为 42,311,680 字节，oom 和 oom_kill 均为零。更高并发时的排队和内存占用见[长测报告](ENDURANCE.md)。

### HTTPS 客户端

`rff-io 0.9.9` 的依赖约束使旧版 TLS 提供方同时引入 `rustls-webpki 0.102.8` 和 `rsa 0.9.10`。这两个版本在原始锁文件中触发了 5 条 Dependabot 告警，包括 [rustls-webpki 的 CRL 解析告警](https://github.com/advisories/GHSA-82j2-j2ch-gfr8)和 [RSA 告警](https://github.com/advisories/GHSA-c38w-74pg-36hr)。依赖版本命中并不能证明媒体服务实际执行了对应代码。

[兼容层](../src/tls-provider/lib.rs)转发 `provider()` 到上游的 `rustls-rustcrypto 0.1.0-pre.0`。本仓库的锁文件只保留 `rustls-webpki 0.103.17` 与 `rsa 0.10.0`，构建中实际选用的 TLS 提供方仍为预发布版本。没有关闭证书检查或改用其他加密实现来跳过测试。

[HTTPS 回归](../tests/tls_client.py)使用 OpenSSL 生成临时根证书与服务端证书，只在回环地址启动 Python 测试服务。先前构建的 macOS ARM64 和四个 Linux 程序（ARM64 与模拟执行的 x86_64，各含 GNU 和 musl）各通过 8 种组合，合计 40 项。覆盖 TLS 1.2 和 1.3 的受信任访问、默认禁网、未知根证书和目标地址不匹配。测试不改系统信任库。未覆盖系统代理、所有信任链、所有加密套件和实际外网服务。

## 媒体和资源

- [媒体行为回放](../tests/media_behavior.py)覆盖 15 组 215 个场景。203 例核对各自指定的时间戳、包散列、分片或 PCM 等字段。另 12 例重编码核对时间和解码结果，不要求压缩字节相同。额外 30 组音频转换共比对 1,282,070 个 PCM 采样值，最大相差 1 个最低有效位。
- [受限并发压测](ENDURANCE.md)分别测量多进程命令行作业、同一进程内的多线程预链接调用和 CUDA 设备帧往返。结果按构建区分。

- [探测差分](../tests/probe_compare.py)在 10 个样本执行 90 次对照，全部通过。自定义 IO 封装及读回为 178 个包，排空后解码 36 帧，YUV 累计 FNV-1a 为 `c18609af`。原版 `decode_filter_video` 示例未显式排空，曾观察到 30/36 帧。
- [图滤镜](../tests/filters.rs)覆盖分支、叠加、四画面拼接、时间条件、颜色与模糊、非法参数和预算拒绝。[C 图接口](../tests/abi_graph.c)覆盖分段构造、动态及定时命令、PCM 音量和排空。
- 原版 `resample_audio.c` 在本机输出 2,647,314 字节，与参考 PCM 的 SHA-256 均为 `be17c9198e42dc5d4df36ed35810262ad1641f371da4f0b50fa8a7e5cb805263`。单一样片的结果不能外推到所有滤波参数、采样格式和声道布局。
- [容器测试](../tests/containers.py)覆盖 MP4、MKV、TS、FLV、AVI、HLS、DASH、单帧图片、Ogg、FLAC、VP9 和 Opus。1 秒的混合 WebM 含 12 帧视频、51 包音频，解码为 48,000 个采样点。脉冲测试检查首、中、尾位置。FFmpeg 8.0 的 Opus 解析器对原生对照也会在文件尾报错。脚本先确认复现，再额外关闭该解析器复查。目标 9.1.git 独立解码无此诊断。
- DASH 按片写入，3 个视频片段和 4 个 AAC 片段。音频合并后 142 包的时间戳及散列与源一致，末包 1,024 个采样点含 640 个有效值及 384 个填充。连续解码得到 141 帧，音频和视频的解码散列均一致。FFmpeg 8.0 直接读取本项目和同版本原生封装的 MPD 均取得 135 帧。不要据此认定不同播放器读取清单时均能无缝衔接。
- [稳定性回归](../tests/stability.py)通过 8 组，覆盖可变帧率、B 帧、旋转、中文章节、多种容器、4K 单帧复制、128 MiB 下拒绝超预算 4K 转码、30 分钟低帧率视频尾部定位、异常输入和并发任务。
- [cgroup v2 回归](../tests/server_limits.py)在 1 核、256 MiB、零额外交换、只读根和禁网的 Linux 容器中同时启动 4 个任务。每路输入 256×144、25 fps、100 帧，传入 `-threads 64` 后实际亲和性仍为 1 核，进程地址空间上限均为 256 MiB，输出各 4 秒。追加连续 10 轮共 40 个独立任务，组内采样峰值介于 34.4 与 40.4 MiB，`oom` 和 `oom_kill` 无增长。GPU 模式也会拒绝内存硬上限高于配置的组。这里只测了合成负载，不能当作容量承诺。

## RTX 5090 独立实测

使用 Linux x86_64、驱动 580.105.08、640×360、25 fps、75 帧 H.264 合成输入。测试容器没有 CPU 硬配额。单独调用 Rust 库测试，使用低优先级、内部预算与超时。软件回退限制为单核，并发 CUDA 测试绑定两核。没有放宽生产 CLI 的 cgroup 要求。

| 项目 | 结果 |
|---|---|
| 常规单测 | [实机测试构建](https://github.com/allenflux/FFmpeg-rs/commit/2f646818cf35b5afcc6bfac78b8a8e3377b2ac5c) 74 项通过，另 4 项硬件相关测试单独执行。本轮复用了该构建验证设备和帧池。新改动涉及设备名称和无后端时的错误码，未在实机重新编译本轮全部改动 |
| CUDA NV12 | 64×32 帧上传、引用转移、释放原引用、下载和逐行字节核对。4 路并发 600.31 秒，3,535 次全部通过，子进程 p99 为 885 毫秒。整卡显存起止均为 748 MiB，每 10 秒采样最高 2,081 MiB。结束时编码会话为 0 |
| 自动回退 | `-hwaccel auto` 在能力查询失败时改用软件解码，Rust H.264 编码。单核、256 MiB 内部预算下连续 12 个独立进程共 900 帧，输出 SHA-256 全部一致。PyAV 19.1.0 检查每个 PTS 和损坏标记，单片 3 秒。子进程最大 RSS 为 114,636 KiB，整组约 8.67 秒，包含独立解码时间 |
| NVENC 与 NVDEC | **两项正向验收未通过**。显式硬编返回 `NV_ENC_ERR_UNSUPPORTED_DEVICE (2)`，硬解预检返回 `CUDA_ERROR_NO_DEVICE (100)`。独立 libavcodec 也无法打开 H.264 和 HEVC 硬件会话。失败未发布半成品。容器只列出 `compute,utility`，缺少 [NVIDIA 视频能力](https://docs.nvidia.com/datacenter/cloud-native/container-toolkit/latest/docker-specialized.html)。还需在已启用视频引擎的机器复验 |

## 生产替换前仍需验证

1. 动态库别名共用一个 SONAME。导出表无法验证函数参数、结构字段偏移、对象所有权、可变参数、插件和行为。其他主版本、构建选项和实际调用方都要独立核对。不要跨实现释放对象或覆盖全局库。
2. 未覆盖全部滤镜、输入协议、设备采集、编码后端、字幕渲染、10 位滤镜图和任意多路动态输入。转码质量、码率控制和速度不能等同于 x264。AAC/WAV 的新增能力限 libavformat 写出单轨 RIFF，不覆盖 RF64、超过 4 GiB 的文件、命令行流复制或该格式的 AAC 读回。
3. 线程数受预算约束。[短输入检查](../tests/boundary_compare.py)对 LZO 末尾逻辑补零的处理不读取调用者声明长度之外的数据。与带零填充的原版比较 20,000 个随机短输入，返回码、剩余量和有效输出一致。`av_match_name`、`av_match_list` 各比对 116,281 组，结果一致。随机短输入不能代替完整模糊测试。临时文件保留 `CLOEXEC` 防止子进程继承，与原版 `avpriv_tempfile` 的文件描述符标志不同。
4. GPU 图仍在主机和设备间搬运帧。帧池预算不能限制驱动所有显存。尚未完成硬件编码、硬解码与并发会话正向验收。非硬件 FATE 仍有大量失败。未做持续模糊测试、真实业务回放、高码率长时间并发、故障恢复和画质验收。

## 复测

在带实际硬限制的独立工作容器内执行。首项要求 1 核和 256 MiB。GPU 项要求 Linux x86_64 GNU、NVIDIA 视频驱动、Rust 工具链、Python 3 和独立参考解码器。按容器实际限额配置 `FFMPEG_RS_CPU_CORES` 与 `FFMPEG_RS_MEMORY_MB`。

```sh
python3 tests/server_limits.py
REFERENCE_FFMPEG=/opt/reference/bin/ffmpeg REFERENCE_FFPROBE=/opt/reference/bin/ffprobe tests/nvidia.sh
```

[硬件预链接程序](../tests/cuda_prelinked.c)另需启用了 CUDA 的同版原库和真实设备。向 `tests/prelinked.py` 追加 `--cuda` 可验证主上下文、派生设备、帧池和 64 次 NV12 双向传输。缺少设备会报错，不能计成通过。该程序仅验证了编译和无设备拒绝分支。

完整构建、探测和 ABI 验证命令见[项目说明](../README.md)及[迁移记录](MAP.md)。
