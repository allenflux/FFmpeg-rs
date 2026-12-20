//! 只执行当前 Cargo 构建的两个 Rust 程序。样本为自行合成的三秒测试图和正弦波。
use std::{
    fs,
    path::{Path, PathBuf},
    process::{Command, Output},
};

const FFMPEG: &str = env!("CARGO_BIN_EXE_ffmpeg");
const FFPROBE: &str = env!("CARGO_BIN_EXE_ffprobe");
const SAMPLE: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/av.mp4");

struct Temp(PathBuf);
impl Drop for Temp {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}
impl Temp {
    fn new(name: &str) -> Self {
        let p = std::env::temp_dir().join(format!("ffmpeg-rs-{name}-{}", std::process::id()));
        fs::create_dir(&p).unwrap();
        Self(p)
    }
    fn encode(&self, args: &[&str]) -> Output {
        Command::new(FFMPEG)
            .current_dir(&self.0)
            .args(["-v", "error"])
            .args(args)
            .output()
            .unwrap()
    }
    fn ok(&self, args: &[&str]) {
        let out = self.encode(args);
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
    }
    fn probe(&self, path: &str, fields: &str) -> String {
        let o = Command::new(FFPROBE)
            .current_dir(&self.0)
            .args([
                "-v",
                "error",
                "-show_entries",
                fields,
                "-of",
                "csv=p=0",
                path,
            ])
            .output()
            .unwrap();
        assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
        String::from_utf8(o.stdout).unwrap().trim().to_string()
    }
}

#[test]
fn trim_and_transcode() {
    let t = Temp::new("转码");
    t.ok(&[
        "-ss",
        "0.5",
        "-i",
        SAMPLE,
        "-t",
        "1",
        "-vf",
        "scale=80:-2",
        "-r",
        "24",
        "-c:v",
        "libx264",
        "-c:a",
        "aac",
        "-movflags",
        "+faststart",
        "视频.mp4",
    ]);
    assert_eq!(t.probe("视频.mp4", "format=duration"), "1.000000");
    assert_eq!(
        t.probe("视频.mp4", "stream=codec_name,width,height,nb_frames"),
        "h264,80,48,24\naac,48"
    );
    t.ok(&["-i", "视频.mp4", "-an", "-c:v", "rawvideo", "out.y4m"]);
    assert_eq!(t.probe("out.y4m", "stream=width,height"), "80,48");
}

#[test]
fn indexed_trim_matches_sequential_trim() {
    let t = Temp::new("索引定位");
    // 跳过两组关键帧，核对定位后首帧、尾帧以及音频采样点。
    for (name, args) in [
        ("fast", ["-ss", "2.25", "-i", SAMPLE]),
        ("full", ["-i", SAMPLE, "-ss", "2.25"]),
    ] {
        let mut video = args.to_vec();
        video.extend(["-t", "0.5", "-an", "-c:v", "rawvideo"]);
        let dest = format!("{name}.y4m");
        video.push(&dest);
        t.ok(&video);
        let mut audio = args.to_vec();
        audio.extend(["-t", "0.5", "-vn", "-c:a", "pcm_s16le", "-f", "s16le"]);
        let dest = format!("{name}.pcm");
        audio.push(&dest);
        t.ok(&audio);
    }
    let read = |s: &str| fs::read(t.0.join(s)).unwrap();
    assert!(read("fast.y4m") == read("full.y4m"));
    let fast = read("fast.pcm");
    let full = read("full.pcm");
    assert_eq!(fast.len(), 24_000 * 2);
    assert_eq!(fast.len(), full.len());
    // AAC 解码的噪声替代状态与起点有关，允许此样片相差一个最低有效位。
    for (&a, &b) in fast.as_chunks::<2>().0.iter().zip(full.as_chunks::<2>().0) {
        assert!(i16::from_le_bytes(a).abs_diff(i16::from_le_bytes(b)) <= 1);
    }
}

#[test]
fn extraction_and_remux() {
    let t = Temp::new("音轨");
    t.ok(&["-i", SAMPLE, "-map", "0:a:0", "-c:a", "copy", "audio.m4a"]);
    assert_eq!(
        t.probe("audio.m4a", "stream=codec_name,sample_rate"),
        "aac,48000"
    );
    assert_eq!(t.probe("audio.m4a", "format=duration"), "3.000000");
    t.ok(&[
        "-i",
        SAMPLE,
        "-ss",
        "500ms",
        "-t",
        "1",
        "-vn",
        "-ar",
        "16000",
        "-ac",
        "1",
        "audio.wav",
    ]);
    assert_eq!(t.probe("audio.wav", "format=duration"), "1.000000");
    t.ok(&[
        "-ss", "0.5", "-i", SAMPLE, "-t", "1", "-c", "copy", "cut.mp4",
    ]);
    assert_eq!(
        t.probe("cut.mp4", "stream=codec_name,nb_frames"),
        "h264,20\naac,72"
    );
    let a = t.encode(&["-i", SAMPLE, "-vn", "-c:a", "copy", "-f", "adts", "pipe:1"]);
    assert!(a.status.success());
    assert_eq!(a.stdout.len(), 37495);
    assert_eq!(&a.stdout[..2], &[0xff, 0xf1]);
}

#[test]
fn failed_jobs_never_publish_or_clobber() {
    let t = Temp::new("失败");
    let dst = t.0.join("old.mp4");
    fs::write(&dst, b"original").unwrap();
    for args in [
        vec!["-n", "-i", SAMPLE, "-c", "copy", "old.mp4"],
        vec!["-y", "-i", SAMPLE, "-ss", "30", "-c", "copy", "old.mp4"],
        vec!["-y", "-i", SAMPLE, "-vf", "scale=65536:65536", "old.mp4"],
        vec!["-y", "-i", SAMPLE, "-c:v", "unknown", "old.mp4"],
    ] {
        assert!(!t.encode(&args).status.success());
        assert_eq!(fs::read(&dst).unwrap(), b"original");
    }
    assert_eq!(fs::read_dir(&t.0).unwrap().count(), 1);
    assert!(
        !t.encode(&["-y", "-i", "old.mp4", "old.mp4"])
            .status
            .success()
    );
    assert_eq!(fs::read(&dst).unwrap(), b"original");
}

