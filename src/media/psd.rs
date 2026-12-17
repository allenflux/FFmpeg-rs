// SPDX-License-Identifier: LGPL-2.1-or-later
//! PSD 合成图。参考 libavcodec/psd.c，Copyright (c) 2016 Jokyo Images。
//! 图层与蒙版不载入内存，只读取合并图透明度标志和末尾的颜色平面。
use super::*;

fn number(r: &mut impl Read) -> Result<u32> {
    let mut word = [0; 4];
    r.read_exact(&mut word)?;
    Ok(u32::from_be_bytes(word))
}

fn decode_row(mut src: &[u8], mut dst: &mut [u8]) -> Result<()> {
    while let Some((&tag, rest)) = src.split_first() {
        src = rest;
        let n = match tag {
            0..=127 => tag as usize + 1,
            128 => continue,
            _ => 257 - tag as usize,
        };
        let (out, next) = dst.split_at_mut_checked(n).ok_or("PSD 游程超出行宽")?;
        dst = next;
        if tag < 128 {
            let (literal, rest) = src.split_at_checked(n).ok_or("PSD 原始数据截断")?;
            out.copy_from_slice(literal);
            src = rest;
        } else {
            let (&v, rest) = src.split_first().ok_or("PSD 缺少游程值")?;
            out.fill(v);
            src = rest;
        }
    }
    if !dst.is_empty() {
        return Err("PSD 扫描行不完整".into());
    }
    Ok(())
}

pub(super) fn open(job: &mut Job, fmt: &str) -> Result<(Box<dyn Demuxer>, bool)> {
    let mut r = BufReader::new(crate::source::open(&job.input)?);
    let mut header = [0; 26];
    r.read_exact(&mut header)?;
    if &header[..6] != b"8BPS\x00\x01" {
        return Err("无效的 PSD 头部".into());
    }
    let word = |i: usize| u16::from_be_bytes([header[i], header[i + 1]]) as usize;
    let (count, depth, mode) = (word(12), word(22), word(24));
    if !(1..=56).contains(&count) {
        return Err("无效的 PSD 通道数量".into());
    }
    let (w, h) = (
        u32::from_be_bytes(header[18..22].try_into()?),
        u32::from_be_bytes(header[14..18].try_into()?),
    );
    crate::video::check_size((w, h))?;
    job.access.dimensions(w, h)?;
    let (w, h) = (w as usize, h as usize);
    let palette_len = number(&mut r)?;
    let mut palette = [255; 1024];
    let entries = 256.min(palette_len / 3);
    let mut colors = [0; 256];
    for c in (0..3).rev() {
        r.read_exact(&mut colors[..entries as usize])?;
        for (px, &color) in palette
            .as_chunks_mut::<4>()
            .0
            .iter_mut()
            .zip(&colors)
            .take(entries as usize)
        {
            px[c] = color;
        }
    }
    r.seek_relative(i64::from(palette_len - entries * 3))?;
    let resources = number(&mut r)?;
    r.seek_relative(resources.into())?;
    let layers = number(&mut r)?;
    let transparent = if layers >= 6 {
        let mut b = [0; 6];
        r.read_exact(&mut b)?;
        r.seek_relative(i64::from(layers - 6))?;
        b[4] & 128 != 0
    } else {
        r.seek_relative(layers.into())?;
        false
    };
    let mut compression = [0; 2];
    r.read_exact(&mut compression)?;
    let main = match mode {
        0..=2 | 8 => 1,
        3 => 3,
        4 => 4,
        _ => return Err("不支持的 PSD 颜色模式".into()),
    };
    if count < main {
        return Err("PSD 主通道缺失".into());
    }
    let alpha = transparent && count > main && !matches!(mode, 0 | 2);
    let name = match (mode, depth, alpha) {
        (0, 1, _) => "monow",
        (2, 8, _) => "pal8",
        (1 | 8, 8, false) => "gray",
        (1 | 8, 16, false) => "gray16be",
        (1 | 8, 32, false) => "grayf32be",
        (1 | 8, 8, true) => "ya8",
        (1 | 8, 16, true) => "ya16be",
        (3 | 4, 8, false) => "gbrp",
        (3 | 4, 16, false) => "gbrp16be",
        (3 | 4, 8, true) => "gbrap",
        (3 | 4, 16, true) => "gbrap16be",
        _ => return Err("不支持的 PSD 通道位深".into()),
    };
    let row = (w * depth).div_ceil(8);
    let plane = h * row;
    let length = plane * (main + usize::from(alpha));
    let capacity = length + if mode == 2 { 1024 } else { 0 };
    job.access.allocation(capacity)?;
    let mut data = Vec::new();
    data.try_reserve_exact(capacity)?;
    data.resize(length, 0);
    match u16::from_be_bytes(compression) {
        0 => r.read_exact(&mut data)?,
        1 => {
            let size = count * h * 2;
            job.access.allocation(size)?;
            let mut sizes = vec![0; size];
            r.read_exact(&mut sizes)?;
            let mut encoded = Vec::new();
            for (dst, &len) in data.chunks_exact_mut(row).zip(sizes.as_chunks::<2>().0) {
                let n = u16::from_be_bytes(len) as usize;
                job.access.allocation(n)?;
                encoded.resize(n, 0);
                r.read_exact(&mut encoded)?;
                decode_row(&encoded, dst)?;
            }
        }
        _ => return Err("不支持的 PSD 压缩方式".into()),
    }
    if mode == 2 {
        data.extend_from_slice(&palette);
    } else if main == 1 && alpha {
        let step = depth / 8;
        let mut packed = Vec::with_capacity(length);
        for (y, a) in data[..plane]
            .chunks_exact(step)
            .zip(data[plane..].chunks_exact(step))
        {
            packed.extend_from_slice(y);
            packed.extend_from_slice(a);
        }
        data = packed;
    } else if main >= 3 {
        if mode == 4 {
            let (rgb, ka) = data.split_at_mut(plane * 3);
            for component in rgb.chunks_exact_mut(plane) {
                if depth == 8 {
                    for (v, &k) in component.iter_mut().zip(ka.iter()) {
                        *v = ((u32::from(*v) * u32::from(k) * 257) >> 16) as u8;
                    }
                } else {
                    for (v, &k) in component
                        .as_chunks_mut::<2>()
                        .0
                        .iter_mut()
                        .zip(ka.as_chunks::<2>().0)
                    {
                        let mul =
                            u64::from(u16::from_be_bytes(*v)) * u64::from(u16::from_be_bytes(k));
                        *v = (((mul * 65537) >> 32) as u16).to_be_bytes();
                    }
                }
            }
            data.drain(plane * 3..plane * 4);
        }
        data[..3 * plane].rotate_left(plane);
    }
    still::output(job, fmt, (w, h), name, data, None)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn packbits_checks_row_boundaries() {
        let mut out = [0; 5];
        decode_row(&[1, 2, 3, 128, 254, 7], &mut out).unwrap();
        assert_eq!(out, [2, 3, 7, 7, 7]);
        for bad in [&[6u8, 1][..], &[252], &[251, 0], &[1, 0, 1]] {
            assert!(decode_row(bad, &mut out).is_err());
        }
    }
}
