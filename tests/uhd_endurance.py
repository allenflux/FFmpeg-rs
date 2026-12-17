#!/usr/bin/env python3
"""Linux cgroup v2 下并发执行 4K 服务压缩。每路一核，每个候选子进程最多 512 MiB。"""
import argparse
from concurrent.futures import ThreadPoolExecutor
import hashlib
import json
import math
import os
from pathlib import Path
import subprocess as sp
import tempfile
import time

from compression_service import FIELDS, OPTIONS, parameters, probe, stream

CG = Path('/sys/fs/cgroup')


def events():
    return {k: int(v) for k, v in (line.split() for line in (CG / 'memory.events').read_text().splitlines())}


def digest(path):
    with path.open('rb') as src:
        return hashlib.file_digest(src, 'sha256').hexdigest()


def verify(reference, path):
    # 独立解码所有画面，以显示时间顺序核对。校验耗时不计入服务时限。
    cmd = [reference / 'ffprobe', '-v', 'error', '-threads', '1', '-select_streams', 'v:0',
           '-show_frames', '-show_entries', 'frame=pts_time,width,height', '-of', 'json', path]
    p = sp.run(cmd, stdin=sp.DEVNULL, capture_output=True, check=True, timeout=90,
               env=dict(os.environ, LD_LIBRARY_PATH=str(reference.parent / 'lib')))
    if p.stderr:
        raise RuntimeError(p.stderr[:200])
    return [(f['pts_time'], f['width'], f['height']) for f in json.loads(p.stdout)['frames']]


