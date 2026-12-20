# 非硬件 FATE 对照

**验收未通过，不能直接替换生产 FFmpeg。** 上游 [a969c0ca8a](https://github.com/FFmpeg/FFmpeg/commit/a969c0ca8ab42e99afa652baf1b724a241893a39) 在本机 macOS ARM64 的 6,891 个非硬件目标全部通过。换入本轮 macOS ARM64 Rust 构建，实际通过 **3,780 项**，比上次的 3,564 项增加 216 项。原有通过项全部保留。剩余 **3,111 项**，详见[逐项结果](fate-results.tsv)。

| 实际执行路径 | 内部通过 | 内部失败 | 外部通过 | 外部失败 | 未运行 |
|---|---:|---:|---:|---:|---:|
| cli，Rust ffmpeg 或 ffprobe | 2,234 | 928 | 1,347 | 1,671 | 0 |
| api，上游测试程序重链接 Rust 动态库 | 168 | 18 | 12 | 29 | 0 |
| cli_api，同一目标使用两种 Rust 路径 | 0 | 0 | 19 | 3 | 0 |
| mixed，还调用了原版辅助程序 | 2 | 13 | 1 | 27 | 0 |
| native，原生辅助程序或没有记录到候选调用 | 200 | 0 | 8 | 0 | 0 |
| unknown，未生成本次报告 | 0 | 0 | 0 | 0 | 211 |

候选构建的 make 退出码为 2，验收脚本退出码为 1。共 2,689 项失败。另有 121 项内部目标和 90 项外部目标未生成报告，包括前置素材生成失败的目标。208 项由原生辅助程序等完成，swapuv、transpose 和 ogg-copy-trim-flac-offset 的 3 个目标调用混合路径。这 211 项均未计入 Rust 通过项。上游包含预期失败、容许数值误差及只检查退出状态的测试，单项通过仅代表符合该用例的判定条件。

使用同一组可执行文件及动态库，在新的测试目录单独复跑全部 3,780 个 Rust 通过项，make 退出码为 0。三份文件的 SHA-256、逐项输出分类和通过状态与全量报告一致。本次全套试验生成 249 个上游客户端，独立复跑生成 199 个。用 otool 核对全部导入项，每个客户端只链接 libffmpeg_rs.dylib 和 libSystem.B.dylib。这轮复跑只检查结果能否重复，全套验收仍然失败。

## 本轮对照结果

[压缩服务验收](SERVICE.md)单列原片、压测和损坏输入，不计入 FATE 通过数。

本次使用 `20ac9aa` 对照 `610d384`。新通过的 216 项均由 Rust CLI 执行。更换可执行文件后，先前通过的三项 Opus 预卷和裁剪用例暴露了时间基与跳过样本的差异。修复后重跑全量并检查旧集合，3,564 项全部保留。另有 8 项上轮未运行的 API 测试本轮运行后未通过。独立工作流测试还发现 AAC 剪切丢失预热包，已把时间戳下限收窄到 Ogg Opus 预卷，复核 MP4 从 0.5 秒起复制 1 秒产生与原版一致的 20 个视频包和 72 个音频包。原生测试、混合调用和未运行目标不作 Rust 成功计数。

- [单轨视频](../tests/avi_raw.py)新增 102 项。包含 AVI 原始像素、24BG、L555、L565、v410 等恒定帧长 MOV 以及 Ut Video UL 的 8 位编解码。独立比较 23 个文件，rust-anything 回放 44/44，另有 10 个拒绝用例。未覆盖 OpenDML 分段、多轨及 Ut Video UQ、UM。
- [视频滤镜](../tests/video_scopes.py)新增 61 项。包括有限的波形、直方图、矢量示波器、元数据绘图、测试卡、移轴、逐场、重排、时间戳和裁剪。逐帧回放 87/87。ffprobe 以 lavfi 作为输入的 drawgraph-props 仍未通过。
- [图片序列](../tests/image_sequences.py)新增 28 项。支持部分原始像素格式到 BMP、PBM、PGM、PPM、PAM、PFM、EXR 的逐帧编码，以及 Netpbm 连续图像流。两端分别编码后用对端解码，回放 50/50。EXR 仅覆盖单层、平面浮点、无压缩、RLE 和两种 ZIP 扫描线压缩，比较解码后的逐帧数据。Netpbm 支持二进制子集。
- [Ogg 探测和裁剪](../tests/ogg_probe.py)回放 13/13，其中部分涉及 Opus 的 CAF 和 Matroska 预卷。`-output_ts_offset` 限单路 Ogg 音频复制，负偏移限 Vorbis 首个重叠窗。`-start_preroll` 限 Opus。
- [4K 服务复验](UHD-MATRIX.md)记录逐帧 SSIM、CPU 和内存限制、超时和两种不同构建的压力结果。[严格模式](../tests/uhd_xerror.py)另用 9 种损坏的 4K 输入比对错误码和输出文件保护。
- macOS ARM64 和 Linux ARM64 各通过 280 项 Rust 测试。macOS 另通过格式和 Clippy 检查。rust-anything 通过 libavutil 1,160 例和访问控制 304 例差分、影子测试和验收，另有 64 个 ABI 客户端完成行为回放。ARM64 与 AMD64 两套 Linux 动态库分别核对 1,140 个符号，包括 16 个数据对象。该检查不能证明所有结构布局及调用行为一致。

本轮 macOS ARM64 构建 SHA-256 为 ffmpeg `1042f95933833e87f1f8d35bab823fbe9173cfca0ce3ff47167078345115ceef`、ffprobe `191b13fefaa559ff1fe45d36680ea702aa8ff459f752596a7fdc165b2bb0a829`、libffmpeg_rs.dylib `8f9b111bccae83b90401a30a122e20f6dca0218d1f6d42caa5d3d64c373d4398`。

## 上轮对照记录

上轮从 `f8a298c` 开始。先复跑上次报告之后的 7 个本地提交，实际通过 3,277 项。以下合并改动在 `f19d21a` 又增加 287 项。两次前后集合比较均无已通过目标丢失。

- 新增 155 个字幕目标，覆盖 SCC 的 CEA-608 画面状态、实时和缓存输出、RCWT、PGS、ASS、SRT、WebVTT 及部分传统文本格式。仍有 13 个字幕目标失败，包括 MOV Text、MCC 和 DVB。在[字幕差分](../tests/scc.py)中复跑了 34 例和另外 90 组组合。WebVTT 在小时为零时省略小时字段，另用中文分段和跨小时分段完整核对原版输出。
- [压缩包裁剪](../tests/packet_trim.py)覆盖 PTS、DTS、包序号、毫秒和相对边界。上游 trim 位流滤镜组通过 44/51，另有 13 组独立回放。视频预卷缓存有包数和内存上限。预卷丢弃标志和包内音频跳过样本目前只送往 framecrc。循环输入、解码前裁剪和部分缺失时间戳情形仍有差异。
- [WavPack](../tests/wavpack.py) 上游组 27/32，新增 26 项。无损、混合码率、整数、浮点、最多八声道及单轨 Matroska 输入已接入 CLI。未实现 DSD 和 WavPack 直接重封装。22 项逐字节对照、6 个损坏输入检查通过。另取 25 个 PCM 样片的首个完整声道组，在严格模式下逐一验证直接转 S16 和显式重采样转 S16。ARM64 平面浮点按原版向量分组、尾部标量舍入。
- [音频图和容器](../tests/audio_filters.py)增加跨输入淡化、声道映射、分段、WAV/AU 定位及 NUT PCM。19 例回放通过。多路图限部分等采样率 S16 分支，NUT PCM 限单轨。尚不支持完整 MOV PCM 编码。
- [探测增量](../tests/mov_probe.py)回放 29 项，涉及 MOV 编辑时间、音视频包摘要、H.264 和 HEVC 图像头字段。HE-AAC 混合输出时音频帧的相对位置及部分预卷仍有差异。略过预测和反变换的快速路径不能替代完整像素解码。
- 上轮 macOS ARM64 和 Linux ARM64 各通过 273 项 Rust 测试。rust-anything 的 libavutil 和访问控制分别通过 1,160 和 304 例差分、影子测试及验收。另有 64 个客户端通过行为回放。两套 Linux 动态库各核对 1,140 个符号。该结果不保证二进制接口或媒体行为完全兼容。

## 上轮的跨平台复核

在 Linux ARM64 上用原版命令对照 `f19d21a` 的 34 组字幕、13 组裁剪、19 组音频图、29 组探测和 22 组 WavPack 输出，共 117 组一致。Linux AMD64 在 Rosetta 中执行，直接与 ARM64 默认原版比较有 7 组音频输出不同，包括 6 组平面浮点转 S16 和 1 组重采样。关闭 ARM64 原版向量优化后 117 组均一致。又单独交叉编译上游 AMD64 音频参考程序，禁用外部 x86 汇编，同架构对照 41 组音频和 WavPack 均一致。没有在原生 AMD64 服务器上验证全部指令集和性能。

原有 10 份压缩服务样片在 macOS ARM64、Linux ARM64 及 Linux AMD64 环境各复跑一次，输出摘要、帧数和大小均与历史记录相同。Linux 两轮分别在单核、512 MiB 组配额和 512 MiB 子进程地址空间上限下运行，组峰值分别为 458,862,592 和 462,360,576 字节。单独的[混合 4K 压测](UHD-MATRIX.md)出现超时。

## 其他覆盖与历史批次

- 181 项单图解码通过。OpenEXR 74 项、DDS 48 项、PSD 16 项、BMP 13 项、SGI 12 项、TGA 11 项、Sun Raster 7 项。只对支持的单图、像素布局和转换路径作结论。另有 [26 组像素对照](../tests/images.py)覆盖奇数尺寸、半精度和图层选择，并检查截断文件、越界游程和上层输入限制。
- 上一批新增 125 项 filter 通过记录，涉及图像生成、几何变换、锐化、时域窗口和多输入滤镜。多输入图仍限部分同步分支，时域处理暂限单个窗口。这些结果不能推及全部编码链路或 libavfilter 接口。
- 音频对齐 52/52，ADPCM 34/53，预卷 75/96。另做 [25 组 ADPCM 对照](../tests/adpcm.py)和 [7 组 AAC 对照](../tests/aac_compare.py)。HE-AAC 尾部排空目前覆盖部分单、双声道双倍采样率的输入，浮点样本仍可能有细微差异。
- [探测对照](../tests/probe_headers.py)覆盖容器、节目、音频时钟、章节与轨道信息等 32 组。MPEG-TS 多版本节目表和部分 ASF 标签仍有差异。
- 1,132 个像素格式转换、208 个 pixdesctest、26 个 removegrain 和 13 个 fillborders 用例通过。帧率滤镜通过全部 14 个内部用例，QTRLE 的 2 个外部用例仍失败。用 [rust-anything 逐帧回放](../tests/signal.py)另测 27 组信号源和滤镜，均与原版输出一致。
- CBS 组 109/109 通过。[码流回放](../tests/coded.py)另测 20 组。该组验证码流语法和元数据处理，不代表完整解码器覆盖。H.264 一致性测试仍为 179/185，HEVC 为 160/166。多视图、部分扩展格式和损坏输入还有差异。
- HDCD 14/14 通过，包括 WavPack 输入。MOV 新增帧重排、显示矩阵和 MIME 编码字符串对照。
- 公开 API 单独执行通过 180 项、失败 39 项，CLI 与 API 共同执行通过 19 项、失败 3 项。编解码、MOV 封装、音频混合、分片缩放等仍有缺口。库导出名称覆盖不能证明行为一致。
- 后续增量批次（AVOption 完整对齐）：定向复跑原 177 项已通过的 API/`cli_api` 目标与 `fate-opt` 共 178 项全部通过（`make_exit=0`，`libffmpeg_rs.dylib` SHA-256 `4b102ada37b9d5d7cd8ac5697062984a22fdd418c982190957088f860e268544`）；全量 6,891 项结果表待下一里程碑统一刷新。
- 后续增量批次（MP4/MOV 精准定位与预卷）：对齐上游 `mov_seek_stream` DTS 偏移查找、`stbl/sdtp` 一次性标志与 `mov_find_next_sample` 1 秒偏移优先交错，新增通过 `fate-seek-test-iibbibb-mp4`、`fate-seek-test-iibbibb-neg-ctts-mp4`、`fate-preroll-aac-mov-seek-video` 3 项，定向复跑全部 181 项 API/`cli_api` 目标（157 内部 API、8 外部 API、16 `cli_api`）均通过（`make_exit=0`，`libffmpeg_rs.dylib` SHA-256 `0c21f8af732993c01970a521ccf4793f050279399b9ad9b461fac4435d2addef`）；全量 6,891 项结果表仍待统一刷新。
- 后续增量批次（码流滤镜与流复制）：实现共享状态机 `h264_mp4toannexb`（含带内 SPS/PPS 更新、Buffering Period SEI 前插与 0 长度 NAL 跳过），CLI 接入 `hevc_mp4toannexb`、`aac_adtstoasc`（自动/显式 `-bsf`/`-bsf:a`）、裸 Annex-B H.264/HEVC 流复制与全局 `-y`/`-n`，新增通过 `fate-h264-bsf-mp4toannexb`、`fate-hevc-bsf-mp4toannexb` 2 项 CLI FATE（连同 `fate-h264-bsf-mp4toannexb-2` 与全部 181 项 API/`cli_api` 共 184 项全部通过，`make_exit=0`，`ffmpeg` SHA-256 `5465060357c6628389f90457591e87c4eb573401c6a7bee0c58d39564fda935f`，`libffmpeg_rs.dylib` SHA-256 `bde2e1419eb545f1ff894c2df4723e93da8771e3d25a9ee78343f8a0c07a8993`）；全量 6,891 项结果表仍待统一刷新。
- 后续增量批次（多路音频混音 `amix`）：在 `libavfilter` C ABI 与多路 `abuffer` 音频图中实现 `amix`（支持 `longest`/`shortest`/`first`、`dropout_transition`、`weights`/`normalize` 与运行时命令、分段解析 `@instance` 名称及按输入 0 帧队列保留 `next_pts`），命令行 `-filter_complex amix` 同步支持多路 `-i`、每路独立 `-ss` 与 `-max_size`，新增通过 `fate-filter-amix-pts`、`fate-filter-amix-simple`、`fate-filter-amix-first`、`fate-filter-amix-transition` 共 4 项 FATE（连同前 184 项共 188 项全部通过，`make_exit=0`，`ffmpeg` SHA-256 `f1d0233f09dd7d0f2089d177e15b435dfd1e75d14d83fc311c1f7c196e27a799`，`libffmpeg_rs.dylib` SHA-256 `efad26a4202b14ca27e9f862e2768ecc119bda00d7190b2bc704e915919d2962`）；全量 6,891 项结果表仍待统一刷新。
- 后续增量批次（MOV/MP4 多 `stsd` 动态切换与 Annex-B 参数集对齐）：在预算扫描中解析多条目 `stsd`（`avcC`/`hvcC`）并流式合并 `stsc` 样本描述区间，按上游 `mov_read_header`/`mov_add_stsd_side_data`/`mov_read_seek` 在首样本提升初始 `extradata`、跨条目切换及定位后附带 `AV_PKT_DATA_NEW_EXTRADATA`，CLI 同步支持 `h264_mp4toannexb`/`hevc_mp4toannexb` 运行期热重载，并对齐裸 Annex-B 的 `extract_extradata`（含 4 字节前导零规则）与无 `bitstream_restriction` 时的 B 片前瞻 `has_b_frames`；新增通过 `fate-h264_mp4toannexb_ticket5927` 与 `fate-h264_mp4toannexb_ticket5927_2` 2 项 FATE（连同前 188 项共 190 项全部通过，`make_exit=0`，`ffmpeg` SHA-256 `1708949d133d2abb100104eab0024951ef7e2f349b6b16e42f77773e190b8748`，`ffprobe` SHA-256 `353534f61ae85dd2547ff9897e78d20f6769be88cca2788df3b83099f534a48f`，`libffmpeg_rs.dylib` SHA-256 `0ad131f11763f4b8062657b198efe9a0caaaafd7154d5974fcf6d3b8b1a3d93a`）；`extradata-reload-multi-stsd.mov`（H.264/HEVC）的 Annex-B 重封装 MD5 与 C ABI `AV_PKT_DATA_NEW_EXTRADATA` 均与原版一致，但两项 `*-new-extradata` FATE 第二阶段涉及解码中途分辨率切换与自动缩放，尚未通过；全量 6,891 项结果表仍待统一刷新。
- 后续增量批次（H.264/HEVC 中途分辨率变更、多 `stsd` 解码热重载与自动缩放）：在软件 H.264 解码器支持同格式中途分辨率切换（排空旧尺寸队列后原位重置解码器与头状态，并限制未取空队列的背压），在视频解码通道接入 MOV/MP4 多条目 `stsd` 的 `avcC`/`hvcC` 运行期 Annex-B 转换与首样本 SPS 尺寸/SAR 同步，接入无滤镜/`null` 路径的 `libswscale` 精确双三次自动缩放与 `-sws_flags`（含 `+accurate_rnd+bitexact`）及精确整数变换解码的 `-idct`/`-dct` 放行，并补齐 HEVC SPS VUI 表 E-1 标准 `aspect_ratio_idc` SAR 解析；新增通过 `fate-h264-bsf-mp4toannexb-new-extradata`、`fate-hevc-bsf-mp4toannexb-new-extradata`、`fate-h264-extradata-reload` 与 `fate-hevc-extradata-reload` 共 4 项 FATE（连同前 190 项共 194 项全部通过，`make_exit=0`，含 158 内部 API、8 外部 API、16 `cli_api`、12 外部 CLI；`ffmpeg` SHA-256 `e2139c82ed69a2f0b0f76e3b1439eae8120f757288d4a6d6bbe6617402852097`，`ffprobe` SHA-256 `fdc0d174c218e3461e5ab2bc2290b1e965a354a7dcb2ed8300105a04ce14b21c`，`libffmpeg_rs.dylib` SHA-256 `a078a04c10941e65fff744f6be6f546117ba11b647c9705143426d62ea462914`）；全量 6,891 项结果表仍待统一刷新。
- 后续增量批次（链式 Ogg 多编码元数据与流复制）：扩展 `avformat::ogg` 解复用、封装与 VorbisComment 读写以覆盖单轨及链式 Ogg（Opus、FLAC、Vorbis），按上游语义维护链式时间戳连续性、`AVStream.metadata` 与 `AVSTREAM_EVENT_FLAG_METADATA_UPDATED`、包侧数据 `AV_PKT_DATA_STRINGS_METADATA` 与 `AV_PKT_DATA_NEW_EXTRADATA`；在 `libavcodec` 音频解码端接入 `AV_PKT_DATA_NEW_EXTRADATA` 解码器热重载（含 Vorbis Xiph 头兼容）与 `AV_PKT_DATA_STRINGS_METADATA` 到 `AVFrame.metadata` 的透传（含 Vorbis 预卷包跨帧保留），并在 CLI `-c copy -f ogg` 支持链式 Opus/FLAC/Vorbis 多逻辑链路写出；新增通过 `fate-ogg-opus-chained-meta`、`fate-ogg-opus-copy-chained-meta`、`fate-ogg-flac-chained-meta`、`fate-ogg-flac-copy-chained-meta`、`fate-ogg-vorbis-chained-meta` 与 `fate-ogg-vorbis-copy-chained-meta` 共 6 项 FATE（连同前 194 项共 **200 项**全部通过，`make_exit=0`，含 158 内部 API、11 外部 API、19 `cli_api`、12 外部 CLI；`ffmpeg` SHA-256 `f5100ffa396928e2422dada15ffceceb02d6f7ecbb0a9e25e0cc2ee1601292dc`，`ffprobe` SHA-256 `3852b6a93b69cf519b6876df0926c87e5482cb3cc641ac388e3e501be236d55d`，`libffmpeg_rs.dylib` SHA-256 `1983e40f54c38471ad485f64d324729f7ec8488df1e2fb9e2aec54139336eeeb`）；全量 6,891 项结果表仍待统一刷新。

## 从上游源码复测

测试需要受信任的原版源码、C 工具链、GNU make 与 timeout，以及官方 FATE 样本。以下命令假定环境变量 FFMPEG_SRC 指向对应版本的源码根目录。测试时使用独立构建目录。共享版需安装到配置的前缀以便原版可执行文件找到自己的动态库。下载的样本、上游构建和临时文件只放在 target 目录。本次有 2,861 个样本文件，共 1,380,810,796 字节。

```sh
cargo build --locked --release
mkdir -p target/native target/fate/samples
export FFMPEG_SRC="$(cd "$FFMPEG_SRC" && pwd)"
export SAMPLES="$PWD/target/fate/samples"
(
  set -e
  cd target/native
  "$FFMPEG_SRC/configure" --prefix="$PWD/dist" --disable-doc --disable-debug --enable-shared --disable-static --disable-ffplay
  make -j4
  make install
  make fate-rsync SAMPLES="$SAMPLES"
  make fate-list
  make -j4 fate SAMPLES=
)
python3 tests/fate_runner.py
python3 scripts/fate.py --build target/native --samples "$SAMPLES" --jobs 4 --expect-count 6891
python3 scripts/fate.py --build target/native --samples "$SAMPLES" --jobs 5 --expect-count 6891 --candidate target/release --api
```

[运行脚本](../scripts/fate.py)为每次执行建立新副本，不沿用 tests/data、tests/vsynth1 或旧报告。目标来自该配置的 fate-list，排除硬件集合。内部 3,684 项，另有 3,207 项依赖外部样本。不同平台和构建配置可能改变清单，目标数不符时脚本会拒绝本次验收。脚本不改参考值，不生成新参考，不忽略失败。

结果目录在首行输出。make.log 保存诊断，results.json 记录实际二进制的 SHA-256、退出码和统计，results.tsv 每个目标占一行。执行 Rust 版本时，`--api` 重新链接 tests/api 和脚本 CLIENTS 清单中的上游测试程序，包含已知失败的程序。三个解码工具额外使用上游测试端的 decode_simple.o。媒体调用只链接候选 Rust 库，链接失败不会回退到原版。内部测试有些静态包含 FFmpeg 私有函数，尚需移植成直接验证本项目的调用。脚本遇到失败、缺报告或仍有原版辅助程序参与的候选目标会返回非零。

只复跑某个目标时可以在命令最后列出名称，去掉全量目标数检查。例如下面的命令同时覆盖 CLI 和动态库。

```sh
python3 scripts/fate.py --build target/native --candidate target/release --api \
  fate-swr-async-firstpts fate-api-flac fate-api-amr-parser fate-api-vc1-parser fate-api-hevc-mp4toannexb
```
