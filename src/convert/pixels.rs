// SPDX-License-Identifier: LGPL-2.1-or-later
//! 软件像素转换。用分量描述符解释位移、字节序和半平面布局，
//! 每个分量独立计算行宽，避免奇数高、奇数宽时吃掉最后一个色度样本。
pub(crate) mod analysis;
mod borders;
mod combine;
mod effects;
mod geometry;
pub(crate) use combine::Combine;
pub(crate) use geometry::Geometry;
mod charts;
mod views;
pub(crate) use views::Pack;
mod paint;
pub(crate) use paint::Paint;
pub(crate) mod scope;
mod unsharp;
mod window;
pub(crate) use effects::Effect;
pub(crate) use window::Window;
mod geq;
mod kernel;
mod tone;
use super::image::{self, Descriptor, RGB};
use crate::{filtergraph::scale::resample, media::Result};
pub(crate) use borders::FillBorders;
pub(crate) use geq::Geq;
pub(crate) use kernel::Kernel;
use std::ffi::CString;
pub(crate) use tone::Tone;

pub(crate) type Size = (usize, usize);

#[derive(Clone, Copy)]
pub(crate) struct Format(&'static Descriptor);

impl Format {
    pub fn parse(name: &str) -> Result<Self> {
        let s = CString::new(name)?;
        // SAFETY: 字符串在本次查询期间有效且以零结尾。
        let id = unsafe { image::av_get_pix_fmt(s.as_ptr()) };
        let d = image::format_info(id).ok_or("未知像素格式")?;
        let floating = d.flags & 512 != 0;
        let supported = matches!(d.count, 1..=4)
            && d.flags & !(1 | 16 | 32 | 128 | 512) == 0
            && (if floating {
                matches!(d.comp[0].depth, 16 | 32)
            } else {
                matches!(d.comp[0].depth, 8..=16)
            })
            && !d.name().to_bytes().starts_with(b"xyz")
            && d.comp[..d.count as usize].iter().all(|c| {
                c.depth == d.comp[0].depth
                    && c.shift >= 0
                    && c.depth + c.shift <= if floating { 32 } else { 16 }
                    && c.offset >= 0
                    && c.offset + (c.depth + c.shift + 7) / 8 <= c.step
            });
        if !supported && !matches!(id, 9 | 10 | 17 | 19 | 20 | 22 | 36..=43 | 52..=55 | 99 | 100) {
            return Err(format!("未实现的像素布局 {name}").into());
        }
        Ok(Self(d))
    }
    pub fn name(self) -> &'static str {
        self.0.name().to_str().unwrap_or_default()
    }
    pub fn codec_tag(self) -> u32 {
        // SAFETY: 名称来自静态像素描述表，查询期间始终有效。
        let id = unsafe { image::av_get_pix_fmt(self.0.name().as_ptr()) };
        crate::avformat::decoder::avcodec_pix_fmt_to_codec_tag(id)
    }
    pub fn same_float_layout(self, other: Self) -> bool {
        self.float()
            && other.float()
            && self.0.comp[0].depth == other.0.comp[0].depth
            && self.0.count == other.0.count
            && self.0.planes() == other.0.planes()
    }
    pub fn rgb(self) -> bool {
        self.0.flags & RGB != 0
    }
    fn gray(self) -> bool {
        self.0.count <= 2
    }
    fn mono(self) -> bool {
        self.0.flags & 4 != 0
    }
    fn full(self) -> bool {
        self.rgb() || self.gray() || self.name().starts_with("yuvj")
    }
    fn xyz(self) -> bool {
        self.0.flags & 1024 != 0
    }
    fn low_rgb(self) -> bool {
        self.rgb() && self.0.comp[0].depth < 8
    }
    fn float(self) -> bool {
        self.0.flags & 512 != 0
    }
    fn x2(self) -> bool {
        matches!(self.name(), "x2rgb10le" | "x2bgr10le")
    }
    pub(crate) fn depth(self) -> i32 {
        if self.low_rgb() {
            8
        } else if self.float() {
            16
        } else {
            self.0.comp[0].depth
        }
    }
    fn dims(self, (w, h): Size, i: usize) -> Size {
        if i == 1 || i == 2 {
            (w.div_ceil(1 << self.0.sx), h.div_ceil(1 << self.0.sy))
        } else {
            (w, h)
        }
    }
    pub(crate) fn layout(self, (w, h): Size) -> Result<([usize; 4], [usize; 4])> {
        crate::video::check_size((w.try_into()?, h.try_into()?))?;
        let lines = self.0.lines(w as i32, 1).ok_or("无效的像素步长")?;
        let sizes = self
            .0
            .sizes(h as i32, lines.map(|v| v as isize))
            .ok_or("无效的图像尺寸")?;
        Ok((lines.map(|v| v as usize), sizes))
    }
    pub fn bytes(self, size: Size) -> Result<usize> {
        Ok(self.layout(size)?.1.iter().sum())
    }
}

#[derive(Clone)]
pub(crate) struct Image {
    fmt: Format,
    size: Size,
    planes: [Vec<u16>; 4],
}

