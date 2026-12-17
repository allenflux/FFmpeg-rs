//! -fs 参考值由 FFmpeg 9.1.git 对仓库样片和固定裸流录制。
use std::{
    fs,
    io::Write,
    path::PathBuf,
    process::{Command, Stdio},
};

const SAMPLE: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/av.mp4");
const FFMPEG: &str = env!("CARGO_BIN_EXE_ffmpeg");

struct Temp(PathBuf);
impl Temp {
    fn new(name: &str) -> Self {
        let dir = std::env::temp_dir().join(format!("ffmpeg-rs-fs-{name}-{}", std::process::id()));
        fs::create_dir(&dir).unwrap();
        Self(dir)
    }
    fn run(&self, args: &[&str]) -> Vec<u8> {
        let result = Command::new(FFMPEG)
            .current_dir(&self.0)
            .args(["-v", "error", "-y"])
            .args(args)
            .output()
            .unwrap();
        assert!(
            result.status.success(),
            "{args:?} {}",
            String::from_utf8_lossy(&result.stderr)
        );
        result.stdout
    }
}

impl Drop for Temp {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[test]
fn adts_counts_headers_and_resets_per_output() {
    let dir = Temp::new("adts");
    let all = dir.run(&["-i", SAMPLE, "-vn", "-c:a", "copy", "-f", "adts", "-"]);
    assert_eq!(all.len(), 37495);
    for (limit, len) in [
        ("-1", 0),
        ("0", 0),
        ("1", 301),
        ("301", 301),
        ("302", 659),
        ("1k", 1099),
        ("5000", 5062),
        ("32768", 32847),
    ] {
        let data = dir.run(&[
            "-i", SAMPLE, "-vn", "-c:a", "copy", "-fs", limit, "-f", "adts", "-",
        ]);
        assert_eq!(data, all[..len], "上限 {limit}");
    }
    dir.run(&[
        "-i", SAMPLE, "-vn", "-c:a", "copy", "-fs", "301", "one.aac", "-vn", "-c:a", "copy",
        "all.aac",
    ]);
    assert_eq!(fs::read(dir.0.join("one.aac")).unwrap(), all[..301]);
    assert_eq!(fs::read(dir.0.join("all.aac")).unwrap(), all);
}

#[test]
fn raw_video_never_splits_a_frame() {
    let data = (0..48).collect::<Vec<u8>>();
    for (limit, len) in [("0", 0), ("1", 12), ("12", 12), ("13", 24), ("50", 48)] {
        let mut child = Command::new(FFMPEG)
            .args([
                "-v", "error", "-f", "rawvideo", "-s", "4x2", "-i", "pipe:0", "-fs", limit, "-f",
                "rawvideo", "-",
            ])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        child.stdin.take().unwrap().write_all(&data).unwrap();
        let result = child.wait_with_output().unwrap();
        assert!(result.status.success());
        assert_eq!(result.stdout, data[..len]);
    }
}

#[test]
fn pcm_regular_file_checks_flushed_size() {
    let dir = Temp::new("pcm");
    for (limit, len) in [("2049", 4096), ("262144", 262144), ("262145", 524288)] {
        dir.run(&[
            "-f",
            "lavfi",
            "-i",
            "sine=sample_rate=48000:duration=6",
            "-fs",
            limit,
            "-f",
            "s16le",
            "out.pcm",
        ]);
        assert_eq!(fs::metadata(dir.0.join("out.pcm")).unwrap().len(), len);
    }
}

#[test]
fn faststart_finishes_partial_movie() {
    let dir = Temp::new("mov");
    fs::copy(SAMPLE, dir.0.join("a.mp4")).unwrap();
    fs::write(dir.0.join("list.txt"), "file a.mp4\n".repeat(10)).unwrap();
    dir.run(&[
        "-f",
        "concat",
        "-i",
        "list.txt",
        "-c",
        "copy",
        "-frames:v",
        "864001",
        "-t",
        "7201",
        "-fs",
        "100000",
        "-movflags",
        "+faststart",
        "-f",
        "mp4",
        "out.mp4",
    ]);
    let output = fs::read(dir.0.join("out.mp4")).unwrap();
    // 头后首个完整缓冲区抵达阈值。moov 与已接收的交错包必须在发布前写完。
    assert!((262144..320000).contains(&output.len()), "{}", output.len());
    let pos = |tag| output.windows(4).position(|b| b == tag).unwrap();
    assert!(pos(b"moov") < pos(b"mdat"));
    dir.run(&["-i", "out.mp4", "-f", "null", "-"]);
    let audio = dir.run(&["-i", "out.mp4", "-vn", "-c:a", "copy", "-f", "adts", "-"]);
    assert!(!audio.is_empty());
    assert_eq!(fs::read_dir(&dir.0).unwrap().count(), 3);
}

// 等到编码已经开始后再强杀，避免靠固定 sleep 猜进度。
#[test]
#[cfg(unix)]
fn killed_job_has_no_visible_partial_output_and_can_retry() {
    use std::io::{BufRead, BufReader};
    use std::os::unix::process::ExitStatusExt;
    let dir = Temp::new("cancel");
    let original = dir.0.join("out.mp4");
    let foreign = dir.0.join(".ffmpeg-rs-foreign.part");
    fs::write(&original, b"old").unwrap();
    fs::write(&foreign, b"other").unwrap();
    let raw = dir.0.join("video.yuv");
    fs::File::create_new(&raw)
        .unwrap()
        .set_len(640 * 360 * 3 / 2 * 2400)
        .unwrap();
    let mut child = Command::new(FFMPEG)
        .current_dir(&dir.0)
        .args([
            "-nostdin",
            "-progress",
            "pipe:1",
            "-v",
            "error",
            "-y",
            "-f",
            "rawvideo",
            "-s",
            "640x360",
            "-i",
            "video.yuv",
            "-an",
            "-c:v",
            "libx264",
            "-b:v",
            "300k",
            "-tune",
            "zerolatency",
            "out.mp4",
        ])
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut progress = BufReader::new(child.stdout.take().unwrap());
    let mut line = String::new();
    progress.read_line(&mut line).unwrap();
    child.kill().unwrap();
    let status = child.wait().unwrap();
    assert_eq!(status.signal(), Some(9), "{status} {line}");
    assert!(
        line.trim()
            .strip_prefix("frame=")
            .unwrap()
            .parse::<u64>()
            .unwrap()
            > 0
    );
    assert_eq!(fs::read(&original).unwrap(), b"old");
    assert_eq!(fs::read_dir(&dir.0).unwrap().count(), 3);
    dir.run(&["-i", SAMPLE, "-c", "copy", "out.mp4"]);
    assert!(fs::metadata(&original).unwrap().len() > 1000);
    assert_eq!(fs::read(foreign).unwrap(), b"other");
    assert_eq!(fs::read_dir(&dir.0).unwrap().count(), 3);
}
