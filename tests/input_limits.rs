//! 服务参数必须生效，尤其不能靠接受参数后继续打开受限输入来通过测试。
use std::{
    fs,
    path::Path,
    process::{Command, Stdio},
};

const FF: &str = env!("CARGO_BIN_EXE_ffmpeg");
const FP: &str = env!("CARGO_BIN_EXE_ffprobe");
const AV: &str = "tests/fixtures/av.mp4";
const FIELDS: &str = "stream=codec_type,codec_name,width,height,channels,bit_rate,nb_frames,avg_frame_rate,r_frame_rate:stream_disposition=attached_pic:format=duration";
const OPTS: &[&str] = &[
    "-v",
    "error",
    "-protocol_whitelist",
    "file",
    "-format_whitelist",
    "mov,mp4,m4a,3gp,3g2,mj2,matroska,webm",
    "-max_streams",
    "8",
    "-max_alloc",
    "67108864",
    "-max_pixels",
    "9437184",
    "-threads",
    "1",
];

#[test]
fn limits_apply_before_mapping_and_probe_selection() {
    for (key, value, code) in [
        ("-protocol_whitelist", "pipe", 234),
        ("-protocol_whitelist", "FILE", 234),
        ("-protocol_whitelist", "ALL", 234),
        ("-protocol_blacklist", "file", 234),
        ("-format_whitelist", "webm", 234),
        ("-format_whitelist", "mp", 234),
        ("-max_streams", "1", 244),
        ("-max_pixels", "15359", 234),
        ("-max_alloc", "1024", 244),
    ] {
        for (bin, args, status) in [
            (
                FF,
                &["-i", AV, "-map", "0:V:0", "-f", "null", "-"][..],
                code,
            ),
            (
                FP,
                &[
                    "-select_streams",
                    "v:0",
                    "-show_entries",
                    "stream=width",
                    AV,
                ][..],
                1,
            ),
        ] {
            let out = Command::new(bin)
                .args([key, value])
                .args(args)
                .output()
                .unwrap();
            assert_eq!(
                out.status.code(),
                Some(status),
                "{bin} {key} {value} {out:?}"
            );
            assert!(out.stdout.is_empty());
        }
    }
}

#[test]
fn file_and_pipe_are_not_interchangeable() {
    for (protocol, success) in [("file", false), ("pipe", true)] {
        let out = Command::new(FP)
            .args([
                "-protocol_whitelist",
                protocol,
                "-format_whitelist",
                "mov",
                "-show_entries",
                "stream=width",
                "-of",
                "csv=p=0",
                "-select_streams",
                "v:0",
                "pipe:0",
            ])
            .stdin(Stdio::from(fs::File::open(AV).unwrap()))
            .output()
            .unwrap();
        assert_eq!(out.status.success(), success, "{out:?}");
        if success {
            assert_eq!(out.stdout, b"160\n");
        }
    }
}

#[test]
fn second_input_gets_its_own_whitelist() {
    let out = Command::new(FF)
        .args([
            "-protocol_whitelist",
            "file",
            "-i",
            AV,
            "-protocol_blacklist",
            "file",
            "-i",
            AV,
            "-map",
            "0:V:0",
            "-map",
            "1:a:0",
            "-c",
            "copy",
            "-f",
            "null",
            "-",
        ])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(234), "{out:?}");
}

#[test]
fn upload_and_transcode() {
    let root = std::env::temp_dir().join(format!("input-limits-{}", std::process::id()));
    fs::create_dir(&root).unwrap();
    let source = root.join("upload");
    fs::copy(AV, &source).unwrap();
    let probe = |p: &Path| {
        let out = Command::new(FP)
            .args(OPTS)
            .args(["-show_entries", FIELDS, "-of", "json=compact=1"])
            .arg(p)
            .output()
            .unwrap();
        assert!(out.status.success(), "{out:?}");
        let report: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
        assert_eq!(report["streams"][0]["disposition"]["attached_pic"], 0);
        assert_eq!(report["streams"][0]["nb_frames"], "36");
        assert_eq!(report["streams"][1]["codec_name"], "aac");
        assert_eq!(report["format"]["duration"], "3.000000");
    };
    probe(&source);
    for extra in [
        &["-x264-params", "rc-lookahead=6:ref=2", "-crf", "24"][..],
        &[
            "-tune",
            "zerolatency",
            "-x264-params",
            "ref=1:force-cfr=0",
            "-b:v",
            "120k",
        ][..],
    ] {
        let dest = root.join("out.mp4");
        let out = Command::new(FF)
            .args(["-nostdin", "-y", "-xerror", "-filter_threads", "1"])
            .args(OPTS)
            .args(["-noautorotate", "-i"])
            .arg(&source)
            .args([
                "-map",
                "0:V:0",
                "-map",
                "0:a:0?",
                "-map_metadata",
                "-1",
                "-map_chapters",
                "-1",
                "-vsync",
                "0",
                "-enc_time_base:v",
                "-1",
                "-pix_fmt",
                "yuv420p",
                "-c:v",
                "libx264",
                "-preset",
                "veryfast",
                "-threads",
                "1",
            ])
            .args(extra)
            .args([
                "-c:a",
                "copy",
                "-frames:v",
                "864001",
                "-t",
                "7201",
                "-fs",
                "1Mi",
                "-movflags",
                "+faststart",
                "-f",
                "mp4",
            ])
            .arg(&dest)
            .output()
            .unwrap();
        assert!(out.status.success(), "{out:?}");
        probe(&dest);
    }
    fs::remove_dir_all(root).unwrap();
}
