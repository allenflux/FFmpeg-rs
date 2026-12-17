#!/usr/bin/env python3
"""用服务的单输入参数进行离线回归。样片由调用方提供，原片只读。"""
import argparse
from concurrent.futures import ThreadPoolExecutor
from hashlib import sha256
import json
import os
from pathlib import Path
import shutil
import subprocess
import tempfile
import time

OPTIONS = ["-v", "error", "-protocol_whitelist", "file", "-format_whitelist",
           "mov,mp4,m4a,3gp,3g2,mj2,matroska,webm", "-max_streams", "8",
           "-max_alloc", "67108864", "-max_pixels", "9437184", "-threads", "1"]
FIELDS = ("stream=codec_type,codec_name,width,height,channels,bit_rate,nb_frames,"
          "avg_frame_rate,r_frame_rate:stream_disposition=attached_pic:format=duration")


def invoke(binary, args, reference=False, expected=0, guard=()):
    env = dict(os.environ, FFMPEG_RS_NETWORK="0")
    if reference:
        env["LD_LIBRARY_PATH"] = str(binary.parent.parent / "lib")
    child = subprocess.run([*guard, binary, *args], env=env, stdin=subprocess.DEVNULL,
                           capture_output=True, timeout=90)
    if child.returncode != expected or (expected == 0 and child.stderr):
        raise RuntimeError(f"{binary} {args} 退出 {child.returncode}，预期 {expected}，{child.stderr[:500]!r}")
    return child.stdout


def probe(binary, path, reference=False, guard=()):
    data = invoke(binary / "ffprobe", [*OPTIONS, "-show_entries", FIELDS,
                                      "-of", "json=compact=1", path], reference, guard=guard)
    assert 0 < len(data) <= 16384
    return json.loads(data)


def compare(args, path):
    ref = probe(args.reference, path, True)
    actual = probe(args.bin, path, guard=args.guard)
    if actual != ref:
        raise ValueError(f"{path.name} 的探测字段不同 {actual} {ref}")
    return actual


def stream(metadata, kind):
    return next((s for s in metadata["streams"] if s["codec_type"] == kind
                 and not s["disposition"]["attached_pic"]), None)


def count(ref, path):
    # 解码每一帧，避免仅凭输出头中声明的帧数得出结论。
    fields = ["-v", "error", "-select_streams", "v:0", "-count_frames",
              "-show_entries", "stream=nb_read_frames", "-of", "csv=p=0"]
    return int(invoke(ref / "ffprobe", [*fields, path], True))


def parameters(path, info):
    size = path.stat().st_size
    budget = size * 30 // 100
    video, audio = stream(info, "video"), stream(info, "audio")
    ms = round(float(info["format"]["duration"]) * 1000)
    bits = int((audio or {}).get("bit_rate", 0))
    copy = audio and audio["codec_name"] == "aac" and 0 < bits <= 160000
    audio_k = (bits + 999) // 1000 if copy else (64 if audio["channels"] == 1 else 96) if audio else 0
    target = min(100000, int((budget - 2048) * 8 * .97 / ms) - audio_k)
    assert target >= 64
    prefix = ["-nostdin", "-y", "-xerror", "-filter_threads", "1", *OPTIONS,
              "-noautorotate", "-i", path, "-map", "0:V:0", "-map", "0:a:0?",
              "-map_metadata", "-1", "-map_chapters", "-1", "-vsync", "0",
              "-enc_time_base:v", "-1", "-pix_fmt", "yuv420p", "-c:v", "libx264",
              "-preset", "veryfast", "-threads", "1"]
    if video["width"] * video["height"] > 1920 * 1080:
        prefix += ["-tune", "zerolatency", "-x264-params", "ref=1:force-cfr=0"]
    else:
        prefix += ["-x264-params", "rc-lookahead=6:ref=2"]
    tail = []
    if copy:
        tail += ["-c:a", "copy"]
    elif audio:
        tail += ["-c:a", "aac", "-ac", str(min(audio["channels"], 2)), "-b:a", f"{audio_k}k"]
    tail += ["-frames:v", "864001", "-t", "7201", "-fs", str(size),
             "-movflags", "+faststart", "-f", "mp4"]
    return prefix, tail, target, budget


def compress(args, path, info, frames):
    prefix, tail, target, budget = parameters(path, info)
    size = path.stat().st_size
    video, audio = stream(info, "video"), stream(info, "audio")
    ms = round(float(info["format"]["duration"]) * 1000)
    begin = time.monotonic()
    with tempfile.TemporaryDirectory() as folder:
        out = Path(folder) / "result.mp4"
        for attempt in range(2):
            invoke(args.bin / "ffmpeg", [*prefix, "-b:v", f"{target}k", *tail, out],
                   guard=args.guard)
            length = out.stat().st_size
            if length <= budget:
                break
            target = max(64, int(target * .90 * budget / length))
        assert 0 < length <= budget, (path.name, length, budget)
        result = compare(args, out)
        after = stream(result, "video")
        assert after["codec_name"] == "h264"
        assert (after["width"], after["height"]) == (video["width"], video["height"])
        assert int(after["nb_frames"]) == frames == count(args.reference, out)
        assert abs(round(float(result["format"]["duration"]) * 1000) - ms) <= 250
        assert bool(audio) == bool(stream(result, "audio"))
        invoke(args.reference / "ffmpeg", ["-v", "error", "-xerror", "-i", out, "-f", "null", "-"], True)
        data = out.read_bytes()
        assert data.index(b"moov") < data.index(b"mdat")
        return dict(input=path.name, size=size, output=length, frames=frames,
                    target_kbps=target, attempts=attempt + 1, sha256=sha256(data).hexdigest(),
                    seconds=round(time.monotonic() - begin, 3))


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--bin", type=Path, default=Path("target/release"))
    parser.add_argument("--reference", type=Path, default=Path("target/native/dist/bin"))
    parser.add_argument("--workers", type=int, default=1)
    parser.add_argument("--repeat", type=int, default=1)
    parser.add_argument("--address-space-mib", type=int,
                        help="通过 Linux prlimit 限制每个候选 ffmpeg 和 ffprobe 的虚拟地址空间")
    parser.add_argument("samples", type=Path, nargs="+")
    args = parser.parse_args()
    if not __debug__ or not 1 <= args.workers <= 32 or args.repeat < 1:
        parser.error("请保留断言，并设置 1 至 32 路并发与正整数轮次")
    # 不在多线程池内使用 preexec_fn。只对候选子进程应用上限，独立解码器保持原配置。
    args.guard = ()
    if args.address_space_mib is not None:
        prlimit = shutil.which("prlimit")
        if not prlimit or args.address_space_mib <= 0:
            parser.error("需要 prlimit 和正整数 MiB 上限")
        args.guard = (prlimit, f"--as={args.address_space_mib << 20}", "--")
    assert not (args.bin / "ffmpeg").samefile(args.reference / "ffmpeg")
    cases = [(path, compare(args, path), count(args.reference, path)) for path in args.samples]
    seen = {}
    start = time.monotonic()
    with ThreadPoolExecutor(max_workers=args.workers) as pool:
        for i, result in enumerate(pool.map(lambda j: compress(args, *cases[j % len(cases)]),
                                            range(len(cases) * args.repeat))):
            key = result["input"]
            assert seen.setdefault(key, result["sha256"]) == result["sha256"]
            if i < len(cases):
                print(json.dumps(result), flush=True)
    print(json.dumps(dict(total=len(cases) * args.repeat, workers=args.workers,
                          seconds=round(time.monotonic() - start, 3))))


if __name__ == "__main__":
    main()
