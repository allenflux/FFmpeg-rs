//! 双倍输入窗口先折叠为半长复数序列。独立保留原版的中间索引次序，
//! 处理非连续输出时无需在宿主分配的缓冲区上执行向量化访存。
use super::*;

impl Context {
    pub(super) unsafe fn mdct(&mut self, out: *mut u8, input: *const u8, step: usize) {
        let n = self.n;
        let m = n / 2;
        let bytes = self.sample.size();
        let sample = self.sample;
        let data = &mut self.work;
        let phase = &self.phase;
        let inverse = self.inverse;
        // 通用基数路径在输出上暂存 FFT，互质因子路径则使用内部工作区。
        let radix = [15, 9, 7, 5, 3]
            .into_iter()
            .find(|&f| m > f && coprime_factor(m, f) && inplace_fft(m / f));
        let reuse = radix.is_none();
        // SAFETY: 正变换读 2N 个连续样本，逆变换读 N 个有步幅的样本。
        // 写入范围由 AV_TX_FULL_IMDCT 和方向决定，不将输入步幅用于扩展输出。
        unsafe {
            let get = |i: usize| sample.read(input.add(i * if inverse { step } else { bytes }));
            let put =
                |i: usize, v: f64| sample.write(out.add(i * if inverse { bytes } else { step }), v);
            let mul = |v: Complex, p: Complex| {
                if sample == Sample::Int {
                    fixed::rotate(v, p)
                } else {
                    v * p
                }
            };
            for i in 0..m {
                let k = 2 * i;
                data[i] = if inverse {
                    mul(Complex::new(get(n - 1 - k), get(k)), phase[i])
                } else {
                    let (re, im) = if k < m {
                        (
                            get(m - 1 - k) - get(m + k),
                            -get(3 * m + k) - get(3 * m - 1 - k),
                        )
                    } else {
                        (
                            -get(m + k) - get(5 * m - 1 - k),
                            get(k - m) - get(3 * m - 1 - k),
                        )
                    };
                    let f = |x: f64| {
                        if sample == Sample::Int {
                            (((x as i64 as i32).wrapping_add(32)) >> 6) as f64
                        } else {
                            x
                        }
                    };
                    let z = mul(Complex::new(f(re), f(im)), phase[i]);
                    Complex::new(z.im, z.re)
                };
            }
            if let Some(q) = &mut self.fixed {
                q.mdct(data, radix);
            } else {
                self.fft.process_with_scratch(data, &mut self.scratch);
            }
            let rotate = |v: Complex, p: Complex| mul(v, Complex::new(p.im, p.re));
            if inverse {
                for i in 0..m / 2 {
                    let lo = m / 2 - 1 - i;
                    let hi = m / 2 + i;
                    let term = |k: usize| rotate(Complex::new(data[k].im, data[k].re), phase[k]);
                    let a = term(lo);
                    let b = term(hi);
                    data[lo] = Complex::new(a.re, b.im);
                    data[hi] = Complex::new(b.re, a.im);
                }
                let full = self.flags & FULL != 0;
                let offset = if full { m } else { 0 };
                let written = if reuse { m } else { m & !1 };
                for (i, x) in data[..written].iter().enumerate() {
                    put(offset + 2 * i, x.re);
                    put(offset + 2 * i + 1, x.im);
                }
                if full {
                    let at = |i: usize| {
                        if i.is_multiple_of(2) {
                            data[i / 2].re
                        } else {
                            data[i / 2].im
                        }
                    };
                    for i in 0..m {
                        put(i, -at(m - 1 - i));
                        // 舍弃未配对的末项，不读取调用方没有初始化的输出。
                        if m + i < 2 * written {
                            put(2 * n - 1 - i, at(m + i));
                        }
                    }
                }
                return;
            }
            // 9.1 的通用基数代码把输出的前 N 个位置当作复数工作区，而
            // 分解为多个互质因子的路径有独立工作区。步幅大于 1 时两者可观察地不同。

            if reuse {
                for (i, z) in data.iter().enumerate() {
                    sample.write(out.add(2 * i * bytes), z.re);
                    sample.write(out.add((2 * i + 1) * bytes), z.im);
                }
            }
            for i in 0..m / 2 {
                let lo = m / 2 - 1 - i;
                let hi = m / 2 + i;
                let term = |k: usize| {
                    let z = if reuse {
                        Complex::new(
                            sample.read(out.add(2 * k * bytes)),
                            sample.read(out.add((2 * k + 1) * bytes)),
                        )
                    } else {
                        data[k]
                    };
                    rotate(z, phase[k])
                };
                let a = term(lo);
                let b = term(hi);
                put(2 * lo + 1, b.re);
                put(2 * hi, b.im);
                put(2 * hi + 1, a.re);
                put(2 * lo, a.im);
            }
        }
    }
}
