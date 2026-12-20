#!/usr/bin/env python3
"""汇总多路转码的 JSONL。逐任务核实耗时、文件上限和不同轮次的逐字节一致性。"""
import argparse
from collections import Counter, defaultdict
import json
import math
from pathlib import Path
import re


def distribution(rows):
    times = sorted(row["seconds"] for row in rows if "sha256" in row and not row.get("error"))
    cpu = [row["cpu_seconds"] for row in rows if row.get("timeout") and "cpu_seconds" in row]
    return dict(submitted=len(rows), passed=len(times),
                timeouts=sum(bool(r.get("timeout")) for r in rows),
                errors=sum(bool(r.get("error")) for r in rows),
                retried=sum(r.get("attempts", 1) > 1 for r in rows),
                min=times[0] if times else None, max=times[-1] if times else None,
                p95=times[math.ceil(.95 * len(times))-1] if times else None,
                timeout_last_attempt_cpu_min=min(cpu, default=None),
                timeout_last_attempt_cpu_max=max(cpu, default=None),
                max_observed_rss_kib=max((r.get("rss_kib", 0) for r in rows), default=None))


def read_run(path, inputs, outputs):
    lines = path.read_text().splitlines()
    if len(lines) < 3:
        raise ValueError(f"{path} 缺少测试记录")
    config, *rows, end = map(json.loads, lines)
    entries = config.pop("inputs", None)
    if entries is None:
        # 单片模式保留既有的扁平字段和字符串摘要。
        entries = [{key: config.pop(key) for key in
                    ("file", "input", "frames", "target_kbps", "input_bytes", "budget")}]
    cases = {entry["file"]: entry for entry in entries}
    if not cases or len(cases) != len(entries) or not rows:
        raise ValueError(f"{path} 没有任务或存在重名样片")
    names = list(cases)
    if not math.isfinite(end["elapsed"]) or end["elapsed"] <= 0:
        raise ValueError(f"{path} 无效的总耗时")
    for name, entry in cases.items():
        if inputs.setdefault(name, entry) != entry:
            raise ValueError(f"同名输入不一致 {name}")
    files = defaultdict(list)
    lanes = Counter()
    previous = defaultdict(float)
    hashes = {}
    for row in rows:
        name, lane = row["file"], row["lane"]
        files[name].append(row)
        lanes[lane] += 1
        if (lane not in range(config["workers"]) or row["index"] != lanes[lane]
                or name != names[(lanes[lane] - 1 + lane) % len(names)]):
            raise ValueError(f"{path} 测试记录缺失或乱序")
        # 原始日志按毫秒舍入，容许两个独立时间取整导致的偏差。
        start, duration = row["started"], row["seconds"]
        if (not math.isfinite(start + duration) or min(start, duration) < 0
                or start + .002 < previous[lane] or start + duration > end["elapsed"] + .002):
            raise ValueError(f"{path} 无效的任务时间或同路任务重叠")
        previous[lane] = start + duration
        if row.get("timeout") or row.get("error"):
            continue
        if not 0 < row["bytes"] <= cases[name]["budget"] or row["seconds"] > config["deadline"]:
            raise ValueError(f"{name} 超出文件或时间上限")
        if (not re.fullmatch(r"[0-9a-f]{64}", row["sha256"])
                or row["sha256"] != outputs.setdefault(name, row["sha256"])):
            raise ValueError(f"{name} 跨轮次输出不同")
        hashes[name] = row["sha256"]
    reported = end["sha256"]
    if len(names) == 1:
        reported = {names[0]: reported} if reported and hashes else {}
    if hashes != reported:
        raise ValueError(f"{path} 汇总摘要和成功记录不一致")
    summary = distribution(rows)
    if len(lanes) != config["workers"] or summary["submitted"] != sum(
            summary[k] for k in ("passed", "timeouts", "errors")):
        raise ValueError(f"{path} 任务总数不一致")
    for key in ("passed", "timeouts", "errors", "p95", "worst"):
        if end[key] != summary["max" if key == "worst" else key]:
            raise ValueError(f"{path} 统计不一致 {key}")
    return dict(config=config, order=names, untested=sorted(set(names) - files.keys()),
                elapsed=end["elapsed"], events=end["events"],
                memory_peak=end["memory_peak"], summary=summary,
                by_input={name: distribution(files[name]) for name in sorted(cases)})


def report(paths):
    inputs, outputs, runs = {}, {}, {}
    for path in paths:
        if path.stem in runs:
            raise ValueError("每轮测试请使用不同的文件名")
        runs[path.stem] = read_run(path, inputs, outputs)
    return dict(inputs=inputs, output_sha256=outputs, runs=runs)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("files", type=Path, nargs="+")
    opts = parser.parse_args()
    print(json.dumps(report(opts.files), ensure_ascii=False, indent=2))
