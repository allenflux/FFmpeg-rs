#!/usr/bin/env python3
"""生成 CEA-608、PGS 和各类文本字幕，用 rust-anything 逐字节对照原版 FFmpeg。"""
import argparse
import json
import random
from pathlib import Path
import subprocess
import tempfile


def pair(a, b):
    def odd(byte):
        return byte | (0x80 if byte.bit_count() % 2 == 0 else 0)

    return f"{odd(a):02x}{odd(b):02x}"


def text(s):
    encoded = s.encode("ascii")
    if len(encoded) % 2:
        encoded += b"\0"
    return [pair(a, b) for a, b in zip(encoded[::2], encoded[1::2])]


def code(hi, lo):
    return [pair(hi, lo)] * 2


def fixture(root, label, packets, encoding="utf-8"):
    src = root / (label + ".scc")
    rows = ["Scenarist_SCC V1.0"]
    for frames, words in packets:
        rows.append(f"00:00:{frames//30:02d};{frames%30:02d}\t" + " ".join(words))
    src.write_text("\r\n\r\n".join(rows) + "\r\n", encoding=encoding)
    return str(src)


def cases(root):
    load = code(0x14, 0x20)
    clear = code(0x14, 0x2c)
    show = code(0x14, 0x2f)
    enter = code(0x14, 0x2d)
    row1, row2 = code(0x11, 0x40), code(0x11, 0x76)
    pop = [
        (0, load + row1 + text("Subtitles") + row2 + text("line 2") + show),
        (31, load + row1 + text("Next") + show),
        (110, clear),
    ]
    src = fixture(root, "dual", pop)
    yield "pop-ass", ["-i", src], "ass"
    yield "pop-srt", ["-i", src], "srt"
    yield "seek-in", ["-ss", "0.25", "-i", src], "ass"
    yield "seek-out", ["-i", src, "-ss", "0.25"], "ass"
    yield "duration", ["-i", src, "-t", "0.5"], "srt"
    yield "rcwt", ["-i", src, "-map", "0", "-c", "copy"], "rcwt"
    yield "copy", ["-i", src, "-c:s", "copy", "-map", "0:s:0"], "scc"
    utf = fixture(root, "unicode", pop, "utf-16")
    yield "utf16", ["-f", "scc", "-i", utf], "ass"
    styled = fixture(root, "styles", [
        (30, load + row1 + text("First") + code(0x11, 0x23) + text("Green") +
         code(0x14, 0x28) + text("Flash") + show),
        (45, clear),
    ])
    yield "styled-ass", ["-i", styled], "ass"
    yield "styled-srt", ["-i", styled], "srt"
    special = fixture(root, "special", [
        (5, load + row2 + text("ABC") + code(0x11, 0x39) + text("DE") +
         code(0x12, 0x22) + text("F") + code(0x13, 0x2B) + text("N") + show),
        (75, clear),
    ])
    yield "special", ["-i", special], "ass"
    roll = fixture(root, "roll", [
        (0, code(0x14, 0x26) + row2 + text("AA")),
        (5, text("BB")),
        (29, enter + text("CC")),
        (62, enter + text("DD")),
        (93, clear),
    ])
    yield "roll", ["-i", roll], "ass"
    yield "roll-rt", ["-real_time", "1", "-real_time_latency_msec", "230", "-i", roll], "ass"
    yield "roll-drain", ["-real_time", "1", "-i", roll], "srt"
    ts = r"if(eq(N\,1)\,NOPTS\,TS)"
    yield "missing-ts", ["-bsf:s", f"setts=ts={ts}", "-i", roll], "ass"
    other = fixture(root, "channel", [
        (0, code(0x1c, 0x20) + code(0x19, 0x40) + text("Second") + code(0x1c, 0x2f)),
        (33, code(0x1c, 0x2c)),
    ])
    yield "channel", ["-data_field", "first", "-data_channel", "2", "-i", other], "ass"
    damaged = fixture(root, "recover", [
        (0, row1 + text("Before")),
        (30, ["0000"] * 45),
        (60, ["8080"] * 15 + text("After")),
        (90, clear),
    ])
    yield "recover", ["-i", damaged], "srt"


