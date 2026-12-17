# 受限并发压测

每行来自独立的 Linux ARM64 容器。每组由 cgroup v2 限制为 2 核、1 GiB 内存、零额外交换、最多 256 个进程或线程。根目录只读，禁网，临时目录使用 256 MiB 的 tmpfs。期间有多组测试和编译并行运行。以下结果用于核对稳定性，不能据此推算生产吞吐量或不同构建的相对速度。表中的时间包括停止提交后排空在途作业的时间。多轮测试使用不同构建，时长不可累加为一次连续压测。

## 多进程命令行

[命令行驱动](../tests/endurance.py)循环执行五类任务。转码把 6 秒 640×360、25 fps 的 H.264 视频缩放为 320×180，另外四类任务复用仓库中 3 秒 H.264/AAC 样片，分别测试剪切后重编码、分支翻转再水平拼接、提取 AAC 和查询时长。每个媒体文件都用独立的 9.1.git ffprobe 解码并检查流、帧数、分辨率、时长和错误输出。同一构建中同一任务的产物还必须满足 SHA-256 一致。每个子命令限时 90 秒。分位耗时包括进程启动及独立校验。

| 版本 | 并发 | 实测秒数 | 完成任务 | p50 / p95 / p99 毫秒 | 组内峰值 MiB | OOM / 强杀 |
|---|---:|---:|---:|---:|---:|---:|
| 原主分支 | 16 | 903.02 | 15,277 | 197 / 4750 / 6778 | 222.8 | 0 / 0 |
| 中间构建 A | 24 | 1807.69 | 23,956 | 352 / 9249 / 13753 | 314.7 | 0 / 0 |
| 中间构建 B | 32 | 917.04 | 9,219 | 634 / 15406 / 21656 | 413.8 | 0 / 0 |
| 中间构建 C | 32 | 605.44 | 5,293 | 766 / 17689 / 24518 | 394.0 | 0 / 0 |
| 中间构建 D | 32 | 607.09 | 8,183 | 432 / 12288 / 16992 | 387.1 | 0 / 0 |
| TLS 更新前 | 32 | 602.33 | 12,123 | 311 / 6272 / 12069 | 404.4 | 0 / 0 |
| 本轮交付构建 | 32 | 602.57 | 11,467 | 360 / 7372 / 8189 | 403.7 | 0 / 0 |

本轮交付构建完成转码 2,294 次、剪切 2,294 次、滤镜 2,293 次、音轨提取 2,293 次和时长查询 2,293 次，未出现失败、超时或组内内存超限。高并发时排队明显。生产并发需要结合任务类型和尾延迟单独确定，测试并发数不应直接用作服务器配置。

## 单进程的长期解码

[预链接程序](../tests/abi_lifetime.c)先链接原版库，[监测程序](../tests/abi_endurance.py)核对实际加载路径。每轮 16 个线程各自重复 10,000 次打开、探测、读包、解码、排空、释放。每一轮合计 160,000 次完整生命周期，读取 28,480,000 个包，逐次检查 5,760,000 帧视频的 YUV 校验和及 23,040,000,000 个音频采样点的计数。线程独占各自的上下文。RSS 峰值每 200 毫秒采样，末次 RSS 对应最后一个 10 秒报告点。组内峰值来自内核 memory.peak，包含监测进程。

| 版本 | 实测秒数 | 进程 RSS 采样峰值 MiB | 末次 RSS MiB | 组内峰值 MiB | OOM / 强杀 |
|---|---:|---:|---:|---:|---:|
| 中间构建 A | 502.85 | 26.4 | 25.2 | 46.2 | 0 / 0 |
| 中间构建 B | 500.23 | 26.8 | 25.6 | 46.6 | 0 / 0 |
| 中间构建 C | 503.55 | 27.0 | 25.6 | 46.9 | 0 / 0 |
| 中间构建 D | 500.61 | 27.5 | 25.9 | 46.0 | 0 / 0 |
| TLS 更新前 | 481.99 | 27.0 | 25.5 | 46.2 | 0 / 0 |
| 本轮交付构建 | 499.80 | 26.9 | 25.5 | 47.0 | 0 / 0 |

## 构建识别

以下为实际运行文件的 SHA-256。压力测试期间不替换正在使用的二进制。交付构建另与 Linux ARM64 GNU 打包目录逐字节比较。

