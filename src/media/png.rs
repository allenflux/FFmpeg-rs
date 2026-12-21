// SPDX-License-Identifier: LGPL-2.1-or-later
//! PNG 解交错、调色板展开与 APNG 局部帧合成。只保存当前画布和待显示的帧。
use super::*;
use crate::convert::pixels::Format;
use rff_core::{PixelFormat, Rational};
use rusty_png::{BitDepth, BlendOp, ColorType, DisposeOp, Transformations};

pub(super) fn accepts(job: &Job, fmt: &str) -> bool {
    (checksum::Kind::parse(fmt).is_some() || fmt == "rawvideo")
        && matches!(
            job.input_fmt.as_deref(),
            None | Some("png_pipe" | "apng" | "image2" | "image2pipe")
        )
        && extension(&job.input) == "png"
        && !job.input.to_string_lossy().contains('%')
        && matches!(job.video.as_deref(), None | Some("rawvideo"))
        && job.fps.is_none()
        && job.complex.is_none()
        && matches!(job.video_filter.as_str(), "" | "scale")
}

fn png_name(color: ColorType, depth: BitDepth) -> Result<&'static str> {
    use ColorType::*;
    Ok(match (color, depth) {
        (Rgb, BitDepth::Eight) => "rgb24",
        (Rgba, BitDepth::Eight) => "rgba",
        (Grayscale, BitDepth::Eight) => "gray",
        (GrayscaleAlpha, BitDepth::Eight) => "ya8",
        (Rgb, BitDepth::Sixteen) => "rgb48be",
        (Rgba, BitDepth::Sixteen) => "rgba64be",
        (Grayscale, BitDepth::Sixteen) => "gray16be",
        (GrayscaleAlpha, BitDepth::Sixteen) => "ya16be",
        _ => return Err("不支持的 PNG 颜色类型或位深".into()),
    })
}

// 通过块长确认 IEND，不能在压缩数据中搜索下一个 PNG 签名。
// 只保留当前帧的文件区间，限制解码器的预读，避免吞掉拼接的下一张图。
fn span(file: &mut File, start: u64, end: u64) -> Result<u64> {
    use std::io::SeekFrom;
    file.seek(SeekFrom::Start(start))?;
    let mut buf = [0; 8];
    file.read_exact(&mut buf)?;
    if &buf != b"\x89PNG\r\n\x1a\n" {
        return Err("PNG 签名无效".into());
    }
    let mut pos = start + 8;
    while end.saturating_sub(pos) >= 12 {
        file.seek(SeekFrom::Start(pos))?;
        file.read_exact(&mut buf)?;
        let bytes = u64::from(u32::from_be_bytes(buf[..4].try_into()?));
        pos = pos.checked_add(bytes + 12).ok_or("PNG 分块溢出")?;
        if &buf[4..] == b"IEND" && bytes == 0 && pos <= end {
            file.seek(SeekFrom::Start(start))?;
            return Ok(pos);
        }
    }
    Err("PNG 文件缺少完整的结束块".into())
}

pub(super) fn open(job: &mut Job, fmt: &str) -> Result<(Box<dyn Demuxer>, bool)> {
    let mut file = crate::source::open(&job.input)?;
    let end = file.metadata()?.len();
    let period = animation_period(&mut file);
    let pos = span(&mut file, 0, end)?;
    if pos == end {
        return decode(job, fmt, file.take(pos), period);
    }
    let mut settings = job.picture(job.input.clone());
    settings.input_fmt = job.input_fmt.clone();
    let (mut first, _) = decode(job, fmt, file.try_clone()?.take(pos), period)?;
    let mut stream = first.read_header()?.pop().ok_or("PNG 缺少视频流")?;
    if stream.nb_frames != Some(1) {
        return Err("不支持多张 APNG 动画拼接".into());
    }
    stream.duration = None;
    stream.nb_frames = None;
    Ok((
        Box::new(Pictures {
            file,
            pos,
            end,
            settings,
            fmt: fmt.into(),
            stream,
            pts: 0,
            first: Some(first.read_packet()?),
        }),
        false,
    ))
}

struct Pictures {
    file: File,
    pos: u64,
    end: u64,
    settings: Job,
    fmt: String,
    stream: Stream,
    pts: i64,
    first: Option<Packet>,
}

impl Pictures {
    fn read(&mut self) -> Result<Packet> {
        let next = span(&mut self.file, self.pos, self.end)?;
        let mut job = self.settings.picture(self.settings.input.clone());
        job.input_fmt = self.settings.input_fmt.clone();
        let (mut one, _) = decode(
            &mut job,
            &self.fmt,
            self.file.try_clone()?.take(next - self.pos),
            None,
        )?;
        let s = one.read_header()?.pop().ok_or("PNG 缺少图像")?;
        if s.nb_frames != Some(1)
            || (s.width, s.height, s.pixel_format)
                != (
                    self.stream.width,
                    self.stream.height,
                    self.stream.pixel_format,
                )
        {
            return Err("PNG 序列的尺寸或像素格式发生变化".into());
        }
        self.pos = next;
        Ok(one.read_packet()?)
    }
}

