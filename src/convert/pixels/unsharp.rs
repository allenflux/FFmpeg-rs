// SPDX-License-Identifier: LGPL-2.1-or-later
//! 可分离二项式核。垂直方向按行滚动，额外内存仅与行宽和核高相关。
use super::*;
use effects::{args, number};

#[derive(Default)]
struct Mask {
    horizontal: Vec<i64>,
    vertical: Vec<i64>,
    amount: i64,
}
pub(crate) struct Unsharp([Mask; 3]);

fn binomial(n: usize) -> Vec<i64> {
    let mut weights = vec![1];
    for i in 1..n {
        weights.push(weights[i - 1] * (n - i) as i64 / i as i64);
    }
    weights
}
impl Unsharp {
    pub fn parse(opts: &str) -> Result<Self> {
        let a = args(
            opts,
            [
                "luma_msize_x|lx",
                "luma_msize_y|ly",
                "luma_amount|la",
                "chroma_msize_x|cx",
                "chroma_msize_y|cy",
                "chroma_amount|ca",
                "alpha_msize_x|ax",
                "alpha_msize_y|ay",
                "alpha_amount|aa",
            ],
            ["5", "5", "1", "5", "5", "0", "5", "5", "0"],
        )?;
        let mut masks: [Mask; 3] = Default::default();
        for (mask, v) in masks.iter_mut().zip(a.as_chunks::<3>().0) {
            let w = number(v[0], 3usize, 23)?;
            let h = number(v[1], 3usize, 23)?;
            if w.is_multiple_of(2) || h.is_multiple_of(2) || w + h - 2 > 25 {
                return Err("锐化矩阵必须为奇数且总移位量不超过 25".into());
            }
            mask.horizontal = binomial(w);
            mask.vertical = binomial(h);
            mask.amount = (number(v[2], -2f32, 5.)? * 65536.) as i64;
        }
        Ok(Self(masks))
    }
    pub fn apply(&self, image: &mut Image) -> Result<()> {
        let max = (1i64 << image.fmt.depth()) - 1;
        for (i, p) in image
            .planes
            .iter_mut()
            .take(image.fmt.0.count as usize)
            .enumerate()
        {
            let mask = &self.0[[0, 1, 1, 2][i]];
            if mask.amount == 0 {
                continue;
            }
            let (w, h) = image.fmt.dims(image.size, i);
            let rows = mask.vertical.len();
            let cols = mask.horizontal.len();
            if w > crate::limits::memory_bytes() / 64 / rows {
                return Err("锐化行缓存超出预算".into());
            }
            let mut ring = vec![0i64; w * rows];
            let bits = rows + cols - 2;
            let rounding = 1i64 << (bits - 1);
            let mut filled = 0;
            for y in 0..h {
                // 截断窗口的两端使用最接近的边界像素。
                while filled <= (y + rows / 2).min(h - 1) {
                    let row = &p[filled * w..(filled + 1) * w];
                    let base = (filled % rows) * w;
                    for x in 0..w {
                        ring[base + x] = mask
                            .horizontal
                            .iter()
                            .enumerate()
                            .map(|(j, c)| {
                                c * i64::from(row[(x + j).saturating_sub(cols / 2).min(w - 1)])
                            })
                            .sum();
                    }
                    filled += 1;
                }
                for x in 0..w {
                    let sum = mask
                        .vertical
                        .iter()
                        .enumerate()
                        .map(|(i, c)| {
                            c * ring[((y + i).saturating_sub(rows / 2).min(h - 1) % rows) * w + x]
                        })
                        .sum::<i64>();
                    let blurred = (sum + rounding) >> bits;
                    let original = i64::from(p[y * w + x]);
                    p[y * w + x] = (original + (((original - blurred) * mask.amount) >> 16))
                        .clamp(0, max) as u16;
                }
            }
        }
        Ok(())
    }
}
