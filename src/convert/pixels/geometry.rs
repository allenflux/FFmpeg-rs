// SPDX-License-Identifier: LGPL-2.1-or-later
//! 整数平面的几何变换。先完成尺寸协商，再为每一平面换算采样坐标。
use super::*;
use effects::{args, number};

#[derive(Clone, Copy)]
pub(crate) enum Geometry {
    Crop(Size, Size),
    Pad(Size, Size, [u8; 4]),
    Transpose(u8),
    Swap(Size, Size, Size),
}
fn eval(expr: &str, (w, h): Size, (ow, oh): Size) -> Result<f64> {
    let vars = [w, h, w, h, w, h, ow, oh, ow, oh].map(|x| x as f64);
    let v = crate::eval::Formula::compile(
        expr,
        &[
            "iw", "ih", "in_w", "in_h", "w", "h", "ow", "oh", "out_w", "out_h",
        ],
    )
    .and_then(|mut e| e.evaluate(&vars))
    .map_err(|_| "几何表达式无效")?;
    if !v.is_finite() || v.abs() > i32::MAX as f64 {
        return Err("几何表达式数值越界".into());
    }
    Ok(v)
}
impl Format {
    fn aligned(self, (x, y): Size) -> Size {
        ((x >> self.0.sx) << self.0.sx, (y >> self.0.sy) << self.0.sy)
    }
    pub fn scaled_size(self, (w, h): Size, width: &str, height: &str) -> Result<Size> {
        let a = eval(width, (w, h), (w, h))? as i64;
        let b = eval(height, (w, h), (w, h))? as i64;
        let a = if a == 0 { w as i64 } else { a };
        let b = if b == 0 { h as i64 } else { b };
        let proportional = |value: i64, src: usize, dst: usize, block: i64| {
            let divisor = src as i128 * block as i128;
            (((value as i128 * dst as i128 + divisor / 2) / divisor) * block as i128) as usize
        };
        let size = match (a < 0, b < 0) {
            (true, true) => (w, h),
            (true, false) => (proportional(b, h, w, -a), b as usize),
            (false, true) => (a as usize, proportional(a, w, h, -b)),
            (false, false) => (a as usize, b as usize),
        };
        self.bytes(size)?;
        Ok(size)
    }
}
impl Geometry {
    pub fn parse(name: &str, opts: &str, fmt: Format, size: Size) -> Result<(Self, Size)> {
        let (w, h) = size;
        let result = match name {
            "transpose" => {
                if fmt.0.sx != fmt.0.sy {
                    return Err("旋转前需要对称的色度子采样格式".into());
                }
                let [dir] = args(opts, ["dir"], ["0"])?;
                let dir = match dir {
                    "cclock_flip" => 0,
                    "clock" => 1,
                    "cclock" => 2,
                    "clock_flip" => 3,
                    _ => number(dir, 0, 3)?,
                };
                (Self::Transpose(dir), (h, w))
            }
            "crop" => {
                let [a, b, x, y] = args(
                    opts,
                    ["out_w|w", "out_h|h", "x", "y"],
                    ["iw", "ih", "(iw-ow)/2", "(ih-oh)/2"],
                )?;
                let dims = fmt.aligned((
                    eval(a, size, size)?.round_ties_even() as usize,
                    eval(b, size, size)?.round_ties_even() as usize,
                ));
                if dims.0 > w || dims.1 > h {
                    return Err("裁剪尺寸超出输入图像".into());
                }
                let pos = fmt.aligned((
                    (eval(x, size, dims)?.round_ties_even() as usize).min(w - dims.0),
                    (eval(y, size, dims)?.round_ties_even() as usize).min(h - dims.1),
                ));
                (Self::Crop(dims, pos), dims)
            }
            "pad" => {
                let [a, b, x, y, c] = args(
                    opts,
                    ["width|w", "height|h", "x", "y", "color|c"],
                    ["iw", "ih", "0", "0", "black"],
                )?;
                let dims =
                    fmt.aligned((eval(a, size, size)? as usize, eval(b, size, size)? as usize));
                if dims.0 < w || dims.1 < h {
                    return Err("填充后尺寸小于输入图像".into());
                }
                let coord = |s: &str, space: usize| -> Result<usize> {
                    let v = eval(s, size, dims)? as i64;
                    Ok(if v < 0 || v > space as i64 {
                        space / 2
                    } else {
                        v as usize
                    })
                };
                let pos = fmt.aligned((coord(x, dims.0 - w)?, coord(y, dims.1 - h)?));
                let color = crate::convert::parse_color(c).ok_or("填充颜色无效")?;
                (Self::Pad(dims, pos, color), dims)
            }
            "swaprect" => {
                let opts = args(
                    opts,
                    ["w", "h", "x1", "y1", "x2", "y2"],
                    ["w/2", "h/2", "w/2", "h/2", "0", "0"],
                )?;
                let pair = |i: usize| -> Result<Size> {
                    Ok((
                        eval(opts[i], size, size)? as usize,
                        eval(opts[i + 1], size, size)? as usize,
                    ))
                };
                let (dims, a, b) = (pair(0)?, pair(2)?, pair(4)?);
                if dims.0 + a.0.max(b.0) > w || dims.1 + a.1.max(b.1) > h {
                    return Err("矩形区域越界".into());
                }
                (Self::Swap(dims, a, b), size)
            }
            _ => return Err("未知几何操作".into()),
        };
        fmt.bytes(result.1)?;
        Ok(result)
    }
}
impl Image {
    pub fn geometry(mut self, operation: Geometry) -> Result<Self> {
        let size = self.size;
        let fmt = self.fmt;
        if let Geometry::Pad(dims, pos, c) = operation {
            return self.pad(dims, pos, c);
        }
        for (i, plane) in self
            .planes
            .iter_mut()
            .take(fmt.0.count as usize)
            .enumerate()
        {
            let (w, h) = fmt.dims(size, i);
            let offset = |(x, y): Size| {
                if i == 1 || i == 2 {
                    (x >> fmt.0.sx, y >> fmt.0.sy)
                } else {
                    (x, y)
                }
            };
            match operation {
                Geometry::Crop(dims, pos) => {
                    let (x, y) = offset(pos);
                    let (ow, oh) = fmt.dims(dims, i);
                    for row in 0..oh {
                        let start = (row + y) * w + x;
                        plane.copy_within(start..start + ow, row * ow);
                    }
                    plane.truncate(ow * oh);
                    self.size = dims;
                }
                Geometry::Transpose(dir) => {
                    let mut dst = vec![0; plane.len()];
                    for y in 0..h {
                        for x in 0..w {
                            let dx = if dir & 1 != 0 { h - y - 1 } else { y };
                            let dy = if dir & 2 != 0 { w - x - 1 } else { x };
                            dst[dy * h + dx] = plane[y * w + x];
                        }
                    }
                    *plane = dst;
                    self.size = (size.1, size.0);
                }
                Geometry::Swap(dims, a, b) => {
                    let (ow, oh) = fmt.dims(dims, i);
                    let (ax, ay) = offset(a);
                    let (bx, by) = offset(b);
                    for row in 0..oh {
                        let j = (ay + row) * w + ax;
                        let k = (by + row) * w + bx;
                        let tmp = plane[j..j + ow].to_vec();
                        plane.copy_within(k..k + ow, j);
                        plane[k..k + ow].copy_from_slice(&tmp);
                    }
                }
                Geometry::Pad(..) => unreachable!(),
            }
        }
        Ok(self)
    }
}