impl Demuxer for Pictures {
    fn read_header(&mut self) -> rff_core::Result<Vec<Stream>> {
        Ok(vec![self.stream.clone()])
    }
    fn read_packet(&mut self) -> rff_core::Result<Packet> {
        let mut packet = if let Some(p) = self.first.take() {
            p
        } else if self.pos >= self.end {
            return Err(Error::Eof);
        } else {
            self.read().map_err(|e| Error::invalid(e.to_string()))?
        };
        packet.pts = Some(self.pts);
        packet.dts = packet.pts;
        self.pts += 1;
        Ok(packet)
    }
}

fn decode(
    job: &mut Job,
    fmt: &str,
    file: io::Take<File>,
    period: Option<Rational>,
) -> Result<(Box<dyn Demuxer>, bool)> {
    let limit = (limits::memory_bytes() / 12).min(job.access.alloc.unwrap_or(usize::MAX));
    let mut decoder = rusty_png::Decoder::new_with_limits(
        BufReader::new(file),
        rusty_png::Limits { bytes: limit },
    );
    decoder.set_transformations(Transformations::EXPAND);
    decoder.set_ignore_text_chunk(true);
    decoder.set_ignore_iccp_chunk(true);
    let header = decoder.read_header_info()?;
    let (w, h) = (header.width, header.height);
    job.access.dimensions(w, h)?;
    let size = (w as usize, h as usize);
    if w == 0 || h == 0 || u64::from(w) * u64::from(h) > limit as u64 / 4 {
        return Err("PNG 画布超过内存预算".into());
    }
    let mut reader = decoder.read_info()?;
    let info = reader.info();
    let sar = info
        .pixel_dims
        .filter(|s| s.xppu > 0 && s.yppu > 0)
        .map(|s| (s.yppu, s.xppu));
    let animated = info.animation_control.is_some();
    job.access
        .format(
            job.input_fmt
                .as_deref()
                .unwrap_or(if animated { "apng" } else { "png_pipe" }),
        )?;
    let (color, depth) = reader.output_color_type();
    let name = png_name(color, depth)?;
    let bytes = reader.output_buffer_size();
    if bytes > limit {
        return Err("PNG 帧过大".into());
    }
    job.access.allocation(bytes)?;
    let mut raw = vec![0; bytes];
    let Some(control) = info.animation_control else {
        reader.next_frame(&mut raw)?;
        reader.finish()?;
        // 像素转换会经过 scale，输出 SAR 应约分。直接交付原像素则保留 pHYs。
        let sar = if job
            .output_pixel_format
            .as_deref()
            .is_some_and(|dst| dst != name)
        {
            sar.map(|(n, d)| {
                let g = crate::av_gcd(i64::from(n), i64::from(d)) as u32;
                (n / g, d / g)
            })
        } else {
            sar
        };
        return still::output(job, fmt, size, name, raw, sar);
    };
    if control.num_frames == 0
        || depth != BitDepth::Eight
        || job
            .output_pixel_format
            .as_deref()
            .is_some_and(|s| s != "rgba")
    {
        return Err("APNG 当前只支持 8 位分量的 RGBA 合成输出".into());
    }
    // 无 fcTL 的默认图像仅供不支持动画的查看器使用。
    if info.frame_control.is_none() {
        reader.next_frame(&mut raw)?;
    }
    let mut stream = Stream::new(0, CodecId::RawVideo);
    stream.time_base = period.unwrap_or(Rational::new(1, 100_000));
    stream.width = w;
    stream.height = h;
    stream.pixel_aspect = sar;
    stream.pixel_format = PixelFormat::from_name("rgba");
    let bytes = Format::parse("rgba")?.bytes(size)?;
    job.access.allocation(bytes)?;
    let mut png = Frames {
        reader,
        raw,
        canvas: vec![0; bytes],
        stream,
        remaining: control.num_frames,
        pts: 0,
        first: None,
    };
    let frame = png.next()?;
    png.first = Some(frame);
    job.video = Some("copy".into());
    job.video_filter.clear();
    job.output_pixel_format = Some("rgba".into());
    Ok((Box::new(png), false))
}

struct Frames {
    reader: rusty_png::Reader<BufReader<io::Take<File>>>,
    raw: Vec<u8>,
    canvas: Vec<u8>,
    stream: Stream,
    remaining: u32,
    pts: i64,
    first: Option<Packet>,
}

fn over(fg: &mut [u8], bg: &[u8]) {
    let a = u32::from(fg[3]);
    if a == 255 {
        return;
    }
    if a == 0 {
        fg.copy_from_slice(bg);
        return;
    }
    let b = u32::from(bg[3]);
    let round = |x: u32| ((x + 128) * 257) >> 16;
    let alpha = a + round((255 - a) * b);
    for i in 0..3 {
        let x = a * u32::from(fg[i]);
        let y = (255 - a) * u32::from(bg[i]);
        fg[i] = if b == 255 {
            round(x + y)
        } else {
            (255 * x + b * y) / (255 * alpha)
        } as u8;
    }
    fg[3] = alpha as u8;
}

