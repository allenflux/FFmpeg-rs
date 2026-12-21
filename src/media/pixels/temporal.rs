// SPDX-License-Identifier: LGPL-2.1-or-later
//! 紧凑像素包的时域滤镜。每个阶段按需拉取上游帧，队列按完整帧字节数计入内存预算。
mod interpolate;
use super::*;
use crate::eval::Formula;
use rff_core::Result as PacketResult;
use std::collections::VecDeque;

pub(super) fn accepts(name: &str) -> bool {
    matches!(
        name,
        "framerate"
            | "tiltandshift"
            | "shuffleframes"
            | "separatefields"
            | "weave"
            | "telecine"
            | "tblend"
            | "select"
            | "settb"
            | "setpts"
            | "trim"
    )
}
fn first_field(v: &str) -> Result<usize> {
    Ok(match v {
        "0" | "top" | "t" => 0,
        "1" | "bottom" | "b" => 1,
        _ => return Err("首场顺序无效".into()),
    })
}
fn action(v: &str) -> Result<usize> {
    Ok(match v {
        "none" | "0" => 0,
        "frame" | "1" => 1,
        "black" | "2" => 2,
        _ => return Err("移轴填充方式无效".into()),
    })
}
fn ratio(a: i64, b: i64) -> Result<Rational> {
    if a <= 0 || b <= 0 {
        return Err("时间基必须为正数".into());
    }
    let (mut x, mut y) = (a, b);
    while y != 0 {
        (x, y) = (y, x % y);
    }
    Ok(Rational::new((a / x).try_into()?, (b / x).try_into()?))
}
fn rescale(n: i64, tb: Rational, out: Rational) -> i64 {
    let r = |v: Rational| crate::AVRational {
        num: v.num,
        den: v.den,
    };
    crate::av_rescale_q(n, r(tb), r(out))
}
fn stamp(pkt: &mut Packet, pts: i64, tb: Rational) {
    pkt.time_base = tb;
    pkt.pts = Some(pts);
    pkt.dts = Some(pts);
}

