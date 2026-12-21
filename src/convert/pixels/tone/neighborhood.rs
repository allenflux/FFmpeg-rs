// SPDX-License-Identifier: LGPL-2.1-or-later
//! 邻域滤镜使用紧凑平面，所有边界显式处理，不依赖解码器的行尾填充。
use super::*;
pub(crate) enum Neighborhood {
    Correct {
        kind: u8,
        spots: [f32; 4],
        saturation: f32,
    },
    Median {
        rx: usize,
        ry: usize,
        planes: u8,
        percentile: f32,
    },
    Deblock {
        strong: bool,
        block: usize,
        planes: u8,
        thresholds: [i32; 4],
    },
    Deband {
        thresholds: [u16; 4],
        range: i32,
        direction: f32,
        blur: bool,
        coupling: bool,
    },
    Blur {
        sigma: f32,
        vertical: f32,
        steps: u8,
        planes: u8,
    },
}
fn unit(s: &str, low: f32, high: f32) -> Result<f32> {
    let v = s.parse::<f32>()?;
    if !(low..=high).contains(&v) {
        return Err("滤镜参数超出范围".into());
    }
    Ok(v)
}
fn mask(s: &str) -> Result<u8> {
    let value = if let Some(num) = s.strip_prefix("0x") {
        u8::from_str_radix(num, 16)?
    } else {
        s.parse()?
    };
    if value > 15 {
        return Err("无效的图像平面掩码".into());
    }
    Ok(value)
}
fn boolean(s: &str) -> Result<bool> {
    match s {
        "1" | "true" | "yes" | "on" => Ok(true),
        "0" | "false" | "no" | "off" => Ok(false),
        _ => Err("无效的滤镜开关".into()),
    }
}
impl Neighborhood {
    pub fn parse(name: &str, args: &str, fmt: Format) -> Result<Self> {
        let max = ((1u32 << fmt.depth()) - 1) as f32;
        if !fmt.name().starts_with("gray")
            && !fmt.name().starts_with("yuv")
            && !fmt.name().starts_with("gbr")
        {
            return Err("该滤镜需要整数平面格式".into());
        }
        let mut planes = 15;
        match name {
            "colorcorrect" if fmt.name().starts_with("yuv") => {
                let mut spots = [0.0; 4];
                let mut saturation = 1.0;
                let mut kind = 0;
                for (k, v) in options(args, &["rl", "bl", "rh", "bh", "saturation", "analyze"]) {
                    match k {
                        "bl" => spots[0] = unit(v, -1.0, 1.0)?,
                        "rl" => spots[1] = unit(v, -1.0, 1.0)?,
                        "bh" => spots[2] = unit(v, -1.0, 1.0)?,
                        "rh" => spots[3] = unit(v, -1.0, 1.0)?,
                        "saturation" => saturation = unit(v, -3.0, 3.0)?,
                        "analyze" => {
                            kind = match v {
                                "manual" | "0" => 0,
                                "average" | "1" => 1,
                                "minmax" | "2" => 2,
                                "median" | "3" => 3,
                                _ => return Err("无效的色彩分析选项".into()),
                            }
                        }
                        _ => return Err("无效的色彩校正参数".into()),
                    }
                }
                Ok(Self::Correct {
                    kind,
                    spots,
                    saturation,
                })
            }
            "median" => {
                let (mut rx, mut ry, mut percentile) = (1, 0, 0.5);
                for (k, v) in options(args, &["radius", "planes", "radiusV", "percentile"]) {
                    match k {
                        "radius" => rx = v.parse()?,
                        "radiusV" => ry = v.parse()?,
                        "planes" => planes = mask(v)?,
                        "percentile" => percentile = unit(v, 0.0, 1.0)?,
                        _ => return Err("无效的中值滤镜参数".into()),
                    }
                }
                if !(1..=127).contains(&rx) || ry > 127 {
                    return Err("中值滤镜半径越界".into());
                }
                if ry == 0 {
                    ry = rx;
                }
                Ok(Self::Median {
                    rx,
                    ry,
                    planes,
                    percentile,
                })
            }
            "deblock" => {
                let mut strong = true;
                let mut block = 8;
                let mut t = [0.098, 0.05, 0.05, 0.05];
                for (k, v) in options(
                    args,
                    &[
                        "filter", "block", "alpha", "beta", "gamma", "delta", "planes",
                    ],
                ) {
                    match k {
                        "filter" => {
                            strong = match v {
                                "strong" | "1" => true,
                                "weak" | "0" => false,
                                _ => return Err("无效的去块模式".into()),
                            }
                        }
                        "block" => block = v.parse()?,
                        "planes" => planes = mask(v)?,
                        _ => {
                            let i = ["alpha", "beta", "gamma", "delta"]
                                .iter()
                                .position(|&x| x == k)
                                .ok_or("无效的去块参数")?;
                            t[i] = unit(v, 0.0, 1.0)?;
                        }
                    }
                }
                if !(4..=512).contains(&block) {
                    return Err("去块尺寸超出范围".into());
                }
                Ok(Self::Deblock {
                    strong,
                    block,
                    planes,
                    thresholds: t.map(|v| (v * max) as i32),
                })
            }
            "deband" => {
                let (mut range, mut direction, mut blur, mut coupling) =
                    (16, std::f32::consts::TAU, true, false);
                let mut t = [0.02; 4];
                for (k, v) in options(
                    args,
                    &[
                        "1thr",
                        "2thr",
                        "3thr",
                        "4thr",
                        "range",
                        "direction",
                        "blur",
                        "coupling",
                    ],
                ) {
                    match k {
                        "r" | "range" => range = v.parse()?,
                        "d" | "direction" => {
                            direction = unit(v, -std::f32::consts::TAU, std::f32::consts::TAU)?
                        }
                        "b" | "blur" => blur = boolean(v)?,
                        "c" | "coupling" => coupling = boolean(v)?,
                        _ => {
                            let i = ["1thr", "2thr", "3thr", "4thr"]
                                .iter()
                                .position(|&x| x == k)
                                .ok_or("无效的去色带参数")?;
                            t[i] = unit(v, 0.00003, 0.5)?;
                        }
                    }
                }
                if coupling && (fmt.0.sx != 0 || fmt.0.sy != 0) {
                    return Err("耦合去色带需要同尺寸平面".into());
                }
                Ok(Self::Deband {
                    range,
                    direction,
                    blur,
                    coupling,
                    thresholds: t.map(|v| (v * max) as u16),
                })
            }
            "gblur" => {
                let (mut sigma, mut vertical, mut steps) = (0.5, -1.0, 1);
                for (k, v) in options(args, &["sigma", "steps", "planes", "sigmaV"]) {
                    match k {
                        "sigma" => sigma = unit(v, 0.0, 1024.0)?,
                        "sigmaV" => vertical = unit(v, -1.0, 1024.0)?,
                        "steps" => steps = v.parse()?,
                        "planes" => planes = mask(v)?,
                        _ => return Err("无效的高斯模糊参数".into()),
                    }
                }
                if !(1..=6).contains(&steps) {
                    return Err("高斯模糊步数越界".into());
                }
                if vertical < 0.0 {
                    vertical = sigma;
                }
                Ok(Self::Blur {
                    sigma,
                    vertical,
                    steps,
                    planes,
                })
            }
            _ => Err("滤镜不支持当前平面格式".into()),
        }
    }
    pub fn apply(&self, image: &mut Image) -> Result<()> {
        let fmt = image.fmt;
        let max = (1i32 << fmt.depth()) - 1;
        let count = fmt.0.count as usize;
        let enabled = |i: usize, mask: u8| mask & (1 << fmt.0.comp[i].plane) != 0;
        match *self {
            Self::Correct {
                kind,
                spots,
                saturation,
            } => {
                let max = max as f32;
                let inverse = 1.0 / max;
                let (w, _) = fmt.dims(image.size, 1);
                let [y, u, v, _] = &mut image.planes;
                for (index, plane) in [u, v].into_iter().enumerate() {
                    let (low, high) = match kind {
                        3 => {
                            let mut histogram = vec![0usize; max as usize + 1];
                            for &v in plane.iter() {
                                histogram[usize::from(v)] += 1;
                            }
                            let mut total = 0;
                            let mid = histogram
                                .iter()
                                .position(|&n| {
                                    total += n;
                                    total >= plane.len() / 2
                                })
                                .unwrap_or(0);
                            let t = 0.5 - mid as f32 * inverse;
                            (t, t)
                        }
                        2 => (
                            0.5 - f32::from(*plane.iter().min().ok_or("色度平面缺失")?) * inverse,
                            0.5 - f32::from(*plane.iter().max().ok_or("色度平面缺失")?) * inverse,
                        ),
                        1 => {
                            let sum = plane.iter().map(|&v| u64::from(v)).sum::<u64>();
                            let t = 0.5 - inverse * sum as f32 / plane.len() as f32;
                            (t, t)
                        }
                        _ => (spots[index], spots[index + 2]),
                    };
                    for (i, c) in plane.iter_mut().enumerate() {
                        let row = (i / w) << fmt.0.sy;
                        let col = (i % w) << fmt.0.sx;
                        let luma = f32::from(y[row * image.size.0 + col]) * inverse;
                        let value = f32::from(*c).mul_add(inverse, -0.5);
                        *c = ((saturation * (luma.mul_add(high - low, value) + low) + 0.5) * max)
                            .clamp(0.0, max) as u16;
                    }
                }
            }
            Self::Median {
                mut rx,
                mut ry,
                planes,
                percentile,
            } => {
                for k in 0..count {
                    if !enabled(k, planes) {
                        continue;
                    }
                    let (w, h) = fmt.dims(image.size, k);
                    rx = rx.min((w - 1) / 2);
                    ry = ry.min((h - 1) / 2);
                }
                for k in 0..count {
                    if !enabled(k, planes) {
                        continue;
                    }
                    let (w, h) = fmt.dims(image.size, k);
                    median(
                        &mut image.planes[k],
                        (w, h),
                        (rx, ry),
                        percentile,
                        max as usize,
                    );
                }
            }
            Self::Deblock {
                strong,
                block,
                planes,
                thresholds,
            } => {
                for k in 0..count {
                    if !enabled(k, planes) {
                        continue;
                    }
                    let (w, h) = fmt.dims(image.size, k);
                    let p = &mut image.planes[k];
                    // 与原版一致，按块行就地执行，交叉边界的处理顺序会影响结果。
                    for y in (0..h).step_by(block) {
                        for x in (0..w).step_by(block) {
                            if y > 0 && y + block < h {
                                for u in x..w.min(x + block) {
                                    edge(p, y * w + u, w, strong, thresholds, max);
                                }
                            }
                            if x > 0 && x + if strong { 2 } else { 1 } < w {
                                for v in y..h.min(y + block) {
                                    // 原版纵向去块只在通过阈值时移动行指针。
                                    // 同一行检测失败后，余下迭代的结果相同。
                                    if !edge(p, v * w + x, 1, strong, thresholds, max) {
                                        break;
                                    }
                                }
                            }
                        }
                    }
                }
            }
            Self::Deband {
                thresholds,
                range,
                direction,
                blur,
                coupling,
            } => {
                let mut valid = if coupling {
                    vec![true; image.planes[0].len()]
                } else {
                    Vec::new()
                };
                let mut result: [Vec<u16>; 4] = Default::default();
                for (k, out) in result.iter_mut().enumerate().take(count) {
                    let (w, h) = fmt.dims(image.size, k);
                    let p = &image.planes[k];
                    let threshold = thresholds[fmt.0.comp[k].plane as usize];
                    out.try_reserve_exact(p.len())
                        .map_err(|_| "无法分配去色带平面")?;
                    for (i, &v) in p.iter().enumerate() {
                        let (x, y) = ((i % w) as i64, (i / w) as i64);
                        let random = if range < 0 && direction < 0.0 {
                            0.0
                        } else {
                            let f = (x as f32 * 12.9898 + y as f32 * 78.233).sin() * 43758.547;
                            f - f.floor()
                        };
                        let d = if direction < 0.0 {
                            -direction
                        } else {
                            random * direction
                        };
                        let r = if range < 0 {
                            range.unsigned_abs() as f32
                        } else {
                            (random * range as f32).trunc()
                        };
                        let (dx, dy) = ((d.cos() * r) as i64, (d.sin() * r) as i64);
                        let refs = [(dx, dy), (dx, -dy), (-dx, -dy), (-dx, dy)].map(|(a, b)| {
                            p[(y + b).clamp(0, h as i64 - 1) as usize * w
                                + (x + a).clamp(0, w as i64 - 1) as usize]
                        });
                        let avg = (refs.map(u32::from).iter().sum::<u32>() / 4) as u16;
                        let keep = if blur {
                            avg.abs_diff(v) < threshold
                        } else {
                            refs.iter().all(|&a| a.abs_diff(v) < threshold)
                        };
                        if coupling {
                            valid[i] &= keep;
                        }
                        out.push(if keep { avg } else { v });
                    }
                }
                for (k, out) in result.iter_mut().enumerate().take(count) {
                    if coupling {
                        for (i, &ok) in valid.iter().enumerate() {
                            if !ok {
                                out[i] = image.planes[k][i];
                            }
                        }
                    }
                    std::mem::swap(&mut image.planes[k], out);
                }
            }
            Self::Blur {
                sigma,
                vertical,
                steps,
                planes,
            } => {
                for k in 0..count {
                    if !enabled(k, planes) {
                        continue;
                    }
                    let (w, h) = fmt.dims(image.size, k);
                    let plane = &mut image.planes[k];
                    let mut data = Vec::new();
                    data.try_reserve_exact(plane.len())
                        .map_err(|_| "无法分配高斯模糊缓存")?;
                    data.extend(plane.iter().map(|&v| f32::from(v)));
                    let gain = blur(&mut data, w, h, 1, sigma, steps)
                        * blur(&mut data, h, w, w, vertical, steps);
                    for (v, s) in plane.iter_mut().zip(data) {
                        *v = (s * gain).clamp(0.0, max as f32).round_ties_even() as u16;
                    }
                }
            }
        }
        Ok(())
    }
}
fn blur(data: &mut [f32], len: usize, lines: usize, stride: usize, sigma: f32, steps: u8) -> f32 {
    if sigma == 0.0 {
        return 1.0;
    }
    let lambda = f64::from(sigma * sigma) / (2.0 * f64::from(steps));
    let nu = (1.0 + 2.0 * lambda - (1.0 + 4.0 * lambda).sqrt()) / (2.0 * lambda);
    if !nu.is_normal() {
        return 1.0;
    }
    let gain = (nu / lambda).powi(i32::from(steps)) as f32;
    let bound = (1.0 / (1.0 - nu)) as f32;
    let nu = nu as f32;
    for line in 0..lines {
        let a = if stride == 1 { line * len } else { line };
        let b = a + (len - 1) * stride;
        for _ in 0..steps {
            data[a] *= bound;
            for i in (a + stride..=b).step_by(stride) {
                data[i] += nu * data[i - stride];
            }
            data[b] *= bound;
            for i in (a..b).step_by(stride).rev() {
                data[i] += nu * data[i + stride];
            }
        }
    }
    if gain.is_normal() { gain } else { 1.0 }
}
fn edge(
    p: &mut [u16],
    i: usize,
    stride: usize,
    strong: bool,
    thresholds: [i32; 4],
    max: i32,
) -> bool {
    let [a, b, c, d] = thresholds;
    let delta = i32::from(p[i]) - i32::from(p[i - stride]);
    if delta.abs() >= a || i32::from(p[i - stride].abs_diff(p[i - 2 * stride])) >= b {
        return false;
    }
    if strong && i32::from(p[i + stride].abs_diff(p[i + 2 * stride])) >= c {
        return false;
    }
    if i32::from(p[i].abs_diff(p[i + stride])) >= if strong { d } else { c } {
        return false;
    }
    let weights: &[i32] = if strong { &[2, 4, 8] } else { &[2, 8] };
    for (j, &w) in weights.iter().enumerate() {
        let (l, r) = (i - (j + 1) * stride, i + j * stride);
        p[l] = (i32::from(p[l]) + delta / w).clamp(0, max) as u16;
        p[r] = (i32::from(p[r]) - delta / w).clamp(0, max) as u16;
    }
    true
}
fn median(p: &mut [u16], (w, h): Size, (rx, ry): Size, percentile: f32, max: usize) {
    // 双层滑动直方图避免每个输出像素都对邻域重新排序。
    let mut fine = vec![0u32; max + 1];
    let mut coarse = vec![0u32; (max + 1) >> 4];
    let rank = (((2 * rx + 1) * (2 * ry + 1) - 1) as f32 * percentile) as u32;
    let input = p.to_vec();
    // 只在首行初始化。以后采用蛇形遍历，换行也只增减两条边。
    let mut x = 0usize;
    for y in 0..h {
        for col in 0..w {
            let mut change = |u: usize, v: usize, add: bool| {
                let value = usize::from(input[v.min(h - 1) * w + u.min(w - 1)]);
                if add {
                    fine[value] += 1;
                    coarse[value >> 4] += 1;
                } else {
                    fine[value] -= 1;
                    coarse[value >> 4] -= 1;
                }
            };
            if col == 0 {
                for dx in 0..=rx * 2 {
                    let u = (x + dx).saturating_sub(rx);
                    if y == 0 {
                        for dy in 0..=ry * 2 {
                            change(u, dy.saturating_sub(ry), true);
                        }
                    } else {
                        change(u, y.saturating_sub(ry + 1), false);
                        change(u, y + ry, true);
                    }
                }
            } else {
                let (leave, enter) = if y % 2 == 0 {
                    (x.saturating_sub(rx + 1), x + rx)
                } else {
                    (x + rx + 1, x.saturating_sub(rx))
                };
                for dy in 0..=ry * 2 {
                    let v = (y + dy).saturating_sub(ry);
                    change(leave, v, false);
                    change(enter, v, true);
                }
            }
            let mut sum = 0;
            let mut group = 0;
            while sum + coarse[group] <= rank {
                sum += coarse[group];
                group += 1;
            }
            let mut value = group << 4;
            while sum + fine[value] <= rank {
                sum += fine[value];
                value += 1;
            }
            p[y * w + x] = value as u16;
            if col + 1 < w {
                if y % 2 == 0 {
                    x += 1;
                } else {
                    x -= 1;
                }
            }
        }
    }
}
