#!/usr/bin/env python3
"""使用服务的参数比较 HEVC 探测结果，原文件只读。"""

import argparse
import json
from pathlib import Path
import shutil
import subprocess
import tempfile

OPTIONS = [
    "-v", "error", "-protocol_whitelist", "file",
    "-format_whitelist", "mov,mp4,m4a,3gp,3g2,mj2,matroska,webm",
    "-max_streams", "8", "-max_alloc", "67108864", "-max_pixels", "9437184",
    "-threads", "1"
]
FIELDS = ("stream=codec_type,codec_name,width,height,channels,bit_rate,nb_frames,"
          "avg_frame_rate,r_frame_rate:stream_disposition=attached_pic:format=duration")
TIMES = ("stream=index,codec_name,codec_tag_string,start_pts,start_time,duration_ts,"
         "duration,nb_frames,bit_rate,avg_frame_rate,r_frame_rate,time_base:"
         "format=format_name,start_time,duration")
CONFIG = ("stream=codec_name,profile,level,codec_type,pix_fmt,extradata_size,sample_fmt,"
          "sample_rate,channels,channel_layout,initial_padding,seek_preroll:"
          "stream_disposition=multilayer:format=bit_rate")


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("--reference", type=Path, required=True, help="原版 ffprobe")
    parser.add_argument("--candidate", type=Path, default=Path("target/release/ffprobe"))
    parser.add_argument("inputs", type=Path, nargs="+", help="含 HEVC 视频轨的 MP4")
    args = parser.parse_args()
    root = Path(tempfile.mkdtemp(dir="target", prefix="hevc-probe.")).resolve()
    reference, candidate = args.reference.resolve(), args.candidate.resolve()
    cases = []
    (root / "samples").mkdir()
    for i, clip in enumerate(args.inputs):
        name = f"samples/clip-{i}.mp4"
        shutil.copyfile(clip, root / name)
        # JSON 对象的键顺序和缩进不影响服务。字段名称、类型与值都必须逐一匹配。
        query = [*OPTIONS, "-show_entries", FIELDS, "-of", "json=compact=1", name]
        expected, actual = [
            json.loads(subprocess.check_output([probe, *query], cwd=root, timeout=30))
            for probe in (reference, candidate)
        ]
        if not any(s.get("codec_name") == "hevc" and s.get("r_frame_rate") not in (None, "0/0")
                   for s in expected["streams"]):
            raise ValueError(f"原版未读出 HEVC 帧率 {clip}")
        if expected != actual:
            raise AssertionError(f"{clip}\n原版 {expected}\n候选 {actual}")
        # compact 和 CSV 的列序是接口的一部分，交给 rust-anything 逐字节核对。
        for label, select, entries, fmt in (
            ("service", [], FIELDS, "compact"),
            ("timing", [], TIMES, "compact"),
            ("config", [], CONFIG, "compact"),
            ("video", ["-select_streams", "v:0"], TIMES, "csv=p=0"),
        ):
            cases.append({"name": f"{label}-{i}",
                          "args": [*OPTIONS, *select, "-show_entries", entries, "-of", fmt, name]})
    print(f"{len(args.inputs)} 份服务 JSON 对照通过，记录目录 {root}", flush=True)
    inputs = root / "cases.jsonl"
    inputs.write_text("".join(json.dumps(item) + "\n" for item in cases))
    run = ["rust-anything", "app"]
    subprocess.run([*run, "record", root, "--name", "hevc-probe", "--inputs", inputs,
                    "--fresh", "samples", "--no-traps", "--", reference], check=True, timeout=240)
    records = list((root / "rust/app-cases").glob("*.toml"))
    if len(records) != len(cases) or any(
        b"hevc" not in r.with_suffix(".stdout").read_bytes()
        or "status.code = 0\n" not in r.read_text() for r in records
    ):
        raise RuntimeError("原版录制未产生完整的 HEVC 探测结果")
    subprocess.run([*run, "replay", root], check=True, timeout=240)
    subprocess.run([*run, "replay", root, "--build", candidate], check=True, timeout=240)


if __name__ == "__main__":
    main()
