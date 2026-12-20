#!/usr/bin/env python3
"""在实际 4K 转码路径破坏非关键包，检查严格模式、已有成片和暂存文件。"""
import argparse
import json
import os
from pathlib import Path
import subprocess
from tempfile import TemporaryDirectory

from compression_service import parameters, probe
from xerror_avc import variants


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--reference", type=Path, default=Path("target/native/dist/bin"))
    parser.add_argument("--bin", type=Path, default=Path("target/release"))
    parser.add_argument("input", type=Path, help="uhd_samples.py 生成的 n18-01s.mp4")
    args = parser.parse_args()
    env = dict(os.environ, FFMPEG_RS_NETWORK="0", FFMPEG_RS_GPU="0",
               FFMPEG_RS_MEMORY_MB="512", FFMPEG_RS_CPU_CORES="1")
    native = dict(os.environ, LD_LIBRARY_PATH=str(args.reference.parent / "lib"))
    packets = json.loads(subprocess.check_output(
        [args.reference / "ffprobe", "-v", "error", "-select_streams", "v:0",
         "-show_packets", "-of", "json", args.input], env=native, timeout=30))["packets"]
    info = probe(args.reference, args.input, True)
    prefix, tail, rate, _ = parameters(args.input, info)
    with TemporaryDirectory() as wd:
        source, dest = Path(wd, "damaged.mp4"), Path(wd, "out.mp4")
        prefix[prefix.index(args.input)] = source
        for name, content in variants(args.input.read_bytes(), packets[1]):
            source.write_bytes(content)
            dest.write_bytes(b"previous")
            reference = subprocess.run([args.reference / "ffmpeg", "-v", "error", "-threads", "1",
                                        "-xerror", "-i", source, "-an", "-f", "null", "-"],
                                       env=native, capture_output=True, timeout=30)
            result = subprocess.run([args.bin / "ffmpeg", *prefix, "-b:v", f"{rate}k", *tail, dest],
                                    env=env, capture_output=True, timeout=60)
            if (reference.returncode != (-1094995529 & 255) or
                    result.returncode != reference.returncode or b"panicked" in result.stderr or
                    dest.read_bytes() != b"previous" or list(Path(wd).glob("*.part"))):
                raise RuntimeError((name, reference.returncode, result.returncode, result.stderr[:256]))
            print(name, result.returncode)


if __name__ == "__main__":
    main()
