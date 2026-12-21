// SPDX-License-Identifier: LGPL-2.1-or-later
//! 曲线只在建立滤镜时求解，逐帧使用查找表。先按通道映射，再应用主曲线。
use super::*;
type Points = Vec<(f64, f64)>;
pub(super) fn parse(args: &str, depth: i32) -> Result<[Vec<u16>; 3]> {
    let (mut preset, mut all, mut pchip) = ("none", "", false);
    let mut curves = [None; 4];
    for (k, v) in options(args, &["preset", "master", "red", "green", "blue", "all"]) {
        match k {
            "preset" => preset = v,
            "r" | "red" => curves[0] = Some(v),
            "g" | "green" => curves[1] = Some(v),
            "b" | "blue" => curves[2] = Some(v),
            "m" | "master" => curves[3] = Some(v),
            "all" => all = v,
            "interp" => {
                pchip = match v {
                    "natural" | "0" => false,
                    "pchip" | "1" => true,
                    _ => return Err("无效的曲线插值方法".into()),
                }
            }
            _ => return Err("无效的曲线选项".into()),
        }
    }
    let defaults = match preset {
        "none" | "0" => [""; 4],
        "color_negative" | "1" => [
            "0.129/1 0.466/0.498 0.725/0",
            "0.109/1 0.301/0.498 0.517/0",
            "0.098/1 0.235/0.498 0.423/0",
            "",
        ],
        "cross_process" | "2" => [
            "0/0 0.25/0.156 0.501/0.501 0.686/0.745 1/1",
            "0/0 0.25/0.188 0.38/0.501 0.745/0.815 1/0.815",
            "0/0 0.231/0.094 0.709/0.874 1/1",
            "",
        ],
        "darker" | "3" => ["", "", "", "0/0 0.5/0.4 1/1"],
        "increase_contrast" | "4" => ["", "", "", "0/0 0.149/0.066 0.831/0.905 0.905/0.98 1/1"],
        "lighter" | "5" => ["", "", "", "0/0 0.4/0.5 1/1"],
        "linear_contrast" | "6" => ["", "", "", "0/0 0.305/0.286 0.694/0.713 1/1"],
        "medium_contrast" | "7" => ["", "", "", "0/0 0.286/0.219 0.639/0.643 1/1"],
        "negative" | "8" => ["", "", "", "0/1 1/0"],
        "strong_contrast" | "9" => ["", "", "", "0/0 0.301/0.196 0.592/0.6 0.686/0.737 1/1"],
        "vintage" | "10" => [
            "0/0.11 0.42/0.51 1/0.95",
            "0/0 0.50/0.48 1/1",
            "0/0.22 0.49/0.44 1/0.8",
            "",
        ],
        _ => return Err("未知色彩曲线预设".into()),
    };
    let n = (1usize << depth) - 1;
    let master = table(curves[3].unwrap_or(defaults[3]), n, pchip)?;
    let mut result: [Vec<u16>; 3] = Default::default();
    for (c, lut) in result.iter_mut().enumerate() {
        *lut = table(
            curves[c].unwrap_or(if all.is_empty() { defaults[c] } else { all }),
            n,
            pchip,
        )?;
        for value in lut {
            *value = master[usize::from(*value)];
        }
    }
    Ok(result)
}
fn table(s: &str, n: usize, pchip: bool) -> Result<Vec<u16>> {
    let mut points = Points::new();
    let scale = n as f64;
    for pair in s.split_whitespace() {
        let (x, y) = pair.split_once('/').ok_or("曲线点需要 x/y")?;
        let (x, y) = (x.parse::<f64>()?, y.parse::<f64>()?);
        if !(0.0..=1.0).contains(&x)
            || !(0.0..=1.0).contains(&y)
            || points
                .last()
                .is_some_and(|p| (p.0 * scale) as usize >= (x * scale) as usize)
        {
            return Err("曲线点必须在 0 至 1 之间，横坐标严格递增".into());
        }
        points.push((x, y));
    }
    Ok(match points.len() {
        0 => (0..=n).map(|x| x as u16).collect(),
        1 => vec![(points[0].1 * scale) as u16; n + 1],
        _ if pchip => hermite(points, n),
        _ => spline(points, n),
    })
}
fn spline(points: Points, n: usize) -> Vec<u16> {
    let count = points.len();
    let scale = n as f64;
    let h = points
        .windows(2)
        .map(|x| x[1].0 - x[0].0)
        .collect::<Vec<_>>();
    let mut r = vec![0.0; count];
    let mut above = vec![0.0; count];
    // 自然三次样条两端二阶导数为零，中间点由三对角方程求解。
    for i in 1..count - 1 {
        let (a, b) = (h[i - 1], h[i]);
        let k = 1.0 / (2.0 * (a + b) - a * above[i - 1]);
        above[i] = b * k;
        let v = 6.0 * ((points[i + 1].1 - points[i].1) / b - (points[i].1 - points[i - 1].1) / a);
        r[i] = (v - a * r[i - 1]) * k;
    }
    for i in (0..count - 1).rev() {
        r[i] -= above[i] * r[i + 1];
    }
    let mut lut = vec![(points[0].1 * scale) as u16; n + 1];
    for (i, p) in points.windows(2).enumerate() {
        let (start, end) = ((p[0].0 * scale) as usize, (p[1].0 * scale) as usize);
        let a = p[0].1;
        let b = (p[1].1 - a) / h[i] - h[i] * r[i] / 2.0 - h[i] * (r[i + 1] - r[i]) / 6.0;
        let c = r[i] / 2.0;
        let d = (r[i + 1] - r[i]) / (6.0 * h[i]);
        for (j, v) in lut[start..end].iter_mut().enumerate() {
            let x = j as f64 / scale;
            *v = ((a + b * x + c * x * x + d * x * x * x) * scale).clamp(0.0, scale) as u16;
        }
    }
    let last = points[count - 1];
    lut[(last.0 * scale) as usize..].fill((last.1 * scale) as u16);
    lut
}
fn edge(a: f64, b: f64, x: f64, y: f64) -> f64 {
    let d = ((2.0 * a + b) * x - a * y) / (a + b);
    if d * x <= 0.0 {
        0.0
    } else if y * x <= 0.0 && d.abs() > 3.0 * x.abs() {
        3.0 * x
    } else {
        d
    }
}
fn half(x: f64, f: f64, d: f64) -> f64 {
    let x2 = x * x;
    let x3 = x2 * x;
    f * (3.0 * x2 - 2.0 * x3) + d * (x3 - x2)
}
fn hermite(mut points: Points, n: usize) -> Vec<u16> {
    let scale = n as f64;
    for p in &mut points {
        p.0 *= scale;
        p.1 *= scale;
    }
    let last = points.len() - 1;
    let h = points
        .windows(2)
        .map(|p| p[1].0 - p[0].0)
        .collect::<Vec<_>>();
    let m = points
        .windows(2)
        .zip(&h)
        .map(|(p, w)| (p[1].1 - p[0].1) / w)
        .collect::<Vec<_>>();
    if last == 1 {
        let b = points[0].1 - points[0].0 * m[0];
        return (0..=n)
            .map(|i| (i as f64 * m[0] + b).clamp(0.0, scale) as u16)
            .collect();
    }
    let mut d = vec![0.0; points.len()];
    d[0] = edge(h[0], h[1], m[0], m[1]);
    d[last] = edge(h[last - 1], h[last - 2], m[last - 1], m[last - 2]);
    for i in 1..last {
        if m[i - 1] * m[i] > 0.0 {
            let a = 2.0 * h[i] + h[i - 1];
            let b = h[i] + 2.0 * h[i - 1];
            d[i] = (a + b) / (a / m[i - 1] + b / m[i]);
        }
    }
    let mut lut = vec![points[0].1 as u16; n + 1];
    let mut x = points[0].0.ceil() as usize;
    for i in 0..last {
        while (x as f64) < points[i + 1].0 {
            let t = (x as f64 - points[i].0) / h[i];
            lut[x] = (half(1.0 - t, points[i].1, -h[i] * d[i])
                + half(t, points[i + 1].1, h[i] * d[i + 1]))
            .clamp(0.0, scale) as u16;
            x += 1;
        }
    }
    lut[x..].fill(points[last].1 as u16);
    lut
}
