// SPDX-License-Identifier: LGPL-2.1-or-later
//! 兼容 swresample 默认的 Kaiser 窗多相滤波器。整数相位避免连续小包的累计漂移。
use super::*;

// 系数、历史样本和输入工作区共用进程级 av_malloc 配额。扩容时先为整个新块
// 预留额度，即使多个图在不同线程初始化，临时峰值也不能绕过检查。
#[derive(Default)]
pub(super) struct Samples {
    data: *mut f64,
    len: usize,
    capacity: usize,
}

// SAFETY: 仅在持有独占所有权时移动分配，所有写操作都要求独占借用。
unsafe impl Send for Samples {}
// SAFETY: 共享借用只暴露不可变切片，分配器自身支持并发。
unsafe impl Sync for Samples {}

impl Drop for Samples {
    fn drop(&mut self) {
        // SAFETY: data 为空，或为本实例独占并由 av_realloc 创建的有效分配。
        unsafe { av_free(self.data.cast()) };
    }
}

impl std::ops::Deref for Samples {
    type Target = [f64];
    fn deref(&self) -> &[f64] {
        if self.len == 0 {
            return &[];
        }
        // SAFETY: resize 仅在新范围初始化完成后才公布长度。
        unsafe { std::slice::from_raw_parts(self.data, self.len) }
    }
}
impl std::ops::DerefMut for Samples {
    fn deref_mut(&mut self) -> &mut [f64] {
        if self.len == 0 {
            return &mut [];
        }
        // SAFETY: 当前借用独占所有已初始化的元素，期间无法扩容或释放。
        unsafe { std::slice::from_raw_parts_mut(self.data, self.len) }
    }
}
impl Samples {
    pub(super) fn new(n: usize) -> Result<Self, i32> {
        let mut samples = Self::default();
        samples.resize(n)?;
        Ok(samples)
    }

    fn resize(&mut self, n: usize) -> Result<(), i32> {
        if n > self.capacity {
            let bytes = n.checked_mul(size_of::<f64>()).ok_or(ENOMEM)?;
            // SAFETY: 仅扩展由本实例独占的对齐内存，失败时旧指针仍然有效。
            let p = unsafe { crate::avutil::av_realloc(self.data.cast(), bytes) };
            if p.is_null() {
                return Err(ENOMEM);
            }
            self.data = p.cast();
            self.capacity = n;
        }
        if n > self.len {
            // SAFETY: 已检查容量且长度递增，只初始化新增部分。全零表示 0.0。
            unsafe { self.data.add(self.len).write_bytes(0, n - self.len) };
        }
        self.len = n;
        Ok(())
    }
}

