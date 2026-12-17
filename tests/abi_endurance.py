"""Linux cgroup v2。监测同一预链接客户端在多线程反复读包和解码时的资源变化。"""
import argparse
import hashlib
import json
import os
from pathlib import Path
import subprocess
import time

CG = Path("/sys/fs/cgroup")


def events():
    return dict((key, int(value)) for key, value in
                (line.split() for line in (CG / "memory.events").read_text().splitlines()))


def observe(args):
    quota, period = map(int, (CG / "cpu.max").read_text().split())
    limit = int((CG / "memory.max").read_text())
    if not (0 < quota <= 2 * period and 0 < limit <= 1024 << 20):
        raise SystemExit("须在不超过 2 核和 1 GiB 的独立 cgroup v2 中执行")
    start = next_report = time.monotonic()
    before = events()
    child_env = dict(os.environ, LD_BIND_NOW="1", LD_LIBRARY_PATH=str(args.lib.resolve()),
                     FFMPEG_RS_CPU_CORES="2", FFMPEG_RS_MEMORY_MB="1024", FFMPEG_RS_REQUIRE_CGROUP="1")
    cmd = [args.client.resolve(), args.input.resolve(), str(args.workers), str(args.rounds)]
    loaded = False
    peak = 0
    rss = []
    with subprocess.Popen(cmd, env=child_env, stdout=subprocess.PIPE, text=True) as p:
        try:
            base = Path(f"/proc/{p.pid}")
            while p.poll() is None:
                try:
                    # 检查七个原库的别名实际解析到指定的 Rust 产物。
                    if not loaded:
                        files = set()
                        for line in (base / "maps").read_text().splitlines():
                            path = line.split(maxsplit=5)
                            if len(path) == 6 and Path(path[5]).name.startswith(
                                    ("libav", "libswscale", "libswresample", "libffmpeg_rs")):
                                files.add(Path(path[5]).resolve())
                        if files and files != {(args.lib / "libffmpeg_rs.so").resolve()}:
                            raise RuntimeError(f"加载了意外的媒体库 {files}")
                        loaded = bool(files)
                    stat = (base / "statm").read_text().split()
                    if not stat:
                        break
                    resident = int(stat[1]) * os.sysconf("SC_PAGE_SIZE")
                except (FileNotFoundError, ProcessLookupError):
                    break
                now = time.monotonic()
                peak = max(peak, resident)
                if now > start + args.timeout:
                    raise TimeoutError("超过常驻解码测试时限")
                if now >= next_report:
                    rss.append(resident)
                    print(json.dumps(dict(seconds=round(now - start, 2), rss=resident,
                                          current=int((CG / "memory.current").read_text()))), flush=True)
                    next_report = now + 10
                time.sleep(0.2)
            result, _ = p.communicate(timeout=5)
        finally:
            if p.poll() is None:
                p.kill()
                p.wait()
    n = args.workers * args.rounds
    expected = (f"workers={args.workers} loops={args.rounds} packets={n*178} "
                f"frames={n*36} samples={n*144000}")
    if not loaded or p.returncode or result.strip() != expected:
        raise RuntimeError((loaded, p.returncode, result))
    after = events()
    delta = {k: after[k] - before[k] for k in ("max", "oom", "oom_kill")}
    with (args.lib / "libffmpeg_rs.so").open("rb") as f:
        digest = hashlib.file_digest(f, "sha256").hexdigest()
    print(json.dumps(dict(seconds=round(time.monotonic()-start, 2), final=True, result=expected,
                          rss_peak=peak, rss_last_sample=rss[-1], memory_peak=int((CG/"memory.peak").read_text()),
                          library=digest, events=delta)), flush=True)
    if delta["oom"] or delta["oom_kill"]:
        raise RuntimeError("发现组内 OOM")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--client", type=Path, required=True)
    parser.add_argument("--lib", type=Path, required=True)
    parser.add_argument("--input", type=Path, default=Path("tests/fixtures/av.mp4"))
    parser.add_argument("--workers", type=int, default=16)
    parser.add_argument("--rounds", type=int, default=10000)
    parser.add_argument("--timeout", type=int, default=3600)
    options = parser.parse_args()
    if not (1 <= options.workers <= 64 and 1 <= options.rounds <= 100000 and 1 <= options.timeout <= 86400):
        parser.error("并发、次数或超时超出范围")
    observe(options)
