"""Linux cgroup v2 下以真实 CLI 子进程混合压测。用独立原版 ffprobe 解码每个成功产物。"""
import argparse
from collections import Counter
from concurrent.futures import ThreadPoolExecutor, wait, FIRST_COMPLETED
import hashlib
import json
import os
from pathlib import Path
import subprocess
import tempfile
import time

CG = Path("/sys/fs/cgroup")


def fields(name):
    return {k: int(v) for k, v in (line.split() for line in (CG / name).read_text().splitlines())}


def current(name):
    return int((CG / name).read_text())


def invoke(command, env):
    # 超时会被 subprocess.run 终止并回收。单个任务不允许无限等待。
    return subprocess.run(command, capture_output=True, timeout=90, env=env, check=True)


def sha(path):
    with path.open("rb") as f:
        return hashlib.file_digest(f, "sha256").hexdigest()


def run(args):
    quota, period = map(int, (CG / "cpu.max").read_text().split())
    memory = current("memory.max")
    if not (0 < quota <= period * args.cores and 0 < memory <= args.mib << 20):
        raise SystemExit("需要实际 CPU 和内存硬限额")
    env = dict(os.environ, FFMPEG_RS_REQUIRE_CGROUP="1", FFMPEG_RS_CPU_CORES=str(args.cores),
               FFMPEG_RS_MEMORY_MB=str(args.mib), FFMPEG_RS_GPU="0")
    orig = dict(os.environ, LD_LIBRARY_PATH=str(args.reference / "lib"))
    ref = args.reference / "bin/ffprobe"
    exe = args.bin / "ffmpeg"
    probe = args.bin / "ffprobe"
    if ref.samefile(probe):
        raise SystemExit("解码验收需要独立原版")
    small = args.input
    # 大片固定为 640x360、25 fps、6 秒 H.264。小片使用仓库的 3 秒双轨样片。
    cases = [
        ("transcode", args.video, ["-an", "-vf", "scale=320:180", "-c:v", "libx264"],
         [("h264", 320, 180, 150, 6.)]),
        ("clip", small, ["-ss", "0.5", "-t", "1", "-c:v", "libx264", "-c:a", "aac"],
         [("h264", 160, 96, 12, 1.), ("aac", 0, 0, 47, 1.)]),
        ("filter", small, ["-an", "-filter_complex", "[0:v]split[a][b];[b]hflip[m];[a][m]hstack=inputs=2[out]", "-map", "[out]"],
         [("h264", 320, 96, 36, 3.)]),
        ("audio", small, ["-map", "0:a:0", "-c:a", "copy"], [("aac", 0, 0, 141, 3.)]),
        ("probe", small, [], []),
    ]

    def task(index):
        name, src, opts, expected = cases[index % len(cases)]
        t0 = time.monotonic()
        if name == "probe":
            r = invoke([probe, "-v", "error", "-show_entries", "format=duration", "-of",
                        "default=nw=1:nk=1", src], env)
            if r.stdout.strip() != b"3.000000" or r.stderr:
                raise RuntimeError(f"时长异常 {r.stdout!r} {r.stderr[:200]!r}")
            return name, "3.000000", time.monotonic() - t0
        with tempfile.TemporaryDirectory() as directory:
            out = Path(directory) / "test.mp4"
            r = invoke([exe, "-v", "error", "-i", src, *opts, "-threads", "64", out], env)
            if r.stderr or not out.stat().st_size:
                raise RuntimeError(f"空产物或转码错误 {r.stderr[:200]!r}")
            p = invoke([ref, "-v", "error", "-threads", "1", "-count_frames", "-show_entries",
                        "stream=codec_name,width,height,duration,nb_read_frames", "-of", "json", out], orig)
            actual = [(s["codec_name"], s.get("width", 0), s.get("height", 0),
                       int(s["nb_read_frames"]), float(s["duration"])) for s in json.loads(p.stdout)["streams"]]
            if actual != expected or p.stderr:
                raise RuntimeError(f"原版解码或轨道检查失败 {name} {actual} {p.stderr[:200]!r}")
            return name, sha(out), time.monotonic() - t0

    started = time.monotonic()
    until = started + args.seconds
    before = fields("memory.events")
    cpu = fields("cpu.stat")
    peak = 0
    counts = Counter()
    fingerprints = {}
    # 毫秒级直方图代替保存每一个任务的时延样本，长期运行时占用有界。
    latency = Counter()
    next_sample = next_log = started
    def report(final):
        nonlocal next_log
        elapsed = time.monotonic() - started
        events = fields("memory.events")
        stat = fields("cpu.stat")
        total = sum(counts.values())
        def quantile(percent):
            offset = 0
            for ms in sorted(latency):
                offset += latency[ms]
                if offset * 100 >= total * percent:
                    return ms
        data = dict(seconds=round(elapsed, 2), workers=args.workers, completed=total, jobs=dict(counts),
                    p50_ms=quantile(50), p95_ms=quantile(95), p99_ms=quantile(99), peak_sample=peak,
                    memory_current=current("memory.current"), cpu_seconds=(stat["usage_usec"]-cpu["usage_usec"])/1e6,
                    throttled=stat["nr_throttled"]-cpu["nr_throttled"],
                    events={k: events[k] - before[k] for k in ("oom","oom_kill","max")})
        if (CG/"memory.peak").exists():
            data["memory_peak"] = current("memory.peak")
        if final:
            data.update(hashes=fingerprints, ffmpeg=sha(exe), ffprobe=sha(probe), final=True)
        print(json.dumps(data, sort_keys=True), flush=True)
        if data["events"]["oom"] or data["events"]["oom_kill"]:
            raise RuntimeError("检测到组内 OOM")
        next_log = time.monotonic() + 30

    with ThreadPoolExecutor(max_workers=args.workers) as executor:
        waiting = {executor.submit(task, i) for i in range(args.workers)}
        seq = args.workers
        while waiting:
            done, waiting = wait(waiting, timeout=0.1, return_when=FIRST_COMPLETED)
            now = time.monotonic()
            if now >= next_sample:
                peak = max(peak, current("memory.current"))
                next_sample = now + 0.1
            for f in done:
                try:
                    name, fingerprint, duration = f.result()
                except subprocess.CalledProcessError as ex:
                    raise RuntimeError(f"子进程失败 {ex} {ex.stderr[:300]!r}") from ex
                if fingerprints.setdefault(name, fingerprint) != fingerprint:
                    raise RuntimeError(f"同一工作负载的输出发生变化 {name}")
                counts[name] += 1
                latency[round(duration * 1000)] += 1
                if now < until:
                    waiting.add(executor.submit(task, seq))
                    seq += 1
            if now >= next_log:
                report(False)
    if len(counts) != len(cases):
        raise RuntimeError("运行时间不足以覆盖全部任务")
    report(True)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--bin", required=True, type=Path)
    parser.add_argument("--reference", required=True, type=Path)
    parser.add_argument("--input", type=Path, default=Path("tests/fixtures/av.mp4"))
    parser.add_argument("--video", type=Path, required=True)
    parser.add_argument("--seconds", type=int, default=1800)
    parser.add_argument("--workers", type=int, default=16)
    parser.add_argument("--cores", type=int, default=2)
    parser.add_argument("--mib", type=int, default=1024)
    opt = parser.parse_args()
    if not 1 <= opt.workers <= 128 or not 1 <= opt.seconds <= 86400:
        parser.error("并发数范围为 1–128，时长范围为 1–86400 秒")
    run(opt)
