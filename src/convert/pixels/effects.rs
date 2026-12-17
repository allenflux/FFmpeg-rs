// SPDX-License-Identifier: LGPL-2.1-or-later
//! 对解包后的整数分量执行滤镜，避免不同字节序和位深各写一套采样循环。
use super::*;

pub(crate) enum Effect {
    Unsharp(Box<unsharp::Unsharp>),
    Shuffle([usize; 4]),
    Hue {
        expr: Box<[crate::eval::Formula; 3]>,
        radians: bool,
        rate: f64,
    },
    Colorize([u16; 3], f32),
    Limit {
        low: i32,
        high: i32,
        planes: u8,
        limited: bool,
    },
    Fade(Fade),
    Flood {
        origin: Size,
        from: [i32; 4],
        to: [u16; 4],
    },
    Mix(Box<[[f64; 4]; 4]>),
    Negate(u8, Option<Box<crate::eval::Formula>>),
    ChromaNr {
        thresholds: [f32; 4],
        size: Size,
        step: Size,
        euclidean: bool,
    },
    ChromaKey {
        color: [i32; 2],
        similarity: f64,
        blend: f64,
        hold: bool,
    },
    Background {
        threshold: f32,
        similarity: f32,
        blend: f32,
        previous: Option<[Vec<u16>; 3]>,
    },
    Shift {
        offsets: [[i32; 2]; 4],
        wrap: bool,
    },
    BitNoise {
        mask: u16,
        show: bool,
    },
    Pixelize {
        size: Size,
        mode: u8,
        planes: u8,
    },
    Balance {
        weights: [f32; 9],
        preserve: bool,
    },
}

pub(super) fn args<'a, const N: usize>(
    opts: &'a str,
    names: [&str; N],
    mut values: [&'a str; N],
) -> Result<[&'a str; N]> {
    let mut pos = 0;
    for field in opts.split(':').filter(|s| !s.is_empty()) {
        if let Some((key, v)) = field.split_once('=') {
            let i = names
                .iter()
                .position(|n| n.split('|').any(|s| s == key))
                .ok_or_else(|| format!("未知像素滤镜参数 {key}"))?;
            values[i] = v;
            pos = N;
        } else {
            *values.get_mut(pos).ok_or("滤镜参数位置错误")? = field;
            pos += 1;
        }
    }
    Ok(values)
}

pub(super) fn number<T: std::str::FromStr + PartialOrd>(v: &str, lo: T, hi: T) -> Result<T> {
    v.parse()
        .ok()
        .filter(|v| *v >= lo && *v <= hi)
        .ok_or_else(|| format!("无效的滤镜参数 {v}").into())
}
pub(super) fn flag(v: &str) -> Result<bool> {
    match v {
        "0" | "false" | "no" | "off" => Ok(false),
        "1" | "true" | "yes" | "on" => Ok(true),
        _ => Err("无效的布尔值".into()),
    }
}

impl Effect {
    pub fn accepts(name: &str) -> bool {
        matches!(
            name,
            "unsharp"
                | "shuffleplanes"
                | "hue"
                | "colorize"
                | "limiter"
                | "fade"
                | "floodfill"
                | "colorchannelmixer"
                | "negate"
                | "chromanr"
                | "chromahold"
                | "chromakey"
                | "backgroundkey"
                | "chromashift"
                | "rgbashift"
                | "bitplanenoise"
                | "pixelize"
                | "colorbalance"
        )
    }

    // 协商时必须检查全部四个映射。即使输入只有三平面，
    // 默认 map3=3 也要求先补充不透明的 alpha 平面。
    pub fn input_format(name: &str, opts: &str, fmt: Format) -> Result<Format> {
        let mut alpha = matches!(name, "chromakey" | "backgroundkey");
        let mut full = false;
        if name == "shuffleplanes" {
            let mapping = args(opts, ["map0", "map1", "map2", "map3"], ["0", "1", "2", "3"])?;
            for (i, val) in mapping.into_iter().enumerate() {
                let source = number(val, 0usize, 3)?;
                alpha |= source == 3;
                full |= matches!(i, 1 | 2) != matches!(source, 1 | 2);
            }
        }
        let mut target = fmt.name().to_string();
        if alpha
            && fmt.0.count == 3
            && (target.starts_with("yuv") && !target.starts_with("yuvj")
                || target.starts_with("gbrp"))
        {
            target.insert(3, 'a');
        }
        if full {
            target = target.replace("420", "444").replace("422", "444");
        }
        if target == fmt.name() {
            Ok(fmt)
        } else {
            Format::parse(&target)
        }
    }

