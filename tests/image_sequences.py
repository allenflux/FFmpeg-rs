#!/usr/bin/env python3
"""比较两端独立生成的序列，用对端解码每张图片并回放逐帧的校验值。"""
import argparse
import json
from pathlib import Path
import random
import subprocess
import tempfile


def variants():
    for name, fmt in (("bmp", "bgr24"), ("ppm", "rgb24"), ("pgm", "gray"),
                      ("pam", "rgb24"), ("pam", "gray16be"), ("pam", "rgba"),
                      ("pam", "rgb48be"), ("pam", "monob"), ("pbm", "monow")):
        yield name, fmt, []
    for endian in ["le", "be"]:
        for color in ("gray", "gbrp"):
            yield "pfm", color + "f32" + endian, []
    for compression in ["none", "rle", "zip1", "zip16"]:
        for fmt in ["grayf32le", "gbrpf32le", "gbrapf32le"]:
            yield "exr", fmt, ["-compression", compression]


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--reference", type=Path, default=Path("target/native/dist/bin/ffmpeg"))
    parser.add_argument("--candidate", type=Path, default=Path("target/release/ffmpeg"))
    args = parser.parse_args()
    work = Path(tempfile.mkdtemp(dir="target", prefix="image-sequence.")).resolve()
    print(work, flush=True)
    src = work / "in.yuv"
    src.write_bytes(random.Random(43453).randbytes(66 * 38 * 3 // 2 * 3))
    base = ["-v", "error", "-nostdin"]
    enc = [*base, "-f", "rawvideo", "-s", "66x38", "-pix_fmt", "yuv420p", "-i", str(src),
           "-sws_flags", "accurate_rnd+bitexact", "-vf", "scale", "-frames", "3"]
    records = []

    def run(binary, argv):
        proc = subprocess.run([binary, *argv], capture_output=True, timeout=15)
        if proc.returncode:
            raise RuntimeError((binary, argv, proc.stderr))
        return proc.stdout

    for i, (ext, fmt, extra) in enumerate(variants()):
        ref, rust = [str(work / f"{i}-{variant}-%03d.{ext}") for variant in ("ref", "rust")]
        args_out = [*enc, "-pix_fmt", fmt, *extra]
        run(args.reference, [*args_out, ref])
        run(args.candidate, [*args_out, rust])
        if ext != "exr":
            for n in range(1, 4):
                if Path(ref % n).read_bytes() != Path(rust % n).read_bytes():
                    raise ValueError(f"{ext} {fmt} 第 {n} 张图压缩数据不一致")
        # EXR 允许文件头和块布局不同。用原版解码双方文件，防止读写两端同错。
        def decode(path):
            return [*base, "-i", path, "-pix_fmt", fmt, "-f", "framemd5", "-"]

        expected = run(args.reference, decode(ref))
        if run(args.reference, decode(rust)) != expected:
            raise ValueError(f"{fmt} 的交叉解码不一致")
        for tag, source in [("ref", ref), ("rust", rust)]:
            argv = decode(source)
            if run(args.candidate, argv) != expected:
                raise ValueError(f"{fmt} {tag} 解码不一致")
            records.append(dict(name=f"{i}-{tag}", args=argv))
    broken = work / "bad-01.pgm"
    dest = work / "protected"
    dest.write_bytes(b"original")
    for data, opts in [(b"P5\n2 2\n255\n123", []), (b"P5\n999999 999999\n255\n", []),
                       (b"P5\n1 1\n255\nZ", ["-format_whitelist", "mov"]),
                       (b"P5\n2 2\n255\n1234", ["-max_pixels", "3"])]:
        broken.write_bytes(data)
        proc = subprocess.run([args.candidate, *base, "-xerror", "-y", *opts, "-i",
                               work / "bad-%02d.pgm", "-f", "framemd5", dest],
                              capture_output=True, timeout=10)
        if (proc.returncode <= 0 or b"panicked" in proc.stderr or
                dest.read_bytes() != b"original" or list(work.glob("*.part"))):
            raise RuntimeError("损坏输入或输出清理行为异常")
    cases = work / "cases.jsonl"
    cases.write_text("".join(json.dumps(item)+"\n" for item in records))
    subprocess.run(["rust-anything", "app", "record", work, "--name", "ffmpeg", "--inputs",
                    cases, "--no-traps", "--", args.reference.resolve()], check=True, timeout=120)
    if len(list((work / "rust/app-cases").glob("*.toml"))) != len(records):
        raise RuntimeError("原版录制不完整")
    subprocess.run(["rust-anything", "app", "replay", work, "--build", args.candidate.resolve()],
                   check=True, timeout=120)


if __name__ == "__main__":
    main()