impl Image {
    /// 原始浮点图像仅经过分量复制或字节序变换时，必须按位保留负零及 NaN 载荷。
    pub fn float_words(fmt: Format, dst: Format, size: Size, raw: &[u8]) -> Result<Vec<u8>> {
        if !fmt.same_float_layout(dst) || fmt.bytes(size)? != raw.len() {
            return Err("浮点像素布局不兼容".into());
        }
        let mut out = vec![0; raw.len()];
        let bytes = (fmt.0.comp[0].depth / 8) as usize;
        let swap = (fmt.0.flags ^ dst.0.flags) & 1 != 0;
        Self::samples(fmt, size, |_, _, p, _, _| {
            out[p..p + bytes].copy_from_slice(&raw[p..p + bytes]);
            if swap {
                out[p..p + bytes].reverse();
            }
        })?;
        Ok(out)
    }
    pub fn remove_grain(mut self, grain: crate::filtergraph::grain::Grain) -> Result<Self> {
        let fmt = self.fmt;
        if fmt.0.comp[0].depth != 8 || fmt.0.planes() != fmt.0.count as usize {
            return Err("removegrain 需要平面 8 位像素".into());
        }
        for (i, c) in fmt.0.comp.iter().take(fmt.0.count as usize).enumerate() {
            let (w, h) = fmt.dims(self.size, i);
            grain.plane(c.plane as usize, &mut self.planes[i], w, h, w)?;
        }
        Ok(self)
    }
    pub fn swap_uv(mut self) -> Result<Self> {
        if self.fmt.rgb() || self.fmt.xyz() || self.fmt.0.planes() < 3 {
            return Err("swapuv 需要平面 YUV 像素格式".into());
        }
        self.planes.swap(1, 2);
        Ok(self)
    }
    pub fn can_generate(fmt: Format) -> bool {
        fmt.0.sx == 0
            && fmt.0.sy == 0
            && !fmt.gray()
            && !fmt.xyz()
            && !fmt.float()
            && fmt.0.flags & 1 == 0
            && !matches!(
                fmt.name(),
                "0bgr" | "0rgb" | "bgr0" | "rgb0" | "rgb4_byte" | "bgr4_byte" | "rgb8" | "bgr8"
            )
    }
    pub fn bars(fmt: Format, size: Size) -> Result<Self> {
        fmt.bytes(size)?;
        let (w, h) = size;
        if !Self::can_generate(fmt) {
            return Err("测试信号源需要全分辨率的三个分量".into());
        }
        let mut planes = std::array::from_fn(|_| Vec::new());
        let level = 1usize << fmt.depth();
        for (i, plane) in planes.iter_mut().enumerate().take(fmt.0.count as usize) {
            plane.reserve(w * h);
            let channel = if i < 3
                && (fmt.low_rgb()
                    || matches!(fmt.name(), "rgb48le" | "bgr48le" | "rgba64le" | "bgra64le"))
            {
                2 - i
            } else {
                i
            };
            for y in 0..h {
                if i == 3 || y * 3 / h == channel {
                    plane.extend((0..w).map(|x| (level * x / w) as u16));
                } else {
                    plane.resize(
                        plane.len() + w,
                        if fmt.rgb() { 0 } else { (level / 2) as u16 },
                    );
                }
            }
        }
        Ok(Self { fmt, size, planes })
    }

    /// 只有布局边界处需要打包。相邻分量可能共用一个字，写入时合并互不重叠的位。
    fn samples(
        fmt: Format,
        size: Size,
        mut visit: impl FnMut(usize, usize, usize, i32, bool),
    ) -> Result<()> {
        let (lines, sizes) = fmt.layout(size)?;
        for (i, c) in fmt.0.comp.iter().enumerate().take(fmt.0.count as usize) {
            let base = sizes[..c.plane as usize].iter().sum::<usize>() + c.offset as usize;
            let (w, h) = fmt.dims(size, i);
            let stride = lines[c.plane as usize];
            let wide = c.depth + c.shift > 8;
            let bytes = (c.depth + c.shift + 7) as usize / 8;
            if (w - 1) * c.step as usize + c.offset as usize + bytes > stride
                || h * stride > sizes[c.plane as usize]
            {
                return Err("像素分量越过平面边界".into());
            }
            for y in 0..h {
                for x in 0..w {
                    visit(
                        i,
                        y * w + x,
                        base + y * stride + x * c.step as usize,
                        c.shift,
                        wide,
                    );
                }
            }
        }
        Ok(())
    }

    pub fn read(fmt: Format, size: Size, data: &[u8]) -> Result<Self> {
        if fmt.bytes(size)? != data.len() {
            return Err("裸图像长度不匹配".into());
        }
        if fmt.mono() {
            let (w, h) = size;
            let mut planes = std::array::from_fn(|_| Vec::new());
            let reverse = u8::from(fmt.name() == "monow");
            for y in 0..h {
                for x in 0..w {
                    let bit = (data[y * w.div_ceil(8) + x / 8] >> (7 - x % 8)) & 1;
                    planes[0].push(u16::from(bit ^ reverse));
                }
            }
            return Ok(Self { fmt, size, planes });
        }
        let mut planes = std::array::from_fn(|i| {
            let (w, h) = fmt.dims(size, i);
            if i < fmt.0.count as usize {
                vec![0; w * h]
            } else {
                Vec::new()
            }
        });
        if fmt.low_rgb() && fmt.0.comp[0].step == 1 {
            for (k, &word) in data.iter().enumerate() {
                for (i, c) in fmt.0.comp[..3].iter().enumerate() {
                    planes[i][k] =
                        (((word >> c.shift) & ((1 << c.depth) - 1)) << (8 - c.depth)) as u16;
                }
            }
            return Ok(Self { fmt, size, planes });
        }
        if fmt.low_rgb() {
            let bits = fmt.0.comp[0].depth;
            let green = fmt.0.comp[1].depth;
            let red = if fmt.name().starts_with("rgb") { 0 } else { 2 };
            // 444、555 和 565 共用一个字，按字读取也能处理大端描述符的负字节偏移。
            for (k, &word) in data.as_chunks::<2>().0.iter().enumerate() {
                let value = if fmt.0.flags & 1 == 0 {
                    u16::from_le_bytes(word)
                } else {
                    u16::from_be_bytes(word)
                };
                planes[red][k] = ((value >> (bits + green)) & ((1 << bits) - 1)) << (8 - bits);
                planes[1][k] = ((value >> bits) & ((1 << green) - 1)) << (8 - green);
                planes[2 - red][k] = (value & ((1 << bits) - 1)) << (8 - bits);
            }
            return Ok(Self { fmt, size, planes });
        }
        let mask = ((1u32 << fmt.depth()) - 1) as u16;
        Self::samples(fmt, size, |i, k, p, s, wide| {
            if fmt.float() && fmt.0.comp[0].depth == 16 {
                let bytes = [data[p], data[p + 1]];
                let f = if fmt.0.flags & 1 != 0 {
                    exr::prelude::f16::from_be_bytes(bytes)
                } else {
                    exr::prelude::f16::from_le_bytes(bytes)
                };
                planes[i][k] = (f.to_f32() * 65535.0).round_ties_even() as u16;
                return;
            }
            if fmt.float() {
                let bytes = [data[p], data[p + 1], data[p + 2], data[p + 3]];
                let f = if fmt.0.flags & 1 != 0 {
                    f32::from_be_bytes(bytes)
                } else {
                    f32::from_le_bytes(bytes)
                };
                planes[i][k] = (f * 65535.0).round_ties_even() as u16;
                return;
            }
            let word = if !wide {
                data[p] as u16
            } else if fmt.0.flags & 1 != 0 {
                u16::from_be_bytes([data[p], data[p + 1]])
            } else {
                u16::from_le_bytes([data[p], data[p + 1]])
            };
            planes[i][k] = (word >> s) & mask;
        })?;
        Ok(Self { fmt, size, planes })
    }

