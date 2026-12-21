// SPDX-License-Identifier: LGPL-2.1-or-later
//! 把测试信号、PGMYUV 序列和裸图像按给定采样率送入现有的分发、校验和封装路径。
use super::*;
use crate::convert::pixels::analysis::Photo;
use crate::convert::pixels::scope::{DrawGraph, Metadata, Scope};
use crate::convert::pixels::{Effect, Format, Image, Size, Tone, Window};
use rff_core::Rational;
mod cadence;
mod graph;
mod outputs;
mod temporal;
pub(crate) mod views;
use cadence::Cadence;

fn kernel(name: &str) -> bool {
    matches!(
        name,
        "convolution" | "prewitt" | "roberts" | "sobel" | "scharr" | "kirsch"
    )
}

pub(crate) fn signal(spec: &str) -> bool {
    if spec.starts_with("color=")
        && (spec.contains(';')
            || spec.contains(",drawgraph")
            || spec.contains(",drawbox")
            || spec.contains(",drawgrid")
            || spec.contains(",waveform")
            || spec.contains(",datascope")
            || spec.contains(",histogram")
            || spec.contains(",thistogram")
            || spec.contains(",vectorscope"))
    {
        return true;
    }
    matches!(
        spec.split(['=', ',']).next(),
        Some(
            "rgbtestsrc"
                | "yuvtestsrc"
                | "testsrc2"
                | "nullsrc"
                | "pal75bars"
                | "pal100bars"
                | "smptebars"
                | "smptehdbars"
                | "allrgb"
                | "allyuv"
        )
    )
}

// 未显式指定 pgmyuv 时，灰度 PGM 的每一行都是亮度，不能把下三分之一拆为色度。
pub(super) fn pgm_trim(job: &Job) -> bool {
    !job.raw.pgmyuv
        && matches!(job.input_fmt.as_deref(), None | Some("image2"))
        && job
            .input
            .extension()
            .is_some_and(|e| e.eq_ignore_ascii_case("pgm"))
        && job.video_filter.starts_with("trim=")
}

