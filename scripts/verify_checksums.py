"""以原版二进制录制 ASCII 校验输出，原版与 Rust 再分别回放。"""
import argparse
import itertools
import json
from pathlib import Path
import shutil
import subprocess
import tempfile


def cases():
    for mode, track in itertools.product(
            ("framecrc", "framemd5", "framehash", "crc", "md5", "hash", "streamhash"),
            ("v", "a")):
        yield f"{mode}-{track}", ["-i", "av.mp4", "-map", f"0:{track}", "-f", mode, "-"]
    for mode in ("framecrc", "framemd5", "framehash"):
        yield f"{mode}-filter", ["-i", "av.mp4", "-an", "-bitexact", "-vf",
                                 "crop=80:48:2:4,hflip", "-frames:v", "5", "-f", mode, "-"]
    for name in ("sha512", "md5", "crc32", "adler32"):
        yield f"hash-{name}", ["-i", "av.mp4", "-an", "-f", "hash", "-hash", name, "-"]
    # 每个输入都由两份程序独立生成，逐帧比较尺寸、时间基、包长度和 CRC。
    for source, initial, middle, output in (
            ("yuv", "yuv444p10", "yuv420p10be", "yuv444p10le"),
            ("yuv", "yuv444p12", "p012le", "yuv444p12le"),
            ("yuv", "yuv444p", "nv12", "yuv444p"),
            ("yuv", "yuv444p16", "gray16be", "yuv444p16le"),
            ("rgb", "gbrp", "yuv420p", "gbrp"),
            ("rgb", "gbrp10", "yuv422p12le", "gbrp10le"),
            ("rgb", "rgb24", "yuv444p", "rgb24"),
            ("rgb", "gbrp12", "yuv440p", "gbrp12le")):
        signal = (f"{source}testsrc=s=37x25,format={initial},"
                  f"scale=flags=+accurate_rnd+bitexact:sws_dither=none,format={middle}")
        yield f"pixel-{initial}-{middle}", ["-bitexact", "-lavfi", signal, "-frames:v", "2",
                                             "-pix_fmt", output, "-f", "framecrc", "-"]
    yield "streamhash-legacy", ["-i", "av.mp4", "-f", "streamhash", "-format_version", "1", "-"]


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("--reference", type=Path, required=True)
    parser.add_argument("--candidate", type=Path, default=Path("target/release/ffmpeg"))
    parser.add_argument("--record-only", action="store_true")
    args = parser.parse_args()
    root = Path(tempfile.mkdtemp(dir="target", prefix="checksum.")).resolve()
    shutil.copy("tests/fixtures/av.mp4", root)
    inputs = root / "cases.jsonl"
    items = list(cases())
    inputs.write_text("".join(json.dumps({"name": name, "args": ["-v", "error", *cmd]}) + "\n"
                              for name, cmd in items))
    print(root, flush=True)
    run = ["rust-anything", "app"]
    subprocess.run([*run, "record", root, "--name", "checksums", "--inputs", inputs,
                    "--fresh", "av.mp4", "--no-traps", "--", args.reference.resolve()],
                   check=True, timeout=180)
    records = list((root / "rust/app-cases").glob("*.toml"))
    if len(records) != len(items):
        raise RuntimeError("录制数量不符")
    for record in records:
        data = record.with_suffix(".stdout").read_bytes()
        if b"[..]" in data or not data or "status.code = 0\n" not in record.read_text():
            raise RuntimeError(f"校验值为空、不稳定或原版执行失败 {record.name}")
    subprocess.run([*run, "replay", root], check=True, timeout=120)
    if not args.record_only:
        subprocess.run([*run, "replay", root, "--build", args.candidate.resolve()],
                       check=True, timeout=120)


if __name__ == "__main__":
    main()
