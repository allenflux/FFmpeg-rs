#!/usr/bin/env python3
"""H.264 低码率回归。由独立参考程序逐帧解码，按视频包的实际大小计算码率。"""
import argparse
from fractions import Fraction
import json
from pathlib import Path
import re
import subprocess
import tempfile


def run(*argv):
    return subprocess.run(argv, check=True, stdin=subprocess.DEVNULL, capture_output=True,
                          text=True, timeout=120)


def inspect(ref, path):
    data = json.loads(run(ref / 'ffprobe', '-v', 'error', '-select_streams', 'v:0',
                          '-count_frames', '-show_entries',
                          'stream=width,height,avg_frame_rate,duration,nb_read_frames,codec_name:packet=size,pts_time',
                          '-of', 'json', path).stdout)
    video, = data['streams']
    packets = data['packets']
    frames = int(video['nb_read_frames'])
    assert frames == len(packets) > 0
    timestamps = sorted(Fraction(p['pts_time']) for p in packets)
    return video, timestamps, sum(int(p['size']) for p in packets)


def check(args, tmp, fps, kbps, profile):
    src = args.samples / ('sixty.mp4' if fps == 60 else 'thirty.mp4')
    dst = tmp / f'{fps}-{kbps}-{profile}.mp4'
    opts = ['-profile:v', profile] if profile else []
    run(args.bin / 'ffmpeg', '-v', 'error', '-y', '-i', src, '-c:v', 'libx264',
        *opts, '-b:v', f'{kbps}k', '-an', '-movflags', '+faststart', dst)
    original, pts, _ = inspect(args.reference, src)
    actual, out_pts, total = inspect(args.reference, dst)
    assert int(original['nb_read_frames']) == 4 * fps
    assert Fraction(original['avg_frame_rate']) == fps
    assert original == actual and pts == out_pts, (original, actual)
    rate = 8 * total / float(actual['duration']) / 1000
    result = run(args.reference / 'ffmpeg', '-nostdin', '-xerror', '-i', src, '-i', dst,
                 '-filter_complex', '[0:v]settb=AVTB[a];[1:v]settb=AVTB[b];[a][b]ssim',
                 '-an', '-f', 'null', '-')
    ssim = float(re.search(r'All:([0-9.]+)', result.stderr).group(1))
    print(f'{fps} fps {profile or "default"} {kbps} -> {rate:.3f} kb/s, '
          f'{len(pts)} frames, SSIM {ssim:.6f}', flush=True)
    # 容差仅适用于这组四秒运动测试片。平均码率不保证单帧或每秒恒定。
    assert abs(rate / kbps - 1) < .05
    assert ssim > (.89 if kbps >= 300 else .80)


if __name__ == '__main__':
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('samples', type=Path, help='含 thirty.mp4、sixty.mp4 的服务样片目录')
    parser.add_argument('--bin', type=Path, default=Path('target/release'))
    parser.add_argument('--reference', type=Path, default=Path('target/native/dist/bin'))
    args = parser.parse_args()
    with tempfile.TemporaryDirectory() as work:
        for case in [(30, 300, ''), (60, 300, ''), (60, 250, ''), (60, 450, ''),
                     (60, 300, 'main'), (60, 300, 'baseline')]:
            check(args, Path(work), *case)
