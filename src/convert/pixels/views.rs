// SPDX-License-Identifier: LGPL-2.1-or-later
//! 两路平面的空间组合，按分量采样尺寸逐行写出。无论像素布局为何，
//! Image 内部始终按 R/G/B/A 或 Y/U/V/A 分量存放。
use super::*;
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Pack {
    Horizontal,
    Vertical,
    Columns,
    Lines,
    Frames,
}
impl Pack {
    pub fn parse(name: &str, args: &str) -> Result<Self> {
        if matches!(name, "hstack" | "vstack") {
            if !matches!(args, "" | "2" | "inputs=2") {
                return Err("只支持两路同步堆叠".into());
            }
            return Ok(if name == "hstack" {
                Self::Horizontal
            } else {
                Self::Vertical
            });
        }
        Ok(match args.strip_prefix("format=").unwrap_or(args) {
            "" | "sbs" | "1" => Self::Horizontal,
            "tab" | "2" => Self::Vertical,
            "frameseq" | "3" => Self::Frames,
            "lines" | "6" => Self::Lines,
            "columns" | "7" => Self::Columns,
            _ => return Err("未知的立体帧排列".into()),
        })
    }
    pub fn size(self, fmt: Format, a: Size, b: Size) -> Result<Size> {
        let horizontal = matches!(self, Self::Horizontal | Self::Columns);
        let size = match self {
            Self::Horizontal if a.1 == b.1 => (a.0 + b.0, a.1),
            Self::Vertical if a.0 == b.0 => (a.0, a.1 + b.1),
            Self::Columns if a == b => (a.0 * 2, a.1),
            Self::Lines if a == b => (a.0, a.1 * 2),
            Self::Frames if a == b => return Ok(a),
            _ => return Err("两路立体帧尺寸不匹配".into()),
        };
        fmt.bytes(size)?;
        for k in 0..fmt.0.count as usize {
            let (w, h) = fmt.dims(size, k);
            let (wa, ha) = fmt.dims(a, k);
            let (wb, hb) = fmt.dims(b, k);
            if (horizontal && w != wa + wb) || (!horizontal && h != ha + hb) {
                return Err("交界处未按色度采样对齐".into());
            }
        }
        Ok(size)
    }
    pub fn join(self, left: Image, right: Image) -> Result<Image> {
        let fmt = left.fmt;
        if fmt.name() != right.fmt.name() {
            return Err("立体帧像素格式不一致".into());
        }
        let size = self.size(fmt, left.size, right.size)?;
        let mut planes: [Vec<u16>; 4] = Default::default();
        for (k, dst) in planes.iter_mut().enumerate().take(fmt.0.count as usize) {
            let (w, h) = fmt.dims(size, k);
            let (a, _) = fmt.dims(left.size, k);
            let (b, _) = fmt.dims(right.size, k);
            let l = &left.planes[k];
            let r = &right.planes[k];
            dst.try_reserve_exact(w * h)
                .map_err(|_| "无法分配立体图像")?;
            match self {
                Self::Vertical => {
                    dst.extend_from_slice(l);
                    dst.extend_from_slice(r);
                }
                Self::Horizontal | Self::Lines => {
                    for (x, y) in l.chunks_exact(a).zip(r.chunks_exact(b)) {
                        dst.extend_from_slice(x);
                        dst.extend_from_slice(y);
                    }
                }
                Self::Columns => {
                    let chroma = matches!(k, 1 | 2) && (fmt.0.sx != 0 || fmt.0.sy != 0);
                    for (&x, &y) in l.iter().zip(r) {
                        if chroma {
                            let v = x.midpoint(y);
                            dst.extend([v, v]);
                        } else {
                            dst.extend([x, y]);
                        }
                    }
                }
                Self::Frames => return Err("帧序排列需单独设置时间戳".into()),
            }
        }
        Ok(Image { fmt, size, planes })
    }
}
impl Image {
    pub fn nearest(self, size: Size) -> Result<Self> {
        let fmt = self.fmt;
        fmt.bytes(size)?;
        let mut planes: [Vec<u16>; 4] = Default::default();
        for (k, dst) in planes.iter_mut().enumerate().take(fmt.0.count as usize) {
            let src = &self.planes[k];
            let (a, b) = fmt.dims(self.size, k);
            let (w, h) = fmt.dims(size, k);
            dst.try_reserve_exact(w * h)
                .map_err(|_| "无法分配最近邻缩放画面")?;
            for y in 0..h {
                let row = (2 * y + 1) * b / (2 * h) * a;
                for x in 0..w {
                    dst.push(src[row + (2 * x + 1) * a / (2 * w)]);
                }
            }
        }
        Ok(Self { fmt, size, planes })
    }
    pub fn alpha_plane(mut self) -> Result<Self> {
        if self.fmt.0.count != 4 || self.fmt.depth() != 8 {
            return Err("提取透明度需要 8 位透明分量".into());
        }
        let mut planes: [Vec<u16>; 4] = Default::default();
        planes[0] = std::mem::take(&mut self.planes[3]);
        Ok(Self {
            fmt: Format::parse("gray")?,
            size: self.size,
            planes,
        })
    }
    pub fn alpha_merge(self, alpha: Self, fmt: Format) -> Result<Self> {
        if self.size != alpha.size || fmt.0.count != 4 || fmt.depth() != 8 {
            return Err("透明度合并要求同尺寸 8 位图像".into());
        }
        let size = self.size;
        let mut output = self.scale(fmt, size, true, true)?;
        let mut alpha = alpha.scale(Format::parse("gray")?, size, true, true)?;
        output.planes[3] = std::mem::take(&mut alpha.planes[0]);
        Ok(output)
    }
    pub fn remap(self, fmt: Format, map: u32) -> Result<Self> {
        if self.fmt.depth() != fmt.depth() {
            return Err("平面合并需要相同位深".into());
        }
        let mut planes: [Vec<u16>; 4] = Default::default();
        for (k, dst) in planes.iter_mut().enumerate().take(fmt.0.count as usize) {
            let physical = fmt.0.comp[k].plane as u32;
            let p = (map >> (8 * (u32::from(fmt.0.count) - 1 - physical))) as u8;
            let i = (0..self.fmt.0.count as usize)
                .find(|&i| self.fmt.0.comp[i].plane as u8 == p)
                .ok_or("无效的源平面")?;
            if self.fmt.dims(self.size, i) != fmt.dims(self.size, k) {
                return Err("源与目标平面尺寸不匹配".into());
            }
            dst.clone_from(&self.planes[i]);
        }
        Ok(Self {
            fmt,
            size: self.size,
            planes,
        })
    }
    pub fn composite(self, front: Self, fmt: Format, x: i32, y: i32) -> Result<Self> {
        let size = self.size;
        let fg_size = front.size;
        let mut out = self.scale(fmt, size, true, true)?;
        let alpha = if front.fmt.0.count == 4 {
            Some(front.planes[3].clone())
        } else {
            None
        };
        let max = (1u32 << front.fmt.depth()) - 1;
        let front = front.scale(fmt, fg_size, true, true)?;
        for p in 0..fmt.0.count as usize {
            let (sx, sy) = if p == 1 || p == 2 {
                (fmt.0.sx, fmt.0.sy)
            } else {
                (0, 0)
            };
            let (w, h) = fmt.dims(size, p);
            let (fw, fh) = fmt.dims(fg_size, p);
            let (ox, oy) = (x >> sx, y >> sy);
            let left = ox.saturating_neg().max(0) as usize;
            let right = (w as i64 - i64::from(ox)).max(0) as usize;
            for v in 0..fh {
                let row = i64::from(oy) + v as i64;
                if !(0..h as i64).contains(&row) {
                    continue;
                }
                for u in left..fw.min(right) {
                    let idx = row as usize * w + (u as i64 + i64::from(ox)) as usize;
                    let dst = &mut out.planes[p][idx];
                    let src = if p == 3 {
                        ((1u32 << fmt.depth()) - 1) as u16
                    } else {
                        front.planes[p][v * fw + u]
                    };
                    if let Some(values) = &alpha {
                        let mut sum = 0u64;
                        let mut n = 0;
                        for yy in (v << sy)..(((v + 1) << sy).min(fg_size.1)) {
                            for xx in (u << sx)..(((u + 1) << sx).min(fg_size.0)) {
                                sum += u64::from(values[yy * fg_size.0 + xx]);
                                n += 1;
                            }
                        }
                        let a = sum / n;
                        let max = u64::from(max);
                        *dst = ((u64::from(src) * a + u64::from(*dst) * (max - a) + max / 2) / max)
                            as u16;
                    } else {
                        *dst = src;
                    }
                }
            }
        }
        Ok(out)
    }
}
