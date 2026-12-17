"""用 rust-anything 对照 -fs 的逐字节输出，并用原版 ffprobe 核对截断后的 MP4 包。"""
import argparse
import json
from pathlib import Path
import shutil
import subprocess
import tempfile


def run(*args):
    return subprocess.run(args, check=True, stdout=subprocess.PIPE, timeout=120).stdout


def cases():
    for n in (0, 1, 301, 302, 5000, 16203, 32768, 999999):
        yield f"adts-{n}", f"-i in.mp4 -vn -c:a copy -fs {n} -f adts out.aac"
    sine = "-f lavfi -i sine=sample_rate=48000:duration=6"
    for n in (0, 1, 2048, 2049, 6144, 262144, 262145):
        yield f"pcm-{n}", f"{sine} -fs {n} -f s16le out.pcm"
    for n in (0, 78, 79, 2126, 2127, 262145):
        yield f"wav-{n}", f"{sine} -fs {n} out.wav"
    for n in (1, 12, 13, 262145):
        yield f"raw-{n}", f"-f rawvideo -s 4x2 -i in.yuv -c:v copy -fs {n} -f rawvideo out.yuv"


def replay(root, native, candidate):
    shutil.copyfile("tests/fixtures/av.mp4", root / "in.mp4")
    (root / "in.yuv").write_bytes(bytes(range(256)) * 2100)
    inputs = root / "cases.jsonl"
    items = list(cases())
    inputs.write_text("".join(
        json.dumps({"name": name, "args": ["-v", "error", *args.split()]}) + "\n"
        for name, args in items
    ))
    command = ["rust-anything", "app"]
    print(run(*command, "record", root, "--name", "ffmpeg", "--inputs", inputs,
              "--fresh", "in.mp4", "--fresh", "in.yuv", "--no-traps", "--", native).decode())
    records = list((root / "rust/app-cases").glob("*.toml"))
    assert len(records) == len(items)
    assert all("status.code = 0" in r.read_text().splitlines() for r in records)
    print(run(*command, "replay", root).decode())
    print(run(*command, "replay", root, "--build", candidate).decode())


def packets(probe, path):
    return json.loads(run(
        probe, "-v", "error", "-show_data_hash", "sha256",
        "-show_entries", "stream=codec_name,nb_frames:stream_disposition:packet_side_data:"
        "packet=stream_index,pts,dts,duration,size,data_hash",
        "-of", "json", path
    ))


def compare_mp4(root, native, candidate):
    source = root / "long.mp4"
    run(native, "-v", "error", "-stream_loop", "16", "-i", root / "in.mp4", "-c", "copy", source)
    count = 0
    # 原版 MP4 文件头的 48 字节单独刷新，紧接着每写满 256 KiB 再刷新一次。
    for flags in (["-an"], [], ["-movflags", "+faststart"]):
        for n in (0, 48, 49, 262144, 262192, 262193, 524337, 777777):
            results = []
            for binary, name in ((native, "native"), (candidate, "rust")):
                out = root / (name + ".mp4")
                run(binary, "-v", "error", "-y", "-i", source, "-c", "copy", *flags, "-fs", str(n), out)
                if "-movflags" in flags:
                    data = out.read_bytes()
                    assert data.index(b"moov") < data.index(b"mdat")
                results.append(packets(native.with_name("ffprobe"), out))
            assert results[0] == results[1], (flags, n)
            assert bool(results[0]["streams"]) == (n > 48)
            count += 1
    print(f"MP4 轨道和逐包时间戳、时长、大小、SHA-256 一致，共 {count} 组")


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("--reference", type=Path, default=Path("target/native/dist/bin/ffmpeg"))
    parser.add_argument("--candidate", type=Path, default=Path("target/release/ffmpeg"))
    args = parser.parse_args()
    root = Path(tempfile.mkdtemp(prefix="file-size.", dir="target")).resolve()
    print(root, flush=True)
    native, candidate = args.reference.resolve(), args.candidate.resolve()
    replay(root, native, candidate)
    compare_mp4(root, native, candidate)


if __name__ == "__main__":
    main()
