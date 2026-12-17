"""用两个独立的共享库比对 LZO 短输入和名称匹配，不修改全局动态库路径。"""
import argparse
import ctypes as c
import itertools
from pathlib import Path
import random


def load_library(path):
    lib = c.CDLL(str(path.resolve(strict=True)))
    ip = c.POINTER(c.c_int)
    lib.av_lzo1x_decode.argtypes = [c.c_void_p, ip, c.c_void_p, ip]
    lib.av_match_name.argtypes = [c.c_char_p, c.c_char_p]
    lib.av_match_list.argtypes = [c.c_char_p, c.c_char_p, c.c_char]
    return lib


def decode(lib, raw, capacity):
    # 原版允许对齐读写，实际比较仅包含有效输出及剩余长度。
    dst = c.create_string_buffer(capacity + 64)
    src = c.create_string_buffer(raw, len(raw) + 32)
    ni, no = c.c_int(len(raw)), c.c_int(capacity)
    ret = lib.av_lzo1x_decode(dst, c.byref(no), src, c.byref(ni))
    if not 0 <= no.value <= capacity or not 0 <= ni.value <= len(raw):
        raise RuntimeError((ret, ni.value, no.value))
    return ret, no.value, ni.value, dst.raw[:capacity-no.value]


def compare(ref, candidate):
    if ref.samefile(candidate):
        raise ValueError("请提供两份独立构建")
    libs = [load_library(path) for path in (ref, candidate)]
    rng = random.Random(24681)
    for _ in range(20000):
        raw = rng.randbytes(rng.randrange(1, 50))
        n = rng.randrange(1, 120)
        a, b = [decode(lib, raw, n) for lib in libs]
        if a != b:
            raise RuntimeError((raw.hex(), n, a, b))
    print("LZO 通过 20000 组")
    names = [bytes(x) for n in range(5) for x in itertools.product(b"aA,-", repeat=n)]
    for name, args in (("av_match_name", ()), ("av_match_list", (b",",))):
        ref_fn, rust_fn = (getattr(lib, name) for lib in libs)
        for a, b in itertools.product(names, repeat=2):
            if ref_fn(a, b, *args) != rust_fn(a, b, *args):
                raise RuntimeError((name, a, b))
        print(f"{name} 通过 {len(names)**2} 组")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("reference", type=Path)
    parser.add_argument("candidate", type=Path)
    opts = parser.parse_args()
    compare(opts.reference, opts.candidate)
