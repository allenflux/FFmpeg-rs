// SPDX-License-Identifier: LGPL-2.1-or-later
//! 将分量样本映射到监视器坐标。参考上游 vf_histogram、vf_vectorscope 与 vf_waveform。
use super::{Format, Image, Result, Size};
mod data;
mod graph;
mod graticule;
mod histogram;
pub(crate) use graph::{DrawGraph, Metadata};

#[derive(Clone, Copy, PartialEq)]
enum Display {
    Stack,
    Parade,
    Overlay,
}

#[derive(Clone, Copy, PartialEq)]
enum Slide {
    Frame,
    Replace,
    Scroll,
    Rscroll,
    Picture,
}
impl Slide {
    fn parse(text: &str) -> Result<Self> {
        Ok(match text {
            "0" | "frame" => Self::Frame,
            "1" | "replace" => Self::Replace,
            "2" | "scroll" => Self::Scroll,
            "3" | "rscroll" => Self::Rscroll,
            "4" | "picture" => Self::Picture,
            _ => return Err("无效的滚动方式".into()),
        })
    }
}

fn choice(s: &str, opts: &[&str]) -> Result<usize> {
    opts.iter()
        .position(|&v| v == s)
        .or_else(|| s.parse::<usize>().ok().filter(|n| *n < opts.len()))
        .ok_or_else(|| format!("无效的示波器选项 {s}").into())
}
pub(super) fn boolean(s: &str) -> Result<bool> {
    match s {
        "0" | "false" | "off" | "no" => Ok(false),
        "1" | "true" | "on" | "yes" => Ok(true),
        _ => Err("无效的布尔参数".into()),
    }
}

fn fraction(s: &str) -> Result<f32> {
    let v = s.parse()?;
    if !(0.0..=1.0).contains(&v) {
        return Err("强度超出范围".into());
    }
    Ok(v)
}

pub(super) fn fields<'a>(
    opts: &'a str,
    positional: &'static [&'static str],
) -> impl Iterator<Item = (&'a str, &'a str)> {
    opts.split(':')
        .enumerate()
        .filter(|(_, s)| !s.is_empty())
        .map(|(i, s)| {
            s.split_once('=')
                .unwrap_or((positional.get(i).copied().unwrap_or(""), s))
        })
}

fn check_size(fmt: Format, size: Size) -> Result<usize> {
    let bytes = fmt.bytes(size)?;
    if bytes > crate::limits::memory_bytes() / 16 {
        return Err("示波器画布超过内存预算".into());
    }
    Ok(bytes)
}

