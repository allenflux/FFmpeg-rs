//! 帧选择、时间戳表达式、淡入淡出和缩略图采样。表达式只在配置时编译一次。
//! 帧编号从零开始，时间 t 为秒，PTS 和 STARTPTS 为输入时基的刻度。
use super::{ColorRange, PixelFormat, Result, Size, VideoFrame, limits};
use std::rc::Rc;

pub(super) fn split(chain: &str) -> Result<Vec<&str>> {
    let mut quoted = false;
    let mut escape = false;
    let mut start = 0;
    let mut parts = vec![];
    for (i, ch) in chain.char_indices() {
        if escape {
            escape = false;
            continue;
        }
        match ch {
            '\\' => escape = true,
            '\'' => quoted = !quoted,
            ',' if !quoted => {
                parts.push(&chain[start..i]);
                start = i + 1;
            }
            _ => {}
        }
    }
    if quoted || escape {
        return Err("滤镜引号或转义未闭合".into());
    }
    parts.push(&chain[start..]);
    Ok(parts)
}

struct Parser<'a> {
    rest: &'a str,
    tokens: u8,
}

enum Expr {
    Constant(f64),
    Variable(usize),
    Unary(fn(f64) -> f64, Box<Self>),
    Binary(fn(f64, f64) -> f64, Box<Self>, Box<Self>),
    Between(Box<Self>, Box<Self>, Box<Self>),
}

impl Expr {
    fn eval(&self, vars: &[f64; 5]) -> Result<f64> {
        let n = match self {
            Self::Constant(n) => *n,
            Self::Variable(i) => vars[*i],
            Self::Unary(f, a) => f(a.eval(vars)?),
            Self::Binary(f, a, b) => f(a.eval(vars)?, b.eval(vars)?),
            Self::Between(x, a, b) => {
                if (a.eval(vars)?..=b.eval(vars)?).contains(&x.eval(vars)?) {
                    1.
                } else {
                    0.
                }
            }
        };
        if !n.is_finite() {
            return Err("滤镜时间表达式除零或溢出".into());
        }
        Ok(n)
    }
}

impl Parser<'_> {
    fn consume(&mut self, s: &str) -> bool {
        self.rest = self.rest.trim_start();
        if let Some(rest) = self.rest.strip_prefix(s) {
            self.rest = rest;
            true
        } else {
            false
        }
    }
    fn expect(&mut self, s: &str) -> Result<()> {
        if !self.consume(s) {
            return Err(format!("滤镜表达式缺少 {s}").into());
        }
        Ok(())
    }
    fn read(&mut self, prec: u8, depth: u8) -> Result<Box<Expr>> {
        if depth > 16 || self.tokens >= 100 {
            return Err("时间表达式过长或嵌套过深".into());
        }
        self.tokens += 1;
        let mut a = if self.consume("(") {
            let a = self.read(0, depth + 1)?;
            self.expect(")")?;
            a
        } else if self.consume("-") {
            Box::new(Expr::Unary(|x| -x, self.read(3, depth + 1)?))
        } else {
            let n = self
                .rest
                .bytes()
                .take_while(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.'))
                .count();
            let (name, s) = self.rest.split_at(n);
            self.rest = s;
            Box::new(match name {
                "N" | "n" => Expr::Variable(0),
                "PTS" | "pts" => Expr::Variable(1),
                "STARTPTS" | "start_pts" => Expr::Variable(2),
                "TB" => Expr::Variable(3),
                "T" | "t" => Expr::Variable(4),
                "not" | "trunc" | "floor" | "ceil" | "abs" => {
                    self.expect("(")?;
                    let var = self.read(0, depth + 1)?;
                    self.expect(")")?;
                    Expr::Unary(
                        match name {
                            "trunc" => f64::trunc,
                            "floor" => f64::floor,
                            "ceil" => f64::ceil,
                            "abs" => f64::abs,
                            _ => |n| if n == 0. { 1. } else { 0. },
                        },
                        var,
                    )
                }
                "mod" | "gt" | "lt" | "gte" | "lte" | "eq" | "between" | "min" | "max" => {
                    self.expect("(")?;
                    let a = self.read(0, depth + 1)?;
                    self.expect(",")?;
                    let b = self.read(0, depth + 1)?;
                    let call = if name == "between" {
                        self.expect(",")?;
                        Expr::Between(a, b, self.read(0, depth + 1)?)
                    } else {
                        Expr::Binary(
                            match name {
                                "mod" => |a, b| a % b,
                                "gt" => |a, b| f64::from(a > b),
                                "lt" => |a, b| f64::from(a < b),
                                "gte" => |a, b| f64::from(a >= b),
                                "lte" => |a, b| f64::from(a <= b),
                                "min" => f64::min,
                                "max" => f64::max,
                                _ => |a, b| f64::from(a == b),
                            },
                            a,
                            b,
                        )
                    };
                    self.expect(")")?;
                    call
                }
                _ => {
                    let n = name
                        .parse::<f64>()
                        .map_err(|_| format!("不支持的滤镜时间变量 {name}"))?;
                    if !n.is_finite() {
                        return Err("滤镜参数必须为有限数".into());
                    }
                    Expr::Constant(n)
                }
            })
        };
        loop {
            self.rest = self.rest.trim_start();
            let op = self.rest.as_bytes().first().copied();
            let strength = match op {
                Some(b'+' | b'-') => 1,
                Some(b'*' | b'/') => 2,
                _ => break,
            };
            if strength < prec {
                break;
            }
            self.rest = &self.rest[1..];
            let b = self.read(strength + 1, depth + 1)?;
            a = Box::new(Expr::Binary(
                match op {
                    Some(b'+') => |a, b| a + b,
                    Some(b'-') => |a, b| a - b,
                    Some(b'*') => |a, b| a * b,
                    _ => |a, b| a / b,
                },
                a,
                b,
            ));
        }
        Ok(a)
    }
}

