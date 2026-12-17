// SPDX-License-Identifier: LGPL-2.1-or-later
//! 把测试信号、PGMYUV 序列和裸图像按给定采样率送入现有的分发、校验和封装路径。
use super::*;
use crate::convert::pixels::{Format, Image, Size};
use rff_core::Rational;
mod cadence;
use cadence::Cadence;

fn kernel(name: &str) -> bool {
    matches!(
        name,
        "convolution" | "prewitt" | "roberts" | "sobel" | "scharr" | "kirsch"
    )
}

pub(crate) fn signal(spec: &str) -> bool {
    matches!(
        spec.split(['=', ',']).next(),
        Some("rgbtestsrc" | "yuvtestsrc" | "testsrc2" | "nullsrc")
    )
}

pub(super) fn accepts(job: &Job, fmt: &str) -> bool {
    if job.input_fmt.as_deref() == Some("lavfi") && signal(&job.input.to_string_lossy()) {
        return true;
    }
    if (fmt != "nut" && checksum::Kind::parse(fmt).is_none())
        || !matches!(job.video.as_deref(), None | Some("rawvideo"))
    {
        return false;
    }
    match job.input_fmt.as_deref() {
        Some("image2") | None => job.raw.pgmyuv,
        Some("rawvideo") => {
            job.raw.layout.is_some()
                && (job.raw.format.is_none()
                    || job.output_pixel_format.is_some()
                    || fmt == "nut"
                    || job.video_filter.contains("pixdesctest"))
                && job.video_filter.split(',').all(|f| {
                    matches!(f, "" | "scale" | "pixdesctest")
                        || f.starts_with("removegrain=")
                        || f.starts_with("fillborders=")
                        || kernel(f.split('=').next().unwrap_or_default())
                        || f.starts_with("geq=")
                        || matches!(f, "swapuv" | "swapuv=")
                        || f.starts_with("scale=")
                        || f.starts_with("format=")
                })
        }
        _ => false,
    }
}

enum Input {
    Pattern(Cadence, Option<usize>),
    Signal(Vec<u8>),
    Raw(File, usize),
    Sequence(String, Option<Vec<u8>>, usize),
}
struct Pixels {
    stream: Stream,
    input: Input,
    pts: i64,
    src: Format,
    size: Size,
    steps: Vec<Step>,
}
enum Step {
    Scale(Format, Size, bool, bool),
    PixDesc(Format, Size),
    SwapUv,
    RemoveGrain(crate::filtergraph::grain::Grain),
    FillBorders(crate::convert::pixels::FillBorders),
    Geq(crate::convert::pixels::Geq),
    Kernel(Box<crate::convert::pixels::Kernel>),
}

fn dimensions(value: &str) -> Result<Size> {
    let (w, h) = crate::avformat::video_size(&value.replace(':', "x")).ok_or("无效的视频尺寸")?;
    Ok((w.try_into()?, h.try_into()?))
}

fn flags(text: &str) -> Result<()> {
    for flag in text.trim_start_matches('+').split('+') {
        if !matches!(flag, "accurate_rnd" | "bitexact" | "bicubic") {
            return Err(format!("不支持的缩放标志 {flag}").into());
        }
    }
    Ok(())
}

