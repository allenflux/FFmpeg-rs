// SPDX-License-Identifier: LGPL-2.1-or-later
//! libavutil 的浮点、定点向量回调表和线性最小二乘模型。
//! 保留原函数表顺序。标量循环也支持输入输出重叠的原位操作。
use crate::avutil::av_malloc;
use std::ffi::c_void;

macro_rules! floats {
    ($t:ty,$mul:ident,$mac:ident,$scale:ident,$dot:ident,$len:ty) => {
        unsafe extern "C" fn $mul(dst: *mut $t, a: *const $t, b: *const $t, n: i32) {
            // SAFETY: 三个向量按接口保证各有 n 个元素。
            unsafe {
                for i in 0..n.max(0) as usize {
                    *dst.add(i) = *a.add(i) * *b.add(i)
                }
            }
        }
        unsafe extern "C" fn $mac(dst: *mut $t, a: *const $t, k: $t, n: i32) {
            // SAFETY: 累加目标已经初始化，长度与源相同。
            unsafe {
                for i in 0..n.max(0) as usize {
                    *dst.add(i) += *a.add(i) * k
                }
            }
        }
        unsafe extern "C" fn $scale(dst: *mut $t, a: *const $t, k: $t, n: i32) {
            // SAFETY: 两个向量的范围均由上层提供。
            unsafe {
                for i in 0..n.max(0) as usize {
                    *dst.add(i) = *a.add(i) * k
                }
            }
        }
        unsafe extern "C" fn $dot(a: *const $t, b: *const $t, n: $len) -> $t {
            let mut sum = 0.;
            // SAFETY: 两个只读向量的范围与 n 一致。
            unsafe {
                for i in 0..n {
                    sum += *a.add(i as usize) * *b.add(i as usize)
                }
            }
            sum
        }
    };
}
floats!(f32, fmul, fmac, fscale, fdot, i32);
floats!(f64, dmul, dmac, dscale, ddot, usize);
unsafe extern "C" fn fwindow(dst: *mut f32, a: *const f32, b: *const f32, w: *const f32, n: i32) {
    let n = n.max(0) as usize;
    // SAFETY: 两段输入各有 n 项，窗和输出有 2n 项，先保存对称位置再写回。
    unsafe {
        for i in 0..n {
            let j = n - 1 - i;
            let (x, y, l, r) = (*a.add(i), *b.add(j), *w.add(i), *w.add(n + j));
            *dst.add(i) = x * r - y * l;
            *dst.add(n + j) = x * l + y * r
        }
    }
}
unsafe extern "C" fn fadd(dst: *mut f32, a: *const f32, b: *const f32, c: *const f32, n: i32) {
    // SAFETY: 四个向量各有 n 个元素。
    unsafe {
        for i in 0..n.max(0) as usize {
            *dst.add(i) = *a.add(i) * *b.add(i) + *c.add(i)
        }
    }
}
unsafe extern "C" fn frev(dst: *mut f32, a: *const f32, b: *const f32, n: i32) {
    // SAFETY: 第二个输入按反向顺序读取。
    unsafe {
        for i in 0..n.max(0) as usize {
            *dst.add(i) = *a.add(i) * *b.add(n as usize - 1 - i)
        }
    }
}
unsafe extern "C" fn fbutterfly(a: *mut f32, b: *mut f32, n: i32) {
    // SAFETY: 原接口要求两个独立的可写数组。
    unsafe {
        for i in 0..n.max(0) as usize {
            let (x, y) = (*a.add(i), *b.add(i));
            *a.add(i) = x + y;
            *b.add(i) = x - y
        }
    }
}
fn round(v: i64) -> i32 {
    (v.wrapping_add(1 << 30) >> 31) as i32
}
unsafe fn overlap(a: *const i32, b: *const i32, w: *const i32, n: i32, write: impl Fn(usize, i64)) {
    let n = n.max(0) as usize;
    // SAFETY: 每次读取一对输入以及两侧窗系数，由回调写入对称的输出位置。
    unsafe {
        for i in 0..n {
            let j = n - 1 - i;
            let (x, y, l, r) = (
                *a.add(i) as i64,
                *b.add(j) as i64,
                *w.add(i) as i64,
                *w.add(n + j) as i64,
            );
            write(i, (x * r).wrapping_sub(y * l));
            write(n + j, (x * l).wrapping_add(y * r))
        }
    }
}
unsafe extern "C" fn iwindow(dst: *mut i32, a: *const i32, b: *const i32, w: *const i32, n: i32) {
    // SAFETY: 输出有 2n 个整数。
    unsafe { overlap(a, b, w, n, |i, x| *dst.add(i) = round(x)) }
}
unsafe extern "C" fn iscaled(
    dst: *mut i16,
    a: *const i32,
    b: *const i32,
    w: *const i32,
    n: i32,
    bits: u8,
) {
    let bits = bits.min(31);
    let bias = (1i64 << bits) >> 1;
    // SAFETY: 先按定点精度舍入，再缩放并限幅到有符号 16 位输出。
    unsafe {
        overlap(a, b, w, n, |i, x| {
            let r = x.wrapping_add(1 << 30) >> 31;
            *dst.add(i) = ((r + bias) >> bits).clamp(-32768, 32767) as i16
        })
    }
}
unsafe extern "C" fn imul(dst: *mut i32, a: *const i32, b: *const i32, n: i32) {
    // SAFETY: 所有向量均至少有 n 个整数。
    unsafe {
        for i in 0..n.max(0) as usize {
            *dst.add(i) = round(*a.add(i) as i64 * *b.add(i) as i64)
        }
    }
}
unsafe extern "C" fn irev(dst: *mut i32, a: *const i32, b: *const i32, n: i32) {
    // SAFETY: 第二个输入逆序读取，计算时扩展到 64 位。
    unsafe {
        for i in 0..n.max(0) as usize {
            *dst.add(i) = round(*a.add(i) as i64 * *b.add(n as usize - 1 - i) as i64)
        }
    }
}
unsafe extern "C" fn iadd(dst: *mut i32, a: *const i32, b: *const i32, c: *const i32, n: i32) {
    // SAFETY: 各向量均有 n 项，保留原来的整数回绕语义。
    unsafe {
        for i in 0..n.max(0) as usize {
            *dst.add(i) = round(*a.add(i) as i64 * *b.add(i) as i64).wrapping_add(*c.add(i))
        }
    }
}
unsafe extern "C" fn idot(a: *const i32, b: *const i32, n: i32) -> i32 {
    let mut sum = 0i64;
    // SAFETY: 只读两个 n 元素输入。
    unsafe {
        for i in 0..n.max(0) as usize {
            sum = sum.wrapping_add(*a.add(i) as i64 * *b.add(i) as i64)
        }
    }
    round(sum)
}
unsafe extern "C" fn ibutterfly(a: *mut i32, b: *mut i32, n: i32) {
    // SAFETY: 两个数组等长且不重叠。
    unsafe {
        for i in 0..n.max(0) as usize {
            let (x, y) = (*a.add(i), *b.add(i));
            *a.add(i) = x.wrapping_add(y);
            *b.add(i) = x.wrapping_sub(y)
        }
    }
}
macro_rules! vtable{
    ($name:ident,$($f:ident),+)=>{
        #[unsafe(no_mangle)]
        extern "C" fn $name(_strict:i32)->*mut c_void{
            let table=[$($f as *const c_void),+];
            let p=av_malloc(size_of_val(&table));
            // SAFETY: 本版两个目标平台的函数指针与数据指针同宽，顺序依据原始回调表。
            unsafe{if !p.is_null(){std::ptr::copy_nonoverlapping(table.as_ptr(),p.cast(),table.len())}}p
        }
    }
}
vtable!(
    avpriv_float_dsp_alloc,
    fmul,
    fmac,
    dmac,
    fscale,
    dscale,
    fwindow,
    fadd,
    frev,
    fbutterfly,
    fdot,
    dmul,
    ddot
);
vtable!(
    avpriv_alloc_fixed_dsp,
    iscaled,
    iwindow,
    imul,
    irev,
    iadd,
    idot,
    ibutterfly
);