def documents(root):
    """字幕均自行构造，不依赖原版的参考输出、目录或样本文件。"""
    def source(name, content, charset="utf8"):
        path = root / name
        path.write_text(content, encoding=charset)
        return str(path)

    srt = source("styled.srt", "1\r\n00:00:01,010 --> 00:00:02,045\r\n"
                 '<b>字幕 <i>Test</i></b>\r\n<font color="blue">Color</font>\r\n\r\n'
                 "2\r\n00:00:03,001 --> 00:00:05,030\r\nMiddle & end\r\n")
    for fmt in ("ass", "webvtt", "ttml"):
        yield f"subrip-{fmt}", ["-i", srt], fmt
    yield "subrip-copy", ["-itsoffset", "2.5", "-i", srt, "-c:s", "copy"], "srt"
    yield "subrip-plain", ["-i", srt, "-c:s", "text"], "srt"
    vtt = source("cues.vtt", "WEBVTT\n\nchapter\n00:02.080 --> 00:04.120 align:start\n"
                 "<v Actor>Line &amp; <i>more</i>\n\n00:04.200 --> 00:05.000\nLast\n")
    yield "vtt", ["-i", vtt], "ass"
    micro = source("frames.sub", "{0}{}25.000 FPS\n{25}{50}{y:i}First|Next\n{60}{75}More\n")
    yield "microdvd", ["-i", micro], "ass"
    yield "microdvd-copy", ["-i", micro, "-c:s", "copy"], "microdvd"
    lyrics = source("lyrics.lrc", "[ti:Birds]\n[ar:Singer]\n\n[00:01.345][00:04.678]词\n[00:02.506]Next\n")
    for precision in ("2", "3"):
        yield f"lyrics-{precision}", ["-i", lyrics, "-precision", precision], "lrc"
    aqt = source("title.aqt", "-->> 00000025\nPříliš žluťoučký\n\n-->> 00000050\n\n", "cp1250")
    yield "aqtitle", ["-sub_charenc", "windows-1250", "-i", aqt], "ass"
    mpsub = source("relative.sub", "FORMAT=TIME\n\n1 2\nOne\nMore\n\n1 1.5\nTwo\n\n")
    yield "mpsub", ["-i", mpsub], "ass"
    mpl = source("relative.mpl2", "[12][42] /Hello|_World\n[50][65] Last\n")
    yield "mpl", ["-f", "mpl2", "-i", mpl], "ass"
    pjs = source("example.pjs", '10, 20, "Hello|there"\n50, 65, "Last"\n')
    yield "pjs", ["-i", pjs], "ass"
    stl = source("example.stl", "00:00:01:20,00:00:03:00 , First|Second\n")
    yield "stl", ["-f", "stl", "-i", stl], "ass"
    jaco = source("example.jss", "#TIMERES 100\n\n0:00:01.00 0:00:03.00 VM First\\nnext\n")
    yield "jacosub", ["-f", "jacosub", "-i", jaco], "ass"
    pg = root / "graphics.sup"
    pg.write_bytes(b"".join(b"PG" + t.to_bytes(4, "big") + bytes(4) + b"\x80\x00\x00"
                            for t in (90000, 180000, 270000)))
    yield "pgs", ["-copyts", "-f", "sup", "-i", str(pg), "-c:s", "copy"], "sup"


def rejection_checks(root, candidate):
    src = root / "dual.scc"
    target = root / "unmodified.ass"
    sentinel = b"prior content"
    target.write_bytes(sentinel)
    bad = [
        ["-data_channel", "3"], ["-real_time_latency_msec", "501"],
        ["-bsf:s", "setts=pts=missing"], ["-format_whitelist", "webvtt"],
        ["-protocol_whitelist", "pipe"], ["-max_alloc", "512"],
    ]
    for options in bad:
        run = subprocess.run([candidate, "-v", "error", "-y", *options, "-i", src, target],
                             capture_output=True, timeout=10)
        if run.returncode <= 0 or run.returncode == 101 or target.read_bytes() != sentinel:
            raise RuntimeError(f"拒绝路径或文件回滚失败 {options}")
    malformed = root / "malformed.rt"
    malformed.write_text('<window duration="8" <time begin="1">broken</window>')
    result = subprocess.run([candidate, "-y", "-i", malformed, target], capture_output=True, timeout=10)
    if result.returncode <= 0 or result.returncode == 101 or target.read_bytes() != sentinel:
        raise RuntimeError("损坏 RealText 标签处理失败")
    damaged = root / "broken.sup"
    damaged.write_bytes((root / "graphics.sup").read_bytes()[:-1])
    result = subprocess.run([candidate, "-y", "-i", damaged, "-c:s", "copy", "-f", "sup", target],
                            capture_output=True, timeout=10)
    if result.returncode <= 0 or result.returncode == 101 or target.read_bytes() != sentinel:
        raise RuntimeError("损坏 PGS 输出破坏已有文件")


