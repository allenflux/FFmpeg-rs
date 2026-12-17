#!/usr/bin/env python3
"""从本地 FATE 媒体库读取样片，按字节对照两套 ffprobe 的输出和退出状态。"""

import argparse
import json
from pathlib import Path
import shutil
import subprocess
import tempfile


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("--samples", type=Path, default=Path("target/fate/samples"))
    parser.add_argument("--reference", type=Path, default=Path("target/native/dist/bin/ffprobe"))
    parser.add_argument("--candidate", type=Path, default=Path("target/release/ffprobe"))
    args = parser.parse_args()
    root = Path(tempfile.mkdtemp(dir="target", prefix="probe-header.")).resolve()
    (root / "samples").mkdir()
    cases = []

    def case(path, *options):
        # 每份输入仅复制一次，保留目录关系，避免同名文件覆盖。
        name = Path("samples") / path
        dest = root / name
        if not dest.exists():
            dest.parent.mkdir(parents=True, exist_ok=True)
            shutil.copyfile(args.samples / path, dest)
        cases.append({"name": f"header-{len(cases)}-{name.stem}",
                      "args": ["-v", "0", *options, str(name)]})

    for path in ("aac/al04sf_48.mp4", "aac/er_eld2000np_48_ep0.mp4",
                 "aac/al_sbr_cm_48_2.mp4", "aac/al_sbr_sr_48_2_fsaac48.mp4"):
        for fmt in ("default", "compact"):
            case(path, "-show_entries", "stream=profile,seek_preroll,sample_rate", "-of", fmt)
    for path in ("mov/amve.mov", "mov/spherical.mov", "mov/dovi-p7-hvce.mp4"):
        case(path, "-select_streams", "v", "-show_entries", "stream_side_data_list")
    for path in ("probe-format/jpeg-not-cavsvideo", "probe-format/tiff-not-mpegts",
                 "probe-format/mpegts-png-prefix-unaligned", "png1/feed_4x_concat.png"):
        case(path, "-show_entries", "format=format_name")
    for path in ("mov/mov-t35-cdsc-track.mp4", "mov/mov-t35-rndr-track.mp4"):
        case(path, "-show_entries", "stream_group=index,id,type,nb_streams:"
             "stream_group_stream=index,codec_name,codec_type,codec_tag_string,id,extradata_size")
    case("mov/fcp_export8-236.mov", "-select_streams", "v:0", "-show_entries",
         "stream_group_stream=index", "-of", "compact")
    for path in ("mkv/spherical.mkv", "mkv/dovi-p7-hvce.mkv"):
        case(path, "-select_streams", "v", "-show_entries", "stream_side_data_list")
    for path in ("mkv/multiple_editions.mkv", "wav/200828-005.wav",
                 "vorbis/vorbis_chapter_extension_demo.ogg"):
        case(path, "-show_chapters", "-of", "compact")
    case("wavpack/special/cue_sheet.wv", "-show_entries", "format_tags")
    case("id3v2/id3v2_priv.mp3", "-show_entries", "format_tags")
    case("caf/opus-large-priming.caf", "-show_data", "-show_entries",
         "stream=initial_padding,extradata")
    for selection in ("p:769", "p:769:v:0", "p:769:a", "p:769:a:1", "p:768"):
        case("mpegts/loewe.ts", "-select_streams", selection, "-show_entries", "stream=codec_name")
    case("mpegts/loewe.ts", "-show_entries",
         "packet=stream_index,pts:packet_side_data_list:program=program_id,nb_streams:"
         "program_stream=index,codec_name", "-of", "compact", "-read_intervals", "%+#2")

    inputs = root / "cases.jsonl"
    inputs.write_text("".join(json.dumps(item) + "\n" for item in cases))
    cmd = ["rust-anything", "app"]
    subprocess.run([*cmd, "record", root, "--name", "probe-headers", "--inputs", inputs,
                    "--fresh", "samples", "--no-traps", "--", args.reference.resolve()],
                   check=True)
    subprocess.run([*cmd, "replay", root, "--build", args.candidate.resolve()], check=True)


if __name__ == "__main__":
    main()
