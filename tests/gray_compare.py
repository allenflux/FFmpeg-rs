"""用同一份 9.1.git C 客户端逐字节验证灰度转换，覆盖滤镜图和 sws_scale_frame。"""
import argparse
import io
import os
from pathlib import Path
import subprocess
import sys
import tempfile


def build(source, headers, library, binary, original):
    suffix = "dylib" if sys.platform == "darwin" else "so"
    names = ("avfilter", "swscale", "avutil") if original else ("ffmpeg_rs",)
    libs = [(library / f"lib{name}.{suffix}").resolve(strict=True) for name in names]
    extra = [] if sys.platform == "darwin" else [f"-Wl,-rpath-link,{library}"]
    subprocess.run([os.environ.get("CC", "cc"), "-std=c11", "-O1", f"-I{headers}", source,
                    *libs, *extra, f"-Wl,-rpath,{library}", "-lm", "-o", binary],
                   check=True, timeout=90)


def observe(binary, library, scalar):
    env = dict(os.environ, LD_LIBRARY_PATH=str(library), DYLD_LIBRARY_PATH=str(library))
    result = subprocess.run([binary, *(["--scalar"] if scalar else [])], env=env,
                            stdout=subprocess.PIPE, check=True, timeout=300)
    return io.BytesIO(result.stdout)


def compare(expected, actual, mode):
    # 解析每个输出帧的完整像素，出错时同时给出参数和首个错误像素的位置。
    frames = pixels = odd = known = failures = 0
    while header := expected.readline():
        if actual.readline() != header:
            raise RuntimeError(f"第 {frames + 1} 组参数与基准不同，预期 {header!r}")
        w, h, space, color_range, location, pattern, reverse = map(int, header.split())
        size = w * h
        a, b = expected.read(size), actual.read(size)
        if len(a) != size or len(b) != size:
            raise RuntimeError(f"第 {frames + 1} 组像素缺失")
        if a != b:
            failures += 1
            if failures <= 3:
                i = next(j for j in range(size) if a[j] != b[j])
                print(f"{mode} {w}x{h} 矩阵={space} 范围={color_range} 色度={location} "
                      f"图案={pattern} 反向={reverse} ({i % w},{i // w}) "
                      f"原版={a[i]} Rust={b[i]}", file=sys.stderr)
        odd += h % 2
        known += (frames < 2400 and h % 2)
        frames += 1
        pixels += size
    if (frames, odd, known) != (9932, 8972, 1440) or actual.read(1):
        raise RuntimeError(f"对照场景数量错误，得到 {(frames, odd, known)}")
    print(f"{mode} 共 {frames} 组，奇数高度 {odd} 组，含原有 {known} 组，"
          f"逐字节比较 {pixels} 个像素，差异 {failures} 组")
    return failures


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--reference", type=Path, required=True, help="原版安装目录")
    parser.add_argument("--lib", type=Path, required=True, help="Rust 动态库目录")
    args = parser.parse_args()
    prefix = args.reference.resolve(strict=True)
    lib = args.lib.resolve(strict=True)
    baseline = prefix / "lib"
    if lib.samefile(baseline):
        raise ValueError("原版和 Rust 版需要分别构建")
    source = Path(__file__).with_name("gray_probe.c").resolve(strict=True)
    with tempfile.TemporaryDirectory() as directory:
        reference = Path(directory) / "reference"
        candidate = Path(directory) / "candidate"
        build(source, prefix / "include", baseline, reference, True)
        build(source, prefix / "include", lib, candidate, False)
        failures = 0
        for scalar in (False, True):
            expected = observe(reference, baseline, scalar)
            actual = observe(candidate, lib, scalar)
            failures += compare(expected, actual, "标量" if scalar else "自动")
    return int(failures != 0)


if __name__ == "__main__":
    sys.exit(main())
