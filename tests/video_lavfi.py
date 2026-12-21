#!/usr/bin/env python3
"""用 rust-anything 比较原版和 Rust 对合成输入的逐帧探测结果。"""
import argparse
import json
from pathlib import Path
import subprocess
import tempfile


def cases():
    base = "testsrc2=s=76x54:r=5:d=0.8"
    src = base + ",format=yuv420p"
    tags = "frame=pts:frame_tags"
    for field in ("frame=pts,pts_time,duration,width,height,pix_fmt", "packet=pts,dts,duration,stream_index",
                  "stream=index,codec_name,width,height,pix_fmt,r_frame_rate,time_base",
                  "format=nb_streams,format_name", "frame=pts,pix_fmt:packet=pts,dts"):
        yield "timing-" + field.split("=")[0] + str(len(field)), src, field
    for key, op in (
        ("bbox", "bbox=min_val=190"),
        ("noise", "bitplanenoise=bitplane=3"),
        ("entropy", "entropy"),
        ("entropy-diff", "entropy=mode=diff"),
        ("stats", "signalstats"),
        ("stats-extra", "signalstats=stat=tout+vrep+brng"),
        ("scdet", "scdet=threshold=1"),
        ("tag", r"metadata=add:key=x:value=5:enable=lt(n\,2),metadata=add:key=y:value=6"),
        ("gray", "scale,format=gray16,bbox=min_val=30000"),
    ):
        yield key, src + "," + op, tags
    for pix in ("yuv420p10le", "yuv422p12le", "yuv444p16le"):
        yield "signal-" + pix, src + ",scale,format=" + pix + ",signalstats", tags
    yield "flash", (
        "color=black:s=40x48:r=4:d=0.25[a];color=white:s=40x48:r=4:d=0.5[b];"
        "[a][b]concat=n=2,format=rgb24,photosensitivity=frames=3:threshold=90:blend=0"
    ), tags
    yield "concat-black", (
        "color=black:s=76x54:r=5:d=0.4[a];" + src
        + "[b];[a][b]concat=n=2:v=1:a=0,blackdetect=pix_th=0.25"
    ), tags
    yield "chroma", src + ",scale=out_chroma_loc=left", "frame=chroma_location"
    yield "select", r"smptebars=s=96x54:r=5:d=1,select=n=2:e=1+mod(n\,2)[out0][out1]", "packet=pts,pts_time,stream_index"
    yield "corr", src + "[a];" + src + ",negate[b];[a][b]corr", tags
    yield "roi", (
        "color=s=16x16:r=5:d=1,addroi=1:1:8:8:-1/7,metadata=add:key=a:value=3:enable=not(n),"
        "drawgraph=m1=a:s=20x12"
    ), "frame=pts:frame_tags:frame_side_data=side_data_type"


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--reference", type=Path, default=Path("target/native/dist/bin/ffprobe"))
    parser.add_argument("--candidate", type=Path, default=Path("target/release/ffprobe"))
    args = parser.parse_args()
    if args.candidate.samefile(args.reference):
        parser.error("需要独立的参考程序")
    work = Path(tempfile.mkdtemp(dir="target", prefix="video-lavfi.")).resolve()
    print(work, flush=True)
    rows = [{"name": name, "args": ["-v", "error", "-of", "compact=p=0", "-show_entries", key,
                                      "-bitexact", "-f", "lavfi", spec]} for name, spec, key in cases()]
    inputs = work / "inputs.jsonl"
    inputs.write_text("".join(json.dumps(row) + "\n" for row in rows))
    app = ["rust-anything", "app"]
    subprocess.run([*app, "record", work, "--name", "ffprobe", "--inputs", inputs,
                    "--no-traps", "--", args.reference.resolve()], check=True, timeout=150)
    records = list((work / "rust/app-cases").glob("*.toml"))
    if len(records) != len(rows):
        raise RuntimeError("录制数目不一致")
    for record in records:
        if ("status.code = 0\n" not in record.read_text()
                or not record.with_suffix(".stdout").read_bytes().strip()):
            raise RuntimeError(f"参考录制缺少探测数据 {record}")
    subprocess.run([*app, "replay", work, "--build", args.candidate.resolve()],
                   check=True, timeout=150)


if __name__ == "__main__":
    main()
