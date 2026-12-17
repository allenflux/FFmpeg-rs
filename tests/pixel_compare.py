"""逐字节核对两个 ffmpeg 的裸视频输出，另测残缺输入和 Rust 的内存上限。"""
import argparse
from collections import Counter
from concurrent.futures import ThreadPoolExecutor
from dataclasses import dataclass
from functools import lru_cache
import os
from pathlib import Path
import random
import subprocess
import sys


# 单行、单列、不同奇偶组合、向量宽度前后的尾部均须参与比较。
SIZES = ((1, 1), (1, 5), (5, 1), (2, 3), (3, 2), (5, 7),
         (16, 16), (17, 15), (31, 17), (32, 31))
LAYOUTS = (
    ("yuv420p", "nv12"), ("nv12", "yuv420p"), ("nv12", "nv21"),
    ("nv21", "yuv420p"), ("yuv420p", "nv21"), ("yuv422p", "nv16"),
    ("nv16", "yuv422p"), ("yuv444p", "nv24"), ("nv42", "yuv444p"),
    ("yuv420p10be", "yuv420p10le"), ("yuv420p10le", "p010le"),
    ("p010le", "yuv420p10be"), ("p010le", "p010be"), ("p010be", "p010le"),
    ("p012le", "p012be"), ("p016be", "p016le"), ("yuv422p12be", "p212le"),
    ("gray16be", "gray16le"), ("gray", "gray16be"), ("gray16be", "gray"),
    ("yuv420p", "yuv420p10be"), ("yuv420p10be", "yuv420p"),
    ("yuv420p12le", "yuv420p"), ("yuv420p14le", "yuv420p"),
    ("yuv420p16le", "yuv420p"), ("yuv444p16le", "yuv444p"),
    ("yuv420p", "p010le"), ("nv12", "p010le"),
    ("yuv420p", "yuv444p"), ("yuv444p", "yuv420p"),
    ("yuv420p", "yuva420p"), ("yuva420p", "yuv420p"),
    ("yuva420p10be", "yuva420p10le"), ("rgb24", "bgr24"),
    ("rgb24", "gbrp"), ("gbrp", "bgr24"), ("rgba", "bgra"),
    ("rgba", "gbrap"), ("gbrap", "bgra"), ("rgba64be", "gbrap16le"),
    ("rgb48be", "rgb48le"), ("gbrp10be", "gbrp10le"),
)
# 额外核对颜色矩阵、透明度、位深降低和 RGB 缩放。任一字节不同都计为失败。
COLOR = (
    ("rgb24", "yuv420p"), ("yuv420p", "rgb24"), ("rgb24", "yuv444p"),
    ("yuv444p", "rgb24"), ("yuva420p", "rgba"), ("rgba", "yuva420p"),
    ("gbrp", "yuv444p"), ("yuv444p", "gbrp"), ("p010le", "nv12"),
)
SCALES = (((5, 7), (7, 9)), ((17, 15), (3, 7)),
          ((32, 31), (17, 13)), ((31, 32), (16, 17)))
SCALE_FORMATS = ("gray", "yuv420p", "yuv422p", "yuv444p", "nv12", "p010le", "yuv420p10le")


