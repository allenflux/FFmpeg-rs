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
                      ("pam", "rgb48be"), ("pam", "monob"), ("pbm", "monow"),
                      ("qoi", "rgb24"), ("qoi", "rgba"), ("xwd", "rgb24"),
                      ("xwd", "gray"), ("xwd", "rgba"), ("xwd", "rgb555be"),
                      ("xwd", "rgb565be"), ("xwd", "monow"),
                      ("pcx", "rgb24"), ("tga", "bgr24"), ("sun", "bgr24"),
                      ("xbm", "monow"), ("wbmp", "monob")):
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
    parser.add_argument("--samples", type=Path, help="上游 FATE 样片目录，用于 PNG 和 APNG 差分")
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
        if ext in ("pam", "pfm") and fmt.endswith("be"):
            argv = [*base, "-i", ref % 1, "-f", "framecrc", "-"]
            if run(args.reference, argv) != run(args.candidate, argv):
                raise ValueError(f"{fmt} 默认像素端序不一致")
            records.append(dict(name=f"native-{i}", args=argv))
    # 单图探测和显式模板是不同的输入格式，file: 路径和本地路径要一致。
    pgm = work / "single.pgm"
    pgm.write_bytes(b"P5\n2 2\n255\nABCD")
    for prefix in ("", "file:"):
        for allow in ("pgm_pipe", "image2"):
            argv = [*base, "-format_whitelist", allow, "-i", prefix+str(pgm), "-f", "framecrc", "-"]
            ref = subprocess.run([args.reference, *argv], capture_output=True, timeout=15)
            port = subprocess.run([args.candidate, *argv], capture_output=True, timeout=15)
            if (bool(ref.returncode) != bool(port.returncode) or ref.stdout != port.stdout or
                    port.returncode < 0 or b"panicked" in port.stderr):
                raise ValueError(f"{prefix} 单张 PGM 的 {allow} 白名单行为不一致")
    # Y4M 的每帧前有独立的帧头。使用非整帧率，检查两端的时间基与像素校验值。
    for fmt in ("yuv420p", "yuv422p", "yuv444p", "yuv411p", "gray"):
        name = work / f"{fmt}.y4m"
        encode = [*base, "-f", "rawvideo", "-s", "66x38", "-pix_fmt", "yuv420p",
                  "-framerate", "30000/1001", "-i", src, "-sws_flags", "accurate_rnd+bitexact",
                  "-pix_fmt", fmt, "-y", name]
        run(args.reference, encode)
        expected = name.read_bytes()
        run(args.candidate, encode)
        if name.read_bytes() != expected:
            raise ValueError(f"Y4M {fmt} 文件不一致")
        argv = [*base, "-i", str(name), "-pix_fmt", fmt, "-f", "framemd5", "-"]
        if run(args.reference, argv) != run(args.candidate, argv):
            raise ValueError(f"Y4M {fmt} 解码不一致")
        records.append(dict(name="y4m-" + fmt, args=argv))
    if args.samples:
        clips = ["apng/clock.png", "apng/015.png", "apng/o_sample.png",
                 "apng/apng_out_of_order_frames.png", "apng/alogo.png"]
        for suffix in ("int_rgb24", "rgb24", "gray8", "gray16", "rgba", "rgb48", "rgba64", "ya8", "ya16"):
            clips.append(f"png1/lena-{suffix}.png")
        for clip in clips:
            src = str((args.samples / clip).resolve(strict=True))
            opts = [] if clip.startswith("apng/") else ["-pix_fmt", "rgb24"]
            argv = [*base, "-i", src, "-sws_flags", "+accurate_rnd+bitexact", *opts, "-f", "framecrc", "-"]
            if run(args.reference, argv) != run(args.candidate, argv):
                raise ValueError(f"{clip} 帧内容或时序不同")
            records.append(dict(name="png-" + Path(clip).stem, args=argv))
        for force in (False, True):
            path = args.samples / "png1/feed_4x_concat.png"
            argv = [*base, *(["-f", "image2pipe"] if force else []), "-i", str(path.resolve()),
                    "-pix_fmt", "rgba", "-f", "framecrc", "-"]
            if run(args.reference, argv) != run(args.candidate, argv):
                raise ValueError("拼接的 PNG 帧数或时序不一致")
            records.append(dict(name=f"png-stream-{force}", args=argv))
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
    for ext, data in [
        ("qoi", b"qoif" + (1).to_bytes(4, "big") * 2 + bytes([3, 0, 253])),
        ("xwd", bytes(100)), ("pcx", bytes(128)), ("xbm", b"#define image_width 256"),
        ("wbmp", bytes([0, 0, 255, 255, 255, 255, 255])),
        ("y4m", b"YUV4MPEG2 W16 H8 F25:1 C420p10\nFRAME\n" + bytes(192)),
        ("y4m", b"YUV4MPEG2 W8192 H8192 C444 F25:1\nFRAME\n"),
    ]:
        path = work / ("broken." + ext)
        path.write_bytes(data)
        proc = subprocess.run([args.candidate, *base, "-xerror", "-y", "-max_pixels", "4096",
                               "-i", path, "-f", "framemd5", dest], capture_output=True, timeout=10)
        if (proc.returncode <= 0 or b"panicked" in proc.stderr or
                dest.read_bytes() != b"original" or list(work.glob("*.part"))):
            raise RuntimeError(f"损坏的 {ext} 输入应报错并保留旧文件")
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