pub(super) struct Timing {
    expr: Box<Expr>,
    index: u64,
    start: Option<i64>,
    tb: f64,
    select: bool,
}

impl Timing {
    pub(super) fn new(args: &str, tb: f64, select: bool) -> Result<Self> {
        let spec = args
            .strip_prefix("expr=")
            .unwrap_or(args)
            .trim_matches('\'')
            .replace("\\,", ",");
        let mut parser = Parser {
            rest: &spec,
            tokens: 0,
        };
        let expr = parser.read(0, 0)?;
        if !parser.rest.trim().is_empty() {
            return Err("时间表达式包含多余字符".into());
        }
        Ok(Self {
            expr,
            index: 0,
            start: None,
            tb,
            select,
        })
    }
    pub(super) fn apply(&mut self, mut f: Rc<VideoFrame>) -> Result<Option<Rc<VideoFrame>>> {
        let pts = f.pts.unwrap_or(0);
        let start = self.start.get_or_insert(pts);
        let value = self.expr.eval(&[
            self.index as f64,
            pts as f64,
            *start as f64,
            self.tb,
            pts as f64 * self.tb,
        ])?;
        self.index = self.index.saturating_add(1);
        if self.select {
            return Ok((value != 0.).then_some(f));
        }
        if value <= i64::MIN as f64 || value >= i64::MAX as f64 {
            return Err("setpts 结果超出时间戳范围".into());
        }
        Rc::make_mut(&mut f).pts = Some(value as i64);
        Ok(Some(f))
    }
}

pub(super) struct Fade {
    out: bool,
    start_frame: u64,
    count: u64,
    start: f64,
    duration: f64,
    index: u64,
    tb: f64,
    black: i32,
}
impl Fade {
    pub(super) fn new(args: &str, tb: f64, range: ColorRange, fmt: PixelFormat) -> Result<Self> {
        if !matches!(
            fmt,
            PixelFormat::Yuv420p | PixelFormat::Yuv422p | PixelFormat::Yuv444p
        ) {
            return Err("fade 需要 8 位平面 YUV".into());
        }
        let mut f = Self {
            out: false,
            start_frame: 0,
            count: 25,
            start: 0.,
            duration: 0.,
            index: 0,
            tb,
            black: if range == ColorRange::Full { 0 } else { 16 },
        };
        for (i, opt) in args.split(':').filter(|s| !s.is_empty()).enumerate() {
            let (key, v) = opt.split_once('=').unwrap_or((
                match i {
                    0 => "t",
                    1 => "s",
                    2 => "n",
                    _ => "",
                },
                opt,
            ));
            match key {
                "t" | "type" => {
                    f.out = match v {
                        "in" | "0" => false,
                        "out" | "1" => true,
                        _ => return Err("fade 只支持 in 或 out".into()),
                    }
                }
                "s" | "start_frame" => f.start_frame = v.parse()?,
                "n" | "nb_frames" => f.count = v.parse()?,
                "st" | "start_time" => f.start = v.parse()?,
                "d" | "duration" => f.duration = v.parse()?,
                "c" | "color" if v == "black" => {}
                _ => return Err(format!("不支持的 fade 参数 {key}").into()),
            }
        }
        if !f.start.is_finite()
            || !f.duration.is_finite()
            || f.start < 0.
            || f.duration < 0.
            || f.count == 0
        {
            return Err("fade 参数超出范围".into());
        }
        Ok(f)
    }

