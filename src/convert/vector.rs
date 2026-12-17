// SPDX-License-Identifier: LGPL-2.1-or-later
//! 卷积核分配、归一化、移位和调色板展开。
use super::*;
#[repr(C)]
struct Vector {
    coeff: *mut f64,
    len: i32,
}
type Filter = [*mut Vector; 4];
#[unsafe(no_mangle)]
extern "C" fn sws_allocVec(n: i32) -> *mut Vector {
    if n <= 0 || n as usize > crate::limits::memory_bytes() / 64 {
        return null_mut();
    }
    let v = av_malloc(size_of::<Vector>()).cast::<Vector>();
    if !v.is_null() {
        let coeff: *mut f64 = av_calloc(n as usize, 8).cast();
        // SAFETY: 分配失败时释放尚未交给调用者的结构，成功时完整初始化。
        unsafe {
            if coeff.is_null() {
                av_free(v.cast());
                return null_mut();
            }
            v.write(Vector { coeff, len: n });
        }
    }
    v
}
#[unsafe(no_mangle)]
unsafe extern "C" fn sws_freeVec(v: *mut Vector) {
    if !v.is_null() {
        // SAFETY: 结构与系数均由本模块交给调用者，释放后引用失效。
        unsafe {
            av_free((*v).coeff.cast());
            av_free(v.cast());
        }
    }
}
unsafe fn coefficients<'a>(v: *mut Vector) -> Option<&'a mut [f64]> {
    // SAFETY: 调用方保证独占向量及其声明长度内的全部系数。
    unsafe {
        let v = v.as_mut()?;
        if v.len <= 0 || v.coeff.is_null() {
            return None;
        }
        Some(std::slice::from_raw_parts_mut(v.coeff, v.len as usize))
    }
}
#[unsafe(no_mangle)]
unsafe extern "C" fn sws_scaleVec(v: *mut Vector, k: f64) {
    // SAFETY: 在本次调用期间独占全部系数。
    if let Some(a) = unsafe { coefficients(v) } {
        for x in a {
            *x *= k
        }
    }
}
#[unsafe(no_mangle)]
unsafe extern "C" fn sws_normalizeVec(v: *mut Vector, height: f64) {
    // SAFETY: 只在调用期间使用已分配的系数。
    if let Some(a) = unsafe { coefficients(v) } {
        let k = height / a.iter().sum::<f64>();
        for x in a {
            *x *= k
        }
    }
}
#[unsafe(no_mangle)]
extern "C" fn sws_getGaussianVec(variance: f64, quality: f64) -> *mut Vector {
    if variance < 0. || quality < 0. || !(0.0..=1_000_000.).contains(&(variance * quality)) {
        return null_mut();
    }
    let n = (variance * quality + 0.5) as i32 | 1;
    let v = sws_allocVec(n);
    // SAFETY: 只修改新向量，计算完成后交给调用者。
    unsafe {
        if let Some(a) = coefficients(v) {
            for (i, x) in a.iter_mut().enumerate() {
                let d = i as f64 - (n / 2) as f64;
                *x = if d == 0. {
                    1.
                } else {
                    (-0.5 * (d / variance).powi(2)).exp()
                }
            }
            sws_normalizeVec(v, 1.)
        }
    }
    v
}
#[unsafe(no_mangle)]
unsafe extern "C" fn sws_freeFilter(f: *mut Filter) {
    // SAFETY: 四个向量均为独立所有权，部分构造时未分配的槽位为空。
    unsafe {
        if !f.is_null() {
            for v in *f {
                sws_freeVec(v)
            }
            av_free(f.cast());
        }
    }
}
#[unsafe(no_mangle)]
extern "C" fn sws_getDefaultFilter(
    lg: f32,
    cg: f32,
    ls: f32,
    cs: f32,
    h: f32,
    v: f32,
    _verbose: i32,
) -> *mut Filter {
    if [lg, cg, ls, cs, h, v]
        .iter()
        .any(|f| !f.is_finite() || f.abs() > 32768.)
    {
        return null_mut();
    }
    let f = av_mallocz(size_of::<Filter>()).cast::<Filter>();
    if f.is_null() {
        return f;
    }
    // SAFETY: 新建的过滤器逐槽接管系数，失效时全部已分配槽位由统一出口释放。
    unsafe {
        for (i, (blur, sharp, shift)) in [(lg, ls, 0.), (lg, ls, 0.), (cg, cs, h), (cg, cs, v)]
            .into_iter()
            .enumerate()
        {
            let shift = (shift + 0.5) as i32;
            let a = sws_getGaussianVec(blur.into(), 3.);
            (*f)[i] = a;
            let Some(data) = coefficients(a) else {
                sws_freeFilter(f);
                return null_mut();
            };
            if sharp != 0. {
                for x in data.iter_mut() {
                    *x *= -f64::from(sharp)
                }
                data[data.len() / 2] += 1.;
            }
            if shift != 0 {
                let b = sws_allocVec(data.len() as i32 + shift.abs() * 2);
                let Some(buf) = coefficients(b) else {
                    sws_freeFilter(f);
                    return null_mut();
                };
                let pos = (shift.abs() - shift) as usize;
                buf[pos..pos + data.len()].copy_from_slice(data);
                sws_freeVec(a);
                (*f)[i] = b;
            }
            sws_normalizeVec((*f)[i], 1.);
            if coefficients((*f)[i]).is_none_or(|v| v.iter().any(|x| !x.is_finite())) {
                sws_freeFilter(f);
                return null_mut();
            }
        }
    }
    f
}
unsafe fn expand(src: *const u8, dst: *mut u8, n: i32, palette: *const u8, len: usize) {
    if src.is_null() || dst.is_null() || palette.is_null() {
        return;
    }
    for i in 0..n.max(0) as usize {
        // SAFETY: 调用方提供完整的 256 项调色板和 n 个像素的输入输出空间。
        unsafe {
            ptr::copy_nonoverlapping(
                palette.add(4 * usize::from(*src.add(i))),
                dst.add(i * len),
                len,
            );
        }
    }
}
#[unsafe(no_mangle)]
unsafe extern "C" fn sws_convertPalette8ToPacked24(
    src: *const u8,
    dst: *mut u8,
    n: i32,
    p: *const u8,
) {
    // SAFETY: 目标像素长度为三字节。
    unsafe { expand(src, dst, n, p, 3) }
}
#[unsafe(no_mangle)]
unsafe extern "C" fn sws_convertPalette8ToPacked32(
    src: *const u8,
    dst: *mut u8,
    n: i32,
    p: *const u8,
) {
    // SAFETY: 目标像素长度为四字节。
    unsafe { expand(src, dst, n, p, 4) }
}