    pub fn parse(name: &str, opts: &str, fmt: Format) -> Result<Self> {
        if fmt.float()
            || fmt.mono()
            || fmt.low_rgb()
            || fmt.xyz()
            || (!matches!(
                name,
                "colorbalance" | "colorchannelmixer" | "negate" | "fade"
            ) && fmt.0.planes() != fmt.0.count as usize)
        {
            return Err("该滤镜需要平面整数格式".into());
        }
        if matches!(
            name,
            "hue"
                | "colorize"
                | "chromanr"
                | "chromahold"
                | "chromakey"
                | "backgroundkey"
                | "chromashift"
        ) && (fmt.rgb() || fmt.gray())
        {
            return Err("色度滤镜需要 YUV 平面".into());
        }
        if matches!(name, "chromakey" | "backgroundkey") && fmt.0.count != 4 {
            return Err("抠像需要带透明平面的 YUVA 格式".into());
        }
        if matches!(name, "rgbashift" | "colorbalance" | "colorchannelmixer") && !fmt.rgb() {
            return Err("该滤镜需要 RGB 颜色分量".into());
        }
        Ok(match name {
            "unsharp" => Self::Unsharp(Box::new(unsharp::Unsharp::parse(opts)?)),
            "shuffleplanes" => {
                let a = args(opts, ["map0", "map1", "map2", "map3"], ["0", "1", "2", "3"])?;
                let mut map = [0; 4];
                let count = fmt.0.count as usize;
                for (i, c) in fmt.0.comp.iter().take(count).enumerate() {
                    let key = number(a[c.plane as usize], 0, count - 1)?;
                    let j = fmt.0.comp[..count]
                        .iter()
                        .position(|c| c.plane as usize == key)
                        .ok_or("无效的平面编号")?;
                    if (fmt.0.sx != 0 || fmt.0.sy != 0) && matches!(i, 1 | 2) != matches!(j, 1 | 2)
                    {
                        return Err("无法交换不同尺寸的平面".into());
                    }
                    map[i] = j;
                }
                Self::Shuffle(map)
            }
            "hue" => {
                if !matches!(fmt.depth(), 8 | 10) {
                    return Err("hue 仅实现八位和十位格式".into());
                }
                let [h, s, r, b] = args(opts, ["h", "s", "H", "b"], ["", "1", "", "0"])?;
                if !h.is_empty() && !r.is_empty() {
                    return Err("不能同时设置角度和弧度".into());
                }
                let expr = |v: &str| {
                    crate::eval::Formula::compile(v, &["n", "t", "pts", "r", "tb"])
                        .map_err(|_| "色相表达式无效")
                };
                let angle = if !r.is_empty() {
                    r
                } else if h.is_empty() {
                    "0"
                } else {
                    h
                };
                Self::Hue {
                    expr: Box::new([expr(angle)?, expr(s)?, expr(b)?]),
                    radians: !r.is_empty(),
                    rate: 1.,
                }
            }
            "colorize" => {
                let [h, s, l, mix] = args(
                    opts,
                    ["hue", "saturation", "lightness", "mix"],
                    ["0", "0.5", "0.5", "1"],
                )?;
                let h = number(h, 0f32, 360.)? / 360.;
                let s = number(s, 0f32, 1.)?;
                let l = number(l, 0f32, 1.)?;
                let q = if l < 0.5 { l * (1. + s) } else { l + s - l * s };
                let p = 2. * l - q;
                let [r, g, b] = [h + 1. / 3., h, h - 1. / 3.].map(|x| {
                    let t = if x < 0. {
                        x + 1.
                    } else if x > 1. {
                        x - 1.
                    } else {
                        x
                    };
                    f64::from(if s == 0. {
                        l
                    } else if t < 1. / 6. {
                        p + (q - p) * 6. * t
                    } else if t < 0.5 {
                        q
                    } else if t < 2. / 3. {
                        p + (q - p) * (2. / 3. - t) * 6.
                    } else {
                        p
                    })
                });
                let y = (0.21260 * r + 0.7152 * g + 0.0722 * b) * 219. / 255.;
                let u = (-0.11457 * r - 0.38543 * g + 0.5 * b) * 224. / 255. + 0.5;
                let v = (0.5 * r - 0.45415 * g - 0.04585 * b) * 224. / 255. + 0.5;
                Self::Colorize(
                    [y, u, v].map(|x| (x * ((1 << fmt.depth()) - 1) as f64) as u16),
                    number(mix, 0., 1.)?,
                )
            }
            "limiter" => {
                let [a, b, c] = args(opts, ["min", "max", "planes"], ["0", "65535", "15"])?;
                let limit = |v: &str| {
                    if v == "auto" {
                        Ok(-1)
                    } else {
                        number(v, -1, 65535)
                    }
                };
                Self::Limit {
                    low: limit(a)?,
                    high: limit(b)?,
                    planes: number(c, 0, 15)?,
                    limited: false,
                }
            }
            "fade" => Self::Fade(Fade::parse(opts, fmt)?),
            "floodfill" => {
                if fmt.0.sx != 0 || fmt.0.sy != 0 {
                    return Err("floodfill 要求各平面的尺寸相同".into());
                }
                let a = args(
                    opts,
                    ["x", "y", "s0", "s1", "s2", "s3", "d0", "d1", "d2", "d3"],
                    ["0"; 10],
                )?;
                let mut from = [0; 4];
                let mut to = [0; 4];
                for (i, c) in fmt.0.comp.iter().take(fmt.0.count as usize).enumerate() {
                    let plane = c.plane as usize;
                    from[i] = number(a[2 + plane], -1, 65535)?;
                    to[i] =
                        number(a[6 + plane], 0u16, u16::MAX)? & ((1u32 << fmt.depth()) - 1) as u16;
                }
                Self::Flood {
                    origin: (number(a[0], 0, 65535)?, number(a[1], 0, 65535)?),
                    from,
                    to,
                }
            }
            "colorchannelmixer" => {
                let a = args(
                    opts,
                    [
                        "rr", "rg", "rb", "ra", "gr", "gg", "gb", "ga", "br", "bg", "bb", "ba",
                        "ar", "ag", "ab", "aa",
                    ],
                    [
                        "1", "0", "0", "0", "0", "1", "0", "0", "0", "0", "1", "0", "0", "0", "0",
                        "1",
                    ],
                )?;
                let mut weights = [[0.; 4]; 4];
                for (v, s) in weights.iter_mut().flatten().zip(a) {
                    *v = number(s, -2., 2.)?;
                }
                Self::Mix(Box::new(weights))
            }
            "negate" => {
                let [c, alpha, en] = args(
                    opts,
                    ["components", "negate_alpha", "enable"],
                    ["", "0", ""],
                )?;
                let mut mask = if c.is_empty() { 7 } else { 0 };
                for k in c.split('+').filter(|s| !s.is_empty()) {
                    let i = if fmt.rgb() {
                        ["r", "g", "b", "a"]
                    } else {
                        ["y", "u", "v", "a"]
                    }
                    .iter()
                    .position(|s| *s == k)
                    .ok_or("无效的取反分量")?;
                    mask |= 1 << i;
                }
                if flag(alpha)? {
                    mask |= 8;
                }
                Self::Negate(
                    mask,
                    if en.is_empty() {
                        None
                    } else {
                        Some(Box::new(
                            crate::eval::Formula::compile(en, &["n", "t"])
                                .map_err(|_| "无效的启用条件")?,
                        ))
                    },
                )
            }
            "chromanr" => {
                let [a, w, h, x, y, b, c, d, m] = args(
                    opts,
                    [
                        "thres", "sizew", "sizeh", "stepw", "steph", "threy", "threu", "threv",
                        "distance",
                    ],
                    ["30", "5", "5", "1", "1", "200", "200", "200", "0"],
                )?;
                let thr = |s| number(s, 1f32, 200.);
                Self::ChromaNr {
                    thresholds: [thr(a)?, thr(b)?, thr(c)?, thr(d)?],
                    size: (number(w, 1, 100)?, number(h, 1, 100)?),
                    step: (number(x, 1, 50)?, number(y, 1, 50)?),
                    euclidean: match m {
                        "0" | "manhattan" => false,
                        "1" | "euclidean" => true,
                        _ => return Err("无效的色度距离类型".into()),
                    },
                }
            }
            "chromakey" | "chromahold" => {
                let [c, s, b, y] = args(
                    opts,
                    ["color", "similarity", "blend", "yuv"],
                    ["black", "0.01", "0", "0"],
                )?;
                let [r, g, blue, _] = crate::convert::parse_color(c)
                    .ok_or("无效的抠像颜色")?
                    .map(i32::from);
                let color = if flag(y)? {
                    [g, blue]
                } else {
                    // RGB_TO_U/V 用的是全范围十位定点系数。
                    [
                        128 + ((-173 * r - 339 * g + 512 * blue + 511) >> 10),
                        128 + ((512 * r - 429 * g - 83 * blue + 511) >> 10),
                    ]
                }
                .map(|x| x << (fmt.depth() - 8));
                Self::ChromaKey {
                    color,
                    similarity: f64::from(number(s, 0.00001f32, 1.)?),
                    blend: f64::from(number(b, 0f32, 1.)?),
                    hold: name == "chromahold",
                }
            }
            "backgroundkey" => {
                let [t, s, b] = args(
                    opts,
                    ["threshold", "similarity", "blend"],
                    ["0.08", "0.1", "0"],
                )?;
                Self::Background {
                    threshold: number(t, 0., 1.)?,
                    similarity: number(s, 0., 1.)?,
                    blend: number(b, 0., 1.)?,
                    previous: None,
                }
            }
            "chromashift" | "rgbashift" => {
                let mut offsets = [[0; 2]; 4];
                let parse = |s| number(s, -255, 255);
                let edge = if name == "chromashift" {
                    let [u, v, x, y, e] =
                        args(opts, ["cbh", "cbv", "crh", "crv", "edge"], ["0"; 5])?;
                    offsets[1] = [parse(u)?, parse(v)?];
                    offsets[2] = [parse(x)?, parse(y)?];
                    e
                } else {
                    let p = args(
                        opts,
                        ["rh", "rv", "gh", "gv", "bh", "bv", "ah", "av", "edge"],
                        ["0"; 9],
                    )?;
                    for (i, offset) in offsets.iter_mut().enumerate() {
                        *offset = [parse(p[2 * i])?, parse(p[2 * i + 1])?];
                    }
                    p[8]
                };
                Self::Shift {
                    offsets,
                    wrap: match edge {
                        "0" | "smear" => false,
                        "1" | "wrap" => true,
                        _ => return Err("未知的边缘操作".into()),
                    },
                }
            }
            "bitplanenoise" => {
                let [bit, show] = args(opts, ["bitplane", "filter"], ["1", "0"])?;
                Self::BitNoise {
                    mask: 1 << (number(bit, 1u8, 16)? - 1),
                    show: flag(show)?,
                }
            }
            "pixelize" => {
                let [w, h, mode, p] = args(
                    opts,
                    ["width|w", "height|h", "mode|m", "planes|p"],
                    ["16", "16", "avg", "15"],
                )?;
                Self::Pixelize {
                    size: (number(w, 1, 1024)?, number(h, 1, 1024)?),
                    mode: match mode {
                        "avg" | "0" => 0,
                        "min" | "1" => 1,
                        "max" | "2" => 2,
                        _ => return Err("无效的像素化模式".into()),
                    },
                    planes: number(p, 0, 15)?,
                }
            }
            "colorbalance" => {
                let v = args(
                    opts,
                    ["rs", "gs", "bs", "rm", "gm", "bm", "rh", "gh", "bh", "pl"],
                    ["0"; 10],
                )?;
                let mut weights = [0.; 9];
                for (i, val) in weights.iter_mut().enumerate() {
                    *val = number(v[i], -1., 1.)?;
                }
                Self::Balance {
                    weights,
                    preserve: flag(v[9])?,
                }
            }
            _ => return Err("未知像素滤镜".into()),
        })
    }

