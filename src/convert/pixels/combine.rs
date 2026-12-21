// SPDX-License-Identifier: LGPL-2.1-or-later
//! 同步多输入的整数像素滤镜。
use super::*;
use effects::{args, number};
use std::collections::VecDeque;

pub(crate) enum Combine {
    Pack(Pack),
    Xfade {
        mode: u8,
        duration: i64,
        offset: i64,
    },
    Displace(u8),
    Hysteresis(u8, u16),
    Morpho {
        mode: u8,
        planes: u8,
        first: bool,
        structure: Option<Box<Image>>,
    },
}

impl Combine {
    pub fn parse(
        name: &str,
        opts: &str,
        inputs: &[(Format, Size)],
        rate: (i32, i32),
    ) -> Result<Self> {
        let &(fmt, size) = inputs.first().ok_or("缺少滤镜输入")?;
        if inputs.len() != if name == "displace" { 3 } else { 2 }
            || inputs
                .iter()
                .any(|(f, s)| f.name() != fmt.name() || (name != "morpho" && *s != size))
        {
            return Err("多输入滤镜的输入数、尺寸或像素格式不匹配".into());
        }
        if fmt.float()
            || fmt.xyz()
            || fmt.low_rgb()
            || fmt.mono()
            || fmt.depth() < 8
            || (name != "displace" && fmt.0.planes() != fmt.0.count as usize)
        {
            return Err("多输入滤镜不支持该像素格式".into());
        }
        Ok(match name {
            "hstack" | "vstack" | "framepack" => Self::Pack(Pack::parse(name, opts)?),
            "xfade" => {
                if fmt.0.sx != 0 || fmt.0.sy != 0 {
                    return Err("xfade 需要等尺寸平面".into());
                }
                let [mode, duration, offset] = args(
                    opts,
                    ["transition", "duration", "offset"],
                    ["fade", "1", "0"],
                )?;
                let mode = match mode {
                    "fade" | "0" => 0,
                    "slideleft" | "5" => 5,
                    "slideright" | "6" => 6,
                    "slideup" | "7" => 7,
                    "slidedown" | "8" => 8,
                    "squeezeh" | "41" => 41,
                    "squeezev" | "42" => 42,
                    "revealleft" | "54" => 54,
                    "revealright" | "55" => 55,
                    "revealup" | "56" => 56,
                    "revealdown" | "57" => 57,
                    _ => return Err("尚未实现此转场方式".into()),
                };
                let duration = crate::options::seconds(duration)?;
                if !(0.0..=60.0).contains(&duration) {
                    return Err("转场时长超出范围".into());
                }
                let ticks = |s: f64| (s * rate.0 as f64 / rate.1 as f64).round() as i64;
                Self::Xfade {
                    mode,
                    duration: ticks(duration),
                    offset: ticks(crate::options::seconds(offset)?),
                }
            }
            "displace" => {
                if fmt.depth() != 8 {
                    return Err("位移映射需要八位分量".into());
                }
                let [edge] = args(opts, ["edge"], ["smear"])?;
                Self::Displace(match edge {
                    "blank" => 0,
                    "smear" => 1,
                    "wrap" => 2,
                    "mirror" => 3,
                    _ => number(edge, 0, 3)?,
                })
            }
            "hysteresis" => {
                let [p, t] = args(opts, ["planes", "threshold"], ["15", "0"])?;
                Self::Hysteresis(number(p, 0, 15)?, number(t, 0, u16::MAX)?)
            }
            "morpho" => {
                let [m, p, s] = args(opts, ["mode", "planes", "structure"], ["erode", "7", "all"])?;
                let mode = match m {
                    "erode" => 0,
                    "dilate" => 1,
                    "open" => 2,
                    "close" => 3,
                    "gradient" => 4,
                    "tophat" => 5,
                    "blackhat" => 6,
                    _ => number(m, 0, 6)?,
                };
                let first = match s {
                    "all" | "1" => false,
                    "first" | "0" => true,
                    _ => return Err("未知的结构元素选择方式".into()),
                };
                Self::Morpho {
                    mode,
                    first,
                    planes: number(p, 0, 15)?,
                    structure: None,
                }
            }
            _ => return Err(format!("未实现的多输入滤镜 {name}").into()),
        })
    }

