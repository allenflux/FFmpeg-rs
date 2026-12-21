#!/usr/bin/env python3
"""对照原版生成的示波器、直方图、动态图表逐帧校验值及时间戳。"""
import argparse
import json
import os
from pathlib import Path
import subprocess
import tempfile


def cases():
    for fmt, test in (
        ("yuv420p", "colorcorrect=analyze=median"),
        ("yuv444p10le", "colorcorrect=rl=0.1:bh=-0.25:saturation=0.9"),
        ("gray16le", "median=radius=2:radiusV=3:percentile=0.8"),
        ("yuv420p", "median=radius=3"),
        ("gbrap", "deband=range=-5:d=-2:coupling=1"),
        ("yuv444p16le", "deband=range=-7:d=-1:coupling=1:blur=0"),
        ("yuv420p", "deblock=weak:block=4:alpha=0.33"),
        ("yuv444p10le", "deblock=strong:block=8"),
        ("yuv420p", "gblur=sigma=1:sigmaV=2:steps=2"),
        ("gbrap16le", "gblur=sigma=2:sigmaV=0:planes=6"),
        ("rgb24", "colorlevels=rimin=0.15:gomax=0.77:bimin=-1"),
        ("gbrp", "curves=preset=vintage"),
        ("rgb48le", "curves=r='0/0 0.3/0.5 0.6/0.4 1/1':interp=pchip"),
        ("gbrp12le", "curves=all='0/1 0.55/0.2 1/0':b='0/0 1/1'"),
    ):
        yield test.split("=")[0] + "-" + fmt, f"testsrc2=s=80x64:r=5:d=1,format={fmt},{test}"
    for mode in ("sbs", "tab", "lines", "columns", "frameseq"):
        base = "testsrc2=s=80x64:r=5:d=1"
        yield "pack-" + mode, f"{base}[a];{base},hflip[b];[a][b]framepack={mode}"
    for fmt in ("yuv420p", "yuv422p12le"):
        for fps in ("3", "9", "30000/1001"):
            yield f"interpolate-{fmt}-{fps.replace('/', '-')}", (
                f"testsrc2=s=64x64:r=5:d=1,format={fmt},framerate=fps={fps}")
    yield "interpolate-scene", "testsrc2=s=80x60:r=4:d=2,framerate=fps=11:scene=1"
    base = "testsrc2=s=80x66:r=5:d=1.4"
    src = base + ",format=yuv420p"
    for mode in ("gray", "color", "color2", "color3", "color4", "color5"):
        yield "vector-" + mode, src + ",vectorscope=" + mode
    for kind in ("pal75bars", "pal100bars", "smptebars", "smptehdbars"):
        for fmt in ("yuv420p", "yuv444p"):
            yield f"{kind}-{fmt}", f"{kind}=size=157x117:rate=5:duration=0.4,format={fmt}"
    for kind in ("allrgb", "allyuv"):
        yield kind, f"{kind}=rate=5:duration=0.2"
    yield "box-invert", src + ",drawbox=-4:7:29:37:invert:t=5"
    yield "box-alpha", src + ",drawbox=x=iw/3:y=ih/5:w=24:h=25:t=fill:c=blue@0.45"
    yield "box-enable", src + ",drawbox=c=yellow:enable=lt(n\\,3)"
    yield "grid", src + ",drawgrid=x=-9:y=5:w=iw/5:h=ih/4:c=orange"
    yield "grid-rgb", base + ",format=rgba,drawgrid=w=13:h=8:c=0x4080C07F:replace=1"
    for name, flt in (
        ("time", "0:0.09"), ("count", "start_frame=3:end_frame=10"),
        ("mixed", "start=0.2:end=0.4:start_frame=1:end_frame=3"), ("duration", "start=0.4:duration=0.05"),
    ):
        yield "trim-" + name, "testsrc2=s=64x64:r=25:d=1,format=yuv420p,trim=" + flt
    yield "strip-fps", src + ",settb=1/1000,setpts=PTS/2:strip_fps=1"
    yield "v-same", src + ",vectorscope=x=1:y=1"
    yield "v-tint", src + ",vectorscope=t0=0.2:t1=-0.7:l=0.05:h=0.98"
    for mode in ("average", "difference128", "difference", "grainmerge", "and", "multiply"):
        yield "tblend-" + mode, src + ",tblend=all_mode=" + mode
    for mode in ("start=none", "tilt=0:pad=3", "start=black:hold=2", "end=frame"):
        yield "tilt-" + mode.replace("=", "_").replace(":", "-"), "testsrc2=s=16x16:r=5:d=5,format=yuv420p,tiltandshift=" + mode
    for name, flt in (
        ("separate", "separatefields"), ("weave", "weave=bottom"),
        ("telecine", "telecine"), ("telecine-bottom", "telecine=bottom:pattern=3223"),
        ("shuffle", "shuffleframes=2|0|-1"), ("select", "select=not(mod(n\\,2))")
    ):
        yield name, "testsrc2=s=80x64:r=5:d=2,format=yuv420p," + flt
    yield "v-intensity", src + ",vectorscope=m=color3:i=0.24"
    yield "v-axes", base + ",format=yuv444p,vectorscope=x=2:y=0"
    for mode in ("stack", "overlay", "parade"):
        yield "hist-" + mode, src + ",histogram=level_height=81:scale_height=4:d=" + mode
        yield "history-" + mode, src + ",thistogram=width=7:d=" + mode
    for mode in ("frame", "replace", "scroll", "rscroll"):
        yield "history-reverse-" + mode, src + ",thistogram=width=4:c=1:e=1:slide=" + mode + ",reverse"
    yield "histogram-log", src + ",histogram=m=logarithmic:c=6"
    yield "histogram-alpha", base + ",format=yuva444p,histogram=d=overlay:c=15,format=yuv444p"
    for mode in ("column", "row"):
        for planes in (1, 6):
            yield f"wave-{mode}-{planes}", src + f",waveform=mode={mode}:components={planes}"
    for mode in ("color", "color2", "mono"):
        yield "data-" + mode, src + f",datascope=s=258x188:x=6:y=17:axis=1:mode={mode}"
    for fmt in ("yuv444p10le", "yuv422p12le"):
        yield "data-dec-" + fmt, base + f",scale,format={fmt},datascope=s=256x192:mode=color2:components=6:format=dec"
    for mode in ("row", "column"):
        for color in ("green", "orange", "invert"):
            yield f"wave-{mode}-{color}", src + f",waveform=m={mode}:g={color}:o=0.45:c=7"
    yield "wave-parade", src + ",waveform=m=row:g=green:c=7:d=parade"
    yield "wave-alpha", base + ",format=yuva444p,waveform=m=column:g=green:c=15,format=yuv444p"
    yield "wave-multi", "color=s=84x36:r=3:d=1,format=yuv444p,waveform=m=row:g=green:o=1;color=s=52x24:r=3:d=1,format=yuv444p,waveform=m=row:g=green:o=1"
    yield "wave-peak", src + ",waveform=e=peak+instant"
    yield "wave-invert", src + ",waveform=i=0.08:r=0"
    graph = ("color=s=10x10:r=5:d=1.6,metadata=add:key=x:value=0.6:enable=lt(n\\,3),"
             "metadata=add:key=x:value=-0.7,metadata=add:key=y:value=-0.25,drawgraph=m1=x:m2=y:s=5x13")
    for mode in ("bar", "dot", "line"):
        yield "graph-" + mode, graph + ":mode=" + mode
    for mode in ("frame", "replace", "scroll", "rscroll"):
        yield "graph-reverse-" + mode, graph + ":slide=" + mode + ",reverse"


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--reference", type=Path, default=Path("target/native/dist/bin/ffmpeg"))
    parser.add_argument("--candidate", type=Path, default=Path("target/release/ffmpeg"))
    args = parser.parse_args()
    if args.candidate.samefile(args.reference):
        parser.error("需要独立的参考程序")
    work = Path(tempfile.mkdtemp(dir="target", prefix="video-scopes.")).resolve()
    print(work, flush=True)
    rows = [{"name": name, "args": ["-nostdin", "-v", "error", "-lavfi", spec,
                                    "-bitexact", "-f", "framecrc", "-"]} for name, spec in cases()]
    # 单色 PGM 故意使用奇数宽高和头部注释，避免与 PGMYUV 的行交错读取混淆。
    for n in range(12):
        raw = bytes((i * 13 + n * 47) & 255 for i in range(37 * 23))
        (work / f"{n:02}.pgm").write_bytes(b"P5\n# grayscale\n37 23\n255\n" + raw)
    for key, flt in (("frame", "start_frame=4:end_frame=11"), ("time", "start=0.08:duration=0.2")):
        rows.append({"name": "gray-" + key, "args": ["-nostdin", "-v", "error", "-i",
                     str(work / "%02d.pgm"), "-vf", "trim=" + flt, "-bitexact", "-f", "framecrc", "-"]})
    # 将完全不同的亮度与色度分量放入两个序列，检测平面顺序和分支误用。
    for side, offset in (("l", 0), ("r", 23)):
        for n in range(4):
            raw = bytes((i * 7 + n * 31 + offset) & 255 for i in range(64 * 72))
            (work / f"{side}{n:02}.pgm").write_bytes(b"P5\n64 72\n255\n" + raw)
    left = ["-c:v", "pgmyuv", "-i", str(work / "l%02d.pgm")]
    right = ["-c:v", "pgmyuv", "-i", str(work / "r%02d.pgm")]
    # 原版 framepack 的双路读到 EOF 时可能丢失尾帧，限定输出帧数后作逐字节对比。
    for shape in ("hstack", "vstack", "framepack=tab", "framepack=columns",
                  "framepack=lines", "framepack=frameseq"):
        rows.append({"name": "stereo-" + shape.replace("=", "-"),
                     "args": ["-nostdin", "-v", "error", *left, *right,
                              "-filter_complex", shape, "-frames:v", "2", "-bitexact", "-f", "framecrc", "-"]})
    for fmt in ("yuv420", "yuv422", "yuv444", "rgb"):
        spec = ("sws_flags=+accurate_rnd+bitexact;split[a][b];[b]scale=32:24,pad=36:28:2:2[c];"
                "[a][c]overlay=x=W-w-4:y=H-h:format=" + fmt)
        rows.append({"name": "composite-" + fmt,
                     "args": ["-nostdin", "-v", "error", *left,
                              "-filter_complex", spec, "-bitexact", "-f", "framecrc", "-"]})
    inputs = work / "inputs.jsonl"
    inputs.write_text("".join(json.dumps(row) + "\n" for row in rows))
    app = ["rust-anything", "app"]
    subprocess.run([*app, "record", work, "--name", "ffmpeg", "--inputs", inputs,
                    "--no-traps", "--", args.reference.resolve()], check=True, timeout=180)
    records = list((work / "rust/app-cases").glob("*.toml"))
    if len(records) != len(rows):
        raise RuntimeError("录制数目不一致")
    for record in records:
        if ("status.code = 0\n" not in record.read_text()
                or b"\n0," not in record.with_suffix(".stdout").read_bytes()):
            raise RuntimeError(f"参考录制缺少有效帧 {record}")
    for flt in ("median=radius=-1", "framerate=interp_start=256", "deblock=block=0", "gblur=steps=8", "drawbox=x=1/0", "shuffleframes=0|3", "waveform=c=42", "vectorscope=x=4:y=1", "histogram=level_height=-1"):
        cmd = ["-v", "error", "-lavfi", f"testsrc2=s=64x64:d=0.04,format=yuv420p,{flt}",
               "-bitexact", "-f", "framecrc", "-"]
        for exe in (args.reference, args.candidate):
            r = subprocess.run([exe.resolve(), *cmd], capture_output=True, timeout=10)
            if r.returncode <= 0 or b"panicked" in r.stderr:
                raise RuntimeError(f"非法选项未正确拒绝 {exe} {flt}")
    for flt in ("reverse", "tiltandshift", "datascope=s=4096x4096"):
        cmd = [args.candidate.resolve(), "-v", "error", "-lavfi",
               f"testsrc2=s=640x480:r=25:d=4,format=yuv420p,{flt}", "-f", "framecrc", "-"]
        r = subprocess.run(cmd, capture_output=True, timeout=10,
                           env={**os.environ, "FFMPEG_RS_MEMORY_MB": "32"})
        if r.returncode <= 0 or b"panicked" in r.stderr or b"\n0," in r.stdout:
            raise RuntimeError(f"内存预算不足时未拒绝 {flt}")
    subprocess.run([*app, "replay", work, "--build", args.candidate.resolve()],
                   check=True, timeout=180)


if __name__ == "__main__":
    main()