fn chain(
    spec: &str,
    mut fmt: Format,
    mut size: Size,
    steps: &mut Vec<Step>,
) -> Result<(Format, Size)> {
    let mut ordered = true;
    let mut pending = false;
    for filter in spec.split(',').filter(|v| !v.is_empty()) {
        if steps.len() >= 32 {
            return Err("像素滤镜过多".into());
        }
        let (name, args) = filter.split_once('=').unwrap_or((filter, ""));
        if kernel(name)
            || matches!(
                name,
                "pixdesctest" | "swapuv" | "removegrain" | "fillborders" | "geq" | "null" | "copy"
            )
        {
            if pending {
                steps.push(Step::Scale(fmt, size, ordered, true));
                ordered = true;
                pending = false;
            }
            match (name, args) {
                (name, opts) if kernel(name) => steps.push(Step::Kernel(Box::new(
                    crate::convert::pixels::Kernel::parse(name, opts)?,
                ))),
                ("pixdesctest", "") => steps.push(Step::PixDesc(fmt, size)),
                ("swapuv", "") => steps.push(Step::SwapUv),
                ("geq", opts) => {
                    steps.push(Step::Geq(crate::convert::pixels::Geq::parse(opts, fmt)?))
                }
                ("fillborders", opts) => steps.push(Step::FillBorders(
                    crate::convert::pixels::FillBorders::parse(opts)?,
                )),
                ("removegrain", opts) => steps.push(Step::RemoveGrain(
                    crate::filtergraph::grain::Grain::parse(opts)?,
                )),
                ("null" | "copy", "") => (),
                _ => return Err("无效的像素滤镜参数".into()),
            }
        } else if let Some(name) = filter.strip_prefix("format=") {
            fmt = Format::parse(name.strip_prefix("pix_fmts=").unwrap_or(name))?;
            steps.push(Step::Scale(fmt, size, ordered, true));
            ordered = true;
            pending = false;
        } else if filter == "scale" || filter.starts_with("scale=") {
            if pending {
                steps.push(Step::Scale(fmt, size, ordered, true));
            }
            ordered = true;
            pending = true;
            let mut args = filter
                .strip_prefix("scale=")
                .unwrap_or_default()
                .split(':')
                .peekable();
            if args
                .peek()
                .is_some_and(|v| !v.contains('=') && !v.is_empty())
            {
                let w = args.next().ok_or("缺少宽度")?;
                let h = args.next().ok_or("缺少高度")?;
                size = dimensions(&format!("{w}x{h}"))?;
            }
            for v in args {
                match v {
                    "" | "sws_dither=auto" => (),
                    "sws_dither=none" => ordered = false,
                    _ if v.starts_with("flags=") => flags(&v[6..])?,
                    _ => return Err(format!("未实现的缩放参数 {v}").into()),
                }
            }
        } else {
            return Err(format!("未实现的裸像素滤镜 {filter}").into());
        }
    }
    if pending {
        steps.push(Step::Scale(fmt, size, ordered, true));
    }
    Ok((fmt, size))
}

fn transform(mut image: Image, steps: &mut [Step], index: i64, time: f64) -> Result<Vec<u8>> {
    for step in steps {
        image = match *step {
            Step::Scale(fmt, size, dither, accurate) => image.scale(fmt, size, dither, accurate)?,
            // 通过实际的步长和分量位移往返读写，检测半平面、字节序和共享字的描述。
            Step::PixDesc(fmt, size) => Image::read(fmt, size, &image.pack()?)?,
            Step::SwapUv => image.swap_uv()?,
            Step::Kernel(ref filter) => image.kernel(filter)?,
            Step::Geq(ref mut filter) => image.geq(filter, index, time)?,
            Step::FillBorders(fill) => image.fill_borders(fill)?,
            Step::RemoveGrain(grain) => image.remove_grain(grain)?,
        };
    }
    image.pack()
}

fn path(template: &str, n: usize) -> Result<PathBuf> {
    if let Some((a, b)) = template.split_once('%') {
        let (width, end) = b.split_once('d').ok_or("图像序列需使用 %d 或 %0Nd")?;
        let width = if width.is_empty() {
            0
        } else {
            width.parse::<usize>()?
        };
        if width > 12 || end.contains('%') {
            return Err("无效的图片序列编号".into());
        }
        Ok(format!("{a}{n:0width$}{end}").into())
    } else {
        Ok(template.into())
    }
}