    pub fn apply(&mut self, mut frames: Vec<Image>, index: i64) -> Result<Image> {
        if let Self::Pack(mode) = self {
            if frames.len() != 2 {
                return Err("立体图要求两路输入".into());
            }
            let right = frames.pop().ok_or("缺少右视图")?;
            let left = frames.pop().ok_or("缺少左视图")?;
            return mode.join(left, right);
        }
        let mut out = frames.remove(0);
        let fmt = out.fmt;
        for i in 0..fmt.0.count as usize {
            let (w, h) = fmt.dims(out.size, i);
            let mask = 1 << fmt.0.comp[i].plane;
            let plane = &mut out.planes[i];
            match self {
                Self::Pack(_) => unreachable!(),
                Self::Xfade {
                    mode,
                    duration,
                    offset,
                } => {
                    let progress = if *duration == 0 {
                        1.
                    } else {
                        (1. - (index - *offset) as f32 / *duration as f32).clamp(0., 1.)
                    };
                    let a = plane.clone();
                    let b = &frames[0].planes[i];
                    let vertical = matches!(*mode, 7 | 8 | 41 | 56 | 57);
                    let extent = if vertical { h } else { w };
                    let reverse = matches!(*mode, 6 | 8 | 55 | 57);
                    let shift = (progress * extent as f32) as i64;
                    for (j, dst) in plane.iter_mut().enumerate() {
                        let (x, y) = (j % w, j / w);
                        let coord = if vertical { y } else { x };
                        let pos = |u: usize| if vertical { u * w + x } else { y * w + u };
                        *dst = match *mode {
                            0 => (a[j] as f32 * progress + b[j] as f32 * (1. - progress)) as u16,
                            41 | 42 => {
                                let z = if progress > 0. {
                                    0.5 + (coord as f32 / extent as f32 - 0.5) / progress
                                } else {
                                    -1.
                                };
                                if (0.0..=1.0).contains(&z) {
                                    a[pos((z * (extent - 1) as f32).round_ties_even() as usize)]
                                } else {
                                    b[j]
                                }
                            }
                            _ => {
                                let z = coord as i64 + if reverse { shift } else { -shift };
                                let src = pos(z.rem_euclid(extent as i64) as usize);
                                if z < 0 || z >= extent as i64 {
                                    a[src]
                                } else if *mode >= 54 {
                                    b[j]
                                } else {
                                    b[src]
                                }
                            }
                        };
                    }
                }
                Self::Displace(edge) => {
                    let blank = if fmt.rgb() { 0 } else { [16, 128, 128, 0][i] };
                    let map = |x: usize, d: u16, n: usize| -> Option<usize> {
                        let v = x as i64 + i64::from(d) - 128;
                        let n = n as i64;
                        Some(match *edge {
                            0 if v < 0 || v >= n => return None,
                            1 => v.clamp(0, n - 1),
                            2 => v.rem_euclid(n),
                            3 if v < 0 => -v % n,
                            3 if v >= n => n - v % n - 1,
                            _ => v,
                        } as usize)
                    };
                    let src = plane.clone();
                    for (j, v) in plane.iter_mut().enumerate() {
                        let x = map(j % w, frames[0].planes[i][j], w);
                        let y = map(j / w, frames[1].planes[i][j], h);
                        *v = if let (Some(x), Some(y)) = (x, y) {
                            src[y * w + x]
                        } else {
                            blank
                        };
                    }
                }
                Self::Hysteresis(planes, t) if *planes & mask != 0 => {
                    let alt = &frames[0].planes[i];
                    let mut stack = Vec::new();
                    for (j, v) in plane.iter_mut().enumerate() {
                        if *v > *t && alt[j] > *t {
                            *v = alt[j];
                            stack.try_reserve(1)?;
                            stack.push(j as u32);
                        } else {
                            *v = 0;
                        }
                    }
                    while let Some(j) = stack.pop() {
                        let (x, y) = (j as usize % w, j as usize / w);
                        for yy in y.saturating_sub(1)..=(y + 1).min(h - 1) {
                            for xx in x.saturating_sub(1)..=(x + 1).min(w - 1) {
                                let k = yy * w + xx;
                                if plane[k] == 0 && alt[k] > *t {
                                    plane[k] = alt[k];
                                    stack.try_reserve(1)?;
                                    stack.push(k as u32);
                                }
                            }
                        }
                    }
                }
                Self::Morpho {
                    mode,
                    planes,
                    first,
                    structure,
                } if *planes & mask != 0 => {
                    let se: &Image = if *first {
                        structure.get_or_insert_with(|| Box::new(frames[0].clone()))
                    } else {
                        &frames[0]
                    };
                    morpho(
                        plane,
                        (w, h),
                        &se.planes[i],
                        fmt.dims(se.size, i),
                        fmt.depth(),
                        *mode,
                    )?;
                }
                _ => (),
            }
        }
        Ok(out)
    }
}

