//! 对应 libswscale 的 YUV420P → GRAY8 自动转换。
//! 输入矩阵与默认矩阵不同时，原版先转 BGR24，再从 BGR24 计算亮度。
//! 两级整数舍入不能合并成一次线性缩放。逐像素复用中间值，避免分配整帧 BGR。
use super::{EINVAL, Fallible};
use rff_core::VideoFrame;

#[derive(Clone, Copy)]
pub(super) enum Gray {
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
}

impl Gray {
    pub(super) fn new(space: i32, limited: bool, width: u32, height: u32) -> Self {
        // 只有偶数行才能使用原版一次处理两行的无缩放转换路径。
        if !height.is_multiple_of(2) {
            return Self::Luma { limited };
        }
        // ff_yuv2rgb_coeffs 中的 Q16 系数，依次为 V→R、U→B、U→G、V→G。
        let matrix = match space {
            1 => [117489, 138438, -13975, -34925],      // BT.709
            4 => [104448, 132798, -24759, -53109],      // FCC
            7 => [117579, 136230, -16907, -35559],      // SMPTE 240M
            9 | 10 => [110013, 140363, -12277, -42626], // BT.2020
            _ => return Self::Luma { limited },
        };
        let cy = if limited { (255 << 16) / 219 } else { 1 << 16 };
        let black = if limited { 16 } else { 0 };
        let matrix = matrix.map(|k| if limited { k } else { k * 224 / 255 });
        // aarch64/swscale_unscaled.c 的 NEON 内核按 16 个像素写回，
        // 仅对完整向量启用。尊重 av_force_cpu_flags 对 NEON 的禁用。
        const AV_CPU_FLAG_NEON: i32 = 1 << 5;
        if cfg!(target_arch = "aarch64")
            && width.is_multiple_of(16)
            && crate::number::av_get_cpu_flags() & AV_CPU_FLAG_NEON != 0
        {
            let q13 = |k| (k + 4) >> 3;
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

    pub(super) fn row(&self, src: &VideoFrame, y: usize, dst: &mut [u8]) -> Fallible<()> {
        let plane = |id: usize, row: usize, len: usize| -> Fallible<&[u8]> {
            let stride = *src.strides.get(id).ok_or(EINVAL)?;
            let start = stride.checked_mul(row).ok_or(EINVAL)?;
            let end = start.checked_add(len).ok_or(EINVAL)?;
            src.planes
                .get(id)
                .and_then(|p| p.get(start..end))
                .ok_or(EINVAL)
        };
        let luma = plane(0, y, dst.len())?;
        if let Self::Luma { limited } = *self {
            if limited {
                for (d, &v) in dst.iter_mut().zip(luma) {
                    *d = ((u32::from(v.saturating_sub(16)) * 255 + 109) / 219).min(255) as u8;
                }
            } else {
                dst.copy_from_slice(luma);
            }
            return Ok(());
        }
        let u = plane(1, y / 2, dst.len().div_ceil(2))?;
        let v = plane(2, y / 2, dst.len().div_ceil(2))?;
        for (x, (d, &value)) in dst.iter_mut().zip(luma).enumerate() {
            *d = self.convert(i32::from(value), i32::from(u[x / 2]), i32::from(v[x / 2]));
        }
        Ok(())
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
