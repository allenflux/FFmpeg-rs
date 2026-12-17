#!/usr/bin/env python3
"""用独立的解码器验证 Rust 产物。MPD 传递绝对路径供读取器定位相对分片。"""
import argparse
import json
from pathlib import Path
import shutil
import struct
import subprocess
import wave
import xml.etree.ElementTree as ET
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
    return path, streams


def stream_hash(path, track):
    # 对解码后的图像或 PCM 做散列，避免用相同的帧数掩盖丢帧、重复帧或静音。
    result = run([args.reference, "-v", "error", "-xerror", "-threads", "1",
                  "-i", path, "-map", f"0:{track}:0", "-f", "hash", "-hash", "sha256", "-"])
    assert not result.stderr and result.stdout.startswith("SHA256="), result.stderr
    return result.stdout.strip()


def audio_packets(path):
    data = run([args.probe, "-v", "error", "-select_streams", "a:0", "-show_packets",
                "-show_entries", "packet=pts,duration,data_hash", "-show_data_hash", "sha256",
                "-of", "json", path])
    assert not data.stderr, data.stderr
    return [(s["pts"], s["duration"], s["data_hash"]) for s in json.loads(data.stdout)["packets"]]


def check_dash(path, streams):
    # 8.0 版 DASH 解封装器逐片重开初始化段，重复扣除 AAC 预热帧。
    # 按 MPD 给出的次序读取所有真实片段，再交给同一独立解码器按连续轨道验证。
    xml = ET.parse(path).getroot()
    assert float(xml.attrib["mediaPresentationDuration"][2:-1]) == 3
    tracks = set()
    for adaptation in xml.findall(".//{*}AdaptationSet"):
        key = adaptation.attrib["mimeType"][0]
        template = adaptation.find(".//{*}SegmentTemplate")
        timescale = int(template.attrib["timescale"])
        seq = int(template.attrib["startNumber"])
        duration = 0
        lengths = []
        dest = path.with_name(f"joined-{key}.mp4")
        with dest.open("wb") as out:
            with (path.parent / template.attrib["initialization"]).open("rb") as f:
                shutil.copyfileobj(f, out)
            for span in template.findall(".//{*}S"):
                assert int(span.attrib.get("t", duration)) == duration
                for _ in range(int(span.attrib.get("r", 0)) + 1):
                    filename = template.attrib["media"].replace("$Number%05d$", f"{seq:05d}")
                    with (path.parent / filename).open("rb") as f:
                        shutil.copyfileobj(f, out)
                    lengths.append(int(span.attrib["d"]))
                    duration += int(span.attrib["d"])
                    seq += 1
        # FFmpeg 9.1.git 的视频关键帧按 DTS 切分音轨，第三秒仍有一段音频尾部。
        expected = {"v": [12288] * 3, "a": [40960, 47104, 48128, 7808]}[key]
        assert lengths == expected and seq == len(expected) + 1, (key, lengths, seq)
        assert duration == timescale * 3, (key, duration, timescale)
        assert stream_hash(dest, key) == stream_hash(fixture, key)
        tracks.add(key)
        if key == "a":
            packets = audio_packets(dest)
            source = audio_packets(fixture)
            assert len(packets) == len(source) == 142
            assert packets[:-1] == source[:-1]
            pts, valid, digest = source[-1]
            assert valid == 640 and packets[-1] == (pts, 1024, digest)
            assert duration - pts == valid and pts + packets[-1][1] - duration == 384
            counts = run([args.probe, "-v", "error", "-count_frames", "-show_entries",
                          "stream=nb_read_frames", "-of", "csv=p=0", dest])
            assert int(counts.stdout) == 141 and not counts.stderr, counts
    assert tracks == {"v", "a"}
    observed = next(int(s["nb_read_frames"]) for s in streams if s["codec_type"] == "audio")
    if observed != 141:
        # 直接播放清单也必须至少达到相同工具链自行封装的帧数。
        baseline = path.with_name("reference.mpd")
        run([args.reference, "-v", "error", "-i", fixture, "-c", "copy",
             "-seg_duration", "1", baseline])
        reference = run([args.probe, "-v", "error", "-count_frames", "-show_entries",
                         "stream=codec_type,nb_read_frames", "-of", "json", baseline])
        expected = next(int(s["nb_read_frames"]) for s in json.loads(reference.stdout)["streams"]
                        if s["codec_type"] == "audio")
        assert expected <= observed <= 142, (observed, expected)
        print("DASH 清单直读音频帧数", observed, "同版本原生清单", expected)
    print("DASH 视频三片、音频四片，连续解码 141 音频帧，142 包时间戳与散列匹配，末包保留 384 个填充采样")