fn pgm(file: File) -> Result<(Size, Vec<u8>)> {
    use std::io::BufRead;
    let mut reader = BufReader::new(file);
    let mut header = String::new();
    let mut fields = Vec::new();
    let mut remaining = 65536usize;
    while fields.len() < 4 {
        header.clear();
        if reader.by_ref().take(4097).read_line(&mut header)? == 0 || header.len() > 4096 {
            return Err("无效的 PGM 头部".into());
        }
        remaining = remaining.checked_sub(header.len()).ok_or("PGM 头部过长")?;
        fields.extend(
            header
                .split('#')
                .next()
                .unwrap_or_default()
                .split_whitespace()
                .map(str::to_owned),
        );
    }
    let w = fields[1].parse::<usize>()?;
    let rows = fields[2].parse::<usize>()?;
    if fields.len() != 4
        || fields[0] != "P5"
        || fields[3] != "255"
        || !rows.is_multiple_of(3)
        || !w.is_multiple_of(2)
    {
        return Err("需要 8 位、偶数尺寸的 PGMYUV".into());
    }
    let size = (w, rows / 3 * 2);
    let mut data = vec![0; Format::parse("yuv420p")?.bytes(size)?];
    let (y, uv) = data.split_at_mut(w * size.1);
    reader.read_exact(y)?;
    let (u, v) = uv.split_at_mut(y.len() / 4);
    for (a, b) in u.chunks_exact_mut(w / 2).zip(v.chunks_exact_mut(w / 2)) {
        reader.read_exact(a)?;
        reader.read_exact(b)?;
    }
    Ok((size, data))
}

