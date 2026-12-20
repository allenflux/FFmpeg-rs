#!/usr/bin/env python3
"""WavPack 回归。原版和 Rust 逐字节对照，随后通过 rust-anything 录制、回放 CLI。"""
import argparse
import json
from pathlib import Path
import re
import subprocess
import tempfile


def cases():
    for path, fmt in [
        ("lossless/8bit-partial.wv","s8"),
        ("lossless/12bit-partial.wv","s16le"),
        ("lossless/16bit-partial.wv","s16le"),
        ("lossless/24bit-partial.wv","s24le"),
        ("lossless/32bit_int-partial.wv","s32le"),
        ("lossless/32bit_float-partial.wv","f32le"),
        ("lossy/4.0_16-bit.wv","s16le"),
        ("lossy/2.0_32-bit_float.wv","f32le"),
        ("num_channels/mono_float-partial.wv","f32le"),
        ("num_channels/eva_2.22_6.1_16bit-partial.wv","s16le"),
        ("num_channels/panslab_sample_7.1_16bit-partial.wv","s16le"),
        ("special/matroska_mode.mka","s16le"),
        ("special/false_stereo.wv","s16le"),
        ("special/zero_lsbs.wv","s16le"),
        ("special/clipping.wv","s16le"),
    ]:
        yield Path(path).stem, "wavpack/"+path, ["-af", "aresample", "-f", fmt]
        if fmt == "f32le":
            yield Path(path).stem+"-s16", "wavpack/"+path, ["-f", "s16le"]
            yield Path(path).stem+"-aresample", "wavpack/"+path, ["-af", "aresample", "-f", "s16le"]
    yield "trim", "wavpack/lossless/16bit-partial.wv", ["-ss", "0.13", "-t", "0.5", "-f", "s16le"]


def malformed(root, candidate, work):
    # 仅取第一个完整块，分别破坏大小、声道分组、样本数和校验值。
    data = (root/"wavpack/lossless/16bit-partial.wv").read_bytes()
    data = data[:8+int.from_bytes(data[4:8], "little")]
    for i, contents in enumerate([data[:17], data[:-1], data[:4]+b"\xff"*4+data[8:],
                                  data[:20]+b"\xff"*4+data[24:],
                                  data[:28]+bytes([data[28]^1])+data[29:],
                                  data[:25]+bytes([data[25]&~8])+data[26:]]):
        src = work/f"bad-{i}.wv"
        dst = work/f"output-{i}.wav"
        src.write_bytes(contents)
        result = subprocess.run([candidate, "-xerror", "-i", src, dst], timeout=5,
                                 stdin=subprocess.DEVNULL, capture_output=True)
        if result.returncode <= 0 or b"panicked" in result.stderr or dst.exists():
            raise RuntimeError(f"损坏输入处理错误 {i} {result.stderr[:180]!r}")


def first_groups(root, reference, candidate, work):
    # 部分官方样片截断了尾块。保留首个完整声道组，不改任何字节，单独验证严格模式。
    count = 0
    for path in sorted((root / "wavpack").rglob("*.wv")):
        data = bytearray()
        with path.open("rb") as src:
            while True:
                header = src.read(32)
                if len(header) != 32 or header[:4] != b"wvpk":
                    raise ValueError(f"无效的 WavPack 块头 {path}")
                flags = int.from_bytes(header[24:28], "little")
                if flags & 0x80000000:  # DSD 不走 PCM 解码路径。
                    break
                length = int.from_bytes(header[4:8], "little") - 24
                if not 0 <= length <= (16 << 20) - len(data) - 32:
                    raise ValueError(f"块大小异常 {path}")
                block = src.read(length)
                if len(block) != length:
                    raise ValueError(f"首个声道组不完整 {path}")
                data.extend(header)
                data.extend(block)
                if flags & 0x1000:
                    break
        if not data:
            continue
        sample = work / "first.wv"
        sample.write_bytes(data)
        for filters in ([], ["-af", "aresample"]):
            argv = ["-xerror", "-v", "error", "-i", sample, *filters, "-f", "s16le", "-"]
            expected, actual = [subprocess.check_output([exe, *argv], timeout=15)
                                for exe in (reference, candidate)]
            if not expected or expected != actual:
                raise RuntimeError(f"{path} 首个声道组转 S16 不一致 {filters}")
        count += 1
    if count < 25:
        raise RuntimeError(f"缺少 WavPack 测试样片，只验证了 {count} 个首块")
    print(f"{count} 组原版与 Rust 的直接和显式重采样输出一致", flush=True)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--samples", type=Path, default=Path("target/fate/samples"))
    parser.add_argument("--reference", type=Path, default=Path("target/native/dist/bin/ffmpeg"))
    parser.add_argument("--candidate", type=Path, default=Path("target/release/ffmpeg"))
    args = parser.parse_args()
    work = Path(tempfile.mkdtemp(dir="target", prefix="wavpack.")).resolve()
    print(work, flush=True)
    malformed(args.samples, args.candidate, work)
    first_groups(args.samples, args.reference, args.candidate, work)
    items = []
    for name, path, opts in cases():
        flags = ["-v", "quiet", "-i", str((args.samples / path).resolve()),
                 *opts]
        expected, actual = [subprocess.check_output([binary, *flags, "-"], timeout=30)
                            for binary in (args.reference, args.candidate)]
        if not expected or expected != actual:
            raise RuntimeError(f"{name} 音频不一致，原版 {len(expected)}，候选 {len(actual)}")
        items.append({"name": name, "args": [*flags, "md5:"]})
    inputs = work / "inputs.jsonl"
    inputs.write_text("".join(json.dumps(v) + "\n" for v in items))
    subprocess.run(["rust-anything", "app", "record", work, "--name", "ffmpeg",
                    "--inputs", inputs, "--no-traps", "--", args.reference.resolve()],
                   check=True, timeout=180)
    records = list((work / "rust/app-cases").glob("*.toml"))
    if len(records) != len(items):
        raise RuntimeError("录制数目不符")
    for record in records:
        if "status.code = 0\n" not in record.read_text() or not re.fullmatch(
                rb"[a-f0-9]{32}\n", record.with_suffix(".stdout").read_bytes()):
            raise RuntimeError(f"录制失败 {record.name}")
    subprocess.run(["rust-anything", "app", "replay", work, "--build", args.candidate.resolve()],
                   check=True, timeout=180)


if __name__ == "__main__":
    main()
