#!/usr/bin/env python3
"""逐字节对照单图像素，录制原版帧校验并测试损坏输入和访问限制。"""
import argparse
import json
from pathlib import Path
import struct
import subprocess
import tempfile


def cases(samples):
    paths = [
        'dds/fate_dxt1.dds', 'dds/fate_dxt5-normalmap.dds', 'dds/fate_rgtc2s.dds',
        'dds/fate_pal-ati.dds', 'dds/fate_pal.dds', 'dds/fate_dxt5-ycocg-scaled.dds',
        'exr/rgb_tile_half_raw_12x8.exr', 'exr/rgb_b44a_half_negative_4x4.exr',
        'exr/rgb_scanline_zip1_half_float_zero_offsets.exr', 'exr/rgba_slice_raw.exr',
        'psd/lena-256c.psd', 'psd/lena-rgb_rle_127x127_16b.psd', 'psd/lena-ya8.psd',
        'sgi/libav_rgb48_rle.sgi', 'sgi/libav_rgba.sgi',
        'sunraster/lena-8bit-rle.sun', 'sunraster/lena-1bit-raw.sun',
        'targa-conformance/CTC24.TGA', 'targa-conformance/UCM8.TGA',
        'bmp/testcompress4.bmp', 'bmp/test16bf565.bmp', 'bmp/test24.bmp', 'bmp/testcompress8.bmp',
    ]
    for name in paths:
        yield Path(name).stem, ['-i', str(samples / name)]
    yield 'layer', ['-layer', 'VRaySamplerInfo', '-i',
                    str(samples / 'exr/rgb_tile_pxr24_float_half.exr'), '-vf', 'scale',
                    '-pix_fmt', 'gbrapf32le']
    yield 'half', ['-i', str(samples / 'exr/rgb_scanline_raw_half_float.exr'),
                   '-vf', 'scale', '-pix_fmt', 'gbrpf32le']


def invalid_inputs(args, root):
    def reject(options):
        p = subprocess.run([args.candidate, '-v', 'error', *options, '-f', 'framecrc', '-'],
                           capture_output=True, timeout=10)
        if p.returncode <= 0 or p.returncode == 101 or p.stdout or b'panicked' in p.stderr:
            raise RuntimeError((options, p.returncode, p.stderr[:200]))

    for name, opts in cases(args.samples):
        original = Path(opts[opts.index('-i') + 1])
        dest = root / original.name
        with original.open('rb') as src:
            dest.write_bytes(src.read(22))
        reject(['-i', dest])
        reject(['-format_whitelist', 'mov', '-i', original])
        reject(['-max_alloc', '128', '-i', original])
    # 显示窗口为 50×50，解压数据窗口为 98×98。两者都必须受上层像素预算约束。
    reject(['-max_pixels', '3000', '-i', args.samples / 'exr/rgb_tile_uint32_piz_dw_large.exr'])
    # 声明超长通道表，不应尝试按声明大小分配。
    bomb = root / 'bad-attributes.exr'
    bomb.write_bytes(struct.pack('<II', 20000630, 2) + b'channels\x00chlist\x00' + b'\xff'*4)
    reject(['-i', bomb])
    # RLE4 允许以填充半字节补齐一行，但不得跨行写入。
    bmp = bytearray((args.samples / 'bmp/testcompress4.bmp').read_bytes())
    bmp[struct.unpack_from('<I', bmp, 10)[0]] = 255
    dest = root / 'overlong.bmp'
    dest.write_bytes(bmp)
    reject(['-i', dest])
    reject(['-layer', 'absent', '-i', args.samples / 'exr/rgb_scanline_raw_half_float.exr'])


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--reference", type=Path, default=Path("target/native/dist/bin/ffmpeg"))
    parser.add_argument("--candidate", type=Path, default=Path("target/release/ffmpeg"))
    parser.add_argument("--samples", type=Path, default=Path("target/fate/samples"))
    args = parser.parse_args()
    args.samples = args.samples.resolve()
    if args.candidate.samefile(args.reference):
        parser.error("需要独立参考程序")
    root = Path(tempfile.mkdtemp(dir="target", prefix="images.")).resolve()
    print(root, flush=True)
    invalid_inputs(args, root)
    inputs_to_test = list(cases(args.samples))
    # 两排 BC1 块，各有一个不完整的右边块，底边也需要裁剪。
    partial = bytearray((args.samples / 'dds/fate_dxt1.dds').read_bytes()[:160])
    struct.pack_into('<II', partial, 12, 5, 7)
    path = root / 'partial.dds'
    path.write_bytes(partial)
    inputs_to_test.append(('partial', ['-i', str(path)]))
    for name, opts in inputs_to_test:
        data = [subprocess.check_output([binary, "-v", "error", *opts, "-f", "rawvideo", "-"],
                                        timeout=30) for binary in (args.reference, args.candidate)]
        if not data[0] or data[0] != data[1]:
            raise RuntimeError(f"{name} 原始像素不同，原版 {len(data[0])} 字节，候选 {len(data[1])} 字节")
    entries = [{"name": name, "args": ["-nostdin", "-v", "error", *opts, "-bitexact",
                                     "-f", "framecrc", "-"]} for name, opts in inputs_to_test]
    inputs = root / "inputs.jsonl"
    inputs.write_text("".join(json.dumps(item) + "\n" for item in entries))
    app = ["rust-anything", "app"]
    subprocess.run([*app, "record", root, "--name", "ffmpeg", "--inputs", inputs,
                    "--no-traps", "--", args.reference.resolve()], check=True, timeout=180)
    records = list((root / "rust/app-cases").glob("*.toml"))
    if len(records) != len(entries) or any("status.code = 0\n" not in r.read_text()
            or b"\n0," not in r.with_suffix(".stdout").read_bytes() for r in records):
        raise RuntimeError("原版录制缺少有效帧")
    subprocess.run([*app, "replay", root, "--build", args.candidate.resolve()],
                   check=True, timeout=180)


if __name__ == "__main__":
    main()
