"""独立报告已知的生产替换差异。加 --strict 时，任何差异都使进程失败。"""
import argparse
import os
from pathlib import Path
import subprocess
import sys
import tempfile


def observe(exe, lib, sample):
    env = dict(os.environ, LD_LIBRARY_PATH=str(lib), DYLD_LIBRARY_PATH=str(lib))
    data = subprocess.run([exe, sample], env=env, stdout=subprocess.PIPE, check=True, timeout=120)
    results = {}
    for line in data.stdout.decode().splitlines():
        name, key, *items = line.split()
        assert (name, key) not in results and items
        results[name, key] = tuple(map(int, items))
    assert len(results) == 388
    return results


def check(ref, lib):
    sample = Path("tests/fixtures/av.mp4").resolve(strict=True)
    src = Path("tests/replacement_probe.c").resolve(strict=True)
    baseline = ref / "lib"
    with tempfile.TemporaryDirectory() as directory:
        path = Path(directory)
        original = path / "probe"
        candidate = original
        cc = ["cc", "-O1", "-std=c11", f"-I{ref}/include", src]
        ld = [] if sys.platform == "darwin" else [f"-Wl,-rpath-link,{baseline}"]
        subprocess.run([*cc, *ld, f"-L{baseline}", "-lavfilter", "-lavformat", "-lavcodec",
                        "-lavutil", "-o", original], check=True)
        if sys.platform == "darwin":
            candidate = path / "candidate"
            subprocess.run([*cc, f"-L{lib}", f"-Wl,-rpath,{lib}", "-lffmpeg_rs",
                            "-o", candidate], check=True)
        elif (lib / "libavutil.so").samefile(baseline / "libavutil.so"):
            raise ValueError("请提供两份独立构建")
        expected = observe(original, baseline, sample)
        actual = observe(candidate, lib, sample)
    assert expected.keys() == actual.keys()
    gray = []
    for (name, key), values in expected.items():
        result = actual[name, key]
        assert len(values) == len(result)
        if name == "wav/aac":
            print(f"WAV/AAC {key} 原版 {values[0]}，Rust {result[0]}")
        else:
            error = [abs(a - b) for a, b in zip(values, result)]
            if name == "gray":
                gray.append(max(error))
            else:
                print(f"84 点定点逆 MDCT 幅度 {key}，差异 {sum(e != 0 for e in error)}/"
                      f"{len(error)}，最大绝对误差 {max(error)}")
    print(f"灰度转换差异 {sum(bool(e) for e in gray)}/{len(gray)}，最大绝对误差 {max(gray)}")
    return expected == actual


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--reference", type=Path, required=True)
    parser.add_argument("--lib", type=Path, required=True)
    parser.add_argument("--strict", action="store_true")
    opts = parser.parse_args()
    matched = check(opts.reference.resolve(strict=True), opts.lib.resolve(strict=True))
    if not matched:
        print("仍有实际行为差异，完整替换验收未通过。")
        if opts.strict:
            sys.exit(1)
