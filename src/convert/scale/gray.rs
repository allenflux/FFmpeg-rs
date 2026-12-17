// SPDX-License-Identifier: LGPL-2.1-or-later
//! 对应 libswscale 的 YUV420P → GRAY8 自动转换。
//! 矩阵不同则先转 BGR24 再求亮度。逐像素保留两级整数舍入，避免分配整帧 BGR。
use super::{AvFrame, BT601, EINVAL, ENOMEM, frame_plane, matrix};

mod chroma;

#[derive(Clone, Copy)]
enum Transform {
    Luma {
        limited: bool,
    },
    Lookup {
        cy: i32,
        origin: i32,
        black: i32,
        chroma: [i32; 4],
    },
    Neon {
        cy: i32,
        black: i32,
        chroma: [i32; 4],
    },
    Full {
        cy: i32,
        black: i32,
        chroma: [i32; 4],
    },
}

pub(crate) fn expand_luma(row: &[u8], dst: &mut [u8], limited: bool) {
    if limited {
        for (d, &v) in dst.iter_mut().zip(row) {
            *d = ((u32::from(v.saturating_sub(16)) * 255 + 109) / 219).min(255) as u8;
        }
    } else {
        dst.copy_from_slice(row);
    }
}

impl Transform {
    fn new(space: i32, limited: bool, width: usize, height: usize) -> Self {
        let [vr, ub, ug, vg] = *matrix(space);
        if *matrix(space) == BT601 {
            return Self::Luma { limited };
        }
        let cy = if limited { (255 << 16) / 219 } else { 1 << 16 };
        let black = if limited { 16 } else { 0 };
        let matrix = [vr, ub, -ug, -vg].map(|k| if limited { k } else { k * 224 / 255 });
        let q13 = |k| (k + 4) >> 3;
        // 奇数高度必须重建色度。奇数宽度时原版进一步强制每个像素单独重建色度。
        if !height.is_multiple_of(2) && !width.is_multiple_of(2) {
            return Self::Full {
                cy: q13(cy),
                black,
                chroma: matrix.map(q13),
            };
        }
        // aarch64/swscale_unscaled.c 的 NEON 内核按 16 个像素和两行写回。
        const AV_CPU_FLAG_NEON: i32 = 1 << 5;
        if cfg!(target_arch = "aarch64")
            && width.is_multiple_of(16)
            && height.is_multiple_of(2)
            && crate::number::av_get_cpu_flags() & AV_CPU_FLAG_NEON != 0
        {
            Self::Neon {
                cy: q13(cy),
                black,
                chroma: matrix.map(q13),
            }
        } else {
            Self::Lookup {
                cy,
                black,
                // yuv2rgb.c 的 24 位查找表分别以 326 和 384 为原点。
                origin: if limited { 326 } else { 384 },
                chroma: matrix.map(|k| (((i64::from(k) << 16) + 32768) / i64::from(cy)) as i32),
            }
        }
    }
    fn convert(&self, y: i32, u: i32, v: i32) -> u8 {
        let [r, g, b] = match *self {
            Self::Lookup {
                cy,
                black,
                origin,
                chroma: [vr, ub, ug, vg],
            } => {
                // 先分别量化色度表的索引与中点，不能提前合并为 (x - 128) * k。
                let offset = |x: i32, k: i32| ((x * k) >> 16) - (k >> 9);
                let lookup = |delta: i32| {
                    ((((y + origin + delta) * cy + 32768) >> 16) - 384 - black).clamp(0, 255)
                };
                [
                    lookup(offset(v, vr)),
                    lookup(offset(u, ug) + offset(v, vg)),
                    lookup(offset(u, ub)),
                ]
            }
            Self::Neon {
                cy,
                black,
                chroma: [vr, ub, ug, vg],
            } => {
                // 与 sqdmulh 后接 sqrshrun #1 的两次移位及饱和次序一致。
                let mul = |x: i32, k: i32| ((x - 128) * k) >> 12;
                let luma = ((y - black) * cy) >> 12;
                let channel = |c: i32| ((luma + c + 1) >> 1).clamp(0, 255);
                [
                    channel(mul(v, vr)),
                    channel(mul(u, ug) + mul(v, vg)),
                    channel(mul(u, ub)),
                ]
            }
            Self::Full {
                cy,
                black,
                chroma: [vr, ub, ug, vg],
            } => {
                // yuv2rgb_write_full 的色差分量是去中心的 Q9。乘法按原版
                // 无符号 32 位运算回绕后，再将有符号结果饱和至 8 位。
                let luma = ((y - black) << 9) * cy + (1 << 21);
                let channel = |delta| (luma.wrapping_add(delta) >> 22).clamp(0, 255);
                [
                    channel(v.wrapping_mul(vr)),
                    channel(u.wrapping_mul(ug).wrapping_add(v.wrapping_mul(vg))),
                    channel(u.wrapping_mul(ub)),
                ]
            }
            Self::Luma { .. } => return y as u8,
        };
        // bgr24ToY_c 使用 BT.601 的 Q15 系数，保留 6 个小数位。
        // 水平恒等滤波扩成 Q7，再按 solve_range_convert 映射到全范围。
        let tv = ((8414 * r + 16519 * g + 3208 * b + (16 << 15) + 256) >> 9) << 1;
        const GAIN: i32 = ((255 << 21) / 219 + 127) >> 7;
        let full = ((tv - (235 << 7)) * GAIN + (255 << 21) + (1 << 13)) >> 14;
        ((full + 64) >> 7).clamp(0, 255) as u8
    }
}