fn canvas(fmt: Format, size: Size, background: [u16; 4]) -> Result<Image> {
    check_size(fmt, size)?;
    let mut planes = std::array::from_fn(|_| Vec::new());
    for (i, p) in planes.iter_mut().enumerate().take(fmt.0.count as usize) {
        p.try_reserve_exact(size.0 * size.1)
            .map_err(|_| "无法分配示波器输出")?;
        p.resize(size.0 * size.1, background[i]);
    }
    Ok(Image { fmt, size, planes })
}
pub(crate) struct Scope {
    filter: Kind,
    pub fmt: Format,
    pub size: Size,
}
enum Kind {
    Data(data::Data),
    Vector(Vector),
    Wave(Wave),
    Histogram(Box<histogram::Histogram>),
}
impl Scope {
    pub fn parse(
        name: &str,
        opts: &str,
        fmt: Format,
        size: Size,
        requested: Option<&str>,
    ) -> Result<Self> {
        if fmt.0.count < 3
            || fmt.0.planes() != fmt.0.count as usize
            || fmt.depth() > 12
            || fmt.float()
        {
            return Err("示波器需要 8 到 12 位平面分量".into());
        }
        let suffix = if fmt.depth() == 8 {
            String::new()
        } else {
            format!("{}le", fmt.depth())
        };
        let default = if fmt.rgb() { "gbrp" } else { "yuv444p" };
        let mut dst = Format::parse(&format!("{default}{suffix}"))?;
        if let Some(next) = requested {
            let opt = Format::parse(next)?;
            if opt.0.count >= 3
                && opt.0.count as usize == opt.0.planes()
                && opt.rgb() == fmt.rgb()
                && opt.0.sx == 0
                && opt.0.sy == 0
                && opt.depth() == fmt.depth()
            {
                dst = opt;
            }
        }
        let (filter, size) = match name {
            "datascope" => {
                let (d, size) = data::Data::parse(opts, fmt)?;
                dst = fmt;
                (Kind::Data(d), size)
            }
            "vectorscope" if !fmt.rgb() && fmt.depth() == 8 => {
                let v = Vector::parse(opts)?;
                (Kind::Vector(v), (256, 256))
            }
            "waveform" if !fmt.rgb() => {
                let (w, size) = Wave::parse(opts, fmt, size)?;
                (Kind::Wave(w), size)
            }
            "histogram" | "thistogram" => {
                let (hist, size) =
                    histogram::Histogram::parse(opts, fmt, size, dst, name == "thistogram")?;
                (Kind::Histogram(Box::new(hist)), size)
            }
            _ => return Err("示波器不支持该输入像素格式".into()),
        };
        check_size(dst, size)?;
        Ok(Self {
            filter,
            fmt: dst,
            size,
        })
    }
    pub fn cache(&self) -> usize {
        match &self.filter {
            Kind::Histogram(h) if h.temporal => self.size.0 * self.size.1 * 8,
            Kind::Wave(w) if w.envelope & 2 != 0 => self.size.0.max(self.size.1) * 64,
            _ => 0,
        }
    }
    pub fn period(&self) -> usize {
        match &self.filter {
            Kind::Histogram(h) if h.slide == Slide::Picture => h.width,
            _ => 1,
        }
    }
    pub fn run(&mut self, input: Image) -> Result<Image> {
        match &mut self.filter {
            Kind::Data(d) => d.draw(input, self.size),
            Kind::Vector(v) => v.draw(input, self.fmt),
            Kind::Wave(w) => w.draw(input, self.fmt, self.size),
            Kind::Histogram(h) => h.draw(input, self.fmt, self.size),
        }
    }
}

