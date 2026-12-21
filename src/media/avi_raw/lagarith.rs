// SPDX-License-Identifier: LGPL-2.1-or-later
//! Lagarith 无损视频解码，参考 libavcodec/lagarith.c 与 lagarithrac.h。
use super::{Format, Result, Size, le};
const BITS: &[u8] = &[
    7, 7, 2, 7, 3, 4, 5, 6, 7, 7, 7, 7, 7, 6, 7, 4, 5, 7, 7, 7, 7, 5, 6, 7, 7, 7, 7, 7, 7, 6, 7, 7,
    7, 7, 7, 6, 7, 7, 7, 7, 7, 7, 7, 7, 7, 7, 7, 7, 7, 7, 7, 7, 7,
];
const CODES: &[u8] = &[
    0x01, 0x02, 0x03, 0x03, 0x03, 0x03, 0x03, 0x03, 0x04, 0x05, 0x08, 0x09, 0x0A, 0x0B, 0x0B, 0x0B,
    0x0B, 0x10, 0x11, 0x12, 0x13, 0x13, 0x13, 0x14, 0x15, 0x20, 0x21, 0x22, 0x23, 0x23, 0x24, 0x25,
    0x28, 0x29, 0x2A, 0x2B, 0x2B, 0x40, 0x41, 0x42, 0x43, 0x44, 0x45, 0x48, 0x49, 0x4A, 0x4B, 0x50,
    0x51, 0x52, 0x53, 0x54, 0x55,
];
const SYMBOLS: &[u8] = &[
    20, 12, 0, 12, 1, 2, 4, 7, 7, 28, 4, 25, 17, 10, 17, 3, 6, 2, 23, 15, 15, 5, 9, 10, 31, 1, 22,
    14, 14, 8, 9, 30, 6, 27, 19, 11, 19, 0, 21, 13, 13, 8, 29, 5, 26, 18, 18, 3, 24, 16, 16, 11,
    32,
];

struct Bits<'a>(&'a [u8], usize);
impl Bits<'_> {
    fn read(&mut self, n: u8) -> Result<u32> {
        let mut v = 0;
        for _ in 0..n {
            let b = *self.0.get(self.1 / 8).ok_or("Lagarith 概率头截断")?;
            v = (v << 1) | u32::from((b >> (7 - self.1 % 8)) & 1);
            self.1 += 1;
        }
        Ok(v)
    }
    fn prob(&mut self) -> Result<u32> {
        let mut v = 0;
        for bits in 1..=7 {
            v = (v << 1) | self.read(1)? as u8;
            if let Some(i) = BITS
                .iter()
                .enumerate()
                .position(|(i, &b)| b == bits && CODES[i] == v)
            {
                return match SYMBOLS[i] {
                    0 => Ok(0),
                    n @ 1..=31 => Ok(((1 << n) | self.read(n)?) - 1),
                    _ => Err("Lagarith 概率超出范围".into()),
                };
            }
        }
        Err("Lagarith 概率码无效".into())
    }
}

struct Range<'a> {
    src: &'a [u8],
    pos: usize,
    low: u32,
    range: u32,
    scale: u32,
    p: [u32; 257],
}
impl<'a> Range<'a> {
    fn new(src: &'a [u8]) -> Result<Self> {
        let mut bits = Bits(src, 0);
        let mut p = [0u32; 257];
        let mut i = 1;
        let mut total = 0u32;
        while i <= 256 {
            let v = bits.prob()?;
            total = total.checked_add(v).ok_or("Lagarith 概率溢出")?;
            p[i] = v;
            i += 1;
            if v == 0 {
                i += bits.prob()?.min(256) as usize
            }
        }
        if total == 0 || total > 1 << 23 {
            return Err("Lagarith 概率总数无效".into());
        }
        let target = total.next_power_of_two();
        let scale = target.ilog2();
        if total != target {
            // 按原始软浮点算法给 52 位尾数取整，剩余概率只向前 128 个非零槽分配。
            let mul = ((1u128 << (52 + scale)) + u128::from(total / 2)) / u128::from(total);
            for x in &mut p[1..] {
                let y = u128::from(*x) * mul;
                let rounding = 1u128 << ((y >> 53).max(1).ilog2());
                *x = ((y + rounding) >> 52) as u32;
            }
            let mut rest = target
                .checked_sub(p.iter().sum())
                .ok_or("Lagarith 归一化失败")?;
            if p[1..129].iter().all(|&x| x == 0) {
                return Err("Lagarith 概率头缺少有效值".into());
            }
            while rest != 0 {
                for x in &mut p[1..129] {
                    if *x > 0 && rest > 0 {
                        *x += 1;
                        rest -= 1
                    }
                }
            }
        }
        for i in 1..=256 {
            p[i] += p[i - 1]
        }
        let pos = bits.1.div_ceil(8);
        let low = u32::from(*src.get(pos).ok_or("Lagarith 算术数据缺失")? >> 1);
        Ok(Self {
            src,
            pos,
            low,
            range: 128,
            scale,
            p,
        })
    }
    fn next(&mut self) -> Result<u8> {
        while self.range <= 0x800000 {
            if self.pos > self.src.len() + 4 {
                return Err("Lagarith 算术数据截断".into());
            }
            let a = self.src.get(self.pos).copied().unwrap_or(0);
            let b = self.src.get(self.pos + 1).copied().unwrap_or(0);
            self.low = (self.low << 8) | u32::from((a << 7) | (b >> 1));
            self.range <<= 8;
            self.pos += 1;
        }
        let unit = self.range >> self.scale;
        let i = if self.low < unit * self.p[1] {
            0
        } else {
            let x = self.low / unit;
            self.p
                .partition_point(|&v| v <= x)
                .saturating_sub(1)
                .min(255)
        };
        let start = unit * self.p[i];
        self.low -= start;
        self.range = if i == 255 {
            self.range - start
        } else {
            unit * self.p[i + 1] - start
        };
        if self.range == 0 {
            self.range = 128
        }
        Ok(i as u8)
    }
}

