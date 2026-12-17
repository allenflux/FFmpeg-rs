// SPDX-License-Identifier: LGPL-2.1-or-later
//! 平面卷积和梯度算子，依据 FFmpeg libavfilter/vf_convolution.c、convolution.h。
//! Copyright (c) 2012-2013 Oka Motofumi, 2015 Paul B Mahol.
use super::{Image, Result};

#[derive(Clone, Copy)]
enum Edge {
    Prewitt,
    Roberts,
    Sobel,
    Scharr,
    Kirsch,
}

#[derive(Clone)]
struct Plane {
    taps: Vec<(isize, isize, i32)>,
    scale: f32,
    offset: f32,
}

#[derive(Clone)]
pub(crate) struct Kernel {
    edge: Option<Edge>,
    planes: [Option<Plane>; 4],
}

fn number(text: &str, min: f64, max: f64) -> Result<f32> {
    let x = crate::eval::Formula::compile(text, &[])
        .and_then(|mut expr| expr.evaluate(&[]))
        .map_err(|_| "卷积参数表达式无效")?;
    if !(min..=max).contains(&x) {
        return Err("卷积参数超出范围".into());
    }
    Ok(x as f32)
}

impl Kernel {
    pub fn parse(name: &str, opts: &str) -> Result<Self> {
        let edge = match name {
            "convolution" => None,
            "prewitt" => Some(Edge::Prewitt),
            "roberts" => Some(Edge::Roberts),
            "sobel" => Some(Edge::Sobel),
            "scharr" => Some(Edge::Scharr),
            "kirsch" => Some(Edge::Kirsch),
            _ => return Err("未知卷积滤镜".into()),
        };
        let mut matrix = ["0 0 0 0 1 0 0 0 0"; 4];
        let mut div = [0.; 4];
        let mut bias = [0.; 4];
        let mut mode = ["square"; 4];
        let mut mask = 15u8;
        let mut scale = 1.;
        let mut delta = 0.;
        let keys: &[&str] = if edge.is_some() {
            &["planes", "scale", "delta"]
        } else {
            &[
                "0m", "1m", "2m", "3m", "0rdiv", "1rdiv", "2rdiv", "3rdiv", "0bias", "1bias",
                "2bias", "3bias", "0mode", "1mode", "2mode", "3mode",
            ]
        };
        let mut pos = keys.iter();
        for field in opts.split(':').filter(|s| !s.is_empty()) {
            let (key, value) = if let Some(kv) = field.split_once('=') {
                pos = [].iter();
                kv
            } else {
                (*pos.next().ok_or("无效的卷积参数位置")?, field)
            };
            let value = value.trim().trim_matches('\'');
            let slot = keys
                .iter()
                .position(|k| *k == key)
                .ok_or("未知的卷积参数")?;
            match key {
                "planes" => mask = number(value, 0., 15.)?.round_ties_even() as u8,
                "scale" => scale = number(value, 0., 65535.)?,
                "delta" => delta = number(value, -65535., 65535.)?,
                _ => match slot / 4 {
                    0 => matrix[slot % 4] = value,
                    1 => div[slot % 4] = number(value, 0., i32::MAX as f64)?,
                    2 => bias[slot % 4] = number(value, 0., i32::MAX as f64)?,
                    _ => mode[slot % 4] = value,
                },
            }
        }
        let mut planes = std::array::from_fn(|_| None);
        for i in 0..4 {
            if mask & (1 << i) == 0 {
                continue;
            }
            if edge.is_some() {
                planes[i] = Some(Plane {
                    taps: Vec::new(),
                    scale,
                    offset: delta,
                });
                continue;
            }
            let values = matrix[i]
                .split([' ', '|'])
                .filter(|s| !s.is_empty())
                .take(50)
                .map(str::parse::<i32>)
                .collect::<std::result::Result<Vec<_>, _>>()?;
            let n = values.len();
            if n > 49 || n.is_multiple_of(2) {
                return Err("卷积矩阵应有 1 至 49 个奇数项".into());
            }
            let cols = match mode[i] {
                "square" | "0" if matches!(n, 9 | 25 | 49) => n.isqrt(),
                "row" | "1" => n,
                "column" | "2" => 1,
                _ => return Err("卷积矩阵的形状或长度无效".into()),
            };
            let rows = n / cols;
            let mut taps = Vec::new();
            let mut sum = 0f32;
            for (k, v) in values.into_iter().enumerate() {
                if v == 0 {
                    continue;
                }
                sum += v as f32;
                taps.push((
                    (k % cols) as isize - (cols / 2) as isize,
                    (k / cols) as isize - (rows / 2) as isize,
                    v,
                ));
            }
            if div[i] == 0. {
                div[i] = if sum == 0. { 1. } else { 1. / sum };
            }
            if taps == [(0, 0, 1)] && div[i] == 1. && bias[i] == 0. {
                continue;
            }
            planes[i] = Some(Plane {
                taps,
                scale: div[i],
                offset: bias[i],
            });
        }
        Ok(Self { edge, planes })
    }
}

