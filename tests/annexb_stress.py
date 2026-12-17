"""对裸流做限时并发解码和可复现的截断、翻转测试，错误输出或子进程崩溃均使测试失败。"""
import argparse
from concurrent.futures import ThreadPoolExecutor
import json
import os
from pathlib import Path
import random
import resource
import subprocess
import tempfile
import time


CASES = (
    ("h264-conformance/CAMA1_Sony_C.jsv", "h264-conformance-cama1_sony_c"),
    ("h264-conformance/CAPA1_TOSHIBA_B.264", "h264-conformance-capa1_toshiba_b"),
    ("hevc-conformance/DBLK_A_MAIN10_VIXS_3.bit", "hevc-conformance-DBLK_A_MAIN10_VIXS_3"),
    ("hevc-conformance/ADJUST_IPRED_ANGLE_A_RExt_Mitsubishi_1.bit",
     "hevc-conformance-ADJUST_IPRED_ANGLE_A_RExt_Mitsubishi_1"),
)


def run(binary, source, budget, *, codec=None):
    cmd = [binary, "-v", "error"]
    if codec:
        cmd.extend(["-f", codec])
    cmd.extend(["-i", source])
    if codec:
        cmd.extend(["-frames:v", "6"])
    env = dict(os.environ, FFMPEG_RS_CPU_CORES="1", FFMPEG_RS_MEMORY_MB=str(budget))
    return subprocess.run([*cmd, "-bitexact", "-f", "framecrc", "-"],
                          capture_output=True, env=env, timeout=3 if codec else 15)


def malformed(args):
    rng = random.Random(264)
    with tempfile.TemporaryDirectory(dir="target") as folder:
        root = Path(folder)
        avc = root / "av.h264"
        # 仅样本生成器可加载参考库，候选进程沿用其独立运行环境。
        env = os.environ.copy()
        if args.reference_lib:
            env["LD_LIBRARY_PATH"] = str(args.reference_lib.resolve(strict=True))
        subprocess.run([args.reference, "-v", "error", "-i", "tests/fixtures/av.mp4",
                        "-an", "-c:v", "copy", "-bsf:v", "h264_mp4toannexb", avc],
                       check=True, timeout=30, env=env)
        rejected = 0
        for codec, sample in (
                ("h264", avc),
                ("hevc", args.samples / "hevc-conformance/IPCM_A_RExt_NEC.bit")):
            original = sample.read_bytes()
            path = root / f"mutation.{codec}"
            for index in range(args.mutations):
                data = bytearray(original[:rng.randrange(1, len(original))])
                for _ in range(rng.randrange(1, 8)):
                    data[rng.randrange(len(data))] ^= 1 << rng.randrange(8)
                path.write_bytes(data)
                result = run(args.candidate, path, 32, codec=codec)
                # 变异可能落在非关键字段或第 6 帧以后，允许正常解码和明确拒绝。
                if result.returncode not in (0, 1) or b"panicked" in result.stderr:
                    raise RuntimeError((codec, index, result.returncode, result.stderr[:200]))
                rejected += result.returncode
        return rejected


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("--reference", type=Path, default=Path("target/native/ffmpeg"))
    parser.add_argument("--reference-lib", type=Path, help="Linux 原版库目录，仅用于生成样本")
    parser.add_argument("--candidate", type=Path, default=Path("target/release/ffmpeg"))
    parser.add_argument("--samples", type=Path, default=Path("target/fate/samples"))
    parser.add_argument("--refs", type=Path, default=Path("target/native/src/tests/ref/fate"))
    parser.add_argument("--seconds", type=int, default=75)
    parser.add_argument("--jobs", type=int, default=4)
    parser.add_argument("--mutations", type=int, default=100)
    args = parser.parse_args()
    if args.seconds < 1 or args.jobs < 1 or args.mutations < 0:
        parser.error("时间和并发数须为正整数，变异次数不能为负数")
    # 正常但分辨率过大的输入必须在解码前拒绝，不得输出部分画面。
    for name in ("h264-conformance/CAMA1_Sony_C.jsv", "hevc-conformance/AMP_A_Samsung_4.bit"):
        result = run(args.candidate, args.samples / name, 32)
        if result.returncode != 1 or result.stdout or "预算".encode() not in result.stderr:
            raise RuntimeError((name, "内存预算检查失败", result.stderr[:200]))
    rejected = malformed(args)
    deadline = time.monotonic() + args.seconds

    def worker(index):
        sample, ref = CASES[index % len(CASES)]
        expected = (args.refs / ref).read_bytes()
        completed = 0
        while not completed or time.monotonic() < deadline:
            result = run(args.candidate, args.samples / sample, 256)
            if result.returncode or result.stdout != expected or b"panicked" in result.stderr:
                raise RuntimeError((sample, result.returncode, result.stderr[:200]))
            completed += 1
        return completed

    with ThreadPoolExecutor(args.jobs) as pool:
        counts = list(pool.map(worker, range(args.jobs)))
    # ru_maxrss 为子进程最大值，单位随操作系统而异，不表示同时运行的总内存。
    print(json.dumps({"seconds": args.seconds, "jobs": args.jobs,
                      "completed_per_worker": counts,
                      "mutations": args.mutations * 2, "rejected": rejected,
                      "ru_maxrss": resource.getrusage(resource.RUSAGE_CHILDREN).ru_maxrss}))


if __name__ == "__main__":
    main()