pub(super) fn open(job: &mut Job, fmt: &str) -> Result<(Box<dyn Demuxer>, bool)> {
    if job.complex.is_some() || job.extra_input.is_some() || job.fps.is_some() {
        return Err("裸像素图暂不支持多输入或改变帧率".into());
    }
    if let Some(s) = &job.sws_flags {
        flags(s)?;
    }
    let mut fps = job.raw.fps.unwrap_or((25, 1));
    let mut duration = None;
    let mut count = None;
    let mut steps = vec![];
    let mut input = None;
    let (src, size, mut dst, mut dims) = match job.input_fmt.as_deref() {
        Some("lavfi") => {
            let spec = job.input.to_str().ok_or("无效的信号源")?;
            let combined;
            let spec = if !job.video_filter.is_empty()
                && matches!(spec.split(['=', ',']).next(), Some("testsrc2" | "nullsrc"))
            {
                combined = format!("{spec},{}", job.video_filter);
                job.video_filter.clear();
                &combined
            } else {
                spec
            };
            let mut filters = spec.split(',');
            let head = filters.next().ok_or("缺少信号源")?;
            let rgb = head.starts_with("rgb");
            let mut size = (320, 240);
            for field in head.split_once('=').map_or("", |v| v.1).split(':') {
                match field.split_once('=') {
                    Some(("s" | "size", v)) => size = dimensions(v)?,
                    Some(("r" | "rate", v)) => fps = crate::options::frame_rate(v)?,
                    Some(("d" | "duration", v)) => duration = Some(crate::options::seconds(v)?),
                    None if field.is_empty() => (),
                    None => size = dimensions(field)?,
                    _ => return Err(format!("未实现的信号源参数 {field}").into()),
                }
            }
            let mut rest = filters.peekable();
            let null = head.split('=').next() == Some("nullsrc");
            if null || head.split('=').next() == Some("testsrc2") {
                let size = if null {
                    size
                } else {
                    (size.0 & !1, size.1 & !1)
                };
                let mut src = Format::parse("yuv420p")?;
                if null && let Some(name) = rest.peek().and_then(|f| f.strip_prefix("format=")) {
                    src = Format::parse(name.strip_prefix("pix_fmts=").unwrap_or(name))?;
                    rest.next();
                }
                job.access
                    .dimensions(size.0.try_into()?, size.1.try_into()?)?;
                let bytes = src.bytes(size)?;
                job.access.allocation(bytes)?;
                let cadence = Cadence::parse(fps, duration, job, &mut rest)?;
                count = Some(cadence.length.try_into()?);
                fps = cadence.rate;
                input = Some(Input::Pattern(cadence, null.then_some(bytes)));
                let (fmt, dims) =
                    chain(&rest.collect::<Vec<_>>().join(","), src, size, &mut steps)?;
                (src, size, fmt, dims)
            } else {
                let default = Format::parse(if rgb { "rgb24" } else { "yuv444p" })?;
                let mut src = default;
                // 未指定中间格式时，信号源与输出直接协商分量精度和透明度。
                if rest.peek().is_none()
                    && job.video_filter.is_empty()
                    && let Some(selected) = job
                        .output_pixel_format
                        .as_deref()
                        .map(Format::parse)
                        .transpose()?
                    && selected.rgb() == rgb
                    && Image::can_generate(selected)
                {
                    src = selected;
                }
                if let Some(name) = rest.peek().and_then(|f| f.strip_prefix("format=")) {
                    let selected = Format::parse(name.strip_prefix("pix_fmts=").unwrap_or(name))?;
                    if selected.rgb() == rgb && Image::can_generate(selected) {
                        src = selected;
                        rest.next();
                    }
                }
                let (fmt, dims) =
                    chain(&rest.collect::<Vec<_>>().join(","), src, size, &mut steps)?;
                (src, size, fmt, dims)
            }
        }
        Some("image2") | None if job.raw.pgmyuv => {
            let template = job.input.to_str().ok_or("无效的图片路径")?;
            let n = (0..5)
                .find(|&n| path(template, n).is_ok_and(|p| p.is_file()))
                .ok_or("未找到输入图片")?;
            let (size, first) = pgm(File::open(path(template, n)?)?)?;
            let src = Format::parse("yuv420p")?;
            input = Some(Input::Sequence(template.into(), Some(first), n + 1));
            (src, size, src, size)
        }
        _ => {
            let fmt = job.raw.layout.ok_or("缺少裸视频像素格式")?;
            let (w, h) = job.raw.size.ok_or("缺少裸视频尺寸")?;
            let size = (w as usize, h as usize);
            let bytes = fmt.bytes(size)?;
            let file = crate::source::open(&job.input)?;
            let len = file.metadata()?.len();
            // 默认按完整帧计数。只有首帧就不完整时，解码失败率超出原版阈值。
            if len > 0 && len < bytes as u64 {
                return Err(CliFailure(69, "裸输入首帧残缺").into());
            }
            if !len.is_multiple_of(bytes as u64) && !job.quiet {
                eprintln!("裸输入末尾的残缺帧已丢弃");
            }
            count = Some(len / bytes as u64);
            input = Some(Input::Raw(file, bytes));
            (fmt, size, fmt, size)
        }
    };
    let output = job
        .output_pixel_format
        .as_deref()
        .map(Format::parse)
        .transpose()?;
    if let Some(s) = job
        .video_filter
        .strip_prefix("scale=")
        .filter(|s| !s.contains([',', '=']))
    {
        dims = dimensions(s)?;
    } else {
        (dst, dims) = chain(&job.video_filter, dst, dims, &mut steps)?;
    }
    dst = output.unwrap_or(dst);
    dst.bytes(dims)?;
    steps.push(Step::Scale(
        dst,
        dims,
        true,
        job.sws_flags
            .as_deref()
            .is_some_and(|s| s.contains("accurate_rnd")),
    ));
    let input = if let Some(input) = input {
        input
    } else {
        let frames = |s: f64| (s * fps.0 as f64 / fps.1 as f64).ceil() as u64;
        count = duration
            .or(job.end)
            .map(frames)
            .or_else(|| job.max_frames.map(|n| n.saturating_add(frames(job.start))));
        if count.is_none() {
            return Err("测试信号源需要指定时长或帧数".into());
        }
        // 和原版的 draw_once 一样，静态测试图只生成一次，每帧重新赋予时间戳。
        if steps.iter().any(|step| matches!(step, Step::Geq(_))) {
            return Err("静态色条暂不支持逐帧表达式".into());
        }
        Input::Signal(transform(Image::bars(src, size)?, &mut steps, 0, 0.)?)
    };
    let mut stream = Stream::new(0, CodecId::RawVideo);
    stream.width = dims.0 as u32;
    stream.height = dims.1 as u32;
    stream.time_base = Rational::new(fps.1, fps.0);
    stream.nb_frames = count;
    stream.duration = count.map(i64::try_from).transpose()?;
    stream.pixel_format = rff_core::PixelFormat::from_name(dst.name());
    job.output_pixel_format = Some(dst.name().to_owned());
    if matches!(input, Input::Signal(_) | Input::Pattern(..)) {
        stream.pixel_aspect = Some((1, 1));
    }
    job.video_filter.clear();
    if matches!(job.video.as_deref(), None | Some("rawvideo"))
        && (fmt == "nut" || checksum::Kind::parse(fmt).is_some())
    {
        job.video = Some("copy".into());
    }
    Ok((
        Box::new(Pixels {
            stream,
            input,
            pts: 0,
            src,
            size,
            steps,
        }),
        false,
    ))
}

