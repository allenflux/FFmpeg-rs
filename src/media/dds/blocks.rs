// SPDX-License-Identifier: MIT
//! DDS 的 4×4 纹理块。按 libavcodec/texturedsp.c 的整数精度展开颜色、透明度和法线。
//! 原作者及许可见项目 NOTICE。
type Pixel = [u8; 4];

#[derive(Copy, Clone)]
pub(super) enum Block {
    Bc1,
    Bc2(bool),
    Bc3(bool),
    Bc4(bool),
    Bc5 { signed: bool, swap: bool },
}

pub(super) fn normal(x: u8, y: u8) -> Pixel {
    let d = (255 * 255 - i32::from(x).pow(2) - i32::from(y).pow(2)) / 2;
    let z = if d > 0 {
        (d as f32).sqrt().round_ties_even() as u8
    } else {
        127
    };
    [x, y, z, 255]
}

pub(super) fn ycocg([r, g, b, y]: Pixel, scaled: bool) -> Pixel {
    let scale = if scaled { i32::from(b >> 3) + 1 } else { 1 };
    let co = (i32::from(r) - 128) / scale;
    let cg = (i32::from(g) - 128) / scale;
    let clip = |d: i32| (i32::from(y) + d).clamp(0, 255) as u8;
    [
        clip(co - cg),
        clip(cg),
        clip(-co - cg),
        if scaled { 255 } else { b },
    ]
}

fn colors(bits: &[u8], bc1: bool) -> [Pixel; 16] {
    let expand = |x: u16, n: u16| {
        let t = x * 255 + n / 2;
        ((t / n + t) / n) as u8
    };
    let unpack = |c: u16| {
        [
            expand(c >> 11, 32),
            expand((c >> 5) & 63, 64),
            expand(c & 31, 32),
            255,
        ]
    };
    let c0 = u16::from_le_bytes([bits[0], bits[1]]);
    let c1 = u16::from_le_bytes([bits[2], bits[3]]);
    let (a, b) = (unpack(c0), unpack(c1));
    let mix = |u: u16, v: u16| {
        std::array::from_fn(|i| ((u * u16::from(a[i]) + v * u16::from(b[i])) / (u + v)) as u8)
    };
    let table = if bc1 && c0 <= c1 {
        [a, b, mix(1, 1), [0; 4]]
    } else {
        [a, b, mix(2, 1), mix(1, 2)]
    };
    std::array::from_fn(|i| table[((bits[4 + i / 4] >> (2 * (i % 4))) & 3) as usize])
}

// BC3 的透明度与 BC4、BC5 的单个分量共用 48 位小端索引。
fn channel(bits: &[u8], signed: bool) -> [u8; 16] {
    let bias = if signed { 128 } else { 0 };
    let a = u16::from(bits[0] ^ bias);
    let b = u16::from(bits[1] ^ bias);
    let mut table = [a as u8, b as u8, 0, 0, 0, 0, 0, 255];
    let steps = if a > b { 7 } else { 5 };
    for k in 1..steps {
        table[1 + k as usize] = (((steps - k) * a + k * b) / steps) as u8;
    }
    let mut indices = bits[2..8]
        .iter()
        .rev()
        .fold(0u64, |v, &x| v << 8 | u64::from(x));
    std::array::from_fn(|_| {
        let v = table[(indices & 7) as usize];
        indices >>= 3;
        v
    })
}

impl Block {
    pub fn bytes(self) -> usize {
        match self {
            Self::Bc1 | Self::Bc4(_) => 8,
            _ => 16,
        }
    }
    // 调用方已按块长完整读取，仅读取当前块，不依赖行末填充。
    pub fn decode(self, bits: &[u8]) -> [Pixel; 16] {
        match self {
            Self::Bc1 => colors(bits, true),
            Self::Bc2(premul) | Self::Bc3(premul) => {
                let mut result = colors(&bits[8..], false);
                let alpha = if matches!(self, Self::Bc2(_)) {
                    std::array::from_fn(|i| ((bits[i / 2] >> (4 * (i % 2))) & 15) * 17)
                } else {
                    channel(bits, false)
                };
                for (pixel, a) in result.iter_mut().zip(alpha) {
                    pixel[3] = a;
                    if premul && a != 0 {
                        for c in &mut pixel[..3] {
                            *c = (u16::from(*c) * 255 / u16::from(a)).min(255) as u8;
                        }
                    }
                }
                result
            }
            Self::Bc4(signed) => channel(bits, signed).map(|v| [v, v, v, 255]),
            Self::Bc5 { signed, swap } => {
                let r = channel(bits, signed);
                let g = channel(&bits[8..], signed);
                std::array::from_fn(|i| {
                    if swap {
                        normal(g[i], r[i])
                    } else {
                        normal(r[i], g[i])
                    }
                })
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn transparent_index_and_signed_range() {
        let mut block = [0; 8];
        block[4] = 0b11_10_01_00;
        let colors = Block::Bc1.decode(&block);
        assert_eq!(colors[3], [0; 4]);
        assert_eq!(colors[2], [0, 0, 0, 255]);
        block[..3].copy_from_slice(&[128, 127, 8]);
        let values = Block::Bc4(true).decode(&block);
        assert_eq!(values[0], [0, 0, 0, 255]);
        assert_eq!(values[1], [255; 4]);
    }
}
