#!/usr/bin/env python3
"""生成独立低位信号，使用 rust-anything 逐个比对原版和 Rust 的输出摘要。"""
import argparse
import json
from pathlib import Path
import re
import struct
import subprocess
import tempfile
import wave


def samples(channel):
    # 发送 A、B 两种控制字，覆盖不匹配的增益、计时器到期及跨帧读取。
    stream = [0] * (4057 + channel)
    for prefix, code in [(5, 0x14), (6, 0x17 + channel), (6, 0x12), (5, 0x03)]:
        message = f"{0x7e0fa000 + prefix:032b}{code:08b}"
        if prefix == 6:
            message += f"{255 - code:08b}"
        stream.extend(map(int, message))
        stream.extend([0] * 1601)
    stream.extend([0] * 6001)
    history = 0
    for index, bit in enumerate(stream):
        # 解码时用最近第 5、23 位去扰，生成时按相同位异或。
        lsb = (bit ^ history >> 4 ^ history >> 22) & 1
        history = ((history << 1) | lsb) & 0xffffff
        yield (((index * (799 if channel else 197)) % 65536 - 32768) & ~1) | lsb


def cases():
    for depth in (24, 32):
        yield f"raw-{depth}", depth, None
        for mode in ("off", "lle", "pe", "cdt", "tgm"):
            spec = f"hdcd=analyze_mode={mode}:cdt_ms=100"
            yield f"linked-{mode}-{depth}", depth, spec
            yield f"independent-{mode}-{depth}", depth, spec + ":process_stereo=0"
        yield f"extended-{depth}", depth, "hdcd=force_pe=1"


def check_wave(root, reference, candidate):
    # 遍历所有 S16 输入值，附加一个样本覆盖 RIFF 的奇数字节补齐。
    with wave.open(str(root / "range.wav"), "wb") as wav:
        wav.setparams((1, 2, 44100, 0, "NONE", ""))
        wav.writeframes(struct.pack("<65537h", *range(-32768, 32768), 1))
    for codec in ("u8", "alaw", "mulaw", "s24le", "s32le", "f32le"):
        files = []
        for binary, label in ((reference, "reference"), (candidate, "rust")):
            path = root / f"{label}-{codec}.wav"
            subprocess.run([binary, "-v", "error", "-i", root / "range.wav",
                            "-c:a", f"pcm_{codec}", "-fflags", "+bitexact", path],
                           check=True, timeout=30)
            files.append(path.read_bytes())
        if not files[0] or files[0] != files[1]:
            raise RuntimeError(f"{codec} WAV 输出与原版不同")
    print("6/6 WAV 文件逐字节一致")


def check_precision(root, reference, candidate):
    # 输入含低位非零的负数与正数，可区分算术截位和浮点舍入。
    words = [((i * 2654435761) & 0xffffffff).to_bytes(4, "little") for i in range(65537)]
    for source, skip in (("s32le", 0), ("s24le", 1)):
        path = root / f"integer.{source}"
        path.write_bytes(b"".join(word[skip:] for word in words))
        for fmt in ("s16le", "s24le", "s32le", "u8", "alaw", "mulaw", "f32le"):
            args = ["-v", "error", "-f", source, "-ar", "44100", "-ac", "1",
                    "-i", path, "-f", fmt, "-"]
            expected = subprocess.check_output([reference, *args], timeout=30)
            actual = subprocess.check_output([candidate, *args], timeout=30)
            if not expected or expected != actual:
                raise RuntimeError(f"{source} 转 {fmt} 与原版不同")
    print("14/14 高位深 PCM 转换逐字节一致")


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("--reference", type=Path, required=True)
    parser.add_argument("--candidate", type=Path, default=Path("target/release/ffmpeg"))
    args = parser.parse_args()
    root = Path(tempfile.mkdtemp(dir="target", prefix="hdcd.")).resolve()
    print(root, flush=True)
    with wave.open(str(root / "stereo.wav"), "wb") as wav:
        wav.setparams((2, 2, 44100, 0, "NONE", ""))
        wav.writeframes(b"".join(struct.pack("<hh", l, r) for l, r in zip(samples(0), samples(1))))
    inputs = root / "cases.jsonl"
    items = list(cases())
    inputs.write_text("".join(json.dumps({
        "name": name,
        "args": ["-v", "error", "-i", "stereo.wav", *([] if spec is None else ["-af", spec]),
                 "-c:a", f"pcm_s{depth}le", "-f", "md5", "-"]
    }) + "\n" for name, depth, spec in items))
    run = ["rust-anything", "app"]
    subprocess.run([*run, "record", root, "--name", "hdcd", "--inputs", inputs, "--fresh",
                    "stereo.wav", "--no-traps", "--", args.reference.resolve()],
                   check=True, timeout=180)
    records = list((root / "rust/app-cases").glob("*.toml"))
    if len(records) != len(items):
        raise RuntimeError("HDCD 录制数量不符")
    for record in records:
        data = record.with_suffix(".stdout").read_bytes()
        if not re.fullmatch(b"MD5=[0-9a-f]{32}\n", data) or "status.code = 0\n" not in record.read_text():
            raise RuntimeError(f"原版未返回有效的 PCM 校验值 {record.name}")
    subprocess.run([*run, "replay", root], check=True, timeout=120)
    subprocess.run([*run, "replay", root, "--build", args.candidate.resolve()],
                   check=True, timeout=120)
    check_wave(root, args.reference.resolve(), args.candidate.resolve())
    check_precision(root, args.reference.resolve(), args.candidate.resolve())


if __name__ == "__main__":
    main()
