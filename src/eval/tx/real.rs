//! 按 libavutil 的半长复数变换顺序处理实数序列。偶数项和奇数项共用一个复数。
//! 先在内部工作区完成转换，再按调用方约定写入，避免将中间频点存到输出尾部之外。
use super::*;

impl Context {
    pub(super) unsafe fn real(&mut self, out: *mut u8, input: *mut u8, step: usize) {
        let m = self.fft.len();
        let n = self.n;
        let sample = self.sample;
        let bytes = sample.size();
        let gain = self.scale;
        let data = &mut self.work;
        // SAFETY: 输入和输出由调用方按相应变换的标量类型准备。只有余弦和正弦
        // 一型按步幅访问输入，原版 RDFT 和 DCT-II/III 都将输入视作连续样本。
        unsafe {
            let read = |i: usize| sample.read(input.add(i * bytes));
            let put = |i: usize, v: f64| sample.write(input.add(i * bytes), v);
            let write = |i: usize, v: f64| sample.write(out.add(i * bytes), v);
            let scale = |a: f64, c: f64| {
                if sample == Sample::Int {
                    fixed::scale(a, c)
                } else {
                    a * c
                }
            };
            let mul = |a: Complex, b: Complex| {
                if sample == Sample::Int {
                    fixed::rotate(a, b)
                } else {
                    a * b
                }
            };
            let mut process = |data: &mut [Complex]| {
                if let Some(q) = &mut self.fixed {
                    q.process(data);
                } else {
                    self.fft.process_with_scratch(data, &mut self.scratch);
                }
            };
            if matches!(self.family, Family::Cosine | Family::Sine)
                || self.flags & (REAL | IMAG) != 0
            {
                let real = self.family == Family::Cosine || self.flags & REAL != 0;
                let extend = |i: usize| match self.family {
                    Family::Cosine => sample.read(input.add(i.min(2 * m - i) * step)),
                    Family::Sine if i == 0 || i == m => 0.,
                    Family::Sine if i < m => -sample.read(input.add((i - 1) * step)),
                    Family::Sine => sample.read(input.add((2 * m - i - 1) * step)),
                    _ => read(i),
                };
                for (k, x) in data[..m].iter_mut().enumerate() {
                    *x = Complex::new(extend(2 * k), extend(2 * k + 1));
                }
                process(&mut data[..m]);
                if real {
                    write(0, scale(data[0].re + data[0].im, gain));
                    write(m, scale(data[0].re - data[0].im, gain));
                }
                // 9.1 的半复数路径会先缩放中间一项，再把它参与成对旋转。
                // 对 4k+2 点的实部，后一个中间频点还要乘以单精度倒数。
                let mid = m / 2;
                data[mid].re = scale(data[mid].re, gain);
                for i in 1..=mid {
                    if i * 2 == m {
                        if real {
                            write(i, scale(2. * data[i].re, gain * 0.5));
                        } else {
                            write(i - 1, 0.);
                        }
                        continue;
                    }
                    let a = data[i];
                    let b = data[m - i];
                    if sample == Sample::Int {
                        let (lo, hi) = fixed::half_pair(a, b, gain, self.phase[i], real, i == mid);
                        let shift = usize::from(!real);
                        write(i - shift, lo);
                        write(m - i - shift, hi);
                        continue;
                    }
                    let odd = Complex::new(a.im + b.im, b.re - a.re) * self.phase[i];
                    if real {
                        let even = (a.re + b.re) * 0.5 * gain;
                        let rotated = odd.re * 0.5 * gain;
                        write(i, even + rotated);
                        let factor = if i == mid {
                            f64::from(1.0f32 / (gain as f32))
                        } else {
                            1.
                        };
                        write(m - i, (even - rotated) * factor);
                    } else {
                        let even = (a.im - b.im) * 0.5 * gain;
                        let rotated = odd.im * 0.5 * gain;
                        write(i - 1, rotated + even);
                        write(m - i - 1, rotated - even);
                    }
                }
                return;
            }
            let dct = self.family == Family::Dct;
            if dct {
                // DCT-II 和 DCT-III 的输入是原版公开契约中的可写工作区。
                if !self.inverse {
                    for (i, rot) in self.aux[..m].iter().enumerate() {
                        let (a, b) = (read(i), read(n - 1 - i));
                        let sum = if sample == Sample::Int {
                            f64::from((a as i32).wrapping_add(b as i32) >> 1)
                        } else {
                            (a + b) * 0.5
                        };
                        let diff = scale(a - b, rot.im);
                        put(i, sum + diff);
                        put(n - 1 - i, sum - diff);
                    }
                } else {
                    // DCT-III 的输入按头文件约定在末尾附加两个样本。
                    put(
                        n,
                        if sample == Sample::Int {
                            f64::from(fixed::rounded(2 * read(n - 1) as i64))
                        } else {
                            2. * read(n - 1)
                        },
                    );
                    for i in (1..m).rev() {
                        let k = 2 * i;
                        let x = Complex::new(read(k), read(k - 1) - read(k + 1));
                        let z = if sample == Sample::Int {
                            fixed::inverse_rotation(x, self.aux[m + i])
                        } else {
                            x * self.aux[m + i]
                        };
                        put(k + 1, z.re);
                        put(k, z.im);
                    }
                }
            }
            for (k, x) in data[..m].iter_mut().enumerate() {
                *x = Complex::new(read(2 * k), read(2 * k + 1));
            }
            if self.inverse {
                data[0].im = read(n);
            } else {
                process(&mut data[..m]);
            }
            let factor = if self.inverse && !dct {
                2. * gain
            } else {
                gain
            };
            let dc = if self.inverse { factor * 0.5 } else { factor };
            let first = data[0];
            data[0] = Complex::new(
                scale(first.re + first.im, dc),
                scale(first.re - first.im, dc),
            );
            let mid = data[m / 2];
            data[m / 2] = Complex::new(scale(mid.re, factor), scale(mid.im, -factor));
            for i in 1..m / 2 {
                let (a, b) = (data[i], data[m - i]);
                let h = factor * 0.5;
                let even = Complex::new(scale(a.re + b.re, h), -scale(a.im - b.im, -h));
                let rot = if self.inverse { -h } else { h };
                let odd = Complex::new(scale(a.im + b.im, rot), scale(a.re - b.re, -rot));
                let z = mul(odd, self.phase[i]);
                data[i] = even + z;
                data[m - i] = (even - z).conj();
            }
            if self.inverse {
                for (i, x) in data[..m].iter().enumerate() {
                    put(2 * i, x.re);
                    put(2 * i + 1, x.im);
                }
                process(&mut data[..m]);
            } else {
                data[m] = Complex::new(data[0].im, 0.);
                data[0].im = 0.;
            }
            if !dct {
                for (i, x) in data[..m + usize::from(!self.inverse)].iter().enumerate() {
                    write(2 * i, x.re);
                    write(2 * i + 1, x.im);
                }
            } else if !self.inverse {
                let mut carry = data[m].re;
                for i in (1..m).rev() {
                    let z = mul(data[i], self.aux[m + i] * 2.);
                    write(2 * i, z.im);
                    write(2 * i + 1, carry);
                    carry += z.re;
                }
                write(0, scale(data[0].re, 2.));
                write(1, carry);
            } else {
                let at = |i: usize| {
                    if i.is_multiple_of(2) {
                        data[i / 2].re
                    } else {
                        data[i / 2].im
                    }
                };
                for (i, rot) in self.aux[..m].iter().enumerate() {
                    let (a, b) = (at(i), at(n - 1 - i));
                    let diff = scale(a - b, 0.5 / rot.im);
                    write(i, a + b + diff);
                    write(n - 1 - i, a + b - diff);
                }
            }
        }
    }
}