def generated_checks(root, reference, candidate):
    """固定随机种子，组合控制码、光标移动与普通字符，并逐字节核对两种显示模式。"""
    rng = random.Random(608)
    for i in range(90):
        packets = []
        for j in range(32):
            words = []
            for _ in range(rng.randint(1, 5)):
                choice = rng.randrange(11)
                if choice <= 3:
                    words.extend(text("".join(chr(rng.randint(32, 126)) for _ in range(rng.randint(1, 5)))))
                elif choice < 6:
                    words.extend(code(0x14, rng.choice([32, 33, 36, 37, 38, 39, 40, 41, 44, 45, 46, 47])))
                elif choice == 6:
                    words.extend(code(rng.randrange(16, 24), rng.randrange(64, 128)))
                elif choice == 7:
                    words.extend(code(0x11, rng.randrange(32, 64)))
                elif choice == 8:
                    words.extend(code(0x10, rng.randrange(32, 48)))
                elif choice == 9:
                    words.extend(code(0x17, rng.choice([33, 34, 35, 45, 46, 47])))
                else:
                    words.append(pair(0, 0))
            packets.append((j * 11, words))
        src = fixture(root, f"mixed-{i}", packets)
        fmt = "srt" if i % 3 == 2 else "ass"
        opts = ["-bitexact", "-v", "error", "-real_time", str(i % 2), "-i", src, "-bitexact", "-f", fmt, "-"]
        expected, actual = (subprocess.run([build, *opts], capture_output=True, timeout=10, check=True)
                            for build in (reference, candidate))
        if (actual.stdout, actual.stderr) != (expected.stdout, expected.stderr):
            raise RuntimeError(f"字幕对照不一致 {src}")
    print("90/90 组组合字幕测试通过")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--reference", type=Path, default=Path("target/native/dist/bin/ffmpeg"))
    parser.add_argument("--candidate", type=Path, default=Path("target/release/ffmpeg"))
    args = parser.parse_args()
    if args.candidate.samefile(args.reference):
        parser.error("参考程序和候选程序必须独立")
    root = Path(tempfile.mkdtemp(dir="target", prefix="scc.")).resolve()
    print(root, flush=True)
    entries = [{"name": name, "args": ["-nostdin", "-v", "error", "-bitexact", *opts,
                                      "-bitexact", "-f", fmt, "-"]} for name, opts, fmt in [*cases(root), *documents(root)]]
    inputs = root / "inputs.jsonl"
    inputs.write_text("".join(json.dumps(item) + "\n" for item in entries))
    app = ["rust-anything", "app"]
    subprocess.run([*app, "record", root, "--name", "ffmpeg", "--inputs", inputs,
                    "--no-traps", "--", args.reference.resolve()], check=True, timeout=180)
    records = list((root / "rust/app-cases").glob("*.toml"))
    if len(records) != len(entries):
        raise RuntimeError("原版录制条数不完整")
    for record in records:
        content = record.with_suffix(".stdout").read_bytes()
        if "status.code = 0\n" not in record.read_text() or not any(
                marker in content for marker in (b"\nDialogue: ", b" --> ", b"\t94", b"\xcc\xcc\xed", b"PG", b"[00:", b"{25}{50}", b"<span region=")):
            raise RuntimeError(f"原版录制缺少字幕事件 {record}")
    for build in (args.reference, args.candidate):
        subprocess.run([*app, "replay", root, "--build", build.resolve()],
                       check=True, timeout=180)

    rejection_checks(root, args.candidate)
    generated_checks(root, args.reference, args.candidate)


if __name__ == "__main__":
    main()
