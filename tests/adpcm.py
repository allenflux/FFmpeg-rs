#!/usr/bin/env python3
"""ADPCM 回归。原版和 Rust 逐字节对照，随后通过 rust-anything 录制、回放 CLI。"""
import argparse
import json
from pathlib import Path
import re
import subprocess
import tempfile


def cases():
    inputs = [
        "pp_bnk/GD-cut.5c", "pp_bnk/MOGODON2-cut.44c", "alp/theme-cut.tun",
        "apm/outro1.apm", "cryo-apc/cine007.APC", "kvag/credits_cut.vag",
        "creative/intro-partial.wav", "creative/BBC_2BIT.VOC",
        "creative/BBC_3BIT.VOC", "creative/BBC_4BIT.VOC",
        "citrix/citrix-stereo-2bit-8000.wav", "oki/test.wav",
        "argo-asf/PWIN22M.ASF", "argo-asf/CBK2_cut.asf",
        "funcom-iss/0004010100.iss", "rsd/hit_run_partial.rsd",
        "maxis-xa/SC2KBUG.XA", "adp/shakespr_partial.adp", "ast/demo11_02_partial.ast",
        *(f"sanyo/sanyo-mono-{n}bit-8000.wav" for n in range(3, 6)),
    ]
    for path in inputs:
        yield Path(path).stem, path, ["-frames:a", "9"]
    for index in (0, 1):
        yield f"track-{index}", "pp_bnk/VIDEOMOD-cut.11c", [
            "-map", f"0:a:{index}", "-ss", "0.02", "-t", "0.2"]
    yield "stereo-trim", "kvag/credits_cut.vag", ["-ss", "0.07", "-t", "0.3"]


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--samples", type=Path, default=Path("target/fate/samples"))
    parser.add_argument("--reference", type=Path, default=Path("target/native/dist/bin/ffmpeg"))
    parser.add_argument("--candidate", type=Path, default=Path("target/release/ffmpeg"))
    args = parser.parse_args()
    work = Path(tempfile.mkdtemp(dir="target", prefix="adpcm.")).resolve()
    print(work, flush=True)
    items = []
    for name, path, opts in cases():
        flags = ["-v", "quiet", "-i", str((args.samples / path).resolve()),
                 *opts, "-f", "s16le"]
        expected, actual = [subprocess.check_output([binary, *flags, "-"], timeout=30)
                            for binary in (args.reference, args.candidate)]
        if not expected or expected != actual:
            raise RuntimeError(f"{name} 音频不一致，原版 {len(expected)}，候选 {len(actual)}")
        items.append({"name": name, "args": [*flags, "md5:"]})
    inputs = work / "inputs.jsonl"
    inputs.write_text("".join(json.dumps(v) + "\n" for v in items))
    subprocess.run(["rust-anything", "app", "record", work, "--name", "ffmpeg",
                    "--inputs", inputs, "--no-traps", "--", args.reference.resolve()],
                   check=True, timeout=180)
    records = list((work / "rust/app-cases").glob("*.toml"))
    if len(records) != len(items):
        raise RuntimeError("录制数目不符")
    for record in records:
        if "status.code = 0\n" not in record.read_text() or not re.fullmatch(
                rb"[a-f0-9]{32}\n", record.with_suffix(".stdout").read_bytes()):
            raise RuntimeError(f"录制失败 {record.name}")
    subprocess.run(["rust-anything", "app", "replay", work, "--build", args.candidate.resolve()],
                   check=True, timeout=180)


if __name__ == "__main__":
    main()
