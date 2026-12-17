// SPDX-License-Identifier: LGPL-2.1-or-later
//! 奇数高度时不能走按行对输出的无缩放内核。按照 9.1.git 的 initFilter
//! 计算色度位置和双三次权重，水平保留 7 位小数，垂直结果交给两种 RGB 内核。
use super::{EINVAL, ENOMEM};

const TAPS: usize = 5;
const ONE: i64 = 1 << 30;
const C: i64 = (3 << 24) / 5;
const CUTOFF: i64 = (1 << 54) / 500;

// 双三次插值的默认参数 B=0、C=0.6。乘法顺序保留原版的两次 Q30 截断。
fn cubic(distance: i64) -> i64 {
    let d = distance << 13;
    if d >= 2 * ONE {
        return 0;
    }
    let square = (d * d) >> 30;
    let cube = (square * d) >> 30;
    if d < ONE {
        ((12 << 24) - 6 * C) * cube + (6 * C - (18 << 24)) * square + (6 << 54)
    } else {
        6 * C * (-cube + 5 * square - 8 * d + 4 * ONE)
    }
}

#[derive(Default)]
struct Raw {
    first: i64,
    weights: [i64; TAPS],
}

#[derive(Default)]
struct Kernel {
    first: usize,
    weights: [i16; TAPS],
    len: usize,
}

impl Kernel {
    fn taps(&self) -> impl Iterator<Item = (usize, i32)> + '_ {
        self.weights[..self.len]
            .iter()
            .enumerate()
            .map(|(i, &weight)| (self.first + i, i32::from(weight)))
    }
}

struct Axis {
    kernels: Vec<Kernel>,
    size: usize,
}

impl Axis {
    fn new(src: usize, dst: usize, siting: i64, horizontal: bool, simd: bool) -> Result<Self, i32> {
        // 输入和输出已按图像上限检查，轴上只会有恒等采样或放大。
        let step = (((src as i64) << 16) + (dst / 2) as i64) / dst as i64;
        let identity = step == (1 << 16) && siting == 128;
        let count = if identity {
            1
        } else {
            src.saturating_sub(2).clamp(1, TAPS)
        };
        let mut raw = Vec::new();
        raw.try_reserve_exact(dst).map_err(|_| ENOMEM)?;
        let mut required = 1;
        let mut next = i64::MAX;
        // 从末端向前裁去接近零的系数，同时保持各采样窗口的起点单调。
        for i in (0..dst).rev() {
            let center = (2 * i as i64 + 1) * step - (siting << 9);
            let mut row = Raw {
                first: (center - ((count as i64 - 2) << 16)) / (1 << 17),
                ..Raw::default()
            };
            for (j, v) in row.weights[..count].iter_mut().enumerate() {
                *v = cubic((((row.first + j as i64) << 17) - center).abs());
            }
            let mut removed = 0;
            for _ in 0..count {
                removed += row.weights[0].abs();
                if removed > CUTOFF || row.first >= next {
                    break;
                }
                row.weights.copy_within(1.., 0);
                row.weights[TAPS - 1] = 0;
                row.first += 1;
            }
            next = row.first;
            removed = 0;
            for j in (1..count).rev() {
                removed += row.weights[j].abs();
                if removed > CUTOFF {
                    required = required.max(j + 1);
                    break;
                }
            }
            raw.push(row);
        }
        // 向量路径的水平和垂直系数分别补齐到 4 和 2；单行垂直核无需填充。
        let alignment = if !simd {
            1
        } else if horizontal {
            4
        } else if required == 1 {
            1
        } else {
            2
        };
        let size = usize::min(required, src).next_multiple_of(alignment);
        let scale: i64 = if horizontal { 1 << 14 } else { 1 << 12 };
        let mut kernels = Vec::new();
        kernels.try_reserve_exact(dst).map_err(|_| ENOMEM)?;
        for row in raw.into_iter().rev() {
            let start = row.first.clamp(0, src as i64 - 1);
            let mut folded = [0i64; TAPS];
            // 越界抽头的权重并入最近的边界像素，先合并再量化。
            for (i, weight) in row.weights.into_iter().take(size).enumerate() {
                let pos = (row.first + i as i64).clamp(0, src as i64 - 1);
                folded[(pos - start) as usize] += weight;
            }
            let mut k = Kernel {
                first: start as usize,
                ..Kernel::default()
            };
            let norm = ((folded.iter().sum::<i64>() + scale / 2) / scale).max(1);
            let mut error = 0;
            for (j, weight) in folded.into_iter().take(src - k.first).enumerate() {
                let v = weight + error;
                let fixed = (v + v.signum() * (norm / 2)) / norm;
                k.weights[j] = i16::try_from(fixed).map_err(|_| EINVAL)?;
                error = v - fixed * norm;
                if fixed != 0 {
                    k.len = j + 1;
                }
            }
            kernels.push(k);
        }
        Ok(Self { kernels, size })
    }
}