struct Source<'a>(&'a AvFrame);
impl Source<'_> {
    fn row(&self, id: usize, y: usize) -> &[u8] {
        let width = self.0.width as usize;
        let height = self.0.height as usize;
        assert!(id < 3 && y < if id == 0 { height } else { height.div_ceil(2) });
        let cols = if id == 0 { width } else { width.div_ceil(2) };
        // SAFETY: Source 只在验证了三个平面的可见区间后创建，采样核的边界
        // 已折叠到输入图像内。负行距以首个可见行而非分配起点为基准。
        unsafe {
            let row = self.0.data[id].offset(y as isize * self.0.linesize[id] as isize);
            std::slice::from_raw_parts(row, cols)
        }
    }
}

/// 输入、输出由上层持有且帧头互异。非引用计数缓冲区由调用方保证实际容量。
pub(crate) unsafe fn convert(
    src: &AvFrame,
    dst: &mut AvFrame,
    space: i32,
    limited: bool,
    location: i32,
) -> Result<(), i32> {
    if src.format != 0
        || dst.format != 8
        || src.width != dst.width
        || src.height != dst.height
        || src.width <= 0
        || src.height <= 0
        || !src.hw_frames_ctx.is_null()
        || !dst.hw_frames_ctx.is_null()
    {
        return Err(EINVAL);
    }
    let (w, h) = (src.width as usize, src.height as usize);
    // SAFETY: 调用方提供有效帧头和存活的缓冲引用。先检查全部地址，
    // 避免中途失败留下半写入图像，也禁止将相同区域同时作为源和目标。
    unsafe {
        let out = frame_plane(dst, dst.data[0], dst.linesize[0], w, h)?;
        for id in 0..3 {
            let (width, rows) = if id == 0 {
                (w, h)
            } else {
                (w.div_ceil(2), h.div_ceil(2))
            };
            let span = frame_plane(src, src.data[id], src.linesize[id], width, rows)?;
            if span.start < out.end && span.end > out.start {
                return Err(EINVAL);
            }
        }
    }
    let src = Source(src);
    let transform = Transform::new(space, limited, w, h);
    let mut chroma = if !h.is_multiple_of(2) && !matches!(transform, Transform::Luma { .. }) {
        Some(chroma::Chroma::new(w, h, location)?)
    } else {
        None
    };
    for y in 0..h {
        // SAFETY: 上面已检查行距及可见区域，目标行独占且不与任何输入重叠。
        let out = unsafe {
            let row = dst.data[0].offset(y as isize * dst.linesize[0] as isize);
            std::slice::from_raw_parts_mut(row, w)
        };
        let luma = src.row(0, y);
        if let Transform::Luma { limited } = transform {
            expand_luma(luma, out, limited);
        } else if let Some(chroma) = &mut chroma {
            let full = matches!(transform, Transform::Full { .. });
            chroma.row(&src, y, |i, u, v| {
                if full {
                    out[i] = transform.convert(i32::from(luma[i]), u, v);
                } else {
                    out[2 * i] = transform.convert(i32::from(luma[2 * i]), u, v);
                    out[2 * i + 1] = transform.convert(i32::from(luma[2 * i + 1]), u, v);
                }
            });
        } else {
            let u = src.row(1, y / 2);
            let v = src.row(2, y / 2);
            for (x, (d, &value)) in out.iter_mut().zip(luma).enumerate() {
                *d = transform.convert(i32::from(value), i32::from(u[x / 2]), i32::from(v[x / 2]));
            }
        }
    }
    Ok(())
}
