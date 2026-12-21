// SPDX-License-Identifier: LGPL-2.1-or-later
//! 逐帧读写 YUV4MPEG2。复用裸像素的尺寸检查、格式转换和时间轴。
use super::*;
use crate::convert::pixels::{Format, Size};
use std::io::BufRead;

pub(super) fn reading(job: &Job) -> bool {
    match job.input_fmt.as_deref() {
        Some("yuv4mpegpipe") => true,
        None => extension(&job.input) == "y4m",
        _ => false,
    }
}

pub(super) fn writing(job: &Job) -> bool {
    (job.raw.pgmyuv || matches!(job.input_fmt.as_deref(), Some("rawvideo" | "lavfi")))
        && match job.output_fmt.as_deref() {
            Some("yuv4mpegpipe") => true,
            None => extension(&job.output) == "y4m",
            _ => false,
        }
}

// 只接受明确的采样布局。不能把 420p10 当作单字节 420 读入。
const COLORS: &[(&str, &str)] = &[
    ("420jpeg", "yuv420p"),
    ("420", "yuv420p"),
    ("420mpeg2", "yuv420p"),
    ("420paldv", "yuv420p"),
    ("422", "yuv422p"),
    ("444", "yuv444p"),
    ("411", "yuv411p"),
    ("mono", "gray"),
    ("420p10", "yuv420p10le"),
    ("422p10", "yuv422p10le"),
    ("444p10", "yuv444p10le"),
    ("420p12", "yuv420p12le"),
    ("422p12", "yuv422p12le"),
    ("444p12", "yuv444p12le"),
    ("420p16", "yuv420p16le"),
    ("422p16", "yuv422p16le"),
    ("444p16", "yuv444p16le"),
    ("mono10", "gray10le"),
    ("mono12", "gray12le"),
    ("mono16", "gray16le"),
];

pub(super) struct Reader {
    input: BufReader<File>,
    bytes: usize,
    pub size: Size,
    pub fmt: Format,
    pub rate: (i32, i32),
    pub aspect: Option<(u32, u32)>,
}

fn line(input: &mut BufReader<File>, limit: u64) -> rff_core::Result<String> {
    let mut data = String::new();
    if input.take(limit).read_line(&mut data)? == 0 {
        return Err(Error::Eof);
    }
    if !data.ends_with('\n') {
        return Err(Error::invalid("Y4M 头部过长或被截断"));
    }
    Ok(data)
}

impl Reader {
    pub fn open(job: &Job) -> Result<Self> {
        job.access.format("yuv4mpegpipe")?;
        let mut input = BufReader::new(crate::source::open(&job.input)?);
        let header = line(&mut input, 16384)?;
        let mut fields = header.split_ascii_whitespace();
        if fields.next() != Some("YUV4MPEG2") {
            return Err("Y4M 签名错误".into());
        }
        let (mut w, mut h) = (0u32, 0u32);
        let mut rate = (25, 1);
        let mut aspect = None;
        let mut tag = "420";
        for field in fields {
            if let Some(value) = field.strip_prefix('W') {
                w = value.parse()?;
            } else if let Some(value) = field.strip_prefix('H') {
                h = value.parse()?;
            } else if let Some(value) = field.strip_prefix('F') {
                let (n, d) = value.split_once(':').ok_or("无效的 Y4M 帧率")?;
                if value != "0:0" {
                    rate = (n.parse()?, d.parse()?);
                }
            } else if let Some(value) = field.strip_prefix('A') {
                let (n, d) = value.split_once(':').ok_or("无效的 Y4M 像素比例")?;
                let (n, d) = (n.parse::<u32>()?, d.parse::<u32>()?);
                if n > 0 && d > 0 {
                    aspect = Some((n, d));
                }
            } else if let Some(value) = field.strip_prefix('C') {
                tag = value;
            }
        }
        if w == 0 || h == 0 || rate.0 <= 0 || rate.1 <= 0 {
            return Err("无效的 Y4M 尺寸或帧率".into());
        }
        job.access.dimensions(w, h)?;
        let size = (w as usize, h as usize);
        let name = COLORS
            .iter()
            .find(|p| p.0 == tag)
            .ok_or("不支持的 Y4M 色度")?
            .1;
        let fmt = Format::parse(name)?;
        let bytes = fmt.bytes(size)?;
        job.access.allocation(bytes)?;
        if bytes > limits::memory_bytes() / 6 {
            return Err("Y4M 输入超过内存预算".into());
        }
        Ok(Self {
            input,
            bytes,
            size,
            fmt,
            rate,
            aspect,
        })
    }

