// SPDX-License-Identifier: LGPL-2.1-or-later
//! Ut Video 原始 UL 系列八位无损解码，参考 libavcodec/utvideodec.c。
//! 叶子以负数存储，空分支为 0。深度、符号数和位流范围均在读取前检查。
use super::{Format, Result, Size, le};

#[derive(Debug, Clone, Copy, PartialEq)]
pub(super) struct Decoder {
    pub(super) name: &'static str,
    pub(super) slices: usize,
    pub(super) interlaced: bool,
}

struct Huffman {
    nodes: Vec<[i16; 2]>,
    single: Option<u8>,
}

impl Huffman {
    fn new(table: &[u8]) -> Result<Self> {
        let mut symbols = Vec::new();
        for (i, &bits) in table.iter().enumerate() {
            match bits {
                0 => {
                    return Ok(Self {
                        nodes: Vec::new(),
                        single: Some(i as u8),
                    });
                }
                1..=32 => symbols.push((bits, i as u8)),
                255 => {}
                _ => return Err("Ut Video 的 Huffman 码长无效".into()),
            }
        }
        if symbols.is_empty() {
            return Err("Ut Video 缺少有效符号".into());
        }
        // 与通常的规范 Huffman 次序相反，长码在左，等长时符号值从大到小排列。
        symbols.sort_unstable_by(|a, b| b.cmp(a));
        let mut nodes = vec![[0; 2]];
        let mut code = 0u64;
        for (bits, symbol) in symbols {
            let step = 1u64 << (32 - bits);
            if code >= (1u64 << 32) || !code.is_multiple_of(step) {
                return Err("Ut Video 码表重叠".into());
            }
            let mut node = 0;
            for i in 0..bits {
                let bit = ((code >> (31 - i)) & 1) as usize;
                if i + 1 == bits {
                    nodes[node][bit] = -1 - i16::from(symbol);
                } else {
                    if nodes[node][bit] == 0 {
                        nodes[node][bit] = nodes.len() as i16;
                        nodes.push([0; 2]);
                    }
                    node = usize::try_from(nodes[node][bit])?;
                }
            }
            code += step;
        }
        Ok(Self {
            nodes,
            single: None,
        })
    }

    fn fill(&self, src: &[u8], pixels: &mut [u8]) -> Result<()> {
        if let Some(v) = self.single {
            pixels.fill(v);
            return Ok(());
        }
        if !src.len().is_multiple_of(4) {
            return Err("Ut Video 分片未按 32 位对齐".into());
        }
        let mut input = src.as_chunks::<4>().0.iter();
        let mut bits = 0;
        let mut word = 0u32;
        for v in pixels {
            let mut node = 0;
            loop {
                if bits == 0 {
                    word = le(input.next().ok_or("Ut Video 位流过短")?);
                    bits = 32;
                }
                let next = self.nodes[node][(word >> 31) as usize];
                word <<= 1;
                bits -= 1;
                if next < 0 {
                    *v = (-1 - next) as u8;
                    break;
                }
                if next == 0 {
                    return Err("Ut Video 位流包含无效前缀".into());
                }
                node = next as usize;
            }
        }
        Ok(())
    }
}

// 隔行模式把相邻两行视作一条扫描线。左预测和中值预测均延续上行的最后一个像素。
fn restore(buf: &mut [u8], stride: usize, predictor: u32) {
    if predictor == 0 || buf.is_empty() {
        return;
    }
    let mut last = 128u8;
    for i in 0..buf.len() {
        let p = if i < stride || predictor == 1 {
            last
        } else if i == stride || (predictor == 2 && i % stride == 0) {
            buf[i - stride]
        } else {
            let up = buf[i - stride];
            let d = last.wrapping_add(up).wrapping_sub(buf[i - stride - 1]);
            if predictor == 2 {
                d
            } else {
                d.clamp(last.min(up), last.max(up))
            }
        };
        last = buf[i].wrapping_add(p);
        buf[i] = last;
    }
}

impl Decoder {
    pub(super) fn parse(tag: &[u8], extra: &[u8]) -> Result<Option<Self>> {
        let name = match tag {
            b"ULRG" => "gbrp",
            b"ULRA" => "gbrap",
            b"ULY0" | b"ULH0" => "yuv420p",
            b"ULY2" | b"ULH2" => "yuv422p",
            b"ULY4" | b"ULH4" => "yuv444p",
            _ => return Ok(None),
        };
        if extra.len() < 16 || le(&extra[8..]) != 4 {
            return Err("Ut Video 扩展头无效".into());
        }
        let flags = le(&extra[12..]);
        Ok(Some(Self {
            name,
            slices: (flags >> 24) as usize + 1,
            interlaced: flags & 0x800 != 0,
        }))
    }

    pub(super) fn decode(self, (w, h): Size, input: &[u8]) -> Result<Vec<u8>> {
        let fmt = Format::parse(self.name)?;
        let (widths, sizes) = fmt.layout((w, h))?;
        let (mut src, info) = input
            .split_at_checked(input.len().checked_sub(4).ok_or("Ut Video 帧过短")?)
            .ok_or("Ut Video 信息缺失")?;
        let pred = le(info) >> 8 & 3;
        let mut out = vec![0; fmt.bytes((w, h))?];
        let mut pos = 0;
        let inter = 1 + usize::from(self.interlaced);
        for (i, (width, area)) in widths.into_iter().zip(sizes).enumerate() {
            if width == 0 {
                continue;
            }
            let height = area / width;
            let align = inter
                * if i == 0 && self.name == "yuv420p" {
                    2
                } else {
                    1
                };
            if !height.is_multiple_of(align) {
                return Err("Ut Video 分片与图像高度不匹配".into());
            }
            let (table, rest) = src
                .split_at_checked(256)
                .ok_or("Ut Video 缺少 Huffman 表")?;
            let (index, data) = rest
                .split_at_checked(4 * self.slices)
                .ok_or("Ut Video 分片表截断")?;
            let huff = Huffman::new(table)?;
            let mut offset = 0;
            let mut row = 0;
            for (n, entry) in index.as_chunks::<4>().0.iter().enumerate() {
                let end = le(entry) as usize;
                let slice = data.get(offset..end).ok_or("Ut Video 分片长度越界")?;
                let y = height * (n + 1) / self.slices / align * align;
                let pixels = &mut out[pos + row * width..pos + y * width];
                huff.fill(slice, pixels)?;
                restore(pixels, width * inter, pred);
                offset = end;
                row = y;
            }
            src = &data[offset..];
            pos += area;
        }
        if !src.is_empty() {
            return Err("Ut Video 分片表未覆盖整个包".into());
        }
        if self.name.starts_with("gbr") {
            // 平面顺序是 G、B-G、R-G、可选 A，恢复颜色差时保留模 256 运算。
            let (g, rest) = out.split_at_mut(w * h);
            for plane in rest[..2 * w * h].chunks_exact_mut(w * h) {
                for (v, &green) in plane.iter_mut().zip(g.iter()) {
                    *v = v.wrapping_add(green).wrapping_sub(128);
                }
            }
        }
        Ok(out)
    }
}