    pub fn pack(&self) -> Result<Vec<u8>> {
        let mut data = vec![0; self.fmt.bytes(self.size)?];
        if self.fmt.mono() {
            let (w, h) = self.size;
            for y in 0..h {
                for x in 0..w {
                    data[y * w.div_ceil(8) + x / 8] |=
                        (self.planes[0][y * w + x] as u8) << (7 - x % 8);
                }
            }
            if self.fmt.name() == "monow" {
                data.iter_mut().for_each(|b| *b = !*b);
            }
            return Ok(data);
        }
        if self.fmt.low_rgb() && self.fmt.0.comp[0].step == 1 {
            for (k, word) in data.iter_mut().enumerate() {
                for (i, c) in self.fmt.0.comp[..3].iter().enumerate() {
                    *word |= (self.planes[i][k] as u8 >> (8 - c.depth)) << c.shift;
                }
            }
            return Ok(data);
        }
        if self.fmt.low_rgb() {
            let bits = self.fmt.0.comp[0].depth;
            let green = self.fmt.0.comp[1].depth;
            let red = if self.fmt.name().starts_with("rgb") {
                0
            } else {
                2
            };
            for (k, word) in data.as_chunks_mut::<2>().0.iter_mut().enumerate() {
                let value = (self.planes[red][k] >> (8 - bits)) << (bits + green)
                    | (self.planes[1][k] >> (8 - green)) << bits
                    | (self.planes[2 - red][k] >> (8 - bits));
                let data = if self.fmt.0.flags & 1 == 0 {
                    value.to_le_bytes()
                } else {
                    value.to_be_bytes()
                };
                *word = data;
            }
            return Ok(data);
        }
        Self::samples(self.fmt, self.size, |i, k, p, s, wide| {
            if self.fmt.float() {
                // 与 output.c 一样先将定点转换结果乘以单精度倒数，再按目标字节序写出。
                let f = f32::from(self.planes[i][k]) * (1.0 / 65535.0);
                if self.fmt.0.comp[0].depth == 16 {
                    let v = exr::prelude::f16::from_f32(f);
                    let bytes = if self.fmt.0.flags & 1 != 0 {
                        v.to_be_bytes()
                    } else {
                        v.to_le_bytes()
                    };
                    data[p..p + 2].copy_from_slice(&bytes);
                    return;
                }
                let bytes = if self.fmt.0.flags & 1 != 0 {
                    f.to_be_bytes()
                } else {
                    f.to_le_bytes()
                };
                data[p..p + 4].copy_from_slice(&bytes);
                return;
            }
            let word = self.planes[i][k] << s;
            if wide {
                let [a, b] = if self.fmt.0.flags & 1 != 0 {
                    word.to_be_bytes()
                } else {
                    word.to_le_bytes()
                };
                data[p] |= a;
                data[p + 1] |= b;
            } else {
                data[p] |= word as u8;
            }
        })?;
        match self.fmt.name() {
            "x2rgb10le" | "x2bgr10le" | "xv30le" => {
                data.iter_mut().skip(3).step_by(4).for_each(|v| *v |= 192)
            }
            "v30xle" => data.iter_mut().step_by(4).for_each(|v| *v |= 3),
            "vuyx" | "rgb0" | "bgr0" => data.iter_mut().skip(3).step_by(4).for_each(|v| *v = 255),
            "0rgb" | "0bgr" => data.iter_mut().step_by(4).for_each(|v| *v = 255),
            "xv36le" | "xv36be" | "xv48le" | "xv48be" => {
                let mask = u16::MAX << self.fmt.0.comp[0].shift;
                let fill = if self.fmt.0.flags & 1 != 0 {
                    mask.to_be_bytes()
                } else {
                    mask.to_le_bytes()
                };
                for pixel in data.as_chunks_mut::<8>().0 {
                    pixel[6..].copy_from_slice(&fill);
                }
            }
            _ => (),
        }
        Ok(data)
    }

    /// 偶数高的 4:2:0 图像在未指定 accurate_rnd 时走共享 2×2 色度样本的路径。
    pub fn scale(self, fmt: Format, size: Size, dither: bool, accurate: bool) -> Result<Self> {
        if accurate
            || self.size != size
            || !size.1.is_multiple_of(2)
            || !matches!(self.fmt.name(), "yuv420p" | "yuva420p")
            || !matches!(
                fmt.name(),
                "rgb24" | "bgr24" | "rgba" | "bgra" | "argb" | "abgr"
            )
        {
            return self.convert(fmt, size, dither);
        }
        fmt.bytes(size)?;
        // 对齐 aarch64/yuv2rgb_neon.S 各乘积先取高位、最后一次带舍入右移的顺序。
        let neon = cfg!(target_arch = "aarch64")
            && crate::number::av_get_cpu_flags() & (1 << 5) != 0
            && size.0.is_multiple_of(16);
        let mut planes = std::array::from_fn(|_| Vec::new());
        for (i, plane) in planes.iter_mut().enumerate().take(fmt.0.count as usize) {
            plane.reserve(size.0 * size.1);
            for y in 0..size.1 {
                for x in 0..size.0 {
                    let k = y * size.0 + x;
                    let uv = (y / 2) * size.0.div_ceil(2) + x / 2;
                    let at = |component: usize, index: usize| {
                        i32::from(self.planes[component][index]) << 9
                    };
                    plane.push(if i == 3 {
                        self.planes[3].get(k).copied().unwrap_or(255)
                    } else if neon {
                        let y = ((i32::from(self.planes[0][k]) - 16) * 9539) >> 12;
                        let u = i32::from(self.planes[1][uv]) - 128;
                        let v = i32::from(self.planes[2][uv]) - 128;
                        let c = match i {
                            0 => (v * 13075) >> 12,
                            1 => ((u * (-3209)) >> 12) + ((v * (-6660)) >> 12),
                            _ => (u * 16525) >> 12,
                        };
                        ((y + c + 1) >> 1).clamp(0, 255) as u16
                    } else {
                        packed_rgb(at(0, k), at(1, uv), at(2, uv), i, false)
                    });
                }
            }
        }
        Ok(Self { fmt, size, planes })
    }