impl Demuxer for Pixels {
    fn read_header(&mut self) -> rff_core::Result<Vec<Stream>> {
        Ok(vec![self.stream.clone()])
    }
    fn read_packet(&mut self) -> rff_core::Result<Packet> {
        if self.stream.duration.is_some_and(|n| self.pts >= n) {
            return Err(Error::Eof);
        }
        let mut pts = self.pts;
        let raw = match &mut self.input {
            Input::Pattern(cadence, blank) => {
                pts += cadence.first;
                let index = cadence
                    .index(pts)
                    .map_err(|_| Error::invalid("测试信号时间戳无效"))?;
                let frame = if let Some(n) = blank {
                    vec![0; *n]
                } else {
                    testsrc2::render(self.size, cadence.source, index)
                };
                if frame.is_empty() {
                    return Err(Error::invalid("测试信号尺寸或内存预算无效"));
                }
                frame
            }
            Input::Signal(data) => data.clone(),
            Input::Raw(file, bytes) => {
                let mut data = vec![0; *bytes];
                file.read_exact(&mut data)?;
                data
            }
            Input::Sequence(template, first, n) => {
                if let Some(data) = first.take() {
                    data
                } else {
                    if !template.contains('%') {
                        return Err(Error::Eof);
                    }
                    let p = path(template, *n).map_err(|_| Error::invalid("图片序列路径无效"))?;
                    let file = match File::open(p) {
                        Ok(f) => f,
                        Err(e) if e.kind() == io::ErrorKind::NotFound => return Err(Error::Eof),
                        Err(e) => return Err(e.into()),
                    };
                    *n += 1;
                    let (size, data) =
                        pgm(file).map_err(|_| Error::invalid("无效的 PGMYUV 图片"))?;
                    if size != self.size {
                        return Err(Error::invalid("图片序列分辨率改变"));
                    }
                    data
                }
            }
        };
        let bytes = if matches!(self.input, Input::Signal(_))
            || (matches!(self.input, Input::Pattern(..))
                && matches!(&self.steps[..],[Step::Scale(dst,size,..)] if dst.name()==self.src.name() && *size==self.size))
        {
            raw
        } else if let Some(Step::Scale(dst, _, _, _)) = self.steps.last()
            && self.steps.iter().all(|step| match *step {
                Step::PixDesc(fmt, size) | Step::Scale(fmt, size, ..) => {
                    self.src.same_float_layout(fmt) && self.size == size
                }
                _ => false,
            })
        {
            Image::float_words(self.src, *dst, self.size, &raw)
                .map_err(|_| Error::invalid("浮点像素转换失败"))?
        } else {
            Image::read(self.src, self.size, &raw)
                .and_then(|img| {
                    transform(
                        img,
                        &mut self.steps,
                        self.pts,
                        pts as f64 * self.stream.time_base.as_f64(),
                    )
                })
                .map_err(|_| Error::invalid("裸像素转换失败"))?
        };
        let mut p = Packet::from_data(0, bytes);
        p.pts = Some(pts);
        p.dts = p.pts;
        p.time_base = self.stream.time_base;
        p.duration = 1;
        p.flags.keyframe = true;
        self.pts += 1;
        Ok(p)
    }
}