    pub fn set_rate(&mut self, fps: f64) {
        match self {
            Self::Fade(f) => f.set_rate(fps),
            Self::Hue { rate, .. } => *rate = fps,
            _ => (),
        }
    }
    pub fn keeps_frame(&self) -> bool {
        matches!(self, Self::Background { .. })
    }
}

impl Image {
    pub fn effect(mut self, e: &mut Effect, index: i64, time: f64) -> Result<Self> {
        let fmt = self.fmt;
        let depth = fmt.depth();
        let max = (1i32 << depth) - 1;
        let (w, h) = self.size;
        let (cw, ch) = fmt.dims(self.size, 1);
        let (sx, sy) = (fmt.0.sx, fmt.0.sy);
        let p = &mut self.planes;
        match e {
            Effect::Unsharp(filter) => filter.apply(&mut self)?,
            Effect::Shuffle(map) => {
                let source = std::mem::take(p);
                for i in 0..fmt.0.count as usize {
                    p[i] = source[map[i]].clone();
                }
            }
            Effect::Hue {
                expr,
                radians,
                rate,
            } => {
                let mut val = [0f32; 3];
                for (dst, e) in val.iter_mut().zip(expr.iter_mut()) {
                    *dst = e
                        .evaluate(&[
                            index as f64,
                            time,
                            (time * *rate).round(),
                            *rate,
                            1. / *rate,
                        ])
                        .map_err(|_| "色相表达式计算失败")? as f32;
                }
                let [angle, saturation, brightness] = val;
                let theta = if *radians {
                    angle
                } else {
                    f64::from(angle).to_radians() as f32
                };
                let scale = 65536. * f64::from(saturation.clamp(-10., 10.));
                let (s, c) = f64::from(theta).sin_cos();
                let [s, c] = [s, c].map(|v| (v * scale).round_ties_even() as i64);
                let mid = 1i64 << (depth - 1);
                let offset = (mid << 16) + 32768;
                let [l, u, v, _] = p;
                if brightness != 0. {
                    let shift = f64::from(brightness.clamp(-10., 10.))
                        * if depth == 8 { 25.5 } else { 102.4 };
                    for x in l {
                        *x = (f64::from(*x) + shift).clamp(0., f64::from(max)) as u16;
                    }
                }
                for (a, b) in u.iter_mut().zip(v.iter_mut()) {
                    let (x, y) = (i64::from(*a) - mid, i64::from(*b) - mid);
                    *a = ((c * x - s * y + offset) >> 16).clamp(0, i64::from(max)) as u16;
                    *b = ((s * x + c * y + offset) >> 16).clamp(0, i64::from(max)) as u16;
                }
            }
            Effect::Colorize([y, u, v], mix) => {
                for x in &mut p[0] {
                    *x = (*y as f32 + (*x as f32 - *y as f32) * *mix) as u16;
                }
                p[1].fill(*u);
                p[2].fill(*v);
            }
            Effect::Limit {
                low,
                high,
                planes,
                limited,
            } => {
                for (i, plane) in p.iter_mut().take(fmt.0.count as usize).enumerate() {
                    let id = fmt.0.comp[i].plane;
                    if *planes & (1 << id) == 0 {
                        continue;
                    }
                    let mpeg = *limited && !fmt.rgb() && id != 3;
                    let lo = if *low >= 0 {
                        (*low).min(max)
                    } else if mpeg {
                        16 << (depth - 8)
                    } else {
                        0
                    };
                    let hi = if *high >= 0 {
                        (*high).min(max)
                    } else if mpeg {
                        (if id == 0 { 235 } else { 240 }) << (depth - 8)
                    } else {
                        max
                    };
                    if hi < lo {
                        return Err("限幅范围无效".into());
                    }
                    for x in plane {
                        *x = (*x).clamp(lo as u16, hi as u16)
                    }
                }
            }
            Effect::Fade(fade) => fade.apply(&mut self, index, time),
            Effect::Mix(matrix) => {
                let n = fmt.0.count as usize;
                for j in 0..w * h {
                    let mut src = [0.; 4];
                    for i in 0..n {
                        src[i] = f64::from(p[i][j]);
                    }
                    for (dst, row) in p[..n].iter_mut().zip(matrix.iter()) {
                        // 与原滤镜的查表路径一致，先对每个乘积取整。
                        let value = row
                            .iter()
                            .zip(src)
                            .map(|(coef, x)| (coef * x).round_ties_even() as i32)
                            .sum::<i32>();
                        dst[j] = value.clamp(0, max) as u16;
                    }
                }
            }
            Effect::Flood {
                origin: (x, y),
                from,
                to,
            } => {
                if *x >= w || *y >= h {
                    return Ok(self);
                }
                let n = fmt.0.count as usize;
                let seed = *y * w + *x;
                let mut src = [0u16; 4];
                for i in 0..n {
                    src[i] = if from[i] < 0 {
                        p[i][seed]
                    } else {
                        from[i] as u16
                    };
                }
                if src[..n] != to[..n] {
                    if w > 65536 || h > 65536 || w * h > crate::limits::memory_bytes() / 16 {
                        return Err("填色像素队列超出预算".into());
                    }
                    let mut todo = Vec::<u32>::new();
                    // 入栈时标记，保证每个像素最多入栈一次。
                    let mut mark = |i: usize, q: &mut Vec<u32>| -> Result<()> {
                        if (0..n).all(|k| p[k][i] == src[k]) {
                            q.try_reserve(1)?;
                            q.push(i as u32);
                            for k in 0..n {
                                p[k][i] = to[k];
                            }
                        }
                        Ok(())
                    };
                    mark(seed, &mut todo)?;
                    while let Some(i) = todo.pop() {
                        let i = i as usize;
                        if !i.is_multiple_of(w) {
                            mark(i - 1, &mut todo)?;
                        }
                        if i % w + 1 < w {
                            mark(i + 1, &mut todo)?;
                        }
                        if i >= w {
                            mark(i - w, &mut todo)?;
                        }
                        if i + w < w * h {
                            mark(i + w, &mut todo)?;
                        }
                    }
                }
            }
            Effect::Negate(mask, enable) => {
                if let Some(en) = enable
                    && en
                        .evaluate(&[index as f64, time])
                        .map_err(|_| "取反条件求值失败")?
                        .abs()
                        < 0.5
                {
                    return Ok(self);
                }
                for (i, plane) in p.iter_mut().enumerate() {
                    if *mask & (1 << i) != 0 {
                        for v in plane {
                            *v = max as u16 - *v;
                        }
                    }
                }
            }
            Effect::ChromaNr {
                thresholds,
                size: (rw, rh),
                step: (dx, dy),
                euclidean,
            } => {
                let extra = thresholds[1..].iter().any(|&v| v < 200.);
                let [limit, ty, tu, tv] =
                    thresholds.map(|x| (x * (1 << (depth - 8)) as f32) as i64);
                let pixel = |x: usize, y: usize| {
                    [
                        p[0][(y << sy) * w + (x << sx)],
                        p[1][y * cw + x],
                        p[2][y * cw + x],
                    ]
                    .map(i64::from)
                };
                let (mut u, mut v) = (vec![0; cw * ch], vec![0; cw * ch]);
                for y in 0..ch {
                    for x in 0..cw {
                        let [cy, cu, cv] = pixel(x, y);
                        // 中心样本先占一个权重，若采样网格包含它则再计入一次。
                        let (mut su, mut sv, mut n) = (cu, cv, 1);
                        for yy in (y.saturating_sub(*rh)..=(y + *rh).min(ch - 1)).step_by(*dy) {
                            for xx in (x.saturating_sub(*rw)..=(x + *rw).min(cw - 1)).step_by(*dx) {
                                let [l, a, b] = pixel(xx, yy);
                                let (dl, da, db) = ((cy - l).abs(), (cu - a).abs(), (cv - b).abs());
                                if extra && (dl >= ty || da >= tu || db >= tv) {
                                    continue;
                                }
                                let ok = if *euclidean {
                                    ((dl * dl + da * da + db * db) as f32).sqrt() < limit as f32
                                } else {
                                    dl + da + db < limit
                                };
                                if ok {
                                    su += a;
                                    sv += b;
                                    n += 1;
                                }
                            }
                        }
                        u[y * cw + x] = ((su + n / 2) / n) as u16;
                        v[y * cw + x] = ((sv + n / 2) / n) as u16;
                    }
                }
                p[1] = u;
                p[2] = v;
            }
            Effect::ChromaKey {
                color,
                similarity,
                blend,
                hold,
            } => {
                let max = f64::from(max);
                let diff = |u: u16, v: u16| {
                    let a = f64::from(i32::from(u) - color[0]);
                    let b = f64::from(i32::from(v) - color[1]);
                    ((a * a + b * b) / (2. * max * max)).sqrt()
                };
                let weight = |d: f64| {
                    if *blend > 0.0001 {
                        ((d - *similarity) / *blend).clamp(0., 1.)
                    } else {
                        f64::from(d > *similarity)
                    }
                };
                if *hold {
                    let mid = f64::from(1 << (depth - 1));
                    for y in 0..h >> sy {
                        for x in 0..w >> sx {
                            let i = y * cw + x;
                            let f = 1. - weight(diff(p[1][i], p[2][i]));
                            for plane in &mut p[1..3] {
                                plane[i] = (mid + (f64::from(plane[i]) - mid) * f) as u16;
                            }
                        }
                    }
                } else {
                    // 边缘采样越界时保留九宫格相应位置的上次值，初始为键色。
                    let cpus = crate::limits::av_cpu_count() as usize;
                    let slices = if cpus > 1 {
                        (cpus + 1).min(16).min(h)
                    } else {
                        1
                    };
                    // 分片边界与上游切片线程对齐，分片仍顺序执行，无额外并发。
                    for part in 0..slices {
                        let mut neighbors = [0.; 9];
                        for y in h * part / slices..h * (part + 1) / slices {
                            for x in 0..w {
                                for (k, d) in neighbors.iter_mut().enumerate() {
                                    let (xx, yy) = (x + k % 3, y + k / 3);
                                    if xx > 0 && xx <= w && yy > 0 && yy <= h {
                                        let i = ((yy - 1) >> sy) * cw + ((xx - 1) >> sx);
                                        *d = diff(p[1][i], p[2][i]);
                                    }
                                }
                                p[3][y * w + x] =
                                    (weight(neighbors.iter().sum::<f64>() / 9.) * max) as u16;
                            }
                        }
                    }
                }
            }
            Effect::Background {
                threshold,
                similarity,
                blend,
                previous,
            } => {
                let prev = previous.get_or_insert_with(|| std::array::from_fn(|i| p[i].clone()));
                let cutoff = (*similarity * (max * 3) as f32) as i32;
                let mut sum = 0u64;
                for y in 0..h {
                    for x in 0..w {
                        let i = y * w + x;
                        let j = (y >> sy) * cw + (x >> sx);
                        let d = i32::from(p[0][i].abs_diff(prev[0][i]))
                            + i32::from(p[1][j].abs_diff(prev[1][j]))
                            + i32::from(p[2][j].abs_diff(prev[2][j]));
                        sum += d as u64;
                        p[3][i] = if *blend > 0. {
                            (max as f32 - ((cutoff - d) as f32 / *blend).clamp(0., max as f32))
                                as u16
                        } else if d > cutoff {
                            max as u16
                        } else {
                            0
                        };
                    }
                }
                let scale = (w * h + 2 * (w >> sx) * (h >> sy)) as u64 * max as u64;
                if scale as f32 * *threshold < sum as f32 {
                    for (dst, src) in prev.iter_mut().zip(p.iter()) {
                        dst.copy_from_slice(src);
                    }
                }
            }
            Effect::Shift { offsets, wrap } => {
                for (i, &[dx, dy]) in offsets.iter().enumerate().take(fmt.0.count as usize) {
                    if dx == 0 && dy == 0 {
                        continue;
                    }
                    let (w, h) = fmt.dims(self.size, i);
                    let shift = |x: usize, d: i32, n: usize| {
                        let v = x as i32 - d;
                        if *wrap {
                            v.rem_euclid(n as i32) as usize
                        } else {
                            v.clamp(0, n as i32 - 1) as usize
                        }
                    };
                    let src = p[i].clone();
                    for y in 0..h {
                        let row = shift(y, dy, h) * w;
                        for x in 0..w {
                            p[i][y * w + x] = src[row + shift(x, dx, w)];
                        }
                    }
                }
            }
            Effect::BitNoise { mask, show } => {
                if *show {
                    for (i, plane) in p.iter_mut().enumerate().take(fmt.0.count as usize) {
                        let (w, h) = fmt.dims(self.size, i);
                        let src = plane.clone();
                        for y in 0..h {
                            let next = if y + 1 < h {
                                y + 1
                            } else {
                                y.saturating_sub(1)
                            };
                            for x in 0..w {
                                let j = y * w + x;
                                let a = if x == 0 { 1.min(w - 1) } else { x - 1 };
                                let b = if x == 0 || x == w - 1 {
                                    next * w + a
                                } else {
                                    j + 1
                                };
                                let count = [y * w + a, b, next * w + x]
                                    .iter()
                                    .filter(|&&k| (src[j] ^ src[k]) & *mask == 0)
                                    .count();
                                plane[j] = if count >= 2 { max as u16 } else { 0 };
                            }
                        }
                    }
                }
            }
            Effect::Pixelize {
                size: (bw, bh),
                mode,
                planes,
            } => {
                for (i, plane) in p.iter_mut().enumerate().take(fmt.0.count as usize) {
                    if *planes & (1 << fmt.0.comp[i].plane) == 0 {
                        continue;
                    }
                    let (w, h) = fmt.dims(self.size, i);
                    let (mut dx, mut dy) = ((*bw >> sx).max(1), (*bh >> sy).max(1));
                    if i == 0 || i == 3 {
                        dx <<= sx;
                        dy <<= sy;
                    }
                    for y in (0..h).step_by(dy) {
                        for x in (0..w).step_by(dx) {
                            let end = (x + dx).min(w);
                            let bottom = (y + dy).min(h);
                            let rows = (y..bottom)
                                .flat_map(|j| plane[j * w + x..j * w + end].iter().copied());
                            let value = match *mode {
                                1 => rows.min().unwrap_or(0),
                                2 => rows.max().unwrap_or(0),
                                _ => {
                                    (rows.map(u64::from).sum::<u64>()
                                        / ((end - x) * (bottom - y)) as u64)
                                        as u16
                                }
                            };
                            for j in y..bottom {
                                plane[j * w + x..j * w + end].fill(value);
                            }
                        }
                    }
                }
            }
            Effect::Balance { weights, preserve } => {
                let max = max as f32;
                for i in 0..w * h {
                    let mut c = [p[0][i], p[1][i], p[2][i]].map(|v| v as f32 / max);
                    let l = c[0].max(c[1]).max(c[2]) + c[0].min(c[1]).min(c[2]);
                    let weight = |v: f32| (v * 4. + 0.5).clamp(0., 1.);
                    let (s, m, h) = (
                        weight(0.333 - l) * 0.7,
                        weight(l - 0.333) * weight(1. - l - 0.333) * 0.7,
                        weight(l + 0.333 - 1.) * 0.7,
                    );
                    for (j, v) in c.iter_mut().enumerate() {
                        *v = (*v + weights[j] * s + weights[j + 3] * m + weights[j + 6] * h)
                            .clamp(0., 1.);
                    }
                    if *preserve {
                        c = preserve_light(c, l * 0.5);
                    }
                    for j in 0..3 {
                        p[j][i] = (c[j] * max).round_ties_even() as u16;
                    }
                }
            }
        }
        Ok(self)
    }
}

