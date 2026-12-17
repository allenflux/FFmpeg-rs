#!/usr/bin/env python3
"""逐包对照 FFmpeg 9.1.git，另测重采样后的每个 PCM 采样点。

python3 tests/media_behavior.py --bin-dir target/debug
python3 tests/media_behavior.py --bin-dir target/release --rust-anything

原版动态库路径只对原版进程生效。所有样本都在临时目录生成，回放记录保存在 target。
"""
import argparse
import hashlib
import json
import math
import os
from pathlib import Path
import shlex
import struct
import subprocess
import sys
import tempfile
import wave
import xml.etree.ElementTree as ET

ROOT = Path(__file__).resolve().parents[1]
FIXTURE = ROOT / "tests/fixtures/av.mp4"
TARGET = ROOT / "target"
GROUPS = [f"mp4-{kind}-{side}" for kind in ("av", "a", "v") for side in ("input", "output")]
GROUPS += ["mp4-full", "dash-av", "dash-a", "pcm-exact"]
GROUPS += ["limit-count", "limit-only", "limit-seek", "limit-time", "limit-encode"]
STARTS = [None, "0", "0.0004", "0.1", "0.333", "0.5", "0.815", "0.834", "1", "1.12", "1.9876", "2.25"]
SEGMENTS = ["0.5", "0.75", "1", "1.1", "1.5", "2", "2.9", "3", "5"]


def run(command, native=False):
    env = os.environ.copy()
    if native:
        for key in ("DYLD_LIBRARY_PATH", "LD_LIBRARY_PATH"):
            env[key] = str(args.baseline / "lib")
    proc = subprocess.run(command, env=env, capture_output=True, timeout=30)
    if proc.returncode:
        raise RuntimeError(f"{command} {proc.stderr[:500]!r}")
    return proc.stdout


def encode(native, source, target, options, before=()):
    exe = args.baseline / "bin/ffmpeg" if native else args.bin_dir / "ffmpeg"
    run([exe, "-v", "error", "-y", *before, "-i", source, *options, target], native)


def inspect(path, encoded=()):
    # 允许不同的磁盘交错方式。每条轨道的解码顺序、时长、标志、裁剪信息和内容必须一致。
    fields = ("format=start_time,duration:stream=codec_name,time_base,start_pts,duration_ts,nb_frames"
              ":packet=stream_index,pts,dts,duration,size,flags,data_hash"
              ":packet_side_data=side_data_type,skip_samples,discard_padding,skip_reason,discard_reason")
    data = json.loads(run([args.baseline / "bin/ffprobe", "-v", "error", "-show_packets",
                           "-show_data_hash", "sha256", "-show_entries", fields, "-of", "json", path], True))
    hashes = []
    assert data["streams"] and data["packets"]
    for i in range(len(data["streams"])):
        packets = [p for p in data["packets"] if p["stream_index"] == i]
        assert packets and all(p["data_hash"].startswith("SHA256:") for p in packets)
        if data["streams"][i]["codec_name"] in encoded:
            # 重编码器的压缩算法不同，仅对重新编码的轨道比较完整时间轴和标志。
            # 复制轨道每一包仍需逐字节匹配。另用独立解码器检查重编码文件。
            for packet in packets:
                assert int(packet.pop("size")) > 0
                del packet["data_hash"]
        raw = json.dumps(packets, sort_keys=True, separators=(",", ":")).encode()
        hashes.append((len(packets), hashlib.sha256(raw).hexdigest()))
    return data["format"], data["streams"], hashes


def dash(path):
    # 原版的限定构建能写 MPD，但没有 DASH 解封装器。按清单顺序拼接每条轨道后再独立探测。
    xml = ET.parse(path)
    manifest = float(xml.getroot().attrib["mediaPresentationDuration"][2:-1])
    result = []
    for rep in xml.findall(".//{*}Representation"):
        track = rep.attrib["id"]
        template = rep.find("{*}SegmentTemplate")
        scale = int(template.attrib["timescale"])
        seq = int(template.attrib["startNumber"])
        total = 0
        timeline = []
        joined = path.with_name(f"joined-{track}.mp4")
        with joined.open("wb") as out:
            init = template.attrib["initialization"].replace("$RepresentationID$", track)
            out.write((path.parent / init).read_bytes())
            for entry in template.findall(".//{*}S"):
                assert int(entry.get("t", total)) == total
                for _ in range(1 + int(entry.get("r", 0))):
                    media = template.attrib["media"].replace("$RepresentationID$", track)
                    part = (path.parent / media.replace("$Number%05d$", f"{seq:05d}")).read_bytes()
                    length = int(entry.attrib["d"])
                    # 不仅检查 XML，也解析每一片的 sidx。引用必须覆盖整个 moof 和 mdat。
                    pos = part.index(b"sidx")
                    assert part[pos+4] == 1 and part[pos-4:pos] == struct.pack(">I", 52)
                    ticks, start, offset, count, size, duration, sap = struct.unpack_from(">IQQIIII", part, pos+12)
                    assert (ticks, start, offset, count, size, duration, sap) == (
                        scale, total, 0, 1, len(part) - pos - 48, length, 1 << 31)
                    out.write(part)
                    timeline.append(length)
                    total += length
                    seq += 1
        assert manifest * scale == total
        result.append((track, scale, timeline, inspect(joined)))
    return manifest, result