    fn convert(self, fmt: Format, size: Size, dither: bool) -> Result<Self> {
        fmt.bytes(size)?;
        self.convert_plane(fmt, size, dither, None)
    }
    fn convert_plane(
        self,
        fmt: Format,
        size: Size,
        dither: bool,
        rgb_input: Option<i32>,
    ) -> Result<Self> {
        let src = self.fmt;
        if src.name() == fmt.name() && self.size == size {
            return Ok(self);
        }
        if src.0.count == 2 {
            // 两分量灰度的第 2 个分量是透明度，不能当作色度参与矩阵运算。
            let mut gray = self;
            gray.fmt = Format::parse(if src.depth() == 16 {
                "gray16le"
            } else {
                "gray"
            })?;
            gray.planes.swap(1, 3);
            return gray.convert(fmt, size, dither);
        }
        if src.xyz() && fmt.xyz() && size == self.size {
            // 仅交换字节序时保留原始码值，无需往返色彩空间。
            return Ok(Self { fmt, ..self });
        }
        if src.xyz() {
            return self
                .xyz_transform(Format::parse("rgb48le")?)
                .convert(fmt, size, dither);
        }
        if fmt.xyz() {
            return self
                .convert(Format::parse("rgb48le")?, size, dither)
                .map(|i| i.xyz_transform(fmt));
        }
        if src.mono() {
            let mut planes = std::array::from_fn(|_| Vec::new());
            planes[0] = self.planes[0].iter().map(|&v| v * 16383).collect();
            planes[1] = vec![8192; self.size.0 * self.size.1];
            planes[2] = planes[1].clone();
            return Self {
                fmt: Format::parse("yuv444p14le")?,
                size: self.size,
                planes,
            }
            .convert(fmt, size, dither);
        }
        if fmt.mono() {
            // 黑白位流使用 libswscale/output.c 的 220 级有序抖动，首位在字节最高位。
            let yuv = if src.rgb() || src.full() {
                self.convert(Format::parse("yuv444p14le")?, size, false)?
            } else {
                self
            };
            let luminance = resample(
                &yuv.planes[0],
                yuv.size,
                size,
                yuv.fmt.depth(),
                8,
                None,
                None,
            )?;
            let mut planes = std::array::from_fn(|_| Vec::new());
            planes[0] = luminance
                .iter()
                .enumerate()
                .map(|(k, &v)| u16::from(v + D220[k / size.0 % 8][k % size.0 % 8] >= 234))
                .collect();
            return Ok(Self { fmt, size, planes });
        }
        let (from, to) = (src.depth(), fmt.depth());
        let mut planes = std::array::from_fn(|_| Vec::new());
        // 半精度 RGB 转换到单精度时，原版经过定点 YUV 矩阵。
        let direct = (from == to
            && !fmt.low_rgb()
            && !(src.float() && fmt.float() && src.0.comp[0].depth != fmt.0.comp[0].depth))
            || (from >= 10
                && to >= 10
                && (fmt.0.planes() == 1 || src.0.planes() == 1)
                && !(from == 16 && src.0.planes() == 1 && fmt.x2()));
        if src.rgb() != fmt.rgb() || (src.rgb() && (!direct || self.size != size)) {
            let alpha = if matches!(fmt.0.count, 2 | 4) && !self.planes[3].is_empty() {
                let a = &self.planes[3];
                Some(if self.size == size && from == to {
                    if from == 8 && src.rgb() && !fmt.rgb() && src.0.planes() == 1 {
                        a.iter().map(|&v| (v + (v >> 7)).min(255)).collect()
                    } else if from == 8
                        && !src.rgb()
                        && fmt.rgb()
                        && fmt.0.planes() == 1
                        && size.0.is_multiple_of(2)
                        && !size.1.is_multiple_of(2)
                        && size.1 <= 5
                        && (src.0.sx != 0 || src.0.sy != 0)
                    {
                        a.iter().map(|&v| (v * 255 + 128) >> 8).collect()
                    } else {
                        a.clone()
                    }
                } else {
                    resample(a, self.size, size, from, to, None, None)?
                })
            } else {
                None
            };
            let mut out = self.matrix(fmt, size, dither)?;
            if let Some(alpha) = alpha {
                out.planes[fmt.0.count as usize - 1] = alpha;
            }
            return Ok(out);
        }
        for (i, plane) in planes.iter_mut().enumerate().take(fmt.0.count as usize) {
            let (w, h) = fmt.dims(size, i);
            if fmt.0.count == 2 && i == 1 {
                *plane = if self.planes[3].is_empty() {
                    vec![((1u32 << to) - 1) as u16; w * h]
                } else {
                    resample(&self.planes[3], self.size, size, from, to, None, None)?
                };
                continue;
            }
            if fmt.0.count == 2 && to == 16 {
                *plane = crate::filtergraph::scale::ya_luma(
                    &self.planes[0],
                    self.size,
                    size,
                    from,
                    src.full(),
                )?;
                continue;
            }
            if self.planes[i].is_empty() {
                *plane = vec![
                    if i == 3 {
                        ((1u32 << to) - 1) as u16
                    } else {
                        1 << (to - 1)
                    };
                    w * h
                ];
                continue;
            }
            let dims = src.dims(self.size, i);
            let planar = rgb_input.is_none()
                && (src.0.planes() == 3 || src.gray())
                && (fmt.0.planes() == 3 || fmt.gray())
                && src.dims(self.size, 1) == fmt.dims(size, 1);
            let offset = if i == 2 { 3 } else { 0 };
            // 相同半平面布局直接量化，色度重采样时仍须走滤波器。
            let same_interleave = src.0.planes() == 2
                && fmt.0.planes() == 2
                && self.size == size
                && src.dims(self.size, 1) == fmt.dims(size, 1);
            let scaled_dither = (dither || !same_interleave)
                && rgb_input.unwrap_or(from) > 8
                && to == 8
                && !src.rgb()
                && !planar
                && fmt.0.planes() > 1;
            let values = &self.planes[i];
            let range = (src.full() != fmt.full() && i != 3).then_some((fmt.full(), i != 0));
            if self.size == size
                && matches!(src.name(), "nv24" | "nv42")
                && fmt.name() == "yuv420p"
                && i != 0
            {
                // NV24 无缩放路径直接取 2×2 整数均值。奇数高度复制最后一行，
                // 水平只写入完整的两个样本，保留未配对的尾列为零。
                *plane = vec![0; w * h];
                for y in 0..h {
                    let top = y * 2 * size.0;
                    let bottom = (2 * y + 1).min(size.1 - 1) * size.0;
                    for x in 0..size.0 / 2 {
                        plane[y * w + x] = (values[top + 2 * x]
                            + values[top + 2 * x + 1]
                            + values[bottom + 2 * x]
                            + values[bottom + 2 * x + 1])
                            >> 2;
                    }
                }
            } else if self.size == size
                && matches!(
                    src.name(),
                    "p010le" | "p010be" | "p012le" | "p012be" | "p016le" | "p016be"
                )
                && fmt.name() == "nv12"
                && dither
            {
                // libswscale 的同布局拷贝按交错的字宽执行。末尾不足 8 个样本时
                // 原版直接量化尚未移位的字，须保留该可观察行为。
                let width = if i == 0 { w } else { 2 * w };
                *plane = values
                    .iter()
                    .enumerate()
                    .map(|(p, &v)| {
                        let x = if i == 0 { p % w } else { 2 * (p % w) + i - 1 };
                        if x < width / 8 * 8 {
                            return quantize(v, from, 8, false, true, x, p / w);
                        }
                        let n = (u32::from(v) << (16 - from)) + threshold(x, p / w, from - 8);
                        let n = n >> (from - 8);
                        ((n - (n >> 8)) & 255) as u16
                    })
                    .collect();
            } else if range.is_some() || dims != (w, h) || scaled_dither {
                let ordered = scaled_dither || (range.is_some() && rgb_input.unwrap_or(from) > 8);
                *plane = resample(
                    values,
                    dims,
                    (w, h),
                    from,
                    to,
                    ordered.then_some(offset),
                    range,
                )?;
            } else {
                *plane = values
                    .iter()
                    .enumerate()
                    .map(|(p, &v)| {
                        if src.rgb() {
                            if src.low_rgb() && fmt.0.planes() == 1 && to == 8 {
                                v | (v >> src.0.comp[i].depth)
                            } else if from <= to {
                                (v << (to - from))
                                    | if (to == 16 && fmt.0.planes() == 1 && from < 16)
                                        || (src.x2() && to > from)
                                    {
                                        v >> (2 * from - to)
                                    } else {
                                        0
                                    }
                            } else {
                                v >> (from - to)
                            }
                        } else {
                            quantize(
                                v,
                                from,
                                to,
                                src.full() || i == 3,
                                dither && planar,
                                p % w,
                                p / w,
                            )
                        }
                    })
                    .collect();
            }
        }
        // 原版无缩放 P01x 快速路径只交错完整的水平色度对，保留尾部的零填充。
        if self.size == size
            && size.0 % 2 == 1
            && src.0.planes() == 3
            && src.0.sx == 1
            && src.0.sy == 1
            && matches!(fmt.name(), "p010le" | "p016le")
        {
            for p in &mut planes[1..3] {
                for row in p.chunks_exact_mut(size.0.div_ceil(2)) {
                    *row.last_mut().unwrap() = 0;
                }
            }
        }
        Ok(Self { fmt, size, planes })
    }

