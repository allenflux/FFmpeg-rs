// SPDX-License-Identifier: LGPL-2.1-or-later
//! 光栅图逐行读取，文件中的宽度、游程、索引均先做边界检查。
//! 参考 FFmpeg sgidec.c (Todd Kirby)、sunrast.c (Ivo van Poorten)、
//! targa.c (Konstantin Shishkov) 与 bmp.c (Mans Rullgard)。
use super::*;

type PictureData = (&'static str, Vec<u8>);
struct Raster<'a> {
    src: &'a [u8],
    width: usize,
    height: usize,
    job: &'a Job,
}
impl Raster<'_> {
    fn take(&mut self, n: usize) -> Result<&[u8]> {
        let (a, b) = self.src.split_at_checked(n).ok_or("光栅数据截断")?;
        self.src = b;
        Ok(a)
    }
    fn byte(&mut self) -> Result<u8> {
        Ok(self.take(1)?[0])
    }
    fn size(&mut self, w: usize, h: usize) -> Result<()> {
        let dims = (u32::try_from(w)?, u32::try_from(h)?);
        crate::video::check_size(dims)?;
        self.job.access.dimensions(dims.0, dims.1)?;
        (self.width, self.height) = (w, h);
        Ok(())
    }
    fn buffer(&self, n: usize) -> Result<Vec<u8>> {
        self.job.access.allocation(n)?;
        let mut out = Vec::new();
        out.try_reserve_exact(n)?;
        out.resize(n, 0);
        Ok(out)
    }

    fn sgi(&mut self) -> Result<PictureData> {
        let file = self.src;
        let header = self.take(512)?;
        if header[..2] != [1, 218] || header[2] > 1 {
            return Err("无效的 SGI 头部".into());
        }
        let rle = header[2] == 1;
        let step = header[3] as usize;
        let word = |i: usize| u16::from_be_bytes([header[i], header[i + 1]]) as usize;
        let (w, h, n) = (word(6), word(8), word(10));
        self.size(w, h)?;
        let name = match (n, step) {
            (1, 1) => "gray",
            (1, 2) => "gray16be",
            (3, 1) => "gbrp",
            (3, 2) => "gbrp16be",
            (4, 1) => "gbrap",
            (4, 2) => "gbrap16be",
            _ => return Err("不支持的 SGI 通道配置".into()),
        };
        let row = w * step;
        let mut data = self.buffer(row * h * n)?;
        let table = if rle { self.take(h * n * 8)? } else { &[] };
        // SGI 的每个通道由底向上，RLE 行可以重复使用相同文件位置。
        for i in 0..n * h {
            let plane = if n == 1 { 0 } else { [2, 0, 1, 3][i / h] };
            let start = (plane * h + h - 1 - i % h) * row;
            let mut out = &mut data[start..start + row];
            if !rle {
                let offset = 512 + i * row;
                out.copy_from_slice(file.get(offset..offset + row).ok_or("SGI 平面截断")?);
                continue;
            }
            let pos = |j: usize| u32::from_be_bytes(table.as_chunks::<4>().0[j]) as usize;
            let offset = pos(i);
            let mut src = file
                .get(offset..offset.saturating_add(pos(i + n * h)))
                .ok_or("SGI 行表越界")?;
            while !out.is_empty() {
                let tag = *src.get(step - 1).ok_or("SGI 游程截断")?;
                src = &src[step..];
                let n = (tag & 127) as usize * step;
                if n == 0 {
                    return Err("SGI 扫描行提前结束".into());
                }
                let (dst, next) = out.split_at_mut_checked(n).ok_or("SGI 游程越界")?;
                out = next;
                let (pixels, next) = src
                    .split_at_checked(if tag >= 128 { n } else { step })
                    .ok_or("SGI 行截断")?;
                src = next;
                if tag >= 128 {
                    dst.copy_from_slice(pixels);
                } else {
                    for pixel in dst.chunks_exact_mut(step) {
                        pixel.copy_from_slice(pixels);
                    }
                }
            }
        }
        Ok((name, data))
    }
}
pub(super) fn open(job: &mut Job, fmt: &str, kind: &str) -> Result<(Box<dyn Demuxer>, bool)> {
    let file = crate::source::open(&job.input)?;
    let len = usize::try_from(file.metadata()?.len())?;
    if len > limits::memory_bytes() / 4 {
        return Err("光栅文件超过内存预算".into());
    }
    job.access.allocation(len)?;
    let mut buf = Vec::new();
    buf.try_reserve_exact(len)?;
    file.take(len as u64).read_to_end(&mut buf)?;
    let mut r = Raster {
        src: &buf,
        width: 0,
        height: 0,
        job,
    };
    let (name, data) = match kind {
        "sgi_pipe" => r.sgi()?,
        "bmp_pipe" => r.bmp()?,
        "sunrast_pipe" => r.sun()?,
        "targa_pipe" => r.targa()?,
        _ => return Err("暂未支持该图像格式".into()),
    };
    let dims = (r.width, r.height);
    drop(buf);
    output(job, fmt, dims, name, data, None)
}

