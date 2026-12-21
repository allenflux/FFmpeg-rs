#!/usr/bin/env python3
"""通过原版命令录制、回放音频包时间戳与 ID3v2 元数据，并额外逐字节比对输出。"""
import argparse
import json
from pathlib import Path
import subprocess
import tempfile


def exercise(args, binary, cases):
    work = Path(tempfile.mkdtemp(dir="target", prefix=f"audio-{binary}.")).resolve()
    reference = (args.reference / binary).resolve()
    candidate = (args.candidate / binary).resolve()
    items = []
    for index, (sample, options) in enumerate(cases):
        name = f"{index}-{Path(sample).stem}"
        path = str((args.samples / sample).resolve())
        cmd = ["-v", "quiet", "-i", path, *options]
        kind = ["-"] if binary == "ffmpeg" else []
        expected, actual = [subprocess.check_output([tool, *cmd, *kind], timeout=30)
                            for tool in (reference, candidate)]
        if not expected or expected != actual:
            raise RuntimeError(f"{name} 内容不一致，原版 {len(expected)}，Rust {len(actual)}")
        items.append({"name": name, "args": cmd + (["md5:"] if kind else [])})
    inputs = work / "cases.jsonl"
    inputs.write_text("".join(json.dumps(case) + "\n" for case in items))
    subprocess.run(["rust-anything", "app", "record", work, "--name", binary, "--inputs",
                    inputs, "--no-traps", "--", reference], check=True, timeout=180)
    if len(list((work / "rust/app-cases").glob("*.toml"))) != len(items):
        raise RuntimeError("录制条目数不符")
    subprocess.run(["rust-anything", "app", "replay", work, "--build", candidate],
                   check=True, timeout=180)
    print(f"{binary} {len(items)} 项通过，记录目录 {work}")


def probes():
    for sample in ["mov/opus-timescale1000-full.mp4", "mov/opus-timescale1000-trim.mp4",
                   "mov/opus-timescale32000-trim.mp4", "caf/ima4.caf", "caf/ilbc.caf",
                   "caf/ilbc-30ms.caf", "mkv/opus-rate44100.mka", "mkv/xiph_lacing.mka"]:
        yield sample, ["-show_entries", "packet=pts,duration,size,pos:packet_side_data:"
                       "stream=codec_name,duration_ts,nb_frames,initial_padding", "-of", "compact"]
    yield "audiomatch/tones_opus_48000_stereo.mka", [
        "-read_intervals", "0%+#2,0.5%+#2,1%+#2", "-show_entries", "packet=pts,pos", "-of", "flat"]
    yield "caf/caf-pcm16.caf", ["-show_entries", "packet=pts,duration,size,pos", "-of", "compact"]
    for sample in ("caf/ima4.caf", "caf/caf-pcm16.caf", "mov/opus-timescale32000-trim.mp4"):
        yield sample, ["-show_entries", "stream=duration_ts:format=duration", "-of", "compact"]


def mux():
    for sample in ["caf/ilbc.caf", "caf/ima4.caf", "caf/ilbc-30ms.caf",
                   "mov/opus-timescale1000-full.mp4", "mov/opus-timescale1000-trim.mp4",
                   "mov/opus-timescale32000-trim.mp4", "mov/ima-timescale1000-full.mov",
                   "mkv/prores_zlib.mkv", "mkv/xiph_lacing.mka"]:
        yield sample, ["-c", "copy", "-fflags", "+bitexact", "-f", "framecrc"]
    for version in (3, 4):
        yield "id3v2/lang_xxx.mp3", ["-c", "copy", "-id3v2_version", str(version),
                                      "-fflags", "+bitexact", "-write_xing", "0", "-f", "mp3"]
        for labels in [
            ["title=带中文的标题", "comment=hello", "lyrics-fra=paroles"],
            ["comment-Foo-Bar-eng=note", "comment-eng-=描述", "comment-xyz=test"],
            ["COMM=literal", "COMM-eng=private", "album=专辑"],
            ["genre=(17)", "track=2/9", "performer=歌手"],
            ["custom=自定义", r"id3v2_priv.owner=\x00A\xff"],
            ["artist=" + "x" * 129],
        ]:
            metadata = [item for label in labels for item in ("-metadata", label)]
            yield "id3v2/id3v2_priv.mp3", ["-map_metadata", "-1", "-c", "copy", "-fflags",
                "+bitexact", "-id3v2_version", str(version), *metadata, "-write_xing", "0",
                "-metadata_header_padding", "300", "-f", "mp3"]


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("--reference", type=Path, default=Path("target/native/dist/bin"))
    parser.add_argument("--candidate", type=Path, default=Path("target/release"))
    parser.add_argument("--samples", type=Path, default=Path("target/fate/samples"))
    args = parser.parse_args()
    exercise(args, "ffmpeg", mux())
    exercise(args, "ffprobe", probes())


if __name__ == "__main__":
    main()
