#!/usr/bin/env python3
"""录制独立原版的音频滤镜逐包结果，在 Rust CLI 上校验声道顺序、帧边界和时间戳。"""
import argparse
import json
from pathlib import Path
import struct
import subprocess
import tempfile
import wave


def generate(root, name, channels, length, seed):
    # 左右声道使用不同序列，样本数故意避开常见的整帧长度。
    path = root / f"{name}.wav"
    with wave.open(str(path), "wb") as out:
        out.setparams((channels, 2, 32000, length, "NONE", ""))
        out.writeframes(b"".join(
            struct.pack("<h", ((t * (41 + c) + c * 367 + seed) % 4096) - 2048)
            for t in range(length) for c in range(channels)))
    return str(path)


def cases(root):
    mono = generate(root, "mono", 1, 12123, 0)
    right = generate(root, "right", 1, 9347, 918)
    stereo = generate(root, "stereo", 2, 16913, 239)
    stereo2 = generate(root, "stereo2", 2, 10237, 920)
    stereo3 = generate(root, "stereo3", 2, 3901, 168)
    surround = generate(root, "surround", 6, 9103, 107)
    for name, opt in (
        ("samples", "asegment=samples=2112|4917|+2279"),
        ("time", "asegment=timestamps=0.015|+0.25|0.5"),
        ("map", "channelmap=FR|FL:stereo"),
        ("split", "asetnsamples=517:p=0,channelsplit"),
    ):
        yield name, ["-i", stereo, "-filter_complex", opt]
    yield "surround", ["-i", surround, "-filter_complex", "channelmap=map=1|3|2|0|5|4:channel_layout=5.1"]
    yield "merge", ["-i", mono, "-i", right, "-filter_complex",
                    "[1:a][0:a]amerge[a]", "-map", "[a]"]
    yield "join", ["-i", mono, "-i", right, "-filter_complex", "join"]
    yield "discard", ["-i", stereo, "-af",
                      "aresample=16000,asplit=3[a][b][c];[b]anullsink;"
                      "[a]atrim=end_sample=311;[c]anullsink"]
    for name, opt in (
        ("fade", "ns=875:c1=log:c2=exp"),
        ("short", "ns=6123:c1=qsin:c2=iqsin"),
        ("separate", "o=0:d=0.025:c1=tri:c2=par"),
    ):
        yield name, ["-i", stereo, "-i", stereo2, "-i", stereo3,
                     "-filter_complex", f"acrossfade=n=3:{opt}"]
    for fmt in ("s16le", "s24le", "s32le", "f32le", "f64le", "u8", "mulaw", "alaw"):
        yield fmt, ["-i", stereo, "-c", f"pcm_{fmt}"]


def containers(root, reference, candidate):
    # 除了完整文件逐字节相等，还要用两个解码器交叉读回，防止编解码同错。
    def run(binary, *opts):
        return subprocess.run([binary, "-nostdin", "-v", "error", *opts],
                              check=True, timeout=20, stdout=subprocess.PIPE).stdout

    samples = root / "stereo.wav"
    # 同一输入帧里连续切两次时，原版调度可能把残帧和后继帧合在一起。
    # 按轨逐字节校验，避免把帧调度差异误当成音频内容差异。
    dense = ["-i", samples, "-filter_complex", "asegment=samples=2112|3917|+2279",
             "-bitexact", "-f", "streamhash", "-"]
    if run(reference, *dense) != run(candidate, *dense):
        raise RuntimeError("密集分段的输出音轨与原版不同")
    reordered = ["-i", samples, "-filter_complex", "asegment=samples=1000|5000[p][q][r]",
                 "-map", "[q]", "-map", "[r]", "-map", "[p]", "-bitexact", "-f", "streamhash", "-"]
    if run(reference, *reordered) != run(candidate, *reordered):
        raise RuntimeError("分段标签映射顺序与原版不同")
    for container, formats in (
        ("nut", ("s8_planar", "s16be_planar", "s16le_planar", "s24le_planar",
                 "s32le_planar", "u16le", "u16be", "u24le", "u24be", "u32le", "u32be")),
        ("au", ("s8", "s16be", "s24be", "s32be", "f32be", "f64be", "alaw", "mulaw")),
    ):
        for fmt in formats:
            original = root / f"ref-{fmt}.{container}"
            port = root / f"port-{fmt}.{container}"
            opts = ["-i", samples, "-bitexact", "-c:a", f"pcm_{fmt}", "-f", container]
            run(reference, *opts, original)
            run(candidate, *opts, port)
            if original.read_bytes() != port.read_bytes():
                raise RuntimeError(f"{fmt} 封装结果与原版不同")
            raw = ["-f", "s16le", "-"]
            if run(reference, "-i", port, *raw) != run(candidate, "-i", original, *raw):
                raise RuntimeError(f"{fmt} 解码结果与原版不同")
    # 篡改 NUT 主头校验值，确保失败时既不会发布不完整的文件，也不会覆盖已有输出。
    damaged = root / "damaged.nut"
    data = bytearray((root / "ref-u24le.nut").read_bytes())
    data[data.index(bytes.fromhex("4e5311405bf2f9db")) - 1] ^= 0x20
    damaged.write_bytes(data)
    final = root / "existing.wav"
    final.write_bytes(b"keep")
    result = subprocess.run([candidate, "-nostdin", "-v", "error", "-xerror", "-y",
                             "-i", damaged, final], capture_output=True, timeout=20)
    if result.returncode <= 0 or final.read_bytes() != b"keep":
        raise RuntimeError("损坏的输入未被正确拒绝")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--reference", type=Path, default=Path("target/native/dist/bin/ffmpeg"))
    parser.add_argument("--candidate", type=Path, default=Path("target/release/ffmpeg"))
    args = parser.parse_args()
    if args.candidate.samefile(args.reference):
        parser.error("需要独立参考程序")
    root = Path(tempfile.mkdtemp(dir="target", prefix="audio-filter.")).resolve()
    print(root, flush=True)
    entries = [{"name": name, "args": ["-nostdin", "-v", "error", *opts,
                "-bitexact", "-f", "framecrc", "-"]} for name, opts in cases(root)]
    inputs = root / "inputs.jsonl"
    inputs.write_text("".join(json.dumps(item) + "\n" for item in entries))
    app = ["rust-anything", "app"]
    subprocess.run([*app, "record", root, "--name", "ffmpeg", "--inputs", inputs,
                    "--no-traps", "--", args.reference.resolve()], check=True, timeout=180)
    records = list((root / "rust/app-cases").glob("*.toml"))
    if len(records) != len(entries) or any("status.code = 0\n" not in r.read_text()
            or b"\n0," not in r.with_suffix(".stdout").read_bytes()
            or b"..." in r.with_suffix(".stdout").read_bytes() for r in records):
        raise RuntimeError("原版录制缺少有效帧")
    subprocess.run([*app, "replay", root, "--build", args.candidate.resolve()],
                   check=True, timeout=180)
    containers(root, args.reference, args.candidate)


if __name__ == "__main__":
    main()
