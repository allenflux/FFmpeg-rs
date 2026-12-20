#!/usr/bin/env python3
"""单轨原始视频差分。先验证可定位文件，再录制管道封装和交叉解码输出。"""
import argparse
import json
from pathlib import Path
import random
import subprocess
import tempfile


def cases():
    for name in ("yuv420p", "bgr24", "bgr555le", "monow", "uyva", "vyu444", "yuv4",
                 "y41p", "v210", "v210-10", "r210"):
        opts = ["-c:v", name] if name in ("yuv4", "y41p", "r210", "v210") else [
            "-c:v", "rawvideo", "-pix_fmt", name]
        if name == "v210-10":
            opts = ["-c:v", "v210", "-pix_fmt", "yuv422p10le"]
        yield name, opts, 64, 42
    # 覆盖 DIB 字节对齐、v210 最后不满六个像素、YUV4 尾部单行。
    for name in ("bgr24", "v210", "yuv4"):
        yield name + "-stride", (["-c:v", "rawvideo", "-pix_fmt", name]
                                 if name == "bgr24" else ["-c:v", name]), 34, 35


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--reference", type=Path, default=Path("target/native/dist/bin/ffmpeg"))
    parser.add_argument("--candidate", type=Path, default=Path("target/release/ffmpeg"))
    args = parser.parse_args()
    work = Path(tempfile.mkdtemp(dir="target", prefix="uncompressed-avi.")).resolve()
    print(work, flush=True)
    records = []
    common = ["-nostdin", "-v", "quiet", "-bitexact"]
    flags = ["-sws_flags", "+accurate_rnd+bitexact", "-fflags", "+bitexact"]

    def run(exe, argv):
        return subprocess.check_output([exe, *argv], timeout=12, stdin=subprocess.DEVNULL)

    def compare(name, argv):
        a, b = [run(e, argv) for e in (args.reference, args.candidate)]
        if not a or a != b:
            raise RuntimeError(f"{name} 不一致，字节数 {len(a)} 和 {len(b)}")
        records.append({"name": name, "args": argv})
        return a

    rng = random.Random(9273)
    for name, opts, w, h in cases():
        src = work / f"{name}.yuv"
        ref = work / f"{name}-ref.avi"
        port = work / f"{name}-rust.avi"
        src.write_bytes(rng.randbytes((w*h + 2*((w+1)//2)*((h+1)//2))*3))
        enc = [*common, "-f", "rawvideo", "-s", f"{w}x{h}", "-pix_fmt", "yuv420p",
               "-chroma_sample_location", "center", "-i", str(src), *opts, *flags, "-f", "avi"]
        run(args.reference, [*enc, ref])
        run(args.candidate, [*enc, port])
        if ref.read_bytes() != port.read_bytes():
            raise RuntimeError(f"{name} AVI 文件内容不同")
        compare(name + "-mux", [*enc, "-"])
        dec = ["-pix_fmt", "yuv420p", *flags, "-f", "rawvideo", "-"]
        result = compare(name + "-demux", [*common, "-i", str(ref), *dec])
        if result != run(args.reference, [*common, "-i", port, *dec]):
            raise RuntimeError(f"{name} 交叉解码结果不同")

    for fmt in ("bgr24", "rgb555le", "rgb565le", "v30xle"):
        ref, port = (work / f"{fmt}-{tag}.mov" for tag in ("ref", "port"))
        sws = ["-sws_flags", "neighbor+bitexact"] if fmt == "v30xle" else []
        movflags = ["-movflags", "+faststart"] if fmt == "rgb565le" else []
        cmd = [*common, "-f", "rawvideo", "-s", "64x42", "-pix_fmt", "yuv420p",
               "-framerate", "30000/1001", "-i", str(work / "yuv420p.yuv"), "-c:v",
               "rawvideo", "-pix_fmt", fmt, *sws, *flags, *movflags, "-f", "mov"]
        run(args.reference, [*cmd, ref])
        run(args.candidate, [*cmd, port])
        if ref.read_bytes() != port.read_bytes():
            raise RuntimeError(f"{fmt} MOV 文件内容不同")
        compare(fmt + "-mov", [*common, "-i", str(ref), "-pix_fmt", "yuv420p",
                               *sws, *flags, "-f", "rawvideo", "-"])
    for fmt, stride, n in (("rgb24", "112", 112*35), ("yuv420p", "40,20,20", 40*35+40*18)):
        path = work / f"{fmt}.raw"
        path.write_bytes(rng.randbytes(2*n + 17))
        compare(fmt + "-raw-stride", [*common, "-f", "rawvideo", "-video_size", "34x35",
                                      "-pixel_format", fmt, "-stride", stride, "-i", str(path),
                                      "-fflags", "+bitexact", "-f", "framecrc", "-"])
    for fmt, pred in (("gbrap", "median"), ("gbrp", "left"), ("yuv420p", "none"),
                      ("yuv422p", "median"), ("yuv444p", "left")):
        ref = work / f"utvideo-{fmt}.avi"
        port = work / f"utvideo-{fmt}-rust.avi"
        cmd = [*common, "-f", "rawvideo", "-s", "64x42", "-i", str(work / "yuv420p.yuv"),
               "-c:v", "utvideo", "-pix_fmt", fmt, "-slices", "3", "-pred", pred, *flags]
        run(args.reference, [*cmd, ref])
        run(args.candidate, [*cmd, port])
        if ref.read_bytes() != port.read_bytes():
            raise RuntimeError(f"{fmt} Ut Video AVI 文件内容不同")
        compare("utvideo-" + fmt + "-packets", [*cmd, "-f", "framemd5", "-"])
        compare("utvideo-" + fmt, [*common, "-i", str(ref), "-f", "rawvideo", "-"])

    # 拒绝截断的媒体块、越界的 RIFF 子块和超出调用者限制的图像，原目标应保持不变。
    original = (work / "yuv420p-ref.avi").read_bytes()
    mov = (work / "bgr24-ref.mov").read_bytes()
    offset = mov.index(b"stco") + 12
    ut = (work / "utvideo-gbrp.avi").read_bytes()
    index = ut.index(b"movi") + 12 + 256
    broken = work / "broken.avi"
    dest = work / "old.yuv"
    dest.write_bytes(b"previous")
    for data, opts in [
        (original[:original.index(b"movi")+13], []),
        (original[:16]+b"\xfe\xff\xff\xff"+original[20:], []),
        (original[:176]+b"\xff"*4+original[180:], []),
        (original, ["-max_pixels", "100"]),
        (original, ["-format_whitelist", "rawvideo"]),
        (mov[:offset]+b"\xff"*4+mov[offset+4:], []),
        (ut[:index]+b"\xff"*4+ut[index+4:], []),
        (b"x"*8192, ["-f", "rawvideo", "-s", "34x35", "-pixel_format", "yuv420p",
                     "-stride", "34,17"]),
        (b"x"*8192, ["-f", "rawvideo", "-s", "34x35", "-pixel_format", "rgb24",
                     "-stride", "90"]),
        (b"x"*8192, ["-f", "rawvideo", "-s", "34x35", "-pixel_format", "rgb24",
                     "-stride", "2147483647"]),
    ]:
        broken.write_bytes(data)
        proc = subprocess.run([args.candidate, *common, "-y", "-xerror", *opts, "-i", broken,
                               "-f", "rawvideo", dest], capture_output=True, timeout=10)
        if (proc.returncode <= 0 or b"panicked" in proc.stderr or dest.read_bytes() != b"previous"
                or list(work.glob("*.part"))):
            raise RuntimeError("畸形数据处理或输出原子性错误")

    path = work / "cases.jsonl"
    path.write_text("".join(json.dumps(row)+"\n" for row in records))
    subprocess.run(["rust-anything", "app", "record", work, "--name", "ffmpeg", "--inputs",
                    path, "--no-traps", "--", args.reference.resolve()], check=True, timeout=120)
    if len(list((work / "rust/app-cases").glob("*.toml"))) != len(records):
        raise RuntimeError("录制条数不符")
    subprocess.run(["rust-anything", "app", "replay", work, "--build", args.candidate.resolve()],
                   check=True, timeout=120)


if __name__ == "__main__":
    main()