#[derive(Default)]
struct Trim {
    start: Option<f64>,
    end: Option<f64>,
    duration: Option<f64>,
    first: Option<i64>,
    last: Option<i64>,
    start_pts: Option<i64>,
    end_pts: Option<i64>,
}
impl Trim {
    fn parse(opts: &str) -> Result<Self> {
        let mut t = Self::default();
        for (k, v) in fields(
            opts,
            &[
                "start",
                "end",
                "start_pts",
                "end_pts",
                "duration",
                "start_frame",
                "end_frame",
            ],
        ) {
            match k {
                "start" => t.start = Some(crate::options::seconds(v)?),
                "end" => t.end = Some(crate::options::seconds(v)?),
                "duration" => t.duration = Some(crate::options::seconds(v)?),
                "start_pts" => t.start_pts = Some(v.parse()?),
                "end_pts" => t.end_pts = Some(v.parse()?),
                "start_frame" => t.first = Some(v.parse()?),
                "end_frame" => t.last = Some(v.parse()?),
                _ => return Err("无效的时间裁剪选项".into()),
            }
        }
        Ok(t)
    }
    fn ticks(&mut self, tb: Rational) {
        let tick = |s: f64| rescale((s * 1e6).round() as i64, Rational::new(1, 1_000_000), tb);
        if let Some(v) = self.start {
            self.start_pts = Some(self.start_pts.unwrap_or(i64::MAX).min(tick(v)));
        }
        if let Some(v) = self.end {
            self.end_pts = Some(self.end_pts.unwrap_or(i64::MIN).max(tick(v)));
        }
        self.duration = self.duration.map(|s| tick(s) as f64);
    }
}
struct Tilt {
    live: bool,
    start: usize,
    end: usize,
    hold: usize,
    len: usize,
    sx: usize,
    black: u8,
}
impl Tilt {
    fn parse(opts: &str, fmt: Format, w: usize) -> Result<Self> {
        let sx = match fmt.name() {
            "yuv444p" | "yuvj444p" | "yuvj440p" => 0,
            "yuv420p" | "yuv422p" | "yuvj420p" | "yuvj422p" => 1,
            "yuv410p" => 2,
            _ => return Err("移轴滤镜需要 8 位 YUV 平面".into()),
        };
        let mut t = Self {
            live: true,
            start: 0,
            end: 0,
            hold: 0,
            len: w,
            sx,
            black: if fmt.name().starts_with("yuvj") {
                0
            } else {
                16
            },
        };
        for (k, v) in fields(opts, &["tilt", "start", "end", "hold", "pad"]) {
            match k {
                "tilt" => {
                    t.live = match v {
                        "0" => false,
                        "1" => true,
                        _ => return Err("移轴开关无效".into()),
                    }
                }
                "start" => t.start = action(v)?,
                "end" => t.end = action(v)?,
                "hold" => t.hold = v.parse::<u32>()? as usize,
                "pad" => t.len = w.saturating_sub(v.parse::<usize>()?).max(1),
                _ => return Err("移轴选项无效".into()),
            }
        }
        if t.start != 0 && t.hold == 0 {
            t.hold = w;
        }
        Ok(t)
    }
    fn emit(&mut self, layout: &Layout, q: &mut VecDeque<Packet>) -> PacketResult<Packet> {
        let n = q.len();
        if n == 0 {
            return Err(Error::Eof);
        }
        let mut data = vec![0; layout.total];
        let mut offset = 0;
        // 一列来自一帧，最后不足一个窗口时，补黑或重复最后有效帧。
        // 同一色度样本会被多次写入，直接取该采样区域最右侧亮度列的来源。
        for p in 0..3 {
            let stride = layout.lines[p];
            let shift = if p == 0 { 0 } else { self.sx };
            let fill = if p == 0 { self.black } else { 128 };
            for x in 0..stride {
                let col = (((x + 1) << shift) - 1).min(layout.lines[0] - 1);
                let src = if self.start == 2 && col < self.hold.min(layout.lines[0]) {
                    None
                } else if col < n {
                    Some((col.saturating_sub(self.hold), if self.live { x } else { 0 }))
                } else if self.end == 1 {
                    Some(((n - 1).saturating_sub(self.hold), x))
                } else {
                    None
                };
                for base in (offset..offset + layout.sizes[p]).step_by(stride) {
                    data[base + x] = src.map_or(fill, |(idx, j)| q[idx].data[base + j]);
                }
            }
            offset += layout.sizes[p];
        }
        self.hold = self.hold.saturating_sub(1);
        let mut p = q.pop_front().ok_or(Error::Eof)?;
        p.data = data;
        Ok(p)
    }
}
struct Layout {
    lines: [usize; 4],
    sizes: [usize; 4],
    total: usize,
}
impl Layout {
    fn new(fmt: Format, size: Size) -> Result<Self> {
        let (lines, sizes) = fmt.layout(size)?;
        Ok(Self {
            lines,
            sizes,
            total: sizes.iter().sum(),
        })
    }
    fn rows(&self) -> impl Iterator<Item = (usize, usize, usize)> + '_ {
        let mut base = 0;
        self.lines
            .into_iter()
            .zip(self.sizes)
            .filter(|(w, h)| *w > 0 && *h > 0)
            .map(move |(w, h)| {
                let offset = base;
                base += h;
                (offset, w, h / w)
            })
    }
    fn field(&self, field: usize, output: &Layout, p: &Packet) -> Vec<u8> {
        let mut out = Vec::with_capacity(output.total);
        for ((base, w, _), (_, _, h)) in self.rows().zip(output.rows()) {
            for y in 0..h {
                let x = base + (2 * y + field) * w;
                out.extend_from_slice(&p.data[x..x + w]);
            }
        }
        out
    }
    fn weave(&self, first: usize, output: &Layout, a: &Packet, b: &Packet) -> Vec<u8> {
        let mut out = Vec::with_capacity(output.total);
        for ((base, w, _), (_, _, h)) in self.rows().zip(output.rows()) {
            for y in 0..h {
                let x = base + y / 2 * w;
                let src = if y % 2 == first { a } else { b };
                out.extend_from_slice(&src.data[x..x + w]);
            }
        }
        out
    }
    fn merge(&self, first: usize, mut old: Packet, new: &Packet) -> Packet {
        for (base, w, h) in self.rows() {
            for y in ((1 - first)..h).step_by(2) {
                let x = base + y * w;
                old.data[x..x + w].copy_from_slice(&new.data[x..x + w]);
            }
        }
        old
    }
}
fn fields<'a>(
    s: &'a str,
    keys: &'static [&'static str],
) -> impl Iterator<Item = (&'a str, &'a str)> {
    s.split(':')
        .enumerate()
        .filter(|(_, v)| !v.is_empty())
        .map(move |(i, v)| {
            v.split_once('=')
                .unwrap_or((keys.get(i).copied().unwrap_or(""), v))
        })
}
enum Op {
    Interpolate(Box<interpolate::Interpolation>),
    Tilt(Tilt),
    Shuffle(Vec<i32>),
    Separate,
    Weave(usize),
    Telecine(usize, Vec<u8>),
    Blend(String),
    Select(Formula),
    SetTimebase(Rational),
    SetPts(Formula, bool),
    Trim(Trim),
}
pub(super) struct Stage {
    op: Op,
    src: Layout,
    dst: Layout,
    pub size: Size,
    pub fmt: Format,
    pub cache: usize,
}
impl Stage {
    pub fn parse(name: &str, opts: &str, fmt: Format, size: Size) -> Result<Self> {
        let src = Layout::new(fmt, size)?;
        let mut dims = size;
        let mut frames = 0;
        let op = match name {
            "framerate" => {
                frames = 2;
                Op::Interpolate(Box::new(interpolate::Interpolation::parse(opts, fmt)?))
            }
            "tiltandshift" => {
                let t = Tilt::parse(opts, fmt, size.0)?;
                frames = t.len;
                Op::Tilt(t)
            }
            "shuffleframes" => {
                let value = opts.strip_prefix("mapping=").unwrap_or(opts);
                let map = if value.is_empty() {
                    vec![0]
                } else {
                    value
                        .split(['|', ' '])
                        .map(str::parse)
                        .collect::<std::result::Result<Vec<i32>, _>>()?
                };
                if map.len() > 65536 || map.iter().any(|&v| v < -1 || v >= map.len() as i32) {
                    return Err("帧重排下标越界".into());
                }
                frames = map.len();
                Op::Shuffle(map)
            }
            "separatefields" if opts.is_empty() => {
                dims.1 /= 2;
                frames = 1;
                Op::Separate
            }
            "weave" => {
                dims.1 = dims.1.checked_mul(2).ok_or("交织高度溢出")?;
                frames = 2;
                Op::Weave(if opts.is_empty() {
                    0
                } else {
                    first_field(opts.strip_prefix("first_field=").unwrap_or(opts))?
                })
            }
            "telecine" => {
                let (mut first, mut pattern) = (0, "23");
                for (k, v) in fields(opts, &["first_field", "pattern"]) {
                    match k {
                        "first_field" => first = first_field(v)?,
                        "pattern" => pattern = v,
                        _ => return Err("无效的场重复参数".into()),
                    }
                }
                if pattern.len() > 65536
                    || !pattern.bytes().all(|v| v.is_ascii_digit())
                    || !pattern.bytes().any(|v| v != b'0')
                {
                    return Err("无效的场重复模式".into());
                }
                frames = 6;
                Op::Telecine(first, pattern.bytes().map(|v| v - b'0').collect())
            }
            "tblend" => {
                let mode = opts
                    .strip_prefix("all_mode=")
                    .ok_or("仅支持统一时域混合模式")?;
                if !matches!(
                    mode,
                    "difference128"
                        | "grainextract"
                        | "grainmerge"
                        | "average"
                        | "difference"
                        | "darken"
                        | "lighten"
                        | "addition"
                        | "subtract"
                        | "multiply"
                        | "and"
                        | "or"
                        | "xor"
                        | "normal"
                ) || !matches!(
                    fmt.name(),
                    "gray"
                        | "yuv420p"
                        | "yuv422p"
                        | "yuv444p"
                        | "yuva420p"
                        | "yuva422p"
                        | "yuva444p"
                        | "gbrp"
                        | "gbrap"
                ) {
                    return Err("不支持该时域混合模式或像素格式".into());
                }
                frames = 2;
                Op::Blend(mode.into())
            }
            "select" => {
                let value = opts
                    .strip_prefix("expr=")
                    .or_else(|| opts.strip_prefix("e="))
                    .unwrap_or(opts);
                Op::Select(
                    Formula::compile(
                        if value.is_empty() { "1" } else { value },
                        &[
                            "n",
                            "t",
                            "pts",
                            "TB",
                            "selected_n",
                            "prev_selected_n",
                            "prev_selected_pts",
                            "prev_selected_t",
                            "start_pts",
                            "start_t",
                            "key",
                        ],
                    )
                    .map_err(|_| "帧选择表达式无效")?,
                )
            }
            "settb" => {
                let value = opts
                    .strip_prefix("expr=")
                    .or_else(|| opts.strip_prefix("tb="))
                    .unwrap_or(opts);
                let (a, b) = value.split_once('/').ok_or("时间基需要分数")?;
                Op::SetTimebase(ratio(a.parse()?, b.parse()?)?)
            }
            "setpts" => {
                let mut strip = false;
                let mut expr = "PTS";
                for (k, v) in fields(opts, &["expr", "strip_fps"]) {
                    match k {
                        "expr" => expr = v,
                        "strip_fps" => {
                            strip = match v {
                                "1" | "true" => true,
                                "0" | "false" => false,
                                _ => return Err("无效的帧率标志".into()),
                            }
                        }
                        _ => return Err("无效的时间戳参数".into()),
                    }
                }
                Op::SetPts(
                    Formula::compile(
                        expr,
                        &[
                            "N",
                            "PTS",
                            "T",
                            "TB",
                            "STARTPTS",
                            "STARTT",
                            "PREV_INPTS",
                            "PREV_OUTPTS",
                        ],
                    )
                    .map_err(|_| "时间戳表达式无效")?,
                    strip,
                )
            }
            "trim" => Op::Trim(Trim::parse(opts)?),
            _ => return Err("无效的时域滤镜选项".into()),
        };
        let dst = Layout::new(fmt, dims)?;
        if matches!(op, Op::Separate)
            && src
                .rows()
                .zip(dst.rows())
                .any(|((_, _, a), (_, _, b))| a != 2 * b)
        {
            return Err("逐场分离要求各平面高度为偶数".into());
        }
        let cache = (src.total + std::mem::size_of::<Packet>())
            .checked_mul(frames)
            .ok_or("时域缓存溢出")?;
        Ok(Self {
            op,
            src,
            dst,
            size: dims,
            fmt,
            cache,
        })
    }
    pub fn wrap(
        mut self,
        source: Box<dyn Demuxer>,
        stream: &mut Stream,
    ) -> Result<Box<dyn Demuxer>> {
        let tb = stream.time_base;
        let mut num = i64::from(tb.num);
        let mut den = i64::from(tb.den);
        match &mut self.op {
            Op::Interpolate(i) => {
                num = i.rate.1.into();
                den = i.rate.0.into();
            }
            Op::Separate => den *= 2,
            Op::Weave(_) => num *= 2,
            Op::Telecine(_, pattern) => {
                num *= 2 * pattern.len() as i64;
                den *= pattern.iter().map(|&v| i64::from(v)).sum::<i64>();
            }
            Op::SetTimebase(to) => {
                num = to.num.into();
                den = to.den.into();
            }
            Op::Trim(t) => t.ticks(tb),
            _ => (),
        }
        stream.width = self.size.0.try_into()?;
        stream.height = self.size.1.try_into()?;
        stream.time_base = ratio(num, den)?;
        stream.duration = stream.duration.map(|n| rescale(n, tb, stream.time_base));
        stream.nb_frames = None;
        Ok(Box::new(Temporal {
            stage: self,
            source,
            stream: stream.clone(),
            q: VecDeque::new(),
            available: VecDeque::new(),
            saved: None,
            pos: 0,
            n: 0,
            count: 0,
            origin: None,
            prev_pts: f64::NAN,
            prev_n: f64::NAN,
            last: f64::NAN,
        }))
    }
}

