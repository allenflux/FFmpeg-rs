"""在隔离副本运行上游 FATE。原生辅助程序和 Rust CLI 的结果分开统计。"""
import argparse
from collections import Counter
import hashlib
import json
import os
from pathlib import Path
import shutil
import subprocess
import sys
import tempfile


# 清单包含所有已核查为只依赖公开接口的客户端，含尚未通过的程序。
# 不把依赖内部 ff_* 实现的原生单测对象和库混入 Rust 验收。
CLIENTS = {
    "libavcodec/tests": ["avpacket", "codec_desc"],
    "libavfilter/tests": ["amix"],
    "libavformat/tests": ["codecstring", "seek"],
    "libavutil/tests": """
        adler32 aes aes_ctr ambient_viewing_environment avstring base64 blowfish buffer
        camellia cast5 channel_layout color_utils cpu_init crc csp detection_bbox dovi_meta
        downmix_info encryption_info eval fifo film_grain_params frame hash
        hdr_dynamic_metadata hdr_dynamic_vivid_metadata iamf lfg mastering_display_metadata
        mathematics md5 murmur3 opt pixdesc rc4 ripemd samplefmt sha sha512 side_data spherical
        stereo3d tdrdi tea timecode timestamp twofish utf8 uuid video_enc_params video_hint
        xtea
    """.split(),
    "libswresample/tests": ["rematrix", "swresample", "swresample_resample_realloc"],
    "libswscale/tests": ["floatimg_cmp", "unscaled_threaded"],
    "tools": ["enc_recon_frame_test", "scale_slice_test", "venc_data_dump"],
}


def client_pattern():
    names = [f"{folder}/{name}" for folder, programs in CLIENTS.items() for name in programs]
    return "|".join(f'"$PWD"/{name}' for name in names)


def environment():
    env = dict(os.environ, LC_ALL="C", FFMPEG_RS_NETWORK="0")
    for k in ("MAKEFLAGS", "MFLAGS", "GNUMAKEFLAGS", "MAKEFILES", "IGNORE_TESTS",
              "MAKEOVERRIDES", "FATE_SUFFIX", "TARGET_SAMPLES", "TARGET_EXEC", "SAMPLES"):
        env.pop(k, None)
    return env


def inventory(build, samples):
    # fate-list 另含硬件目标，直接读取 make 的非硬件依赖集合，避免把它们计入默认测试。
    flags = ["make", "-s", "-f", "Makefile", "-f", "-", f"SAMPLES={samples or ''}",
             "fate-list", "fate-ffrs-list"]
    extra = """fate-ffrs-list:
	@printf '%s\\n' $(sort $(addprefix hw:,$(FATE_HW-yes)))
"""
    rows = subprocess.check_output(flags, cwd=build, input=extra, env=environment(),
                                   text=True).splitlines()
    result = {name for name in rows if name.startswith("fate-")}
    result.difference_update(name[3:] for name in rows if name.startswith("hw:"))
    if not result:
        raise RuntimeError("FATE 目标列表为空")
    return result


def prepare(build, out, candidate, library):
    work = out / "build"
    # 仅复制独立构建目录，源码链接和原版参考值保持只读。不能复用任何旧 .rep 或媒体输出。
    def ignore(path, files):
        return {"data", "vsynth1"} if Path(path) == build / "tests" else set()
    shutil.copytree(build, work, symlinks=True, ignore=ignore)
    for directory in ("tests", "tests/data", "tests/vsynth1"):
        if (work / directory).is_symlink():
            raise RuntimeError("需要独立的测试目录")
    (work / "calls").mkdir()
    # 对 make 或辅助脚本直接引用的 CLI 也替换为 Rust 版本。其他目标只记为原生测试。
    if candidate:
        for name in ("ffmpeg", "ffprobe"):
            binary = work / name
            binary.unlink(missing_ok=True)
            shutil.copy2(candidate / name, binary)
    if library:
        # 只链接公开 API 客户端自己的目标文件，不带入原版媒体库。并行运行的每个
        # 测试均有独立的可执行文件，链接失败也不能回退到原版可执行文件。
        (work / "candidate").mkdir()
        shutil.copy2(candidate / library, work / "candidate" / library)
    (work / "dispatch.sh").write_text(r'''#!/bin/sh
set -eu
id=$1
shift
case "$id" in
    fate-*)
        case "$1" in
            "$PWD"/ffmpeg|"$PWD"/ffprobe) echo cli >> "calls/$id" ;;
            "$PWD"/tests/api/api-*-test|@CLIENTS@)
                if test "$FFRS_FATE_API" = yes; then
                    echo api >> "calls/$id"
                    obj="$1.o"
                    # 三个工具共用上游的解码客户端，解码本身仍通过 Rust 公开 API。
                    extra=
                    case "$1" in
                        "$PWD"/tools/scale_slice_test|"$PWD"/tools/venc_data_dump|"$PWD"/tools/enc_recon_frame_test)
                            extra="$PWD/tools/decode_simple.o" ;;
                    esac
                    shift
                    dir=$(mktemp -d "$PWD/candidate/client.XXXXXXXX")
                    test -f "$obj"
                    timeout 60 cc "$obj" ${extra:+"$extra"} -L"$PWD/candidate" -Wl,-rpath,"$PWD/candidate" \
                        -lffmpeg_rs -pthread -lm -o "$dir/test" || exit 1
                    export LD_LIBRARY_PATH="$PWD/candidate" DYLD_LIBRARY_PATH="$PWD/candidate"
                    set -- "$dir/test" "$@"
                else
                    echo native >> "calls/$id"
                fi
                ;;
            *) echo native >> "calls/$id" ;;
        esac
        ;;
esac
exec timeout 120 "$@"
'''.replace("@CLIENTS@", client_pattern()))
    return work