#[repr(C, align(32))]
struct Model {
    covariance: [[f64; 36]; 36],
    coeff: [[f64; 32]; 32],
    variance: [f64; 32],
    n: i32,
    update: unsafe extern "C" fn(*mut Model, *const f64),
    evaluate: unsafe extern "C" fn(*const Model, *const f64, i32) -> f64,
}
unsafe extern "C" fn update(p: *mut Model, data: *const f64) {
    // SAFETY: 训练向量包括目标值和 n 个自变量，仅更新协方差上三角。
    unsafe {
        let m = &mut *p;
        let n = m.n.clamp(0, 32) as usize;
        let x = std::slice::from_raw_parts(data, n + 1);
        for (i, &factor) in x.iter().enumerate() {
            for (dest, &v) in m.covariance[i][i..=n].iter_mut().zip(&x[i..]) {
                *dest += factor * v;
            }
        }
    }
}
unsafe extern "C" fn evaluate(p: *const Model, data: *const f64, order: i32) -> f64 {
    if !(0..32).contains(&order) {
        return 0.;
    }
    // SAFETY: 已验证阶数。原接口的输入数组包含 order + 1 项。
    unsafe {
        ddot(
            (*p).coeff[order as usize].as_ptr(),
            data,
            order as usize + 1,
        )
    }
}
#[unsafe(no_mangle)]
unsafe extern "C" fn avpriv_init_lls(p: *mut Model, n: i32) {
    if p.is_null() {
        return;
    }
    // SAFETY: 上层按原版 LLSModel 对齐并分配，回调和数值状态一次写入。
    unsafe {
        p.write(Model {
            covariance: [[0.; 36]; 36],
            coeff: [[0.; 32]; 32],
            variance: [0.; 32],
            n: n.clamp(0, 32),
            update,
            evaluate,
        })
    }
}
#[unsafe(no_mangle)]
unsafe extern "C" fn avpriv_solve_lls(p: *mut Model, threshold: f64, min: u16) {
    // SAFETY: 模型在求解期间由调用者独占。
    let Some(m) = (unsafe { p.as_mut() }) else {
        return;
    };
    let n = m.n.clamp(0, 32) as usize;
    let a = &mut m.covariance;
    // 用未占用的下三角存放 Cholesky 因子，原始统计量仍可继续累积。
    for i in 0..n {
        for j in i..n {
            let mut sum = a[i + 1][j + 1];
            for (&x, &y) in a[i + 1][..i].iter().zip(&a[j + 1]) {
                sum -= x * y
            }
            a[j + 1][i] = if i == j {
                if sum < threshold { 1. } else { sum.sqrt() }
            } else {
                sum / a[i + 1][i]
            }
        }
    }
    for i in 0..n {
        let mut sum = a[0][i + 1];
        for (&x, &y) in a[i + 1][..i].iter().zip(&m.coeff[0]) {
            sum -= x * y
        }
        m.coeff[0][i] = sum / a[i + 1][i]
    }
    for j in (min as usize..n).rev() {
        for i in (0..=j).rev() {
            let mut sum = m.coeff[0][i];
            for k in i + 1..=j {
                sum -= a[k + 1][i] * m.coeff[j][k]
            }
            m.coeff[j][i] = sum / a[i + 1][i];
        }
        let mut var = a[0][0];
        for i in 0..=j {
            let mut sum = m.coeff[j][i] * a[i + 1][i + 1] - 2. * a[0][i + 1];
            for k in 0..i {
                sum += 2. * m.coeff[j][k] * a[k + 1][i + 1]
            }
            var += m.coeff[j][i] * sum
        }
        m.variance[j] = var
    }
}
