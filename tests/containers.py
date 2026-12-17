#!/usr/bin/env python3
"""用独立的解码器验证 Rust 产物。MPD 传递绝对路径供读取器定位相对分片。"""
import argparse
import json
from pathlib import Path
import subprocess
import tempfile

root = Path(__file__).resolve().parents[1]
parser = argparse.ArgumentParser(description=__doc__)
parser.add_argument("--reference", default="ffmpeg")
parser.add_argument("--probe", default="ffprobe")
parser.add_argument("--bin-dir", type=Path, default=root / "target/release")
args = parser.parse_args()
candidate = args.bin_dir.resolve() / "ffmpeg"
fixture = root / "tests/fixtures/av.mp4"


def run(command):
    p = subprocess.run(command, capture_output=True, timeout=60, text=True)
    if p.returncode:
        raise RuntimeError(f"{command} {p.stderr[:1000]}")
    return p


def check(directory, name, options, count):
    path = Path(directory) / name
    run([candidate, "-v", "error", "-i", fixture, *options, path])
    logs = run([args.reference, "-v", "error", "-xerror", "-threads", "1",
                "-i", path, "-f", "null", "-"]).stderr
    probe = run([args.probe, "-v", "error", "-count_frames", "-show_entries",
                 "stream=codec_type,codec_name,nb_read_frames:format=duration", "-of", "json", path])
    streams = json.loads(probe.stdout)["streams"]
    if count:
        assert any(s["codec_type"] == "video" and int(s["nb_read_frames"]) == count for s in streams), streams
    else:
        assert any(s["codec_type"] == "audio" and int(s["nb_read_frames"]) > 0 for s in streams), streams
    errors = logs + probe.stderr
    print(name, [(s["codec_name"], s.get("nb_read_frames")) for s in streams])
    if errors:
        raise RuntimeError(f"{name} 独立读取器报告错误 {errors[:300]}")


with tempfile.TemporaryDirectory() as d:
    for extension in ["flv", "mkv", "ts", "mp4"]:
        check(d, "copy." + extension, ["-c", "copy"], 36)
    check(d, "transcode.flv", [], 36)
    check(d, "copy.avi", ["-c:v", "copy"], 36)
    check(d, "s.m3u8", ["-c", "copy", "-hls_time", "1"], 36)
    check(d, "s.mpd", ["-c", "copy", "-seg_duration", "1"], 36)
    for extension in ["png", "jpg", "gif", "webp"]:
        check(d, "frame." + extension, ["-frames:v", "1"], 1)
    for extension in ["ogg", "flac"]:
        check(d, "audio." + extension, ["-vn"], 0)
    check(d, "video.webm", ["-t", "1", "-an", "-c:v", "vp9"], 12)