fn ticks(n: u16, d: u16) -> i64 {
    let (n, d) = if n == 0 {
        (1, 15)
    } else {
        (i64::from(n), if d == 0 { 100 } else { i64::from(d) })
    };
    (100_000 * n + d / 2) / d
}

// APNG 以十万分之一秒计时。仅读取有限数量的帧控制块来推断输出时基，
// 不展开附加数据或保存画面。解码器随后独立验证分块顺序、校验和及矩形。
fn animation_period(file: &mut File) -> Option<Rational> {
    use std::io::SeekFrom;
    let mut stamps = Vec::new();
    let mut time = 0;
    let mut pos = 8;
    for _ in 0..512 {
        file.seek(SeekFrom::Start(pos)).ok()?;
        let mut header = [0; 8];
        file.read_exact(&mut header).ok()?;
        let len = u32::from_be_bytes(header[..4].try_into().ok()?);
        match &header[4..] {
            b"IDAT" if stamps.is_empty() => break,
            b"IEND" => break,
            b"fcTL" if len == 26 => {
                let mut info = [0; 26];
                file.read_exact(&mut info).ok()?;
                stamps.push(time);
                time += ticks(
                    u16::from_be_bytes([info[20], info[21]]),
                    u16::from_be_bytes([info[22], info[23]]),
                );
                if stamps.len() >= 64 {
                    break;
                }
            }
            _ => (),
        }
        pos = pos.checked_add(u64::from(len) + 12)?;
    }
    let tb = Rational::new(1, 100_000);
    if stamps.is_empty() || time <= 0 {
        return None;
    }
    let period = webm::estimate(&stamps, tb).or_else(|| {
        let count = stamps.len() as i64;
        let g = crate::av_gcd(time, count * 100_000);
        Some(Rational::new(
            (time / g).try_into().ok()?,
            (count * 100_000 / g) as i32,
        ))
    })?;
    // 如果不能精确表达各帧间隔，沿用原始时基，防止累积舍入偏差。
    let den = i64::from(period.num) * 100_000;
    stamps.push(time);
    stamps
        .iter()
        .all(|t| t * i64::from(period.den) % den == 0)
        .then_some(period)
}

impl Frames {
    fn next(&mut self) -> Result<Packet> {
        let decoded = self.reader.next_frame(&mut self.raw)?;
        let f = self
            .reader
            .info()
            .frame_control
            .ok_or("缺少 APNG 帧控制信息")?;
        let stream = &mut self.stream;
        if f.width != decoded.width
            || f.height != decoded.height
            || f.x_offset
                .checked_add(f.width)
                .is_none_or(|v| v > stream.width)
            || f.y_offset
                .checked_add(f.height)
                .is_none_or(|v| v > stream.height)
        {
            return Err("APNG 帧矩形超出画布".into());
        }
        let mut visible = self.canvas.clone();
        let step = decoded.color_type.samples();
        let w = f.width as usize;
        let stride = stream.width as usize * 4;
        for y in 0..f.height as usize {
            let start = (f.y_offset as usize + y) * stride + 4 * f.x_offset as usize;
            let row = &mut visible[start..start + 4 * w];
            let src = &self.raw[decoded.line_size * y..decoded.line_size * (y + 1)];
            for (pixel, source) in row
                .as_chunks_mut::<4>()
                .0
                .iter_mut()
                .zip(src.chunks_exact(step))
            {
                let mut color = match *source {
                    [r, g, b, a] => [r, g, b, a],
                    [r, g, b] => [r, g, b, 255],
                    [v, a] => [v, v, v, a],
                    [v] => [v, v, v, 255],
                    _ => return Err("APNG 通道数错误".into()),
                };
                if f.blend_op == BlendOp::Over {
                    over(&mut color, pixel);
                }
                pixel.copy_from_slice(&color);
            }
            let canvas = &mut self.canvas[start..start + 4 * w];
            match f.dispose_op {
                DisposeOp::None => canvas.copy_from_slice(row),
                DisposeOp::Background => canvas.fill(0),
                DisposeOp::Previous => (),
            }
        }
        let duration = ticks(f.delay_num, f.delay_den);
        let mut packet = Packet::from_data(0, visible);
        packet.time_base = stream.time_base;
        let den = 100_000 * i64::from(stream.time_base.num);
        let stamp = |v: i64| crate::av_rescale(v, i64::from(stream.time_base.den), den);
        packet.pts = Some(stamp(self.pts));
        packet.dts = packet.pts;
        packet.duration = stamp(self.pts + duration) - stamp(self.pts);
        self.pts += duration;
        packet.flags.keyframe = true;
        self.remaining -= 1;
        if self.remaining == 0 {
            self.reader.finish()?;
        }
        Ok(packet)
    }
}

impl Demuxer for Frames {
    fn read_header(&mut self) -> rff_core::Result<Vec<Stream>> {
        Ok(vec![self.stream.clone()])
    }
    fn read_packet(&mut self) -> rff_core::Result<Packet> {
        if let Some(p) = self.first.take() {
            return Ok(p);
        }
        if self.remaining == 0 {
            return Err(Error::Eof);
        }
        self.next().map_err(|e| Error::invalid(e.to_string()))
    }
}
