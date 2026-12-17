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
