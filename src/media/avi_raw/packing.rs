// SPDX-License-Identifier: LGPL-2.1-or-later
//! 单帧无压缩像素打包。参考 FFmpeg 的 yuv4enc、y41penc、v210_template 和 r210enc。
//! 所有行长均取自已校验尺寸，不用文件中的建议缓冲区长度分配内存。
use super::{Format, Result, Size};

#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) enum Kind {
    Plain(&'static str),
    Yuv4,
    Cljr,
    Y41p,
    R210,
    V210(bool),
    Ut(super::utvideo::Decoder),
    Huff(super::huffyuv::Config),
    Fraps(&'static str),
    Lag(&'static str),
    Magic(super::magicyuv::Layout),
}

impl Kind {
    pub fn input(self) -> Result<Format> {
        Format::parse(match self {
            Self::Plain(name) | Self::Fraps(name) | Self::Lag(name) => name,
            Self::Ut(dec) => dec.name,
            Self::Huff(cfg) => cfg.name,
            Self::Magic(cfg) => cfg.name,
            Self::Yuv4 => "yuv420p",
            Self::Cljr => "yuv411p",
            Self::Y41p => "yuv411p",
            Self::R210 => "gbrp10le",
            Self::V210(true) => "yuv422p10le",
            Self::V210(false) => "yuv422p",
        })
    }

    pub fn bitmap(self) -> Result<([u8; 4], u32)> {
        let (tag, depth) = match self {
            Self::Fraps(_) => return Err("尚不支持 Fraps 编码".into()),
            Self::Lag(_) => return Err("尚不支持 Lagarith 编码".into()),
            Self::Ut(codec) => codec.bitmap(),
            Self::Huff(cfg) => cfg.bitmap(),
            Self::Magic(cfg) => cfg.bitmap(),
            Self::Plain("yuv420p") => (*b"I420", 12),
            Self::Plain("yuv422p") => (*b"Y42B", 16),
            Self::Plain("vyu444") => (*b"v308", 24),
            Self::Plain("uyva") => (*b"v408", 32),
            Self::Plain("v30xle") => (*b"v410", 30),
            Self::Plain("bgr24") => ([0; 4], 24),
            Self::Plain("bgr555le") => ([0; 4], 15),
            Self::Plain("monow") => ([0; 4], 1),
            Self::Plain("bgra") => ([0; 4], 32),
            Self::Plain("yuyv422") => (*b"YUY2", 16),
            Self::Plain("uyvy422") => (*b"UYVY", 16),
            Self::Plain("gray") => (*b"Y800", 8),
            Self::Plain(other) => return Err(format!("AVI 不支持的像素格式 {other}").into()),
            Self::Yuv4 => (*b"yuv4", 24),
            Self::Cljr => (*b"CLJR", 24),
            Self::Y41p => (*b"Y41P", 12),
            Self::R210 => (*b"r210", 32),
            Self::V210(_) => (*b"v210", 20),
        };
        Ok((tag, depth))
    }
    pub fn identify(tag: &[u8], depth: u16) -> Option<Self> {
        Some(match tag {
            b"I420" | b"IYUV" => Self::Plain("yuv420p"),
            b"Y42B" => Self::Plain("yuv422p"),
            b"v308" => Self::Plain("vyu444"),
            b"v408" => Self::Plain("uyva"),
            b"v410" => Self::Plain("v30xle"),
            b"YUY2" => Self::Plain("yuyv422"),
            b"UYVY" => Self::Plain("uyvy422"),
            b"Y800" => Self::Plain("gray"),
            b"yuv4" => Self::Yuv4,
            b"CLJR" => Self::Cljr,
            b"Y41P" => Self::Y41p,
            b"r210" => Self::R210,
            b"v210" => Self::V210(true),
            [0, 0, 0, 0] => Self::Plain(match depth {
                24 => "bgr24",
                15 | 16 => "bgr555le",
                1 => "monow",
                32 => "bgra",
                _ => return None,
            }),
            _ => return None,
        })
    }

    pub fn length(self, size: Size) -> Result<usize> {
        let (w, h) = size;
        let raw = self.input()?.bytes(size)?;
        Ok(match self {
            Self::Plain("bgr24" | "bgr555le" | "monow") => (raw / h).next_multiple_of(4) * h,
            Self::Cljr => 4 * w.div_ceil(4) * h,
            Self::Yuv4 => w.div_ceil(2) * h.div_ceil(2) * 6,
            Self::Y41p if !w.is_multiple_of(8) => return Err("Y41P 宽度必须是 8 的倍数".into()),
            Self::V210(_) if !w.is_multiple_of(2) => return Err("v210 需要偶数宽度".into()),
            Self::V210(_) => w.div_ceil(48) * 128 * h,
            Self::R210 => w.div_ceil(64) * 256 * h,
            _ => raw,
        })
    }

    // 编码与解码使用完全相同的采样位置，色度偏置只对 YUV4 生效。
    fn positions(self, (w, h): Size, mut put: impl FnMut(usize, usize, u8)) {
        let n = w * h;
        if self == Self::Yuv4 {
            let cw = w.div_ceil(2);
            let c = cw * h.div_ceil(2);
            for y in (0..h).step_by(2) {
                for x in (0..w).step_by(2) {
                    let index = y / 2 * cw + x / 2;
                    let p = index * 6;
                    put(p, n + index, 128);
                    put(p + 1, n + c + index, 128);
                    for dy in 0..2 {
                        for dx in 0..2 {
                            if x + dx < w {
                                put(p + 2 + 2 * dy + dx, (y + dy).min(h - 1) * w + x + dx, 0);
                            }
                        }
                    }
                }
            }
        } else {
            for y in 0..h {
                for x in (0..w).step_by(8) {
                    let p = ((h - 1 - y) * w + x) * 3 / 2;
                    let l = y * w + x;
                    let u = n + l / 4;
                    let v = u + n / 4;
                    let seq = [
                        u,
                        l,
                        v,
                        l + 1,
                        u + 1,
                        l + 2,
                        v + 1,
                        l + 3,
                        l + 4,
                        l + 5,
                        l + 6,
                        l + 7,
                    ];
                    for (i, s) in seq.into_iter().enumerate() {
                        put(p + i, s, 0)
                    }
                }
            }
        }
    }

    // v210 每三个分量组成一个小端字，末尾不足一组的槽位置零。
    fn words(self, (w, h): Size, mut put: impl FnMut(usize, usize, u32)) {
        let n = w * h;
        let r = self == Self::R210;
        let stride = if r {
            w.div_ceil(64) * 256
        } else {
            w.div_ceil(48) * 128
        };
        for row in 0..h {
            let start = row * stride;
            if r {
                for col in 0..w {
                    let i = row * w + col;
                    let p = start + col * 4;
                    put(p, i + n, 0);
                    put(p, i, 10);
                    put(p, i + 2 * n, 20);
                }
            } else {
                for col in 0..w {
                    let i = row * w + col;
                    let u = n + n / 2 * (col % 2) + i / 2;
                    for (j, s) in [(col * 2, u), (col * 2 + 1, i)] {
                        put(start + (j / 3) * 4, s, 10 * (j % 3) as u32);
                    }
                }
            }
        }
    }

    pub fn pack(self, size: Size, raw: Vec<u8>) -> Result<Vec<u8>> {
        let len = self.length(size)?;
        if raw.len() != self.input()?.bytes(size)? {
            return Err("无压缩视频帧长度不匹配".into());
        }
        if matches!(self, Self::Plain(_)) {
            if raw.len() == len {
                return Ok(raw);
            }
            // DIB 行尾补零，对齐至 32 位。码流中补齐的字节不能计入解码输出。
            let stride = raw.len() / size.1;
            let mut padded = vec![0; len];
            for (src, dst) in raw
                .chunks_exact(stride)
                .zip(padded.chunks_exact_mut(len / size.1))
            {
                dst[..stride].copy_from_slice(src);
            }
            return Ok(padded);
        }
        let mut dst = vec![0u8; len];
        if matches!(self, Self::Yuv4 | Self::Y41p) {
            self.positions(size, |p, s, b| dst[p] = raw[s] ^ b);
        } else {
            self.words(size, |p, s, shift| {
                let val = if self == Self::V210(false) {
                    u32::from(raw[s].clamp(1, 254)) << 2
                } else {
                    let word = u16::from_le_bytes([raw[s * 2], raw[s * 2 + 1]]);
                    u32::from(if self == Self::R210 {
                        word & 1023
                    } else {
                        word.clamp(4, 1019)
                    })
                } << shift;
                let bytes = if self == Self::R210 {
                    val.to_be_bytes()
                } else {
                    val.to_le_bytes()
                };
                for (x, y) in dst[p..p + 4].iter_mut().zip(bytes) {
                    *x |= y
                }
            })
        }
        Ok(dst)
    }
    pub fn unpack(self, size: Size, src: Vec<u8>) -> Result<Vec<u8>> {
        if let Self::Fraps(name) = self {
            return super::fraps::decode(name, size, &src);
        }
        if let Self::Lag(name) = self {
            return super::lagarith::decode(name, size, &src);
        }
        if let Self::Magic(cfg) = self {
            return cfg.decode(size, &src);
        }
        if self == Self::Cljr {
            return super::cljr::decode(size, &src);
        }
        if let Self::Ut(dec) = self {
            return dec.decode(size, &src);
        }
        if src.len() != self.length(size)? {
            return Err("AVI 图像长度与头部不符".into());
        }
        if matches!(self, Self::Plain(_)) {
            let len = self.input()?.bytes(size)?;
            if len == src.len() {
                return Ok(src);
            }
            let mut tight = Vec::with_capacity(len);
            for line in src.chunks_exact(src.len() / size.1) {
                tight.extend_from_slice(&line[..len / size.1])
            }
            return Ok(tight);
        }
        let mut dst = vec![0u8; self.input()?.bytes(size)?];
        if matches!(self, Self::Yuv4 | Self::Y41p) {
            self.positions(size, |p, s, b| dst[s] = src[p] ^ b);
        } else {
            self.words(size, |p, s, shift| {
                let arr = [src[p], src[p + 1], src[p + 2], src[p + 3]];
                let word = if self == Self::R210 {
                    u32::from_be_bytes(arr)
                } else {
                    u32::from_le_bytes(arr)
                };
                let v = ((word >> shift) & 1023) as u16;
                if self == Self::V210(false) {
                    dst[s] = (v >> 2) as u8;
                } else {
                    dst[s * 2..s * 2 + 2].copy_from_slice(&v.to_le_bytes())
                }
            })
        }
        Ok(dst)
    }
}
