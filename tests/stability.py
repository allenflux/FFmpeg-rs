#!/usr/bin/env python3
"""使用临时生成的媒体验证服务端常见边界。无需外部素材或网络。

先执行 cargo build --release --bins，然后从仓库根目录运行
python3 tests/stability.py --reference-probe /path/to/ffprobe
生成器需支持 lavfi、libx264、AAC、MP4、Matroska 和 MPEG-TS。
默认每个 Rust 子进程请求 1 核和 256 MiB，最多两个并发转码。
Linux 的硬限制和内存事件另由 tests/server_limits.py 在专用 cgroup 内检查。
"""
import argparse
from concurrent.futures import ThreadPoolExecutor
import json
import os
from pathlib import Path
import shutil
import struct
import subprocess
import sys
import tempfile
import time


ROOT = Path(__file__).resolve().parents[1]


def resolve(name):
    path = shutil.which(str(name))
    if not path:
        raise argparse.ArgumentTypeError(f"找不到可执行文件 {name}")
    return Path(path).resolve()


def require(condition, message):
    if not condition:
        raise RuntimeError(message)


class Suite:
    def __init__(self, args, work):
        self.generator = args.generator
        self.reference = args.reference_probe
        self.ffmpeg = resolve(args.bin_dir / "ffmpeg")
        self.ffprobe = resolve(args.bin_dir / "ffprobe")
        require(not self.generator.samefile(self.ffmpeg), "生成器不能是待测程序")
        require(not self.reference.samefile(self.ffprobe), "基准不能是待测程序")
        self.work = work
        self.workers = args.workers
        self.deadline = time.monotonic() + args.timeout
        self.passed = 0

    def call(self, exe, *args, budget=256, fail=False, timeout=25):
        left = min(timeout, self.deadline - time.monotonic())
        require(left > 0, "测试超时")
        env = dict(os.environ, FFMPEG_RS_CPU_CORES="1", FFMPEG_RS_MEMORY_MB=str(budget),
                   FFMPEG_RS_NETWORK="0", RAYON_NUM_THREADS="1", OMP_NUM_THREADS="1")
        cmd = [exe, "-v", "error", *args]
        result = subprocess.run(cmd, cwd=self.work, env=env, stdin=subprocess.DEVNULL,
                                stdout=subprocess.PIPE, stderr=subprocess.PIPE, timeout=left)
        reason = result.stderr.decode(errors="replace")
        require(result.returncode >= 0 and "panicked at" not in reason and
                "memory allocation of" not in reason, f"子进程异常退出 {cmd} {result.returncode} {reason[:500]}")
        require((result.returncode != 0) == fail, f"退出码异常 {result.returncode} {cmd} {reason[:500]}")
        return result.stdout

    def generate(self, *args):
        self.call(self.generator, "-nostdin", "-filter_threads", "1", "-threads", "1", *args)

    def probe(self, exe, path, *args, budget=256):
        return json.loads(self.call(exe, "-of", "json", *args, path, budget=budget))

    def compare(self, path, *args):
        ref = self.probe(self.reference, path, *args)
        got = self.probe(self.ffprobe, path, *args)
        require(ref == got, f"{path} 字段不符 {args} 基准 {str(ref)[:350]} 实际 {str(got)[:350]}")
        return got

    def ok(self, label):
        self.passed += 1
        print(f"通过 {self.passed}  {label}", flush=True)

    def video(self):
        # 同一条视频的前半段 15 fps，后半段 10 fps，保留原始时间戳间隔和 B 帧。
        self.generate("-f", "lavfi", "-i", "testsrc2=size=160x96:rate=30:duration=2",
                      "-f", "lavfi", "-i", "sine=frequency=440:sample_rate=48000:duration=2",
                      "-vf", "select='if(lt(n,30),not(mod(n,2)),not(mod(n,3)))'",
                      "-fps_mode", "vfr", "-c:v", "libx264", "-threads:v", "1", "-g", "12",
                      "-preset", "veryfast", "-c:a", "aac", "-threads:a", "1", "vfr.mp4")
        query = ("-count_frames", "-count_packets", "-show_entries",
                 "stream=index,codec_name,nb_read_packets,nb_read_frames")
        self.compare("vfr.mp4", *query)
        rows = self.compare("vfr.mp4", "-select_streams", "v:0", "-show_entries",
                            "packet=stream_index,pts,dts,pts_time,size,pos,flags")["packets"]
        pts = sorted(r["pts"] for r in rows)
        require(len({b-a for a, b in zip(pts, pts[1:])}) > 1, "生成器没有保留可变帧率")
        self.compare("vfr.mp4", "-select_streams", "v:0", "-show_entries",
                     "frame=pts,pts_time,width,height,key_frame,pict_type,pkt_pos,pkt_size")
        self.compare("vfr.mp4", "-select_streams", "v:0", "-read_intervals", "1%+#3",
                     "-show_entries", "packet=pts,dts,pos,size")
        self.ok("VFR 包时间戳、B 帧重排、区间定位及音视频计数")
        self.generate("-display_rotation:v:0", "90", "-i", "vfr.mp4", "-c", "copy", "rotate.mp4")
        rotated = self.compare("rotate.mp4", "-select_streams", "v", "-show_entries",
                               "stream=width,height:stream_side_data=rotation")
        require(rotated["streams"][0]["side_data_list"][0]["rotation"] == 90, "旋转信息丢失")
        self.ok("MP4 显示矩阵和 90 度旋转")
        (self.work / "chapter.txt").write_text(
            ";FFMETADATA1\n[CHAPTER]\nTIMEBASE=1/1000\nSTART=0\nEND=1000\ntitle=开始\n"
            "[CHAPTER]\nTIMEBASE=1/1000\nSTART=1000\nEND=2000\ntitle=结束\n", encoding="utf-8")
        self.generate("-i", "vfr.mp4", "-i", "chapter.txt", "-map", "0", "-map_chapters", "1",
                      "-c", "copy", "chapters.mp4")
        chapters = self.compare("chapters.mp4", "-show_chapters")
        require(len(chapters["chapters"]) == 2, "标题章节数不匹配")
        self.ok("MP4 双章节和中文标签")
        for name in ("input.mkv", "input.ts"):
            self.generate("-i", "vfr.mp4", "-c", "copy", name)
            self.compare(name, *query)
        self.compare("input.ts", "-show_entries",
                     "program=program_id,program_num,nb_streams,pmt_pid,pcr_pid:program_tags:program_stream=index,codec_name")
        self.ok("MKV、TS 音视频计数与 TS 节目表")

    def large(self):
        # 单帧 4K 用于验证低预算时在解码前拒绝，并验证无需解码的读包和复制。
        self.generate("-f", "lavfi", "-i", "color=c=black:size=3840x2160:rate=1:duration=1",
                      "-c:v", "libx264", "-preset", "ultrafast", "-threads:v", "1", "-frames:v", "1", "4k.mp4")
        self.compare("4k.mp4", "-count_packets", "-show_entries", "stream=width,height,nb_read_packets")
        self.call(self.ffprobe, "-count_frames", "-show_entries", "stream=nb_read_frames", "4k.mp4",
                  budget=128, fail=True)
        self.call(self.ffmpeg, "-i", "4k.mp4", "-c:v", "libx264", "refused.mp4", budget=128, fail=True)
        require(not (self.work / "refused.mp4").exists(), "超预算任务留下了已发布的输出")
        self.call(self.ffmpeg, "-i", "4k.mp4", "-c", "copy", "4k-copy.mp4")
        copied = self.probe(self.reference, "4k-copy.mp4", "-count_frames", "-show_entries",
                            "stream=width,height,nb_read_frames")
        require(copied["streams"] == [{"width": 3840, "height": 2160, "nb_read_frames": "1"}],
                f"4K 复制结果错误 {copied}")
        self.ok("4K 读包和无损复制，128 MiB 预算提前拒绝解码及转码")

    def long(self):
        # 以低帧率和小分辨率控制测试成本，索引跨越 30 分钟。
        self.generate("-f", "lavfi", "-i", "color=c=blue:size=96x64:rate=3:duration=1800",
                      "-c:v", "libx264", "-g", "15", "-preset", "ultrafast", "-threads:v", "1", "long.mp4")
        result = self.compare("long.mp4", "-count_packets", "-show_entries",
                              "stream=nb_read_packets,duration")
        require(result["streams"][0]["nb_read_packets"] == "5400", "长视频包数不符")
        self.compare("long.mp4", "-read_intervals", "1795%+#3", "-show_entries",
                     "packet=pts_time,dts_time,size,pos,flags")
        self.call(self.ffmpeg, "-ss", "1795", "-i", "long.mp4", "-t", "2", "-c", "copy", "tail.mp4")
        clip = self.probe(self.reference, "tail.mp4", "-count_frames", "-show_entries", "stream=nb_read_frames")
        require(clip["streams"][0]["nb_read_frames"] == "6", f"尾段未完整解码 {clip}")
        self.ok("30 分钟视频、5400 包、尾部索引定位及裁剪")

    def malformed(self):
        cases = [
            b"", b"bad container", b"\x00\x00\x00\x10ftypisom\x00\x00\x00\x00" +
            struct.pack(">I", 0x7fffffff) + b"moov",
            b"RIFF\xff\xff\xff\xffWAVEfmt \x10\x00\x00",
            (self.work / "vfr.mp4").read_bytes()[:128],
        ]
        for i, data in enumerate(cases):
            path = self.work / f"broken-{i}.mp4"
            path.write_bytes(data)
            out = self.call(self.ffprobe, "-show_error", "-show_format", "-of", "json", path, fail=True, timeout=5)
            require(json.loads(out)["error"]["code"] < 0, f"错误码不规范 {i}")
            self.call(self.ffmpeg, "-i", path, "-c", "copy", "broken.mp4", fail=True, timeout=5)
            require(not (self.work / "broken.mp4").exists(), "损坏输入产生了输出")
        self.ok("五种空文件、截断和异常长度，检查退出码及清理")

    def parallel(self):
        def worker(number):
            output = f"worker-{number}.mp4"
            self.call(self.ffmpeg, "-i", "vfr.mp4", "-an", "-vf", "scale=96:64",
                      "-c:v", "libx264", "-threads", "64", "-preset", "fast", output)
            info = self.probe(self.reference, output, "-count_frames", "-show_entries",
                              "stream=width,height,nb_read_frames")
            require(info["streams"] == [{"width": 96, "height": 64, "nb_read_frames": "25"}],
                    f"并发任务 {number} 输出有误 {info}")
        with ThreadPoolExecutor(max_workers=self.workers) as pool:
            list(pool.map(worker, range(self.workers * 2)))
        self.ok(f"并发 {self.workers} 路，共 {self.workers * 2} 个转码输出均可完整解码")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--bin-dir", type=Path, default=ROOT / "target/release")
    parser.add_argument("--generator", type=resolve, default="ffmpeg")
    parser.add_argument("--reference-probe", type=resolve, default="ffprobe")
    parser.add_argument("--workers", type=int, choices=(1, 2, 3, 4), default=2)
    parser.add_argument("--timeout", type=int, default=120, help="整组测试限时秒数")
    args = parser.parse_args()
    start = time.monotonic()
    with tempfile.TemporaryDirectory(prefix="ffmpeg-rs-stability-") as directory:
        suite = Suite(args, Path(directory))
        suite.video()
        suite.large()
        suite.long()
        suite.malformed()
        suite.parallel()
        print(f"共通过 {suite.passed} 项，耗时 {time.monotonic()-start:.2f} 秒")


if __name__ == "__main__":
    try:
        main()
    except (OSError, RuntimeError, ValueError, subprocess.TimeoutExpired) as error:
        print(error, file=sys.stderr)
        sys.exit(1)
