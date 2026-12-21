// SPDX-License-Identifier: LGPL-2.1-or-later
//! 光敏滤镜只保留上次实际输出画面和各帧的网格差异，避免重复分配整段历史帧。
use super::*;
use std::collections::VecDeque;

type Grid = [[u16; 3]; 64];
pub(crate) struct Photo {
    frames: usize,
    threshold: i64,
    skip: usize,
    bypass: bool,
    blend: f32,
    history: VecDeque<i64>,
    prior: Grid,
    previous: Option<Image>,
}
fn grid(img: &Image, skip: usize) -> Grid {
    let (w, h) = img.size;
    let mut cells = [[0u16; 3]; 64];
    for (i, cell) in cells.iter_mut().enumerate() {
        let (x, y) = (i % 8, i / 8);
        let (l, r, a, b) = (x * w / 8, (x + 1) * w / 8, y * h / 8, (y + 1) * h / 8);
        let n = (r - l).div_ceil(skip) * (b - a).div_ceil(skip);
        if n == 0 {
            continue;
        }
        for (v, p) in cell.iter_mut().zip(&img.planes) {
            let mut sum = 0u64;
            for row in (a..b).step_by(skip) {
                for col in (l..r).step_by(skip) {
                    sum += u64::from(p[row * w + col]);
                }
            }
            *v = (sum / n as u64) as u16;
        }
    }
    cells
}
fn diff(a: &Grid, b: &Grid) -> i64 {
    a.iter()
        .flatten()
        .zip(b.iter().flatten())
        .map(|(&v, &w)| i64::from(v.abs_diff(w)))
        .sum()
}
impl Photo {
    pub fn parse(opts: &str) -> Result<Self> {
        let (mut frames, mut threshold, mut skip, mut bypass, mut blend) =
            (30, 1f32, 1, false, 1f32);
        for (k, v) in fields(opts, &["frames", "threshold", "skip", "bypass", "blend"]) {
            match k {
                "frames" | "f" => frames = v.parse()?,
                "threshold" | "t" => threshold = v.parse()?,
                "skip" => skip = v.parse()?,
                "bypass" => bypass = boolean(v)?,
                "blend" => blend = v.parse()?,
                _ => return Err("光敏滤镜选项无效".into()),
            }
        }
        if !(2..=240).contains(&frames)
            || !(1..=1024).contains(&skip)
            || !(0.1..=f32::MAX).contains(&threshold)
            || !(0.0..=1.0).contains(&blend)
        {
            return Err("光敏滤镜参数越界".into());
        }
        Ok(Self {
            frames,
            threshold: (512.0 * threshold) as i64,
            skip,
            bypass,
            blend,
            history: VecDeque::new(),
            prior: [[0; 3]; 64],
            previous: None,
        })
    }
    pub fn run(&mut self, mut img: Image, tags: &mut Tags) -> Result<Image> {
        if !matches!(img.fmt.name(), "rgb24" | "bgr24") {
            return Err("光敏滤镜需要 RGB24 或 BGR24".into());
        }
        let count = self.history.len() as i64;
        let limit = if count == 0 {
            i64::from(i32::MAX)
        } else {
            self.threshold.saturating_mul(count)
        };
        let history = self
            .history
            .iter()
            .enumerate()
            .map(|(i, v)| i as i64 * v)
            .sum::<i64>()
            / count.max(1);
        let mut cells = grid(&img, self.skip);
        let mut delta = diff(&cells, &self.prior);
        let total = history + delta;
        let mut factor = 1.0;
        if let Some(prev) = &self.previous
            && total >= limit
            && !self.bypass
        {
            if prev.size != img.size {
                return Err("光敏滤镜输入尺寸发生变化".into());
            }
            factor = (limit - history) as f32 / delta.max(1) as f32 * self.blend;
            if factor <= 0.0 {
                img = prev.clone();
                cells = self.prior;
                delta = 0;
            } else {
                let weight = (factor * 256.0) as u32;
                for (a, b) in img.planes.iter_mut().zip(&prev.planes) {
                    for (v, &u) in a.iter_mut().zip(b) {
                        *v = ((u32::from(*v) * weight + u32::from(u) * (256 - weight)) >> 8) as u16;
                    }
                }
                cells = grid(&img, self.skip);
                delta = diff(&cells, &self.prior);
            }
        }
        self.prior = cells;
        self.previous = Some(img.clone());
        if self.history.len() == self.frames {
            self.history.pop_front();
        }
        self.history.push_back(delta);
        for (k, n) in [
            ("badness", total),
            ("fixed-badness", history + delta),
            ("frame-badness", delta),
        ] {
            tags.push((
                format!("lavfi.photosensitivity.{k}"),
                format!("{:.6}", n as f32 / limit as f32),
            ));
        }
        tags.push((
            "lavfi.photosensitivity.factor".into(),
            format!("{factor:.6}"),
        ));
        Ok(img)
    }
}
