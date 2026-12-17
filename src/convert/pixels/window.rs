// SPDX-License-Identifier: LGPL-2.1-or-later
//! 只缓存时域滤镜当前需要的图像，尾帧补齐复用引用。
use super::*;
use effects::{args, flag, number};
use std::collections::VecDeque;
struct Denoise {
    limits: [[u32; 2]; 4],
    weights: [Vec<f32>; 4],
    planes: u8,
    serial: bool,
}
impl Denoise {
    fn parse(opts: &str, depth: i32) -> Result<(usize, Operation)> {
        let v = args(
            opts,
            [
                "0a", "0b", "1a", "1b", "2a", "2b", "3a", "3b", "s", "p", "a", "0s", "1s", "2s",
                "3s",
            ],
            [
                "0.02", "0.04", "0.02", "0.04", "0.02", "0.04", "0.02", "0.04", "9", "7", "p",
                "32767", "32767", "32767", "32767",
            ],
        )?;
        let size = number(v[8], 5usize, 129)? | 1;
        let mut d = Self {
            limits: [[0; 2]; 4],
            weights: Default::default(),
            planes: number(v[9], 0, 15)?,
            serial: match v[10] {
                "p" | "0" => false,
                "s" | "1" => true,
                _ => return Err("未知的时域降噪算法".into()),
            },
        };
        for i in 0..4 {
            for (j, upper) in [0.3, 5.].into_iter().enumerate() {
                d.limits[i][j] =
                    (number(v[i * 2 + j], 0f32, upper)? * (1 << depth) as f32 - 1.) as i32 as u32;
            }
            let sigma = number(v[11 + i], 0f32, 32767.)?;
            if sigma < 32767. {
                let s = sigma * (size / 2) as f32;
                d.weights[i] = (0..=size / 2)
                    .map(|n| (-0.5 * ((n + 1) * (n + 1)) as f32 / (s * s)).exp())
                    .collect();
            }
        }
        Ok((size, Operation::Denoise(Box::new(d))))
    }
    fn filter(&self, out: &mut Image, frames: &[&Image]) {
        let mid = frames.len() / 2;
        for (i, plane) in out
            .planes
            .iter_mut()
            .enumerate()
            .take(out.fmt.0.count as usize)
        {
            let id = out.fmt.0.comp[i].plane as usize;
            if self.planes & (1 << id) == 0 {
                continue;
            }
            let [a, b] = self.limits[id];
            let weights = &self.weights[id];
            let rows: Vec<_> = frames.iter().map(|f| f.planes[i].as_slice()).collect();
            for (j, v) in plane.iter_mut().enumerate() {
                let mut sum = *v as f32;
                let mut count = 1f32;
                let mut delta = [0u32; 2];
                // 并行模式交错比较左右帧，一侧超出阈值即停。串行模式两侧独立终止。
                let mut step = |side: usize, n: usize| {
                    let x = rows[if side == 0 { mid - n } else { mid + n }][j];
                    let diff = u32::from(v.abs_diff(x));
                    delta[side] += diff;
                    if diff > a || delta[side] > b {
                        return false;
                    }
                    let weight = weights.get(n).copied().unwrap_or(1.);
                    sum += x as f32 * weight;
                    count += weight;
                    true
                };
                if self.serial {
                    for side in 0..2 {
                        for n in 1..=mid {
                            if !step(side, n) {
                                break;
                            }
                        }
                    }
                } else {
                    for n in 1..=mid {
                        if !step(0, n) || !step(1, n) {
                            break;
                        }
                    }
                }
                *v = if weights.is_empty() {
                    ((sum as u32 + count as u32 / 2) / count as u32) as u16
                } else {
                    (sum / count).round_ties_even() as u16
                };
            }
        }
    }
}
enum Operation {
    Pad {
        counts: [i64; 2],
        seconds: [f64; 2],
        clone: [bool; 2],
        fmt: Format,
        size: Size,
        color: [u8; 4],
    },
    Untile {
        grid: Size,
        size: Size,
    },
    Denoise(Box<Denoise>),
    Deflicker(u8, bool),
    Amplify([f32; 5], u8),
}
pub(crate) struct Window {
    op: Operation,
    capacity: usize,
    frames: VecDeque<(i64, Image, f32)>,
}
impl Window {
    pub fn parse(name: &str, opts: &str, fmt: Format, size: Size) -> Result<Self> {
        if fmt.float()
            || fmt.depth() < 8
            || fmt.0.planes() != fmt.0.count as usize
            || fmt.low_rgb()
            || fmt.xyz()
            || fmt.mono()
        {
            return Err("时域滤镜需要整数平面".into());
        }
        let (capacity, op) = if name == "untile" {
            let [grid] = args(opts, ["layout"], ["6x5"])?;
            let (w, h) = crate::avformat::video_size(grid).ok_or("无效的拆分列数或行数")?;
            let grid = (usize::try_from(w)?, usize::try_from(h)?);
            if grid.0 == 0
                || grid.1 == 0
                || !size.0.is_multiple_of(grid.0)
                || !size.1.is_multiple_of(grid.1)
            {
                return Err("画面无法按指定行列整分".into());
            }
            let dims = (size.0 / grid.0, size.1 / grid.1);
            fmt.bytes(dims)?;
            (1, Operation::Untile { grid, size: dims })
        } else if name == "tpad" {
            let [start, stop, sm, em, sd, ed, c] = args(
                opts,
                [
                    "start",
                    "stop",
                    "start_mode",
                    "stop_mode",
                    "start_duration",
                    "stop_duration",
                    "color",
                ],
                ["0", "0", "add", "add", "0", "0", "black"],
            )?;
            let mode = |s: &str| -> Result<bool> {
                match s {
                    "clone" | "1" => Ok(true),
                    "add" | "0" => Ok(false),
                    _ => Err("未知的帧填充方式".into()),
                }
            };
            (
                1,
                Operation::Pad {
                    counts: [
                        number(start, 0, i32::MAX as i64)?,
                        number(stop, 0, i32::MAX as i64)?,
                    ],
                    seconds: [crate::options::seconds(sd)?, crate::options::seconds(ed)?],
                    clone: [mode(sm)?, mode(em)?],
                    fmt,
                    size,
                    color: crate::convert::parse_color(c).ok_or("无效的填充色")?,
                },
            )
        } else if name == "deflicker" {
            if fmt.rgb() {
                return Err("deflicker 需要亮度平面".into());
            }
            let [size, mode, bypass] =
                args(opts, ["size|s", "mode|m", "bypass"], ["5", "am", "0"])?;
            let m = match mode {
                "am" => 0,
                "gm" => 1,
                "hm" => 2,
                "qm" => 3,
                "cm" => 4,
                "pm" => 5,
                "median" => 6,
                _ => number(mode, 0, 6)?,
            };
            (
                number(size, 2, 129)?,
                Operation::Deflicker(m, flag(bypass)?),
            )
        } else if name == "atadenoise" {
            Denoise::parse(opts, fmt.depth())?
        } else {
            let v = args(
                opts,
                [
                    "radius",
                    "factor",
                    "threshold",
                    "tolerance",
                    "low",
                    "high",
                    "planes",
                ],
                ["2", "2", "10", "0", "65535", "65535", "7"],
            )?;
            let mut a = [0.; 5];
            for (i, p) in a.iter_mut().enumerate() {
                *p = number(v[i + 1], 0., 65535.)?;
            }
            (
                2 * number(v[0], 1usize, 63)? + 1,
                Operation::Amplify(a, number(v[6], 0, 15)?),
            )
        };
        if fmt.bytes(size)? > crate::limits::memory_bytes() / 6 / (capacity + 1) {
            return Err("时域帧缓存超出内存预算".into());
        }
        Ok(Self {
            op,
            capacity,
            frames: VecDeque::new(),
        })
    }
    pub fn offset(&self) -> i64 {
        i64::from(matches!(self.op, Operation::Amplify(..)))
    }
    pub fn output_size(&self, source: Size) -> Size {
        if let Operation::Untile { size, .. } = self.op {
            size
        } else {
            source
        }
    }
    pub fn negotiate(&mut self, n: u64, fps: &mut (i32, i32)) -> Result<u64> {
        match &mut self.op {
            Operation::Pad {
                counts, seconds, ..
            } => {
                for i in 0..2 {
                    if seconds[i] > 0. {
                        counts[i] = (seconds[i] * fps.0 as f64 / fps.1 as f64).round() as i64;
                        if counts[i] > i32::MAX as i64 {
                            return Err("填充长度溢出".into());
                        }
                    }
                }
                Ok(n + counts[0] as u64 + counts[1] as u64)
            }
            Operation::Untile { grid, .. } => {
                let tiles = i32::try_from(grid.0 * grid.1)?;
                fps.0 = fps.0.checked_mul(tiles).ok_or("拆分后帧率超出范围")?;
                n.checked_mul(tiles as u64)
                    .ok_or_else(|| "拆分后帧数溢出".into())
            }
            Operation::Amplify(..) => Ok(n.saturating_sub(self.capacity as u64)),
            _ => Ok(n),
        }
    }
    fn cached(&mut self, n: i64, get: impl FnOnce(i64) -> Result<Image>) -> Result<Image> {
        if self.frames.front().is_none_or(|f| f.0 != n) {
            self.frames.clear();
            self.frames.push_back((n, get(n)?, 0.));
        }
        Ok(self.frames[0].1.clone())
    }
    pub fn process(
        &mut self,
        index: i64,
        length: i64,
        mut get: impl FnMut(i64) -> Result<Image>,
    ) -> Result<Image> {
        match self.op {
            Operation::Pad {
                counts,
                clone,
                fmt,
                size,
                color,
                ..
            } => {
                let n = index - counts[0];
                if n < 0 && !clone[0] || n >= length && !clone[1] {
                    return Image::canvas(fmt, size, color);
                }
                if length == 0 {
                    return Err("输入为空，无法复制边缘帧".into());
                }
                return self.cached(n.clamp(0, length - 1), get);
            }
            Operation::Untile { grid, size } => {
                let tiles = (grid.0 * grid.1) as i64;
                let i = (index % tiles) as usize;
                let pos = (i % grid.0 * size.0, i / grid.0 * size.1);
                return self
                    .cached(index / tiles, get)?
                    .geometry(Geometry::Crop(size, pos));
            }
            _ => (),
        }
        let half = if matches!(self.op, Operation::Denoise(_)) {
            (self.capacity / 2) as i64
        } else {
            0
        };
        let start = (index + self.offset() - half).max(0);
        let end = (index + self.offset() - half)
            .saturating_add(self.capacity as i64)
            .min(length);
        while self.frames.front().is_some_and(|f| f.0 < start) {
            self.frames.pop_front();
        }
        for n in start + self.frames.len() as i64..end {
            let img = get(n)?;
            let lum = if matches!(self.op, Operation::Deflicker(..)) {
                let p = &img.planes[0];
                p.iter().map(|&v| u64::from(v)).sum::<u64>() as f32 / p.len() as f32
            } else {
                0.
            };
            self.frames.push_back((n, img, lum));
        }
        let frames = &self.frames;
        let n = self.capacity as f32;
        let center = if half > 0 {
            (index - start) as usize
        } else if self.offset() > 0 {
            self.capacity / 2
        } else {
            0
        };
        let mut out = frames.get(center).ok_or("时域窗口不足")?.1.clone();
        let max = ((1u32 << out.fmt.depth()) - 1) as f32;
        match self.op {
            Operation::Pad { .. } | Operation::Untile { .. } => unreachable!(),
            Operation::Denoise(ref d) => {
                // 上游在 EOF 时反复克隆队列中 available 所指的帧。
                let views: Vec<_> = (-half..=half)
                    .map(|n| {
                        let k = if index + n >= length {
                            (length - half).max(0)
                        } else {
                            (index + n).max(0)
                        };
                        &frames[(k - start) as usize].1
                    })
                    .collect();
                d.filter(&mut out, &views);
            }

            Operation::Deflicker(mode, bypass) => {
                if !bypass {
                    let mut values: Vec<_> = frames.iter().map(|v| v.2).collect();
                    let first = values[0];
                    let last = *values.last().unwrap();
                    values.resize(self.capacity, last);
                    if mode != 6 {
                        values.truncate(self.capacity.min(length as usize));
                    }
                    let mean = match mode {
                        0 => values.iter().sum::<f32>() / n,
                        1 => {
                            f64::from(values.iter().product::<f32>()).powf(f64::from(1. / n)) as f32
                        }
                        2 => n / values.iter().map(|&x| 1. / x).sum::<f32>(),
                        3 => (values.iter().map(|&x| x * x).sum::<f32>() / n).sqrt(),
                        4 => (values.iter().map(|&x| x * x * x).sum::<f32>() / n).cbrt(),
                        5 => (values.iter().map(|x| x.powf(n)).sum::<f32>() / n).powf(1. / n),
                        _ => {
                            values.sort_by(f32::total_cmp);
                            values[self.capacity / 2]
                        }
                    };
                    let f = (mean / first).clamp(0., max);
                    for v in &mut out.planes[0] {
                        *v = (*v as f32 * f).min(max) as u16;
                    }
                }
            }
            Operation::Amplify([factor, threshold, tolerance, low, high], planes) => {
                for (i, plane) in out
                    .planes
                    .iter_mut()
                    .enumerate()
                    .take(out.fmt.0.count as usize)
                {
                    if planes & (1 << out.fmt.0.comp[i].plane) == 0 {
                        continue;
                    }
                    for (j, v) in plane.iter_mut().enumerate() {
                        let sum = frames
                            .iter()
                            .map(|f| u32::from(f.1.planes[i][j]))
                            .sum::<u32>();
                        let diff = *v as f32 - sum as f32 * (1. / n);
                        if diff.abs() < threshold && diff.abs() > tolerance {
                            let amp = (diff.abs() * factor)
                                .min(if diff >= 0. { high } else { low })
                                .copysign(diff);
                            *v = (*v as f32 + amp).round_ties_even().clamp(0., max) as u16;
                        }
                    }
                }
            }
        }
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn temporal_bounds_and_order() -> Result<()> {
        let fmt = Format::parse("gray")?;
        assert!(Window::parse("amplify", "radius=0", fmt, (8, 8)).is_err());
        assert!(Window::parse("atadenoise", "s=130", fmt, (8, 8)).is_err());
        for (name, opts) in [("deflicker", "size=4:bypass=1"), ("atadenoise", "s=5:p=0")] {
            let mut filter = Window::parse(name, opts, fmt, (1, 1))?;
            let mut read = 0;
            for i in 0..11 {
                let image = filter.process(i, 11, |index| {
                    assert_eq!(index, read);
                    read += 1;
                    Image::read(fmt, (1, 1), &[index as u8])
                })?;
                assert_eq!(image.pack()?, [i as u8]);
                assert!(filter.frames.len() <= filter.capacity);
            }
            assert_eq!(read, 11);
        }
        Ok(())
    }
}