def check_opus(directory):
    path = directory / "av.webm"
    run([candidate, "-v", "error", "-i", fixture, "-t", "1",
         "-c:v", "vp9", "-c:a", "libopus", path])
    # FFmpeg 8.0 的 Opus parser 在 EOF 也尝试解析空包。先运行普通解析路径检测新错误，
    # 仅当这一特定诊断也出现在原生封装上时，加测不使用解析器的完整解码路径。
    def check_av(source, flags):
        decode = run([args.reference, "-v", "error", "-xerror", "-threads", "1", *flags,
                      "-i", source, "-f", "null", "-"])
        probe = run([args.probe, "-v", "error", *flags, "-count_frames", "-count_packets",
                     "-show_entries", "stream=codec_name,nb_read_frames,nb_read_packets",
                     "-of", "json", source])
        streams = json.loads(probe.stdout)["streams"]
        for stream in streams:
            assert stream["nb_read_frames"] == stream["nb_read_packets"], stream
        counts = {s["codec_name"]: int(s["nb_read_frames"]) for s in streams}
        assert counts == {"vp9": 12, "opus": 51}, counts
        return (decode.stderr + probe.stderr).splitlines()

    errors = check_av(path, [])
    flags = []
    if errors:
        assert all(e.startswith("[opus @ ") and e.endswith("] Error parsing Opus packet header.")
                   for e in errors), errors
        baseline = directory / "reference.mkv"
        run([args.reference, "-v", "error", "-threads", "1", "-i", fixture,
             "-t", "1", "-c:v", "copy", "-c:a", "libopus", "-f", "matroska", baseline])
        probe = run([args.probe, "-v", "error", "-count_frames", "-show_entries",
                     "stream=codec_name", baseline])
        assert "Error parsing Opus packet header." in probe.stderr, errors
        print("原生输出也触发 Opus EOF 解析器诊断，复查完整解码路径")
        flags = ["-fflags", "+noparse+nofillin"]
        assert not check_av(path, flags)

    # 在文件尾部最后 120 个采样点内放一个脉冲，能检测出未排空的 MDCT 窗。
    src = directory / "impulse.wav"
    impulses = (1000, 24500, 47900)
    with wave.open(str(src), "wb") as f:
        f.setparams((1, 2, 48000, 0, "NONE", "not compressed"))
        pcm = bytearray(96000)
        for sample in impulses:
            struct.pack_into("<h", pcm, sample * 2, 30000)
        f.writeframes(pcm)
    result = directory / "impulse.webm"
    run([candidate, "-v", "error", "-i", src, "-c:a", "libopus", "-b:a", "64k", result])
    for source in (path, result):
        decoded = subprocess.run([args.reference, "-v", "error", "-xerror", *flags,
                                  "-i", source, "-map", "0:a:0", "-f", "s16le", "-"],
                                 capture_output=True, check=True, timeout=60)
        assert not decoded.stderr and len(decoded.stdout) == 96000, decoded.stderr
    samples = struct.unpack("<48000h", decoded.stdout)
    for i in impulses:
        peak = max(range(i-300, min(len(samples), i+300)), key=lambda j: abs(samples[j]))
        assert abs(peak-i) <= 1 and abs(samples[peak]) > 10000, (peak, samples[peak])
    print("VP9+Opus 12 视频帧，51 音频包，48000 采样点，首中尾脉冲时间准确")


with tempfile.TemporaryDirectory() as d:
    for extension in ["flv", "mkv", "ts", "mp4"]:
        check(d, "copy." + extension, ["-c", "copy"], 36)
    check(d, "transcode.flv", [], 36)
    check(d, "copy.avi", ["-c:v", "copy"], 36)
    check(d, "s.m3u8", ["-c", "copy", "-hls_time", "1"], 36)
    check_dash(*check(d, "s.mpd", ["-c", "copy", "-seg_duration", "1"], 36))
    for extension in ["png", "jpg", "gif", "webp"]:
        check(d, "frame." + extension, ["-frames:v", "1"], 1)
    for extension in ["ogg", "flac"]:
        check(d, "audio." + extension, ["-vn"], 0)
    check_opus(Path(d))
    check(d, "video.webm", ["-t", "1", "-an", "-c:v", "vp9"], 12)