fn preserve_light([r, g, b]: [f32; 3], l: f32) -> [f32; 3] {
    let hi = r.max(g).max(b);
    let lo = r.min(g).min(b);
    let d = hi - lo;
    let mut h = if d == 0. {
        0.
    } else if hi == r {
        60. * ((g - b) / d)
    } else if hi == g {
        60. * (2. + (b - r) / d)
    } else {
        60. * (4. + (r - g) / d)
    };
    if h < 0. {
        h += 360.;
    }
    let s = if hi == 1. || lo == 0. {
        0.
    } else {
        d / (1. - (2. * l - 1.).abs())
    };
    let a = s * l.min(1. - l);
    [0., 8., 4.].map(|n| {
        let k = (n + h / 30.) % 12.;
        (l - a * (k - 3.).min(9. - k).clamp(-1., 1.)).clamp(0., 1.)
    })
}

pub(crate) struct Fade {
    reverse: bool,
    first: i64,
    count: i64,
    alpha: bool,
    start: f64,
    duration: f64,
    rate: f64,
    color: [u8; 4],
    active: bool,
}
impl Fade {
    fn parse(opts: &str, fmt: Format) -> Result<Self> {
        let [kind, first, n, alpha, start, duration, color] = args(
            opts,
            [
                "type|t",
                "start_frame|s",
                "nb_frames|n",
                "alpha",
                "start_time|st",
                "duration|d",
                "color|c",
            ],
            ["in", "0", "25", "0", "0", "0", "black"],
        )?;
        let color = crate::convert::parse_color(color).ok_or("无效的渐变颜色")?;
        let alpha = flag(alpha)? && fmt.0.count == 4;
        if !alpha && color != [0, 0, 0, 255] && (!fmt.rgb() || fmt.depth() != 8) {
            return Err("指定渐变颜色需要 8 位 RGB".into());
        }
        Ok(Self {
            reverse: match kind {
                "in" | "0" => false,
                "out" | "1" => true,
                _ => return Err("无效的渐变方向".into()),
            },
            first: number(first, 0, i32::MAX as i64)?,
            count: number(n, 1, i32::MAX as i64)?,
            alpha,
            start: crate::options::seconds(start)?,
            duration: crate::options::seconds(duration)?,
            rate: 1.,
            color,
            active: false,
        })
    }
    pub fn set_rate(&mut self, rate: f64) {
        self.start = (self.start * rate).round();
        self.duration = (self.duration * rate).round();
        self.rate = rate;
    }
    fn apply(&mut self, img: &mut Image, index: i64, time: f64) {
        let pts = (time * self.rate).round();
        if !self.active && pts >= self.start && index >= self.first {
            self.active = true;
            if self.start == 0. && self.first > 0 {
                self.start = pts;
            }
            if self.start > 0. && self.first == 0 {
                self.first = index;
            }
        }
        let mut f = if !self.active {
            0
        } else if self.duration > 0. {
            ((pts - self.start) * 65535. / self.duration) as i64
        } else if index > self.first + self.count {
            65535
        } else {
            (index - self.first) * (65536 / self.count)
        };
        f = f.clamp(0, 65535);
        if self.reverse {
            f = 65535 - f;
        }
        if f == 65535 {
            return;
        }
        let fmt = img.fmt;
        for (i, plane) in img.planes.iter_mut().take(fmt.0.count as usize).enumerate() {
            if (i == 3) != self.alpha {
                continue;
            }
            let chroma = !fmt.rgb() && (i == 1 || i == 2);
            let base = if self.alpha {
                0
            } else if fmt.rgb() {
                i64::from(self.color[i])
            } else if chroma {
                1 << (fmt.depth() - 1)
            } else if fmt.name().starts_with("yuv")
                && !fmt.name().starts_with("yuvj")
                && !(fmt.depth() == 8 && fmt.0.count == 4)
            {
                16 << (fmt.depth() - 8)
            } else {
                0
            };
            // 原版八位色度的定点舍入偏置比标准半单位少 9。
            let bias = if chroma && fmt.depth() == 8 {
                32759
            } else {
                32768
            };
            for x in plane {
                *x = (base + (((i64::from(*x) - base) * f + bias) >> 16)) as u16;
            }
        }
    }
}
