"""Linux 上只编译并链接一次。用同一个 ELF 客户端分别加载原版库和 Rust 库。"""
import argparse
import difflib
import os
from pathlib import Path
import re
import subprocess
import tempfile


def execute(client, sample, lib):
    env = dict(os.environ, LD_LIBRARY_PATH=str(lib), LD_BIND_NOW="1", LC_ALL="C")
    # 测试程序由本脚本从仓库中的 C 源文件编译，不接受外部可执行文件。
    deps = subprocess.check_output(["ldd", client], env=env, text=True, timeout=20)
    resolved = [Path(path) for path in re.findall(
        r"^\s*lib(?:av|sw)\S+ => (\S+)", deps, flags=re.MULTILINE)]
    if not resolved or any(not path.resolve().is_relative_to(lib) for path in resolved):
        raise RuntimeError(f"引用了指定目录以外的 FFmpeg 库 {resolved}")
    result = subprocess.run([client, sample], env=env, cwd=client.parent, capture_output=True,
                            timeout=90)
    if result.returncode:
        raise RuntimeError(f"{lib.name} 返回 {result.returncode} {result.stderr[-350:]!r}")
    # FFmpeg 的默认日志前缀含 ASLR 地址，只去掉此前缀中的地址。
    log = re.sub(rb" @ 0x[0-9a-fA-F]+\] ", b" @ <address>] ", result.stderr)
    return result.stdout, log


def compare(args):
    ref = args.reference.resolve(strict=True)
    candidate = args.lib.resolve(strict=True)
    if (ref / "lib/libavutil.so").samefile(candidate / "libavutil.so"):
        raise ValueError("对照目录必须是两个独立构建")
    sample = Path("tests/fixtures/av.mp4").resolve(strict=True)
    passed, failed = 0, []
    exported = set(Path("rust/exports.txt").read_text().splitlines())
    referenced = set()
    # 编码测试依赖本项目的 H.264 编码器。硬件拒绝测试包含原版禁止传入的无效句柄。
    # 两项由 check_abi.sh 单独执行，其余全部双跑。
    sources = [p for p in sorted(Path("tests").glob("abi_*.c"))
               if p.stem not in ("abi_encode", "abi_hwframe")]
    private = Path("tests/private_device.c")
    if args.ffmpeg_source:
        sources.append(private)
    if args.cuda:
        sources.append(Path("tests/cuda_prelinked.c"))
    with tempfile.TemporaryDirectory() as tmp:
        for source in sources:
            client = Path(tmp) / source.stem
            try:
                include = [f"-I{ref}/include"]
                if source == private:
                    # 私有设备结构由配置决定，必须与原版共享库来自同一次构建。
                    include = [f"-I{args.ffmpeg_build}", f"-I{args.ffmpeg_source}"]
                subprocess.run(["cc", "-std=c11", "-O1", "-pthread", *include,
                                source, f"-L{ref}/lib", f"-Wl,-rpath-link,{ref}/lib",
                                "-lavdevice", "-lavfilter", "-lavformat", "-lavcodec",
                                "-lswscale", "-lswresample", "-lavutil", "-lm", "-o", client],
                               timeout=60, check=True)
                baseline = execute(client, sample, ref / "lib")
                actual = execute(client, sample, candidate)
                for channel, a, b in zip(("stdout", "stderr"), baseline, actual):
                    if a != b:
                        diff = difflib.diff_bytes(difflib.unified_diff, a.splitlines(True),
                                                  b.splitlines(True), n=1)
                        raise RuntimeError(f"{channel} 差异 {b''.join(diff)[:550]!r}")
                # 这里统计静态引用，既不推断分支是否执行，也不等同于行为覆盖率。
                names = subprocess.check_output(["nm", "-D", client], timeout=10, text=True)
                referenced.update(line.split()[-1].split("@")[0] for line in names.splitlines()
                                  if line.strip() and line.split()[-1].split("@")[0] in exported)
                passed += 1
                print("PASS", source.stem, flush=True)
            except (subprocess.SubprocessError, RuntimeError) as error:
                failed.append(source.stem)
                print("FAIL", source.stem, error, flush=True)
    print(f"预链接双跑通过 {passed}/{len(sources)}")
    print(f"通过的客户端直接引用 {len(referenced)}/{len(exported)} 个不同符号（包括数据对象）")
    if args.unreferenced:
        args.unreferenced.write_text("".join(f"{n}\n" for n in sorted(exported - referenced)))
    if failed or not passed:
        raise SystemExit(f"待核查项目 {failed}")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--reference", type=Path, required=True, help="原版安装前缀")
    parser.add_argument("--lib", type=Path, required=True, help="本项目的 Linux 共享库目录")
    parser.add_argument("--unreferenced", type=Path, help="保存这些客户端没有直接引用的符号名")
    parser.add_argument("--ffmpeg-source", type=Path, help="可选，增加原版私有设备注册测试")
    parser.add_argument("--ffmpeg-build", type=Path, help="对应的原版配置目录，含 config.h")
    parser.add_argument("--cuda", action="store_true", help="增加真实 CUDA 设备和帧池测试，缺少设备视为失败")
    options = parser.parse_args()
    if bool(options.ffmpeg_source) != bool(options.ffmpeg_build):
        parser.error("私有设备测试需同时给出原版源码及配置目录")
    compare(options)