impl Raster<'_> {
    fn sun(&mut self) -> Result<PictureData> {
        let header = self.take(32)?;
        let word = |i: usize| u32::from_be_bytes(header.as_chunks::<4>().0[i]) as usize;
        let (w, h, bits, kind, colors) = (word(1), word(2), word(3), word(5), word(7));
        if word(0) != 0x59a66a95 || kind > 3 || colors > 768 || !colors.is_multiple_of(3) {
            return Err("无效的 Sun Raster 头部".into());
        }
        self.size(w, h)?;
        let name = match (bits, colors > 0, kind == 3) {
            (1, false, _) => "monow",
            (8, false, _) => "gray",
            (1 | 4 | 8, true, _) => "pal8",
            (24, _, false) => "bgr24",
            (24, _, true) => "rgb24",
            (32, _, false) => "0bgr",
            (32, _, true) => "0rgb",
            _ => return Err("不支持的 Sun Raster 位深".into()),
        };
        let mut palette = [0u8; 1024];
        let map = self.take(colors)?;
        let n = colors / 3;
        for (i, pixel) in palette
            .as_chunks_mut::<4>()
            .0
            .iter_mut()
            .take(n)
            .enumerate()
        {
            *pixel = [map[2 * n + i], map[n + i], map[i], 255];
        }
        let row = (w * bits).div_ceil(8);
        let stride = row.next_multiple_of(2);
        let indexed = name == "pal8";
        let width = if indexed { w } else { row };
        let mut data = self.buffer(width * h + if indexed { 1024 } else { 0 })?;
        let mut count = 0;
        let mut value = 0;
        let mut line = vec![0; stride];
        for y in 0..h {
            if kind != 2 {
                line.copy_from_slice(self.take(stride)?);
            } else {
                for pixel in &mut line {
                    if count == 0 {
                        value = self.byte()?;
                        if value == 128 {
                            count = self.byte()?;
                            if count != 0 {
                                value = self.byte()?;
                            }
                        }
                    } else {
                        count -= 1;
                    }
                    *pixel = value;
                }
            }
            let dst = &mut data[y * width..(y + 1) * width];
            if indexed && bits < 8 {
                for (x, v) in dst.iter_mut().enumerate() {
                    *v = (line[x * bits / 8] >> (8 - bits - x * bits % 8)) & ((1 << bits) - 1);
                }
            } else {
                dst.copy_from_slice(&line[..row]);
            }
        }
        if count != 0 {
            return Err("Sun Raster 游程超出画面".into());
        }
        if indexed {
            data[width * h..].copy_from_slice(&palette);
        }
        Ok((name, data))
    }

    fn targa(&mut self) -> Result<PictureData> {
        let header: [u8; 18] = self.take(18)?.try_into()?;
        let word = |i: usize| u16::from_le_bytes([header[i], header[i + 1]]) as usize;
        let (w, h, kind, flags) = (word(12), word(14), header[2], header[17]);
        self.size(w, h)?;
        let (name, step) = match (kind & !8, header[16]) {
            (1, 8) if header[1] == 1 => ("pal8", 1),
            (3, 8) => ("gray", 1),
            (2, 15 | 16) => ("rgb555le", 2),
            (2, 24) => ("bgr24", 3),
            (2, 32) => ("bgra", 4),
            _ => return Err("不支持的 TGA 像素格式".into()),
        };
        self.take(header[0] as usize)?;
        let mut palette = [0; 1024];
        if header[1] == 1 {
            let (first, len) = (word(3), word(5));
            let entries = palette
                .as_chunks_mut::<4>()
                .0
                .get_mut(first..first + len)
                .ok_or("TGA 调色板超长")?;
            for pixel in entries {
                *pixel = match header[7] {
                    32 => self.take(4)?.try_into()?,
                    24 => [self.byte()?, self.byte()?, self.byte()?, 255],
                    15 | 16 => {
                        let v = u16::from_le_bytes(self.take(2)?.try_into()?);
                        let chan = |s: u32| {
                            let c = ((v >> s) & 31) as u8;
                            (c << 3) | (c >> 2)
                        };
                        [chan(0), chan(5), chan(10), 255]
                    }
                    _ => return Err("不支持的 TGA 调色板位深".into()),
                }
            }
        }
        let size = w * h * step;
        let mut data = self.buffer(size + if name == "pal8" { 1024 } else { 0 })?;
        let interleave = match flags >> 6 {
            0 => 1,
            1 => 2,
            2 => 4,
            _ => return Err("无效的 TGA 交织标志".into()),
        };
        let mut count = 0;
        let mut repeat = false;
        let mut pixel = [0; 4];
        for field in 0..interleave {
            for y in (field..h).step_by(interleave) {
                let y = if flags & 32 != 0 { y } else { h - 1 - y };
                for x in 0..w {
                    if count == 0 {
                        let code = if kind & 8 == 0 { 0 } else { self.byte()? };
                        count = (code & 127) + 1;
                        repeat = code >= 128;
                        if repeat {
                            pixel[..step].copy_from_slice(self.take(step)?);
                        }
                    }
                    if !repeat {
                        pixel[..step].copy_from_slice(self.take(step)?);
                    }
                    let x = if flags & 16 != 0 { w - 1 - x } else { x };
                    let off = (y * w + x) * step;
                    data[off..off + step].copy_from_slice(&pixel[..step]);
                    count -= 1;
                }
            }
        }
        if count != 0 {
            return Err("TGA 游程超出画面".into());
        }
        if name == "pal8" {
            data[size..].copy_from_slice(&palette);
        }
        Ok((name, data))
    }
}

