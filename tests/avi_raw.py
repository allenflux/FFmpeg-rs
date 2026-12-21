#!/usr/bin/env python3
"""AVI 与 MOV 无损视频差分。先验证可定位文件，再录制管道封装和交叉解码输出。"""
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
    parser.add_argument("--samples", type=Path, help="可选的上游 FATE 样本根目录")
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

    for codec, fmt, pred in (
        ("ffvhuff", "yuv420p", "left"), ("ffvhuff", "yuv420p12le", "median"),
        ("ffvhuff", "yuv422p10le", "left"), ("ffvhuff", "yuv444p16le", "plane"),
        ("ffvhuff", "yuv444p", "left"), ("ffvhuff", "gbrp", "plane"),
        ("huffyuv", "yuv422p", "median"), ("huffyuv", "bgra", "plane"),
        ("huffyuv", "rgb24", "left"),
        ("magicyuv", "gbrp", "gradient"), ("magicyuv", "gbrap", "median"),
        ("magicyuv", "yuv420p", "left"), ("magicyuv", "gray", "median"),
        ("magicyuv", "yuv444p", "left"), ("magicyuv", "yuv422p", "gradient"),
        ("magicyuv", "yuva444p", "median"),
    ):
        key = f"{codec}-{fmt}-{pred}"
        ref, port = (work / f"{key}-{tag}.avi" for tag in ("ref", "port"))
        sws = ["-sws_flags", "neighbor"] if codec == "huffyuv" else []
        if codec == "magicyuv":
            sws = ["-slices", "3", "-threads", "1"]
        cmd = [*common, "-f", "rawvideo", "-s", "64x42", "-pix_fmt", "yuv420p",
               "-i", str(work / "yuv420p.yuv"), "-c", "rawvideo", "-c:v", codec,
               "-pix_fmt", fmt, "-pred", pred, *sws, *flags, "-f", "avi"]
        run(args.reference, [*cmd, ref])
        run(args.candidate, [*cmd, port])
        if ref.read_bytes() != port.read_bytes():
            raise RuntimeError(f"{key} AVI 文件不同")
        compare(key + "-mux", [*cmd, "-"])
        compare(key + "-demux", [*common, "-i", str(ref), "-f", "rawvideo", "-"])

    for mode in ("0", "1", "2"):
        key = "cljr-" + mode
        ref, port = (work / f"{key}-{tag}.avi" for tag in ("ref", "port"))
        cmd = [*common, "-f", "rawvideo", "-s", "64x42", "-pix_fmt", "yuv420p",
               "-i", str(work / "yuv420p.yuv"), "-c:v", "cljr", "-dither_type", mode,
               "-strict", "-1", "-pix_fmt", "yuv411p", *flags, "-f", "avi"]
        run(args.reference, [*cmd, ref])
        run(args.candidate, [*cmd, port])
        if ref.read_bytes() != port.read_bytes():
            raise RuntimeError(f"{key} AVI 文件不同")
        compare(key + "-mux", [*cmd, "-"])
        compare(key + "-demux", [*common, "-i", str(ref), "-f", "rawvideo", "-"])

    # 连续重复帧、局部变化和整帧切换，覆盖游程跳过、跨行边界和定期关键帧。
    for fmt, step in (("rgb24", 3), ("argb", 4), ("gray", 1), ("rgb555be", 2)):
        key = "qtrle-" + fmt
        path = work / f"{key}.raw"
        ref, port = (work / f"{key}-{tag}.mov" for tag in ("ref", "port"))
        n = 268*22*step
        src = rng.randbytes(n)
        delta = src[:n//2] + bytes(35*step) + src[n//2+35*step:]
        path.write_bytes(src*2 + delta + bytes(n) + src)
        movflags = ["-movflags", "+faststart"] if fmt == "argb" else []
        cmd = [*common, "-f", "rawvideo", "-s", "268x22", "-pix_fmt", fmt,
               "-i", str(path), "-c:v", "qtrle", "-pix_fmt", fmt, "-g", "3",
               *flags, *movflags, "-f", "mov"]
        run(args.reference, [*cmd, ref])
        run(args.candidate, [*cmd, port])
        if ref.read_bytes() != port.read_bytes():
            raise RuntimeError(f"{key} MOV 文件不同")
        compare(key + "-demux", [*common, "-i", str(ref), "-f", "rawvideo", "-"])

    if args.samples:
        # 对照原始媒体的逐帧时间戳和校验值，覆盖纯色、含空包、隔行与尾部截断的输入。
        cases_external = [
            ("fraps/Griffin_Ragdoll01-partial.avi", []),
            ("fraps/sample-v1.avi", ["-an"]),
            ("fraps/test3-nosound-partial.avi", []),
            ("fraps/psclient-partial.avi", ["-pix_fmt", "rgb24", "-vf", "scale"]),
            ("fraps/WoW_2006-11-03_14-58-17-19-nosound-partial.avi", []),
            ("fraps/fraps-v5-bouncing-balls-partial.avi", []),
            ("lagarith/lag-rgb24.avi", []),
            ("lagarith/lag-rgb32.avi", ["-pix_fmt", "bgra", "-vf", "scale"]),
            ("lagarith/lag-yuy2.avi", []),
            ("lagarith/lag-yv12.avi", []),
            ("lagarith/lagarith-red.avi", []),
            ("magy/magy_rgb_median.avi", []),
            ("magy/magy_rgba_gradient.avi", []),
        ]
        for mode in ("passthrough", "vfr", "cfr"):
            cases_external.append(("lagarith/lagarith-1.3.27-black-frames-and-off-by-ones.avi",
                                   ["-fps_mode", mode]))
        # 该样片的前两张有效图像相隔 25 个时钟周期。限制输出帧数和限制时长应分别生效。
        for limit in (["-frames:v", "5"], ["-t", "0.25"]):
            cases_external.append(("lagarith/lagarith-1.3.27-black-frames-and-off-by-ones.avi",
                                   ["-fps_mode", "cfr", *limit]))
        for index, (relative, options) in enumerate(cases_external):
            media = (args.samples / relative).resolve(strict=True)
            compare(f"external-{index:02}-{media.stem}",
                    [*common, "-i", str(media), *options, "-fflags", "+bitexact",
                     "-f", "framecrc", "-"])

    # 拒绝截断的媒体块、越界的 RIFF 子块和超出调用者限制的图像，原目标应保持不变。
    original = (work / "yuv420p-ref.avi").read_bytes()
    mov = (work / "bgr24-ref.mov").read_bytes()
    offset = mov.index(b"stco") + 12
    ut = (work / "utvideo-gbrp.avi").read_bytes()
    index = ut.index(b"movi") + 12 + 256
    magic = (work / "magicyuv-gray-median-ref.avi").read_bytes()
    magy_offset = magic.index(b"movi") + 12 + 36
    huff = (work / "huffyuv-yuv422p-median-ref.avi").read_bytes()
    huff_table = huff.index(b"strf") + 8 + 40 + 4
    qtrle = (work / "qtrle-rgb24-ref.mov").read_bytes()
    run_start = qtrle.index(b"mdat") + 4 + 6

    def constant_table(count, size):
        # 固定样本大小不需要逐帧索引。故意同步三个表的计数，确保长度检查来自媒体区及分配预算。
        data = bytearray(qtrle)
        for tag, step, value in [(b"stts", 12, count), (b"stsz", 8, size),
                                 (b"stsz", 12, count), (b"stsc", 16, count)]:
            start = data.index(tag) + step
            data[start:start+4] = value.to_bytes(4, "big")
        return data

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
        (magic[:magy_offset]+b"\xff"*4+magic[magy_offset+4:], []),
        (huff[:huff_table]+b"\x00"*8+huff[huff_table+8:], []),
        (qtrle[:run_start]+b"\xff"*8+qtrle[run_start+8:], []),
        (constant_table(1 << 20, 1024), []),
        (constant_table(2048, 7), ["-max_alloc", "24576"]),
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