def report(cases):
    return "target\tsource\tprogram\tresult\n" + "".join(
        "\t".join((name, *cases[name])) + "\n" for name in sorted(cases))


def classify(events):
    if events == {"cli", "api"}:
        return "cli_api"
    if events in ({"cli"}, {"api"}):
        return next(iter(events))
    return "mixed" if events.intersection({"cli", "api"}) else "native"


def passed(code, cases, candidate):
    # 原生辅助程序通过不能证明 Rust 库通过，候选验收严格保留这些缺口。
    return code == 0 and bool(cases) and all(
        r == "pass" and (not candidate or k in ("cli", "api", "cli_api"))
        for _, k, r in cases.values())


def binaries(directory):
    return {n: hashlib.sha256((directory / n).read_bytes()).hexdigest()
            for n in ("ffmpeg", "ffprobe")}


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--build", type=Path, required=True, help="已编译的原版独立构建目录")
    parser.add_argument("--candidate", type=Path, help="含 Rust ffmpeg 和 ffprobe，省略时跑原版")
    parser.add_argument("--api", action="store_true", help="用候选 Rust 库重链接公开接口客户端和音频测试程序")
    parser.add_argument("--samples", type=Path, help="外部 FATE 样本目录")
    parser.add_argument("--jobs", type=int, default=3, choices=range(1, 17))
    parser.add_argument("--expect-count", type=int, help="校验目标数，避免错误配置缩小验收范围")
    parser.add_argument("tests", nargs="*", help="指定上游目标，默认运行整个非硬件套件")
    args = parser.parse_args()
    build = args.build.resolve(strict=True)
    samples = args.samples.resolve(strict=True) if args.samples else None
    candidate = args.candidate.resolve(strict=True) if args.candidate else None
    library = None
    if args.api:
        library = "libffmpeg_rs.dylib" if sys.platform == "darwin" else "libffmpeg_rs.so"
        if not candidate or not (candidate / library).is_file():
            parser.error(f"--api 需要 --candidate 目录中存在 {library}")
    if not (build / "src/tests/fate-run.sh").is_file() or not (build / "tests/pixfmts.mak").is_file():
        parser.error("请先在独立构建目录运行原版 make fate-list 和 make -j4 fate")
    if not shutil.which("timeout"):
        parser.error("需要 timeout 命令")
    local = inventory(build, None)
    full = inventory(build, samples or "/nonexistent")
    requested = full if samples else local
    if args.tests:
        if set(args.tests) - requested:
            parser.error("包含不在清单内的目标")
        requested = set(args.tests)
    if args.expect_count is not None and len(requested) != args.expect_count:
        parser.error(f"目标数量 {len(requested)} 和预期 {args.expect_count} 不符")
    expected = binaries(candidate or build)
    if library:
        expected[library] = hashlib.sha256((candidate / library).read_bytes()).hexdigest()
    Path("target").mkdir(exist_ok=True)
    out = Path(tempfile.mkdtemp(prefix="fate.", dir="target")).resolve()
    if out.is_relative_to(build):
        parser.error("测试工作目录不能位于原版构建目录内")
    print(out, flush=True)
    work = prepare(build, out, candidate, library)
    if any(c.isspace() for c in str(work)):
        parser.error("上游测试工具不支持工作目录名中有空格")
    command = ["make", "-s", "-k", f"-j{args.jobs}", "-o", "ffmpeg", "-o", "ffprobe",
               "-o", "tests/pixfmts.mak", "GEN=no", "REPORT=standard", "IGNORE_TESTS=",
               "TARGET_EXEC=sh ./dispatch.sh $@", f"SAMPLES={samples or ''}", *args.tests]
    if not args.tests:
        command.append("fate")
    env = dict(environment(), FFRS_FATE_API="yes" if library else "no")
    with (out / "make.log").open("wb") as log:
        code = subprocess.call(command, cwd=work, env=env, stdout=log, stderr=subprocess.STDOUT)
    cases = {}
    counts = Counter()
    for name in sorted(requested):
        case = name.removeprefix("fate-")
        rep = work / f"tests/data/fate/{case}.rep"
        calls = work / "calls" / name
        events = set(calls.read_text().splitlines()) if calls.exists() else set()
        ok = False
        if rep.exists():
            fields = rep.read_bytes().split(b":", 2)
            ok = len(fields) == 3 and fields[:2] == [case.encode(), b"0"]
        kind = classify(events)
        result = "pass" if ok else "fail" if rep.exists() else "not_run"
        if result == "not_run":
            kind = "unknown"
        origin = "internal" if name in local else "external"
        counts[f"{origin}.{kind}.{result}"] += 1
        cases[name] = [origin, kind, result]
    hashes = binaries(work)
    if library:
        hashes[library] = hashlib.sha256((work / "candidate" / library).read_bytes()).hexdigest()
    if hashes != expected:
        raise RuntimeError("测试副本中的可执行文件被替换，拒绝记录结果")
    summary = dict(mode="candidate" if candidate else "baseline", binaries=hashes, make_exit=code,
                   internal=len(local), full=len(full), requested=len(requested), counts=dict(counts))
    print(json.dumps(summary, indent=2))
    (out / "results.json").write_text(json.dumps(dict(**summary, cases=cases), indent=2) + "\n")
    (out / "results.tsv").write_text(report(cases))
    if not passed(code, cases, candidate):
        raise SystemExit(1)


if __name__ == "__main__":
    main()
