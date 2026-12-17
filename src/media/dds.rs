// SPDX-License-Identifier: LGPL-2.1-or-later
//! DirectDraw Surface 单图解码。参考 FFmpeg 的 dds.c，原作者 Vittorio Giovara。
//! 只解码首个纹理层，按一排 4×4 块读取，忽略后续 mipmap 和数组层。
mod blocks;

use super::*;
use crate::convert::pixels::Format;
use blocks::Block;

#[derive(Clone, Copy)]
enum Layout {
    Raw(&'static str),
    Palette(usize),
    Blocks(Block),
}

struct Header {
    width: usize,
    height: usize,
    layout: Layout,
    tag: [u8; 4],
    fourcc: [u8; 4],
    swizzle: [u8; 4],
    normal: bool,
    swap_alpha: bool,
}

impl Header {
    fn read(src: &mut impl Read) -> Result<Self> {
        let mut data = [0; 128];
        src.read_exact(&mut data)?;
        let word = |n: usize| [data[n], data[n + 1], data[n + 2], data[n + 3]];
        let num = |n| u32::from_le_bytes(word(n));
        if word(0) != *b"DDS " || num(4) != 124 || num(76) != 32 {
            return Err("无效的 DDS 头部".into());
        }
        let (width, height) = (num(16), num(12));
        crate::video::check_size((width, height))?;
        let (flags, bpp) = (num(80), num(88));
        let fourcc = word(84);
        let mut swap_alpha = false;
        use Block::*;
        use Layout::*;
        let layout = if flags & 4 != 0 {
            match &fourcc {
                b"DXT1" => Blocks(Bc1),
                b"DXT2" | b"DXT3" => Blocks(Bc2(fourcc[3] == b'2')),
                b"DXT4" | b"DXT5" | b"RXGB" => Blocks(Bc3(fourcc[3] == b'4')),
                b"ATI1" | b"BC4U" | b"BC4S" => Blocks(Bc4(fourcc[3] == b'S')),
                b"ATI2" | b"BC5U" | b"BC5S" => Blocks(Bc5 {
                    signed: fourcc[3] == b'S',
                    swap: fourcc == *b"ATI2",
                }),
                b"UYVY" => Raw("uyvy422"),
                b"YUY2" => Raw("yuyv422"),
                b"P8  " => Palette(256),
                b"G1  " => Raw("monob"),
                b"DX10" => {
                    let mut extra = [0; 20];
                    src.read_exact(&mut extra)?;
                    let dxgi = u32::from_le_bytes([extra[0], extra[1], extra[2], extra[3]]);
                    match dxgi {
                        9..=14 => Raw("bgra64le"),
                        27..=32 => Raw("bgra"),
                        70..=72 => Blocks(Bc1),
                        73..=75 => Blocks(Bc2(false)),
                        76..=78 => Blocks(Bc3(false)),
                        79..=81 => Blocks(Bc4(dxgi == 81)),
                        82..=84 => Blocks(Bc5 {
                            signed: dxgi == 84,
                            swap: false,
                        }),
                        85 => Raw("rgb565le"),
                        87 | 88 | 90..=93 => Raw("rgba"),
                        _ => return Err("不支持的 DDS DXGI 格式".into()),
                    }
                }
                _ => return Err("不支持的 DDS 压缩格式".into()),
            }
        } else if flags & 32 != 0 {
            if bpp != 8 {
                return Err("无效的 DDS 调色板位深".into());
            }
            Palette(256)
        } else {
            match (bpp, num(92), num(96), num(100), num(104)) {
                (4, 0, 0, 0, 0) => Palette(16),
                (8, 255, 0, 0, 0) | (8, 0, 0, 0, 255) => Raw("gray"),
                (16, 255, 0, 0, 0xff00) => Raw("ya8"),
                (16, 0xff00, 0, 0, 255) => {
                    swap_alpha = true;
                    Raw("ya8")
                }
                (16, 65535, 0, 0, 0) => Raw("gray16le"),
                (16, 0x7c00, 0x3e0, 31, 0 | 0x8000) => Raw("rgb555le"),
                (16, 0xf800, 0x7e0, 31, 0) => Raw("rgb565le"),
                (24, 0xff0000, 0xff00, 255, 0) => Raw("bgr24"),
                (32, 0xff0000, 0xff00, 255, 0) => Raw("bgr0"),
                (32, 255, 0xff00, 0xff0000, 0) => Raw("rgb0"),
                (32, 0xff0000, 0xff00, 255, 0xff000000) => Raw("bgra"),
                (32, 255, 0xff00, 0xff0000, 0xff000000) => Raw("rgba"),
                _ => return Err("不支持的 DDS 分量掩码".into()),
            }
        };
        Ok(Self {
            width: width as usize,
            height: height as usize,
            layout,
            tag: word(44),
            fourcc,
            swizzle: word(88),
            normal: flags >> 31 != 0 && fourcc != *b"RXGB",
            swap_alpha,
        })
    }