struct Vector {
    tint: [u16; 2],
    opacity: u16,
    x: usize,
    y: usize,
    mode: usize,
    intensity: u16,
    low: u16,
    high: u16,
}
impl Vector {
    fn parse(opts: &str) -> Result<Self> {
        let mut v = Self {
            x: 1,
            y: 2,
            tint: [127; 2],
            opacity: 76,
            mode: 0,
            intensity: 1,
            low: 0,
            high: 255,
        };
        for (k, t) in fields(opts, &["mode", "x", "y", "intensity"]) {
            match k {
                "m" | "mode" => {
                    v.mode = if t == "tint" {
                        0
                    } else {
                        choice(
                            t,
                            &["gray", "color", "color2", "color3", "color4", "color5"],
                        )?
                    }
                }
                "x" => v.x = t.parse()?,
                "y" => v.y = t.parse()?,
                "t0" | "tint0" | "t1" | "tint1" => {
                    let f = t.parse::<f32>()?;
                    if !(-1.0..=1.0).contains(&f) {
                        return Err("矢量色调越界".into());
                    }
                    v.tint[usize::from(k.ends_with('1'))] = ((f + 1.0) * 127.5) as u16;
                }
                "b" | "bgopacity" => v.opacity = (fraction(t)? * 255.) as u16,
                "i" | "intensity" => v.intensity = (fraction(t)? * 255.) as u16,
                "l" | "lthreshold" => v.low = (fraction(t)? * 255.) as u16,
                "h" | "hthreshold" => v.high = (fraction(t)? * 255.) as u16,
                _ => return Err(format!("不支持的 vectorscope 参数 {k}").into()),
            }
        }
        if v.x > 2 || v.y > 2 || v.low > v.high {
            return Err("无效的矢量示波器坐标或阈值".into());
        }
        Ok(v)
    }
    fn draw(&self, mut input: Image, fmt: Format) -> Result<Image> {
        let (x, y) = (self.x, self.y);
        let d = if self.mode == 0 || x == y {
            0
        } else {
            3 - x - y
        };
        if (x == 0 || y == 0 || x == y) && (input.fmt.0.sx > 0 || input.fmt.0.sy > 0) {
            let size = input.size;
            input = input.scale(Format::parse("yuv444p")?, size, true, true)?;
        }
        let mut out = canvas(fmt, (256, 256), [0, 128, 128, self.opacity])?;
        let fill = matches!(self.mode, 1 | 5);
        if fill {
            out.planes[d].fill(0);
        }
        let (w, h) = input.size;
        let (sw, sh) = input.fmt.dims(input.size, x);
        let (dw, _) = input.fmt.dims(input.size, d);
        // color4 取每个色度格覆盖的最大亮度，其余模式直接遍历色度采样点。
        let (width, height, sx, sy) = if self.mode == 4 {
            (w, h, input.fmt.0.sx, input.fmt.0.sy)
        } else {
            (sw, sh, 0, 0)
        };
        for i in 0..height {
            for j in 0..width {
                let pos = (i >> sy) * sw + (j >> sx);
                let a = input.planes[x][pos];
                let b = input.planes[y][pos];
                let z = input.planes[d][i * dw + j];
                if z < self.low || z > self.high {
                    continue;
                }
                // 原版对输出设置负行跨度，这里直接写入上下翻转后的行。
                let p = (256 * (255 - b as usize)) + a as usize;
                let level = &mut out.planes[d][p];
                match self.mode {
                    2 => {
                        if *level == 0 {
                            *level = (a.abs_diff(128) + b.abs_diff(128)) & 255;
                        }
                    }
                    4 => *level = (*level).max(z),
                    _ => *level = (*level + self.intensity).min(255),
                }
                if (2..=4).contains(&self.mode) {
                    out.planes[x][p] = a;
                    out.planes[y][p] = b;
                }
            }
        }
        for i in 0..65536 {
            if out.planes[d][i] != 0 {
                if self.mode == 0 {
                    out.planes[1][i] = self.tint[0];
                    out.planes[2][i] = self.tint[1];
                }
                if fmt.0.count == 4 {
                    out.planes[3][i] = 255;
                }
            } else if fill {
                let (a, b) = ((i % 256) as u16, (255 - i / 256) as u16);
                out.planes[x][i] = a;
                out.planes[y][i] = b;
                out.planes[d][i] = if self.mode == 1 {
                    128
                } else {
                    (128. * std::f64::consts::SQRT_2 - (a as f64 - 128.).hypot(b as f64 - 128.))
                        as u16
                };
            }
        }
        Ok(out)
    }
}

struct Wave {
    grid: usize,
    grid_flags: usize,
    opacity: f32,
    bgopacity: f32,
    column: bool,
    mirror: bool,
    planes: u8,
    display: Display,
    intensity: f32,
    envelope: usize,
    peaks: [Vec<(usize, usize)>; 4],
}
impl Wave {
    fn parse(opts: &str, fmt: Format, size: Size) -> Result<(Self, Size)> {
        let mut s = Self {
            grid: 0,
            grid_flags: 1,
            opacity: 0.75,
            bgopacity: 0.75,
            column: true,
            mirror: true,
            planes: 1,
            display: Display::Stack,
            intensity: 0.04,
            envelope: 0,
            peaks: Default::default(),
        };
        for (k, v) in fields(
            opts,
            &[
                "mode",
                "intensity",
                "mirror",
                "display",
                "components",
                "envelope",
            ],
        ) {
            match k {
                "mode" | "m" => s.column = choice(v, &["row", "column"])? == 1,
                "mirror" | "r" => s.mirror = boolean(v)?,
                "intensity" | "i" => s.intensity = fraction(v)?,
                "components" | "c" => s.planes = v.parse()?,
                "display" | "d" => {
                    s.display = [Display::Overlay, Display::Stack, Display::Parade]
                        [choice(v, &["overlay", "stack", "parade"])?]
                }
                "envelope" | "e" => {
                    s.envelope = choice(v, &["none", "instant", "peak", "peak+instant"])?
                }
                "filter" | "f" if matches!(v, "lowpass" | "0") => (),
                "graticule" | "g" => s.grid = choice(v, &["none", "green", "orange", "invert"])?,
                "opacity" | "o" => s.opacity = fraction(v)?,
                "bgopacity" | "b" => s.bgopacity = fraction(v)?,
                "flags" | "fl" => {
                    s.grid_flags = match v {
                        "0" => 0,
                        "1" | "numbers" => 1,
                        "2" | "dots" => 2,
                        "3" | "numbers+dots" | "dots+numbers" => 3,
                        _ => return Err("无效的波形标尺选项".into()),
                    }
                }
                "scale" | "s" if matches!(v, "digital" | "0") => (),
                _ => return Err(format!("不支持的 waveform 参数 {k}").into()),
            }
        }
        if s.planes > 15 {
            return Err("无效的波形分量".into());
        }
        s.planes &= (1 << fmt.0.count) - 1;
        let n = s.planes.count_ones() as usize;
        if n == 0 || s.display == Display::Overlay && s.planes & 8 != 0 {
            return Err("所选波形分量不可用".into());
        }
        let bins = (1usize << fmt.depth()) * if s.display == Display::Stack { n } else { 1 };
        let factor = if s.display == Display::Parade { n } else { 1 };
        let target = if s.column {
            (size.0 * factor, bins)
        } else {
            (bins, size.1 * factor)
        };
        Ok((s, target))
    }