    /// ST 428-1 使用 12 位非线性码值，先在线性光下变换，再查输出传递函数。
    /// 两个矩阵依据 BT.709 原色与 D65 白点求得，按 48 / 52.37 的白点峰值比
    /// 及其倒数缩放后乘 4096 取整，顺序与 libswscale/utils.c 一致。
    fn xyz_transform(mut self, fmt: Format) -> Self {
        use std::sync::LazyLock;
        struct Tables {
            input: Vec<i32>,
            output: Vec<u16>,
        }
        fn build(from: f64, to: f64) -> Tables {
            Tables {
                input: (0..4096)
                    .map(|i| ((i as f64 / 4095.).powf(from) * 65535.).round_ties_even() as i32)
                    .collect(),
                output: (0..65536)
                    .map(|i| ((i as f64 / 65535.).powf(1. / to) * 4095.).round_ties_even() as u16)
                    .collect(),
            }
        }
        static RGB_TO_XYZ: LazyLock<Tables> = LazyLock::new(|| build(2.2, 2.6));
        static XYZ_TO_RGB: LazyLock<Tables> = LazyLock::new(|| build(2.6, 2.2));
        let (matrix, lut, input_shift, output_shift) = if fmt.xyz() {
            (
                [[1548, 1342, 678], [798, 2685, 271], [73, 447, 3568]],
                &*RGB_TO_XYZ,
                4,
                0,
            )
        } else {
            (
                [[14484, -6870, -2228], [-4331, 8384, 186], [249, -912, 4724]],
                &*XYZ_TO_RGB,
                0,
                4,
            )
        };
        for k in 0..self.size.0 * self.size.1 {
            let [x, y, z] =
                [0, 1, 2].map(|i: usize| lut.input[(self.planes[i][k] >> input_shift) as usize]);
            for (plane, [a, b, c]) in self.planes.iter_mut().zip(matrix) {
                let linear = (a * x + b * y + c * z) >> 12;
                plane[k] = lut.output[linear.clamp(0, 65535) as usize] << output_shift;
            }
        }
        self.fmt = fmt;
        self
    }