    pub(super) fn apply(&mut self, mut frame: Rc<VideoFrame>) -> Result<Rc<VideoFrame>> {
        let t = frame.pts.unwrap_or(0) as f64 * self.tb;
        let progress = if self.index < self.start_frame || t < self.start {
            0.
        } else if self.duration > 0. {
            (t - self.start) / self.duration
        } else {
            (self.index - self.start_frame) as f64 / self.count as f64
        };
        let mut weight = (progress.clamp(0., 1.) * 65536.).round() as i32;
        if self.out {
            weight = 65536 - weight
        }
        self.index = self.index.saturating_add(1);
        if weight != 65536 {
            for (idx, plane) in Rc::make_mut(&mut frame).planes.iter_mut().enumerate() {
                let target = if idx == 0 { self.black } else { 128 };
                for v in plane.iter_mut() {
                    *v = (target + (((*v as i32 - target) * weight + 32768) >> 16)) as u8
                }
            }
        }
        Ok(frame)
    }
}

// 每批选出颜色直方图最接近该批平均值的帧。缓存数量和像素量均在配置时检查。
pub(super) struct Thumbnail {
    count: usize,
    frames: Vec<(Rc<VideoFrame>, Box<[u32; 768]>)>,
    sum: Box<[u64; 768]>,
}
impl Thumbnail {
    pub(super) fn new(args: &str, size: Size, fmt: PixelFormat) -> Result<Self> {
        let count = if args.is_empty() {
            100
        } else {
            args.strip_prefix("n=").unwrap_or(args).parse::<usize>()?
        };
        if !matches!(
            fmt,
            PixelFormat::Yuv420p | PixelFormat::Yuv422p | PixelFormat::Yuv444p
        ) {
            return Err("thumbnail 需要 8 位平面 YUV".into());
        }
        if !(2..=1024).contains(&count)
            || (size.0 as usize * size.1 as usize * 4 + 4096) > limits::memory_bytes() / 3 / count
        {
            return Err("thumbnail 采样数量不合法或超出内存预算".into());
        }
        Ok(Self {
            count,
            frames: vec![],
            sum: Box::new([0; 768]),
        })
    }

    pub(super) fn push(&mut self, f: Rc<VideoFrame>) -> Result<Option<Rc<VideoFrame>>> {
        let mut hist = Box::new([0u32; 768]);
        let mut bytes = 0usize;
        for (plane, p) in f.planes.iter().take(3).enumerate() {
            bytes = bytes.checked_add(p.len()).ok_or("thumbnail 数据量溢出")?;
            if bytes + 4096 > limits::memory_bytes() / 3 / self.count {
                return Err("thumbnail 实际内存超过预算".into());
            }
            for &v in p {
                hist[plane * 256 + v as usize] += 1
            }
        }
        for (s, &n) in self.sum.iter_mut().zip(hist.iter()) {
            *s += n as u64
        }
        self.frames.push((f, hist));
        Ok(if self.frames.len() == self.count {
            self.flush()
        } else {
            None
        })
    }
    pub(super) fn flush(&mut self) -> Option<Rc<VideoFrame>> {
        let n = self.frames.len() as i128;
        let best = self
            .frames
            .iter()
            .enumerate()
            .min_by_key(|(_, (_, hist))| {
                hist.iter()
                    .zip(self.sum.iter())
                    .map(|(&v, &sum)| (v as i128 * n - sum as i128).pow(2))
                    .sum::<i128>()
            })?
            .0;
        let frame = self.frames.swap_remove(best).0;
        self.frames.clear();
        self.sum.fill(0);
        Some(frame)
    }
}