def layout(fmt, size):
    """独立求出每帧的分量总数、有效位数和低位填充，不从被测程序读取尺寸。"""
    w, h = size
    pixels = w * h
    if fmt.startswith(("yuv", "nv", "p0", "p2")):
        if fmt.startswith(("yuv420", "yuva420", "nv12", "nv21", "p0")):
            chroma = ((w + 1) // 2) * ((h + 1) // 2)
        elif fmt.startswith(("yuv422", "nv16", "p2")):
            chroma = ((w + 1) // 2) * h
        elif fmt.startswith(("yuv444", "nv24", "nv42")):
            chroma = pixels
        else:
            raise ValueError(fmt)
        samples = pixels + 2 * chroma + (pixels if fmt.startswith("yuva") else 0)
    elif fmt.startswith("gray"):
        samples = pixels
    elif fmt.startswith(("rgb", "bgr", "gbr")):
        samples = pixels * (4 if "a" in fmt else 3)
    else:
        raise ValueError(fmt)
    depth = 8
    if fmt.endswith(("le", "be")):
        depth = 16 if fmt[-4:-2] in ("48", "64") else int(fmt[-4:-2])
    return samples, depth, 16 - depth if fmt.startswith("p") else 0


def frame_bytes(fmt, size):
    samples, depth, _ = layout(fmt, size)
    return samples * (1 if depth == 8 else 2)


@lru_cache(maxsize=64)
def frames(fmt, size):
    # 两帧使用不同样本，抓取跨行、跨平面和跨帧错位。P010/P012 的低位必须保持为零。
    samples, depth, shift = layout(fmt, size)
    rng = random.Random(0x2324)
    order = "big" if fmt.endswith("be") else "little"
    width = 1 if depth == 8 else 2
    return b"".join((rng.randrange(1 << depth) << shift).to_bytes(width, order)
                    for _ in range(2 * samples))


@dataclass(frozen=True)
class Case:
    src: str
    dst: str
    size: tuple
    output_size: tuple = ()

    def args(self):
        w, h = self.size
        filters = []
        if self.output_size:
            x, y = self.output_size
            filters = ["-vf", f"scale={x}:{y}"]
        return ["-v", "error", "-nostdin", "-threads", "1", "-filter_threads", "1",
                "-f", "rawvideo", "-pixel_format", self.src, "-video_size", f"{w}x{h}",
                "-i", "-", *filters, "-threads", "1", "-pix_fmt", self.dst,
                "-f", "rawvideo", "-"]

    def invoke(self, binary, data, memory=None):
        env = None if memory is None else dict(os.environ, FFMPEG_RS_MEMORY_MB=str(memory))
        result = subprocess.run([binary, *self.args()], input=data, capture_output=True,
                                env=env, timeout=10)
        if result.returncode < 0 or b"panicked at" in result.stderr:
            raise RuntimeError(f"{binary} 异常终止，状态 {result.returncode}，{result.stderr[:300]!r}")
        return result

    def compare(self, reference, candidate):
        try:
            data = frames(self.src, self.size)
            stride = frame_bytes(self.dst, self.output_size or self.size)
            outputs = []
            for binary in (reference, candidate):
                result = self.invoke(binary, data)
                if result.returncode or len(result.stdout) != 2 * stride:
                    raise RuntimeError(f"{binary} 状态 {result.returncode}，输出 "
                                       f"{len(result.stdout)}/{2 * stride} 字节，{result.stderr[:200]!r}")
                outputs.append(result.stdout)
            a, b = outputs
            if a != b:
                offsets = [i for i, (x, y) in enumerate(zip(a, b)) if x != y]
                first = offsets[0]
                frame, offset = divmod(first, stride)
                raise RuntimeError(f"{len(offsets)} 字节不同，首处为帧 {frame} 偏移 {offset}，"
                                   f"原版 {a[first]}，Rust {b[first]}")
            return len(a), None
        except (RuntimeError, subprocess.TimeoutExpired) as error:
            return 0, f"{self} {error}"


def cases(extended):
    for size in SIZES:
        for src, dst in LAYOUTS + (COLOR if extended else ()):
            yield Case(src, dst, size)
    for size, output in SCALES:
        for fmt in SCALE_FORMATS + (("gbrp", "gbrp10be") if extended else ()):
            yield Case(fmt, fmt, size, output)
        yield Case("yuv420p", "nv12", size, output)


def negative(reference, candidate, strict_exit):
    failures = 0
    codes = Counter()
    invalid = [
        (Case("gray", "gray", (0, 5)), b"x"),
        (Case("bad_input", "gray", (5, 5)), bytes(25)),
        (Case("gray", "bad_output", (5, 5)), bytes(25)),
    ]
    for src, dst in (("yuv420p", "nv12"), ("nv12", "yuv420p"), ("p010le", "yuv420p10le"),
                     ("yuv420p10be", "p010be"), ("rgba64be", "gbrap16le")):
        case = Case(src, dst, (17, 15))
        invalid.append((case, bytes(frame_bytes(src, case.size) - 1)))
    for case, data in invalid:
        a, b = (case.invoke(binary, data) for binary in (reference, candidate))
        codes[a.returncode, b.returncode] += 1
        if a.stdout or b.stdout or not a.returncode or not b.returncode or (
                strict_exit and a.returncode != b.returncode):
            print(f"负例不符 {case}，退出码 {a.returncode}/{b.returncode}", file=sys.stderr)
            failures += 1
    print(f"无效输入 {len(invalid)} 组，原版/Rust 退出码分布 {dict(codes)}，"
          f"严格比对退出码 {strict_exit}，失败 {failures} 组")
    # 空输入和完整帧后的残片可能产生部分输出。始终打印双方状态及输出字节数。
    edge = Case("yuv420p", "nv12", (5, 3))
    for name, data in (("空输入", b""), ("完整帧后残片", frames(edge.src, edge.size)[:-1])):
        a, b = (edge.invoke(binary, data) for binary in (reference, candidate))
        same = (a.returncode, a.stdout) == (b.returncode, b.stdout)
        print(f"{name} 原版/Rust 状态 {a.returncode}/{b.returncode}，"
              f"输出 {len(a.stdout)}/{len(b.stdout)} 字节，一致 {same}")
        if strict_exit and not same:
            failures += 1
    # 检查完整帧恰好达到预算时仍可处理，多一行必须在输出前拒绝。
    limits_failed = 0
    for h, allowed in ((512, True), (513, False)):
        case = Case("gray", "gray", (1024, h))
        data = bytes(1024 * h)
        result = case.invoke(candidate, data, memory=32)
        if allowed:
            ok = result.returncode == 0 and result.stdout == data
        else:
            ok = result.returncode != 0 and not result.stdout and "预算" in result.stderr.decode(errors="replace")
        if not ok:
            print(f"32 MiB 预算边界不符 {case}，状态 {result.returncode}", file=sys.stderr)
            limits_failed += 1
    print(f"Rust 32 MiB 内存预算边界 2 组，失败 {limits_failed} 组")
    return failures + limits_failed


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--reference", type=Path, required=True, help="原版 ffmpeg 可执行文件")
    parser.add_argument("--candidate", type=Path, default=Path("target/release/ffmpeg"))
    parser.add_argument("--jobs", type=int, default=2, choices=range(1, 9))
    parser.add_argument("--extended", action="store_true", help="额外执行颜色矩阵和 RGB 缩放测试")
    parser.add_argument("--strict-exit", action="store_true", help="负例退出码、空输入或残片的部分输出不一致时也判为失败")
    args = parser.parse_args()
    ref, rust = (p.resolve(strict=True) for p in (args.reference, args.candidate))
    if ref.samefile(rust):
        parser.error("原版与 Rust 版指向同一个可执行文件")
    items = list(cases(args.extended))
    total = failures = 0
    with ThreadPoolExecutor(max_workers=args.jobs) as workers:
        for n, error in workers.map(lambda item: item.compare(ref, rust), items):
            total += n
            if error:
                failures += 1
                print(error, file=sys.stderr)
    odd = sum((c.output_size or c.size)[1] % 2 for c in items)
    print(f"裸视频 {len(items)} 组，奇数输出高度 {odd} 组，"
          f"完整匹配 {total} 字节，失败 {failures} 组，扩展测试 {args.extended}")
    failures += negative(ref, rust, args.strict_exit)
    return int(failures != 0)


if __name__ == "__main__":
    sys.exit(main())
