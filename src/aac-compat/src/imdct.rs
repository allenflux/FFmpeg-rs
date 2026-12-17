//! AAC 长窗和短窗的 IMDCT。ARM64 中的乘加与先乘再加舍入次数不同，
//! 因此按原版 9.1 的分裂基 FFT 顺序计算。各层共享同一张单位圆表。
use std::f64::consts::{FRAC_PI_2, TAU};
use std::sync::OnceLock;
type Complex = (f32, f32);
const MAX: usize = 512;

fn fft(src: &[Complex], dst: &mut [Complex], off: usize, step: usize, tw: &[Complex; MAX / 4]) {
    let n = dst.len();
    let mask = src.len() - 1;
    if n <= 2 {
        let a = src[off & mask];
        if n == 1 {
            dst[0] = a;
        } else {
            let b = src[(off + step) & mask];
            dst[0] = (a.0 + b.0, a.1 + b.1);
            dst[1] = (a.0 - b.0, a.1 - b.1);
        }
        return;
    }
    // 偶数项和两组 4k±1 项分别写入输出的前半和后两个四分之一区间。
    let q = n / 4;
    fft(src, &mut dst[..2 * q], off, step * 2, tw);
    fft(src, &mut dst[2 * q..3 * q], off + step, step * 4, tw);
    fft(src, &mut dst[3 * q..], off + src.len() - step, step * 4, tw);

    for k in 0..q {
        let a = dst[k];
        let b = dst[k + q];
        let (r, i) = dst[k + 2 * q];
        let (x, y) = dst[k + 3 * q];
        let (c, s) = tw[k * (MAX / n)];
        // 8 和 16 点蝶形在 π/4 使用相同的系数。前者先乘，后者先合并。
        // 64 点的前半段分两组计算。偶数组第二项的两个乘积均先舍入。
        let ((u, v), (w, t)) = match (n, k) {
            // 直流分量不做通用复乘。16 点蝶形只给其中两项加正零，
            // 这一步还会决定静音段中零值的符号。
            (4 | 8, 0) => ((r, i), (x, y)),
            (16, 0) => ((r + 0.0, i), (x, y + 0.0)),
            (8, 1) => (
                (r * c + i * s, i * c - r * s),
                (x * c - y * s, y * c + x * s),
            ),
            (16, 2) => (((r + i) * c, (i - r) * c), ((x - y) * c, (y + x) * c)),
            (64, 0..8) => {
                let first = (r.mul_add(c, i * s), i.mul_add(c, -r * s));
                let second = if k % 2 == 0 {
                    (x * c - y * s, y * c + x * s)
                } else {
                    ((-y).mul_add(s, x * c), x.mul_add(s, y * c))
                };
                (first, second)
            }
            _ => (
                (i.mul_add(s, r * c), (-r).mul_add(s, i * c)),
                ((-y).mul_add(s, x * c), x.mul_add(s, y * c)),
            ),
        };
        dst[k] = (a.0 + (u + w), a.1 + (v + t));
        dst[k + 2 * q] = (a.0 - (u + w), a.1 - (v + t));
        // 先做差再取反与交换相减顺序的区别在于浮点负零。
        let (br, bi) = if n >= 16 {
            (-(t - v), w - u)
        } else {
            (v - t, -(u - w))
        };
        dst[k + q] = (b.0 + br, b.1 + bi);
        dst[k + 3 * q] = (b.0 - br, b.1 - bi);
    }
}

fn rotation<const M: usize>() -> [Complex; M] {
    let scale = (1.0 / (32768.0 * (2 * M) as f64)).sqrt();
    std::array::from_fn(|k| {
        let angle = FRAC_PI_2 * (k as f64 + 0.125) / M as f64;
        ((angle.cos() * scale) as f32, (angle.sin() * scale) as f32)
    })
}

/// 只接受两种定长 AAC 窗。其他帧长交回原有的混合基变换。
pub(crate) fn transform(input: &[f32], out: &mut [f32]) -> bool {
    static LARGE: OnceLock<[Complex; MAX]> = OnceLock::new();
    static SMALL: OnceLock<[Complex; 64]> = OnceLock::new();
    static UNIT: OnceLock<[Complex; MAX / 4]> = OnceLock::new();
    let n = input.len();
    let rotation: &[Complex] = match n {
        1024 => LARGE.get_or_init(rotation),
        128 => SMALL.get_or_init(rotation),
        _ => return false,
    };
    let tw = UNIT.get_or_init(|| {
        std::array::from_fn(|k| {
            let angle = TAU * k as f64 / MAX as f64;
            (angle.cos() as f32, angle.sin() as f32)
        })
    });
    let m = n / 2;
    let mut z = [(0., 0.); MAX];
    let mut y = [(0., 0.); MAX];
    for (k, &(c, s)) in rotation.iter().enumerate() {
        // 上游频谱符号与合成窗采用的约定相反，必须在变换前转换。
        let a = -input[n - 1 - 2 * k];
        let b = -input[2 * k];
        // 反向排列等价于调用未归一化的逆 FFT。
        z[(m - k) % m] = ((-b).mul_add(s, a * c), b.mul_add(c, a * s));
    }
    fft(&z[..m], &mut y[..m], 0, 1, tw);
    for (k, &(c, s)) in rotation.iter().enumerate() {
        let (r, i) = y[k];
        out[2 * k] = (-r).mul_add(c, i * s);
        out[n - 1 - 2 * k] = r.mul_add(s, i * c);
    }
    true
}

/// 感知噪声替代的能量按 16 个并行通道累计，尾部再按 4 个通道累计。
pub(crate) fn energy(band: &[f32]) -> f32 {
    let mut sums = [0.0_f32; 16];
    let mut chunks = band.chunks_exact(16);
    for chunk in &mut chunks {
        for (sum, &v) in sums.iter_mut().zip(chunk) {
            *sum = v.mul_add(v, *sum);
        }
    }
    for (idx, &v) in chunks.remainder().iter().enumerate() {
        sums[idx % 4] = v.mul_add(v, sums[idx % 4]);
    }
    let lane = |i: usize| (sums[i] + sums[4 + i]) + (sums[8 + i] + sums[12 + i]);
    (lane(0) + lane(1)) + (lane(2) + lane(3))
}
