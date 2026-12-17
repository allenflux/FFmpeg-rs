"""逐字节对照原版 NUT 的文件头、帧、同步点、索引和 md5: 输出。"""
import argparse
from hashlib import md5
from pathlib import Path
from subprocess import run
from tempfile import TemporaryDirectory


def encode(binary, args, dest="-"):
    return run([binary, "-v", "error", "-y", *args, dest],
               check=True, stdout=-1, timeout=30).stdout


def compare(ref, candidate, work):
    # 小帧复用同步点，大帧独立写带校验的头，整帧率与分数帧率使用不同时间基。
    cases = [
        ("yuvtestsrc", "4x4", "25", 5, "yuv444p"),
        ("rgbtestsrc", "64x41", "60", 18, "rgba"),
        ("yuvtestsrc", "320x181", "30000/1001", 3, "yuv444p"),
        ("rgbtestsrc", "352x288", "25", 5, "rgb24"),
        ("yuvtestsrc", "128x96", "30", 2, "yuv444p"),
    ]
    for source, size, fps, nframes, fmt in cases:
        for opts in ([], ["-bitexact"]):
            args = ["-f", "lavfi", "-i", f"{source}=s={size}:r={fps}",
                    *opts, "-c:v", "rawvideo", "-frames:v", str(nframes),
                    "-pix_fmt", fmt, "-f", "nut"]
            original = encode(ref, args)
            out = work / "clip.nut"
            encode(candidate, args, str(out))
            assert out.read_bytes() == original, args
            assert encode(candidate, args) == original, args
            digest = (md5(original).hexdigest() + "\n").encode()
            assert encode(candidate, args, "md5:") == digest, args
            path = work / "digest"
            encode(candidate, args, f"md5:{path}")
            assert path.read_bytes() == digest, args

    # 文件级开关只影响紧随其后的输入或输出，核对两种软件标识行为。
    for before, after in [(["-bitexact"], []), ([], ["-bitexact"])]:
        args = [*before, "-f", "lavfi", "-i", "yuvtestsrc=s=16x16", *after,
                "-frames:v", "1", "-c:v", "rawvideo", "-f", "framecrc"]
        assert encode(candidate, args) == encode(ref, args), args

    # 包含 16 位定点数不能表示的值、负零、无穷和 NaN，描述符往返须保留原始位。
    source = work / "gray.raw"
    source.write_bytes(bytes.fromhex("00000080 0000807f 1234c07f 5555553f"))
    for fmt in ("grayf32le", "grayf32be"):
        args = ["-f", "rawvideo", "-s", "2x2", "-pix_fmt", "grayf32le",
                "-i", str(source), "-vf", "pixdesctest", "-pix_fmt", fmt,
                "-c:v", "rawvideo", "-f", "rawvideo"]
        assert encode(candidate, args) == encode(ref, args), args

    # 每平面按独立步长处理，覆盖半宽尾列和滤镜在行边界的复制行为。
    source = work / "source.raw"
    source.write_bytes(bytes((p * 73 + p // 7) % 256 for p in range((13*9+7*5*2)*2)))
    for mode in range(25):
        args = ["-f", "rawvideo", "-s", "13x9", "-pix_fmt", "yuv420p",
                "-i", str(source), "-vf", f"removegrain={mode}:{mode}:{mode}",
                "-c:v", "rawvideo", "-pix_fmt", "yuv420p", "-f", "rawvideo"]
        assert encode(candidate, args) == encode(ref, args), args
    print("NUT 与 md5: 10 组、文件级开关 2 组、浮点分量 2 组、removegrain 25 组均与原版逐字节一致")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--reference", default="target/native/dist/bin/ffmpeg")
    parser.add_argument("--candidate", default="target/release/ffmpeg")
    options = parser.parse_args()
    with TemporaryDirectory() as temp:
        compare(options.reference, options.candidate, Path(temp))
