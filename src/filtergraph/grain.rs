// SPDX-License-Identifier: LGPL-2.1-or-later
//! 移植 libavfilter/vf_removegrain.c。CLI 和滤镜图共用 3×3 邻域算法。
//! 每个图像平面仅暂存两行原始采样，输出不能反过来影响后续邻域。
use super::Result;

#[derive(Clone, Copy)]
pub(crate) struct Grain {
    modes: [u8; 4],
    skip: [bool; 2],
}

impl Grain {
    pub(crate) fn parse(args: &str) -> Result<Self> {
        let mut modes = [0; 4];
        for (position, field) in args.split(':').filter(|s| !s.is_empty()).enumerate() {
            let (i, value) = match field.split_once('=') {
                Some((key, v)) => (
                    key.strip_prefix('m')
                        .ok_or("removegrain 未知参数")?
                        .parse::<usize>()?,
                    v,
                ),
                None => (position, field),
            };
            *modes.get_mut(i).ok_or("removegrain 平面编号超限")? = value
                .parse::<u8>()
                .ok()
                .filter(|&v| v <= 24)
                .ok_or("removegrain 模式必须在 0..24")?;
        }
        // 原版 skip_even 和 skip_odd 作用于整个滤镜，所有平面共享。
        let skip = [
            modes.iter().any(|v| matches!(v, 14 | 16)),
            modes.iter().any(|v| matches!(v, 13 | 15)),
        ];
        Ok(Self { modes, skip })
    }
    pub(crate) fn plane<T: Copy + Into<i32> + From<u8>>(
        &self,
        n: usize,
        data: &mut [T],
        w: usize,
        h: usize,
        stride: usize,
    ) -> Result<()> {
        let mode = *self.modes.get(n).ok_or("无效的去噪平面")?;
        if mode == 0 || w < 3 || h < 3 {
            return Ok(());
        }
        if stride < w || stride.checked_mul(h).is_none_or(|len| len > data.len()) {
            return Err("去噪平面尺寸错误".into());
        }
        let mut prev = data[..w].to_vec();
        let mut row = prev.clone();
        for y in 1..h - 1 {
            let (top, bottom) = data.split_at_mut((y + 1) * stride);
            let out = &mut top[y * stride..][..w];
            row.copy_from_slice(out);
            if !self.skip[y & 1] {
                for x in 1..w - 1 {
                    let neighbors = [
                        prev[x - 1],
                        prev[x],
                        prev[x + 1],
                        row[x - 1],
                        row[x + 1],
                        bottom[x - 1],
                        bottom[x],
                        bottom[x + 1],
                    ]
                    .map(Into::into);
                    out[x] = T::from(sample(mode, row[x].into(), neighbors) as u8);
                }
            }
            std::mem::swap(&mut prev, &mut row);
        }
        Ok(())
    }
}

fn sample(mode: u8, c: i32, mut p: [i32; 8]) -> i32 {
    // 候选值相等时依次优先水平方向、竖直方向、右上斜线、左上斜线。
    let axes =
        [(p[3], p[4]), (p[1], p[6]), (p[2], p[5]), (p[0], p[7])].map(|(a, b)| (a.min(b), a.max(b)));
    match mode {
        1..=4 => {
            p.sort_unstable();
            let i = (mode - 1) as usize;
            c.clamp(p[i], p[7 - i])
        }
        5..=9 | 18 => {
            let mut best = (i32::MAX, c);
            for (lo, hi) in axes {
                let v = c.clamp(lo, hi);
                let distance = (v - c).abs();
                let span = hi - lo;
                let cost = match mode {
                    5 => distance,
                    6 => 2 * distance + span,
                    7 => distance + span,
                    8 => distance + 2 * span,
                    9 => span,
                    _ => (c - lo).abs().max((c - hi).abs()),
                };
                if cost < best.0 {
                    best = (cost, v);
                }
            }
            best.1
        }
        10 => [6, 7, 5, 1, 2, 0, 4, 3]
            .into_iter()
            .map(|i| p[i])
            .min_by_key(|v| (v - c).abs())
            .unwrap_or(c),
        11 | 12 => (p.iter().sum::<i32>() + p[1] + p[3] + p[4] + p[6] + 4 * c + 8) >> 4,
        13..=16 => {
            let (lo, hi) = axes[1..]
                .iter()
                .copied()
                .min_by_key(|&(a, b)| b - a)
                .unwrap_or((c, c));
            if mode <= 14 {
                (lo + hi + 1) >> 1
            } else {
                let mean = (2 * (p[1] + p[6]) + p[0] + p[2] + p[5] + p[7] + 4) >> 3;
                mean.clamp(lo, hi)
            }
        }
        17 => {
            let (a, b) = axes
                .into_iter()
                .fold((0, 255), |(a, b), (lo, hi)| (a.max(lo), b.min(hi)));
            c.clamp(a.min(b), a.max(b))
        }
        19 => (p.iter().sum::<i32>() + 4) >> 3,
        20 => (p.iter().sum::<i32>() + c + 4) / 9,
        21 | 22 => {
            let mut lower = 255;
            let mut upper = 0;
            for (a, b) in axes {
                lower = lower.min((a + b + i32::from(mode == 22)) >> 1);
                upper = upper.max((a + b + 1) >> 1);
            }
            c.clamp(lower, upper)
        }
        23 | 24 => {
            let mut up = 0;
            let mut down = 0;
            for (lo, hi) in axes {
                let adjust = |d: i32| d.min(hi - lo - if mode == 24 { d } else { 0 });
                up = up.max(adjust(c - hi));
                down = down.max(adjust(lo - c));
            }
            c - up + down
        }
        _ => c,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn edge_and_stride() -> Result<()> {
        let grain = Grain::parse("m0=1:m1=0")?;
        let mut data = [5u8, 5, 5, 101, 5, 250, 5, 102, 5, 5, 5, 103];
        grain.plane(0, &mut data, 3, 3, 4)?;
        assert_eq!(data, [5, 5, 5, 101, 5, 5, 5, 102, 5, 5, 5, 103]);
        assert!(grain.plane(0, &mut data, 3, 4, 4).is_err());
        assert!(Grain::parse("m4=1").is_err());
        assert!(Grain::parse("m0=25").is_err());
        Ok(())
    }
    #[test]
    fn tie_order_and_interlacing() -> Result<()> {
        assert_eq!(sample(10, 10, [8, 8, 8, 8, 8, 8, 12, 8]), 12);
        let mut data = [7u8; 12];
        data[4] = 100;
        data[7] = 100;
        Grain::parse("13")?.plane(0, &mut data, 3, 4, 3)?;
        assert_eq!((data[4], data[7]), (100, 7));
        Ok(())
    }
}