// avpriv_mirror 在边界处不重复端点。单像素平面及大于平面宽度的核也能折返。
fn mirror(x: isize, n: usize) -> usize {
    if (x as usize) < n {
        return x as usize;
    }
    if n <= 1 {
        return 0;
    }
    let period = 2 * (n - 1);
    let folded = x.unsigned_abs() % period;
    folded.min(period - folded)
}

impl Edge {
    fn strength(self, [a, b, c, d, e, f, g, h, i]: [i32; 9]) -> f32 {
        let (v, u) = match self {
            Self::Kirsch => {
                // 原版取行优先、跳过中心后的八点序列，依次轮换三个正权重。
                let p = [a, b, c, d, f, g, h, i];
                let base = 3 * p.iter().sum::<i32>();
                let mut best = i32::MIN;
                for j in 0..8 {
                    let triple = p[j] + p[(j + 1) % 8] + p[(j + 2) % 8];
                    best = best.max(8 * triple - base);
                }
                return best.abs() as f32;
            }
            Self::Roberts => ((a - b) as f32, (e - d) as f32),
            _ => {
                let (k, l, div) = match self {
                    Self::Sobel => (1, 2, 1.),
                    Self::Scharr => (47, 162, 256.),
                    _ => (1, 1, 1.),
                };
                (
                    ((g + i - a - c) * k + (h - b) * l) as f32 / div,
                    ((c + i - a - g) * k + (f - d) * l) as f32 / div,
                )
            }
        };
        (v * v + u * u).sqrt()
    }
}

impl Plane {
    fn apply(
        &self,
        edge: Option<Edge>,
        data: &[u16],
        w: usize,
        h: usize,
        max: u16,
    ) -> Result<Vec<u16>> {
        if w == 0 || h == 0 || w.checked_mul(h) != Some(data.len()) {
            return Err("卷积平面尺寸无效".into());
        }
        let mut out = Vec::new();
        out.try_reserve_exact(data.len())?;
        for y in 0..h {
            for x in 0..w {
                let sample = |dx: isize, dy: isize| {
                    let i = mirror(x as isize + dx, w);
                    let j = mirror(y as isize + dy, h);
                    i32::from(data[j * w + i])
                };
                let value = if let Some(op) = edge {
                    let block =
                        std::array::from_fn(|i| sample((i % 3) as isize - 1, (i / 3) as isize - 1));
                    op.strength(block) * self.scale + self.offset
                } else {
                    // 原版以无符号 32 位累加，转回有符号数后再按单精度缩放并取整。
                    let mut sum = 0i32;
                    for &(dx, dy, c) in &self.taps {
                        sum = sum.wrapping_add(sample(dx, dy).wrapping_mul(c));
                    }
                    sum as f32 * self.scale + self.offset + 0.5
                };
                out.push((value as u16).min(max));
            }
        }
        Ok(out)
    }
}

