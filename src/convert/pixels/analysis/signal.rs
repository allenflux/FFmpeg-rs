// SPDX-License-Identifier: LGPL-2.1-or-later
//! signalstats 的亮度、色度、饱和度和色调统计。直方图按位深分配，
//! 不为饱和度与色调额外持有整幅图像。
use super::*;

pub(super) fn flags(text: &str) -> Result<u8> {
    let mut flags = 0;
    for (k, v) in fields(text, &["stat"]) {
        if k != "stat" {
            return Err("仅支持 signalstats 的分析选项".into());
        }
        for part in v.split('+') {
            flags |= match part {
                "tout" => 1,
                "vrep" => 2,
                "brng" => 4,
                _ => part.parse::<u8>()?,
            };
        }
    }
    if flags > 7 {
        return Err("无效的信号分析选项".into());
    }
    Ok(flags)
}

// 等价于原版统计项的 %g，六位有效数字，指数输出至少两位。
fn number(v: f64) -> String {
    if v == 0. {
        return "0".into();
    }
    let sci = format!("{v:.5e}");
    let Some((base, exp)) = sci.split_once('e') else {
        return sci;
    };
    let exp = exp.parse::<i32>().unwrap_or(0);
    if !(-4..6).contains(&exp) {
        let val = base.trim_end_matches('0').trim_end_matches('.');
        return format!("{val}e{exp:+03}");
    }
    let digits = (5 - exp) as usize;
    let s = format!("{v:.digits$}");
    if digits == 0 {
        s
    } else {
        s.trim_end_matches('0').trim_end_matches('.').into()
    }
}
fn add(tags: &mut Tags, name: &str, value: impl ToString) {
    tags.push((format!("lavfi.signalstats.{name}"), value.to_string()));
}
fn summarize(tags: &mut Tags, key: &str, hist: &[usize], n: usize) {
    let mut sum = 0u64;
    let (mut low, mut high) = (None, None);
    let mut count = 0;
    let cut = |f: f64| ((n as f64) * f / 100f64).round_ties_even() as usize;
    let (a, b) = (cut(10.), cut(90.));
    for (i, &v) in hist.iter().enumerate() {
        sum += v as u64 * i as u64;
        count += v;
        if count >= a {
            low.get_or_insert(i);
        }
        if count >= b {
            high.get_or_insert(i);
        }
    }
    let min = hist.iter().position(|v| *v != 0).unwrap_or(0);
    let max = hist.iter().rposition(|v| *v != 0).unwrap_or(0);
    add(tags, &format!("{key}MIN"), min);
    add(tags, &format!("{key}LOW"), low.unwrap_or(0));
    add(tags, &format!("{key}AVG"), number(sum as f64 / n as f64));
    add(tags, &format!("{key}HIGH"), high.unwrap_or(0));
    add(tags, &format!("{key}MAX"), max);
}
fn outliers(data: &[u16], w: usize, h: usize, threshold: i32) -> usize {
    let mut count = 0;
    for y in 1..h.saturating_sub(1) {
        // 若上下各有两行可用，须同时通过相邻行和隔行检测，避免误判交织场。
        let depth = if y >= 2 && y + 2 < h { 2 } else { 1 };
        for x in 1..w.saturating_sub(1) {
            let outside = (1..=depth).all(|dy| {
                (x - 1..=x + 1).all(|i| {
                    let a = i32::from(data[(y - dy) * w + i]);
                    let b = i32::from(data[y * w + i]);
                    let c = i32::from(data[(y + dy) * w + i]);
                    (a + c - 2 * b).abs() >= 2 * ((c - a).abs() + threshold)
                })
            });
            count += usize::from(outside);
        }
    }
    count
}
pub(super) fn analyze(img: &Image, prev: &Image, flags: u8, tags: &mut Tags) -> Result<()> {
    let fmt = img.fmt;
    if fmt.rgb() || fmt.0.count < 3 {
        return Err("signalstats 要求平面 YUV 像素".into());
    }
    let bins = 1usize << fmt.depth();
    let mut hist = vec![0usize; bins];
    let mut masks = [0u16; 3];
    let mut diffs = [0u64; 3];
    let names = ["Y", "U", "V"];
    for (p, name) in names.iter().enumerate() {
        hist.fill(0);
        for (&v, &u) in img.planes[p].iter().zip(&prev.planes[p]) {
            hist[v as usize] += 1;
            masks[p] |= v;
            diffs[p] += u64::from(v.abs_diff(u));
        }
        summarize(tags, name, &hist, img.planes[p].len());
    }
    let mid = (bins / 2) as f32;
    let mut hues = [0usize; 360];
    hist.fill(0);
    let chroma = img.planes[1].len();
    for (&u, &v) in img.planes[1].iter().zip(&img.planes[2]) {
        let (u, v) = (f32::from(u) - mid, f32::from(v) - mid);
        let sat = u.hypot(v) as usize;
        let hue = ((f64::from(u.atan2(v)).to_degrees() + 180.) as f32).floor() as usize % 360;
        hist[sat] += 1;
        hues[hue] += 1;
    }
    summarize(tags, "SAT", &hist, chroma);
    let (mut count, mut med, mut sum) = (0, None, 0u64);
    for (i, &v) in hues.iter().enumerate() {
        sum += v as u64 * i as u64;
        count += v;
        if count > chroma / 2 {
            med.get_or_insert(i);
        }
    }
    add(tags, "HUEMED", med.unwrap_or(0));
    add(tags, "HUEAVG", number(sum as f64 / chroma as f64));
    for (i, k) in names.iter().enumerate() {
        add(
            tags,
            &format!("{k}DIF"),
            number(diffs[i] as f64 / img.planes[i].len() as f64),
        );
    }
    for (i, k) in names.iter().enumerate() {
        add(tags, &format!("{k}BITDEPTH"), masks[i].count_ones());
    }
    let (w, h) = img.size;
    let data = &img.planes[0];
    let ratio = |n: usize| number(n as f64 / data.len() as f64);
    let scale = (bins / 256) as u16;
    if flags & 1 != 0 {
        add(
            tags,
            "TOUT",
            ratio(outliers(data, w, h, 5 * i32::from(scale))),
        );
    }
    if flags & 2 != 0 {
        let count = (4..h)
            .filter(|&y| {
                (0..w)
                    .map(|x| usize::from(data[y * w + x].abs_diff(data[(y - 4) * w + x])))
                    .sum::<usize>()
                    < w
            })
            .count();
        add(tags, "VREP", ratio(count * w));
    }
    if flags & 4 != 0 {
        let stride = fmt.dims(img.size, 1).0;
        let count = data
            .iter()
            .enumerate()
            .filter(|&(i, v)| {
                let j = ((i / w) >> fmt.0.sy) * stride + ((i % w) >> fmt.0.sx);
                !(16 * scale..=235 * scale).contains(v)
                    || [1, 2]
                        .iter()
                        .any(|&p| !(16 * scale..=240 * scale).contains(&img.planes[p][j]))
            })
            .count();
        add(tags, "BRNG", ratio(count));
    }
    Ok(())
}
