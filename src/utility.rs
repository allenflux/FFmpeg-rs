// SPDX-License-Identifier: LGPL-2.1-or-later
//! 移植自 libavutil/rational.c、mathematics.c、time.c 和 log.c。
//! 原有理数算法版权归 Michael Niedermayer 等作者所有。
//! 中间分数使用 128 位整数计算，避免遇到负数极值时求绝对值溢出。
use crate::{AVRational as Q, av_gcd, av_rescale_q, av_rescale_q_rnd};
use std::{
    sync::{
        OnceLock,
        atomic::{AtomicI32, Ordering},
    },
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

static LOG_LEVEL: AtomicI32 = AtomicI32::new(32);
static LOG_FLAGS: AtomicI32 = AtomicI32::new(0);

#[unsafe(no_mangle)]
extern "C" fn av_log_get_level() -> i32 {
    LOG_LEVEL.load(Ordering::Relaxed)
}
#[unsafe(no_mangle)]
extern "C" fn av_log_set_level(level: i32) {
    LOG_LEVEL.store(level, Ordering::Relaxed)
}
#[unsafe(no_mangle)]
extern "C" fn av_log_get_flags() -> i32 {
    LOG_FLAGS.load(Ordering::Relaxed)
}
#[unsafe(no_mangle)]
extern "C" fn av_log_set_flags(flags: i32) {
    LOG_FLAGS.store(flags, Ordering::Relaxed)
}

#[unsafe(no_mangle)]
extern "C" fn av_gettime() -> i64 {
    match SystemTime::now().duration_since(UNIX_EPOCH) {
        Ok(d) => d.as_micros().min(i64::MAX as u128) as i64,
        Err(e) => -(e.duration().as_micros().min(i64::MAX as u128) as i64),
    }
}
#[unsafe(no_mangle)]
extern "C" fn av_gettime_relative() -> i64 {
    // 相对时钟只用于间隔计算，从首次调用计时，避免系统时钟调整带来的回退。
    static ORIGIN: OnceLock<Instant> = OnceLock::new();
    ORIGIN
        .get_or_init(Instant::now)
        .elapsed()
        .as_micros()
        .min(i64::MAX as u128) as i64
}
#[unsafe(no_mangle)]
extern "C" fn av_gettime_relative_is_monotonic() -> i32 {
    1
}
#[unsafe(no_mangle)]
extern "C" fn av_usleep(usec: u32) -> i32 {
    std::thread::sleep(Duration::from_micros(u64::from(usec)));
    0
}

#[unsafe(no_mangle)]
extern "C" fn av_log2(v: u32) -> i32 {
    crate::math::av_log2(v)
}
#[unsafe(no_mangle)]
extern "C" fn av_log2_16bit(v: u32) -> i32 {
    crate::math::av_log2_16bit(v)
}

const INVALID: Q = Q { num: 0, den: 0 };

/// 返回最接近输入的有界分数和精确标记。达到上限时比较最后一个收敛分数和半收敛分数。
pub(crate) fn reduce(num: i128, den: i128, max: i64) -> (Q, bool) {
    if max <= 0 {
        return (INVALID, false);
    }
    let limit = max.min(i64::from(i32::MAX)) as u128;
    let negative = (num < 0) ^ (den < 0);
    let (mut n, mut d) = (num.unsigned_abs(), den.unsigned_abs());
    let (mut a, mut b) = (n, d);
    while b != 0 {
        (a, b) = (b, a % b)
    }
    if let Some(a) = std::num::NonZeroU128::new(a) {
        n /= a;
        d /= a
    }
    let finish = |(x, y): (u128, u128)| Q {
        num: if negative { -(x as i32) } else { x as i32 },
        den: y as i32,
    };
    if n <= limit && d <= limit {
        return (finish((n, d)), true);
    }
    let (mut prev, mut cur) = ((0u128, 1u128), (1u128, 0u128));
    while d != 0 {
        let mut m = n / d;
        let next = (m * cur.0 + prev.0, m * cur.1 + prev.1);
        if next.0 > limit || next.1 > limit {
            if let Some(next) = (limit - prev.0).checked_div(cur.0) {
                m = next
            }
            if let Some(next) = (limit - prev.1).checked_div(cur.1) {
                m = m.min(next)
            }
            if d * (2 * m * cur.1 + prev.1) > n * cur.1 {
                cur = (m * cur.0 + prev.0, m * cur.1 + prev.1)
            }
            break;
        }
        (prev, cur) = (cur, next);
        (n, d) = (d, n % d);
    }
    (finish(cur), d == 0)
}

#[unsafe(no_mangle)]
pub(crate) unsafe extern "C" fn av_reduce(
    out_num: *mut i32,
    out_den: *mut i32,
    num: i64,
    den: i64,
    max: i64,
) -> i32 {
    if out_num.is_null() || out_den.is_null() {
        return 0;
    }
    let (q, exact) = reduce(i128::from(num), i128::from(den), max);
    // SAFETY: 调用者提供两个有效的输出位置，计算完成后一次写回。
    unsafe {
        out_num.write(q.num);
        out_den.write(q.den)
    }
    i32::from(exact)
}
fn product(a: i32, b: i32) -> i128 {
    i128::from(a) * i128::from(b)
}
fn fraction(n: i128, d: i128) -> Q {
    reduce(n, d, i64::from(i32::MAX)).0
}
#[unsafe(no_mangle)]
extern "C" fn av_mul_q(a: Q, b: Q) -> Q {
    fraction(product(a.num, b.num), product(a.den, b.den))
}
#[unsafe(no_mangle)]
extern "C" fn av_div_q(a: Q, b: Q) -> Q {
    fraction(product(a.num, b.den), product(a.den, b.num))
}
#[unsafe(no_mangle)]
extern "C" fn av_add_q(a: Q, b: Q) -> Q {
    fraction(
        product(a.num, b.den) + product(b.num, a.den),
        product(a.den, b.den),
    )
}
#[unsafe(no_mangle)]
extern "C" fn av_sub_q(a: Q, b: Q) -> Q {
    fraction(
        product(a.num, b.den) - product(b.num, a.den),
        product(a.den, b.den),
    )
}

#[unsafe(no_mangle)]
pub(crate) extern "C" fn av_d2q(value: f64, max: i32) -> Q {
    if value.is_nan() {
        return INVALID;
    }
    if value.abs() > f64::from(i32::MAX) + 3. {
        return Q {
            num: if value < 0. { -1 } else { 1 },
            den: 0,
        };
    }
    let exp = ((value.to_bits() >> 52) & 2047).saturating_sub(1023);
    let den = 1i128 << (62 - exp);
    let num = (value * den as f64 + 0.5).floor() as i128;
    reduce(num, den, i64::from(max)).0
}

#[unsafe(no_mangle)]
extern "C" fn av_gcd_q(a: Q, b: Q, max_den: i32, default: Q) -> Q {
    let gcd = av_gcd(i64::from(a.den), i64::from(b.den));
    if gcd == 0 {
        return default;
    }
    let lcm = i64::from(a.den) / gcd * i64::from(b.den);
    if lcm >= i64::from(max_den) || lcm < i64::from(i32::MIN) {
        return default;
    }
    Q {
        num: av_gcd(i64::from(a.num), i64::from(b.num)) as i32,
        den: lcm as i32,
    }
}

#[unsafe(no_mangle)]
extern "C" fn av_nearer_q(q: Q, a: Q, b: Q) -> i32 {
    // 统一分母比较绝对误差，不提前对分数或时间戳舍入。
    let left = ((product(q.num, a.den) - product(q.den, a.num)) * i128::from(b.den)).abs();
    let right = ((product(q.num, b.den) - product(q.den, b.num)) * i128::from(a.den)).abs();
    right.cmp(&left) as i32
}
#[unsafe(no_mangle)]
unsafe extern "C" fn av_find_nearest_q_idx(q: Q, list: *const Q) -> i32 {
    if list.is_null() {
        return 0;
    }
    let mut nearest = 0;
    // SAFETY: 调用者提供以 den==0 结尾的有效数组。距离相同时选择最先出现者。
    unsafe {
        for i in 0..i32::MAX {
            let v = list.add(i as usize).read();
            if v.den == 0 {
                break;
            }
            if av_nearer_q(q, v, *list.add(nearest as usize)) > 0 {
                nearest = i
            }
        }
    }
    nearest
}

#[unsafe(no_mangle)]
extern "C" fn av_q2intfloat(q: Q) -> u32 {
    let n = u128::from(q.num.unsigned_abs());
    let d = u128::from(q.den.unsigned_abs());
    let sign = u32::from((q.num < 0) ^ (q.den < 0)) << 31;
    if n == 0 {
        return if d == 0 { 0xffc00000 } else { 0 };
    }
    if d == 0 {
        return sign | 0x7f800000;
    }
    // 手工按最近值舍入，恰居中时远离零；直接转换为 f32 会采用偶数舍入。
    let mantissa = |shift: i32| {
        let (a, b) = if shift < 0 {
            (n, d << (-shift))
        } else {
            (n << shift, d)
        };
        ((a + b / 2) / b) as u32
    };
    let mut shift = 23 + d.ilog2() as i32 - n.ilog2() as i32;
    let m = mantissa(shift);
    shift += i32::from(m < 1 << 23) - i32::from(m >= 1 << 24);
    sign | (((150 - shift) as u32) << 23) | (mantissa(shift) - (1 << 23))
}

#[unsafe(no_mangle)]
extern "C" fn av_add_stable(tb: Q, ts: i64, step: Q, inc: i64) -> i64 {
    let step = if inc == 1 {
        step
    } else {
        av_mul_q(
            step,
            Q {
                num: inc as i32,
                den: 1,
            },
        )
    };
    let m = product(step.num, tb.den) as i64;
    let d = product(step.den, tb.num) as i64;
    if d == 0 {
        return ts;
    }
    if m % d == 0
        && let Some(next) = ts.checked_add(m / d)
    {
        return next;
    }
    if m < d {
        return ts;
    }
    let old = av_rescale_q(ts, tb, step);
    let old_ts = av_rescale_q(old, step, tb);
    if matches!(old, i64::MIN | i64::MAX) || old_ts == i64::MIN {
        return ts;
    }
    av_rescale_q(old + 1, step, tb).saturating_add(ts.saturating_sub(old_ts))
}

#[unsafe(no_mangle)]
unsafe extern "C" fn av_rescale_delta(
    input: Q,
    ts: i64,
    sample: Q,
    duration: i32,
    last: *mut i64,
    output: Q,
) -> i64 {
    // SAFETY: last 由调用者独占，保留前一批处理后的样本位置。
    let Some(last) = (unsafe { last.as_mut() }) else {
        return i64::MIN;
    };
    if ts == i64::MIN
        || duration < 0
        || [input, sample, output]
            .iter()
            .any(|q| q.num <= 0 || q.den <= 0)
    {
        return i64::MIN;
    }
    let duration = i64::from(duration);
    if *last != i64::MIN
        && duration > 0
        && product(input.num, output.den) > product(output.num, input.den)
        && let Some(twice) = ts.checked_mul(2)
    {
        let low = av_rescale_q_rnd(twice.saturating_sub(1), input, sample, 2) >> 1;
        let high =
            av_rescale_q_rnd(twice.saturating_add(1), input, sample, 3).saturating_add(1) >> 1;
        if low <= high
            && i128::from(*last) >= 2 * i128::from(low) - i128::from(high)
            && i128::from(*last) <= 2 * i128::from(high) - i128::from(low)
        {
            let here = (*last).clamp(low, high);
            *last = here.saturating_add(duration);
            return av_rescale_q(here, sample, output);
        }
    }
    *last = av_rescale_q(ts, input, sample).saturating_add(duration);
    av_rescale_q(ts, input, output)
}

#[repr(C)]
struct LogClass {
    name: *const std::ffi::c_char,
    item: Option<unsafe extern "C" fn(*mut std::ffi::c_void) -> *const std::ffi::c_char>,
    options: *const std::ffi::c_void,
    version: i32,
    offset: i32,
    parent: i32,
    category: i32,
}
unsafe fn class<'a>(ctx: *mut std::ffi::c_void) -> Option<&'a LogClass> {
    // SAFETY: av_log 的非空上下文应以有效的 AVClass 指针开头，生命周期覆盖调用。
    if ctx.is_null() {
        return None;
    }
    // SAFETY: 调用方已保证对象的首字段指向其仍有效的类。
    unsafe { ctx.cast::<*const LogClass>().read().as_ref() }
}
#[unsafe(no_mangle)]
unsafe extern "C" fn av_default_item_name(ctx: *mut std::ffi::c_void) -> *const std::ffi::c_char {
    // SAFETY: 按 AVClass 约定读取类名称，返回对象拥有的只读指针。
    unsafe { class(ctx).map_or(std::ptr::null(), |c| c.name) }
}
#[unsafe(no_mangle)]
unsafe extern "C" fn av_default_get_category(ctx: *mut std::ffi::c_void) -> i32 {
    // SAFETY: 调用期间对象和所属 AVClass 有效，仅读取类别。
    unsafe { class(ctx).map_or(0, |c| c.category) }
}

pub(crate) mod log;