impl Image {
    pub fn kernel(mut self, filter: &Kernel) -> Result<Self> {
        let fmt = self.fmt;
        let depth = fmt.0.comp[0].depth;
        if !(8..=16).contains(&depth) || fmt.0.count == 2 || fmt.0.planes() != fmt.0.count as usize
        {
            return Err("卷积滤镜需要 8 至 16 位整数平面图像".into());
        }
        let max = ((1u32 << depth) - 1) as u16;
        for (i, c) in fmt.0.comp.iter().take(fmt.0.count as usize).enumerate() {
            if let Some(plane) = &filter.planes[c.plane as usize] {
                let (w, h) = fmt.dims(self.size, i);
                self.planes[i] = plane.apply(filter.edge, &self.planes[i], w, h, max)?;
            }
        }
        Ok(self)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::convert::pixels::Format;
    use md5::{Digest, Md5};

    #[test]
    fn reference_odd_plane() -> Result<()> {
        // 用原版 rawvideo 处理同一张 7×5 灰度图，覆盖四边、负梯度及 16 位饱和。
        let edges = "planes=1:scale=0.25:delta=3";
        for (name, opts, hash8, hash16) in [
            (
                "prewitt",
                edges,
                "df13ca9a9d432bdf229de36c6ca67915",
                "d14d9ac4fcb5c14cc9c68a4c660b215a",
            ),
            (
                "sobel",
                edges,
                "2d4b53ded2b6dbd7d046d7004fabf39b",
                "4c1f8238d04d9a217fcc5100d369f133",
            ),
            (
                "scharr",
                edges,
                "ceecdff9cf72989af5976f15d378df7f",
                "e76d983047e1c11b4185cc87064ab20e",
            ),
            (
                "kirsch",
                edges,
                "61a6680e8801286bd3a46b8d77f28396",
                "0246c675d2444651038e6c255b0e7d9d",
            ),
            (
                "roberts",
                edges,
                "60077d46f23e488ab39afb308426f15c",
                "ef04bf629377b78360568e1762769439",
            ),
            (
                "convolution",
                "0m=1|2|1|2|4|2|1|2|1:0rdiv=1/16:0bias=3",
                "c550feac1b2726621146cb8bf0746f57",
                "b693b9a8a2d430d18b1207c01527c45f",
            ),
            (
                "convolution",
                "0m=1|2|3|2|1:0rdiv=1/9:0mode=row",
                "4d91e82bd0ad138a36ac5e0ec97af1c2",
                "8c7f59f2a3583ff062aaf1ef78abcf91",
            ),
            (
                "convolution",
                "0m=1|2|1:0mode=column:0rdiv=1/4",
                "8d7ef12bb798b1ff69ac265bfd92c4ec",
                "8d8944fefd2654578fb4e8ad9615e326",
            ),
        ] {
            let kernel = Kernel::parse(name, opts)?;
            for (fmt, bytes, hash) in [("gray", 1, hash8), ("gray16le", 2, hash16)] {
                let raw = (0..35)
                    .flat_map(|i| std::iter::repeat_n((i * 37 + 42) as u8, bytes))
                    .collect::<Vec<_>>();
                let image = Image::read(Format::parse(fmt)?, (7, 5), &raw)?;
                let out = image.kernel(&kernel)?.pack()?;
                assert_eq!(
                    format!("{:x}", Md5::digest(out)),
                    hash,
                    "{name} {opts} {fmt}"
                );
            }
        }
        Ok(())
    }

    #[test]
    fn malformed_and_tiny() -> Result<()> {
        for s in [
            "0m=1|1",
            "0m=0|1|0",
            "0mode=absent",
            "1rdiv=1/0",
            "4bias=2",
            "2bias=-1",
        ] {
            assert!(Kernel::parse("convolution", s).is_err());
        }
        assert!(Kernel::parse("sobel", "planes=16").is_err());
        let k = Kernel::parse("convolution", "0m=1|2|3|2|1:0mode=row")?;
        let image = Image::read(Format::parse("gray")?, (1, 1), &[177])?;
        assert_eq!(image.kernel(&k)?.pack()?, [177]);
        Ok(())
    }
}
