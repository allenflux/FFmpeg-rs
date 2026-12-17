// SPDX-License-Identifier: LGPL-2.1-or-later
//! 移植自 libavutil/mathematics.c、intmath.c 和 mem.c。
//! 原算法版权归 Michael Niedermayer、Fabrice Bellard 等作者所有。
#![forbid(unsafe_code)]

/// 乘积溢出时不能覆盖原先的输出值。
pub fn av_size_mult(a: usize, b: usize, r: Option<&mut usize>) -> i32 {
    match (a.checked_mul(b), r) {
        (Some(n), Some(dst)) => {
            *dst = n;
            0
        }
        _ => -22,
    }
}

/// 零参数时原函数会保留另一个参数的符号。
pub fn av_gcd(a: i64, b: i64) -> i64 {
    if a == 0 {
        return b;
    }
    if b == 0 {
        return a;
    }
    let (mut x, mut y) = (a.unsigned_abs(), b.unsigned_abs());
    let shift = (x | y).trailing_zeros();
    x >>= x.trailing_zeros();
    while y != 0 {
        y >>= y.trailing_zeros();
        if x > y {
            std::mem::swap(&mut x, &mut y);
        }
        y -= x;
    }
    (x << shift) as i64
}

/// 按 AV_ROUND_* 舍入时间戳。中间乘积用 128 位，避免丢失长视频的精度。
pub fn av_rescale_rnd(a: i64, b: i64, c: i64, rnd: i32) -> i64 {
    let mode = rnd & !8192;
    if b < 0 || c <= 0 || !matches!(mode, 0..=3 | 5) {
        return i64::MIN;
    }
    if rnd & 8192 != 0 && matches!(a, i64::MIN | i64::MAX) {
        return a;
    }
    let bias = match mode {
        5 => c / 2,
        1 => c - 1,
        2 if a < 0 => c - 1,
        3 if a >= 0 => c - 1,
        _ => 0,
    };
    let magnitude = a.saturating_abs() as u128;
    let result = (magnitude * b as u128 + bias as u128) / c as u128;
    if result > i64::MAX as u128 {
        i64::MIN
    } else if a < 0 {
        -(result as i64)
    } else {
        result as i64
    }
}

pub fn av_rescale(a: i64, b: i64, c: i64) -> i64 {
    av_rescale_rnd(a, b, c, 5)
}

/// 模为二的幂时，计算发生回绕的时间戳之差。
pub fn av_compare_mod(a: u64, b: u64, modulus: u64) -> i64 {
    let n = a.wrapping_sub(b) & modulus.wrapping_sub(1);
    if n > modulus >> 1 {
        n.wrapping_sub(modulus) as i64
    } else {
        n as i64
    }
}

/// 原版返回最高有效位的序号，零和一的序号均为零。
pub fn av_log2(v: u32) -> i32 {
    (v | 1).ilog2() as i32
}

pub fn av_log2_16bit(v: u32) -> i32 {
    av_log2(v)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn boundaries() {
        for (v, expected) in [(0, 0), (1, 0), (2, 1), (65535, 15), (u32::MAX, 31)] {
            assert_eq!(av_log2(v), expected);
            assert_eq!(av_log2_16bit(v), expected);
        }
        let mut n = 10;
        assert_eq!(av_size_mult(usize::MAX, 2, Some(&mut n)), -22);
        assert_eq!(n, 10);
        assert_eq!(av_gcd(i64::MIN, 4), 4);
        assert_eq!(av_rescale_rnd(i64::MIN, 1, 2, 8197), i64::MIN);
        assert_eq!(av_compare_mod(0, 255, 256), 1);
        assert_eq!(av_rescale(-3, 1, 2), -2);
        assert_eq!(av_rescale_rnd(-3, 1, 2, 3), -1);
    }
}
