//! 9.1 的整数变换使用 Q31 旋转因子。每一级分别舍入、按 32 位回绕。
//! 逐次运算工作区和旋转表统一在初始化阶段申请，未建立表时仍使用单线程 RustFFT。
mod odd;
use super::*;

pub(super) fn q(value: f64) -> i32 {
    ((value * 2147483648.) as f32).round_ties_even() as i32
}

pub(super) fn rounded(value: i64) -> i32 {
    (value.wrapping_add(1 << 30) >> 31) as i32
}

pub(super) fn scale(value: f64, gain: f64) -> f64 {
    f64::from(rounded(i64::from(value as i64 as i32) * i64::from(q(gain))))
}

#[derive(Copy, Clone, Default)]
struct Point {
    x: i32,
    y: i32,
}
impl From<Complex> for Point {
    fn from(value: Complex) -> Self {
        Self::of(value)
    }
}
impl Point {
    fn of(v: Complex) -> Self {
        Self {
            x: v.re as i64 as i32,
            y: v.im as i64 as i32,
        }
    }
    fn value(self) -> Complex {
        Complex::new(f64::from(self.x), f64::from(self.y))
    }
    fn add(self, b: Self) -> Self {
        Self {
            x: self.x.wrapping_add(b.x),
            y: self.y.wrapping_add(b.y),
        }
    }
    fn sub(self, b: Self) -> Self {
        Self {
            x: self.x.wrapping_sub(b.x),
            y: self.y.wrapping_sub(b.y),
        }
    }
    fn rotate(self, cos: i32, sin: i32) -> Self {
        let (x, y, c, s) = (
            i64::from(self.x),
            i64::from(self.y),
            i64::from(cos),
            i64::from(sin),
        );
        Self {
            x: rounded((x * c).wrapping_sub(y * s)),
            y: rounded((x * s).wrapping_add(y * c)),
        }
    }
}
pub(super) fn rotate(value: Complex, factor: Complex) -> Complex {
    Point::of(value).rotate(q(factor.re), q(factor.im)).value()
}

pub(super) struct Fixed {
    values: Vec<Point>,
    cosine: Vec<i32>,
    inverse: bool,
    roots: Vec<Point>,
    scratch: Vec<Point>,
}
impl Fixed {
    pub(super) fn supports(n: usize) -> bool {
        odd::supports(n)
    }
    pub(super) fn new(n: usize, inverse: bool) -> Fallible<Self> {
        let mut values = Vec::new();
        values.try_reserve_exact(n).map_err(|_| ENOMEM)?;
        values.resize(n, Point::default());
        let mut cosine = Vec::new();
        let power = 1usize << n.trailing_zeros();
        cosine
            .try_reserve_exact(power / 4 + 1)
            .map_err(|_| ENOMEM)?;
        cosine.extend((0..power / 4).map(|i| q((2. * PI * i as f64 / power as f64).cos())));
        cosine.push(0);
        let mut roots = Vec::new();
        let mut scratch = Vec::new();
        if !n.is_power_of_two() {
            scratch.try_reserve_exact(n).map_err(|_| ENOMEM)?;
            scratch.resize(n, Point::default());
            roots.try_reserve_exact(n).map_err(|_| ENOMEM)?;
            for i in 0..n {
                let angle = -2. * PI * i as f64 / n as f64;
                roots.push(Point {
                    x: q(angle.cos()),
                    y: q(angle.sin()),
                });
            }
        }
        Ok(Self {
            roots,
            scratch,
            values,
            cosine,
            inverse,
        })
    }
    pub(super) fn process(&mut self, data: &mut [Complex]) {
        self.process_ordered(data, self.inverse)
    }
    fn process_ordered(&mut self, data: &mut [Complex], inplace: bool) {
        let n = data.len();
        let step = if self.inverse { n - 1 } else { 1 };
        if self.roots.is_empty() {
            split(data, &mut self.values, 0, step, &self.cosine);
        } else {
            for (i, x) in self.values.iter_mut().enumerate() {
                *x = Point::of(data[(i * step) % n]);
            }
            odd::ordered(
                &mut self.values,
                &mut self.scratch,
                &self.roots,
                &self.cosine,
                inplace,
                self.inverse,
            );
        }
        for (x, v) in data.iter_mut().zip(&self.values) {
            *x = v.value();
        }
    }
}

