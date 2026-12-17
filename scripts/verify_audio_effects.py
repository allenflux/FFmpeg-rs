"""用 rust-anything 对照上游 FFmpeg 音频滤镜的逐帧时间戳、布局和校验和。"""
import argparse
import json
from pathlib import Path
import struct
import subprocess
import tempfile
import wave


def cases():
    curves = ("nofade tri qsin esin hsin log ipar qua cub squ cbr par exp iqsin ihsin "
              "dese desi losi sinc isinc quat quatr qsin2 hsin2")
    for curve in curves.split():
        yield f"fade-{curve}", f"afade=t=out:ss=211:ns=8191:c={curve}"
    for curve in ("col","emi","bsi","riaa","cd","50fm","75fm","50kf","75kf"):
        for mode in ("production", "reproduction"):
            yield f"emphasis-{curve}-{mode}", f"aemphasis=0.6:0.8:{mode}:{curve}"
    yield "tremolo", "tremolo"
    yield "tremolo-fast", "tremolo=f=312.5:d=0.8,atrim=end_sample=5701"
    yield "agate", "agate"
    yield "agate-up", "agate=mode=upward:link=maximum:detection=peak:knee=4:ratio=2"
    yield "agate-slow", "agate=attack=5000:threshold=0.35:release=5:range=0"
    for mode in range(11):
        yield f"stereotools-{mode}", (f"stereotools=mode={mode}:mlev=0.3:slev=0.6:sbal=-0.2:"
                                     f"mpan=0.3:balance_in=0.5:balance_out=-0.7:bmode_in={mode % 3}:"
                                     f"bmode_out={mode % 3}:softclip=1:delay={mode - 4}:phase=30")
    yield "echo", "aecho=0.35:0.64:21|53:0.23|0.66"
    yield "delay", "adelay=13S|0S"
    yield "delay-all", "adelay=2300S:all=1"
    yield "delay-mixed", "adelay=2200S|2205S,pan=mono|c0<c0+c1"
    yield "stereo", "extrastereo=m=-0.75:c=1"
    yield "earwax", "earwax"
    yield "crystal", "crystalizer=i=2.5:c=0,crystalizer=-2.5:0"
    yield "shift", "dcshift=-0.125:0.04"
    yield "pan", "pan=stereo|FL<3*FR+FL|FR=FL-FR"
    yield "select", r"aselect=gt(n\,0),asetrate=r=32000"
    yield "pad", "asetnsamples=n=511:p=0,apad=whole_len=12777:packet_size=513"
    yield "tail", "adelay=21S|0S,apad=pad_len=111,pan=mono|c0<c0+c1"


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("--reference", type=Path, required=True)
    parser.add_argument("--candidate", type=Path, default=Path("target/release/ffmpeg"))
    args = parser.parse_args()
    root = Path(tempfile.mkdtemp(dir="target", prefix="audio-effects.")).resolve()
    print(root, flush=True)
    # 使用非整帧长度和不同的左右信号，包含混音溢出及跨帧状态。
    with wave.open(str(root / "stereo.wav"), "wb") as wav:
        wav.setparams((2, 2, 44100, 0, "NONE", ""))
        wav.writeframes(b"".join(
            struct.pack("<hh", (i * 197) % 65536 - 32768, (i * 799) % 54321 - 27000)
            for i in range(10671)
        ))
    inputs = root / "cases.jsonl"
    items = list(cases())
    inputs.write_text("".join(json.dumps({
        "name": name, "args": ["-v", "error", "-i", "stereo.wav", "-bitexact",
                                "-af", spec, "-f", "framecrc", "-"]
    }) + "\n" for name, spec in items))
    run = ["rust-anything", "app"]
    subprocess.run([*run, "record", root, "--name", "audio-effects", "--inputs", inputs,
                    "--fresh", "stereo.wav", "--no-traps", "--", args.reference.resolve()],
                   check=True, timeout=180)
    records = list((root / "rust/app-cases").glob("*.toml"))
    if len(records) != len(items):
        raise RuntimeError("音频对照录制数量不符")
    for record in records:
        data = record.with_suffix(".stdout").read_bytes()
        if b"[..]" in data or b"0x" not in data or "status.code = 0\n" not in record.read_text():
            raise RuntimeError(f"原版执行失败或未输出稳定的帧校验值 {record.name}")
    subprocess.run([*run, "replay", root], check=True, timeout=120)
    subprocess.run([*run, "replay", root, "--build", args.candidate.resolve()],
                   check=True, timeout=120)


if __name__ == "__main__":
    main()
