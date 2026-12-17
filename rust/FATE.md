# 非硬件 FATE 对照

**验收未通过，不能直接替换生产 FFmpeg。** 上游 [a969c0ca8a](https://github.com/FFmpeg/FFmpeg/commit/a969c0ca8ab42e99afa652baf1b724a241893a39) 在本机 macOS ARM64 的 6,891 个非硬件目标全部通过。换入本轮 macOS ARM64 Rust 构建，实际通过 **2,791 项**，比上次的 2,325 项增加 466 项。原有通过项全部保留。剩余 **4,100 项**，详见[逐项结果](fate-results.tsv)。

| 实际执行路径 | 内部通过 | 内部失败 | 外部通过 | 外部失败 | 未运行 |
|---|---:|---:|---:|---:|---:|
| cli，Rust ffmpeg 或 ffprobe | 1,797 | 1,365 | 817 | 2,204 | 0 |
| api，上游测试程序重链接 Rust 动态库 | 156 | 14 | 5 | 34 | 0 |
| cli_api，同一目标使用两种 Rust 路径 | 0 | 0 | 16 | 5 | 0 |
| mixed，还调用了原版辅助程序 | 1 | 14 | 0 | 25 | 0 |
| native，原生辅助程序或没有记录到候选调用 | 200 | 0 | 8 | 0 | 0 |
| unknown，未生成本次报告 | 0 | 0 | 0 | 0 | 230 |

候选构建的 make 退出码为 2，验收脚本退出码为 1。共 3,661 项失败。另有 137 项内部目标和 93 项外部目标未生成报告，包括前置素材生成失败的目标。208 项由原生辅助程序等完成，另有 1 项 swapuv 调用混合路径。这 209 项均未计入 Rust 通过项。上游包含预期失败、容许数值误差及只检查退出状态的测试，单项通过仅代表符合该用例的判定条件。

使用同一组可执行文件及动态库，在新的测试目录单独复跑全部 2,791 个 Rust 通过项，make 退出码为 0。三份文件的 SHA-256、逐项输出分类和通过状态与全量报告一致。本次全套试验生成 230 个上游客户端，独立复跑生成 177 个。用 otool 核对全部导入项，每个客户端只链接 libffmpeg_rs.dylib 和 libSystem.B.dylib。这轮复跑只检查结果能否重复，全套验收仍然失败。

## 本轮对照结果

[压缩服务验收](SERVICE.md)单列原片、压测和损坏输入，不计入 FATE 通过数。

- 新增的 466 项包含 303 项滤镜、109 项码流、34 项预卷、8 项 WAV、5 项 MOV、4 项音频比对以及 ADTS、H.264、Ogg 各 1 项。
- 1,132 个像素格式转换、208 个 pixdesctest、26 个 removegrain 和 13 个 fillborders 用例通过。帧率滤镜通过全部 14 个内部用例，QTRLE 的 2 个外部用例仍失败。用 [rust-anything 逐帧回放](../tests/signal.py)另测 27 组信号源和滤镜，均与原版输出一致。
- CBS 组 109/109 通过。[码流回放](../tests/coded.py)另测 20 组。该组验证码流语法和元数据处理，不代表完整解码器覆盖。H.264 一致性测试仍为 179/185，HEVC 为 160/166。多视图、部分扩展格式和损坏输入还有差异。
- 预卷探测和定位合计通过 63/96。HDCD 通过 12/14，仍缺 WavPack 路径。MOV 新增帧重排、显示矩阵和 MIME 编码字符串对照。
- 仅公开 API 路径通过 161 项、失败 48 项，CLI 与 API 同一目标共同执行时通过 16 项、失败 5 项。仍有选项展示、编解码、MOV 封装、音频混合、分片缩放等缺口。库导出名称覆盖不能证明行为一致。
- 本轮 macOS 构建 SHA-256 分别为 ffmpeg `c694716ac200ccce951f5ffb72cbbbbbda4dcfdb3e2175574a93c84cd1904351`、ffprobe `33c32e10862c2dc1185dcd13706816e12100d1eb4e367c0cdbcfc8bf34c1ac7f`、libffmpeg_rs.dylib `4a49f4df6b23c972a8a32ffb76df8596d3cc0e13e7a461d9f2cf0d9002b39dd5`。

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