// 将偶数项、4k+1、4k-1 项分开，最后一组在原序列上按模回绕。
// 递归深度不超过 log2(MAX_LEN)，无需在音频线程上分配临时数组。
fn split(
    input: &[impl Copy + Into<Point>],
    out: &mut [Point],
    base: usize,
    step: usize,
    table: &[i32],
) {
    let n = out.len();
    let mask = input.len() - 1;
    if n <= 2 {
        let a = input[base].into();
        if n == 1 {
            out[0] = a;
            return;
        }
        let b = input[(base + step) & mask].into();
        out[0] = a.add(b);
        out[1] = a.sub(b);
        return;
    }
    let h = n / 2;
    let quarter = n / 4;
    split(input, &mut out[..h], base, (2 * step) & mask, table);
    split(
        input,
        &mut out[h..h + quarter],
        (base + step) & mask,
        (4 * step) & mask,
        table,
    );
    split(
        input,
        &mut out[h + quarter..],
        base.wrapping_sub(step) & mask,
        (4 * step) & mask,
        table,
    );
    for k in 0..quarter {
        let (a, b) = (out[k], out[quarter + k]);
        let (mut u, mut v) = (out[h + k], out[h + quarter + k]);
        if k != 0 || n >= 32 {
            let i = k * (4 * (table.len() - 1) / n);
            let (c, s) = (table[i], table[table.len() - 1 - i]);
            u = u.rotate(c, -s);
            v = v.rotate(c, s);
        }
        let sum = u.add(v);
        let diff = Point {
            x: u.y.wrapping_sub(v.y),
            y: v.x.wrapping_sub(u.x),
        };
        out[k] = a.add(sum);
        out[h + k] = a.sub(sum);
        out[quarter + k] = b.add(diff);
        out[h + quarter + k] = b.sub(diff);
    }
}

// DCT-III 在逆旋转中使用相邻系数之差。先扩至 64 位，避免大振幅在
// 乘旋转系数之前被截断。乘加仅需低 64 位即可取到结果的 32 位。
pub(super) fn inverse_rotation(value: Complex, factor: Complex) -> Complex {
    let (x, y) = (value.re as i64, value.im as i64);
    let (c, s) = (i64::from(q(factor.re)), i64::from(q(factor.im)));
    Complex::new(
        f64::from(rounded(x.wrapping_mul(c).wrapping_sub(y.wrapping_mul(s)))),
        f64::from(rounded(x.wrapping_mul(s).wrapping_add(y.wrapping_mul(c)))),
    )
}

// 原版半复数 RDFT 的中间旋转使用 32 位乘加，不走 Q31 复数乘法。
// 分开保留舍入与回绕位置，否则整数 DCT-I、DST-I 与整谱输出不一致。
pub(super) fn half_pair(
    a: Complex,
    b: Complex,
    gain: f64,
    p: Complex,
    real: bool,
    mid: bool,
) -> (f64, f64) {
    let h = gain * 0.5;
    let even = if real {
        scale(a.re + b.re, h)
    } else {
        scale(a.im - b.im, -h)
    } as i32;
    let x = scale(a.im + b.im, h) as i32;
    let y = scale(a.re - b.re, -h) as i32;
    let (c, s) = (q(p.re), q(p.im));
    let (lo, hi) = if real {
        let z = x.wrapping_mul(c).wrapping_sub(y.wrapping_mul(s));
        let adjust = if mid {
            (1.0f32 / (gain as f32)) as i32
        } else {
            1
        };
        (
            even.wrapping_add(z),
            even.wrapping_sub(z).wrapping_mul(adjust),
        )
    } else {
        let z = x.wrapping_mul(s).wrapping_add(y.wrapping_mul(c));
        (z.wrapping_sub(even), z.wrapping_add(even))
    };
    (f64::from(lo), f64::from(hi))
}
