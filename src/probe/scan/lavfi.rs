// SPDX-License-Identifier: LGPL-2.1-or-later
//! lavfi 视频探测。信号源、时间轴和像素转换复用转码器，逐帧计算元数据。
//! 输入端的 pts 保留原时间基。串接点以微秒拼接，和 concat 的输出时钟一致。
use super::*;
use crate::convert::pixels::{
    Format, Image, Size,
    analysis::{Analysis, Photo, Tags},
    scope::{DrawGraph, Metadata},
};
use crate::eval::Formula;
use crate::media::Result as MediaResult;
use rff_core::Rational;
use rff_format::Demuxer;
use std::collections::VecDeque;
mod report;
const MICRO: Rational = Rational::new(1, 1_000_000);
fn rescale(n: i64, tb: Rational, to: Rational) -> i64 {
    let r = |q: Rational| crate::AVRational {
        num: q.num,
        den: q.den,
    };
    crate::av_rescale_q(n, r(tb), r(to))
}
fn seconds_at(pts: i64, tb: Rational) -> f64 {
    pts as f64 * f64::from(tb.num) / f64::from(tb.den)
}
struct Feed {
    reader: Box<dyn Demuxer>,
    fmt: Format,
    size: Size,
    tb: Rational,
}
impl Feed {
    fn new(opts: &Options, spec: &str, flags: Option<&str>) -> MediaResult<Self> {
        if !(crate::media::pixels::signal(spec) || spec.starts_with("color=") || spec == "color") {
            return Err("lavfi 目前仅支持本地合成视频源".into());
        }
        let mut job = crate::options::Job::for_input(Path::new(spec));
        job.input_fmt = Some("lavfi".into());
        job.access = opts.access.clone();
        job.sws_flags = flags.map(str::to_owned);
        job.bitexact = opts.bitexact;
        job.quiet = opts.quiet;
        if !opts.frame.enabled()
            && !opts.packet.enabled()
            && !opts.count_packets
            && !opts.count_frames
        {
            job.max_frames = Some(1);
        } else if let [interval] = opts.intervals.as_slice() {
            job.max_frames = interval.packets;
        }
        let (mut reader, _) = crate::media::pixels::open(&mut job, "rawvideo")?;
        let mut streams = reader.read_header()?;
        if streams.len() != 1 {
            return Err("探测分支应有一路视频".into());
        }
        let s = streams.pop().ok_or("合成源没有视频输出")?;
        let fmt = Format::parse(
            job.output_pixel_format
                .as_deref()
                .ok_or("缺少合成像素格式")?,
        )?;
        Ok(Self {
            reader,
            fmt,
            size: (s.width as usize, s.height as usize),
            tb: s.time_base,
        })
    }
    fn next(&mut self) -> MediaResult<Option<(Packet, Image)>> {
        match self.reader.read_packet() {
            Ok(p) => {
                let img = Image::read(self.fmt, self.size, &p.data)?;
                Ok(Some((p, img)))
            }
            Err(Error::Eof) => Ok(None),
            Err(e) => Err(e.into()),
        }
    }
}
enum Step {
    Analyze(Analysis),
    Photo(Box<Photo>),
    Metadata(Metadata),
    Select(Formula),
    Scale(Format),
    Draw(Box<DrawGraph>),
    Roi,
}
struct Graph {
    feeds: VecDeque<Feed>,
    reference: Option<Feed>,
    concat: bool,
    offset: i64,
    segment_frames: i64,
    end: i64,
    n: i64,
    steps: Vec<Step>,
    layout: Layout,
    outputs: usize,
}
struct Layout {
    fmt: Format,
    size: Size,
    tb: Rational,
    rate: Rational,
    chroma: String,
}
struct Sample {
    n: usize,
    pts: i64,
    duration: i64,
    tags: Tags,
    roi: bool,
}
fn parts(text: &str) -> (&str, &str) {
    text.split_once('=').unwrap_or((text, ""))
}
fn analyze(name: &str) -> bool {
    matches!(
        name,
        "bbox"
            | "photosensitivity"
            | "blackdetect"
            | "bitplanenoise"
            | "entropy"
            | "signalstats"
            | "scdet"
            | "corr"
            | "metadata"
            | "addroi"
            | "drawgraph"
            | "select"
    )
}
fn split_tail(spec: &str) -> MediaResult<(String, String)> {
    let fields = crate::filtergraph::split(spec)?;
    let i = fields
        .iter()
        .position(|f| analyze(parts(f.trim()).0) || f.starts_with("scale=out_chroma_loc="))
        .unwrap_or(fields.len());
    Ok((fields[..i].join(","), fields[i..].join(",")))
}
fn roi(opts: &str, size: Size) -> MediaResult<()> {
    let mut bounds = [0usize; 4];
    for (i, field) in opts.split(':').enumerate() {
        let (k, v) = field.split_once('=').unwrap_or((
            ["x", "y", "w", "h", "qoffset", "clear"]
                .get(i)
                .copied()
                .unwrap_or(""),
            field,
        ));
        match k {
            "x" | "y" | "w" | "h" => {
                let f = Formula::compile(v, &["iw", "ih", "in_w", "in_h"])
                    .and_then(|mut e| {
                        e.evaluate(&[size.0 as f64, size.1 as f64, size.0 as f64, size.1 as f64])
                    })
                    .map_err(|_| "ROI 表达式无效")?;
                if !f.is_finite() || f < 0. {
                    return Err("ROI 坐标越界".into());
                }
                bounds[match k {
                    "x" => 0,
                    "y" => 1,
                    "w" => 2,
                    _ => 3,
                }] = f as usize;
            }
            "qoffset" => {
                let offset = crate::eval::value(v).map_err(|_| "无效的 ROI 量化偏移")?;
                if !(-1.0..=1.).contains(&offset) {
                    return Err("ROI 量化偏移越界".into());
                }
            }
            "clear" if matches!(v, "0" | "1") => (),
            _ => return Err("未知的 ROI 参数".into()),
        }
    }
    if bounds[0] >= size.0 || bounds[1] >= size.1 || bounds[2] == 0 || bounds[3] == 0 {
        return Err("ROI 区域无效".into());
    }
    Ok(())
}
impl Graph {
    fn parse(opts: &Options, spec: &str) -> MediaResult<Self> {
        let mut branches = spec.split(';').map(str::trim).collect::<Vec<_>>();
        let flags = if branches
            .first()
            .is_some_and(|f| f.starts_with("sws_flags="))
        {
            Some(&branches.remove(0)[10..])
        } else {
            None
        };
        if branches.is_empty() || branches.len() > 17 {
            return Err("lavfi 分支数量无效".into());
        }
        let mut feeds = VecDeque::new();
        let mut reference = None;
        let mut concat = false;
        let tail = if branches.len() == 1 {
            let (src, tail) = split_tail(branches[0])?;
            feeds.push_back(Feed::new(opts, &src, flags)?);
            tail
        } else {
            let mut sink = branches.pop().ok_or("缺少输出")?;
            let mut sources = Vec::new();
            for branch in branches {
                let (body, key) = branch
                    .strip_suffix(']')
                    .and_then(|s| s.rsplit_once('['))
                    .ok_or("缺少分支名称")?;
                if sources.iter().any(|(k, _)| *k == key) {
                    return Err("重复的分支名称".into());
                }
                sources.push((key, body));
            }
            // concat 不改变像素格式。纯色源可直接生成下游要求的分量，避免
            // 首先量化为有限范围 YUV 再返回 RGB。
            let required = sink
                .rsplit(']')
                .next()
                .and_then(|s| s.strip_prefix("concat="))
                .and_then(|s| s.split(',').nth(1))
                .filter(|f| f.starts_with("format="));
            while let Some(link) = sink.strip_prefix('[') {
                let (k, rest) = link.split_once(']').ok_or("分支名称不完整")?;
                let pos = sources
                    .iter()
                    .position(|(key, _)| *key == k)
                    .ok_or("未知的合成输入")?;
                let (_, spec) = sources.remove(pos);
                if let Some(fmt) = required
                    && !spec.contains(',')
                    && spec.starts_with("color=")
                {
                    feeds.push_back(Feed::new(opts, &format!("{spec},{fmt}"), flags)?);
                } else {
                    feeds.push_back(Feed::new(opts, spec, flags)?);
                }
                sink = rest;
            }
            if !sources.is_empty() {
                return Err("存在未连接的滤镜输入".into());
            }
            let (head, after) = sink.split_once(',').unwrap_or((sink, ""));
            if let Some(args) = head.strip_prefix("concat=") {
                let mut n = 2;
                for item in args.split(':') {
                    let (k, v) = parts(item);
                    match k {
                        "n" => n = v.parse()?,
                        "a" if v == "0" => (),
                        "v" if v == "1" => (),
                        _ => return Err("concat 目前只支持单视频轨".into()),
                    }
                }
                if n != feeds.len() {
                    return Err("concat 输入数不符".into());
                }
                concat = true;
                after.to_owned()
            } else if parts(head).0 == "corr" && feeds.len() == 2 {
                reference = feeds.pop_back();
                sink.to_owned()
            } else {
                return Err("不支持此 lavfi 多输入图".into());
            }
        };
        let first = feeds.front().ok_or("合成滤镜没有输入")?;
        let size = first.size;
        let fmt = first.fmt;
        if feeds
            .iter()
            .any(|s| s.size != size || s.fmt.name() != fmt.name())
        {
            return Err("合成源的尺寸与格式必须一致".into());
        }
        let mut layout = Layout {
            fmt,
            size,
            tb: if concat { MICRO } else { first.tb },
            rate: Rational::new(first.tb.den, first.tb.num),
            chroma: "unspecified".into(),
        };
        let mut outputs = 1;
        let mut steps = Vec::new();
        let mut metadata = Vec::new();
        let mut budget = fmt
            .bytes(size)?
            .checked_mul(feeds.len())
            .ok_or("信号源内存溢出")?;
        for arg in crate::filtergraph::split(&tail)? {
            if arg.is_empty() {
                continue;
            }
            if steps.len() >= 32 {
                return Err("分析滤镜过多".into());
            }
            let (body, labels) = arg.split_once('[').unwrap_or((arg, ""));
            let body = body.replace("\\,", ",");
            let (name, params) = parts(body.trim());
            let step = match name {
                "photosensitivity" => {
                    if !matches!(layout.fmt.name(), "rgb24" | "bgr24") {
                        layout.fmt = Format::parse("rgb24")?;
                        steps.push(Step::Scale(layout.fmt));
                    }
                    budget = budget
                        .checked_add(layout.fmt.bytes(layout.size)? * 2)
                        .ok_or("光敏滤镜缓存溢出")?;
                    Step::Photo(Box::new(Photo::parse(params)?))
                }
                "addroi" => {
                    roi(params, layout.size)?;
                    Step::Roi
                }
                "metadata" => {
                    metadata.push(Metadata::parse(params)?);
                    Step::Metadata(Metadata::parse(params)?)
                }
                "drawgraph" => {
                    let graph = DrawGraph::parse(params, std::mem::take(&mut metadata))?;
                    layout.size = graph.size;
                    opts.access
                        .dimensions(layout.size.0.try_into()?, layout.size.1.try_into()?)?;
                    layout.fmt = Format::parse("rgba")?;
                    layout.tb = Rational::new(graph.rate.1, graph.rate.0);
                    layout.rate = Rational::new(graph.rate.0, graph.rate.1);
                    Step::Draw(Box::new(graph))
                }
                "format" => {
                    layout.fmt = Format::parse(params.strip_prefix("pix_fmts=").unwrap_or(params))?;
                    Step::Scale(layout.fmt)
                }
                "scale" if params.is_empty() || params.starts_with("out_chroma_loc=") => {
                    if let Some(chroma) = params.strip_prefix("out_chroma_loc=") {
                        if !matches!(
                            chroma,
                            "left"
                                | "center"
                                | "topleft"
                                | "top"
                                | "bottomleft"
                                | "bottom"
                                | "unspecified"
                        ) {
                            return Err("未知色度位置".into());
                        }
                        layout.chroma = chroma.to_owned();
                    }
                    continue;
                }
                "select" => {
                    let mut expr = "1";
                    for v in params.split(':') {
                        let (k, v) = v.split_once('=').unwrap_or(("e", v));
                        match k {
                            "e" | "expr" => expr = v.trim_matches('\''),
                            "n" | "outputs" => outputs = v.parse()?,
                            _ => return Err("未知的选择器选项".into()),
                        }
                    }
                    if !(1..=64).contains(&outputs) {
                        return Err("选择器输出路数越界".into());
                    }
                    if !labels.is_empty() {
                        let count = labels.trim_end_matches(']').split("][").count();
                        if count != outputs {
                            return Err("选择器输出标签数量不匹配".into());
                        }
                    }
                    Step::Select(
                        Formula::compile(expr, &["n", "t", "pts", "TB", "key"])
                            .map_err(|_| "选择器表达式无效")?,
                    )
                }
                _ => {
                    let a = Analysis::parse(name, params)?;
                    if a.retains_frame() {
                        budget = budget
                            .checked_add(layout.fmt.bytes(layout.size)? * 2)
                            .ok_or("统计帧缓存溢出")?;
                    }
                    Step::Analyze(a)
                }
            };
            steps.push(step);
        }
        opts.access.count(outputs)?;
        if budget > crate::limits::memory_bytes() / 4 {
            return Err("合成分析超过内存预算".into());
        }
        Ok(Self {
            feeds,
            reference,
            concat,
            offset: 0,
            segment_frames: 0,
            end: 0,
            n: 0,
            steps,
            layout,
            outputs,
        })
    }
    fn next(&mut self) -> MediaResult<Option<Sample>> {
        'frames: while let Some(feed) = self.feeds.front_mut() {
            let Some((p, mut img)) = feed.next()? else {
                self.feeds.pop_front();
                self.offset = self.end;
                self.segment_frames = 0;
                continue;
            };
            let mut pts = p.pts.unwrap_or(self.n);
            let mut duration = p.duration;
            let mut tb = feed.tb;
            if self.concat {
                pts = rescale(pts, tb, MICRO).saturating_add(self.offset);
                duration = rescale(duration, tb, MICRO);
                tb = MICRO;
                // concat 使用前面各帧的平均间隔估算尾帧长度。单帧段没有可供估计的间隔。
                self.end = if self.segment_frames == 0 {
                    pts
                } else {
                    pts.saturating_add(pts.saturating_sub(self.offset) / self.segment_frames)
                };
                self.segment_frames += 1;
            }
            let n = self.n;
            self.n += 1;
            let mut tags = Vec::new();
            let mut roi = false;
            let mut out = 0;
            let other = if let Some(r) = &mut self.reference {
                let Some((_, img)) = r.next()? else {
                    return Ok(None);
                };
                Some(img)
            } else {
                None
            };
            for step in &mut self.steps {
                let t = seconds_at(pts, tb);
                match step {
                    Step::Photo(f) => img = f.run(img, &mut tags)?,
                    Step::Roi => roi = true,
                    Step::Metadata(m) => m.apply(&mut tags, n, t, feed.size)?,
                    Step::Analyze(a) => {
                        if !a.run(&img, other.as_ref(), t, &mut tags)? {
                            continue 'frames;
                        }
                    }
                    Step::Scale(fmt) => img = img.scale(*fmt, feed.size, true, true)?,
                    Step::Draw(draw) => {
                        img = draw.run(img, n, t)?;
                        let to = Rational::new(draw.rate.1, draw.rate.0);
                        pts = rescale(pts, tb, to);
                        duration = rescale(duration, tb, to);
                        tb = to;
                    }
                    Step::Select(expr) => {
                        let score = expr
                            .evaluate(&[n as f64, t, pts as f64, seconds_at(1, tb), 1.])
                            .map_err(|_| "帧选择求值失败")?;
                        if score == 0. {
                            continue 'frames;
                        }
                        out = if score.is_nan() || score < 0. {
                            0
                        } else {
                            (score.ceil() as usize)
                                .saturating_sub(1)
                                .min(self.outputs - 1)
                        };
                    }
                }
            }
            return Ok(Some(Sample {
                n: out,
                pts,
                duration,
                tags,
                roi,
            }));
        }
        Ok(None)
    }
}