pub(super) struct Kernel {
    single: bool,
    linear: bool,
    fixed: Option<u32>,
    taps: usize,
    phases: usize,
    coeff: Samples,
    channels: usize,
    history: Samples,
    step: i128,
    unit: i128,
    pos: i128,
    adjusted: i128,
    remaining: i32,
    rate: i128,
}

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
        Self::configured(a, b, None, true, true, ResampleOptions::default())
    }
    pub(super) fn configured(
        a: Format,
        b: Format,
        internal: Option<i32>,
        exact: bool,
        linear: bool,
        options: ResampleOptions,
    ) -> Result<Self, i32> {
        let (single, fixed) = match internal {
            None => (a.width() <= 4, None),
            Some(6) => (false, Some(15)),
            Some(7) => (false, Some(30)),
            Some(8) => (true, None),
            Some(9) => (false, None),
            _ => return Err(EINVAL),
        };
        let factor = (f64::from(b.rate) * 0.97 / f64::from(a.rate)).min(1.);
        let n = (f64::from(options.filter_size) / factor).ceil() as usize;
        let taps = if n <= 1 { 1 } else { n.next_multiple_of(2) };
        let reduced = b.rate as usize / crate::av_gcd(a.rate.into(), b.rate.into()).max(1) as usize;
        let max = 1usize.checked_shl(options.phase_shift).ok_or(EINVAL)?;
        let phases = if exact && reduced <= max {
            if options.async_limit > 1. {
                max / reduced * reduced
            } else {
                reduced
            }
        } else {
            max
        };
        let size = taps.checked_mul(phases + 1).ok_or(ENOMEM)?;
        if size > crate::limits::memory_bytes() / 64 {
            return Err(ENOMEM);
        }
        let mut coeff = Samples::new(size)?;
        let mut norm = 0.;
        for p in 0..=phases {
            for j in 0..taps {
                let distance = j as f64 - ((taps - 1) / 2) as f64 - p as f64 / phases as f64;
                let x = std::f64::consts::PI * distance * factor;
                let sample = if x == 0. { 1. } else { x.sin() / x };
                let r = distance * 2. / taps as f64;
                let value = sample * bessel(9. * (1. - r * r).max(0.).sqrt());
                if p == 0 {
                    norm += value
                }
                coeff[p * taps + j] = value;
            }
        }
        for c in coeff.iter_mut() {
            *c = match fixed {
                Some(15) => f64::from(((*c * 32768. / norm) as f32).round_ties_even() as i16),
                Some(30) => f64::from((*c * 1073741824. / norm).round_ties_even() as i32),
                _ => *c / norm,
            };
        }
        // 相邻相位插值最后一行相当于零相位向右平移一个采样。
        let last = phases * taps;
        coeff.copy_within(0..taps - 1, last + 1);
        coeff[last] = if taps.is_multiple_of(8) {
            coeff[taps - 1]
        } else {
            0.
        };
        // 原版在相位坐标系中把步长约分并放大，补偿量按整步截断。
        let scaled = i64::from(a.rate) * phases as i64;
        let div = crate::av_gcd(i64::from(b.rate), scaled);
        let mut step = i128::from(scaled / div);
        let mut frac = i128::from(i64::from(b.rate) / div);
        while step < (1 << 20) && frac < (1 << 20) {
            step *= 2;
            frac *= 2;
        }
        Ok(Self {
            single,
            fixed,
            linear,
            taps,
            phases,
            coeff,
            channels: b.channels,
            history: Samples::default(),
            step,
            unit: frac * phases as i128,
            rate: i128::from(b.rate),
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
        (((self.history.len() / self.channels) as i128 * self.unit - self.pos) * self.rate
            + self.unit / 2)
            / self.unit
    }

    // 原版定点路径先将输入量化，再对两相位卷积和插值，最后统一右移和饱和。
    // 使用更宽的累加器以免极端输入或超长滤波器在调试构建中溢出。
    fn convolve_fixed(&self, idx: isize, phase: i128, shift: u32) -> [f64; 8] {
        let base = (phase / self.unit) as usize * self.taps;
        let frac = if self.linear { phase % self.unit } else { 0 };
        let len = self.history.len() / self.channels;
        let amplitude = if shift == 15 {
            32768_i64
        } else {
            2147483648_i64
        };
        let mut a = [1_i128 << (shift - 1); 8];
        let mut b = a;
        for k in 0..self.taps {
            let pos = (idx + k as isize + 1 - (self.taps / 2) as isize).unsigned_abs();
            let pos = if pos >= len {
                (2 * len - 1).saturating_sub(pos)
            } else {
                pos
            };
            let offset = pos * self.channels;
            let ca = self.coeff[base + k] as i128;
            let cb = self.coeff[base + k + self.taps] as i128;
            for j in 0..self.channels {
                let value = (self.history[offset + j] * amplitude as f64).round_ties_even() as i64;
                let x = i128::from(value.clamp(-amplitude, amplitude - 1));
                a[j] += x * ca;
                if frac != 0 {
                    b[j] += x * cb;
                }
            }
        }
        let mut result = [0.; 8];
        for i in 0..self.channels {
            let x = a[i] + (b[i] - a[i]) * frac / self.unit;
            result[i] = (x >> shift).clamp(-i128::from(amplitude), i128::from(amplitude - 1))
                as f64
                / amplitude as f64;
        }
        result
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
        let old = self.history.len();
        self.history
            .resize(old.checked_add(input.len()).ok_or(ENOMEM)?)?;
        self.history[old..].copy_from_slice(input);
        let len = self.history.len() / ch;
        if len == 0 || self.taps > 1 && !flush && self.pos == 0 && len <= self.taps {
            return Ok(0);
        }
        // 末尾只反射原版实际缓存的一半。极短输入在补齐后也必须满足首包的预热长度。
        let buffered = if self.pos == 0 {
            len
        } else {
            (len + half).saturating_sub(1 + (self.pos / self.unit) as usize)
        };
        let reflected = if flush && self.taps > 1 {
            buffered.min(self.taps).div_ceil(2)
        } else {
            0
        };
        if self.taps > 1 && self.pos == 0 && len + reflected <= self.taps {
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
            let frac = if self.linear {
                (phase % self.unit) as f64 / self.unit as f64
            } else {
                0.
            };
            if self.taps == 1 {
                // 单抽头无历史窗口，直接取当前采样，防止读到输入末尾之外。
                let first = idx as usize * ch;
                for &value in &self.history[first..first + ch] {
                    write(written, value);
                    written += 1;
                }
            } else if let Some(shift) = self.fixed {
                let samples = self.convolve_fixed(idx, phase, shift);
                for &value in &samples[..ch] {
                    write(written, value);
                    written += 1;
                }
            } else {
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
                                lanes[0][i] =
                                    (lanes[0][i] + lanes[1][i]) + (lanes[2][i] + lanes[3][i]);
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
        self.history.copy_within(consumed * ch.., 0);
        self.history.len -= consumed * ch;
        self.pos -= consumed as i128 * self.unit;
        Ok(written)
    }
}
