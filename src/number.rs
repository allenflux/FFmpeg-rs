//! 公开的 128 位整数使用低字在前的 8 个 16 位字，不能直接用 i128 作为 C 参数。
use crate::AVRational;
use std::{
    ffi::{CStr, c_char},
    sync::atomic::{AtomicI32, Ordering},
};
#[repr(C)]
#[derive(Clone, Copy)]
struct Integer {
    v: [u16; 8],
}
impl Integer {
    fn value(self) -> i128 {
        self.v
            .into_iter()
            .rev()
            .fold(0i128, |n, x| n << 16 | x as i128)
    }
    fn new(n: i128) -> Self {
        Self {
            v: std::array::from_fn(|i| (n >> (16 * i)) as u16),
        }
    }
}
macro_rules! op {
    ($func:ident,$op:ident) => {
        #[unsafe(no_mangle)]
        extern "C" fn $func(a: Integer, b: Integer) -> Integer {
            Integer::new(a.value().$op(b.value()))
        }
    };
}
op!(av_add_i, wrapping_add);
op!(av_sub_i, wrapping_sub);
op!(av_mul_i, wrapping_mul);
#[unsafe(no_mangle)]
extern "C" fn av_int2i(n: i64) -> Integer {
    Integer::new(n as i128)
}
#[unsafe(no_mangle)]
extern "C" fn av_i2int(n: Integer) -> i64 {
    n.value() as i64
}
#[unsafe(no_mangle)]
extern "C" fn av_log2_i(n: Integer) -> i32 {
    127 - n.value().leading_zeros() as i32
}
#[unsafe(no_mangle)]
extern "C" fn av_cmp_i(a: Integer, b: Integer) -> i32 {
    a.value().cmp(&b.value()) as i32
}
#[unsafe(no_mangle)]
extern "C" fn av_shr_i(n: Integer, shift: i32) -> Integer {
    let v = n.value() as u128;
    Integer::new(
        if shift < 0 {
            v.checked_shl(shift.unsigned_abs())
        } else {
            v.checked_shr(shift as u32)
        }
        .unwrap_or(0) as i128,
    )
}
#[unsafe(no_mangle)]
extern "C" fn av_div_i(a: Integer, b: Integer) -> Integer {
    Integer::new(if b.value() == 0 {
        0
    } else {
        a.value().wrapping_div(b.value())
    })
}
#[unsafe(no_mangle)]
unsafe extern "C" fn av_mod_i(quot: *mut Integer, a: Integer, b: Integer) -> Integer {
    // SAFETY: 原接口允许省略商。
    unsafe {
        if !quot.is_null() {
            quot.write(av_div_i(a, b))
        }
    }
    if b.value() == 0 {
        a
    } else {
        Integer::new(a.value().wrapping_rem(b.value()))
    }
}
#[unsafe(no_mangle)]
extern "C" fn av_get_time_base_q() -> AVRational {
    AVRational {
        num: 1,
        den: 1_000_000,
    }
}
#[unsafe(no_mangle)]
extern "C" fn av_bessel_i0(x: f64) -> f64 {
    let x = x.abs();
    if x.is_nan() {
        return x;
    }
    if x > 714. {
        return f64::INFINITY;
    }
    if x >= 50. {
        // 大参数使用渐近展开并分两次乘指数，避免中间结果提前溢出。
        let mut term = 1.;
        let mut sum = 1.;
        for k in 1..=16 {
            term *= ((2 * k - 1) * (2 * k - 1)) as f64 / (8. * k as f64 * x);
            sum += term
        }
        let e = (x / 2.).exp();
        return e / (std::f64::consts::TAU * x).sqrt() * sum * e;
    }
    let mut term = 1.;
    let mut sum = 1.;
    for k in 1..=128 {
        term *= x * x / (4. * (k * k) as f64);
        sum += term;
        if term < sum * f64::EPSILON {
            break;
        }
    }
    sum
}

