#!/usr/bin/env python3
"""离线对照两个 ffprobe。样本只存在于临时目录，运行时无需联网或用户媒体。

先执行 cargo build --release --bin ffprobe，再运行
python3 tests/probe_compare.py --reference /path/to/original/ffprobe --generator /path/to/ffmpeg

参考程序应取自 FFmpeg 9.1.git（a969c0ca8a）。生成器需支持 lavfi、
libx264、AAC、libmp3lame、PCM、YUV4MPEG、Matroska、MPEG-TS 和 MP4。
该脚本独立于 cargo 构建及测试，只在需要核对上层命令兼容性时手动运行。
"""

import argparse
import json
from pathlib import Path
import shlex
import shutil
import subprocess
import sys
import tempfile


ROOT = Path(__file__).resolve().parents[1]
QUERIES = (
    "-show_entries format=duration -of default=nokey=1:noprint_wrappers=1",
    "-show_entries format=duration,size,format_name -of json",
    "-select_streams v:0 -show_entries stream=width,height -of csv=p=0:s=x",
    "-select_streams a:0 -show_entries stream=codec_name,codec_type,sample_rate,channels -of json",
    "-show_entries stream=index,codec_type,codec_name,width,height,pix_fmt,sample_rate,channels,duration -of json",
    "-show_entries stream=index,codec_type,codec_name,width,height,sample_rate,channels,duration -of compact",
    "-show_entries stream=index,codec_type,codec_name,width,height,sample_rate,channels,duration -of csv=p=0",
    "-show_entries stream=duration_ts,duration,avg_frame_rate,initial_padding,nb_frames,pix_fmt,start_time:format=duration -of compact",
    "-show_entries format=duration,bit_rate,format_name,format_long_name,start_time -of compact",
)


def executable(name):
    path = shutil.which(name)
    if path is None:
        raise argparse.ArgumentTypeError(f"找不到可执行文件 {name}")
    # 子进程在临时目录工作，先将所有程序路径转换为绝对路径。
    return Path(path).resolve()


def invoke(program, args, directory):
    command = [str(program), *args]
    try:
        result = subprocess.run(
            command, cwd=directory, stdin=subprocess.DEVNULL,
            capture_output=True, timeout=30, check=False,
        )
    except subprocess.TimeoutExpired as exc:
        raise RuntimeError(f"运行超过 30 秒，已终止 {shlex.join(command)}") from exc
    if result.returncode:
        detail = result.stderr.decode("utf-8", "replace").strip()
        raise RuntimeError(f"退出码 {result.returncode}，命令 {shlex.join(command)}\n{detail}")
    return result.stdout


def make_samples(generator, directory):
    # 先生成短小的单声道正弦波和 128×96 测试图，再用流复制生成多种容器。
    # 非整数毫秒时长能检出错误地使用 MP4 电影时基导致的舍入误差。
    rate_test = "-f lavfi -i testsrc2=size=128x96:rate=30000/1001:duration=0.43"
    samples = {
        "input.wav": "-f lavfi -i sine=duration=1.2 -c:a pcm_s16le",
        "input.mp3": "-i input.wav -metadata title=test -c:a libmp3lame",
        "input.mp4": "-f lavfi -i testsrc2=size=128x96:duration=0.8 -i input.wav -c:v libx264 -c:a aac",
        "input.ts": "-i input.mp4 -c copy",
        "input.y4m": "-i input.mp4 -an",
        "exact.mp4": f"{rate_test} -c:v libx264",
        "exact2.mp4": f"{rate_test} -f lavfi -i sine=frequency=700:duration=0.433 -c:v libx264 -c:a aac",
        "exact.m4a": "-f lavfi -i sine=frequency=800:duration=0.1005 -c:a aac",
        "frag.mp4": "-i input.mp4 -c copy -movflags +frag_keyframe+empty_moov",
        "input.mkv": "-i input.mp4 -c copy",
    }
    for filename, spec in samples.items():
        invoke(generator, [
            "-nostdin", "-v", "error", "-filter_threads", "1", "-threads", "1",
            *shlex.split(spec), "-threads", "1", filename,
        ], directory)
    return samples


def main():
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("--reference", type=executable, required=True, help="原版 ffprobe 路径")
    parser.add_argument("--candidate", type=executable, default=str(ROOT / "target/release/ffprobe"),
                        help="Rust 版路径，默认 target/release/ffprobe")
    parser.add_argument("--generator", type=executable, default="ffmpeg",
                        help="离线样本生成器，默认使用 PATH 中的 ffmpeg")
    args = parser.parse_args()
    if args.reference.samefile(args.candidate):
        parser.error("待测程序与基准程序指向同一文件")
    failures = 0
    with tempfile.TemporaryDirectory(prefix="ffprobe-compare-") as directory:
        samples = make_samples(args.generator, directory)
        for filename in samples:
            for query in QUERIES:
                command = ["-v", "error", *shlex.split(query), filename]
                try:
                    original = invoke(args.reference, command, directory)
                    candidate = invoke(args.candidate, command, directory)
                    # JSON 按字段和值比对，忽略无语义的缩进和键顺序。其余输出逐字节比对。
                    if query.endswith("-of json"):
                        original = json.loads(original)
                        candidate = json.loads(candidate)
                    if original != candidate:
                        raise RuntimeError(f"原版输出 {original!r}\nRust 输出 {candidate!r}")
                except (RuntimeError, ValueError) as exc:
                    failures += 1
                    print(f"未通过 {shlex.join(command)}\n{exc}", file=sys.stderr)
    total = len(samples) * len(QUERIES)
    print(f"{len(samples)} 个样本，每个执行 {len(QUERIES)} 条查询，通过 {total - failures}/{total}")
    return int(failures != 0)


if __name__ == "__main__":
    try:
        sys.exit(main())
    except (OSError, RuntimeError) as error:
        sys.exit(str(error))
