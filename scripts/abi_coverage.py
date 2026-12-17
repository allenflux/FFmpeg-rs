#!/usr/bin/env python3
"""对比固定的 Linux 原版导出清单。存在同名符号不代表行为等价。"""
import argparse
from collections import defaultdict
from pathlib import Path

root = Path(__file__).resolve().parents[1] / "rust"
parser = argparse.ArgumentParser()
parser.add_argument("--require-complete", action="store_true")
parser.add_argument("--write", action="store_true")
args = parser.parse_args()
baseline = defaultdict(set)
for line in (root / "linux-exports.txt").read_text().splitlines():
    lib, name = line.split()
    baseline[lib].add(name)
actual = set((root / "exports.txt").read_text().splitlines())
missing = []
total = 0
for lib, symbols in sorted(baseline.items()):
    total += len(symbols)
    print(f"{lib:16}{len(actual & symbols):4}/{len(symbols)}")
    missing.extend(f"{lib} {sym}\n" for sym in sorted(symbols - actual))
print(f"同名符号 {total - len(missing)}/{total}，缺失 {len(missing)}，含私有与数据符号")
if args.write:
    (root / "missing-exports.txt").write_text("".join(missing))
if args.require_complete and missing:
    raise SystemExit(1)
