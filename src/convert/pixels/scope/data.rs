// SPDX-License-Identifier: LGPL-2.1-or-later
//! datascope 将输入样本值排成表格。绘字时按色度的采样面积平均掩码，
//! 保留 drawutils 中 8 位和高位深的两种定点舍入规则。
use super::*;

pub(super) struct Data {
    xy: Size,
    mode: usize,
    axis: bool,
    opacity: u8,
    decimal: bool,
    components: u8,
}
type Color = [u16; 4];

fn sample(img: &Image, x: usize, y: usize) -> Color {
    let mut values = [0; 4];
    for (i, c) in values.iter_mut().take(img.fmt.0.count as usize).enumerate() {
        let (sx, sy) = if i == 1 || i == 2 {
            (img.fmt.0.sx, img.fmt.0.sy)
        } else {
            (0, 0)
        };
        *c = img.planes[i][(y >> sy) * img.fmt.dims(img.size, i).0 + (x >> sx)];
    }
    values
}
fn fill(img: &mut Image, (x, y): Size, (w, h): Size, color: Color) {
    for (i, c) in color.into_iter().take(img.fmt.0.count as usize).enumerate() {
        let (sx, sy) = if i == 1 || i == 2 {
            (img.fmt.0.sx, img.fmt.0.sy)
        } else {
            (0, 0)
        };
        let stride = img.fmt.dims(img.size, i).0;
        let left = x >> sx;
        let right = left + (w >> sx);
        for line in img.planes[i]
            .chunks_exact_mut(stride)
            .skip(y >> sy)
            .take(h >> sy)
        {
            line[left..right].fill(c);
        }
    }
}
fn text(img: &mut Image, (mut x, mut y): Size, value: &str, color: Color, vertical: bool) {
    let font = crate::legacy::fonts::cga_font();
    for code in value.bytes() {
        let bits = &font[8 * code as usize..][..8];
        for (i, &c) in color.iter().take(3).enumerate() {
            let (sx, sy) = if i == 1 || i == 2 {
                (img.fmt.0.sx, img.fmt.0.sy)
            } else {
                (0, 0)
            };
            let stride = img.fmt.dims(img.size, i).0;
            let (dx, dy) = (1 << sx, 1 << sy);
            let mask = |a, b| -> u64 {
                let mut count = 0;
                for row in bits.iter().skip(b).take(dy) {
                    for col in a..a + dx {
                        count += u64::from(row & (128u8 >> col) != 0u8);
                    }
                }
                (count * 255) >> (sx + sy)
            };
            for v in (0..8).step_by(dy) {
                for u in (0..8).step_by(dx) {
                    let (peak, scale, shift) = if img.fmt.depth() == 8 {
                        (0x1010101, 0x10203, 24)
                    } else {
                        (0x10001, 256, 16)
                    };
                    let weight = mask(u, v) * scale;
                    let j = ((y + v) >> sy) * stride + ((x + u) >> sx);
                    let dst = &mut img.planes[i][j];
                    *dst = (((peak - weight) * u64::from(*dst) + weight * u64::from(c)) >> shift)
                        as u16;
                }
            }
        }
        if vertical {
            y += 8
        } else {
            x += 8
        };
    }
}
impl Data {
    pub fn parse(opts: &str, fmt: Format) -> Result<(Self, Size)> {
        let mut s = Self {
            xy: (0, 0),
            mode: 0,
            axis: false,
            opacity: 191,
            decimal: false,
            components: 15,
        };
        let mut size = (1280, 720);
        for (k, v) in fields(
            opts,
            &[
                "size",
                "x",
                "y",
                "mode",
                "axis",
                "opacity",
                "format",
                "components",
            ],
        ) {
            match k {
                "size" | "s" => {
                    let (w, h) = crate::avformat::video_size(v).ok_or("无效的数据表尺寸")?;
                    size = (w.try_into()?, h.try_into()?);
                }
                "x" => s.xy.0 = v.parse::<u32>()? as usize,
                "y" => s.xy.1 = v.parse::<u32>()? as usize,
                "mode" => s.mode = choice(v, &["mono", "color", "color2"])?,
                "axis" => s.axis = boolean(v)?,
                "opacity" => s.opacity = (fraction(v)? * 255.) as u8,
                "format" => s.decimal = choice(v, &["hex", "dec"])? == 1,
                "components" => s.components = v.parse()?,
                _ => return Err("不支持的数据表选项".into()),
            }
        }
        if !(1..=15).contains(&s.components) || fmt.0.sx > 1 || fmt.0.sy > 1 {
            return Err("无效的数据表分量或采样格式".into());
        }
        s.components &= (1 << fmt.0.count) - 1;
        if s.components == 0 {
            return Err("未选中数据表分量".into());
        }
        Ok((s, size))
    }
    pub fn draw(&self, input: Image, size: Size) -> Result<Image> {
        let fmt = input.fmt;
        let mut out = Image::canvas(fmt, size, [0, 0, 0, self.opacity])?;
        let palette = |c| -> Result<Color> { Ok(sample(&Image::canvas(fmt, (2, 2), c)?, 0, 0)) };
        let white = palette([255; 4])?;
        let max = ((1u32 << fmt.depth()) - 1) as u16;
        let mid = if fmt.depth() == 8 { 127 } else { max / 2 + 1 };
        let components = self.components.count_ones() as usize;
        let chars = if fmt.depth() == 8 { 2 } else { 4 } + usize::from(self.decimal);
        let (cw, ch) = (10 * chars, 12 * components);
        let (w, h) = size;
        let (x, y) = self.xy;
        let (mut left, mut top) = (0, 0);
        if self.axis {
            let gray = palette([77, 77, 77, 255])?;
            let yellow = palette([255, 255, 0, 255])?;
            left = (y + h / ch).to_string().len() * 10;
            top = (x + w / cw).to_string().len() * 10;
            if left > w || top > h {
                return Ok(out);
            }
            for j in 0..(h - top) / ch {
                let oy = top + j * ch + (components + 1) * components;
                fill(&mut out, (0, oy - 2), (left, 10), gray);
                text(&mut out, (2, oy), &(y + j).to_string(), yellow, false);
            }
            for i in 0..(w - left) / cw {
                let ox = left + i * cw + 2 * chars;
                fill(&mut out, (ox - 2, 0), (10, top), gray);
                text(&mut out, (ox, 2), &(x + i).to_string(), yellow, true);
            }
        }
        for j in 0..((h - top) / ch).min(input.size.1.saturating_sub(y)) {
            for i in 0..((w - left) / cw).min(input.size.0.saturating_sub(x)) {
                let (ox, oy) = (left + i * cw, top + j * ch);
                let color = sample(&input, x + i, y + j);
                let fg = match self.mode {
                    0 => white,
                    1 => color,
                    _ => {
                        fill(&mut out, (ox, oy), (cw, ch), color);
                        color.map(|v| if v > mid { 0 } else { max })
                    }
                };
                let mut row = oy + 2;
                for p in 0..4 {
                    if self.components & (1 << p) == 0 {
                        continue;
                    }
                    let value = if fmt.rgb() {
                        color[[1, 2, 0, 3][p]]
                    } else {
                        color[p]
                    };
                    let number = if self.decimal {
                        format!("{value:0chars$}")
                    } else {
                        format!("{value:0chars$X}")
                    };
                    text(&mut out, (ox + 2, row), &number, fg, false);
                    row += 10;
                }
            }
        }
        Ok(out)
    }
}
