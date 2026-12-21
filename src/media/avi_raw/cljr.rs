// SPDX-License-Identifier: LGPL-2.1-or-later
//! Cirrus Logic AccuPak。参考 libavcodec/cljrenc.c、cljrdec.c。
//! 每个大端字由反序的四个 5 位亮度和两个 6 位色度构成。
use super::{Job, Result, Size};

pub(super) fn encode(job: &Job, (w, h): Size, data: &[u8], frame: u32) -> Result<Vec<u8>> {
    if !w.is_multiple_of(4) && job.vopts.get("strict").is_none() {
        return Err("CLJR 宽度必须是 4 的倍数，非标准尺寸需 -strict -1".into());
    }
    let mode = job
        .vopts
        .get("dither_type")
        .map(str::parse::<u8>)
        .transpose()?
        .unwrap_or(1);
    let n = w * h;
    let cw = w.div_ceil(4);
    if data.len() != n + 2 * cw * h {
        return Err("CLJR 图像平面长度不匹配".into());
    }
    let mut rng = frame;
    let mut out = Vec::with_capacity(4 * cw * h);
    for row in 0..h {
        for group in 0..cw {
            rng = match mode {
                0 => 0x492a0000,
                1 => rng.wrapping_mul(1664525).wrapping_add(1013904223),
                2 => [[0x10400000, 0x104f0000], [0xcb2a0000, 0xcb250000]][row % 2][group % 2],
                _ => return Err("CLJR 抖动模式必须在 0 到 2 之间".into()),
            };
            let mut word = 0u32;
            for j in (0..4).rev() {
                let x = 4 * group + j;
                let y = if x < w {
                    u32::from(data[row * w + x])
                } else {
                    0
                };
                let bias = (rng >> (20 + 3 * j)) & 7;
                word = (word << 5) | ((249 * (y + bias)) >> 11);
            }
            for p in 0..2 {
                let v = u32::from(data[n + (p * h + row) * cw + group]);
                let bias = (rng >> (18 - 2 * p)) & 3;
                word = (word << 6) | ((253 * (v + bias)) >> 10);
            }
            out.extend(word.to_be_bytes());
        }
    }
    Ok(out)
}

pub(super) fn decode((w, h): Size, input: &[u8]) -> Result<Vec<u8>> {
    let cw = w.div_ceil(4);
    if input.len() != 4 * cw * h {
        return Err("CLJR 帧长不匹配".into());
    }
    let n = w * h;
    let mut pixels = vec![0; n + 2 * cw * h];
    for (k, bytes) in input.as_chunks::<4>().0.iter().enumerate() {
        let word = u32::from_be_bytes(*bytes);
        let x = k % cw * 4;
        for j in 0..4.min(w - x) {
            pixels[k / cw * w + x + j] = ((((word >> (12 + 5 * j)) & 31) * 33) >> 2) as u8;
        }
        pixels[n + k] = ((word >> 6) & 63) as u8 * 4;
        pixels[n + cw * h + k] = (word & 63) as u8 * 4;
    }
    Ok(pixels)
}