    fn adjust(&self, p: [u8; 4]) -> [u8; 4] {
        let [r, g, b, a] = p;
        match &self.swizzle {
            b"A2XY" => [g, r, b, a],
            b"xGBR" => [b, g, a, r],
            b"xRBG" => [g, a, b, r],
            b"RBxG" => [r, a, g, b],
            b"RGxB" => [r, g, a, b],
            b"RxBG" => [r, a, b, g],
            b"xGxR" => [a, g, b, r],
            b"A2D5" => blocks::normal(a, g),
            _ if self.tag == *b"AEXP" => {
                let mul = |v| (u16::from(v) * u16::from(a) / 255) as u8;
                [mul(r), mul(g), mul(b), 255]
            }
            _ if self.normal => {
                let x = if matches!(self.layout,Layout::Blocks(k) if k.bytes()==8) {
                    r
                } else {
                    a
                };
                blocks::normal(x, g)
            }
            _ if self.fourcc == *b"RXGB" => [a, g, b, r],
            _ if self.fourcc == *b"DXT5" && matches!(&self.tag, b"YCG1" | b"YCG2") => {
                blocks::ycocg(p, self.tag[3] == b'2')
            }
            _ if self.tag == *b"YCG1" && matches!(self.layout, Layout::Raw(_)) => {
                blocks::ycocg([b, g, r, a], false)
            }
            _ => p,
        }
    }

    fn decode(&self, src: &mut impl Read, job: &Job) -> Result<(&'static str, Vec<u8>)> {
        let (w, h) = (self.width, self.height);
        let fmt = match self.layout {
            Layout::Raw(name) => name,
            Layout::Palette(_)
                if job
                    .output_pixel_format
                    .as_deref()
                    .is_none_or(|v| v == "pal8") =>
            {
                "pal8"
            }
            _ => "rgba",
        };
        let length = match self.layout {
            Layout::Raw("monob") => w.div_ceil(8) * h,
            Layout::Raw("uyvy422" | "yuyv422") => w.div_ceil(2) * 4 * h,
            Layout::Palette(_) if fmt == "pal8" => w * h + 1024,
            Layout::Raw("ya8") => w * h * 2,
            _ => Format::parse(fmt)?.bytes((w, h))?,
        };
        job.access.allocation(length)?;
        let mut data = Vec::new();
        data.try_reserve_exact(length)?;
        data.resize(length, 0);
        match self.layout {
            Layout::Raw(_) => {
                src.read_exact(&mut data)?;
                if self.swap_alpha {
                    for px in data.as_chunks_mut::<2>().0 {
                        px.swap(0, 1);
                    }
                }
                if matches!(fmt, "rgba" | "bgra" | "bgr0" | "rgb0") {
                    for px in data.as_chunks_mut::<4>().0 {
                        *px = self.adjust(*px);
                    }
                }
            }
            Layout::Blocks(block) => {
                let mut buf = [0; 16];
                for y in (0..h).step_by(4) {
                    for x in (0..w).step_by(4) {
                        src.read_exact(&mut buf[..block.bytes()])?;
                        let pixels = block.decode(&buf);
                        // 编码尺寸按 4 对齐，右边和下边不完整的块只写可见像素。
                        for dy in 0..4.min(h - y) {
                            let start = ((y + dy) * w + x) * 4;
                            for dx in 0..4.min(w - x) {
                                let dst = start + dx * 4;
                                data[dst..dst + 4]
                                    .copy_from_slice(&self.adjust(pixels[dy * 4 + dx]));
                            }
                        }
                    }
                }
            }
            Layout::Palette(n) => {
                let mut colors = [0; 1024];
                src.read_exact(&mut colors[..n * 4])?;
                let mut row = vec![0; if n == 16 { w.div_ceil(2) } else { w }];
                let step = if fmt == "pal8" { 1 } else { 4 };
                if step == 1 {
                    for px in colors.as_chunks_mut::<4>().0 {
                        px.swap(0, 2);
                    }
                    data[w * h..].copy_from_slice(&colors);
                }
                for dst in data[..w * h * step].chunks_exact_mut(w * step) {
                    src.read_exact(&mut row)?;
                    for (x, p) in dst.chunks_exact_mut(step).enumerate() {
                        let i = if n == 16 {
                            (row[x / 2] >> (4 * (x % 2))) & 15
                        } else {
                            row[x]
                        } as usize;
                        if step == 1 {
                            p[0] = i as u8;
                        } else {
                            p.copy_from_slice(&colors[4 * i..4 * i + 4]);
                        }
                    }
                }
            }
        }
        Ok((fmt, data))
    }
}

pub(super) fn open(job: &mut Job, fmt: &str) -> Result<(Box<dyn Demuxer>, bool)> {
    let mut src = BufReader::new(crate::source::open(&job.input)?);
    let head = Header::read(&mut src)?;
    let (w, h) = (head.width, head.height);
    job.access.dimensions(w as u32, h as u32)?;
    let (name, data) = head.decode(&mut src, job)?;
    still::output(job, fmt, (w, h), name, data, None)
}