static FLAGS: AtomicI32 = AtomicI32::new(-1);
fn detected() -> i32 {
    #[cfg(target_arch = "aarch64")]
    {
        use std::arch::is_aarch64_feature_detected as has;
        let mut flags = 64 | 32;
        for (available, bit) in [
            (has!("dotprod"), 256),
            (has!("crc"), 1 << 13),
            (has!("aes"), 1 << 19),
            (has!("pmull"), 1 << 17),
            (has!("sha3"), 1 << 18),
            (has!("i8mm"), 512),
            (has!("sve"), 1024),
            (has!("sve2"), 2048),
        ] {
            if available {
                flags |= bit
            }
        }
        flags
    }
    #[cfg(target_arch = "x86_64")]
    {
        use std::arch::is_x86_feature_detected as has;
        let mut flags = 0x101b;
        for (available, bit) in [
            (has!("sse3"), 64),
            (has!("ssse3"), 128),
            (has!("sse4.1"), 256),
            (has!("sse4.2"), 512),
            (has!("avx"), 0x4000),
            (has!("avx2"), 0x8000),
            (has!("fma"), 0x10000),
            (has!("bmi1"), 0x20000),
            (has!("bmi2"), 0x40000),
            (has!("aes"), 0x80000),
            (has!("pclmulqdq"), 0x400000),
            (
                has!("avx512f")
                    && has!("avx512cd")
                    && has!("avx512bw")
                    && has!("avx512dq")
                    && has!("avx512vl"),
                0x100000,
            ),
        ] {
            if available {
                flags |= bit
            }
        }
        flags
    }
    #[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64")))]
    {
        0
    }
}
#[unsafe(no_mangle)]
pub(crate) extern "C" fn av_get_cpu_flags() -> i32 {
    let f = FLAGS.load(Ordering::Relaxed);
    if f == -1 { detected() } else { f }
}
#[unsafe(no_mangle)]
pub(crate) extern "C" fn av_force_cpu_flags(flags: i32) {
    let f = if cfg!(target_arch = "x86_64") && flags & 0x6801cffe != 0 {
        flags | 1
    } else {
        flags
    };
    FLAGS.store(f, Ordering::Relaxed)
}
#[unsafe(no_mangle)]
extern "C" fn av_cpu_max_align() -> usize {
    let f = av_get_cpu_flags();
    if cfg!(target_arch = "x86_64") {
        if f & 0x100000 != 0 {
            64
        } else if f & 0x0801cc00 != 0 {
            32
        } else if f & 0x740803d8 != 0 {
            16
        } else {
            8
        }
    } else if f & 32 != 0 {
        16
    } else {
        8
    }
}
#[unsafe(no_mangle)]
unsafe extern "C" fn av_parse_cpu_caps(p: *mut u32, s: *const c_char) -> i32 {
    if s.is_null() || p.is_null() {
        return -22;
    }
    // SAFETY: 读取零结尾配置，只在整串解析成功后写回。
    let Ok(mut s) = (unsafe { CStr::from_ptr(s) }).to_str() else {
        return -22;
    };
    // SAFETY: 调用者持有一个可读写标志字。
    let mut flags = if s.starts_with(['+', '-']) {
        // SAFETY: 增量修改时保留调用者已有的指令集标志。
        unsafe { *p }
    } else {
        0
    };
    if s.is_empty() {
        return -22;
    }
    while !s.is_empty() {
        let remove = s.starts_with('-');
        if remove || s.starts_with('+') {
            s = &s[1..]
        }
        let i = s.find(['+', '-']).unwrap_or(s.len());
        let (key, left) = s.split_at(i);
        s = left;
        let bits = match key {
            "all" => u32::MAX,
            "none" => 0,
            #[cfg(target_arch = "x86_64")]
            "mmx" => 1,
            _ => {
                let names: &[(&str, u32)] = if cfg!(target_arch = "x86_64") {
                    &[
                        ("mmxext", 2),
                        ("mmx2", 2),
                        ("3dnow", 4),
                        ("sse", 8),
                        ("sse2", 16),
                        ("3dnowext", 32),
                        ("sse3", 64),
                        ("ssse3", 128),
                        ("sse4.1", 256),
                        ("sse4.2", 512),
                        ("xop", 1024),
                        ("fma4", 2048),
                        ("cmov", 4096),
                        ("avx", 16384),
                        ("avx2", 32768),
                        ("fma3", 65536),
                        ("bmi1", 0x20000),
                        ("bmi2", 0x40000),
                        ("aesni", 0x80000),
                        ("avx512", 0x100000),
                        ("avx512icl", 0x200000),
                        ("clmul", 0x400000),
                        ("avxvnni", 0x800000),
                        ("atom", 0x10000000),
                        ("sse2slow", 0x40000000),
                        ("sse3slow", 0x20000000),
                        ("avxslow", 0x8000000),
                        ("pentium2", 0x1001),
                        ("pentium3", 0x100b),
                        ("pentium4", 0x101b),
                    ]
                } else {
                    &[
                        ("armv8", 64),
                        ("neon", 32),
                        ("dotprod", 256),
                        ("i8mm", 512),
                        ("sve", 1024),
                        ("sve2", 2048),
                        ("sme", 4096),
                        ("sme2", 16384),
                    ]
                };
                if let Some((_, v)) = names.iter().find(|e| e.0 == key) {
                    *v
                } else if let Some(n) = key
                    .strip_prefix("0x")
                    .and_then(|k| u32::from_str_radix(k, 16).ok())
                    .or_else(|| key.parse().ok())
                {
                    n
                } else {
                    return -22;
                }
            }
        };
        if remove {
            flags &= !bits
        } else {
            flags |= bits
        }
    }
    // SAFETY: 成功后提交标志字。
    unsafe { *p = flags }
    0
}
#[unsafe(no_mangle)]
extern "C" fn av_assert0_fpu() {
    // 仅 x86 的 MMX 与 x87 共享寄存器，其他目标无对应断言。
    #[cfg(target_arch = "x86_64")]
    {
        let mut env = [0u16; 14];
        // SAFETY: 保存并立即还原 28 字节的 x87 环境，不改变浮点控制字。
        unsafe {
            std::arch::asm!("fnstenv [{0}]","fldenv [{0}]",in(reg)env.as_mut_ptr(),options(nostack))
        }
        if env[4] & 3 != 3 {
            std::process::abort()
        }
    }
}
