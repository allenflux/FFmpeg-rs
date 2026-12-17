# 非硬件 FATE 对照

**验收未通过，不能直接替换生产 FFmpeg。** 上游 [a969c0ca8a](https://github.com/FFmpeg/FFmpeg/commit/a969c0ca8ab42e99afa652baf1b724a241893a39) 在本机 macOS ARM64 的 6,891 个非硬件目标全部通过。换入 Rust 构建后，有 622 个目标通过了 Rust 命令行或公开 API 的检查。其余 6,269 个仍需处理或验证。详见[逐项结果](fate-results.tsv)。

| 实际执行路径 | 内部通过 | 内部失败 | 外部通过 | 外部失败 | 未运行 |
|---|---:|---:|---:|---:|---:|
| cli，Rust ffmpeg 或 ffprobe | 327 | 2,835 | 289 | 2,775 | 0 |
| api，原版公开测试客户端链接 Rust 动态库 | 6 | 10 | 0 | 7 | 0 |
| cli_api，同一目标使用两种 Rust 路径 | 0 | 0 | 0 | 3 | 0 |
| mixed，还调用了原版辅助程序 | 0 | 15 | 0 | 0 | 0 |
| native，原生辅助程序或没有记录到候选调用 | 354 | 0 | 40 | 0 | 0 |
| unknown，未生成本次报告 | 0 | 0 | 0 | 0 | 230 |

候选构建的 make 退出码为 2。5,645 个目标失败，另有 137 个内部和 93 个外部目标未能生成报告，包括前置素材生成失败的目标。394 个仅由原生程序等完成的通过项不计作 Rust 覆盖。上游包括预期失败、容忍数值误差和只验证退出状态的用例。即使单个目标通过，也只能说明达到该目标的具体断言。完整非硬件 FATE 通过后仍需业务回放、资源和稳定性验证。

## 已独立复跑的 554 项

- 重采样 314 项、异步时钟校正 1 项、atrim 4 项、asetnsamples 2 项。
- VP9 系列 227 项，涉及不同配置、位深、分辨率和超级帧。
- 6 个公开 API 目标分别检查跳过音频采样、线程消息、AMR 和 VC-1 解析、FLAC 按帧往返以及 HEVC 转 Annex B。另有独立的 [C 客户端双跑](VALIDATION.md)，不合并计数。

在相同构建上单独复跑这 554 项时，make 退出码为 0，全部结果与全量运行一致。全量运行的 CLI 失败中，2,025 项首条错误涉及 `-flags`，866 项未能识别输入格式，528 项涉及 `-color_range`，235 项涉及 `testsrc2`。首条诊断可能遮住后续缺失的编解码器、像素格式、滤镜和封装能力。公开接口也仍有 H.264 分片和帧线程、MOV 封装、AC-3、H.261、iLBC 等失败。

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

结果目录在首行输出。make.log 保存诊断，results.json 记录实际二进制的 SHA-256、退出码和统计，results.tsv 每个目标占一行。执行 Rust 版本时，`--api` 重新链接 tests/api 下公开客户端自己的目标文件，链接失败不会回退到原版。内部测试有些静态包含 FFmpeg 私有函数，尚需移植成直接验证本项目的调用。脚本遇到失败、缺报告或仍有原版辅助程序参与的候选目标会返回非零。

只复跑某个目标时可以在命令最后列出名称，去掉全量目标数检查。例如下面的命令同时覆盖 CLI 和动态库。

```sh
python3 scripts/fate.py --build target/native --candidate target/release --api \
  fate-swr-async-firstpts fate-api-flac fate-api-amr-parser fate-api-vc1-parser fate-api-hevc-mp4toannexb
```