fn morpho(
    plane: &mut Vec<u16>,
    (w, h): Size,
    shape: &[u16],
    (sw, sh): Size,
    depth: i32,
    mode: u8,
) -> Result<()> {
    let mut runs = Vec::new();
    let threshold = 1 << (depth - 1);
    for (y, row) in shape.chunks_exact(sw).enumerate() {
        let dy = y as i64 - ((sh - 1) / 2) as i64;
        if dy.abs() >= h as i64 {
            continue;
        }
        let mut x = 0;
        while x < sw {
            if row[x] < threshold {
                x += 1;
                continue;
            }
            let start = x;
            while x < sw && row[x] >= threshold {
                x += 1;
            }
            if runs.len() >= crate::limits::memory_bytes() / 256 {
                return Err("结构元素过于复杂".into());
            }
            let center = ((sw - 1) / 2) as i64;
            runs.push((dy, start as i64 - center, x as i64 - center));
        }
    }
    if runs.is_empty() {
        return Ok(());
    }
    // 把结构元素拆成水平连续段，再用单调队列逐行计算极值。
    // 一个段内每个源像素最多入队一次，宽结构元素不会产生二次方的开销。
    let pass = |src: &[u16], erode: bool| {
        let empty = if erode {
            if depth > 8 { u16::MAX } else { 255 }
        } else {
            0
        };
        let mut dst = vec![empty; w * h];
        let mut deque = VecDeque::<usize>::new();
        let better = |a: u16, b: u16| if erode { a < b } else { a > b };
        for &(dy, left, right) in &runs {
            for y in 0..h {
                let sy = y as i64 + dy;
                if sy < 0 || sy >= h as i64 {
                    continue;
                }
                let row = &src[sy as usize * w..(sy as usize + 1) * w];
                deque.clear();
                let mut next = left.clamp(0, w as i64) as usize;
                for x in 0..w {
                    let lo = (x as i64 + left).max(0) as usize;
                    let hi = (x as i64 + right).clamp(0, w as i64) as usize;
                    while deque.front().is_some_and(|&i| i < lo) {
                        deque.pop_front();
                    }
                    while next < hi {
                        while deque.back().is_some_and(|&i| !better(row[i], row[next])) {
                            deque.pop_back();
                        }
                        deque.push_back(next);
                        next += 1;
                    }
                    if let Some(&i) = deque.front()
                        && better(row[i], dst[y * w + x])
                    {
                        dst[y * w + x] = row[i];
                    }
                }
            }
        }
        dst
    };
    let first = pass(plane, matches!(mode, 0 | 2 | 5));
    *plane = match mode {
        2 | 3 => pass(&first, mode == 3),
        4 => first
            .iter()
            .zip(pass(plane, true))
            .map(|(a, b)| a.saturating_sub(b))
            .collect(),
        5 => plane
            .iter()
            .zip(pass(&first, false))
            .map(|(a, b)| a.saturating_sub(b))
            .collect(),
        6 => pass(&first, true)
            .iter()
            .zip(plane.iter())
            .map(|(a, b)| a.saturating_sub(*b))
            .collect(),
        _ => first,
    };
    Ok(())
}

impl Image {
    pub fn flip(mut self, vertical: bool) -> Self {
        for (i, p) in self
            .planes
            .iter_mut()
            .take(self.fmt.0.count as usize)
            .enumerate()
        {
            if vertical {
                p.reverse();
            }
            for row in p.chunks_exact_mut(self.fmt.dims(self.size, i).0) {
                row.reverse();
            }
        }
        self
    }
}

impl Image {
    /// 使用视频范围 BT.601 分量创建填充底图。
    pub fn canvas(fmt: Format, size: Size, color: [u8; 4]) -> Result<Self> {
        if fmt.float() || fmt.depth() < 8 || fmt.depth() > 16 || fmt.xyz() || fmt.mono() {
            return Err("不支持该颜色布局".into());
        }
        fmt.bytes(size)?;
        let [r, g, b, a] = color.map(f64::from);
        let y = 0.299 * r + 0.587 * g + 0.114 * b;
        let max = ((1u32 << fmt.depth()) - 1) as f64;
        let mut levels = if fmt.rgb() {
            [r, g, b, a].map(|x| x * max / 255.)
        } else if fmt.full() {
            [y, 128. + (b - y) / 1.772, 128. + (r - y) / 1.402, a].map(|x| x * max / 255.)
        } else {
            let scale = max / 255.;
            [
                (16. + 219. * y / 255.) * scale,
                (128. + 224. * (b - y) / (255. * 1.772)) * scale,
                (128. + 224. * (r - y) / (255. * 1.402)) * scale,
                a * max / 255.,
            ]
        };
        if fmt.gray() && fmt.0.count == 2 {
            levels[1] = levels[3];
        }
        let planes = std::array::from_fn(|i| {
            if i < fmt.0.count as usize {
                let (w, h) = fmt.dims(size, i);
                vec![levels[i].round().clamp(0., max) as u16; w * h]
            } else {
                vec![]
            }
        });
        Ok(Self { fmt, size, planes })
    }
    pub fn pad(self, size: Size, origin: Size, color: [u8; 4]) -> Result<Self> {
        let mut dst = Self::canvas(self.fmt, size, color)?;
        for (i, plane) in self
            .planes
            .iter()
            .take(self.fmt.0.count as usize)
            .enumerate()
        {
            let (w, h) = self.fmt.dims(self.size, i);
            let (dw, dh) = self.fmt.dims(size, i);
            let (x, y) = if i == 1 || i == 2 {
                (origin.0 >> self.fmt.0.sx, origin.1 >> self.fmt.0.sy)
            } else {
                origin
            };
            if x + w > dw || y + h > dh {
                return Err("填充区域越界".into());
            }
            for (j, row) in plane.chunks_exact(w).enumerate() {
                let left = (y + j) * dw + x;
                dst.planes[i][left..left + w].copy_from_slice(row);
            }
        }
        Ok(dst)
    }
}
