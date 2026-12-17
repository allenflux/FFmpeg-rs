#!/usr/bin/env python3
"""对照原版和 Rust 库的 10008 组定点 MDCT，逐字节检查输出与步幅间隙。

python3 verify_mdct.py 原版libavutil路径 兼容库路径 [--fft]
增加 --fft 可追加 2224 组复数定点 FFT。
"""
import argparse
import ctypes as c
import sys
from collections import Counter
from pathlib import Path

LENGTHS = (*range(4, 501, 2), 512, 540, 560, 588, 630, 660, 672, 720,
           756, 768, 840, 924, 960, 1008, 1024, 1152, 1200, 1260, 1344,
           1536, 1680, 1728, 1920, 2048, 2304, 2520, 2688, 3072, 4096)
CASES = ((1.0, 1, False), (0.5, 1, False), (-0.125, 1, False),
         (1.0, 2, False), (1.0, 1, True))
AMPLITUDES = (1, 10033, 13, 65537)
PTR = c.c_void_p
TX = c.CFUNCTYPE(None, PTR, PTR, PTR, c.c_ssize_t)


class Transform:
    def __init__(self, path):
        self.lib = c.CDLL(str(path.resolve()), mode=c.RTLD_LOCAL)
        self.lib.av_tx_init.argtypes = [c.POINTER(PTR), c.POINTER(PTR), c.c_int,
                                        c.c_int, c.c_int, PTR, c.c_uint64]
        self.lib.av_tx_init.restype = c.c_int
        self.lib.av_tx_uninit.argtypes = [c.POINTER(PTR)]
        self.lib.av_tx_uninit.restype = None

    def execute(self, n, inverse, gain, stride, full, samples, fft=False):
        ctx, fn = PTR(), PTR()
        # AV_TX_INT32_MDCT 使用 float 类型的缩放参数。
        rc = self.lib.av_tx_init(c.byref(ctx), c.byref(fn), 4 if fft else 5, inverse, n,
                                c.byref(c.c_float(gain)), 2 | (4 if full else 0))
        if rc or not ctx or not fn:
            raise RuntimeError((self.lib._name, n, inverse, gain, stride, full, rc))
        try:
            transform = TX(fn.value)
            results = []
            for block in samples:
                # 原版可能把输入当成临时空间，每次调用前恢复输入。
                src = (c.c_int32 * (2*n*stride + 64)).from_buffer_copy(block)
                out = type(src)()
                transform(ctx, out, src, stride * c.sizeof(c.c_int32) * (2 if fft else 1))
                results.append(bytes(out))
            return results
        finally:
            self.lib.av_tx_uninit(c.byref(ctx))
            if ctx:
                raise RuntimeError("av_tx_uninit 未清空输出指针")


def inputs(n):
    size = 4*n + 64
    for index, amp in enumerate(AMPLITUDES):
        if index < 2:
            values = [((i*131 + 23) % 47 - 19)*amp for i in range(size)]
        else:
            values = [((i*73 + 91*i*i) % 181 - 90)*amp for i in range(size)]
        yield bytes((c.c_int32 * size)(*values))


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("original", type=Path)
    parser.add_argument("candidate", type=Path)
    parser.add_argument("--fft", action="store_true", help="追加复数定点 FFT 对照")
    args = parser.parse_args()
    left, right = Transform(args.original), Transform(args.candidate)
    failures = 0
    total = 0
    stages = [(False, 0), (False, 1)]
    if args.fft:
        stages.extend([(True, 0), (True, 1)])
    for fft, inverse in stages:
        errors = Counter()
        count = 0
        for n in LENGTHS:
            if fft:
                n //= 2
            blocks = list(inputs(n))
            for gain, stride, full in (CASES[:1] if fft else CASES):
                if full and not inverse:
                    continue
                params = (n, inverse, gain, stride, full, blocks, fft)
                old, new = left.execute(*params), right.execute(*params)
                for amp, a, b in zip(AMPLITUDES, old, new):
                    count += 1
                    if a != b:
                        errors[n] += 1
                        if sum(errors.values()) <= 5:
                            pos = next(i for i, pair in enumerate(zip(a, b)) if pair[0] != pair[1])
                            print("差异", n, inverse, gain, stride, full, amp, "首个样本", pos//4)
        diff = sum(errors.values())
        name = ("I" if inverse else "") + ("FFT" if fft else "MDCT")
        print(f"{name} {count-diff}/{count} 逐字节一致，差异 {diff}")
        if errors:
            print("各长度差异数", dict(sorted(errors.items())))
        failures += diff
        total += count
    print(f"{len(LENGTHS)} 种长度合计 {total-failures}/{total} 通过")
    return int(failures != 0 or total != (12232 if args.fft else 10008))


if __name__ == "__main__":
    sys.exit(main())