def tone(directory, channels, rate=48000):
    path = directory / f"tone-{channels}-{rate}.wav"
    if not path.exists():
        with wave.open(str(path), "wb") as wav:
            wav.setparams((channels, 2, rate, 0, "NONE", ""))
            # 正弦和变频信号混合，能同时检出声道增益错误、相位漂移和首尾填充。
            wav.writeframes(b"".join(
                struct.pack("<h", int(18000 * math.sin(i / rate * (1 + ch / 2) * 4000)
                                      + 7000 * math.cos(i * i * 0.02)))
                for i in range(rate + int(rate == 44100)) for ch in range(channels)))
    return path


def pcm(native, directory, source, options, before=()):
    out = directory / "out.raw"
    encode(native, source, out, [*options, "-vn", "-c:a", "pcm_s16le", "-f", "s16le"], before)
    raw = out.read_bytes()
    assert raw and len(raw) % 2 == 0
    return raw


def frame_cases(native, directory, group):
    # -frames:v 限制的是解码顺序中的视频帧数。复制 B 帧时音轨终点不能由帧数除以帧率得到。
    out = directory / "limited.mp4"
    results = {}

    def check(name, n, extra=(), before=(), source=FIXTURE, codecs=("copy", "copy"), alias=False):
        video, audio = codecs
        opts = ["-c:v", video, "-c:a", audio, "-vframes" if alias else "-frames:v", str(n), *extra]
        encode(native, source, out, opts, before)
        encoded = [codec for codec in codecs if codec != "copy"]
        if encoded:
            run([args.baseline / "bin/ffmpeg", "-v", "error", "-xerror", "-threads", "1",
                 "-i", out, "-f", "null", "-"], True)
        results[name] = inspect(out, encoded)

    if group == "limit-count":
        for n in range(1, 38):
            check(str(n), n)
        check("vframes", 1, alias=True)
    elif group == "limit-only":
        # 无音轨、取消音轨、取消视频三种情况。只剩音频时视频限帧不影响音频。
        video = directory / "video.mp4"
        encode(True, FIXTURE, video, ["-an", "-c", "copy"])
        for n in [1, 2, 5, 12, 36, 40]:
            check(f"video-{n}", n, source=video)
            check(f"an-{n}", n, ["-an"])
        check("vn", 1, ["-vn"])
    elif group == "limit-seek":
        for start in ["0", "0.5", "0.834", "1"]:
            for n in [1, 2, 8, 12]:
                seek = ["-ss", start]
                check(f"input-{start}-{n}", n, before=seek)
                check(f"output-{start}-{n}", n, seek)
    elif group == "limit-time":
        for seconds in ["0.01", "0.2", "0.51", "1.51"]:
            for n in [1, 2, 6, 12, 35]:
                check(f"{seconds}-{n}", n, ["-t", seconds])
        for n in [1, 12]:
            check(f"input-{n}", n, ["-t", "1"], ["-ss", "0.5"])
            check(f"output-{n}", n, ["-ss", "0.5", "-t", "1"])
    elif group == "limit-encode":
        for codecs in [("copy", "aac"), ("mjpeg", "copy"), ("mjpeg", "aac")]:
            for n in [1, 2, 3, 12]:
                check(f"{codecs[0]}-{codecs[1]}-{n}", n, codecs=codecs)
    assert results
    return results