    fn matrix(self, fmt: Format, size: Size, dither: bool) -> Result<Self> {
        let tmp = Format::parse("yuv444p16le")?;
        let mut planes = std::array::from_fn(|_| Vec::new());
        if self.fmt.rgb() {
            let from = self.fmt.depth();
            let half = self.size.0.is_multiple_of(2)
                && (fmt.dims(size, 1).0 <= self.size.0 / 2 || (fmt.low_rgb() && from == 8))
                && (from == 8 || self.fmt.0.planes() == 1);
            let tmp = match (half, from == 16) {
                (true, true) => Format::parse("yuv422p16le")?,
                (true, false) => Format::parse("yuv422p14le")?,
                (false, true) => tmp,
                _ => Format::parse("yuv444p14le")?,
            };
            let bits = tmp.depth();
            let shift = from + 15 - bits;
            for (i, plane) in planes.iter_mut().enumerate().take(3) {
                let ([a, b, c], bias) = [
                    ([8414, 16519, 3208], 16),
                    ([-4865, -9528, 14392], 128),
                    ([14392, -12061, -2332], 128),
                ][i];
                let pair = half && i != 0;
                let n = self.size.0 * self.size.1 / if pair { 2 } else { 1 };
                plane.reserve(n);
                let shift = shift + i32::from(pair && from < 16);
                for k in 0..n {
                    let sample = |idx: usize| {
                        let p = &self.planes[idx];
                        if !pair {
                            return p[k] as i64;
                        }
                        let sum = p[2 * k] as i64 + p[2 * k + 1] as i64;
                        if from == 16 { (sum + 1) >> 1 } else { sum }
                    };
                    let sum = a * sample(0) + b * sample(1) + c * sample(2);
                    plane.push(
                        ((bias << (bits - 8)) + ((sum + (1 << (shift - 1))) >> shift))
                            .clamp(0, 65535) as u16,
                    );
                }
            }
            Self {
                fmt: tmp,
                size: self.size,
                planes,
            }
            .convert_plane(fmt, size, dither, Some(from))
        } else {
            let yuv = self;
            let full = yuv.fmt.full();
            let half = fmt.0.planes() == 1
                && size.0.is_multiple_of(2)
                && (fmt.low_rgb() || yuv.fmt.0.sx != 0 || yuv.fmt.0.sy != 0);
            let lookup = half && (fmt.depth() == 8 || fmt.x2());
            let mut values = Vec::with_capacity(3);
            for i in 0..3 {
                if yuv.planes[i].is_empty() {
                    values.push(vec![65536; size.0 * size.1]);
                    continue;
                }
                let target = if i != 0 && half {
                    (size.0 / 2, size.1)
                } else {
                    size
                };
                values.push(crate::filtergraph::scale::matrix_plane(
                    &yuv.planes[i],
                    yuv.fmt.dims(yuv.size, i),
                    target,
                    yuv.fmt.depth(),
                    fmt.depth() == 16,
                    lookup,
                )?);
            }
            for (i, plane) in planes.iter_mut().enumerate().take(fmt.0.count as usize) {
                let (u, v) = if full {
                    [(0, 11485), (-2819, -5850), (14516, 0), (0, 0)]
                } else {
                    [(0, 13075), (-3209, -6660), (16525, 0), (0, 0)]
                }[i];
                let (cy, offset) = if full { (8192, 0) } else { (9539, 8192) };
                let shift = 30 - fmt.depth();
                plane.reserve(size.0 * size.1);
                for k in 0..size.0 * size.1 {
                    let index = if half { k / 2 } else { k };
                    if lookup && i < 3 {
                        if fmt.x2() {
                            plane.push(rgb_table(
                                values[0][k],
                                values[1][index],
                                values[2][index],
                                i,
                                full,
                                10,
                            ));
                        } else if fmt.low_rgb() && fmt.0.comp[0].depth < 5 {
                            let (bias, shift, scale) =
                                low_rgb_dither(fmt, i, k % size.0, k / size.0);
                            let val = packed_rgb(
                                values[0][k] + (bias << 9),
                                values[1][index],
                                values[2][index],
                                i,
                                full,
                            );
                            plane.push(if scale == 1 {
                                val
                            } else {
                                ((val + scale.div_ceil(2)) / scale) << shift
                            });
                        } else if fmt.low_rgb() {
                            // 与 output.c 的 2×2 亮度表偏移一致，绿色通道单独处理 6 位精度。
                            let x = k % size.0 % 2;
                            let y = k / size.0 % 2;
                            let d8 = [[6, 2], [0, 4]];
                            let offset = match i {
                                0 => d8[y][x],
                                1 if fmt.0.comp[1].depth == 6 => [[1, 3], [2, 0]][y][x],
                                1 => d8[y][1 - x],
                                _ => d8[1 - y][x],
                            };
                            let mask = if i == 1 && fmt.0.comp[1].depth == 6 {
                                252
                            } else {
                                248
                            };
                            plane.push(
                                packed_rgb(
                                    values[0][k] + (offset << 9),
                                    values[1][index],
                                    values[2][index],
                                    i,
                                    full,
                                ) & mask,
                            );
                        } else {
                            plane.push(packed_rgb(
                                values[0][k],
                                values[1][index],
                                values[2][index],
                                i,
                                full,
                            ));
                        }
                        continue;
                    }
                    let sum = cy * (values[0][k] as i64 - offset)
                        + u * (values[1][index] as i64 - 65536)
                        + v * (values[2][index] as i64 - 65536);
                    plane.push(if i == 3 {
                        ((1u32 << fmt.depth()) - 1) as u16
                    } else {
                        {
                            // 打包十位 RGB 和八位路径共用固定的亮度舍入常数。
                            let rounded = sum + (1 << (if fmt.x2() { 21 } else { shift - 1 }));
                            let value = if fmt.depth() == 16 {
                                rounded
                            } else {
                                i64::from(rounded as i32)
                            };
                            (value >> shift).clamp(0, (1 << fmt.depth()) - 1) as u16
                        }
                    });
                }
            }
            Ok(Self { fmt, size, planes })
        }
    }
}