#[test]
fn malformed_configuration_fails_closed() {
    for binary in [FFMPEG, FFPROBE] {
        for (k, v) in [
            ("FFMPEG_RS_CPU_CORES", "0"),
            ("FFMPEG_RS_MEMORY_MB", "-1"),
            ("FFMPEG_RS_REQUIRE_CGROUP", "true"),
        ] {
            let result = Command::new(Path::new(binary))
                .arg("-version")
                .env(k, v)
                .output()
                .unwrap();
            assert!(!result.status.success());
            assert!(String::from_utf8_lossy(&result.stderr).contains(k));
        }
    }
}

#[test]
fn hls_flv_and_ts_round_trip() {
    let t = Temp::new("分片");
    t.ok(&[
        "-i",
        SAMPLE,
        "-c",
        "copy",
        "-f",
        "hls",
        "-hls_time",
        "1",
        "movie.m3u8",
    ]);
    let playlist = fs::read_to_string(t.0.join("movie.m3u8")).unwrap();
    assert_eq!(playlist.matches("#EXTINF:1.000000,").count(), 3);
    for f in playlist.lines().filter(|s| s.ends_with(".ts")) {
        assert!(t.0.join(f).is_file());
    }
    t.ok(&["-i", SAMPLE, "-c", "copy", "movie.flv"]);
    t.ok(&["-i", SAMPLE, "-c", "copy", "movie.ts"]);
    for file in ["movie.flv", "movie.ts", "movie.m3u8"] {
        let result = t.encode(&["-i", file, "-progress", "pipe:1", "-f", "null", "-"]);
        assert!(
            result.status.success(),
            "{file} {}",
            String::from_utf8_lossy(&result.stderr)
        );
        let progress = String::from_utf8(result.stdout).unwrap();
        assert!(
            progress.contains("frame=36\n") && progress.ends_with("progress=end\n"),
            "{progress}"
        );
    }
    assert!(
        !t.encode(&["-i", SAMPLE, "-c", "copy", "bad.avi"])
            .status
            .success()
    );
    assert!(!t.0.join("bad.avi").exists());
    t.ok(&["-i", SAMPLE, "-c:v", "copy", "good.avi"]);
    assert_eq!(t.probe("good.avi", "format=duration"), "3.000000");
}

#[test]
fn separate_inputs_outputs_and_subtitles() {
    let t = Temp::new("混流");
    t.ok(&[
        "-i",
        SAMPLE,
        "-an",
        "-c",
        "copy",
        "video.mp4",
        "-vn",
        "-c",
        "copy",
        "audio.m4a",
    ]);
    t.ok(&[
        "-i",
        "video.mp4",
        "-i",
        "audio.m4a",
        "-map",
        "0:v:0",
        "-map",
        "1:a",
        "-shortest",
        "-c",
        "copy",
        "combined.mp4",
    ]);
    assert_eq!(t.probe("combined.mp4", "stream=codec_name"), "h264\naac");
    assert_eq!(t.probe("combined.mp4", "format=duration"), "3.000000");
    fs::write(
        t.0.join("captions.srt"),
        concat!(
            "1\n00:00:00,100 --> 00:00:01,100\n中文\n\n",
            "2\n01:02:03,456 --> 01:03:04,567\n跨小时\n\n",
        ),
    )
    .unwrap();
    t.ok(&["-i", "captions.srt", "test.vtt"]);
    let vtt = fs::read_to_string(t.0.join("test.vtt")).unwrap();
    // 与原版 WebVTT 输出逐字节对照，小时为零时省略，非零时必须保留。
    assert_eq!(
        vtt,
        concat!(
            "WEBVTT\n\n00:00.100 --> 00:01.100\n中文\n",
            "\n01:02:03.456 --> 01:03:04.567\n跨小时\n",
        )
    );
    t.ok(&[
        "-i",
        SAMPLE,
        "-i",
        "captions.srt",
        "-map",
        "0",
        "-map",
        "1:s",
        "-c",
        "copy",
        "mix.mkv",
    ]);
}

#[test]
fn stdin_and_network_defaults() {
    let t = Temp::new("管道");
    let run = |limit: &str| {
        Command::new(FFMPEG)
            .current_dir(&t.0)
            .stdin(fs::File::open(SAMPLE).unwrap())
            .env("FFMPEG_RS_SPOOL_MB", limit)
            .args([
                "-i",
                "pipe:0",
                "-frames:v",
                "1",
                "-vcodec",
                "png",
                "-f",
                "image2pipe",
                "pipe:1",
            ])
            .output()
            .unwrap()
    };
    let image = run("1");
    assert!(
        image.status.success(),
        "{}",
        String::from_utf8_lossy(&image.stderr)
    );
    assert!(image.stdout.starts_with(b"\x89PNG\r\n\x1a\n"));
    assert!(!run("0").status.success());
    for url in ["https://example.invalid/private", "udp://127.0.0.1:99"] {
        let o = Command::new(FFMPEG)
            .env_remove("FFMPEG_RS_NETWORK")
            .args(["-i", url, "-f", "null", "-"])
            .output()
            .unwrap();
        assert!(
            !o.status.success() && String::from_utf8_lossy(&o.stderr).contains("FFMPEG_RS_NETWORK")
        );
    }
}