pub(super) fn accepts(job: &Job, fmt: &str) -> bool {
    if job.input_fmt.as_deref() == Some("lavfi") && signal(&job.input.to_string_lossy()) {
        return true;
    }
    if y4m::reading(job)
        && (matches!(fmt, "nut" | "rawvideo") || checksum::Kind::parse(fmt).is_some())
        && matches!(job.video.as_deref(), None | Some("rawvideo"))
        && job.fps.is_none()
        && job.start == 0.0
        && job.complex.is_none()
    {
        return true;
    }
    if (fmt != "nut" && checksum::Kind::parse(fmt).is_none())
        || !matches!(job.video.as_deref(), None | Some("rawvideo"))
    {
        return false;
    }
    match job.input_fmt.as_deref() {
        Some("image2") | None => job.raw.pgmyuv || pgm_trim(job),
        Some("rawvideo") => {
            job.raw.layout.is_some()
                && (job.raw.format.is_none()
                    || job.raw.strides.is_some()
                    || job.output_pixel_format.is_some()
                    || fmt == "nut"
                    || job.video_filter.contains("pixdesctest"))
                && job.video_filter.split(',').all(|f| {
                    matches!(f, "" | "scale" | "pixdesctest")
                        || f.starts_with("removegrain=")
                        || f.starts_with("fillborders=")
                        || temporal::accepts(f.split('=').next().unwrap_or_default())
                        || Effect::accepts(f.split('=').next().unwrap_or_default())
                        || matches!(
                            f.split('=').next(),
                            Some(
                                "drawbox"
                                    | "drawgrid"
                                    | "waveform"
                                    | "vectorscope"
                                    | "datascope"
                                    | "histogram"
                                    | "thistogram"
                            )
                        )
                        || Tone::accepts(f.split('=').next().unwrap_or_default())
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
    Y4m(y4m::Reader),
    Raw(File, usize, Option<raw::Rows>),
    Sequence(String, Option<Vec<u8>>, usize, Box<crate::access::Input>),
}
struct Pixels {
    stream: Stream,
    input: Input,
    pts: i64,
    input_count: Option<i64>,
    input_tb: crate::AVRational,
    output_tb: crate::AVRational,
    period: i64,
    previous: Option<i64>,
    reverse: Option<Vec<Packet>>,
    drained: bool,
    src: Format,
    size: Size,
    steps: Vec<Step>,
    window: Option<(Vec<Step>, Box<Window>)>,
}
enum Step {
    Temporal(Box<temporal::Stage>),
    Paint(Box<crate::convert::pixels::Paint>),
    Scope(Box<Scope>),
    DrawGraph(Box<DrawGraph>),
    Reverse,
    Flip(bool),
    Geometry(crate::convert::pixels::Geometry),
    Scale(Format, Size, bool, bool),
    Nearest(Size),
    PixDesc(Format, Size),
    SwapUv,
    Effect(Box<Effect>, usize),
    Window(Box<Window>),
    RemoveGrain(crate::filtergraph::grain::Grain),
    FillBorders(crate::convert::pixels::FillBorders),
    Geq(crate::convert::pixels::Geq),
    Tone(Box<Tone>),
    Photo(Box<Photo>, usize),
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
    let encoded = spec.replace("\\,", "\0");
    let mut filters = encoded.split(',').filter(|v| !v.is_empty()).peekable();
    let mut metadata = Vec::new();
    while let Some(filter) = filters.next() {
        let filter = filter.replace("\0", ",");
        let filter = filter.trim();
        if steps.len() + metadata.len() >= 32 {
            return Err("像素滤镜过多".into());
        }
        let (name, args) = filter.split_once('=').unwrap_or((filter, ""));
        if kernel(name)
            || name == "photosensitivity"
            || Tone::accepts(name)
            || temporal::accepts(name)
            || Effect::accepts(name)
            || matches!(
                name,
                "drawbox"
                    | "drawgrid"
                    | "datascope"
                    | "histogram"
                    | "thistogram"
                    | "vectorscope"
                    | "waveform"
                    | "drawgraph"
                    | "metadata"
                    | "reverse"
                    | "tpad"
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
                ("photosensitivity", opts) => {
                    if !matches!(fmt.name(), "rgb24" | "bgr24") {
                        fmt = Format::parse("rgb24")?;
                        steps.push(Step::Scale(fmt, size, true, true));
                    }
                    steps.push(Step::Photo(
                        Box::new(Photo::parse(opts)?),
                        fmt.bytes(size)? * 2,
                    ));
                }
                (name, opts) if Tone::accepts(name) => {
                    steps.push(Step::Tone(Box::new(Tone::parse(name, opts, fmt)?)))
                }
                (name, opts) if temporal::accepts(name) => steps.push(Step::Temporal(Box::new(
                    temporal::Stage::parse(name, opts, fmt, size)?,
                ))),
                ("reverse", "") if filters.peek().is_none() => steps.push(Step::Reverse),
                ("drawbox" | "drawgrid", opts) => steps.push(Step::Paint(Box::new(
                    crate::convert::pixels::Paint::parse(name == "drawgrid", opts, fmt, size)?,
                ))),
                ("metadata", opts) => metadata.push(Metadata::parse(opts)?),
                ("drawgraph", opts) => {
                    let draw = DrawGraph::parse(opts, std::mem::take(&mut metadata))?;
                    fmt = Format::parse("rgba")?;
                    size = draw.size;
                    steps.push(Step::DrawGraph(Box::new(draw)));
                }
                ("datascope" | "histogram" | "thistogram" | "vectorscope" | "waveform", opts) => {
                    let next = filters
                        .peek()
                        .and_then(|f| f.strip_prefix("format="))
                        .map(|s| s.strip_prefix("pix_fmts=").unwrap_or(s));
                    let scope = Scope::parse(name, opts, fmt, size, next)?;
                    fmt = scope.fmt;
                    size = scope.size;
                    steps.push(Step::Scope(Box::new(scope)));
                }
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
            let mut nearest = false;
            let mut in_range = None;
            let mut out_range = None;
            let range = |v: &str| -> Result<bool> {
                match v {
                    "full" | "jpeg" | "pc" | "2" => Ok(true),
                    "limited" | "mpeg" | "tv" | "1" => Ok(false),
                    _ => Err("无效的像素范围".into()),
                }
            };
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
                    _ if v.starts_with("in_range=") => in_range = Some(range(&v[9..])?),
                    _ if v.starts_with("out_range=") => out_range = Some(range(&v[10..])?),
                    _ if v.starts_with("flags=") || v.starts_with("sws_flags=") => {
                        let flagspec = v.split_once('=').ok_or("缺少缩放选项")?.1;
                        for f in flagspec.trim_start_matches('+').split('+') {
                            if f == "neighbor" {
                                nearest = true;
                            } else {
                                flags(f)?;
                            }
                        }
                    }

                    _ => return Err(format!("未实现的缩放参数 {v}").into()),
                }
            }
            if in_range != out_range {
                return Err("不支持该像素范围转换".into());
            }
            if width.is_some() || height.is_some() {
                size = fmt.scaled_size(size, width.unwrap_or("iw"), height.unwrap_or("ih"))?;
            }
            if nearest {
                steps.push(Step::Nearest(size));
                pending = false;
            }
        } else {
            return Err(format!("未实现的裸像素滤镜 {filter}").into());
        }
    }
    if pending {
        steps.push(Step::Scale(fmt, size, ordered, true));
    }
    if !metadata.is_empty() {
        return Err("未连接到 drawgraph 的元数据".into());
    }
    Ok((fmt, size))
}

fn transform(image: Image, steps: &mut [Step], index: i64, time: f64) -> Result<Vec<u8>> {
    let mut bytes = execute(image, steps, index, time)?.pack()?;
    // 原版精确舍入调用 yuv2mono_X，末尾不足 8 位时输出移位寄存器低字节。
    // 只有经过缩放器的转换才有这一行为，已有位图的原始拷贝不能重新移位。
    if let Some(Step::Scale(fmt, (w, _), _, true)) = steps.last()
        && matches!(fmt.name(), "monob" | "monow")
        && w % 2 == 0
        && w % 8 != 0
    {
        let bits = w % 8;
        let invert = if fmt.name() == "monow" { 255 } else { 0 };
        for row in bytes.chunks_exact_mut(w.div_ceil(8)) {
            let prev = if *w >= 8 { row[*w / 8 - 1] ^ invert } else { 0 };
            let last = &mut row[*w / 8];
            *last = ((prev << bits) | ((*last ^ invert) >> (8 - bits))) ^ invert;
        }
    }
    Ok(bytes)
}
fn execute(mut image: Image, steps: &mut [Step], index: i64, time: f64) -> Result<Image> {
    for step in steps {
        image = match *step {
            Step::Scope(ref mut s) => s.run(image)?,
            Step::Paint(ref mut p) => p.run(image, index, time)?,
            Step::DrawGraph(ref mut g) => g.run(image, index, time)?,
            Step::Nearest(size) => image.nearest(size)?,
            Step::Reverse => return Err("仅支持输出端的反向播放".into()),
            Step::Scale(fmt, size, dither, accurate) => image.scale(fmt, size, dither, accurate)?,
            // 通过实际的步长和分量位移往返读写，检测半平面、字节序和共享字的描述。
            Step::PixDesc(fmt, size) => Image::read(fmt, size, &image.pack()?)?,
            Step::Effect(ref mut e, _) => image.effect(e, index, time)?,
            Step::Window(_) | Step::Temporal(_) => return Err("不支持嵌套时域滤镜".into()),
            Step::Flip(vertical) => image.flip(vertical),
            Step::Geometry(op) => image.geometry(op)?,
            Step::SwapUv => image.swap_uv()?,
            Step::Photo(ref mut f, _) => f.run(image, &mut Vec::new())?,
            Step::Tone(ref tone) => image.tone(tone)?,
            Step::Kernel(ref filter) => image.kernel(filter)?,
            Step::Geq(ref mut filter) => image.geq(filter, index, time)?,
            Step::FillBorders(fill) => image.fill_borders(fill)?,
            Step::RemoveGrain(grain) => image.remove_grain(grain)?,
        };
    }
    Ok(image)
}

pub(super) fn path(template: &str, n: usize) -> Result<PathBuf> {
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

fn pgm(file: File, gray: bool, access: &crate::access::Input) -> Result<(Size, Vec<u8>)> {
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
    if gray {
        if fields.len() != 4 || fields[0] != "P5" || fields[3] != "255" {
            return Err("需要 8 位二进制 PGM".into());
        }
        let size = (w, rows);
        access.dimensions(w.try_into()?, rows.try_into()?)?;
        let bytes = Format::parse("gray")?.bytes(size)?;
        access.allocation(bytes)?;
        let mut data = vec![0; bytes];
        reader.read_exact(&mut data)?;
        return Ok((size, data));
    }
    if fields.len() != 4
        || fields[0] != "P5"
        || fields[3] != "255"
        || !rows.is_multiple_of(3)
        || !w.is_multiple_of(2)
    {
        return Err("需要 8 位、偶数尺寸的 PGMYUV".into());
    }
    let size = (w, rows / 3 * 2);
    access.dimensions(size.0.try_into()?, size.1.try_into()?)?;
    let bytes = Format::parse("yuv420p")?.bytes(size)?;
    access.allocation(bytes)?;
    let mut data = vec![0; bytes];
    let (y, uv) = data.split_at_mut(w * size.1);
    reader.read_exact(y)?;
    let (u, v) = uv.split_at_mut(y.len() / 4);
    for (a, b) in u.chunks_exact_mut(w / 2).zip(v.chunks_exact_mut(w / 2)) {
        reader.read_exact(a)?;
        reader.read_exact(b)?;
    }
    Ok((size, data))
}

pub(crate) fn open(job: &mut Job, fmt: &str) -> Result<(Box<dyn Demuxer>, bool)> {
    if job.raw.pgmyuv && views::accepts(&job.video_filter) {
        return views::open(job);
    }
    if job.complex.is_some() || job.extra_input.is_some() || job.fps.is_some() {
        return Err("裸像素图暂不支持多输入或改变帧率".into());
    }
    if let Some(s) = &job.sws_flags {
        flags(s)?;
    }
    if job.input_fmt.as_deref() == Some("lavfi")
        && job
            .input
            .to_str()
            .is_some_and(|s| s.contains(';') && !s.contains(['[', ']']))
    {
        return outputs::open(job, fmt);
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
                && matches!(
                    spec.split(['=', ',']).next(),
                    Some(
                        "testsrc2"
                            | "nullsrc"
                            | "color"
                            | "pal75bars"
                            | "pal100bars"
                            | "smptebars"
                            | "smptehdbars"
                            | "allrgb"
                            | "allyuv"
                    )
                ) {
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
            let kind = head.split('=').next().unwrap_or_default();
            let all = matches!(kind, "allrgb" | "allyuv");
            let bars = matches!(
                kind,
                "pal75bars" | "pal100bars" | "smptebars" | "smptehdbars"
            );
            if source.color.is_some() || all || bars {
                let (src, size) = if all {
                    (
                        Format::parse(if kind == "allrgb" { "rgb24" } else { "yuv444p" })?,
                        (4096, 4096),
                    )
                } else if bars {
                    let explicit = rest.peek().and_then(|f| f.strip_prefix("format="));
                    let requested = explicit.or_else(|| {
                        rest.peek()
                            .is_none()
                            .then_some(job.output_pixel_format.as_deref())
                            .flatten()
                    });
                    let fmt = if let Some(
                        name @ ("yuv420p" | "yuv422p" | "yuv444p" | "yuv411p" | "yuv410p"
                        | "yuv440p"),
                    ) = requested
                    {
                        if explicit.is_some() {
                            rest.next();
                        }
                        name
                    } else {
                        "yuv420p"
                    };
                    (Format::parse(fmt)?, size)
                } else {
                    graph::layout(true, size, &mut rest)?
                };
                job.access
                    .dimensions(size.0.try_into()?, size.1.try_into()?)?;
                job.access.allocation(src.bytes(size)?)?;
                let cadence = Cadence::parse(fps, duration, job, &mut rest)?;
                if cadence.first != 0 {
                    return Err("不支持此纯色输入时间偏移".into());
                }
                count = Some(cadence.length.try_into()?);
                fps = cadence.rate;
                let (out, dims) =
                    chain(&rest.collect::<Vec<_>>().join(","), src, size, &mut steps)?;
                input = Some(if let Some(color) = source.color {
                    Input::Bars(Box::new(Image::canvas(src, size, color)?))
                } else if bars {
                    Input::Bars(Box::new(Image::chart(kind, src, size)?))
                } else {
                    let raw = Image::all_colors(kind == "allrgb")?;
                    if steps.is_empty()
                        && job
                            .output_pixel_format
                            .as_deref()
                            .is_none_or(|f| f == src.name())
                    {
                        Input::Signal(raw)
                    } else {
                        Input::Bars(Box::new(Image::read(src, size, &raw)?))
                    }
                });
                (src, size, out, dims)
            } else if null || head.split('=').next() == Some("testsrc2") {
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
        _ if y4m::reading(job) => {
            let y = y4m::Reader::open(job)?;
            fps = y.rate;
            let layout = (y.fmt, y.size, y.fmt, y.size);
            input = Some(Input::Y4m(y));
            layout
        }
        Some("image2") | None if job.raw.pgmyuv || pgm_trim(job) => {
            job.access.format("image2")?;
            let template = job.input.to_str().ok_or("无效的图片路径")?;
            let n = (0..5)
                .find(|&n| path(template, n).is_ok_and(|p| p.is_file()))
                .ok_or("未找到输入图片")?;
            let gray = pgm_trim(job);
            let (size, first) = pgm(File::open(path(template, n)?)?, gray, &job.access)?;
            let src = Format::parse(if gray { "gray" } else { "yuv420p" })?;
            input = Some(Input::Sequence(
                template.into(),
                Some(first),
                n + 1,
                Box::new(job.access.clone()),
            ));
            (src, size, src, size)
        }
        _ => {
            let fmt = job.raw.layout.ok_or("缺少裸视频像素格式")?;
            let (w, h) = job.raw.size.ok_or("缺少裸视频尺寸")?;
            let size = (w as usize, h as usize);
            let bytes = fmt.bytes(size)?;
            let file = crate::source::open(&job.input)?;
            let len = file.metadata()?.len();
            let rows = raw::Rows::new(job, size)?;
            // 默认按完整帧计数。只有首帧就不完整时，解码失败率超出原版阈值。
            if rows.is_none() && len > 0 && len < bytes as u64 {
                return Err(CliFailure(69, "裸输入首帧残缺").into());
            }
            if rows.is_none() && !len.is_multiple_of(bytes as u64) && !job.quiet {
                eprintln!("裸输入末尾的残缺帧已丢弃");
            }
            count = Some(
                rows.as_ref()
                    .map_or(len / bytes as u64, |r| len.div_ceil(r.bytes as u64)),
            );
            input = Some(Input::Raw(file, bytes, rows));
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
    let mut stages: Vec<Box<temporal::Stage>> = Vec::new();
    let mut stage_cache = 0usize;
    if let Some(start) = steps.iter().position(|s| matches!(s, Step::Temporal(_))) {
        let mut output_size = dims;
        for step in steps.drain(start..) {
            // 末尾的同尺寸同格式 scale 不需要重新解包。
            if matches!(&step,Step::Scale(f,sz,..) if f.name()==dst.name()&& *sz==dims && output_size==dims && stages.last().is_some_and(|s|s.fmt.name()==f.name()))
            {
                continue;
            }
            let Step::Temporal(stage) = step else {
                return Err("逐包时域滤镜须位于链末端".into());
            };
            if output_size != dims || output.is_some_and(|f| f.name() != stage.fmt.name()) {
                return Err("逐包时域滤镜后不支持布局变更".into());
            }
            output_size = stage.size;
            job.access
                .dimensions(output_size.0.try_into()?, output_size.1.try_into()?)?;
            job.access.allocation(stage.fmt.bytes(output_size)?)?;
            stage_cache = stage_cache
                .checked_add(stage.cache)
                .ok_or("时域滤镜缓存溢出")?;
            stages.push(stage);
        }
    }
    let reversed = matches!(steps.last(), Some(Step::Reverse));
    if reversed {
        steps.pop();
    }
    if steps.iter().any(|s| matches!(s, Step::Reverse)) {
        return Err("反向播放必须位于输出端".into());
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
        if steps.iter().any(|s| {
            matches!(
                s,
                Step::Geq(_)
                    | Step::Photo(..)
                    | Step::Effect(..)
                    | Step::Scope(_)
                    | Step::DrawGraph(_)
                    | Step::Paint(_)
            )
        }) {
            Input::Bars(Box::new(bars))
        } else {
            Input::Signal(transform(bars, &mut steps, 0, 0.)?)
        }
    };
    let mut cache = stage_cache;
    let mut period = 1;
    let mut output_rate = None;
    let mut square = false;
    for step in &steps {
        match step {
            Step::Effect(_, n) | Step::Photo(_, n) => cache += n,
            Step::Scope(scope) => {
                if period > 1 {
                    return Err("单图输出之后不支持再次分析".into());
                }
                cache += scope.cache();
                period = scope.period() as i64;
                square = true;
            }
            Step::DrawGraph(g) => {
                if output_rate.replace(g.rate).is_some() {
                    return Err("不支持多级绘图时间基变换".into());
                }
                cache += g.size.0 * g.size.1 * 8;
                square = true;
            }
            _ => (),
        }
    }
    if square {
        job.access
            .dimensions(dims.0.try_into()?, dims.1.try_into()?)?;
        job.access.allocation(dst.bytes(dims)?)?;
    }
    if reversed {
        let n = usize::try_from(count.ok_or("反向播放需要有限帧数")?)?;
        let bytes = n
            .checked_mul(dst.bytes(dims)? + std::mem::size_of::<Packet>())
            .ok_or("倒放缓存溢出")?;
        cache = cache.checked_add(bytes).ok_or("倒放缓存溢出")?;
    }
    if cache > crate::limits::memory_bytes() / 4 {
        return Err("像素滤镜缓存超过内存预算".into());
    }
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
    let input_tb = crate::AVRational {
        num: fps.1,
        den: fps.0,
    };
    let output_rate = output_rate.unwrap_or(fps);
    let output_tb = crate::AVRational {
        num: output_rate.1,
        den: output_rate.0,
    };
    let input_count = count.map(i64::try_from).transpose()?;
    stream.time_base = Rational::new(output_tb.num, output_tb.den);
    stream.nb_frames = count.map(|v| v / period as u64);
    stream.duration = input_count.map(|n| crate::av_rescale_q(n, input_tb, output_tb));
    stream.pixel_format = rff_core::PixelFormat::from_name(dst.name());
    job.output_pixel_format = Some(dst.name().to_owned());
    if let Input::Y4m(y) = &input {
        stream.pixel_aspect = y.aspect;
    }
    if square
        || matches!(
            input,
            Input::Signal(_) | Input::Pattern(..) | Input::Joined(_) | Input::Bars(_)
        )
    {
        stream.pixel_aspect = Some((1, 1));
    }
    job.video_filter.clear();
    if matches!(job.video.as_deref(), None | Some("rawvideo"))
        && (fmt == "nut"
            || checksum::Kind::parse(fmt).is_some()
            || (fmt == "rawvideo" && matches!(input, Input::Y4m(_))))
    {
        job.video = Some("copy".into());
    }
    let mut reader: Box<dyn Demuxer> = Box::new(Pixels {
        window,
        stream: stream.clone(),
        input,
        pts: 0,
        input_count,
        input_tb,
        output_tb,
        period,
        previous: None,
        reverse: reversed.then(Vec::new),
        drained: false,
        src,
        size,
        steps,
    });
    for stage in stages {
        reader = stage.wrap(reader, &mut stream)?;
    }
    Ok((reader, false))
}

impl Demuxer for Pixels {
    fn read_header(&mut self) -> rff_core::Result<Vec<Stream>> {
        Ok(vec![self.stream.clone()])
    }
    fn read_packet(&mut self) -> rff_core::Result<Packet> {
        if self.reverse.is_none() {
            return self.next_output();
        }
        // 按原始顺序完成有状态绘制后倒放，时间戳沿用正序输入。
        if !self.drained {
            let mut reverse = Vec::new();
            reverse
                .try_reserve_exact(self.input_count.unwrap_or(0) as usize)
                .map_err(|_| Error::invalid("不能分配倒放队列"))?;
            loop {
                match self.next_output() {
                    Ok(p) => reverse.push(p),
                    Err(Error::Eof) => break,
                    Err(e) => return Err(e),
                }
            }
            for i in 0..reverse.len() / 2 {
                let j = reverse.len() - 1 - i;
                let (left, right) = reverse.split_at_mut(j);
                std::mem::swap(&mut left[i].pts, &mut right[0].pts);
                std::mem::swap(&mut left[i].dts, &mut right[0].dts);
            }
            self.reverse = Some(reverse);
            self.drained = true;
        }
        self.reverse.as_mut().and_then(Vec::pop).ok_or(Error::Eof)
    }
}
impl Pixels {
    fn next_output(&mut self) -> rff_core::Result<Packet> {
        loop {
            let packet = self.frame()?;
            if self.pts % self.period == 0 && packet.pts != self.previous {
                self.previous = packet.pts;
                return Ok(packet);
            }
        }
    }
    fn frame(&mut self) -> rff_core::Result<Packet> {
        if self.input_count.is_some_and(|n| self.pts >= n) {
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
            Input::Y4m(y) => y.frame()?,
            Input::Raw(file, _, Some(rows)) => rows.read(file)?,
            Input::Raw(file, bytes, None) => {
                let mut data = vec![0; *bytes];
                file.read_exact(&mut data)?;
                data
            }
            Input::Sequence(template, first, n, access) => {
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
                    let (size, data) = pgm(file, self.src.name() == "gray", access)
                        .map_err(|_| Error::invalid("无效的 PGM 图片"))?;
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
                pts as f64 * f64::from(self.input_tb.num) / f64::from(self.input_tb.den),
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
                        pts as f64 * f64::from(self.input_tb.num) / f64::from(self.input_tb.den),
                    )
                })
                .map_err(|_| Error::invalid("裸像素转换失败"))?
        };
        let mut p = Packet::from_data(0, bytes);
        p.pts = Some(crate::av_rescale_q(pts, self.input_tb, self.output_tb));
        p.dts = p.pts;
        p.time_base = self.stream.time_base;
        p.duration = crate::av_rescale_q(1, self.input_tb, self.output_tb);
        p.flags.keyframe = true;
        self.pts += 1;
        Ok(p)
    }
}
