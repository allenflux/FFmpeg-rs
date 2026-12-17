"""用 rust-anything 对照原版和 Rust 的裸流拆包、显示顺序、裁剪和高位深输出。"""
import argparse
import json
from pathlib import Path
import shutil
import subprocess
import tempfile


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("--reference", type=Path, required=True)
    parser.add_argument("--candidate", type=Path, default=Path("target/release/ffmpeg"))
    parser.add_argument("--samples", type=Path, default=Path("target/fate/samples"))
    args = parser.parse_args()
    root = Path(tempfile.mkdtemp(dir="target", prefix="annexb.")).resolve()
    clips = root / "clips"
    clips.mkdir()
    print(root, flush=True)

    # 原版只用于生成测试夹具和录制基准。待测实现自行识别、拆包和解码。
    subprocess.run([args.reference.resolve(), "-v", "error", "-i", "tests/fixtures/av.mp4",
                    "-an", "-c:v", "copy", "-bsf:v", "h264_mp4toannexb", clips / "av.h264"],
                   check=True, timeout=30)
    items = {
        "h264-vui": ["-i", "clips/av.h264"],
        "h264-rate": ["-f", "h264", "-r", "19", "-i", "clips/av.h264"],
        "h264-cut": ["-i", "clips/av.h264", "-ss", "0.5", "-t", "1.0"],
        "h264-filter": ["-i", "clips/av.h264", "-vf", "hflip", "-frames:v", "4"],
    }
    for name, codec, clip, fmt in (
            ("h264-aud", "h264", "AUD_MW_E.264", "yuv420p"),
            ("h264-mbaff", "h264", "CAMA1_Sony_C.jsv", "yuv420p"),
            ("h264-paff", "h264", "CAPA1_TOSHIBA_B.264", "yuv420p"),
            ("h264-crop", "h264", "CVFC1_Sony_C.jsv", "yuv420p"),
            ("hevc-8", "hevc", "CIP_C_Panasonic_2.bit", "yuv420p"),
            ("hevc-10", "hevc", "DBLK_A_MAIN10_VIXS_3.bit", "yuv420p10le"),
            ("hevc-422", "hevc", "IPCM_A_RExt_NEC.bit", "yuv422p10le"),
            ("hevc-444", "hevc", "IPCM_B_RExt_NEC.bit", "yuv444p12le")):
        shutil.copy(args.samples / f"{codec}-conformance" / clip, clips)
        items[name] = ["-i", f"clips/{clip}", "-pix_fmt", fmt]

    inputs = root / "cases.jsonl"
    inputs.write_text("".join(json.dumps({
        "name": name, "args": ["-v", "error", *cmd, "-bitexact", "-f", "framecrc", "-"]
    }) + "\n" for name, cmd in items.items()))
    run = ["rust-anything", "app"]
    subprocess.run([*run, "record", root, "--name", "annexb", "--inputs", inputs,
                    "--fresh", "clips", "--no-traps", "--", args.reference.resolve()],
                   check=True, timeout=120)
    records = list((root / "rust/app-cases").glob("*.toml"))
    if len(records) != len(items):
        raise RuntimeError("录制数量不符")
    for record in records:
        data = record.with_suffix(".stdout").read_bytes()
        if b"[..]" in data or b"0x" not in data or "status.code = 0\n" not in record.read_text():
            raise RuntimeError(f"校验值为空、不稳定或原版执行失败 {record.name}")
    subprocess.run([*run, "replay", root], check=True, timeout=120)
    subprocess.run([*run, "replay", root, "--build", args.candidate.resolve()],
                   check=True, timeout=120)


if __name__ == "__main__":
    main()
