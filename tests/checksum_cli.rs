//! 参考值来自原版固定版本，覆盖管道、裸输入的时间基、滤镜剪切及错误分支。
use std::io::Write;
use std::process::{Command, Output, Stdio};

fn run(args: &str, input: Vec<u8>) -> Output {
    let mut child = Command::new(env!("CARGO_BIN_EXE_ffmpeg"))
        .args(["-v", "error"])
        .args(args.split_ascii_whitespace())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child.stdin.take().unwrap().write_all(&input).unwrap();
    child.wait_with_output().unwrap()
}

fn output(args: &str, input: Vec<u8>) -> String {
    let result = run(args, input);
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
    String::from_utf8(result.stdout).unwrap()
}

#[test]
fn framecrc_rawvideo() {
    let data = output(
        "-f rawvideo -s 4x2 -i pipe:0 -bitexact -f framecrc -",
        (0..24).collect(),
    );
    assert_eq!(
        data,
        "#tb 0: 1/25
#media_type 0: video
#codec_id 0: rawvideo
#dimensions 0: 4x2
#sar 0: 0/1
0,          0,          0,        1,       12, 0x011e0042
0,          1,          1,        1,       12, 0x04c600d2
"
    );
}

#[test]
fn framemd5_trim_keeps_pts() {
    let data = output(
        "-f s16le -ar 8000 -ac 2 -i pipe:0 -af atrim=start_sample=2:end_sample=6 -bitexact -f framemd5 -",
        (0..32).collect(),
    );
    assert_eq!(
        data,
        "#format: frame checksums
#version: 2
#hash: MD5
#tb 0: 1/8000
#media_type 0: audio
#codec_id 0: pcm_s16le
#sample_rate 0: 8000
#channel_layout_name 0: stereo
#stream#, dts,        pts, duration,     size, hash
0,          2,          2,        4,       16, 829891673bbdb4a9a2cf71851465121f
"
    );
}

#[test]
fn fractional_frequency_with_beep() {
    assert_eq!(
        output(
            "-f lavfi -i sine=frequency=330.5:sample_rate=44100:duration=0.8:beep_factor=3 -bitexact -f hash -",
            vec![]
        ),
        "SHA256=13cb5cfebbf746c4f5cce4a612d94560508fa6ef3c88b152fd88724f722df26b\n"
    );
}

#[test]
fn reject_truncated_raw_and_unbounded_sources() {
    for (args, n) in [
        ("-f rawvideo -s 4x2 -i pipe:0 -f hash -", 11),
        ("-f s16le -ac 2 -i pipe:0 -f hash -", 6),
        ("-f lavfi -i sine,atrim=start=1 -f hash -", 0),
        ("-f lavfi -i sine,atrim=duration=0 -f hash -", 0),
        ("-f lavfi -i sine -frames:a 0 -f hash -", 0),
    ] {
        let result = run(args, vec![0; n]);
        assert!(!result.status.success(), "{args}");
        assert!(result.stdout.is_empty());
    }
}
