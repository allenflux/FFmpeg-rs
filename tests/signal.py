#!/usr/bin/env python3
"""用独立 FFmpeg 录制测试源、帧率、时间戳及平面滤镜的逐帧校验值。"""
import argparse
import json
from pathlib import Path
import subprocess
import tempfile


def cases():
    src = "testsrc2=s=96x54:r=30000/1001:d=1.3"
    for rate in ("24", "60"):
        for mode in ("zero", "inf", "down", "up", "near"):
            yield f"fps-{rate}-{mode}", ["-lavfi", f"{src},fps={rate}:round={mode}"]
    yield "start", ["-lavfi", f"{src},setpts=PTS+12,fps=12:start_time=0.15"]
    yield "short", ["-lavfi", "testsrc2=s=24x16:d=0.04,fps=1"]
    yield "eof", ["-f", "lavfi", "-i", src, "-vf", "fps=24:eof_action=pass"]
    for mode in ("smear", "mirror", "fixed", "reflect", "wrap", "fade", "margins"):
        effect = f"fillborders=left=4:right=5:top=3:bottom=2:mode={mode}:color=red"
        yield mode, ["-lavfi", f"{src},{effect}"]
    yield "alpha", ["-lavfi", "nullsrc=s=66x50:r=6:d=1,format=gbrap,"
                    "geq=r=2*X+N:g=Y:b=X+Y:a=3*X+Y+N,fillborders=2:4:3:4:margins"]
    yield "kernel", ["-lavfi", f"{src},convolution=0m=1|2|1|2|4|2|1|2|1:0rdiv=1/16"]
    for name in ("sobel", "prewitt", "roberts", "kirsch", "scharr"):
        yield name, ["-lavfi", f"{src},{name}=planes=7:scale=2:delta=10"]


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--reference", type=Path, default=Path("target/native/dist/bin/ffmpeg"))
    parser.add_argument("--candidate", type=Path, default=Path("target/release/ffmpeg"))
    args = parser.parse_args()
    if args.candidate.samefile(args.reference):
        parser.error("需要独立参考程序")
    root = Path(tempfile.mkdtemp(dir="target", prefix="signals.")).resolve()
    print(root, flush=True)
    entries = [{"name": name, "args": ["-nostdin", "-v", "error", *opts, "-bitexact",
                                     "-f", "framecrc", "-"]} for name, opts in cases()]
    inputs = root / "inputs.jsonl"
    inputs.write_text("".join(json.dumps(item) + "\n" for item in entries))
    app = ["rust-anything", "app"]
    subprocess.run([*app, "record", root, "--name", "ffmpeg", "--inputs", inputs,
                    "--no-traps", "--", args.reference.resolve()], check=True, timeout=180)
    records = list((root / "rust/app-cases").glob("*.toml"))
    if len(records) != len(entries) or any("status.code = 0\n" not in r.read_text()
            or b"\n0," not in r.with_suffix(".stdout").read_bytes() for r in records):
        raise RuntimeError("原版录制缺少有效帧")
    subprocess.run([*app, "replay", root, "--build", args.candidate.resolve()],
                   check=True, timeout=180)


if __name__ == "__main__":
    main()
