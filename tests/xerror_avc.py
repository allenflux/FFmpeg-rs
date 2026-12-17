#!/usr/bin/env python3
"""对照 9.1.git 的 -xerror，验证坏 AVC 样本不能被静默丢弃、覆盖已有的输出文件。"""
import argparse
import json
from pathlib import Path
from subprocess import PIPE, run
from tempfile import TemporaryDirectory


def variants(data, sample):
    # 只改一个非关键帧，其位置和长度来自原版 ffprobe，不依赖固定的文件偏移。
    pos = int(sample["pos"])
    size = int(sample["size"])
    end = pos + size
    assert size > 64 and end < len(data)
    assert int.from_bytes(data[pos:pos + 4], "big") == size - 4
    assert data[pos + 4] & 31 == 1
    avcc = data.index(b"avcC") + 4
    assert data[avcc] == 1 and data[avcc + 4] & 3 == 3
    yield "长度前缀溢出", data[:pos] + b"\xff" * 4 + data[pos + 4:]
    yield "NAL 禁止位", data[:pos + 4] + bytes([data[pos + 4] | 128]) + data[pos + 5:]
    yield "切片清零", data[:pos + 4] + bytes(size - 4) + data[end:]
    yield "切片首位翻转", data[:pos + 5] + bytes([data[pos + 5] ^ 128]) + data[pos + 6:]
    yield "仅有 SEI", data[:pos + 4] + b"\x06" + data[pos + 5:]
    yield "切片数据清零", data[:pos + 6] + bytes(size // 2) + data[pos + 6 + size // 2:]
    yield "avcC 参数集长度损坏", data[:avcc + 6] + b"\xff\xff" + data[avcc + 8:]
    yield "SPS 损坏", data[:avcc + 9] + bytes(10) + data[avcc + 19:]
    yield "样本中间截断", data[:pos + size // 2]


def decode(binary, source, output, transcode=False):
    mode = ["-c:v", "libx264", "-pix_fmt", "yuv420p"] if transcode else ["-f", "rawvideo"]
    return run([binary, "-v", "error", "-xerror", "-y", "-i", source, "-an", *mode, output],
               stdout=PIPE, stderr=PIPE, timeout=30)


def verify(args, directory, fmt):
    source = directory / "input.mp4"
    run([args.generate, "-v", "error", "-y", "-f", "lavfi", "-i",
         "testsrc2=size=176x144:rate=24:duration=1", "-c:v", "libx264",
         "-pix_fmt", fmt, "-movflags", "+faststart", source], check=True, timeout=30)
    probe = run([args.reference / "ffprobe", "-v", "error", "-show_packets", "-of", "json", source],
                stdout=PIPE, check=True, timeout=30)
    packets = json.loads(probe.stdout)["packets"]
    assert len(packets) == 24 and any(p["pts"] != p["dts"] for p in packets)
    original = args.reference / "ffmpeg"
    expected = directory / "expected.raw"
    output = directory / "actual.raw"
    assert decode(original, source, expected).returncode == 0
    assert decode(args.candidate, source, output).returncode == 0
    assert output.read_bytes() == expected.read_bytes() and output.stat().st_size > 0
    damaged = directory / "damaged.mp4"
    dest = directory / "result.mp4"
    count = 0
    for name, content in variants(source.read_bytes(), packets[11]):
        damaged.write_bytes(content)
        baseline = decode(original, damaged, expected)
        assert baseline.returncode == (-1094995529 & 255), (fmt, name, baseline.stderr)
        output.unlink(missing_ok=True)
        sentinel = b"previous-output"
        dest.write_bytes(sentinel)
        for path in [output, dest]:
            trial = decode(args.candidate, damaged, path, path == dest)
            assert trial.returncode == baseline.returncode, (fmt, name, trial.returncode, trial.stderr)
            assert b"panicked" not in trial.stderr
            count += 1
        assert not output.exists() and dest.read_bytes() == sentinel, (fmt, name)
    print(f"{fmt} 正常帧逐字节一致，{count} 项损坏输入检查通过")


if __name__ == "__main__":
    parser = argparse.ArgumentParser()
    parser.add_argument("--generate", default="ffmpeg", help="带 libx264 的造样程序")
    parser.add_argument("--reference", type=Path, default=Path("target/native/dist/bin"))
    parser.add_argument("--candidate", type=Path, default=Path("target/release/ffmpeg"))
    options = parser.parse_args()
    with TemporaryDirectory(prefix="ffmpeg-avc-") as tmp:
        for pixel_format in ("yuv420p", "yuv420p10le"):
            verify(options, Path(tmp), pixel_format)