pub(super) struct Chroma {
    x: Axis,
    y: Axis,
    full: bool,
    // 双三次核最多同时使用五行。缓存复用已算过的色度行，避免整帧暂存。
    rows: Vec<[i16; 2]>,
    indices: [usize; TAPS],
}

impl Chroma {
    pub(super) fn new(w: usize, h: usize, location: i32) -> Result<Self, i32> {
        if w == 0 || h == 0 {
            return Err(EINVAL);
        }
        let full = !w.is_multiple_of(2);
        let columns = if full { w } else { w / 2 };
        let bytes = columns
            .saturating_add(h)
            .saturating_mul(size_of::<Raw>() + size_of::<Kernel>())
            .saturating_add(columns.saturating_mul(TAPS * size_of::<[i16; 2]>()));
        if bytes > crate::limits::memory_bytes() / 8 {
            return Err(ENOMEM);
        }
        let flags = crate::number::av_get_cpu_flags();
        let simd = (cfg!(target_arch = "aarch64") && flags & (1 << 5) != 0)
            || (cfg!(target_arch = "x86_64") && flags & 1 != 0);
        // get_local_pos 将位置从亮度网格的 1/256 转入色度网格，未指定时取中心。
        let x_pos = if matches!(location, 1 | 3 | 5) {
            64
        } else {
            128
        };
        let y_pos = match location {
            3 | 4 => 64,
            5 | 6 => 192,
            _ => 128,
        };
        let x = Axis::new(w.div_ceil(2), columns, x_pos, true, simd)?;
        let y = Axis::new(h.div_ceil(2), h, y_pos, false, simd)?;
        let mut rows = Vec::new();
        rows.try_reserve_exact(columns * TAPS).map_err(|_| ENOMEM)?;
        rows.resize(columns * TAPS, [0, 0]);
        Ok(Self {
            x,
            y,
            full,
            rows,
            indices: [usize::MAX; TAPS],
        })
    }

    pub(super) fn row(
        &mut self,
        src: &super::Source<'_>,
        y: usize,
        mut store: impl FnMut(usize, i32, i32),
    ) {
        let width = self.x.kernels.len();
        let vertical = &self.y.kernels[y];
        for (sy, _) in vertical.taps() {
            let slot = sy % TAPS;
            if self.indices[slot] == sy {
                continue;
            }
            let u = src.row(1, sy);
            let v = src.row(2, sy);
            let out = &mut self.rows[slot * width..(slot + 1) * width];
            for (k, uv) in self.x.kernels.iter().zip(out) {
                let (mut a, mut b) = (0, 0);
                for (sx, coeff) in k.taps() {
                    a += i32::from(u[sx]) * coeff;
                    b += i32::from(v[sx]) * coeff;
                }
                *uv = [(a >> 7).min(32767) as i16, (b >> 7).min(32767) as i16];
            }
            self.indices[slot] = sy;
        }
        // vscale.c 在两抽头线性组合且权重非负时使用 yuv2rgb_full_1，
        // 该专用路径直接截断。通用 yuv2rgb_full_X 先加半个量化单位。
        let pair = self.y.size == 2
            && vertical.weights.iter().all(|&v| v >= 0)
            && vertical.weights.iter().map(|&v| i32::from(v)).sum::<i32>() == 4096;
        let sample = |sum: i32| {
            if self.full {
                (sum + if pair { 0 } else { 512 } - (128 << 19)) >> 10
            } else {
                ((sum + (1 << 18)) >> 19).clamp(0, 255)
            }
        };
        for x in 0..width {
            let (mut a, mut b) = (0, 0);
            for (sy, coeff) in vertical.taps() {
                let [u, v] = self.rows[(sy % TAPS) * width + x];
                a += i32::from(u) * coeff;
                b += i32::from(v) * coeff;
            }
            store(x, sample(a), sample(b));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn chroma_bounds_and_normalization() {
        assert!(matches!(Chroma::new(0, 1, 1), Err(EINVAL)));
        assert!(matches!(Chroma::new(1, usize::MAX, 1), Err(ENOMEM)));
        // 首行、末行和极小尺寸特别容易把非零权重落在边界外。
        for size in (1usize..=65).chain([127, 255, 769, 1919, 4095]) {
            for siting in [64, 128, 192] {
                for simd in [true, false] {
                    for horizontal in [true, false] {
                        let axis =
                            Axis::new(size.div_ceil(2), size, siting, horizontal, simd).unwrap();
                        for k in axis.kernels {
                            assert!(k.taps().all(|(p, _)| p < size.div_ceil(2)));
                            assert_eq!(
                                k.taps().map(|(_, v)| v).sum::<i32>(),
                                if horizontal { 1 << 14 } else { 1 << 12 }
                            );
                        }
                    }
                }
            }
        }
    }
}
