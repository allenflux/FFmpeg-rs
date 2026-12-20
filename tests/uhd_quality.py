#!/usr/bin/env python3
"""对同名的源片和压缩成片逐帧计分。仅用独立参考程序做解码和测量。"""
import argparse
import hashlib
import json
from pathlib import Path
import re
import statistics
import subprocess
import tempfile


def measure(reference, source, output):
    with tempfile.TemporaryDirectory() as wd:
        command = [reference.resolve(), "-nostdin", "-hide_banner", "-xerror",
                   "-filter_complex_threads", "1", "-threads", "2", "-i", source.resolve(),
                   "-threads", "2", "-i", output.resolve(), "-filter_complex",
                   "[0:v][1:v]ssim=stats_file=scores:shortest=1", "-f", "null", "-"]
        proc = subprocess.run(command, cwd=wd, check=True, capture_output=True,
                              timeout=240, text=True)
        scores = [float(x) for x in re.findall(r'All:([.\d]+)', Path(wd, "scores").read_text())]
        for path in [source, output]:
            count = subprocess.check_output([reference.with_name("ffprobe"), "-v", "error",
                                             "-select_streams", "v:0", "-count_packets",
                                             "-show_entries", "stream=nb_read_packets",
                                             "-of", "csv=p=0", path], text=True, timeout=60)
            if len(scores) != int(count.strip()):
                raise ValueError(f"{path} 的视频包数与评分帧数不一致")
        return dict(file=source.name, frames=len(scores), size=output.stat().st_size,
                    sha256=hashlib.sha256(output.read_bytes()).hexdigest(),
                    ssim=float(re.findall(r'All:([.\d]+)', proc.stderr)[-1]),
                    min_ssim=min(scores), stdev=round(statistics.pstdev(scores), 6))


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--reference", type=Path, required=True)
    parser.add_argument("--inputs", type=Path, required=True)
    parser.add_argument("outputs", type=Path, nargs="+")
    args = parser.parse_args()
    for path in args.outputs:
        print(json.dumps(measure(args.reference, args.inputs / path.name, path)), flush=True)


if __name__ == "__main__":
    main()