/// 子采样转打包 RGB 的原版查表路径。先量化色差索引，再偏移亮度表。
fn packed_rgb(y: i32, u: i32, v: i32, component: usize, full: bool) -> u16 {
    rgb_table(y, u, v, component, full, 8)
}

fn rgb_table(y: i32, u: i32, v: i32, component: usize, full: bool, bits: i32) -> u16 {
    let (cy, origin, bias) = if full {
        (65536i64, 384, 0)
    } else {
        (76309i64, 326, 16)
    };
    let offset = |v: i32, coeff: i64| {
        let c = if full { coeff * 224 / 255 } else { coeff };
        let inc = ((c << 16) + 32768) / cy;
        ((((v as i64 + 256) >> 9).clamp(0, 255) * inc) >> 16) - (inc >> 9)
    };
    let chroma = match component {
        0 => offset(v, 104597),
        1 => offset(u, -25675) + offset(v, -53279),
        _ => offset(u, 132201),
    };
    let idx = ((y as i64 + 256) >> 9) + chroma + origin;
    (((idx * cy + 32768 - ((384 + bias) << 16)) >> (24 - bits)).clamp(0, (1 << bits) - 1)) as u16
}

// libswscale/output.c 的有序抖动表和 yuv2rgb.c 量化表偏移。
const D220: [[u16; 8]; 8] = [
    [117, 62, 158, 103, 113, 58, 155, 100],
    [34, 199, 21, 186, 31, 196, 17, 182],
    [144, 89, 131, 76, 141, 86, 127, 72],
    [0, 165, 41, 206, 10, 175, 52, 217],
    [110, 55, 151, 96, 120, 65, 162, 107],
    [28, 193, 14, 179, 38, 203, 24, 189],
    [138, 83, 124, 69, 148, 93, 134, 79],
    [7, 172, 48, 213, 3, 168, 45, 210],
];
const D32: [[i32; 8]; 8] = [
    [17, 9, 23, 15, 16, 8, 22, 14],
    [5, 29, 3, 27, 4, 28, 2, 26],
    [21, 13, 19, 11, 20, 12, 18, 10],
    [0, 24, 6, 30, 1, 25, 7, 31],
    [16, 8, 22, 14, 17, 9, 23, 15],
    [4, 28, 2, 26, 5, 29, 3, 27],
    [20, 12, 18, 10, 21, 13, 19, 11],
    [1, 25, 7, 31, 0, 24, 6, 30],
];
const D73: [[i32; 8]; 8] = [
    [0, 55, 14, 68, 3, 58, 17, 72],
    [37, 18, 50, 32, 40, 22, 54, 35],
    [9, 64, 5, 59, 13, 67, 8, 63],
    [46, 27, 41, 23, 49, 31, 44, 26],
    [2, 57, 16, 71, 1, 56, 15, 70],
    [39, 21, 52, 34, 38, 19, 51, 33],
    [11, 66, 7, 62, 10, 65, 6, 60],
    [48, 30, 43, 25, 47, 29, 42, 24],
];

fn low_rgb_dither(fmt: Format, i: usize, x: usize, y: usize) -> (i32, u32, u16) {
    let depth = fmt.0.comp[i].depth;
    let bias = match depth {
        4 => {
            let yy = if i == 2 { y ^ 3 } else { y };
            let xx = if i == 1 { x ^ 1 } else { x };
            [[8, 4], [2, 14], [10, 6], [0, 12]][yy & 3][xx & 1]
        }
        3 => D32[y & 7][x & 7] - 16,
        2 => D73[y & 7][x & 7] - 37,
        _ => i32::from(D220[y & 7][x & 7]) - 110,
    };
    (
        bias,
        (8 - depth) as u32,
        match depth {
            3 => 36,
            2 => 85,
            _ => 1,
        },
    )
}

fn threshold(x: usize, y: usize, shift: i32) -> u32 {
    if shift == 8 {
        dither(x, y)
    } else {
        dither(x, y) >> (7 - shift.min(6))
    }
}
fn quantize(v: u16, from: i32, to: i32, full: bool, ordered: bool, x: usize, y: usize) -> u16 {
    let n = v as u32;
    if from <= to {
        return ((n << (to - from)) | if full { n >> (2 * from - to) } else { 0 }) as u16;
    }
    let shift = from - to;
    let bias = if ordered {
        threshold(x, y, shift)
    } else {
        1 << (shift - 1)
    };
    let n = if ordered && full { n - (n >> to) } else { n };
    ((n + bias) >> shift).min((1 << to) - 1) as u16
}

