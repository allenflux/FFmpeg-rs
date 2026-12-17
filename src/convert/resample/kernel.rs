// SPDX-License-Identifier: LGPL-2.1-or-later
//! 兼容 swresample 默认的 Kaiser 窗多相滤波器。整数相位避免连续小包的累计漂移。
use super::*;

pub(super) struct Kernel {
    single: bool,
    taps: usize,
    phases: usize,
    coeff: Vec<f64>,
    channels: usize,
    history: Vec<f64>,
    step: i128,
    unit: i128,
    pos: i128,
    adjusted: i128,
    remaining: i32,
}
const SCALE: i128 = 1 << 24;

// 在默认 beta=9 的有限输入区间内使用 I0 的级数。
fn bessel(x: f64) -> f64 {
    let (mut y, mut term) = (1., 1.);
    for n in 1..=32 {
        term *= x * x / (4. * f64::from(n * n));
        y += term;
        if term < 1e-16 * y {
            break;
        }
    }
    y
}
impl Kernel {
    pub(super) fn new(a: Format, b: Format) -> Result<Self, i32> {
        let factor = (f64::from(b.rate) * 0.97 / f64::from(a.rate)).min(1.);
        let taps = 2 * (16. / factor).ceil() as usize;
        let exact = b.rate as usize / crate::av_gcd(a.rate.into(), b.rate.into()).max(1) as usize;
        let phases = if exact == 1 { 1024 } else { exact.min(1024) };
        let size = taps * (phases + 1);
        if size > crate::limits::memory_bytes() / 64 {
            return Err(ENOMEM);
        }
        let mut coeff = Vec::new();
        coeff.try_reserve_exact(size).map_err(|_| ENOMEM)?;
        let mut norm = 0.;
        for p in 0..=phases {
            for j in 0..taps {
                let distance = j as f64 + 1. - (taps / 2) as f64 - p as f64 / phases as f64;
                let x = std::f64::consts::PI * distance * factor;
                let sample = if x == 0. { 1. } else { x.sin() / x };
                let r = distance * 2. / taps as f64;
                let value = sample * bessel(9. * (1. - r * r).max(0.).sqrt());
                if p == 0 {
                    norm += value
                }
                coeff.push(value)
            }
        }
        for c in &mut coeff {
            *c /= norm
        }
        let step = i128::from(a.rate) * SCALE;
        Ok(Self {
            single: a.width() <= 4,
            taps,
            phases,
            coeff,
            channels: b.channels,
            history: Vec::new(),
            step,
            unit: i128::from(b.rate) * SCALE,
            pos: 0,
            adjusted: step,
            remaining: 0,
        })
    }
    pub(super) fn compensate(&mut self, delta: i32, distance: i32) {
        self.remaining = distance;
        self.adjusted = self.step - self.step * i128::from(delta) / i128::from(distance.max(1))
    }
    pub(super) fn estimate(&self, n: i32) -> i128 {
        let end = ((self.history.len() / self.channels) as i128 + i128::from(n)) * self.unit;
        let left = (end - self.pos).max(0);
        let stride = if self.remaining > 0 {
            self.step.min(self.adjusted)
        } else {
            self.step
        };
        (left + stride - 1) / stride
    }
    pub(super) fn delay(&self) -> i128 {
        (((self.history.len() / self.channels) as i128 * self.unit - self.pos) + SCALE / 2) / SCALE
    }
    pub(super) fn run(
        &mut self,
        input: &[f64],
        flush: bool,
        limit: usize,
        mut write: impl FnMut(usize, f64),
    ) -> Result<usize, i32> {
        let ch = self.channels;
        let half = self.taps / 2;
        self.history.try_reserve(input.len()).map_err(|_| ENOMEM)?;
        self.history.extend_from_slice(input);
        let len = self.history.len() / ch;
        if len == 0 || !flush && self.pos == 0 && len <= self.taps {
            return Ok(0);
        }
        // 末尾只反射原版实际缓存的一半。极短输入在补齐后也必须满足首包的预热长度。
        let buffered = if self.pos == 0 {
            len
        } else {
            (len + half - 1).saturating_sub((self.pos / self.unit) as usize)
        };
        let reflected = if flush {
            buffered.min(self.taps).div_ceil(2)
        } else {
            0
        };
        if self.pos == 0 && len + reflected <= self.taps {
            return Ok(0);
        }
        let end = (len + reflected).saturating_sub(half) as i128 * self.unit;
        let mut written = 0;
        let grouped = self.taps & !7;
        while self.pos < end {
            if written + ch > limit {
                return Err(EINVAL);
            }
            let idx = (self.pos / self.unit) as isize;
            let phase = (self.pos % self.unit) * self.phases as i128;
            let base = (phase / self.unit) as usize * self.taps;
            let frac = (phase % self.unit) as f64 / self.unit as f64;
            let mut sums = [0.; 8];
            let mut lanes = [[0.0f32; 8]; 4];
            for k in 0..self.taps {
                let sample = (idx + k as isize + 1 - half as isize).unsigned_abs();
                let sample = if sample >= len {
                    (2 * len - 1).saturating_sub(sample)
                } else {
                    sample
                };
                let mut weight = self.coeff[base + k];
                if frac != 0. {
                    weight += frac * (self.coeff[base + k + self.taps] - weight)
                }
                let frame = &self.history[sample * ch..(sample + 1) * ch];
                if self.single {
                    // 浮点路径保留每个乘加步骤的单精度舍入和四路累加顺序。
                    if k == grouped {
                        for i in 0..ch {
                            lanes[0][i] = (lanes[0][i] + lanes[1][i]) + (lanes[2][i] + lanes[3][i]);
                        }
                    }
                    let lane = if k < grouped { k & 3 } else { 0 };
                    for (sum, value) in lanes[lane].iter_mut().zip(frame) {
                        *sum = (weight as f32).mul_add(*value as f32, *sum)
                    }
                } else {
                    for (sum, value) in sums.iter_mut().zip(frame) {
                        *sum += weight * value
                    }
                }
            }
            for (i, &v) in sums[..ch].iter().enumerate() {
                let v = if self.single && grouped < self.taps {
                    f64::from(lanes[0][i])
                } else if self.single {
                    f64::from((lanes[0][i] + lanes[1][i]) + (lanes[2][i] + lanes[3][i]))
                } else {
                    v
                };
                write(written, v);
                written += 1
            }
            if self.remaining > 0 {
                self.pos += self.adjusted;
                self.remaining -= 1
            } else {
                self.pos += self.step
            }
        }
        let consumed = ((self.pos / self.unit) as usize)
            .saturating_sub(half)
            .min(len);
        self.history.drain(..consumed * ch);
        self.pos -= consumed as i128 * self.unit;
        Ok(written)
    }
}
