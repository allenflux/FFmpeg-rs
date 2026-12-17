//! 固定大小的奇数基数以及互素长度分解。通用直接 DFT 只处理不超过 257 项的
//! 小块，大长度继续交给 FFT 计划，不为每个样本对分配系数。
use super::*;

const ZERO: Point = Point { x: 0, y: 0 };
const LIMIT: usize = 257;

// 选择可互素分解的短基数。无法继续分解的长序列交回 RustFFT。
fn factor(n: usize) -> Option<usize> {
    let even = 1usize << n.trailing_zeros();
    let odd = n / even;
    if !matches!(odd, 3 | 5 | 7 | 9 | 15)
        && let Some(f) = [15, 9, 7, 5, 3]
            .into_iter()
            .find(|&f| odd > f && coprime_factor(odd, f))
    {
        return Some(f);
    }
    if even > 1 && odd > 1 {
        Some(even)
    } else if odd == 15 {
        Some(5)
    } else {
        None
    }
}

pub(super) fn supports(mut n: usize) -> bool {
    let requested = n;
    while let Some(f) = factor(n) {
        n /= f;
    }
    n.is_power_of_two() || (n <= LIMIT && requested.saturating_mul(n) <= 16 * MAX_LEN)
}

// 9.1 以专用实现的优先级乘以变换长度选择最外层分解。专用长度加 64，
// 单向实现再加 64，每个基数贡献 16 倍的权重。二次幂实现按基数 2 计。
pub(super) fn ordered(
    values: &mut [Point],
    scratch: &mut [Point],
    roots: &[Point],
    cosine: &[i32],
    inplace: bool,
    inverse: bool,
) {
    let n = values.len();
    let even = 1usize << n.trailing_zeros();
    if even > 1
        && let Some(f) = factor(n)
        && f != even
    {
        let direction = if inverse || f == 15 { 0 } else { 64 };
        if even * (64 + 16 * 2) > f * (64 + direction + 16 * f) {
            return compound(values, scratch, roots, cosine, even);
        }
    }
    transform(values, scratch, roots, cosine, inplace);
}

pub(super) fn transform(
    values: &mut [Point],
    scratch: &mut [Point],
    roots: &[Point],
    cosine: &[i32],
    inplace: bool,
) {
    let n = values.len();
    match n {
        3 => three(values),
        5 | 7 => pairs(values, roots),
        9 => nine(values, inplace),
        _ if n.is_power_of_two() => {
            split(values, scratch, 0, 1, cosine);
            values.copy_from_slice(scratch);
        }
        _ => {
            if let Some(m) = factor(n) {
                compound(values, scratch, roots, cosine, m);
            } else {
                for (i, v) in scratch.iter_mut().enumerate() {
                    *v = ZERO;
                    for (j, &z) in values.iter().enumerate() {
                        let p = roots[(i * j % n) * (roots.len() / n)];
                        *v = v.add(z.rotate(p.x, p.y));
                    }
                }
                values.copy_from_slice(scratch);
            }
        }
    }
}

// 先按余数重排列，再按行、列执行子变换，用同余条件恢复最终频率顺序。
fn compound(data: &mut [Point], grid: &mut [Point], roots: &[Point], cosine: &[i32], m: usize) {
    let n = data.len() / m;
    for (j, row) in grid.chunks_exact_mut(n).enumerate() {
        for (i, z) in row.iter_mut().enumerate() {
            *z = data[(i * m + j * n) % data.len()];
        }
    }
    stages(data, grid, roots, cosine, m);
}

fn stages(data: &mut [Point], grid: &mut [Point], roots: &[Point], cosine: &[i32], m: usize) {
    let n = data.len() / m;
    for row in grid.chunks_exact_mut(n) {
        transform(row, &mut data[..n], roots, cosine, false);
    }
    for (i, col) in data.chunks_exact_mut(m).enumerate() {
        for j in 0..m {
            col[j] = grid[j * n + i];
        }
    }
    for col in data.chunks_exact_mut(m) {
        transform(col, &mut grid[..m], roots, cosine, true);
    }
    for (k, x) in grid.iter_mut().enumerate() {
        *x = data[(k % n) * m + k % m];
    }
    data.copy_from_slice(grid);
}

fn three(x: &mut [Point]) {
    let dc = x[0];
    let sum = x[1].add(x[2]);
    let delta = x[1].sub(x[2]);
    let c = i64::from(q(0.5));
    let s = i64::from(q(0.75f64.sqrt()));
    for (k, sign) in [(1, 1), (2, -1)] {
        x[k] = dc.sub(Point {
            x: rounded(c * i64::from(sum.x) + sign * s * i64::from(delta.y)),
            y: rounded(c * i64::from(sum.y) - sign * s * i64::from(delta.x)),
        });
    }
    x[0] = dc.add(sum);
}

