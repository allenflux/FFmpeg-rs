#!/usr/bin/env python3
"""原版录制、Rust 回放和二进制输出对照。读本地 FATE 素材，不修改参考文件。"""
import argparse
import json
from pathlib import Path
import re
import subprocess
import tempfile


def cases():
    for fmt, src, bsf in [
        ("h264", "h264-conformance/FM1_BT_B.h264", "h264_metadata"),
        ("hevc", "hevc-conformance/WPP_A_ericsson_MAIN10_2.bit", "hevc_metadata"),
        ("vvc", "vvc-conformance/VPS_A_3.bit", "vvc_metadata"),
        ("apv", "apv/profile_400-10.apv", "apv_metadata"),
        ("lcevc", "lcevc/8bit_2D.lcevc", "lcevc_metadata"),
        ("mpeg2video", "mpeg2/sony-ct3.bs", "mpeg2_metadata"),
        ("ivf", "vp9-test-vectors/vp90-2-05-resize.ivf", "vp9_metadata"),
        ("rawvideo", "av1/film_grain.ivf", "av1_metadata")
    ]:
        yield fmt, src, fmt, ["-bsf:v", bsf]
        if fmt in ("ivf", "rawvideo"):
            yield fmt + "-seek", src, fmt, ["-ss", "0", "-frames:v", "5"]
    for discard in ["nonref", "nonkey", "bidir", "nonintra"]:
        for fmt, src in [("h264", "h264/interlaced_crop.mp4"),
                         ("hevc", "hevc-conformance/WPP_A_ericsson_MAIN10_2.bit")]:
            yield fmt + "-" + discard, src, fmt, ["-bsf:v", "filter_units=discard=" + discard,
                                                  "-frames:v", "7"]
    for mode in ("insert", "remove"):
        yield "td-" + mode, "av1/film_grain.ivf", "rawvideo", ["-bsf:v", "av1_metadata=td=" + mode]


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--samples", type=Path, default=Path("target/fate/samples"))
    parser.add_argument("--reference", type=Path, default=Path("target/native/dist/bin/ffmpeg"))
    parser.add_argument("--candidate", type=Path, default=Path("target/release/ffmpeg"))
    args = parser.parse_args()
    work = Path(tempfile.mkdtemp(dir="target", prefix="coded.")).resolve()
    print(work, flush=True)
    items = []
    for name, path, fmt, argv in cases():
        flags = ["-v", "quiet", "-i", str((args.samples / path).resolve()), "-an",
                 "-c:v", "copy", *argv, "-f", fmt]
        items.append({"name": name, "args": [*flags, "md5:"]})
        expected, actual = [subprocess.check_output([binary, *flags, "-"], timeout=30)
                            for binary in [args.reference, args.candidate]]
        if expected != actual or not expected:
            raise RuntimeError(f"{name} 字节不一致或为空，原版 {len(expected)}，候选 {len(actual)}")
    inputs = work / "inputs.jsonl"
    inputs.write_text("".join(json.dumps(c) + "\n" for c in items))
    subprocess.run(["rust-anything", "app", "record", work, "--name", "ffmpeg",
                    "--inputs", inputs, "--no-traps", "--", args.reference.resolve()],
                   check=True, timeout=180)
    records = list((work / "rust/app-cases").glob("*.toml"))
    if len(records) != len(items):
        raise RuntimeError("录制数量不符")
    for record in records:
        if "status.code = 0\n" not in record.read_text() or not re.fullmatch(
                rb"[a-f0-9]{32}\n", record.with_suffix(".stdout").read_bytes()):
            raise RuntimeError(f"录制失败 {record.name}")
    subprocess.run(["rust-anything", "app", "replay", work, "--build", args.candidate.resolve()],
                   check=True, timeout=180)


if __name__ == "__main__":
    main()
