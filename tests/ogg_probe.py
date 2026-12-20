#!/usr/bin/env python3
"""用原版 ffprobe 录制真实媒体探测结果，再由纯 Rust 命令回放对照。"""
import argparse
import json
import shutil
import subprocess
import tempfile
from pathlib import Path


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("--samples", type=Path, default=Path("target/fate/samples"))
    parser.add_argument("--reference", type=Path, default=Path("target/native/dist/bin/ffprobe"))
    parser.add_argument("--candidate", type=Path, default=Path("target/release/ffprobe"))
    args = parser.parse_args()
    root = Path(tempfile.mkdtemp(dir="target", prefix="ogg-probe.")).resolve()
    cases = []

    def case(path, *options):
        name = Path("samples") / path
        if not (root / name).is_file():
            (root / name).parent.mkdir(exist_ok=True, parents=True)
            shutil.copyfile(args.samples / path, root / name)
        cmd = ["-v", "0", *options, str(name)]
        # 不允许错误输入或空输出使双方看起来一致。
        recorded = subprocess.run([args.reference.resolve(), *cmd], cwd=root,
                                  check=True, stdout=subprocess.PIPE, timeout=30)
        if not recorded.stdout.strip():
            raise RuntimeError(f"原版探测没有输出 {path} {options}")
        cases.append({"name": f"probe-{len(cases)}-{name.stem}", "args": cmd})

    tos = "ogg-vorbis/tos.ogg"
    chained = "ogg-vorbis/chained-meta.ogg"
    opus = "audiomatch/tones_opus_48000_stereo.opus"
    for path in (tos, chained, opus):
        for output in ("flat", "flat=h=0:s=_"):
            case(path, "-show_entries", "stream=codec_name,initial_padding,start_time", "-of", output)
    for seek in ("1.5", "2.5"):
        case(tos, "-read_intervals", seek + "%+#6", "-show_entries",
             "packet=pts,dts,duration,pos:stream=start_time,initial_padding", "-of", "flat")
    case(tos, "-seekable", "0", "-read_intervals", "2%+#2", "-show_entries",
         "packet=pts,pos", "-of", "compact")
    case(tos, "-show_entries", "frame=pts,nb_samples", "-of", "compact")
    case(chained, "-show_entries",
         "packet=pts,dts,duration,size,pos:packet_tags:packet_side_data=side_data_type",
         "-of", "compact")

    case("ogg/bear.ogv", "-select_streams", "a", "-read_intervals", "%+#10",
         "-show_packets", "-show_entries", "packet=pts,dts,duration,flags", "-of", "compact")
    case("caf/opus-large-priming.caf", "-read_intervals", "%+#4", "-show_entries",
         "packet=pts,dts,duration:packet_side_data:stream=initial_padding,start_time", "-of", "flat")

    inputs = root / "cases.jsonl"
    inputs.write_text("".join(json.dumps(item) + "\n" for item in cases))
    cmd = ["rust-anything", "app"]
    subprocess.run([*cmd, "record", root, "--name", "ogg-probe", "--inputs", inputs,
                    "--fresh", "samples", "--no-traps", "--", args.reference.resolve()],
                   check=True)
    subprocess.run([*cmd, "replay", root, "--build", args.candidate.resolve()], check=True)


if __name__ == "__main__":
    main()
