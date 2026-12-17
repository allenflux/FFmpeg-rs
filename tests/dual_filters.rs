//! 用可复现的 YUV420 动态输入校验像素、时间戳和排空顺序。参考值由
//! 9.1.git 的 -map '[v]' -an -c:v rawvideo -f framecrc - 逐帧取得。
use std::{
    fs,
    io::Write,
    path::PathBuf,
    process::{Command, Output},
};

struct Pair(PathBuf);

impl Pair {
    fn new(name: &str) -> Self {
        let dir = std::env::temp_dir().join(format!("ffmpeg-dual-{name}-{}", std::process::id()));
        fs::create_dir(&dir).unwrap();
        Self(dir)
    }

    fn source(&self, name: &str, (w, h): (usize, usize), fps: u32, n: usize, level: u8) {
        let mut file = std::io::BufWriter::new(fs::File::create(self.0.join(name)).unwrap());
        writeln!(file, "YUV4MPEG2 W{w} H{h} F{fps}:1 Ip A1:1 C420jpeg").unwrap();
        for index in 0..n {
            let k = (index % 12) as u8;
            file.write_all(b"FRAME\n").unwrap();
            file.write_all(&vec![level + k; w * h]).unwrap();
            file.write_all(&vec![127 + k; w * h / 2]).unwrap();
        }
        file.flush().unwrap();
    }

    fn run(&self, graph: &str, options: &[&str]) -> Output {
        Command::new(env!("CARGO_BIN_EXE_ffmpeg"))
            .current_dir(&self.0)
            .env("FFMPEG_RS_MEMORY_MB", "64")
            .args([
                "-v",
                "error",
                "-y",
                "-i",
                "left.y4m",
                "-i",
                "right.y4m",
                "-filter_complex",
                &format!("{graph}[v]"),
                "-map",
                "[v]",
                "-an",
                "-c:v",
                "rawvideo",
            ])
            .args(options)
            .output()
            .unwrap()
    }
    fn checksums(&self, graph: &str, ticks: u32, frame_size: u32) -> Vec<(u32, u32)> {
        let out = self.run(graph, &["-f", "framecrc", "-"]);
        assert!(
            out.status.success(),
            "{graph} {}",
            String::from_utf8_lossy(&out.stderr)
        );
        let text = String::from_utf8(out.stdout).unwrap();
        assert!(text.contains(&format!("#tb 0: 1/{ticks}\n")), "{text}");
        text.lines()
            .filter(|line| line.starts_with("0,"))
            .map(|line| {
                let p = line.split(',').map(str::trim).collect::<Vec<_>>();
                assert_eq!(p[1], p[2], "{line}");
                assert_eq!(p[3], "1");
                assert_eq!(p[4].parse::<u32>().unwrap(), frame_size);
                (
                    p[2].parse().unwrap(),
                    u32::from_str_radix(p[5].strip_prefix("0x").unwrap(), 16).unwrap(),
                )
            })
            .collect()
    }
}

