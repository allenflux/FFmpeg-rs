"""在专用 Linux 测试容器内并发转码，核对实际亲和性、地址空间和 cgroup 事件。"""
import os
from pathlib import Path
import subprocess
import tempfile
import time

CG = Path("/sys/fs/cgroup")
BIN = Path("target/release").resolve()


def counters():
    return {k: int(v) for k, v in (line.split() for line in (CG / "memory.events").read_text().splitlines())}


def exercise(tmp):
    # 生成器每次只保存一帧，避免把测试程序本身误当成转码任务的内存。
    src = tmp / "input.y4m"
    with src.open("wb") as f:
        f.write(b"YUV4MPEG2 W256 H144 F25:1 Ip A1:1 C420jpeg\n")
        for n in range(100):
            f.write(b"FRAME\n")
            f.write(bytes((i + n) % 256 for i in range(256)) * 144)
            f.write(bytes([128]) * (256 * 72))
    env = dict(os.environ, FFMPEG_RS_CPU_CORES="1", FFMPEG_RS_MEMORY_MB="256",
               FFMPEG_RS_REQUIRE_CGROUP="1")
    before = counters()
    quota, period = map(int, (CG / "cpu.max").read_text().split())
    assert 0 < quota <= period and int((CG / "memory.max").read_text()) <= 256 << 20
    jobs = []
    checked = set()
    peak = 0
    try:
        for i in range(4):
            out = tmp / f"{i}.mp4"
            command = [BIN / "ffmpeg", "-v", "error", "-i", src, "-threads", "64",
                       "-c:v", "libx264", "-preset", "fast", out]
            jobs.append((subprocess.Popen(command, env=env), out))
        deadline = time.monotonic() + 120
        while time.monotonic() < deadline and any(p.poll() is None for p, _ in jobs):
            peak = max(peak, int((CG / "memory.current").read_text()))
            for p, out in jobs:
                try:
                    limits = Path(f"/proc/{p.pid}/limits").read_text()
                    line = next(s for s in limits.splitlines() if s.startswith("Max address space"))
                    if line.split()[-3:-1] == ["268435456"] * 2:
                        assert len(os.sched_getaffinity(p.pid)) == 1
                        checked.add(p.pid)
                except (ProcessLookupError, FileNotFoundError, StopIteration):
                    pass
            time.sleep(0.02)
        for p, out in jobs:
            assert p.wait(timeout=2) == 0 and p.pid in checked
            duration = subprocess.check_output([BIN / "ffprobe", "-v", "error", "-show_entries",
                "format=duration", "-of", "default=nw=1:nk=1", out], env=env)
            assert duration.strip() == b"4.000000", duration
        after = counters()
        assert all(after[k] == before[k] for k in ("oom", "oom_kill"))
        print(f"{len(checked)} 个任务通过，组内采样峰值 {peak / (1 << 20):.1f} MiB，未触发 OOM")
    finally:
        for p, _ in jobs:
            if p.poll() is None:
                p.kill()
            p.wait()


if __name__ == "__main__":
    with tempfile.TemporaryDirectory() as directory:
        exercise(Path(directory))
