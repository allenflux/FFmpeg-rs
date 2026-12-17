"""在独立的 NVIDIA 测试目录并发验证 Rust 设备和帧池生命周期，不需要视频编解码引擎。"""
import argparse
import collections
import concurrent.futures
import json
import os
from pathlib import Path
import subprocess
import time


def vram():
    result = subprocess.check_output(
        ["nvidia-smi", "--query-gpu=memory.used", "--format=csv,noheader,nounits"],
        text=True, timeout=10
    )
    # 指标是整个设备的占用，并不代表单个工作进程。
    return sum(map(int, result.splitlines()))


def exercise(binary):
    started = time.monotonic()
    run = subprocess.run([binary, "--ignored", "cuda_nv12_round_trip", "--test-threads=1"],
                         capture_output=True, timeout=30, env=dict(os.environ, FFMPEG_RS_GPU="1"))
    if run.returncode or b"test result: ok. 1 passed" not in run.stdout:
        raise RuntimeError((run.returncode, run.stdout[-512:], run.stderr[-512:]))
    return round((time.monotonic() - started) * 1000)


def run(binary, workers, seconds, budget):
    before = peak = vram()
    started = stamp = time.monotonic()
    hist = collections.Counter()
    with concurrent.futures.ThreadPoolExecutor(max_workers=workers) as pool:
        tasks = {pool.submit(exercise, binary) for _ in range(workers)}
        while tasks:
            done, tasks = concurrent.futures.wait(
                tasks, timeout=1, return_when=concurrent.futures.FIRST_COMPLETED)
            now = time.monotonic()
            if now >= stamp:
                peak = max(peak, vram())
                if peak > before + budget:
                    raise RuntimeError("设备显存增量超过本次测试上限")
                print(json.dumps(dict(seconds=round(now-started), passed=sum(hist.values()),
                                      peak_mib=peak)), flush=True)
                stamp = now + 10
            for future in done:
                hist[future.result()] += 1
                if now - started < seconds:
                    tasks.add(pool.submit(exercise, binary))
    total = sum(hist.values())
    cumulative = 0
    for p99 in sorted(hist):
        cumulative += hist[p99]
        if cumulative * 100 >= total * 99:
            break
    print(json.dumps(dict(seconds=round(time.monotonic()-started, 2), workers=workers,
                          passed=total, p99_ms=p99, before_mib=before, peak_mib=peak,
                          after_mib=vram(), final=True)), flush=True)


if __name__ == "__main__":
    ap = argparse.ArgumentParser(description=__doc__)
    ap.add_argument("binary", type=Path, help="x86_64 GNU 的 cargo test --lib --no-run 测试程序")
    ap.add_argument("--workers", type=int, default=4)
    ap.add_argument("--seconds", type=int, default=600)
    ap.add_argument("--budget-mib", type=int, default=2048)
    options = ap.parse_args()
    if not (1 <= options.workers <= 16 and 1 <= options.seconds <= 86400 and options.budget_mib > 0):
        ap.error("请检查并发、时间或显存预算参数")
    run(options.binary.resolve(strict=True), options.workers, options.seconds, options.budget_mib)
