"""在 ARM64 上用原版和本项目逐字节对照 AAC 解码。只用于手动离线回归。"""
import argparse
from array import array
import math
from pathlib import Path
import random
import struct
import subprocess
import sys
import tempfile
import wave


def run(exe, source, *args):
    cmd = [exe, "-v", "error", "-y", "-i", source, "-map", "0:a", *args]
    return subprocess.run(cmd, check=True, stdout=subprocess.PIPE, timeout=30).stdout


def generate(reference, directory, name, rate, channels):
    # 单独造样，避免两端的编码器差异干扰解码比较。
    source = directory / f"{name}.wav"
    dest = source.with_suffix(".mp4")
    values = array("h")
    rnd = random.Random(15)
    for index in range(rate):
        for channel in range(channels):
            if name == "noise":
                value = rnd.randrange(-30000, 30000)
            elif name == "pulse":
                value = 30000 if index % 1024 == 0 else 0
            else:
                phase = math.tau * (channel * 113 + 425) * index / rate
                value = round(30000 * math.sin(phase))
            values.append(value)
    if sys.byteorder != "little":
        values.byteswap()
    with wave.open(str(source), "wb") as out:
        out.setparams((channels, 2, rate, rate, "NONE", "not compressed"))
        out.writeframes(values.tobytes())
    run(reference, source, "-c:a", "aac", dest)
    return dest


def floats(exe, source, wav):
    # 容器头允许不同，只比较 data 块内的全部浮点数，含末包裁剪。
    run(exe, source, "-c:a", "pcm_f32le", "-f", "wav", wav)
    data = wav.read_bytes()
    if data[:4] != b"RIFF" or data[8:12] != b"WAVE":
        raise ValueError(f"{wav} 缺少 WAV 文件头")
    offset = 12
    while offset + 8 <= len(data):
        name, length = struct.unpack_from("<4sI", data, offset)
        offset += 8
        if offset + length > len(data):
            raise ValueError(f"{wav} 的 {name} 块被截断")
        if name == b"data":
            return data[offset:offset + length]
        offset += length + length % 2
    raise ValueError(f"{wav} 缺少音频数据")


def compare(source, field, expected, actual):
    if not expected or len(expected) != len(actual):
        raise AssertionError(f"{source.name} {field} 长度 {len(expected)} 与 {len(actual)}")
    if expected != actual:
        index = next(i for i, (x, y) in enumerate(zip(expected, actual)) if x != y)
        raise AssertionError(f"{source.name} {field} 第一个差异位于字节 {index}")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--reference", type=Path, required=True, help="原版 9.1.git ffmpeg")
    parser.add_argument("--candidate", type=Path, required=True, help="Rust ffmpeg")
    args = parser.parse_args()
    ref, rust = args.reference.resolve(), args.candidate.resolve()
    if ref.samefile(rust):
        parser.error("原版和候选程序不能是同一个文件")
    cases = [
        ("mono48", 48000, 1),
        ("mono32", 32000, 1),
        ("stereo44", 44100, 2),
        ("stereo48", 48000, 2),
        ("noise", 48000, 2),
        ("pulse", 16000, 1),
    ]
    with tempfile.TemporaryDirectory() as temp:
        directory = Path(temp)
        sources = [Path(__file__).resolve().parent / "fixtures/av.mp4"]
        sources.extend(generate(ref, directory, *case) for case in cases)
        for source in sources:
            raw = ("-c:a", "pcm_s16le", "-f", "s16le", "-")
            checksum = ("-f", "framecrc", "-")
            expected = run(ref, source, *raw)
            compare(source, "S16", expected, run(rust, source, *raw))
            expected_f32 = floats(ref, source, directory / "reference.wav")
            if len(expected_f32) != len(expected) * 2:
                raise AssertionError("原版 S16 和 F32 采样数不符")
            compare(source, "F32", expected_f32, floats(rust, source, directory / "candidate.wav"))
            compare(source, "framecrc", run(ref, source, *checksum), run(rust, source, *checksum))
            print(f"{source.name} 通过，共 {len(expected) // 2} 个采样")


if __name__ == "__main__":
    main()