/// libswscale 的 8×8 有序抖动阈值，按量化步长取高位。
pub(crate) fn dither(x: usize, y: usize) -> u32 {
    const D: [[u8; 8]; 8] = [
        [36, 68, 60, 92, 34, 66, 58, 90],
        [100, 4, 124, 28, 98, 2, 122, 26],
        [52, 84, 44, 76, 50, 82, 42, 74],
        [116, 20, 108, 12, 114, 18, 106, 10],
        [32, 64, 56, 88, 38, 70, 62, 94],
        [96, 0, 120, 24, 102, 6, 126, 30],
        [48, 80, 40, 72, 54, 86, 46, 78],
        [112, 16, 104, 8, 118, 22, 110, 14],
    ];
    D[y & 7][x & 7] as u32
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn odd_chroma_roundtrip() -> Result<()> {
        let size = (5, 3);
        let yuv = Format::parse("yuv420p")?;
        let nv = Format::parse("nv12")?;
        let frame = (0..27).collect::<Vec<u8>>();
        let packed = Image::read(yuv, size, &frame)?
            .convert(nv, size, true)?
            .pack()?;
        assert_eq!(
            &packed[15..],
            &[15, 21, 16, 22, 17, 23, 18, 24, 19, 25, 20, 26]
        );
        assert_eq!(
            Image::read(nv, size, &packed)?
                .convert(yuv, size, true)?
                .pack()?,
            frame
        );
        assert!(Image::read(nv, size, &packed[..26]).is_err());
        Ok(())
    }

    #[test]
    fn high_depth_endianness_and_msb() -> Result<()> {
        let size = (3, 1);
        let fmt = Format::parse("yuv444p10be")?;
        let samples = [0u16, 1, 1023, 512, 511, 510, 8, 256, 1000];
        let data = samples
            .into_iter()
            .flat_map(u16::to_be_bytes)
            .collect::<Vec<_>>();
        let p = Format::parse("p410le")?;
        let packed = Image::read(fmt, size, &data)?
            .convert(p, size, false)?
            .pack()?;
        assert_eq!(&packed[..6], &[0, 0, 64, 0, 192, 255]);
        assert_eq!(
            Image::read(p, size, &packed)?
                .convert(fmt, size, false)?
                .pack()?,
            data
        );
        Ok(())
    }

    #[test]
    fn monochrome_row_padding_and_inversion() -> Result<()> {
        let fmt = Format::parse("monow")?;
        let image = Image::read(fmt, (9, 2), &[0x55, 0x7f, 0xaa, 0xff])?;
        assert_eq!(image.pack()?, [0x55, 0x7f, 0xaa, 0xff]);
        assert_eq!(
            image
                .convert(Format::parse("monob")?, (9, 2), false)?
                .pack()?,
            [0xaa, 0x80, 0x55, 0x00]
        );
        Ok(())
    }

    #[test]
    fn rgb_words_and_high_bit_expansion() -> Result<()> {
        for (name, red) in [
            ("rgb565le", [0, 248]),
            ("rgb555be", [124, 0]),
            ("bgr565le", [31, 0]),
        ] {
            let src = Format::parse(name)?;
            let data = red.repeat(3);
            let image = Image::read(src, (1, 3), &data)?;
            assert_eq!(image.pack()?, data);
            assert_eq!(
                image
                    .convert(Format::parse("rgb24")?, (1, 3), false)?
                    .pack()?,
                [255, 0, 0].repeat(3)
            );
        }
        let gbr = Format::parse("gbrp10le")?;
        let img = Image::read(gbr, (1, 1), &[0, 0, 0, 0, 255, 3])?;
        assert_eq!(
            img.convert(Format::parse("rgb48le")?, (1, 1), false)?
                .pack()?,
            [255, 255, 0, 0, 0, 0]
        );
        Ok(())
    }

    #[test]
    fn nv24_chroma_averages_last_unpaired_row() -> Result<()> {
        let img = Image::read(
            Format::parse("nv24")?,
            (2, 3),
            &[0, 1, 2, 3, 4, 5, 1, 7, 2, 8, 3, 9, 4, 10, 7, 21, 9, 25],
        )?;
        assert_eq!(
            img.convert(Format::parse("yuv420p")?, (2, 3), false)?
                .pack()?,
            [0, 1, 2, 3, 4, 5, 2, 8, 8, 23]
        );
        Ok(())
    }

    #[test]
    fn xyz_gamma_matrix_and_byte_order() -> Result<()> {
        // 原版对红、绿、蓝、白和一组混色的双向转换结果。
        let size = (5, 1);
        let rgb = Format::parse("rgb48le")?;
        let bytes = |words: [u16; 15]| {
            words
                .into_iter()
                .flat_map(u16::to_le_bytes)
                .collect::<Vec<_>>()
        };
        let input = bytes([
            65535, 0, 0, 0, 65535, 0, 0, 0, 65535, 65535, 65535, 65535, 15000, 22000, 49000,
        ]);
        let expected = [
            45072u16, 34928, 13920, 42656, 55696, 27952, 32800, 23056, 62128, 62128, 63360, 65472,
            30048, 27216, 49008,
        ];
        let le = Format::parse("xyz12le")?;
        let be = Format::parse("xyz12be")?;
        let xyz = Image::read(rgb, size, &input)?.convert(le, size, false)?;
        assert_eq!(xyz.pack()?, bytes(expected));
        let swapped = xyz.convert(be, size, false)?.pack()?;
        assert_eq!(
            swapped,
            expected
                .into_iter()
                .flat_map(u16::to_be_bytes)
                .collect::<Vec<_>>()
        );
        let decoded = Image::read(be, size, &swapped)?
            .convert(rgb, size, true)?
            .pack()?;
        assert_eq!(
            decoded,
            bytes([
                65520, 0, 1200, 0, 65520, 0, 1824, 576, 65520, 65504, 65520, 65520, 15056, 21984,
                48992
            ])
        );
        Ok(())
    }

    #[test]
    fn float_layout_preserves_ieee_words() -> Result<()> {
        let le = Format::parse("gbrpf32le")?;
        let be = Format::parse("gbrpf32be")?;
        let words = [0x80000000u32, 0x7fc01234, 0x3f555555];
        let bytes = words
            .into_iter()
            .flat_map(u32::to_le_bytes)
            .collect::<Vec<_>>();
        let swapped = Image::float_words(le, be, (1, 1), &bytes)?;
        assert_eq!(
            swapped,
            words
                .into_iter()
                .flat_map(u32::to_be_bytes)
                .collect::<Vec<_>>()
        );
        assert_eq!(Image::float_words(be, le, (1, 1), &swapped)?, bytes);
        assert!(Image::float_words(le, be, (1, 1), &bytes[..11]).is_err());
        Ok(())
    }

    #[test]
    fn reject_invalid_and_oversized_layouts() {
        for name in ["pal8", "cuda", "gbrpf32xx", "xyz12xx", "bad\0fmt"] {
            assert!(Format::parse(name).is_err());
        }
        let fmt = Format::parse("yuv444p16le").unwrap();
        for size in [(0, 1), (1, 0), (usize::MAX, 1), (1, 16385)] {
            assert!(fmt.bytes(size).is_err());
        }
    }
}
