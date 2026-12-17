"""离线生成 libavutil/pixdesc.c 的只读像素格式表。Cargo 构建和部署均不加载原版。"""
import ctypes as c
import sys


class Component(c.Structure):
    _fields_ = [(s, c.c_int) for s in ("plane", "step", "offset", "shift", "depth")]


class Descriptor(c.Structure):
    _fields_ = [("name", c.c_char_p), ("count", c.c_uint8), ("sx", c.c_uint8),
                ("sy", c.c_uint8), ("flags", c.c_uint64), ("comp", Component * 4),
                ("alias", c.c_char_p)]


def literal(s):
    if s is None:
        return "null()"
    if not all(chr(b).isalnum() or b in b"_,-." for b in s):
        raise ValueError(s)
    return 'c"' + s.decode("ascii") + '".as_ptr()'


def generate(path):
    lib = c.CDLL(path)
    if lib.avutil_version() != (61 << 16 | 22 << 8 | 100):
        raise SystemExit("请使用指定基准版本的 libavutil")
    get = lib.av_pix_fmt_desc_get
    get.restype = c.POINTER(Descriptor)
    rows = []
    for index in range(4096):
        current = get(index)
        if not current:
            break
        d = current.contents
        components = []
        for p in d.comp:
            values = [p.plane, p.step, p.offset, p.shift, p.depth]
            components.append("[" + ",".join(map(str, values)) + "]")
        rows.append(f"    entry({literal(d.name)}, {d.count}, {d.sx}, {d.sy}, {d.flags}, "
                    f"[{', '.join(components)}], {literal(d.alias)}), // {index}")
    if not 0 < len(rows) < 4096:
        raise SystemExit("没有得到有效的描述表")
    print("// SPDX-License-Identifier: LGPL-2.1-or-later")
    print("// scripts/pixel_table.py 从 FFmpeg a969c0ca8a 的 libavutil/pixdesc.c 生成。")
    print("// 顺序对应 AVPixelFormat。每个分量按平面、步长、偏移、移位、位深排列。")
    print("use super::*;\n\n#[rustfmt::skip]")
    print(f"pub(super) static FORMATS: [Descriptor; {len(rows)}] = [")
    print("\n".join(rows))
    print("];")


if __name__ == "__main__":
    generate(sys.argv[1])
