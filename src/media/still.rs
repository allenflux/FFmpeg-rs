//! 单图以一帧原始像素进入公共输出路径，沿用命令行的帧率和像素格式。
use super::*;
use crate::convert::pixels::{Format, Image};
use rff_core::{PixelFormat, Rational};

mod raster;

pub(super) fn detect(job: &Job) -> Option<&'static str> {
    let forced = job.input_fmt.as_deref();
    let ext = extension(&job.input);
    let formats: &[(&str, &[&str])] = &[
        ("exr_pipe", &["exr"]),
        ("dds_pipe", &["dds"]),
        ("psd_pipe", &["psd"]),
        ("sgi_pipe", &["sgi", "bw"]),
        ("sunrast_pipe", &["ras", "sun", "sunras"]),
        ("targa_pipe", &["tga"]),
        ("bmp_pipe", &["bmp", "dib"]),
    ];
    formats
        .iter()
        .find(|(name, exts)| match forced {
            None | Some("image2") => exts.contains(&ext.as_str()),
            Some(v) => *name == v,
        })
        .map(|(name, _)| *name)
}

pub(super) fn open(job: &mut Job, fmt: &str, kind: &str) -> Result<(Box<dyn Demuxer>, bool)> {
    job.access
        .format(job.input_fmt.as_deref().unwrap_or(if kind == "targa_pipe" {
            "image2"
        } else {
            kind
        }))?;
    job.access.count(1)?;
    if job.video.as_deref() == Some("copy") {
        return Err("暂不支持单图原始包流复制".into());
    }
    match kind {
        "dds_pipe" => dds::open(job, fmt),
        "exr_pipe" => openexr::open(job, fmt),
        "psd_pipe" => psd::open(job, fmt),
        _ => raster::open(job, fmt, kind),
    }
}

struct Picture(Stream, Option<Vec<u8>>);

impl Demuxer for Picture {
    fn read_header(&mut self) -> rff_core::Result<Vec<Stream>> {
        Ok(vec![self.0.clone()])
    }
    fn read_packet(&mut self) -> rff_core::Result<Packet> {
        let mut p = Packet::from_data(0, self.1.take().ok_or(Error::Eof)?);
        p.pts = Some(0);
        p.dts = Some(0);
        p.flags.keyframe = true;
        p.duration = 1;
        p.time_base = self.0.time_base;
        Ok(p)
    }
}

pub(super) fn output(
    job: &mut Job,
    fmt: &str,
    (w, h): (usize, usize),
    mut name: &str,
    mut data: Vec<u8>,
    sar: Option<(u32, u32)>,
) -> Result<(Box<dyn Demuxer>, bool)> {
    if (fmt == "rawvideo" || checksum::Kind::parse(fmt).is_some())
        && matches!(job.video.as_deref(), None | Some("rawvideo"))
    {
        if !matches!(job.video_filter.as_str(), "" | "scale")
            || job.fps.is_some()
            || job.complex.is_some()
        {
            return Err("单图原始输出暂不支持该滤镜".into());
        }
        if let Some(dst) = job
            .output_pixel_format
            .as_deref()
            .filter(|&dst| dst != name)
        {
            if name == "pal8" {
                let (indices, palette) = data.split_at(w * h);
                job.access.allocation(w * h * 4)?;
                let mut rgba = Vec::with_capacity(w * h * 4);
                for &i in indices {
                    let i = i as usize * 4;
                    let pixel = palette.get(i..i + 4).ok_or("调色板越界")?;
                    rgba.extend_from_slice(&[pixel[2], pixel[1], pixel[0], pixel[3]]);
                }
                data = rgba;
                name = "rgba";
            }
            let out = Format::parse(dst)?;
            // 每个颜色分量使用 u16 工作平面，单色位图的打包长度更小。
            job.access.allocation(w * h * 2)?;
            job.access.allocation(out.bytes((w, h))?)?;
            data = Image::read(Format::parse(name)?, (w, h), &data)?
                .scale(out, (w, h), true, true)?
                .pack()?;
            name = out.name();
        }
        job.video = Some("copy".into());
        job.video_filter.clear();
    }
    let mut s = Stream::new(0, CodecId::RawVideo);
    s.pixel_aspect = sar;
    s.width = w as u32;
    s.height = h as u32;
    s.pixel_format = PixelFormat::from_name(name);
    let (num, den) = job.raw.fps.unwrap_or((25, 1));
    s.time_base = Rational::new(den, num);
    s.duration = Some(1);
    s.nb_frames = Some(1);
    Ok((Box::new(Picture(s, Some(data))), false))
}