def run(args):
    cpus = sorted(os.sched_getaffinity(0))
    quota, period = map(int, (CG / 'cpu.max').read_text().split())
    mem = int((CG / 'memory.max').read_text())
    if (args.workers > len(cpus) or not 0 < quota <= args.workers * period
            or not 0 < mem <= args.workers * (512 << 20)):
        raise RuntimeError("请为每路配置最多一核及 512 MiB 组配额，并确保有足够的可用核")
    if (args.reference / 'ffprobe').samefile(args.bin / 'ffprobe'):
        raise RuntimeError("需要独立的参考解码器")
    info = probe(args.reference, args.input, True)
    video = stream(info, 'video')
    frames = verify(args.reference, args.input)
    if not frames or min(video['width'], video['height']) < 2160 or max(video['width'], video['height']) < 3840:
        raise RuntimeError("请输入 4K 视频")
    prefix, tail, target, budget = parameters(args.input, info)
    before = events()
    env = dict(os.environ, FFMPEG_RS_NETWORK='0', FFMPEG_RS_GPU='0',
               FFMPEG_RS_CPU_CORES='1', FFMPEG_RS_MEMORY_MB='512', MALLOC_ARENA_MAX='2')
    query = [*OPTIONS, '-show_entries', FIELDS, '-of', 'json=compact=1']
    print(json.dumps(dict(input=digest(args.input), frames=len(frames), target_kbps=target,
                          ffmpeg=digest(args.bin / 'ffmpeg'), ffprobe=digest(args.bin / 'ffprobe'),
                          workers=args.workers, deadline=args.timeout, quota=quota, period=period,
                          memory_max=mem, pin=not args.scheduler)), flush=True)

    def compress(lane):
        guard = [] if args.scheduler else ['taskset', '-c', str(cpus[lane])]
        guard += ['chrt', '--idle', '0', 'ionice', '-t', '-c', '3', 'prlimit', '--as=536870912', '--']
        started = time.monotonic()
        activity = {}

        def invoke(binary, argv):
            left = args.timeout - (time.monotonic() - started)
            if left <= 0:
                raise TimeoutError()
            with sp.Popen([*guard, args.bin / binary, *argv], env=env, stdin=sp.DEVNULL,
                          stdout=sp.PIPE, stderr=sp.PIPE) as p:
                try:
                    if binary == 'ffmpeg':
                        # 只采样本测试直接启动的子进程。记录 exec 和设置亲和性后的掩码，
                        # 用 CPU 时间区分计算瓶颈和等待调度。进度写入文件，正常时两管道无数据。
                        while True:
                            left = args.timeout - (time.monotonic() - started)
                            if left <= 0:
                                raise TimeoutError()
                            try:
                                stdout, stderr = p.communicate(timeout=min(left, .5))
                                break
                            except sp.TimeoutExpired:
                                try:
                                    stat = Path(f'/proc/{p.pid}/stat').read_text().rsplit(')', 1)[1].split()
                                    activity['cpu_seconds'] = (int(stat[11]) + int(stat[12])) / os.sysconf('SC_CLK_TCK')
                                    activity['cpus'] = sorted(os.sched_getaffinity(p.pid))
                                except (FileNotFoundError, ProcessLookupError):
                                    continue
                    else:
                        stdout, stderr = p.communicate(timeout=left)
                except (TimeoutError, sp.TimeoutExpired):
                    p.kill()
                    p.communicate()
                    raise
                if p.returncode or stderr:
                    raise RuntimeError((binary, p.returncode, stderr[:200]))
                return stdout

        with tempfile.TemporaryDirectory() as d:
            out = Path(d) / 'output.mp4'
            try:
                if json.loads(invoke('ffprobe', [*query, args.input])) != info:
                    raise RuntimeError("输入元数据不符")
                kbps = target
                for attempt in range(2):
                    invoke('ffmpeg', [*prefix, '-b:v', f'{kbps}k', *tail, out])
                    size = out.stat().st_size
                    if 0 < size <= budget:
                        break
                    kbps = max(64, int(kbps * .90 * budget / max(size, 1)))
                result = json.loads(invoke('ffprobe', [*query, out]))
                elapsed = time.monotonic() - started
            except (sp.TimeoutExpired, TimeoutError):
                if list(Path(d).glob('*.part')):
                    raise RuntimeError("强杀后残留临时文件")
                return dict(lane=lane, timeout=True, seconds=round(time.monotonic() - started, 3), **activity)
            v = stream(result, 'video')
            if (not 0 < size <= budget or v['codec_name'] != 'h264'
                    or int(v['nb_frames']) != len(frames) or elapsed > args.timeout
                    or bool(stream(result, 'audio')) != bool(stream(info, 'audio'))
                    or abs(float(result['format']['duration']) - float(info['format']['duration'])) > .25
                    or len(list(Path(d).iterdir())) != 1):
                raise RuntimeError("产物未通过服务校验")
            if verify(args.reference, out) != frames:
                raise RuntimeError("独立解码帧数、尺寸或时间戳不同")
            return dict(lane=lane, seconds=round(elapsed, 3), bytes=size,
                        attempts=attempt + 1, sha256=digest(out), **activity)

    start = time.monotonic()
    expected = args.sha256
    duration = []
    timeouts = rounds = 0
    with ThreadPoolExecutor(max_workers=args.workers) as pool:
        # 每轮同时发起，最后一轮也必须跑完并独立验证。
        while rounds == 0 or time.monotonic() - start < args.seconds:
            rounds += 1
            batch = list(pool.map(compress, range(args.workers)))
            for item in batch:
                if item.get('timeout'):
                    timeouts += 1
                    continue
                expected = expected or item['sha256']
                if item['sha256'] != expected:
                    raise RuntimeError("输出与基准或前一轮不一致")
                duration.append(item['seconds'])
            print(json.dumps(dict(round=rounds, batch=batch)), flush=True)
    after = events()
    changes = {k: after[k] - before[k] for k in ('max', 'oom', 'oom_kill')}
    duration.sort()
    print(json.dumps(dict(elapsed=round(time.monotonic() - start, 3), passed=len(duration),
                          timeouts=timeouts, sha256=expected, memory_peak=int((CG / 'memory.peak').read_text()),
                          events=changes, worst=max(duration, default=None),
                          p95=duration[math.ceil(len(duration) * .95) - 1] if duration else None)), flush=True)
    if timeouts or changes['oom'] or changes['oom_kill'] or not duration:
        raise SystemExit(1)


if __name__ == '__main__':
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--input', required=True, type=Path)
    parser.add_argument('--bin', type=Path, default=Path('target/release'))
    parser.add_argument('--reference', type=Path, default=Path('target/native/dist/bin'))
    parser.add_argument('--workers', type=int, default=2)
    parser.add_argument('--seconds', type=int, default=900)
    parser.add_argument('--timeout', type=int, default=60)
    parser.add_argument('--sha256', help='同一片源在优化前输出的 SHA-256')
    parser.add_argument('--scheduler', action='store_true', help='交给候选进程选择 CPU，不额外绑定')
    opt = parser.parse_args()
    if not __debug__ or not 1 <= opt.workers <= 32 or not 0 <= opt.seconds <= 86400 or not 1 <= opt.timeout <= 300:
        parser.error("需要断言、1 至 32 路、0 至 86400 秒压测和 1 至 300 秒超时")
    run(opt)
