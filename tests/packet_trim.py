#!/usr/bin/env python3
"""按原版真实包和时间轴校验裁剪，逐字节对照后交给 rust-anything 再次回放。"""
import argparse
import json
from pathlib import Path
import subprocess
import tempfile


def cases():
    aac = "audiomatch/tones_afconvert_16000_mono_aac_lc.adts"
    m4a = "audiomatch/tones_afconvert_16000_mono_aac_lc.m4a"
    quicktime = "qtrle/aletrek-rle.mov"
    avc = "h264/h264_3bf_nopyramid_nobsrestriction.mp4"
    for name, src, filt in [
        ("partial", aac, "trim=start=420000:end=7171700"),
        ("packets", aac, "trim=start=3:start_type=pkt_index:end=4:end_type=pkt_index:end_rel=1"),
        ("milliseconds", aac, "trim=start=47:start_type=msec_pt:end=119:end_type=dur_t_msec"),
        ("empty", aac, "trim=start=4700000,trim=end=4400000"),
        ("dts", aac, "trim=start=3133700:start_type=dts:end=8100000:end_type=dts"),
        ("audio-delay", m4a, "trim=start=1777:end=7000:end_type=dur_ts"),
        ("audio-end", m4a, "trim=start=25888"),
        ("overlap", quicktime, "trim=start=14:end=306"),
        ("whole-packets", quicktime, "trim=start=14:end=306:trim_packets=0"),
        ("video-offset", quicktime, "setts=ts=TS+77,trim=start=130:start_rel=1:end=89:end_type=dur_ts"),
        ("reordering", avc, "trim=end=1444"),
        ("preroll", avc, "trim=start=3050:end=6500:preroll=1"),
        ("overflow", avc, "trim=start=4500:preroll=1:preroll_size=2"),
    ]:
        kind = "v" if src in (quicktime, avc) else "a"
        yield name, src, kind, filt


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--samples", type=Path, default=Path("target/fate/samples"))
    parser.add_argument("--reference", type=Path, default=Path("target/native/dist/bin/ffmpeg"))
    parser.add_argument("--candidate", type=Path, default=Path("target/release/ffmpeg"))
    args = parser.parse_args()
    work = Path(tempfile.mkdtemp(dir="target", prefix="packet-trim.")).resolve()
    records = []
    for name, src, kind, filt in cases():
        argv = ["-nostdin", "-v", "quiet"]
        if src.endswith(".m4a"):
            argv += ["-copyts"]
        argv += ["-i", str((args.samples / src).resolve()), "-map", f"0:{kind}:0",
                 f"-c:{kind}", "copy", f"-bsf:{kind}", filt,
                 "-fflags", "+bitexact", "-f", "framecrc", "-"]
        baseline, actual = [subprocess.check_output([exe, *argv], timeout=20)
                            for exe in (args.reference, args.candidate)]
        if not baseline or baseline != actual:
            raise RuntimeError(f"{name} 逐包输出或时间戳不同")
        records.append(dict(name=name, args=argv))
    path = work / "cases.jsonl"
    path.write_text("".join(json.dumps(r)+"\n" for r in records))
    subprocess.run(["rust-anything", "app", "record", work, "--name", "ffmpeg", "--inputs",
                    path, "--no-traps", "--", args.reference.resolve()], check=True, timeout=120)
    if len(list((work / "rust/app-cases").glob("*.toml"))) != len(records):
        raise RuntimeError("录制条数不符")
    subprocess.run(["rust-anything", "app", "replay", work, "--build", args.candidate.resolve()],
                   check=True, timeout=120)


if __name__ == "__main__":
    main()
