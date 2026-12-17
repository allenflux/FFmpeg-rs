//! 拼接只使用仓库样本和 Cargo 本次构建的程序。
use std::{
    fs,
    path::PathBuf,
    process::{Command, Output},
};

const SAMPLE: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/av.mp4");
struct Dir(PathBuf);
impl Dir {
    fn new(name: &str) -> Self {
        let dir = std::env::temp_dir().join(format!("concat-{name}-{}", std::process::id()));
        fs::create_dir(&dir).unwrap();
        fs::copy(SAMPLE, dir.join("a.mp4")).unwrap();
        Self(dir)
    }
    fn run(&self, list: &str, extra: &[&str]) -> Output {
        fs::write(self.0.join("list.txt"), list).unwrap();
        Command::new(env!("CARGO_BIN_EXE_ffmpeg"))
            .current_dir(&self.0)
            .args(["-v", "error", "-y", "-f", "concat"])
            .args(extra)
            .args(["-i", "list.txt", "-c", "copy", "out.mp4"])
            .output()
            .unwrap()
    }
    fn check(&self, list: &str, extra: &[&str]) {
        let out = self.run(list, extra);
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        let probe = Command::new(env!("CARGO_BIN_EXE_ffprobe"))
            .current_dir(&self.0)
            .args([
                "-v",
                "error",
                "-show_entries",
                "stream=codec_name,duration,nb_frames",
                "-of",
                "csv=p=0",
                "out.mp4",
            ])
            .output()
            .unwrap();
        assert!(
            probe.status.success(),
            "{}",
            String::from_utf8_lossy(&probe.stderr)
        );
        // 保留第一段 AAC 的预卷，第二段丢弃已完全落在前段内的预卷包。
        assert_eq!(
            String::from_utf8(probe.stdout).unwrap().trim(),
            "h264,6.000000,72\naac,6.000000,283"
        );
    }
}
impl Drop for Dir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[test]
fn concat_copy_and_quoted_paths() {
    let dir = Dir::new("copy");
    dir.check(
        "ffconcat version 1.0\n# 首段\nfile a.mp4\nduration 3.0\nfile 'a.mp4'\n",
        &[],
    );
    fs::copy(SAMPLE, dir.0.join("中文 测试.mp4")).unwrap();
    let list = format!("file '{SAMPLE}'\nfile '中文 测试.mp4'\n");
    assert!(!dir.run(&list, &[]).status.success());
    dir.check(&list, &["-safe", "0"]);
}

#[test]
fn concat_rejects_unsafe_paths_and_preserves_destination() {
    let dir = Dir::new("reject");
    let output = dir.0.join("out.mp4");
    fs::write(&output, b"original").unwrap();
    let overlong = "file a.mp4\n".repeat(4097);
    for list in [
        "",
        "file ../a.mp4",
        "file .hidden",
        "file 'a.mp4",
        "file a.mp4\ninpoint 2",
        &overlong,
    ] {
        assert!(!dir.run(list, &[]).status.success());
    }
    assert!(
        !dir.run("file https://example.org/a.mp4", &["-safe", "0"])
            .status
            .success()
    );
    let status = Command::new(env!("CARGO_BIN_EXE_ffmpeg"))
        .current_dir(&dir.0)
        .args([
            "-v",
            "error",
            "-i",
            "a.mp4",
            "-an",
            "-c",
            "copy",
            "video.mp4",
        ])
        .status()
        .unwrap();
    assert!(status.success());
    assert!(!dir.run("file a.mp4\nfile video.mp4", &[]).status.success());
    assert_eq!(fs::read(output).unwrap(), b"original");
}
