#!/usr/bin/env python3
"""为并发测试生成同分辨率、不同长度和噪声的 4K 视频，仅离线制备时使用外部参考编码器。"""
import argparse
import hashlib
import json
from pathlib import Path
import subprocess


def generate(exe, directory, seconds, noise):
    path = directory / f"n{noise:02d}-{seconds:02d}s.mp4"
    options = ["-vf", f"noise=alls={noise}:allf=t+u:all_seed=638"] if noise else []
    subprocess.run([exe, "-v", "error", "-n", "-nostdin", "-f", "lavfi", "-i",
                    "testsrc2=size=3840x2160:rate=24", *options, "-frames:v", str(seconds*24),
                    "-c:v", "libx264", "-preset", "veryfast", "-threads", "3", "-crf", "19",
                    "-x264-params", "bframes=3:b-adapt=0:keyint=24:ref=3:scenecut=0",
                    "-pix_fmt", "yuv420p", "-an", "-movflags", "+faststart", path],
                   timeout=300, check=True)
    with path.open('rb') as src:
        digest = hashlib.file_digest(src, 'sha256').hexdigest()
    print(json.dumps(dict(file=path.name, seconds=seconds, noise=noise,
                          bytes=path.stat().st_size, sha256=digest)), flush=True)


if __name__ == '__main__':
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--encoder', type=Path, required=True, help='支持 libx264 的参考 ffmpeg')
    parser.add_argument('directory', type=Path)
    parser.add_argument('--seconds', nargs='+', type=int, default=[1, 3, 6])
    parser.add_argument('--noise', nargs='+', type=int, default=[0, 8, 18])
    args = parser.parse_args()
    if not all(1 <= n <= 60 for n in args.seconds) or not all(0 <= n <= 100 for n in args.noise):
        parser.error("时长允许 1 到 60 秒，噪声强度允许 0 到 100")
    args.directory.mkdir(parents=True, exist_ok=True)
    for seconds in args.seconds:
        for noise in args.noise:
            generate(args.encoder, args.directory, seconds, noise)
