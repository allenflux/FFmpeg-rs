//! 用自制的单帧图像校验实际像素，避免依赖系统 FFmpeg 或外部测试文件。
use std::{
    fs,
    path::PathBuf,
    process::{Command, Output},
};

struct Sample(PathBuf);
impl Sample {
    fn new(case: &str) -> Self {
        let p =
            std::env::temp_dir().join(format!("ffmpeg-rs-filter-{case}-{}", std::process::id()));
        fs::create_dir(&p).unwrap();
        let mut data = b"YUV4MPEG2 W8 H4 F25:1 Ip A1:1 C420jpeg\nFRAME\n".to_vec();
        data.extend(0u8..32);
        data.extend([128; 16]);
        fs::write(p.join("input.y4m"), data).unwrap();
        Self(p)
    }

    fn run(&self, args: &[&str]) -> Output {
        Command::new(env!("CARGO_BIN_EXE_ffmpeg"))
            .current_dir(&self.0)
            .env("FFMPEG_RS_MEMORY_MB", "64")
            .args([
                "-v",
                "error",
                "-y",
                "-i",
                "input.y4m",
                "-an",
                "-c:v",
                "rawvideo",
            ])
            .args(args)
            .arg("output.y4m")
            .output()
            .unwrap()
    }

    fn luma(&self, args: &[&str], w: usize, h: usize) -> Vec<u8> {
        let out = self.run(args);
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        let data = fs::read(self.0.join("output.y4m")).unwrap();
        let mut lines = data.splitn(3, |&b| b == b'\n');
        let header = std::str::from_utf8(lines.next().unwrap()).unwrap();
        assert!(header.contains(&format!("W{w} H{h}")), "{header}");
        assert_eq!(lines.next().unwrap(), b"FRAME");
        let raw = lines.next().unwrap();
        assert_eq!(raw.len(), w * h * 3 / 2);
        raw[..w * h].to_vec()
    }
}
impl Drop for Sample {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[test]
fn mirror_and_stack() {
    let sample = Sample::new("mirror");
    let graph = "[0:v]split=2[a][b];[b]hflip[mirror];[a][mirror]hstack=inputs=2[out]";
    let luma = sample.luma(&["-filter_complex", graph, "-map", "[out]"], 16, 4);
    for (y, row) in luma.as_chunks::<16>().0.iter().enumerate() {
        for (x, &value) in row.iter().enumerate() {
            assert_eq!(value as usize, 8 * y + x.min(15 - x));
        }
    }
}

#[test]
fn overlay_uses_the_unmodified_base() {
    let sample = Sample::new("overlay");
    let graph = "[0:v:0]split[base][copy];[copy]crop=iw/2:ih/2:0:0,negate[p];[base][p]overlay=x=main_w-overlay_w:y=H-h[video]";
    let luma = sample.luma(&["-filter_complex", graph, "-map", "[video]"], 8, 4);
    for (i, &value) in luma.iter().enumerate() {
        let (x, y) = (i % 8, i / 8);
        let expected = if x >= 4 && y >= 2 {
            255 - ((y - 2) * 8 + x - 4)
        } else {
            i
        };
        assert_eq!(value as usize, expected);
    }
}

#[test]
fn anonymous_output_and_vertical_stack() {
    let sample = Sample::new("vertical");
    let graph = "[0:0]split=outputs=2[a][b];[a]scale=w=iw/2:h=ih/2[top];[b]scale=4:2,vflip[bottom];[top][bottom]vstack";
    let luma = sample.luma(&["-lavfi", graph], 4, 4);
    assert_eq!(luma[..4], luma[12..16]);
    assert_eq!(luma[4..8], luma[8..12]);
    assert_ne!(luma[..4], luma[4..8]);
}

#[test]
fn rejection_preserves_destination() {
    let sample = Sample::new("reject");
    let output = sample.0.join("output.y4m");
    fs::write(&output, b"old video").unwrap();
    for graph in [
        "[2:v]hflip[ok]",
        "[0:v]split[a][b];[b]null[ok]",
        "[0:v]scale=iw/0:ih[ok]",
        "[0:v]scale=32768:32768[ok]",
        "[0:v]scale=2048:2048[ok]",
        "[0:v]hflip[wrong]",
        "[0:v]split=17[ok]",
        "[0:v]split[x][x];[x][x]hstack[ok]",
        "[0:v]split[a][b];[a]scale=4:2[c];[b][c]hstack[ok]",
    ] {
        let out = sample.run(&["-filter_complex", graph, "-map", "[ok]"]);
        assert!(!out.status.success(), "{graph}");
        assert_eq!(fs::read(&output).unwrap(), b"old video");
    }
    assert!(
        !sample
            .run(&["-filter_complex", "[0:v]null[ok]"])
            .status
            .success()
    );
    assert_eq!(fs::read(&output).unwrap(), b"old video");
}

#[test]
fn transparent_watermark_from_second_input() {
    use rff_core::{CodecId, Frame, PixelFormat, VideoFrame};
    let sample = Sample::new("alpha");
    let mut codecs = rff_codec::CodecRegistry::new();
    rff_codec_png::register(&mut codecs);
    let mut encoder = codecs.find_encoder(CodecId::Png).unwrap();
    encoder.configure(&Default::default()).unwrap();
    let mut pixels = vec![255; 4 * 2 * 2];
    pixels[3] = 0;
    pixels[7] = 128;
    encoder
        .send_frame(&Frame::Video(VideoFrame {
            width: 2,
            height: 2,
            format: PixelFormat::Rgba,
            planes: vec![pixels],
            strides: vec![8],
            pts: Some(0),
        }))
        .unwrap();
    encoder.flush();
    let packet = encoder.receive_packet().unwrap();
    fs::write(sample.0.join("mark.png"), &packet.data).unwrap();
    let luma = sample.luma(
        &[
            "-i",
            "mark.png",
            "-filter_complex",
            "[1:v]scale=4:2[mark];[0:v][mark]overlay=W-w:H-h[out]",
            "-map",
            "[out]",
        ],
        8,
        4,
    );
    assert_eq!(&luma[..21], &(0..21u8).collect::<Vec<_>>());
    assert!((126..=144).contains(&luma[23]), "{luma:?}");
    assert!(luma[28..].iter().all(|&v| v >= 235));
}

#[test]
fn selects_fades_and_flushes_thumbnails() {
    let sample = Sample::new("temporal");
    let mut data = b"YUV4MPEG2 W8 H4 F25:1 Ip A1:1 C420jpeg\n".to_vec();
    for luma in [100, 100, 200, 120, 80] {
        data.extend(b"FRAME\n");
        data.extend([luma; 32]);
        data.extend([128; 16]);
    }
    fs::write(sample.0.join("input.y4m"), data).unwrap();
    let check = |filter: &str, expected: &[u8]| {
        let result = sample.run(&["-vf", filter]);
        assert!(
            result.status.success(),
            "{}",
            String::from_utf8_lossy(&result.stderr)
        );
        let raw = fs::read(sample.0.join("output.y4m")).unwrap();
        let frames = raw.splitn(2, |&v| v == b'\n').nth(1).unwrap();
        assert_eq!(frames.len(), expected.len() * 54);
        for (chunk, &luma) in frames.as_chunks::<54>().0.iter().zip(expected) {
            assert_eq!(&chunk[..6], b"FRAME\n");
            assert!(
                chunk[6..38].iter().all(|v| *v == luma),
                "{filter} {:?}",
                &chunk[6..38]
            );
        }
    };
    check("select='not(mod(n,2))',setpts=N/(25*TB)", &[100, 200, 80]);
    check("select=between(n\\,1\\,2)", &[100, 200]);
    check("fade=t=in:st=0:d=0.08", &[16, 58, 200, 120, 80]);
    check("fade=out:2:2", &[100, 100, 200, 68, 16]);
    check("thumbnail=3,hflip", &[100, 120]);
    check("thumbnail=100", &[100]);
}

#[test]
fn custom_grid_and_layout_match() {
    let sample = Sample::new("grid");
    let base = "[0:v]split=4[a][b][c][d];[b]hflip[m];[c]vflip[v];[d]negate[n];[a][m][v][n]xstack=";
    let grid = sample.luma(&["-filter_complex", &format!("{base}grid=2x2")], 16, 8);
    let layout = sample.luma(
        &[
            "-filter_complex",
            &format!("{base}inputs=4:layout=0_0|w0_0|0_h0|w0_h0"),
        ],
        16,
        8,
    );
    assert_eq!(grid, layout);
    assert_eq!(
        &grid[..16],
        &[0, 1, 2, 3, 4, 5, 6, 7, 7, 6, 5, 4, 3, 2, 1, 0]
    );
    assert_eq!(
        &grid[64..80],
        &[
            24, 25, 26, 27, 28, 29, 30, 31, 255, 254, 253, 252, 251, 250, 249, 248
        ]
    );
    assert!(
        !sample
            .run(&[
                "-filter_complex",
                &format!("{base}inputs=4:layout=0_0|w8_0|0_h0|w0_h0")
            ])
            .status
            .success()
    );
}
#[test]
fn timed_box_equalizer_and_blur() {
    let sample = Sample::new("box");
    let luma = sample.luma(
        &["-vf", "drawbox=2:0:4:2:white:fill:enable='between(n,0,1)'"],
        8,
        4,
    );
    assert_eq!(&luma[..8], &[0, 1, 235, 235, 235, 235, 6, 7]);
    let luma = sample.luma(
        &[
            "-vf",
            "eq=contrast=1:brightness=0:saturation=1:gamma=1,boxblur=1:1:0:0",
        ],
        8,
        4,
    );
    assert_eq!(luma[0], 3);
    assert_eq!(luma[9], 9);
    assert_eq!(luma[31], 28);
    assert!(!sample.run(&["-vf", "boxblur=99999:1"]).status.success());
    assert!(!sample.run(&["-vf", "drawbox=c=nocolor"]).status.success());
}

#[test]
fn runaway_expressions_leave_no_output() {
    let sample = Sample::new("runaway");
    let out = sample.run(&["-vf", "select='while(1,1)'"]);
    assert!(!out.status.success());
    assert!(!sample.0.join("output.y4m").exists());
    assert!(!sample.run(&["-vf", "boxblur=1:99999999"]).status.success());
    assert!(!sample.run(&["-vf", "scale=16384:16384"]).status.success());
    assert_eq!(
        sample.luma(&["-vf", "crop='min(iw,4)':2:0:0"], 4, 2),
        [0, 1, 2, 3, 8, 9, 10, 11]
    );
}

/// 只有 auto 允许使用 CPU 回退。显式硬件请求失败时保留已有输出。
#[cfg(not(nvidia))]
#[test]
fn unavailable_cuda_does_not_silently_fall_back() {
    let sample = Sample::new("no-cuda");
    let path = sample.0.join("output.y4m");
    fs::write(&path, b"original").unwrap();
    let out = sample.run(&["-hwaccel", "cuda"]);
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("NVIDIA"));
    assert_eq!(fs::read(path).unwrap(), b"original");
    assert_eq!(
        sample.luma(&["-hwaccel", "auto"], 8, 4),
        (0u8..32).collect::<Vec<_>>()
    );
}