pub(super) fn process(opts: &Options, out: &mut impl Write) -> io::Result<i32> {
    opts.access.format("lavfi")?;
    let spec = opts
        .input
        .to_str()
        .ok_or_else(|| invalid("合成滤镜图不是 UTF-8"))?;
    if spec.len() > 65536
        || opts.intervals.len() > 1
        || opts
            .intervals
            .iter()
            .any(|v| v.start.is_some() || v.end.is_some())
    {
        return Err(invalid("不支持此合成图长度或探测区间"));
    }
    let mut graph = Graph::parse(opts, spec).map_err(invalid)?;
    let mut events = Events::new(opts, out)?;
    let mut counts = vec![0u64; graph.outputs];
    let mut ordinal = 0;
    let selected = (0..graph.outputs)
        .map(|_| opts.select.matches("video", &mut ordinal))
        .collect::<Vec<_>>();
    let limit = opts
        .intervals
        .first()
        .and_then(|v| v.packets)
        .unwrap_or(u64::MAX);
    if opts.frame.enabled() || opts.packet.enabled() || opts.count_packets || opts.count_frames {
        let mut n = 0;
        while n < limit {
            let Some(frame) = graph.next().map_err(invalid)? else {
                break;
            };
            if !selected[frame.n] {
                continue;
            }
            counts[frame.n] += 1;
            n += 1;
            if opts.packet.enabled() {
                events.write_row("packet", report::packet(&graph.layout, &frame, opts))?;
            }
            if opts.frame.enabled() {
                events.write_row("frame", report::frame(&graph.layout, &frame, opts))?;
            }
        }
    }
    let summary = report::finish(opts, &graph.layout, &selected, &counts);
    events.finish(summary)?;
    Ok(0)
}