fn plane(src: &[u8], w: usize, n: usize, fmt: &str, luma: bool) -> Result<Vec<u8>> {
    if src.len() < 2 {
        return Err("Lagarith 缺少平面".into());
    }
    let esc = src[0];
    let mut p = match esc {
        255 => return Ok(vec![src[1]; n]),
        4 => src.get(1..=n).ok_or("Lagarith 裸平面截断")?.to_vec(),
        0..=3 if src.len() >= 5 => {
            let off = if esc != 0 && (le(&src[1..]) as usize) < n {
                5
            } else {
                1
            };
            let mut decoder = Range::new(&src[off..])?;
            let mut p = vec![0; n];
            let mut i = 0;
            let mut zeros = 0;
            while i < n {
                let v = decoder.next()?;
                p[i] = v;
                i += 1;
                if esc != 0 && v == 0 {
                    zeros += 1
                } else {
                    zeros = 0
                }
                if esc != 0 && zeros == esc {
                    let x = i16::from(decoder.next()? as i8);
                    i += ((x * 2) ^ (x >> 7)) as usize;
                    zeros = 0;
                }
            }
            p
        }
        _ => return Err("Lagarith 不支持此转义模式".into()),
    };
    // YUY2 的亮度行从第二个样本独立累加，梯度截为 8 位后再取中值。
    let yuy = fmt == "yuv422p";
    let head = if yuy { if luma { 4 } else { 2 } } else { 0 };
    for i in 1 + usize::from(yuy && luma)..n {
        let l = p[i - 1];
        let pred = if i < w + head {
            l
        } else {
            let u = p[i - w];
            let tl = if i > w {
                p[i - w - 1]
            } else if fmt == "yuv420p" {
                p[0]
            } else {
                l
            };
            let mut g = i16::from(l) + i16::from(u) - i16::from(tl);
            if yuy {
                g &= 255
            }
            g.clamp(i16::from(l.min(u)), i16::from(l.max(u))) as u8
        };
        p[i] = p[i].wrapping_add(pred);
    }
    Ok(p)
}

pub(super) fn format(t: u8, default: &'static str) -> Result<&'static str> {
    match t {
        2 | 4 => Ok("gbrp"),
        3 => Ok("yuv422p"),
        5 | 6 => Ok(default),
        8 | 9 => Ok("gbrap"),
        10 => Ok("yuv420p"),
        _ => Err("不支持此 Lagarith 帧类型".into()),
    }
}
pub(super) fn decode(fmt: &'static str, size: Size, src: &[u8]) -> Result<Vec<u8>> {
    let t = *src.first().ok_or("Lagarith 缺少帧类型")?;
    let rgb = fmt.starts_with("gbr");
    if format(t, fmt)? != fmt {
        return Err("Lagarith 帧内格式发生改变".into());
    }
    let n = size.0 * size.1;
    let planes = if fmt == "gbrap" { 4 } else { 3 };
    if rgb && matches!(t, 5 | 6 | 9) {
        let colors = match (t, src) {
            (5, [_, v, ..]) => [*v; 4],
            (6, [_, b, g, r, ..]) => [*g, *b, *r, 255],
            (9, [_, b, g, r, a, ..]) => [*g, *b, *r, *a],
            _ => return Err("Lagarith 纯色帧截断".into()),
        };
        let mut out = Vec::with_capacity(planes * n);
        for &v in &colors[..planes] {
            out.resize(out.len() + n, v)
        }
        return Ok(out);
    }
    let header = 1 + 4 * (planes - 1);
    if src.len() < header {
        return Err("Lagarith 偏移表缺失".into());
    }
    let mut offsets = vec![header];
    for off in src[1..header].as_chunks::<4>().0 {
        offsets.push(le(off) as usize)
    }
    if rgb {
        offsets.swap(0, 1)
    } else if t == 10 {
        offsets.swap(1, 2)
    }
    let (widths, sizes) = Format::parse(fmt)?.layout(size)?;
    let mut out = Vec::new();
    for (i, off) in offsets.into_iter().enumerate() {
        if off < header || off >= src.len() {
            return Err("Lagarith 平面偏移无效".into());
        }
        let p = plane(&src[off..], widths[i], sizes[i], fmt, i == 0)?;
        if rgb {
            for row in p.chunks_exact(widths[i]).rev() {
                out.extend(row)
            }
        } else {
            out.extend(p)
        }
    }
    if rgb {
        for i in n..3 * n {
            out[i] = out[i].wrapping_add(out[i % n])
        }
    }
    Ok(out)
}
