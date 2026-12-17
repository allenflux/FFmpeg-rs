// SPDX-License-Identifier: LGPL-2.1-or-later
//! 把测试信号、PGMYUV 序列和裸图像按给定采样率送入现有的分发、校验和封装路径。
use super::*;
use crate::convert::pixels::{Effect, Format, Image, Size, Window};
use rff_core::Rational;
mod cadence;
mod graph;
use cadence::Cadence;

fn kernel(name: &str) -> bool {
    matches!(
        name,
        "convolution" | "prewitt" | "roberts" | "sobel" | "scharr" | "kirsch"
    )
}

pub(crate) fn signal(spec: &str) -> bool {
    if spec.starts_with("color=") && spec.contains(';') {
        return true;
    }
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
                        || Effect::accepts(f.split('=').next().unwrap_or_default())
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
    Joined(Box<graph::Graph>),
    Pattern(Cadence, Option<usize>),
    Signal(Vec<u8>),
    Bars(Box<Image>),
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
    window: Option<(Vec<Step>, Box<Window>)>,
}
enum Step {
    Flip(bool),
    Geometry(crate::convert::pixels::Geometry),
    Scale(Format, Size, bool, bool),
    PixDesc(Format, Size),
    SwapUv,
    Effect(Box<Effect>, usize),
    Window(Box<Window>),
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
    let mut limited = false;
    for filter in spec
        .replace("\\,", "\0")
        .split(',')
        .filter(|v| !v.is_empty())
    {
        let filter = filter.replace("\0", ",");
        let filter = filter.as_str();
        if steps.len() >= 32 {
            return Err("像素滤镜过多".into());
        }
        let (name, args) = filter.split_once('=').unwrap_or((filter, ""));
        if kernel(name)
            || Effect::accepts(name)
            || matches!(
                name,
                "tpad"
                    | "untile"
                    | "atadenoise"
                    | "deflicker"
                    | "amplify"
                    | "setparams"
                    | "hflip"
                    | "vflip"
                    | "pad"
                    | "crop"
                    | "swaprect"
                    | "transpose"
                    | "perms"
                    | "pixdesctest"
                    | "swapuv"
                    | "removegrain"
                    | "fillborders"
                    | "geq"
                    | "null"
                    | "copy"
            )
        {
            if pending {
                steps.push(Step::Scale(fmt, size, ordered, true));
                ordered = true;
                pending = false;
            }
            match (name, args) {
                ("tpad" | "untile" | "atadenoise" | "deflicker" | "amplify", opts) => {
                    let filter = Window::parse(name, opts, fmt, size)?;
                    size = filter.output_size(size);
                    steps.push(Step::Window(Box::new(filter)));
                }
                (name, opts) if Effect::accepts(name) => {
                    let required = Effect::input_format(name, opts, fmt)?;
                    if required.name() != fmt.name() {
                        steps.push(Step::Scale(required, size, true, true));
                        fmt = required;
                    }
                    let mut effect = Effect::parse(name, opts, fmt)?;
                    if let Effect::Limit { limited: tag, .. } = &mut effect {
                        *tag = limited;
                    }
                    // 历史帧实际保存的是解包后的 u16 分量。按整条链累计，避免重复滤镜绕过预算。
                    let cache = if effect.keeps_frame() {
                        fmt.bytes(size)?.checked_mul(2).ok_or("历史帧大小溢出")?
                    } else {
                        0
                    };
                    let cached = steps
                        .iter()
                        .map(|s| match s {
                            Step::Effect(_, n) => *n,
                            _ => 0,
                        })
                        .sum::<usize>();
                    if cache > (crate::limits::memory_bytes() / 4).saturating_sub(cached) {
                        return Err("背景帧缓存超出预算".into());
                    }
                    steps.push(Step::Effect(Box::new(effect), cache));
                }
                (name, opts) if kernel(name) => steps.push(Step::Kernel(Box::new(
                    crate::convert::pixels::Kernel::parse(name, opts)?,
                ))),
                ("setparams", "range=limited" | "range=tv" | "range=mpeg") => limited = true,
                ("setparams", "range=full" | "range=pc" | "range=jpeg") => limited = false,
                ("hflip" | "vflip", "") => steps.push(Step::Flip(name == "vflip")),
                ("pad" | "crop" | "swaprect" | "transpose", opts) => {
                    let (operation, dims) =
                        crate::convert::pixels::Geometry::parse(name, opts, fmt, size)?;
                    steps.push(Step::Geometry(operation));
                    size = dims;
                }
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
                // perms 只调整 AVFrame 的写权限。这里的图像均由滤镜独占，像素值不变。
                ("perms", "random" | "ro" | "rw" | "toggle" | "none" | "") => (),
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
                size = fmt.scaled_size(size, w, h)?;
            }
            let (mut width, mut height) = (None, None);
            for v in args {
                match v {
                    _ if v.starts_with("w=") || v.starts_with("width=") => {
                        width = v.split_once('=').map(|s| s.1)
                    }
                    _ if v.starts_with("h=") || v.starts_with("height=") => {
                        height = v.split_once('=').map(|s| s.1)
                    }
                    "" | "sws_dither=auto" => (),
                    "sws_dither=none" => ordered = false,
                    _ if v.starts_with("flags=") => flags(&v[6..])?,
                    _ => return Err(format!("未实现的缩放参数 {v}").into()),
                }
            }
            if width.is_some() || height.is_some() {
                size = fmt.scaled_size(size, width.unwrap_or("iw"), height.unwrap_or("ih"))?;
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

fn transform(image: Image, steps: &mut [Step], index: i64, time: f64) -> Result<Vec<u8>> {
    execute(image, steps, index, time)?.pack()
}
fn execute(mut image: Image, steps: &mut [Step], index: i64, time: f64) -> Result<Image> {
    for step in steps {
        image = match *step {
            Step::Scale(fmt, size, dither, accurate) => image.scale(fmt, size, dither, accurate)?,
            // 通过实际的步长和分量位移往返读写，检测半平面、字节序和共享字的描述。
            Step::PixDesc(fmt, size) => Image::read(fmt, size, &image.pack()?)?,
            Step::Effect(ref mut e, _) => image.effect(e, index, time)?,
            Step::Window(_) => return Err("不支持嵌套时域滤镜".into()),
            Step::Flip(vertical) => image.flip(vertical),
            Step::Geometry(op) => image.geometry(op)?,
            Step::SwapUv => image.swap_uv()?,
            Step::Kernel(ref filter) => image.kernel(filter)?,
            Step::Geq(ref mut filter) => image.geq(filter, index, time)?,
            Step::FillBorders(fill) => image.fill_borders(fill)?,
            Step::RemoveGrain(grain) => image.remove_grain(grain)?,
        };
    }
    Ok(image)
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
        Some("lavfi") if job.input.to_string_lossy().contains(';') => {
            let (graph, dst, dims) =
                graph::Graph::parse(job, job.input.to_str().ok_or("无效的信号源")?, &mut steps)?;
            count = Some(graph.length.try_into()?);
            fps = graph.rate;
            let (src, size) = graph.layout;
            input = Some(Input::Joined(Box::new(graph)));
            (src, size, dst, dims)
        }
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
            let source = graph::source(head, fps)?;
            fps = source.fps;
            duration = source.duration;
            let size = source.size;
            let mut rest = filters.peekable();
            let null = head.split('=').next() == Some("nullsrc");
            if null || head.split('=').next() == Some("testsrc2") {
                let (src, size) = if !null
                    && rest.peek().is_none()
                    && let Some(fmt) = job
                        .output_pixel_format
                        .as_deref()
                        .map(Format::parse)
                        .transpose()?
                    && let Some(size) = testsrc2::direct(fmt.name(), size)
                {
                    (fmt, size)
                } else {
                    graph::layout(null, size, &mut rest)?
                };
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
    let mut step_rate = fps;
    for step in &mut steps {
        match step {
            Step::Effect(e, _) => e.set_rate(step_rate.0 as f64 / step_rate.1 as f64),
            Step::Window(w) => {
                count = Some(w.negotiate(count.ok_or("时域窗口要求指定帧数")?, &mut step_rate)?);
            }
            _ => (),
        }
    }
    fps = step_rate;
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
        let bars = Image::bars(src, size)?;
        if steps
            .iter()
            .any(|s| matches!(s, Step::Geq(_) | Step::Effect(..)))
        {
            Input::Bars(Box::new(bars))
        } else {
            Input::Signal(transform(bars, &mut steps, 0, 0.)?)
        }
    };
    let window = if let Some(pos) = steps.iter().position(|s| matches!(s, Step::Window(_))) {
        if !matches!(input, Input::Pattern(..))
            || steps[pos + 1..]
                .iter()
                .any(|s| matches!(s, Step::Window(_)))
        {
            return Err("输入不支持此时域滤镜链".into());
        }
        let after = steps.split_off(pos + 1);
        let Some(Step::Window(window)) = steps.pop() else {
            unreachable!()
        };
        Some((std::mem::replace(&mut steps, after), window))
    } else {
        None
    };
    let mut stream = Stream::new(0, CodecId::RawVideo);
    stream.width = dims.0 as u32;
    stream.height = dims.1 as u32;
    stream.time_base = Rational::new(fps.1, fps.0);
    stream.nb_frames = count;
    stream.duration = count.map(i64::try_from).transpose()?;
    stream.pixel_format = rff_core::PixelFormat::from_name(dst.name());
    job.output_pixel_format = Some(dst.name().to_owned());
    if matches!(
        input,
        Input::Signal(_) | Input::Pattern(..) | Input::Joined(_) | Input::Bars(_)
    ) {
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
            window,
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
        let mut intermediate = None;
        let raw = match &mut self.input {
            Input::Pattern(cadence, blank) => {
                pts += cadence.first;
                if let Some((before, window)) = &mut self.window {
                    let tb = cadence.rate.1 as f64 / cadence.rate.0 as f64;
                    intermediate = Some(
                        window
                            .process(self.pts, cadence.length, |n| {
                                let ts = n + cadence.first;
                                let frame = if let Some(bytes) = blank {
                                    vec![0; *bytes]
                                } else {
                                    testsrc2::render_as(
                                        self.src.name(),
                                        self.size,
                                        cadence.source,
                                        cadence.index(ts)?,
                                    )
                                };
                                execute(
                                    Image::read(self.src, self.size, &frame)?,
                                    before,
                                    n,
                                    ts as f64 * tb,
                                )
                            })
                            .map_err(|_| Error::invalid("时域滤镜处理失败"))?,
                    );
                    pts += window.offset();
                    Vec::new()
                } else {
                    let index = cadence
                        .index(pts)
                        .map_err(|_| Error::invalid("测试信号时间戳无效"))?;
                    let frame = if let Some(n) = blank {
                        vec![0; *n]
                    } else {
                        testsrc2::render_as(self.src.name(), self.size, cadence.source, index)
                    };
                    if frame.is_empty() {
                        return Err(Error::invalid("测试信号尺寸或内存预算无效"));
                    }
                    frame
                }
            }
            Input::Joined(graph) => {
                pts += graph.first;
                intermediate = Some(
                    graph
                        .frame(self.pts)
                        .map_err(|_| Error::invalid("多输入图执行失败"))?,
                );
                Vec::new()
            }
            Input::Bars(data) => {
                intermediate = Some(data.as_ref().clone());
                Vec::new()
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
        let bytes = if let Some(img) = intermediate {
            transform(
                img,
                &mut self.steps,
                self.pts,
                pts as f64 * self.stream.time_base.as_f64(),
            )
            .map_err(|_| Error::invalid("像素转换失败"))?
        } else if matches!(self.input, Input::Signal(_))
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
