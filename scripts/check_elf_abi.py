#!/usr/bin/env python3
"""离线核对 Linux 共享库的默认符号版本、符号类型和数据大小，不加载被测程序。"""
import argparse
import os
from pathlib import Path
import subprocess


def inspect_lib(path):
    text = subprocess.check_output(
        [os.environ.get("READELF", "readelf"), "--dyn-syms", "--wide", path],
        text=True, env={**os.environ, "LC_ALL": "C"},
    )
    rows = {}
    for line in text.splitlines():
        fields = line.split()
        if len(fields) != 8 or fields[6] in ("UND", "ABS"):
            continue
        _, _, size, category, binding, visibility, _, full = fields
        name, sep, version = full.partition("@@")
        if not name.startswith(("av", "sws_", "swr_", "swscale_", "swresample_")):
            continue
        if not sep or name in rows:
            raise SystemExit(f"{path} 导出缺少唯一默认版本 {full}")
        # 函数的代码长度由实现决定。预链接程序的 COPY 重定位依赖数据对象大小。
        rows[name] = (category, binding, visibility, version, int(size, 0) if category == "OBJECT" else None)
    return rows


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("reference", type=Path, help="原版 Linux 的 lib 目录")
    parser.add_argument("candidate", type=Path, help="含七个兼容库别名的 lib 目录")
    args = parser.parse_args()
    reference = {}
    names = (Path(__file__).resolve().parents[1] / "rust/linux-exports.txt").read_text().splitlines()
    for lib in sorted({row.split()[0] for row in names}):
        expected = {row.split()[1] for row in names if row.split()[0] == lib}
        actual = inspect_lib(args.reference / (lib + ".so"))
        if expected != actual.keys():
            raise SystemExit(f"原版 {lib} 与所选构建基准不一致，差集 {sorted(expected ^ actual.keys())}")
        if reference.keys() & actual.keys():
            raise SystemExit(f"基准导出重名 {lib}")
        reference.update(actual)
        major = next(iter(actual.values()))[3].split("_")[-1]
        for suffix in ("", "." + major):
            if not (args.candidate / (lib + ".so" + suffix)).samefile(args.candidate / "libffmpeg_rs.so"):
                raise SystemExit(f"库别名指向错误 {lib}.so{suffix}")
    candidate = inspect_lib(args.candidate / "libffmpeg_rs.so")
    errors = []
    for name in sorted(reference.keys() | candidate.keys()):
        if reference.get(name) != candidate.get(name):
            errors.append(f"{name} {reference.get(name)} -> {candidate.get(name)}")
    if errors:
        raise SystemExit("\n".join(errors))
    objects = sum(row[0] == "OBJECT" for row in reference.values())
    print(f"已核对 {len(reference)} 个 Linux 动态符号，其中 {objects} 个数据对象。未验证函数参数或公开结构。")


if __name__ == "__main__":
    main()
