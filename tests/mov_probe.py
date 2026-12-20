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
    root = Path(tempfile.mkdtemp(dir="target", prefix="mov-probe.")).resolve()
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

    avc = "mov/vfr-7-12-1-sequence.mp4"
    elst = "mov/mp4-init-nonkeyframe.mp4"
    hevc = "mov/elst_ends_betn_b_and_i.mp4"
    sbr = "aac/sbr_edit_end.mp4"
    case(elst, "-select_streams", "v", "-show_packets", "-of", "compact")
    case(avc, "-show_entries", "packet=pts,dts,duration", "-of", "compact")
    case(sbr, "-read_intervals", "%+#3", "-show_entries", "frame=pts,duration,nb_samples")
    for path in (avc, elst, hevc, sbr):
        for algorithm in ("crc32", "SHA256", "md5"):
            case(path, "-read_intervals", "%+#4", "-show_data_hash", algorithm,
                 "-show_entries", "packet=pts,dts,duration,flags,data_hash:"
                 "stream=extradata_size,extradata_hash", "-of", "compact")
    for path in (avc, hevc):
        # 在同一次调用中同时核对容器中的原始压缩包和完成解码后的帧时间。
        case(path, "-read_intervals", "%+#4", "-show_data_hash", "CRC32",
             "-show_entries", "packet=pts,data_hash:frame=pts,duration", "-of", "compact")
    for path in ("h264-conformance/CABA3_SVA_B.264", "h264-conformance/CVNLFI2_Sony_H.jsv",
                 "h264/dts_5frames.mkv", "hevc-conformance/RAP_B_Bossen_1.bit",
                 "hevc/paired_fields.hevc", hevc):
        case(path, "-bitexact", "-threads", "1", "-show_frames", "-show_entries",
             "frame=key_frame,pts,pict_type,interlaced_frame,top_field_first",
             "-skip_pred", "all", "-skip_idct", "all")

    # 大量输出逐行校验，包括流配置、每包摘要和容器尾部填充。
    for path in ("gapless/gapless.mp3", "gapless/gapless-itunes.mp3", "ogg/intro-partial.opus",
                 "mpegts/h264small.ts", "opus/test-8-7.1.opus-small.ts", "aac/id3v1.aac"):
        more = []
        if path.endswith(".aac"):
            more = ["-f", "aac", "-fflags", "+noparse"]
        if path.endswith("itunes.mp3"):
            more = ["-show_entries", "packet=pts:packet_side_data:stream=codec_name,start_pts,"
                    "start_time,duration_ts,duration:format=start_time,duration"]
        case(path, "-print_filename", Path(path).name, "-of", "compact", "-bitexact",
             "-threads", "1", "-show_format", "-show_streams", "-show_packets",
             "-show_data_hash", "CRC32", *more)

    inputs = root / "cases.jsonl"
    inputs.write_text("".join(json.dumps(item) + "\n" for item in cases))
    cmd = ["rust-anything", "app"]
    subprocess.run([*cmd, "record", root, "--name", "mov-probe", "--inputs", inputs,
                    "--fresh", "samples", "--no-traps", "--", args.reference.resolve()],
                   check=True)
    subprocess.run([*cmd, "replay", root, "--build", args.candidate.resolve()], check=True)


if __name__ == "__main__":
    main()