| 版本 | ffmpeg | ffprobe | libffmpeg_rs.so |
|---|---|---|---|
| 原主分支 | `f4b94514303a46a6afed9830def8d03c0c0c94fde267fe1d69b56a5676b2dbf2` | `34b827fc5ce6b9985fce07cb010eab26349c4f961f40482f712ce936cfd051ec` | `未运行` |
| 中间构建 A | `f51c6c386e3844969464fb3e5efe8ba273d8e389a1053aa6a92c06d8a91d4448` | `f549a67edacdf867ec4a28f324dafb974fa90ad648e7c7118b3b0d98e9939722` | `5756a5fbd228bf8bc136d3ea071098679c37652ee889e7e749437fab9eeb54e5` |
| 中间构建 B | `ade163e455ac28915bc3b85df39daf3b8083fa557ea532535b6a79ba5b38a70b` | `ee95e8888b1a0bbebd792f4d83000b7b655c7b4fcdb4b652e4cb784972237a0c` | `a34d47cdbd8e0c1d3f1780ac706bcab4a98a1cbb6b0e8145f17abc74d17c6490` |
| 中间构建 C | `61310ceed0ea12301f31a45b14e773fbfbe31754681c4dd4e70819ec46e1a0fb` | `18b4358b35770b11514609060f8d430b13dae106f654677f47df4a64a782176d` | `acb03917a1f87c7014e8d2c03f6dca6f3c608da38e2dac810a43e2a64edcf62d` |
| 中间构建 D | `ef0d76b420e84aec56ed0bc807aa9f1811efcf7a2ac24fc3a431c91d9dd561a5` | `c319653b7312f5fced5af3deea810a46d414889649866f3517659625beff3a41` | `8fd5216ef8078e37a81954cc3fdfd71b836b62ff085e79b1b39c08210d145e7d` |
| TLS 更新前 | `599db351165a1bf64b5616693066b0f2292d31a37d1333d73da6a50fefd8e3c5` | `0bf75da0343d0d12678a21aff4b989191d14f9534f84a9f4a3c4e8e754c49660` | `92194c24a3f1fea1193167237f69153c1caa96e88ca6feb0998123c760da4874` |
| 本轮交付构建 | `afd40e737ed535aa9db4ab3eca30e639496b75b6f250f9e56576c517701027c0` | `15fd75bc5be4b850ee04c5022e476e24e20f18155ef43ee35d8a67ab630faa35` | `11f611a26ae3b209289d35e4b9b754c51d597f39b9c1faaee2cb0eb6390b3727` |

## RTX 5090

[CUDA 帧池压测](../tests/cuda_endurance.py)对应独立的早期硬件测试构建。4 路并发运行 600.31 秒，3,535 次 64×32 NV12 上传、下载、逐行校验和资源释放全部通过。子进程 p99 为 885 毫秒。整卡显存起止均为 748 MiB，间隔 10 秒采样最高为 2,081 MiB。没有成功建立编码或解码会话。该结果无法验证视频编码能力、4K 负载或新构建的硬件兼容性。设备限制见[验证记录](VALIDATION.md)。

## 复测方式

使用 Python 3.11 或更高版本。先在准备环境编译原版客户端和生成样片。参考构建前缀 REF 应含 bin、include 和 lib。生成器需要支持测试图和 libx264，部署产物无需该工具。命令行与长期解码请分别放入全新的受限容器，保持相同路径和工作目录。例中的 BIN 和 LIB 对应解包后的 GNU 包。

```sh
REF=/opt/reference
BIN=/opt/ffmpeg-rs/bin
LIB=/opt/ffmpeg-rs/lib
mkdir -p target/endurance
cc -O1 -std=c11 -pthread -I"$REF/include" tests/abi_lifetime.c -L"$REF/lib" \
    -Wl,-rpath-link,"$REF/lib" -lavformat -lavcodec -lavutil -o target/endurance/client
ffmpeg -v error -f lavfi -i testsrc2=size=640x360:rate=25:duration=6 \
    -f lavfi -i sine=frequency=1000:sample_rate=48000:duration=6 \
    -threads 2 -c:v libx264 -pix_fmt yuv420p -g 25 -bf 2 -c:a aac -b:a 96k target/endurance/long.mp4
python3 tests/endurance.py --reference "$REF" --bin "$BIN" \
    --video target/endurance/long.mp4 --workers 32 --seconds 600
python3 tests/abi_endurance.py --client target/endurance/client --lib "$LIB" --workers 16 --rounds 10000
```

测试使用合成短片，不涵盖任意损坏数据、所有解码器、长期 4K 多路转码、进程崩溃恢复或整机资源竞争。没有 OOM 也不能证明所有调用路径都没有内存泄漏。