fn pairs(x: &mut [Point], roots: &[Point]) {
    let n = x.len();
    let dc = x[0];
    let mut sum = [ZERO; 3];
    let mut diff = [ZERO; 3];
    for i in 1..=n / 2 {
        sum[i - 1] = x[i].add(x[n - i]);
        diff[i - 1] = x[i].sub(x[n - i]);
        x[0] = x[0].add(sum[i - 1]);
    }
    for i in 1..=n / 2 {
        let mut a = [0i64; 4];
        for j in 1..=n / 2 {
            let p = roots[(i * j % n) * (roots.len() / n)];
            let (c, s) = (i64::from(p.x), -i64::from(p.y));
            a[0] = a[0].wrapping_add(c * i64::from(sum[j - 1].x));
            a[1] = a[1].wrapping_add(c * i64::from(sum[j - 1].y));
            a[2] = a[2].wrapping_add(s * i64::from(diff[j - 1].y));
            a[3] = a[3].wrapping_add(s * i64::from(diff[j - 1].x));
        }
        let z = dc.add(Point {
            x: rounded(a[0]),
            y: rounded(a[1]),
        });
        let sign = if i == 2 { -1 } else { 1 };
        let w = Point {
            x: rounded(a[2].wrapping_mul(sign)).wrapping_mul(sign as i32),
            y: rounded(a[3].wrapping_mul(sign)).wrapping_mul(-(sign as i32)),
        };
        x[i] = z.add(w);
        x[n - i] = z.sub(w);
    }
}

fn nine(x: &mut [Point], inplace: bool) {
    let mut a = [ZERO; 4];
    let mut b = [ZERO; 4];
    for i in 1..=4 {
        a[i - 1] = x[i].add(x[9 - i]);
        b[i - 1] = x[i].sub(x[9 - i]);
    }
    let (c, s) = (q(-0.5), q((2. * PI / 3.).sin()));
    let (p, r) = (q((2. * PI / 9.).cos()), q((2. * PI / 9.).sin()));
    let (u, v) = (q((PI / 18.).cos()), q((PI / 18.).sin()));
    let weighted = |x: Point, a: i32, y: Point, b: i32| {
        let f = |w: i32, z: i32| {
            rounded((i64::from(w) * i64::from(a)).wrapping_add(i64::from(z) * i64::from(b)))
        };
        Point {
            x: f(x.x, y.x),
            y: f(x.y, y.y),
        }
    };
    let a0 = a[0].sub(a[3]);
    let a1 = a[1].sub(a[3]);
    let b0 = b[0].sub(b[3]);
    let b1 = b[1].add(b[3]);
    let z = x[0].add(a[2]);
    let t = a[0].add(a[1]).add(a[3]);
    // 九点原位变换会先写出直流项，后面的旋转使用更新后的首个槽。
    let dc = (if inplace { z.add(t) } else { x[0] }).add(a[2].rotate(c, 0));
    let h = b[2].rotate(s, 0);
    let l = weighted(a0, p, a1, v);
    let m = weighted(a0, v, a1, -p - v);
    let y = weighted(b0, r, b1, u);
    let w = weighted(b0, u, b1, u - r);
    let even = [
        dc.add(l),
        dc.add(m),
        z.add(t.rotate(c, 0)),
        dc.sub(l.add(m)),
    ];
    let odd = [
        h.add(y),
        w.sub(h),
        b[0].sub(b[1]).add(b[3]).rotate(s, 0),
        h.sub(y.sub(w)),
    ];
    x[0] = z.add(t);
    for i in 0..4 {
        let o = Point {
            x: odd[i].y,
            y: odd[i].x.wrapping_neg(),
        };
        x[i + 1] = even[i].add(o);
        x[8 - i] = even[i].sub(o);
    }
}

// 原版的 MDCT 先执行最高优先级的短基数，再执行余下的 FFT。
// 整数路径每一级都舍入，因此不能互换二者，或复用普通 FFT 的因子选择。
impl Fixed {
    pub(in super::super) fn mdct(&mut self, data: &mut [Complex], radix: Option<usize>) {
        let len = data.len();
        // 没有外层短基数时，原版正、逆变换都在输出上原位执行。
        let Some(n) = radix else {
            return self.process_ordered(data, true);
        };
        let m = len / n;
        if m.is_power_of_two() || !supports(m) {
            return self.process(data);
        }
        // 分散写入表还会再按第一个子计划的输入排列重排一次。
        // r 是行变换长度，p 是列变换长度。行变换本身也可能由 b 和 d 两级构成。
        let p = factor(m).unwrap_or(1);
        let r = m / p;
        let d = factor(r).unwrap_or(1);
        let b = r / d;
        let rev = |x: usize, len: usize| if self.inverse { (len - x) % len } else { x };
        // 短基数由重排表反转方向，直接 DFT 则在计算时自行处理。
        // 行变换的聚集映射作用于分散表的下标，由目标位置找输入时要取逆。
        let inv =
            |v: usize, modulus: usize| (1..modulus).find(|&x| x * v % modulus == 1).unwrap_or(0);
        let d_inv = inv(d, b);
        let b_inv = inv(b, d);
        let short = matches!(b, 3 | 5 | 7 | 9);
        let index = |k: usize| {
            let h = (k as u64 * d_inv as u64 % b as u64) as usize;
            let l = (k as u64 * b_inv as u64 % d as u64) as usize;
            l * b + if short { rev(h, b) } else { h }
        };
        for i in 0..r {
            let h = if short { i % b } else { rev(i % b, b) };
            let axis = (h * d + rev(i / b, d) * b) % r;
            for j in 0..p {
                let k = (i * p + j * r) % m;
                let from = k / r * r + index(k % r);
                let to = (axis * p + rev(j, p) * r) % m;
                let row = &mut self.scratch[to * n..][..n];
                for (col, dst) in row.iter_mut().enumerate() {
                    let x = if self.inverse { n - col } else { col };
                    *dst = Point::of(data[(x * m + from * n) % len]);
                }
            }
        }
        stages(
            &mut self.values,
            &mut self.scratch,
            &self.roots,
            &self.cosine,
            m,
        );
        for (x, v) in data.iter_mut().zip(&self.values) {
            *x = v.value();
        }
    }
}