    pub fn frame(&mut self) -> rff_core::Result<Vec<u8>> {
        if line(&mut self.input, 4096)?.split_ascii_whitespace().next() != Some("FRAME") {
            return Err(Error::invalid("Y4M 帧头错误"));
        }
        let mut data = vec![0; self.bytes];
        self.input.read_exact(&mut data)?;
        Ok(data)
    }
}

pub(super) fn write(mut job: Job) -> Result<()> {
    if !matches!(
        job.video.as_deref(),
        None | Some("wrapped_avframe" | "rawvideo")
    ) || job.video_bsf.is_some()
        || job.start != 0.0
        || job.file_size.is_some()
        || job.vopts.get("compression").is_some()
        || job.input == job.output
    {
        return Err("Y4M 不支持指定的输出选项".into());
    }
    if let Some(q) = job.vopts.get("qscale")
        && !q.parse::<f64>()?.is_finite()
    {
        return Err("无效的量化参数".into());
    }
    let (mut reader, _) = pixels::open(&mut job, "rawvideo")?;
    let streams = reader.read_header()?;
    job.access.header(&streams)?;
    if job.selected(&streams, false)? != [0] {
        return Err("Y4M 需要单个视频流".into());
    }
    let s = &streams[0];
    let name = job.output_pixel_format.as_deref().ok_or("缺少像素格式")?;
    let tag = COLORS
        .iter()
        .find(|p| p.1 == name)
        .ok_or("不支持的 Y4M 像素布局")?
        .0;
    let (w, h) = (s.width, s.height);
    let bytes = Format::parse(name)?.bytes((w as usize, h as usize))?;
    job.access.allocation(bytes)?;
    let (n, d) = (s.time_base.den, s.time_base.num);
    let (a, b) = s.pixel_aspect.unwrap_or_default();
    let (stage, mut out) = Staging::open(&job)?;
    write!(out, "YUV4MPEG2 W{w} H{h} F{n}:{d} Ip A{a}:{b} C{tag}")?;
    if !tag.starts_with("mono") {
        write!(out, " XYSCSS={}", tag.to_ascii_uppercase())?;
    }
    let gray_conversion = tag.starts_with("mono")
        && job
            .raw
            .layout
            .is_some_and(|v| !v.name().starts_with("gray"));
    if job.raw.pgmyuv || job.input_fmt.as_deref() == Some("lavfi") || gray_conversion {
        write!(
            out,
            " XCOLORRANGE={}",
            if tag.starts_with("mono") {
                "FULL"
            } else {
                "LIMITED"
            }
        )?;
    }
    writeln!(out)?;
    let count = job.end.map_or(u64::MAX, |end| {
        (end * f64::from(n) / f64::from(d)).ceil() as u64
    });
    for _ in 0..job.max_frames.unwrap_or(u64::MAX).min(count) {
        let pkt = match reader.read_packet() {
            Err(Error::Eof) => break,
            result => result?,
        };
        if pkt.data.len() != bytes {
            return Err("Y4M 帧长错误".into());
        }
        out.write_all(b"FRAME\n")?;
        out.write_all(&pkt.data)?;
    }
    stage.publish(&job, out)
}
