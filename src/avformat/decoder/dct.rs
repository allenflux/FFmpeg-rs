// SPDX-License-Identifier: LGPL-2.1-or-later
//! 8 位采样的 8×8 离散余弦变换。正变换按 FFmpeg 约定额外放大八倍。
//! 用正交基做两次可分离的一维变换，末尾四舍五入，和定点 SIMD 的结果可能相差一个量化单位。
use super::*;
type Block = unsafe extern "C" fn(*mut i16);
type Pixels = unsafe extern "C" fn(*mut i16, *const u8, isize);
#[repr(C)]
struct Dct {
    class: *const catalog::Class,
    inverse: Option<Block>,
    permutation: [u8; 64],
    forward: Option<Block>,
    dct_algo: i32,
    idct_algo: i32,
    pixels: Option<Pixels>,
    bits: i32,
    unaligned: Option<Pixels>,
}
static CLASS: catalog::Class = catalog::class(c"AVDCT", label, 0);
unsafe extern "C" fn label(_: *const c_void) -> *const c_char {
    c"AVDCT".as_ptr()
}
#[unsafe(no_mangle)]
extern "C" fn avcodec_dct_get_class() -> *const catalog::Class {
    &CLASS
}
#[unsafe(no_mangle)]
extern "C" fn avcodec_dct_alloc() -> *mut Dct {
    let p = av_mallocz(size_of::<Dct>()).cast::<Dct>();
    // SAFETY: 已零初始化结构，回调字段均允许为空。
    if let Some(d) = unsafe { p.as_mut() } {
        d.class = &CLASS;
        d.bits = 8;
    }
    p
}
unsafe extern "C" fn pixels(dst: *mut i16, src: *const u8, step: isize) {
    if dst.is_null() || src.is_null() {
        return;
    }
    // SAFETY: 调用方提供八行，每行至少八字节。输出为连续 64 个元素。
    unsafe {
        for y in 0..8 {
            for x in 0..8 {
                *dst.add(8 * y + x) =
                    i16::from(*src.offset((y as isize).wrapping_mul(step)).add(x));
            }
        }
    }
}
fn transform(data: &mut [i16; 64], inverse: bool) {
    static BASIS: std::sync::LazyLock<[[f64; 8]; 8]> = std::sync::LazyLock::new(|| {
        std::array::from_fn(|u| {
            std::array::from_fn(|x| {
                if u == 0 {
                    1. / 8f64.sqrt()
                } else {
                    0.5 * ((2 * x + 1) as f64 * u as f64 * std::f64::consts::PI / 16.).cos()
                }
            })
        })
    });
    let weight = |u: usize, x: usize| if inverse { BASIS[x][u] } else { BASIS[u][x] };
    let mut tmp = [[0.; 8]; 8];
    for (r, row) in tmp.iter_mut().enumerate() {
        for (u, t) in row.iter_mut().enumerate() {
            *t = (0..8)
                .map(|x| f64::from(data[r * 8 + x]) * weight(u, x))
                .sum::<f64>();
        }
    }
    for (i, d) in data.iter_mut().enumerate() {
        let v = (0..8)
            .map(|x| tmp[x][i % 8] * weight(i / 8, x))
            .sum::<f64>();
        *d = (v * if inverse { 1. } else { 8. }).round() as i16;
    }
}
unsafe extern "C" fn forward(p: *mut i16) {
    // SAFETY: 调用者提供连续可写的 64 个系数。
    if let Some(b) = unsafe { p.cast::<[i16; 64]>().as_mut() } {
        transform(b, false);
    }
}
unsafe extern "C" fn inverse(p: *mut i16) {
    // SAFETY: 调用者提供连续可写的 64 个系数。
    if let Some(b) = unsafe { p.cast::<[i16; 64]>().as_mut() } {
        transform(b, true);
    }
}
#[unsafe(no_mangle)]
unsafe extern "C" fn avcodec_dct_init(p: *mut Dct) -> i32 {
    // SAFETY: 初始化期间上下文由调用方独占。
    let Some(d) = (unsafe { p.as_mut() }) else {
        return EINVAL;
    };
    if d.bits != 8 {
        return ENOSYS;
    }
    d.inverse = Some(inverse);
    d.forward = Some(forward);
    d.permutation = std::array::from_fn(|i| i as u8);
    d.pixels = Some(pixels);
    d.unaligned = Some(pixels);
    0
}