def snapshot(native, group):
    results = {}
    with tempfile.TemporaryDirectory() as tmp:
        directory = Path(tmp)
        if group.startswith("limit-"):
            return frame_cases(native, directory, group)
        if group == "pcm-exact":
            for channels in (1, 2):
                for target in (1, 2):
                    samples = pcm(native, directory, tone(directory, channels), ["-ac", str(target)])
                    results[f"{channels}-{target}"] = (len(samples), hashlib.sha256(samples).hexdigest())
        elif group.startswith("dash-"):
            for seconds in SEGMENTS:
                folder = directory / seconds
                folder.mkdir()
                out = folder / "stream.mpd"
                options = ["-vn"] if group == "dash-a" else []
                encode(native, FIXTURE, out, [*options, "-c", "copy", "-seg_duration", seconds, "-f", "dash"])
                results[seconds] = dash(out)
        elif group == "mp4-full":
            for name, opts in (("full", []), ("fast", ["-movflags", "+faststart"]),
                               ("single", ["-an", "-frames:v", "1"]),
                               ("single-fast", ["-ss", "0.834", "-t", "1", "-movflags", "+faststart"])):
                out = directory / "copy.mp4"
                encode(native, FIXTURE, out, ["-c", "copy", *opts])
                results[name] = inspect(out)
        else:
            _, kind, side = group.split("-")
            for start in STARTS:
                # 这两个区间没有可输出的同步帧。原版留下空文件，服务端保留失败时不覆盖的约定。
                if (kind, side) == ("v", "output") and start in ("1.9876", "2.25"):
                    continue
                seek = ["-ss", start] if start is not None else []
                opts = {"a": ["-vn"], "v": ["-an"], "av": []}[kind]
                out = directory / "copy.mp4"
                encode(native, FIXTURE, out, [*(seek if side == "output" else []), "-t", "1",
                                              *opts, "-c", "copy"], seek if side == "input" else [])
                results[start or "none"] = inspect(out)
    return results


def numeric():
    # AAC 解码和浮点多相滤波不是位精确算法。逐样本比较，不以平均误差掩盖单点尖峰。
    checked = cases = worst = 0
    with tempfile.TemporaryDirectory() as tmp:
        folder = Path(tmp)
        copied = folder / "copy.mp4"
        encode(True, FIXTURE, copied, ["-c", "copy"])
        for source in [FIXTURE, copied, tone(folder, 1), tone(folder, 1, 44100), tone(folder, 2)]:
            for rate in ["16000", "44100", "48000"]:
                for cut in [False, True]:
                    options = ["-ar", rate] + (["-ss", "0.123", "-t", "0.31"] if cut else [])
                    a, b = (pcm(native, folder, source, options) for native in [True, False])
                    assert len(a) == len(b), (source, options, len(a), len(b))
                    error = max(abs(x - y) for (x,), (y,) in
                                zip(struct.iter_unpack("<h", a), struct.iter_unpack("<h", b)))
                    assert error <= 1, (source, options, error)
                    checked += len(a) // 2
                    cases += 1
                    worst = max(worst, error)
    print(f"PCM 数值对照通过 {cases} 组，共 {checked} 个采样，最大绝对误差 {worst}")


def replay():
    root = Path(tempfile.mkdtemp(prefix="media-replay.", dir=TARGET))
    for name in ("reference", "candidate"):
        exe = root / name
        command = [sys.executable, str(Path(__file__).resolve()), "--baseline", str(args.baseline),
                   "--bin-dir", str(args.bin_dir), "--snapshot", name]
        exe.write_text('#!/bin/sh\nexec ' + shlex.join(command) + ' "$@"\n')
        exe.chmod(0o700)
    cases = root / "cases.jsonl"
    cases.write_text("".join(json.dumps({"name": key, "args": [key]}) + "\n" for key in GROUPS))
    subprocess.run(["rust-anything", "app", "record", root, "--name", "media", "--inputs", cases,
                    "--timeout", "60", "--no-traps", "--", root / "reference"], check=True, timeout=300)
    records = list((root / "rust/app-cases").glob("*.toml"))
    assert len(records) == len(GROUPS) and all("status.code = 0\n" in r.read_text() for r in records)
    assert all(json.loads(r.with_suffix(".stdout").read_text()) for r in records)
    for opts in [[], ["--build", root / "candidate"]]:
        subprocess.run(["rust-anything", "app", "replay", root, *opts], check=True, timeout=300)
    print(f"原版记录和两次回放通过，记录保存在 {root}")


def main():
    args.baseline = args.baseline.resolve()
    args.bin_dir = args.bin_dir.resolve()
    if args.snapshot:
        print(json.dumps(snapshot(args.snapshot[0] == "reference", args.snapshot[1]), sort_keys=True))
        return
    version = run([args.baseline / "bin/ffmpeg", "-version"], True).splitlines()[0]
    assert b"9.1.git" in version or b"a969c0ca8a" in version, version
    print(version.decode(), flush=True)
    if args.rust_anything:
        replay()
    else:
        for group in GROUPS:
            expected = snapshot(True, group)
            actual = snapshot(False, group)
            for case, value in expected.items():
                assert actual[case] == value, (group, case, value, actual[case])
            print(f"{group} 通过 {len(expected)} 例", flush=True)
    numeric()


if __name__ == "__main__":
    if not __debug__:
        raise SystemExit("请关闭 Python 优化，确保所有断言生效")
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--baseline", type=Path, default=TARGET / "native/baseline")
    parser.add_argument("--bin-dir", type=Path, default=TARGET / "release")
    parser.add_argument("--rust-anything", action="store_true")
    parser.add_argument("--snapshot", nargs=2, help=argparse.SUPPRESS)
    args = parser.parse_args()
    main()
