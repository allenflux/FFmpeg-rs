# FFmpeg-rs · 开发中

**当前不能直接替换生产环境的 FFmpeg。** 这是面向服务器的 Rust 兼容实现，目标基准为 FFmpeg 9.1.git 的 [a969c0ca8a](https://github.com/FFmpeg/FFmpeg/commit/a969c0ca8ab42e99afa652baf1b724a241893a39)。重点验证视频转码、剪切、提取音轨、查询时长，以及原版头文件编译的调用程序。项目独立维护，未经 FFmpeg 项目背书。

[非硬件 FATE 对照](rust/FATE.md)包含 6,891 项。原版全部通过。Rust 通过 3,991 项，其中命令行 3,792 项、公开 API 180 项、两者共同参与 19 项。仍有 2,900 项未通过或未独立验证。[逐项结果](rust/fate-results.tsv)区分 Rust 命令行、重链接 Rust 动态库的上游客户端和原生辅助程序。

**固定 Linux 基准的同名导出已达 1,140/1,140。** 两套 Linux 架构还核对了 ELF 默认版本、绑定、可见性、类型和 16 个数据对象的大小。[原版 7 个库的清单](rust/linux-exports.txt)和 [Rust 导出表](rust/exports.txt)均包含私有符号和数据对象。此次通过了 66 个 C ABI 客户端和 8 个原版示例的运行检查，其中 64 组客户端做了 rust-anything 录制回放。Linux ARM64 加入私有设备测试后，65 组程序先链接原版，再切换到 Rust 库运行，直接引用 1,128 个不同名称。上述检查只覆盖特定构建、参数和样本，不能保证任意程序的调用约定、结构布局或输出都相同。

**请勿覆盖系统动态库或将兼容库路径写入全局加载器配置。** 先按[移植清单](rust/MAP.md)核对业务需要的编解码器、设备和参数，再对照[验证结果和已知差异](rust/VALIDATION.md)在隔离进程里回放实际调用。

媒体处理与兼容层使用 Rust 编写。Cargo 构建不需要原工程、C 版 FFmpeg、x264 或 OpenH264。原版头文件、C 示例和独立解码器只用于对照测试。兼容接口 `av_hex_dump` 和 `av_pkt_dump2` 通过系统运行时的 `fwrite` 写入调用者传入的 `FILE *`。Linux 静态 CLI 使用 Rust 目标自带的 musl 运行时，GNU 版和 macOS 版使用系统运行时。NVIDIA 功能还需要机器安装的驱动。

[WAV 封装接口](src/avformat/output/wave_aac.rs)增加了通过 libavformat 写入单轨 AAC 的路径，支持文件和自定义 AVIO。当前范围限 32 位 RIFF 文件长度。这个扩展不包括命令行的 AAC→WAV 流复制、RF64 或该格式的 AAC 读回。

[服务压缩回归](rust/SERVICE.md)覆盖 10 个输入、HEVC 帧率、4K 内存预算、强杀清理和 60 FPS 码率。[四路 4K 压测](rust/UHD-MATRIX.md)覆盖 1、3、6、12 秒和三档噪声。单核 512 MiB 下，6 秒高噪声和 12 秒中噪声样片已在 60 秒内完成，12 秒高噪声样片仍超时。使用 `-fs` 时仍须检查最终文件大小和时长。

## 快速试用

使用 64 位 Linux 或 macOS，Rust 1.99 以上。本轮验证用 Rust 1.100。下面的命令从仓库根目录运行，输出写进项目的构建目录。

```sh
cargo build --release --locked -j2
mkdir -p target/demo
target/release/ffprobe -v error -show_entries format=duration -of default=nw=1:nk=1 tests/fixtures/av.mp4
target/release/ffmpeg -y -ss 0.5 -i tests/fixtures/av.mp4 -t 1 -c:v libx264 -crf 23 -vf scale=80:-2 -c:a aac -movflags +faststart target/demo/clip.mp4
target/release/ffmpeg -y -ss 0.5 -i tests/fixtures/av.mp4 -t 1 -c copy target/demo/copy.mp4
target/release/ffmpeg -y -i tests/fixtures/av.mp4 -map 0:a:0 -c:a copy target/demo/audio.m4a
target/release/ffmpeg -y -i tests/fixtures/av.mp4 -vn -ar 16000 -ac 1 -c:a pcm_s16le target/demo/audio.wav
target/release/ffmpeg -y -i tests/fixtures/av.mp4 -vf 'drawbox=2:2:40:20:white:fill' -an target/demo/box.mp4
target/release/ffmpeg -y -i tests/fixtures/av.mp4 -c copy -hls_time 1 target/demo/play.m3u8
target/release/ffmpeg -y -i tests/fixtures/av.mp4 -c copy -seg_duration 1 target/demo/play.mpd
target/release/ffmpeg -y -i tests/fixtures/av.mp4 -t 1 -c:v vp9 -c:a libopus target/demo/clip.webm
```

通过 `-formats`、`-encoders`、`-decoders`、`-filters`、`-protocols` 和 `-hwaccels` 可查询构建能力。各注册项的组合有约束。未知参数和未实现的路径可能返回非零退出码。

| 功能 | 当前可试用范围 | 重要边界 |
|---|---|---|
| 视频 | H.264、HEVC（含部分 Annex B 裸流）、VP9 解码，Rust H.264 与 VP9 编码，单轨 Ut Video UL 8 位编解码、Y4M 及部分图片格式 | `libx264` 是兼容名称，`crf` 映射为量化值。未实现 x264 所有码控、软件 x265、完整 HDR 和 10 位滤镜链。AV1 视频只支持部分码流处理，图像解码限 AVIF |
| 裸图像 | PGMYUV、Netpbm 和部分 EXR 图片序列、testsrc2、nullsrc、yuvtestsrc、rgbtestsrc，整数 YUV、RGB、灰度、单色、平面及半平面之间的部分转换 | 部分格式仅支持裸视频或校验输出。位深、色彩范围、打包布局和色度采样组合见 [FATE 结果](rust/FATE.md)，完整 libswscale 尚未对齐 |
| 码流 | H.264、HEVC、VVC 等部分裸流复制，filter_units、部分 SEI、AV1 时间分隔单元及 VP9 IVF | 支持的流复制及元数据操作不代表支持完整解码或重编码 |
| 像素滤镜 | pixdesctest、removegrain、fillborders、卷积、边缘检测和部分 geq 表达式 | 仅部分裸像素和合成信号路径。fps 的起点、舍入和尾帧选项在 testsrc2、nullsrc 上验证 |
| 音频 | AAC-LC、MP3、PCM、FLAC、Opus、Vorbis，采样率与部分声道转换 | 各编码器的声道与采样率限制不同。WebM 和 MKV 的 Opus 编码按 48 kHz、单声道或立体声处理 |
| 剪切与混流 | `-ss`、`-t`、`-to`、`-map`、双输入混流、`-shortest`、同参数本地 concat、多输出 | 复制受关键帧和音频包边界限制。精确裁剪建议重编码。多输出逐个重读本地文件并独立发布 |
| 滤镜 | split、overlay 静态图与动态视频、hstack、vstack、xstack、drawbox、eq、boxblur、scale、crop、pad、transpose、select、fade、setpts、thumbnail、fps、volume、atrim、asetpts、asettb、asetnsamples、aformat、aresample、pan、afade、apad、adelay、aecho 等 | 命令行支持两路视频一次汇合，单路视频输出。C 音频图限单输入单输出链，最多 8 声道。表达式与运行时命令有限，未支持 drawtext、字幕烧录或任意多路视频合成 |
| 容器 | MP4/MOV、MKV/WebM、TS、FLV、AVI、WAV、Ogg、MP3、FLAC、裸 ADTS、图片、SRT/WebVTT 文本、null | FLV 限 H.264/AAC。AVI 音频限 pcm_s16le。HLS 与静态 DASH 输出仍在试验，DASH 限 H.264 和 AAC |
| 输入输出 | 本地文件、stdin、部分标准输出、HTTP(S) 下载、TS 点播列表、受限 UDP 输入和 UDP/TS、RTMP/FLV 输出 | 网络默认关闭。流输入有落盘上限，需要结束才能开始处理。未实现持续直播、RTSP、SRT 传输和通用 DASH 输入 |
| 设备 | Linux 设备节点枚举、设备列表与已注册后端的控制回调 | 未内置摄像头采集和音频播放驱动，未支持多路未编码帧交织写入 |
| 校验 | framecrc、framehash、framemd5、streamhash、hash、md5、crc | 逐包或逐流计算，编码参数、时间基和封装选项仅支持部分组合 |
| 探测 | 时长、流、包、帧、区间、计数、章节、TS 节目和部分旋转/HDR 字段 | 支持 default、JSON、CSV 和 compact 的子集。长 TS 时长按首尾估算，时间戳不连续时可能不准 |

### DASH 和 WebM 的已知差异

DASH 逐轨缓存当前分片，视频在关键帧切分。实际分片可能比请求时长更长。超过内存预算会停止写入，可缩短分片或关键帧间隔。3 秒样片的 AAC 末包保留 640 个采样点，清单时长为 3 秒。按清单连续合并每条轨道的初始化段和媒体段后，音频共 142 包、141 个解码帧，音视频解码散列均与源文件相同。系统 FFmpeg 8.0 直接读取 MPD 时，本项目和同版本原生封装均得到 135 个音频帧。依赖该读取路径时需另验音频结尾。

WebM 和 MKV 的 Opus 编码会写入起始延迟并排空末端音频。1 秒 VP9 与 Opus 样片经原项目 9.1.git 解码得到 12 个视频帧和 48,000 个音频采样点。系统 FFmpeg 8.0 对 Rust 和原生封装均可能报告 `Error parsing Opus packet header.`。[容器测试](tests/containers.py)保留普通解析检查，只有原生对照复现相同诊断时才额外关闭解析器验证完整解码，并检查音频首、中、尾的脉冲位置。

### 输出发布

普通文件先写同目录临时文件，成功写尾并同步后发布。默认拒绝覆盖，`-y` 允许替换。Linux 优先用无覆盖重命名，文件系统不支持时尝试硬链接。强杀进程可能留下临时文件。HLS、DASH 每次使用独立片段目录，更新清单后须按业务保留期清理失效目录。不要把上传者提供的参数或播放列表直接作为可信命令执行。

## HTTPS 依赖

`rff-io 0.9.9` 依赖旧系列的 TLS 提供方。[本地兼容层](src/tls-provider/lib.rs)只重新导出 `rustls-rustcrypto 0.1.0-pre.0` 的 `provider()`。这是预发布版本，使用 `rsa 0.10.0` 和 `rustls-webpki 0.103.17`。根证书与服务器名称仍由原来的客户端配置验证。构建时保留仓库根目录的 Cargo 补丁及锁文件。[本地 HTTPS 回归](tests/tls_client.py)需要支持 TLS 1.3 的 Python 和 OpenSSL 命令，仅在回环地址监听。作为其他 Rust 工作区的路径依赖时，最外层工作区需采用相同的 Cargo 补丁，核对最终依赖树。

### 双视频叠加和逐帧验证

以下命令可以直接使用仓库中的短片。第二路缩放后在 0.5 到 1.5 秒间移动。替换第二个输入即可使用其他视频。

```sh
target/release/ffmpeg -v error -i tests/fixtures/av.mp4 -i tests/fixtures/av.mp4 \
  -filter_complex "[1:v]scale=64:32[fg];[0:v][fg]overlay=x='t*10-6':y='H-h':enable='between(t,0.5,1.5)'[v]" \
  -map '[v]' -an -c:v rawvideo -f framecrc -
```

`lavfi` 输入目前支持单路 `sine`。没有指定源时长时要给出输出时长、音频帧数或可结束的 `atrim`。对这类无限源，最多读取一天或一百万个输入包，先触及上限时若仍未结束会报错。服务端建议始终设置源时长和作业超时。

## 分段读写管道

从 v0.1.2 起，`ffmpeg -version` 与 `ffprobe -version` 均列出 `worker-range-v1`。常规文件和标准输入输出沿用原调用方式。只有实现了下述协议的父进程才应为子进程设置 `FFMPEG_RS_RANGE_BYTES`，值为不可变输入的正整数字节数。不要把这个变量放进全局环境。

父进程负责网络、对象存储、限时和异常退出后的清理。子进程使用 `-protocol_whitelist pipe`、`pipe:0` 输入和 `-f mp4 pipe:1` 输出。探测使用 JSON，参数示例见[协议回归](tests/range_io.py)。该路径支持单路转码，不使用 faststart。MP4 索引在末尾，父进程需要保留首个分片用来回填头部。

子进程从标准输出发送 13 字节帧头，依次是单字节类型、大端无符号 64 位偏移量和大端无符号 32 位长度。父进程必须校验长度和偏移。

| 类型 | 父进程行为 |
| --- | --- |
| R | 从固定版本的输入读取指定范围，向子进程标准输入写入恰好指定长度的数据并刷新。每次最多 64 KiB。 |
| W | 从子进程标准输出读出后续数据，按偏移追加或回填已写入的前 1024 字节。每次最多 256 KiB。 |
| J | 读取探测结果。偏移为 0，JSON 不超过 16 KiB。 |

在子进程退出成功后再合并分片，复检成片后再交付。遇到超时、短读、版本变化、异常帧或非零退出码时，停止处理并取消未完成的上传。仅在源文件支持解复用并满足内存限制时可用。TS、Ogg、AVI 和 FLV 分段输入另受总内存预算四分之一的文件大小限制。

在 POSIX 环境使用 Python 3.11 或更高版本运行 `python3 tests/range_io.py target/release`。该测试禁用子进程的常规文件写入，并验证分段读取、MP4 回填、探测和拒绝无效参数的行为。

## 服务器限额

在进程启动前设置环境变量。进程第一次读取资源配置后会缓存结果。Linux CLI 的默认目标为最多 2 个逻辑核和 1 GiB 地址空间。macOS 上的内部预算不能替代操作系统的硬限额。

| 环境变量 | 默认值 | 含义 |
|---|---:|---|
| `FFMPEG_RS_CPU_CORES` | 2 | Linux CLI 亲和性最多使用允许集合中的 N 个逻辑核。已有 cgroup 配额更小时采用较小值 |
| `FFMPEG_RS_MEMORY_MB` | 1024 | 单位 MiB，至少 32。限制内部预算。Linux CPU 模式同时收紧 RLIMIT_AS，包含映射文件和线程栈 |
| `FFMPEG_RS_REQUIRE_CGROUP` | 0 | 设为 1 时，要求可见的 cgroup v2 层级对 cpu.max 和 memory.max 都设置不超过配置值的硬上限，否则 CLI 拒绝启动 |
| `FFMPEG_RS_GPU` | 0 | x86_64 GNU CLI 设为 1 时强制核对整组上限，保留已有 RLIMIT_AS，允许 CUDA 预留虚拟地址。显存需单独监控 |
| `FFMPEG_RS_NETWORK` | 0 | 只有受信来源才应启用网络，需自行设置出站访问控制。没有通用的 URL 安全过滤 |
| `FFMPEG_RS_SPOOL_MB` | 256 | 标准输入、网络输入及 TS 列表的临时文件上限，1 到 65536 MiB，也受临时卷容量限制 |

单核 Linux CLI 会在上层允许的 CPU 中优先选择不同的核，使用同一网络命名空间内的抽象 Unix 套接字名称协调，不收发消息。套接字不可用或所有核均忙时退回系统选核。该选择不改变已有的单核绑定，也不能协调不同网络命名空间的容器。

**并发部署时要限制整个工作进程组。** 动态库保留宿主的 CPU 亲和性与地址空间设置。库内的分配器、队列、索引与帧检查只覆盖部分内存，不能约束宿主及所有依赖。容器或 [systemd slice](deploy/ffmpeg.slice) 提供聚合上限。建议将解码器放在可重启的专用进程中，设置任务超时、并发上限与磁盘配额。资源耗尽时进程可能被内核终止。多个副本还需要共同的父组预算。可参考 [systemd 覆盖文件](deploy/service-override.conf)。

[Compose](compose.yaml) 使用 2 核、1 GiB、零额外交换、64 个进程、只读根文件系统和禁网。临时卷为 64 MiB，写入 tmpfs 也占组内存。部署前根据服务器余量调整。

```sh
export MEDIA_UID="$(id -u)" MEDIA_GID="$(id -g)" MEDIA_DIR="$PWD/media"
mkdir -p "$MEDIA_DIR"
cp tests/fixtures/av.mp4 "$MEDIA_DIR/"
docker compose build
docker compose run --rm ffmpeg -i av.mp4 -t 1 -c:v libx264 -c:a aac out.mp4
docker compose run --rm --entrypoint /opt/ffmpeg-rs/ffprobe ffmpeg -v error -show_entries format=duration -of default=nw=1:nk=1 out.mp4
```

### NVIDIA 实验路径

仅支持 Linux x86_64 GNU 目标。运行时加载系统的 CUDA、NVENC、NVDEC 驱动。需要安装 NVIDIA 容器运行时并开放 compute、video 能力。静态 musl 包不支持加载驱动。显式指定硬件后，初始化失败会报错。只有 `-hwaccel auto` 允许尝试软件解码。

```sh
docker compose -f compose.yaml -f compose.gpu.yaml build
docker compose -f compose.yaml -f compose.gpu.yaml run --rm ffmpeg -hwaccel cuda -hwaccel_device 0 -i av.mp4 -c:v h264_nvenc -preset p4 -b:v 2M -c:a copy gpu.mp4
```

**RTX 5090 上 4 路并发的 CUDA NV12 帧传输在 600.31 秒内通过 3,535 次。整条硬件转码路径尚未通过验收。** 实机使用[早期测试构建](rust/VALIDATION.md)，自动回退软件解码后，连续 12 轮共 900 帧的显示时间戳和独立解码检查通过。测试环境仅开放 `compute` 和 `utility`，NVDEC 初始化返回 100，NVENC 初始化返回 2。独立的 libavcodec 测试在相同环境中也得到这两个错误码。部署环境还需提供 `video` 能力，并使用[实机验证脚本](tests/nvidia.sh)复测硬件编码与解码。

当前 NVDEC 路径限逐行 8 位 H.264 和 HEVC，NVENC 路径面向 H.264 和 HEVC。CPU 滤镜与编解码接口仍使用主机 YUV420P 帧。C 接口提供 CUDA 设备、NV12 帧池和双向传输。帧池预算不能覆盖驱动和编解码会话的全部显存。

## 动态库和打包

使用原版对应提交、64 位结构布局的已安装头文件。七个链接名称共用同一份 Rust 动态库。Linux 的兼容打包器会以原版主版本号创建文件别名和 ELF 符号版本。单一 SONAME 是 `libffmpeg_rs.so`。请在隔离环境中验证预链接程序。不同主版本、静态链接、运行时 dlsym、插件和直接操作公开结构的程序均需额外验证。不要跨实现分配或释放对象。

```sh
scripts/package.sh
scripts/check_abi.sh /path/to/original/include
scripts/check_examples.sh /path/to/FFmpeg /path/to/original/include
scripts/check_imports.sh /path/to/client
python3 scripts/abi_coverage.py --require-complete
```

Linux 上可先链接原版动态库，再用 Rust 库运行同一批程序。以下命令从仓库根目录执行，先用 `scripts/package.sh` 生成兼容库。给 `check_elf_abi.py` 的两个参数依次是原版和兼容版的 `lib` 目录。该脚本调用 `readelf` 离线核对库别名、默认符号版本、类型、绑定、可见性和数据对象大小，不检查函数参数和结构字段。

```sh
python3 scripts/check_elf_abi.py /path/to/original/lib target/dist/lib
scripts/check_abi.sh /path/to/original/include /path/to/original/lib
python3 tests/prelinked.py --reference /path/to/original --lib target/dist/lib --unreferenced target/unreferenced.txt --ffmpeg-source /path/to/FFmpeg --ffmpeg-build /path/to/configured/build
python3 tests/verify_mdct.py /path/to/original/lib/libavutil.so target/dist/lib/libffmpeg_rs.so --fft
python3 tests/replacement_report.py --reference /path/to/original --lib target/dist/lib --strict
python3 tests/boundary_compare.py /path/to/original/lib/libavutil.so target/dist/lib/libffmpeg_rs.so
rustup target add "$(uname -m)-unknown-linux-musl"
scripts/linux_release.sh
```

缺少原版私有头文件时，可同时省略 `--ffmpeg-source` 和 `--ffmpeg-build`，跳过设备注册测试。默认构建与未启用 Vulkan 的基准一致。需要原先的独立 Vulkan 描述符分配与格式表时，用 `cargo build --release --features vulkan-descriptors`，这个选项不创建 Vulkan 设备。

本地归档写入 `target/dist/linux`。GNU 包包含命令和动态库，musl 包只含静态命令。`abi_coverage.py` 只对照仓库中的两份名称清单。实际部署文件需要单独检查，并用目标客户端完成行为和负载验证。

## 验证

```sh
cargo fmt --all --check
cargo clippy --locked --all-targets -- -D warnings -D clippy::undocumented_unsafe_blocks
cargo test --locked --release
python3 tests/probe_compare.py --reference /path/to/original/ffprobe --candidate target/release/ffprobe --generator /path/to/reference/ffmpeg
python3 tests/stability.py --reference-probe /path/to/original/ffprobe --generator /path/to/reference/ffmpeg
python3 tests/tls_client.py --probe target/release/ffprobe
python3 tests/media_behavior.py --baseline /path/to/original --bin-dir target/release --rust-anything
python3 tests/gray_compare.py --reference /path/to/original --lib target/release
python3 scripts/verify_checksums.py --reference /path/to/original/bin/ffmpeg
python3 scripts/verify_audio_effects.py --reference /path/to/original/bin/ffmpeg
python3 tests/pixel_compare.py --reference /path/to/original/bin/ffmpeg --extended --strict-exit
python3 tests/annexb_compare.py --reference /path/to/original/bin/ffmpeg --samples target/fate/samples
python3 tests/containers.py --reference /path/to/reference/ffmpeg --probe /path/to/reference/ffprobe
```

rust-anything 已完成 7 个数值函数的 1,160/1,160 条 gate 对照和 NTSC 时间码调整函数的 154/154 条 gate 对照。另有 64 组 C 客户端、22 组校验输出及 15 组媒体场景的进程级回放。复测命令与边界见[迁移记录](rust/MAP.md)。

[并发压测记录](rust/ENDURANCE.md)列出每个构建的任务数、耗时分位数、内存峰值及 OOM 计数。具体通过项和未验证项见 [VALIDATION.md](rust/VALIDATION.md)。代码按 [LGPL 2.1 或更新版](COPYING.LGPLv2.1) 提供，依赖和来源见 [NOTICE](NOTICE) 与 Cargo.lock。