    fn draw(&mut self, input: Image, fmt: Format, size: Size) -> Result<Image> {
        let bins = 1usize << fmt.depth();
        let max = (bins - 1) as u16;
        let step = (self.intensity * max as f32) as u16;
        let mut out = canvas(
            fmt,
            size,
            [0, 127, 127, (self.bgopacity * 255.) as u16].map(|v| v * (bins / 256) as u16),
        )?;
        let length = if self.column {
            input.size.0
        } else {
            input.size.1
        };
        for (n, c) in (0..4).filter(|i| self.planes & (1 << i) != 0).enumerate() {
            let dest = if self.display == Display::Overlay {
                c
            } else {
                0
            };
            let (w, _) = input.fmt.dims(input.size, c);
            let stride = if c == 1 || c == 2 {
                1 << if self.column {
                    input.fmt.0.sx
                } else {
                    input.fmt.0.sy
                }
            } else {
                1
            };
            let line_offset = if self.display == Display::Parade {
                n * length
            } else {
                0
            };
            let bin_offset = if self.display == Display::Stack {
                n * bins
            } else {
                0
            };
            let pos = |line: usize, bin: usize| {
                if self.column {
                    (bin_offset + bin) * size.0 + line_offset + line
                } else {
                    (line_offset + line) * size.0 + bin_offset + bin
                }
            };
            for (i, &value) in input.planes[c].iter().enumerate() {
                let line = if self.column { i % w } else { i / w } * stride;
                let bin = if self.mirror { max - value } else { value } as usize;
                for x in line..(line + stride).min(length) {
                    let p = pos(x, bin);
                    out.planes[dest][p] = (out.planes[dest][p] + step).min(max);
                    if self.display != Display::Overlay && out.planes[0][p] != 0 {
                        out.planes[1][p] = max / 2;
                        out.planes[2][p] = max / 2;
                    }
                }
            }
            if self.envelope != 0 {
                let bg = if dest == 0 {
                    0
                } else {
                    127 * (bins / 256) as u16
                };
                let limits = &mut self.peaks[c];
                limits.resize(length, (bins - 1, 0));
                for (line, peak) in limits.iter_mut().enumerate() {
                    let mut seen = (0..bins - 1).filter(|&v| out.planes[dest][pos(line, v)] != bg);
                    if let Some(low) = seen.next() {
                        let high = seen.next_back().unwrap_or(low);
                        peak.0 = peak.0.min(low);
                        peak.1 = peak.1.max(high);
                        if self.envelope & 1 != 0 {
                            out.planes[dest][pos(line, low)] = max;
                            out.planes[dest][pos(line, high)] = max;
                        }
                    }
                    if self.envelope & 2 != 0 {
                        out.planes[dest][pos(line, peak.0)] = max;
                        out.planes[dest][pos(line, peak.1)] = max;
                    }
                }
            }
        }
        self.ruler(&mut out, length);
        Ok(out)
    }
}