impl Raster<'_> {
    fn bmp(&mut self) -> Result<PictureData> {
        let file = self.src;
        if file.len() < 26 || &file[..2] != b"BM" {
            return Err("无效的 BMP 标记".into());
        }
        let word = |i: usize| u16::from_le_bytes([file[i], file[i + 1]]) as usize;
        let long = |i: usize| word(i) | (word(i + 2) << 16);
        let (start, dib) = (long(10), long(14));
        if !matches!(dib, 12 | 40 | 52 | 56 | 64 | 108 | 124)
            || start < 14 + dib
            || start > file.len()
        {
            return Err("无效的 BMP 头部长度".into());
        }
        let (w, height, bits, compression, colors) = if dib == 12 {
            (word(18), word(20) as i32, word(24), 0, 0)
        } else {
            (long(18), long(22) as i32, word(28), long(30), long(46))
        };
        let h = height.unsigned_abs() as usize;
        self.size(w, h)?;
        let (name, step) = match (bits, compression) {
            (1 | 4 | 8, 0) | (8, 1) | (4, 2) => ("pal8", 1),
            (16, 0) => ("rgb555le", 2),
            (16 | 32, 3) if start >= 66 => match (bits, long(54), long(58), long(62)) {
                (16, 0x7c00, 0x3e0, 31) => ("rgb555le", 2),
                (16, 0xf800, 0x7e0, 31) => ("rgb565le", 2),
                (32, 0xff0000, 0xff00, 255) => ("bgra", 4),
                (32, 255, 0xff00, 0xff0000) => ("rgba", 4),
                _ => return Err("暂不支持该 BMP 掩码".into()),
            },
            (24, 0) => ("bgr24", 3),
            (32, 0) => ("bgra", 4),
            _ => return Err("暂不支持该 BMP 压缩方式".into()),
        };
        self.src = &file[start..];
        let len = w * h * step;
        let mut data = self.buffer(len + if bits <= 8 { 1024 } else { 0 })?;
        if bits <= 8 {
            let entry = if dib == 12 { 3 } else { 4 };
            let count = if colors == 0 { 1 << bits } else { colors };
            if count > 256 || count * entry > start - 14 - dib {
                return Err("BMP 调色板长度不符".into());
            }
            for (dst, src) in data[len..]
                .as_chunks_mut::<4>()
                .0
                .iter_mut()
                .zip(file[14 + dib..start].chunks_exact(entry))
                .take(count)
            {
                *dst = [src[0], src[1], src[2], 255];
            }
        }
        if matches!(compression, 1 | 2) {
            self.bmp_rle(bits, height > 0, &mut data[..len])?;
        } else {
            let stride = (w * bits).div_ceil(32) * 4;
            for i in 0..h {
                let y = if height > 0 { h - 1 - i } else { i };
                let row = self.take(stride)?;
                let dst = &mut data[y * w * step..(y + 1) * w * step];
                if bits < 8 {
                    for (x, v) in dst.iter_mut().enumerate() {
                        *v = (row[x * bits / 8] >> (8 - bits - x * bits % 8)) & ((1 << bits) - 1);
                    }
                } else {
                    dst.copy_from_slice(&row[..w * step]);
                }
            }
        }
        Ok((name, data))
    }
    fn bmp_rle(&mut self, bits: usize, bottom_up: bool, out: &mut [u8]) -> Result<()> {
        let (w, h) = (self.width, self.height);
        let (mut x, mut y) = (0, 0);
        while y < h {
            let count = self.byte()? as usize;
            let tag = self.byte()?;
            // 0、1、2 分别表示换行、结束和相对位移，其余转义值给出原始像素数。
            let n = match (count, tag) {
                (0, 0) => {
                    x = 0;
                    y += 1;
                    continue;
                }
                (0, 1) => break,
                (0, 2) => {
                    x += self.byte()? as usize;
                    y += self.byte()? as usize;
                    if x > w || y >= h {
                        return Err("BMP 位移越界".into());
                    }
                    continue;
                }
                (0, n) => n as usize,
                _ => count,
            };
            // RLE4 以整字节打包，奇数宽度允许行末多出半字节，但不能写到下一行。
            let limit = if bits == 4 { w.next_multiple_of(2) } else { w };
            if x >= w || x + n > limit {
                return Err("BMP 游程超过行宽".into());
            }
            let row = if bottom_up { h - 1 - y } else { y };
            let src = if count == 0 {
                self.take((n * bits).div_ceil(16) * 2)?
            } else {
                std::slice::from_ref(&tag)
            };
            for j in 0..n.min(w - x) {
                let v = src[if count == 0 { j * bits / 8 } else { 0 }];
                out[row * w + x + j] = if bits == 8 {
                    v
                } else {
                    (v >> (4 - 4 * (j % 2))) & 15
                };
            }
            x += n;
        }
        Ok(())
    }
}