struct Temporal {
    stage: Stage,
    source: Box<dyn Demuxer>,
    stream: Stream,
    q: VecDeque<Packet>,
    available: VecDeque<Packet>,
    saved: Option<Packet>,
    pos: usize,
    n: i64,
    count: i64,
    origin: Option<i64>,
    prev_pts: f64,
    prev_n: f64,
    last: f64,
}
fn blend(mode: &str, a: u8, b: u8) -> u8 {
    let (x, y) = (i32::from(a), i32::from(b));
    match mode {
        "grainextract" | "difference128" => (128 + x - y).clamp(0, 255) as u8,
        "grainmerge" => (x + y - 128).clamp(0, 255) as u8,
        "average" => ((x + y) / 2) as u8,
        "difference" => a.abs_diff(b),
        "darken" => a.min(b),
        "lighten" => a.max(b),
        "addition" => a.saturating_add(b),
        "subtract" => a.saturating_sub(b),
        "multiply" => (x * y / 255) as u8,
        "and" => a & b,
        "or" => a | b,
        "xor" => a ^ b,
        _ => a,
    }
}
impl Demuxer for Temporal {
    fn read_header(&mut self) -> PacketResult<Vec<Stream>> {
        Ok(vec![self.stream.clone()])
    }
    fn read_packet(&mut self) -> PacketResult<Packet> {
        let tb = self.stream.time_base;
        if let Op::Interpolate(i) = &mut self.stage.op {
            return i.next(&mut *self.source, &self.stage.src, tb);
        }
        let unit = f64::from(tb.num) / f64::from(tb.den);
        loop {
            if let Some(p) = self.available.pop_front() {
                return Ok(p);
            }
            let need = match &self.stage.op {
                Op::Tilt(t) => t.len,
                Op::Weave(_) => 2,
                Op::Shuffle(m) => m.len(),
                _ => 1,
            };
            while self.q.len() < need {
                match self.source.read_packet() {
                    Ok(p) => {
                        if p.data.len() != self.stage.src.total {
                            return Err(Error::invalid("时域输入尺寸发生改变"));
                        }
                        self.q.push_back(p);
                    }
                    Err(Error::Eof) if matches!(self.stage.op, Op::Tilt(_)) => break,
                    Err(e) => return Err(e),
                }
            }
            match &mut self.stage.op {
                Op::Tilt(t) => return t.emit(&self.stage.src, &mut self.q),
                Op::Shuffle(map) => {
                    let i = self.pos;
                    let j = map[i];
                    let packet = if j >= 0 {
                        let mut p = self.q[j as usize].clone();
                        p.pts = self.q[i].pts;
                        p.dts = p.pts;
                        Some(p)
                    } else {
                        None
                    };
                    self.pos += 1;
                    if self.pos == map.len() {
                        self.pos = 0;
                        self.q.clear();
                    }
                    if let Some(p) = packet {
                        return Ok(p);
                    }
                    continue;
                }
                _ => (),
            }
            let mut p = self.q.pop_front().ok_or(Error::Eof)?;
            let pts = p.pts.unwrap_or(self.n);
            let n = self.n;
            self.n += 1;
            let origin = *self.origin.get_or_insert(pts);
            match &mut self.stage.op {
                Op::Separate => {
                    // 裸帧没有先顶场标志，按原版先输出底场。
                    let mut second = p.clone();
                    second.data = self.stage.src.field(0, &self.stage.dst, &p);
                    p.data = self.stage.src.field(1, &self.stage.dst, &p);
                    stamp(&mut p, pts.saturating_mul(2), tb);
                    let delta = second.duration;
                    stamp(&mut second, pts.saturating_mul(2).saturating_add(delta), tb);
                    self.available.push_back(second);
                }
                Op::Weave(first) => {
                    let b = self.q.pop_front().ok_or(Error::Eof)?;
                    p.data = self.stage.src.weave(*first, &self.stage.dst, &p, &b);
                    stamp(
                        &mut p,
                        b.pts.unwrap_or_else(|| pts.saturating_add(1)) / 2,
                        tb,
                    );
                }
                Op::Telecine(first, pattern) => {
                    let mut fields = pattern[self.pos];
                    self.pos = (self.pos + 1) % pattern.len();
                    if fields == 0 {
                        continue;
                    }
                    if let Some(old) = self.saved.take() {
                        self.available
                            .push_back(self.stage.src.merge(*first, old, &p));
                        fields -= 1;
                    }
                    while fields >= 2 {
                        self.available.push_back(p.clone());
                        fields -= 2;
                    }
                    if fields != 0 {
                        self.saved = Some(p);
                    }
                    for out in &mut self.available {
                        stamp(out, origin.saturating_add(self.count), tb);
                        self.count += 1;
                    }
                    continue;
                }
                Op::Blend(mode) => {
                    let Some(prev) = self.saved.replace(p.clone()) else {
                        continue;
                    };
                    for (a, b) in p.data.iter_mut().zip(prev.data) {
                        *a = blend(mode, *a, b);
                    }
                }
                Op::Select(expr) => {
                    let time = pts as f64 * unit;
                    let v = expr
                        .evaluate(&[
                            n as f64,
                            time,
                            pts as f64,
                            unit,
                            self.count as f64,
                            self.prev_n,
                            self.prev_pts,
                            self.prev_pts * unit,
                            origin as f64,
                            origin as f64 * unit,
                            1.,
                        ])
                        .map_err(|_| Error::invalid("帧选择条件求值失败"))?;
                    if v == 0. {
                        continue;
                    }
                    self.prev_n = n as f64;
                    self.prev_pts = pts as f64;
                    self.count += 1;
                }
                Op::SetTimebase(to) => {
                    let out = rescale(pts, p.time_base, *to);
                    p.duration = rescale(p.duration, p.time_base, *to);
                    stamp(&mut p, out, *to);
                }
                Op::SetPts(expr, strip) => {
                    let out = expr
                        .evaluate(&[
                            n as f64,
                            pts as f64,
                            pts as f64 * unit,
                            unit,
                            origin as f64,
                            origin as f64 * unit,
                            self.prev_pts,
                            self.last,
                        ])
                        .map_err(|_| Error::invalid("时间戳求值失败"))?;
                    if !out.is_finite() {
                        return Err(Error::invalid("时间戳非有限值"));
                    }
                    self.prev_pts = pts as f64;
                    self.last = out.trunc();
                    stamp(&mut p, out as i64, tb);
                    if *strip {
                        p.duration = 0;
                    }
                }
                Op::Trim(t) => {
                    if t.first.is_some() || t.start_pts.is_some() {
                        if !(t.first.is_some_and(|v| n >= v)
                            || t.start_pts.is_some_and(|v| pts >= v))
                        {
                            continue;
                        }
                        self.origin = Some(pts);
                        t.first = None;
                        t.start_pts = None;
                    }
                    let start = *self.origin.get_or_insert(pts);
                    let limit = t.duration.map(|v| start.saturating_add(v as i64));
                    if (t.last.is_some() || t.end_pts.is_some() || limit.is_some())
                        && !(t.last.is_some_and(|v| n < v)
                            || t.end_pts.is_some_and(|v| pts < v)
                            || limit.is_some_and(|v| pts < v))
                    {
                        return Err(Error::Eof);
                    }
                }
                Op::Interpolate(_) | Op::Tilt(_) | Op::Shuffle(_) => unreachable!(),
            }
            return Ok(p);
        }
    }
}