impl Drop for Pair {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[test]
fn horizontal_merge_uses_union_of_pts_and_shortest() {
    let pair = Pair::new("clock");
    pair.source("left.y4m", (8, 4), 4, 6, 30);
    pair.source("right.y4m", (8, 4), 3, 6, 150);
    let reference = [
        (0, 0x758a2660),
        (3, 0x7f422690),
        (4, 0x87ba26c0),
        (6, 0x917226f0),
        (8, 0x99ea2720),
        (9, 0xa3a22750),
        (12, 0xb5d227b0),
        (15, 0xbf8a27e0),
        (16, 0xc8022810),
        (20, 0xd07a2840),
    ];
    assert_eq!(
        pair.checksums("[0:v][1:v]hstack=inputs=2", 12, 96),
        reference
    );
    assert_eq!(pair.checksums("hstack=shortest=1", 12, 96), reference[..8]);
    assert_eq!(
        pair.checksums(
            "[0:v]setpts=PTS-STARTPTS[a];[1:v]setpts=PTS-STARTPTS[b];[a][b]hstack",
            12,
            96
        ),
        reference
    );
}

#[test]
fn overlay_sync_and_timeline() {
    let pair = Pair::new("timeline");
    pair.source("left.y4m", (8, 4), 4, 6, 30);
    pair.source("right.y4m", (4, 2), 3, 3, 180);
    let reference = [
        (0, 0x849f1060),
        (1, 0x87b51084),
        (2, 0x8c4d10b4),
        (3, 0x90e510e4),
        (4, 0x93fb1108),
        (5, 0x9711112c),
    ];
    assert_eq!(pair.checksums("[0:v][1:v]overlay", 4, 48), reference);
    assert_eq!(
        pair.checksums("overlay=eof_action=endall", 4, 48),
        reference[..3]
    );
    let pass = [
        (0, 0x849f1060),
        (1, 0x89371090),
        (2, 0x8c4d10b4),
        (3, 0x90e510e4),
        (4, 0xcfb80c70),
        (5, 0xd4500ca0),
    ];
    for graph in ["overlay=eof_action=pass", "overlay=repeatlast=0"] {
        assert_eq!(pair.checksums(graph, 4, 48), pass);
    }
    pair.source("right.y4m", (4, 2), 4, 3, 210);
    assert_eq!(
        pair.checksums("overlay=enable='between(t,0.25,0.75)'", 4, 48),
        [
            (0, 0xbd580bb0),
            (1, 0xb10f1180),
            (2, 0xb5a711b0),
            (3, 0xb8bd11d4),
            (4, 0xcfb80c70),
            (5, 0xd4500ca0)
        ]
    );
    assert_eq!(
        pair.checksums("overlay=x=2*n", 4, 48),
        [
            (0, 0xa1371150),
            (1, 0x9a8f1180),
            (2, 0x300f0ee0),
            (3, 0xcb200c40),
            (4, 0xcfb80c70),
            (5, 0xd4500ca0)
        ]
    );
}

#[test]
fn longer_secondary_drains_incrementally() {
    let pair = Pair::new("tail");
    pair.source("left.y4m", (128, 96), 25, 1, 30);
    pair.source("right.y4m", (128, 96), 25, 300, 90);
    // 完整原始帧合计超过单批 8 MiB 预算，副路尾帧必须边解码边写出。
    let frames = pair.checksums("vstack", 25, 36864);
    assert_eq!(frames.len(), 300);
    assert_eq!(frames[299].0, 299);
    assert_eq!(frames[299].1, frames[11].1);
    assert_ne!(frames[0].1, frames[299].1);
    assert_eq!(
        pair.checksums("vstack=inputs=2:shortest=1", 25, 36864),
        frames[..1]
    );
    let out = pair.run("vstack", &["-frames:v", "2", "-f", "rawvideo", "-"]);
    assert!(out.status.success());
    assert_eq!(out.stdout.len(), 2 * 36864);
}

#[test]
fn invalid_sync_preserves_existing_output() {
    let pair = Pair::new("reject");
    pair.source("left.y4m", (8, 4), 4, 6, 30);
    pair.source("right.y4m", (4, 2), 3, 3, 180);
    let path = pair.0.join("existing.y4m");
    fs::write(&path, b"old").unwrap();
    for spec in [
        "hstack",
        "overlay=shortest=maybe",
        "overlay=eof_action=invalid",
        "[1:v]scale=4096:4096[f];[0:v][f]overlay",
    ] {
        let out = pair.run(spec, &["existing.y4m"]);
        assert!(!out.status.success(), "{spec}");
        assert_eq!(fs::read(&path).unwrap(), b"old");
    }
}

#[test]
fn fractional_frame_intervals_are_resampled_after_merging() {
    let pair = Pair::new("fps");
    pair.source("left.y4m", (8, 4), 4, 6, 30);
    pair.source("right.y4m", (8, 4), 3, 6, 150);
    assert_eq!(
        pair.checksums("[0:v][1:v]hstack,fps=4", 4, 96),
        [
            (0, 0x758a2660),
            (1, 0x87ba26c0),
            (2, 0x917226f0),
            (3, 0xa3a22750),
            (4, 0xb5d227b0),
            (5, 0xc8022810),
            (6, 0xc8022810)
        ]
    );
    let out = pair.run("hstack", &["-shortest", "-f", "rawvideo", "-"]);
    assert!(out.status.success());
    assert_eq!(out.stdout.len(), 10 * 96);
}

#[test]
fn decoded_h264_frames_are_scaled_before_timed_overlay() {
    let sample = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/av.mp4");
    let graph =
        "[1:v]scale=64:32[fg];[0:v][fg]overlay=x='t*10-6':y='H-h':enable='between(t,0.5,1.5)'[v]";
    let out = Command::new(env!("CARGO_BIN_EXE_ffmpeg"))
        .env("FFMPEG_RS_MEMORY_MB", "64")
        .args(["-v", "error", "-i"])
        .arg(&sample)
        .arg("-i")
        .arg(&sample)
        .args([
            "-filter_complex",
            graph,
            "-map",
            "[v]",
            "-an",
            "-c:v",
            "rawvideo",
            "-f",
            "framecrc",
            "-",
        ])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let text = String::from_utf8(out.stdout).unwrap();
    assert!(text.contains("#tb 0: 1/12\n"));
    assert!(text.contains("#sar 0: 1/1\n"));
    let frames = text
        .lines()
        .filter(|s| s.starts_with("0,"))
        .collect::<Vec<_>>();
    assert_eq!(frames.len(), 36);
    for (n, hash) in [
        (0, "0xe45b883d"),
        (6, "0x1e7364bf"),
        (8, "0x414e7a0e"),
        (15, "0x7c6b556b"),
        (19, "0x68f8e868"),
        (35, "0xf1b70937"),
    ] {
        assert!(frames[n].ends_with(hash), "{}", frames[n]);
    }
}
