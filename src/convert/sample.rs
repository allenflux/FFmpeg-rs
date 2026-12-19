// SPDX-License-Identifier: LGPL-2.1-or-later
//! 采样格式编号和缓冲区布局遵循 libavutil/samplefmt.h。
use super::*;

const NAMES: [&CStr; 13] = [
    c"u8", c"s16", c"s32", c"flt", c"dbl", c"u8p", c"s16p", c"s32p", c"fltp", c"dblp", c"s64",
    c"s64p", c"dsd",
];
pub(crate) const COUNT: usize = NAMES.len();
const WIDTH: [i32; 13] = [1, 2, 4, 4, 8, 1, 2, 4, 4, 8, 8, 8, 1];
const ALT: [i32; 13] = [5, 6, 7, 8, 9, 0, 1, 2, 3, 4, 11, 10, 12];

#[unsafe(no_mangle)]
pub(crate) extern "C" fn av_get_sample_fmt_name(fmt: i32) -> *const c_char {
    NAMES.get(fmt as usize).map_or(null(), |s| s.as_ptr())
}

#[unsafe(no_mangle)]
pub(crate) unsafe extern "C" fn av_get_sample_fmt(name: *const c_char) -> i32 {
    if name.is_null() {
        return -1;
    }
    // SAFETY: 非空名称是有效的零结尾字符串。
    let name = unsafe { CStr::from_ptr(name) };
    NAMES
        .iter()
        .position(|&s| s == name)
        .map_or(-1, |v| v as i32)
}

#[unsafe(no_mangle)]
pub(crate) extern "C" fn av_get_bytes_per_sample(fmt: i32) -> i32 {
    WIDTH.get(fmt as usize).copied().unwrap_or(0)
}
#[unsafe(no_mangle)]
pub(crate) extern "C" fn av_sample_fmt_is_planar(fmt: i32) -> i32 {
    i32::from(matches!(fmt, 5..=9 | 11))
}
#[unsafe(no_mangle)]
extern "C" fn av_get_alt_sample_fmt(fmt: i32, planar: i32) -> i32 {
    match ALT.get(fmt as usize) {
        None => -1,
        Some(_) if av_sample_fmt_is_planar(fmt) == planar => fmt,
        Some(&alt) => alt,
    }
}
#[unsafe(no_mangle)]
pub(crate) extern "C" fn av_get_packed_sample_fmt(fmt: i32) -> i32 {
    av_get_alt_sample_fmt(fmt, 0)
}
#[unsafe(no_mangle)]
extern "C" fn av_get_planar_sample_fmt(fmt: i32) -> i32 {
    av_get_alt_sample_fmt(fmt, 1)
}
#[unsafe(no_mangle)]
unsafe extern "C" fn av_get_sample_fmt_string(
    buf: *mut c_char,
    size: i32,
    fmt: i32,
) -> *mut c_char {
    let text = if fmt < 0 {
        "name   depth".to_owned()
    } else if let Some(name) = NAMES.get(fmt as usize) {
        format!(
            "{:<6}   {:2} ",
            name.to_string_lossy(),
            8 * av_get_bytes_per_sample(fmt)
        )
    } else {
        return buf;
    };
    // SAFETY: 缓冲区大小由调用方给出。
    unsafe {
        print(buf, size.max(0) as usize, &text);
    }
    buf
}

fn planes(fmt: i32, ch: i32) -> i32 {
    if av_sample_fmt_is_planar(fmt) != 0 {
        ch
    } else {
        1
    }
}

#[unsafe(no_mangle)]
pub(crate) unsafe extern "C" fn av_samples_get_buffer_size(
    line: *mut i32,
    ch: i32,
    mut n: i32,
    fmt: i32,
    mut unit: i32,
) -> i32 {
    let width = av_get_bytes_per_sample(fmt);
    if width == 0 || ch <= 0 || n <= 0 || unit < 0 {
        return EINVAL;
    }
    if unit == 0 {
        let Some(padded) = align(n, 32) else {
            return EINVAL;
        };
        n = padded;
        unit = 1;
    }
    // 与原接口一致，给每个通道留出一个对齐单元的余量。
    if ch > i32::MAX / unit
        || i64::from(ch) * i64::from(n) > i64::from((i32::MAX - unit * ch) / width)
    {
        return EINVAL;
    }
    let count = planes(fmt, ch);
    let Some(stride) = align(n * width * (ch / count), unit) else {
        return EINVAL;
    };
    if !line.is_null() {
        // SAFETY: 非空时为调用方提供的行距输出指针。
        unsafe {
            line.write(stride);
        }
    }
    stride * count
}

#[unsafe(no_mangle)]
pub(crate) unsafe extern "C" fn av_samples_fill_arrays(
    data: *mut *mut u8,
    line: *mut i32,
    buf: *const u8,
    ch: i32,
    n: i32,
    fmt: i32,
    unit: i32,
) -> i32 {
    if data.is_null() {
        return EINVAL;
    }
    let mut stride = 0;
    // SAFETY: 行距写入局部变量，不访问外部缓冲区。
    let size = unsafe { av_samples_get_buffer_size(&mut stride, ch, n, fmt, unit) };
    if size < 0 {
        return size;
    }
    // SAFETY: 调用方为每个平面提供一个指针槽，非空 buf 至少有 size 字节。
    unsafe {
        if !line.is_null() {
            line.write(stride);
        }
        for i in 0..planes(fmt, ch) as usize {
            data.add(i).write(if buf.is_null() {
                null_mut()
            } else {
                buf.add(i * stride as usize).cast_mut()
            });
        }
    }
    size
}

#[unsafe(no_mangle)]
pub(crate) unsafe extern "C" fn av_samples_alloc(
    data: *mut *mut u8,
    line: *mut i32,
    ch: i32,
    n: i32,
    fmt: i32,
    unit: i32,
) -> i32 {
    if data.is_null() {
        return EINVAL;
    }
    // SAFETY: 空行距参数只查询大小。
    let size = unsafe { av_samples_get_buffer_size(null_mut(), ch, n, fmt, unit) };
    if size < 0 {
        return size;
    }
    let buf = av_malloc(size as usize);
    if buf.is_null() {
        return ENOMEM;
    }
    // SAFETY: 刚分配的连续缓冲区满足所有平面的大小要求，调用方保证指针数组可写。
    unsafe {
        buf.cast::<u8>().write_bytes(silence(fmt), size as usize);
        av_samples_fill_arrays(data, line, buf.cast(), ch, n, fmt, unit)
    }
}

#[unsafe(no_mangle)]
pub(crate) unsafe extern "C" fn av_samples_alloc_array_and_samples(
    slot: *mut *mut *mut u8,
    line: *mut i32,
    ch: i32,
    n: i32,
    fmt: i32,
    unit: i32,
) -> i32 {
    if slot.is_null() {
        return EINVAL;
    }
    // SAFETY: slot 是独占输出地址，仅在数据和平面表都成功时交付所有权。
    unsafe {
        slot.write(null_mut());
        let size = av_samples_get_buffer_size(null_mut(), ch, n, fmt, unit);
        if size < 0 {
            return size;
        }
        let data: *mut *mut u8 = av_calloc(planes(fmt, ch) as usize, size_of::<*mut u8>()).cast();
        if data.is_null() {
            return ENOMEM;
        }
        let result = av_samples_alloc(data, line, ch, n, fmt, unit);
        if result < 0 {
            av_free(data.cast());
        } else {
            slot.write(data);
        }
        result
    }
}

fn silence(fmt: i32) -> u8 {
    match fmt {
        0 | 5 => 0x80,
        12 => 0x69,
        _ => 0,
    }
}

#[allow(clippy::too_many_arguments)]
unsafe fn transfer(
    dst: *const *mut u8,
    src: *const *const u8,
    to: i32,
    from: i32,
    n: i32,
    ch: i32,
    fmt: i32,
) -> i32 {
    let width = av_get_bytes_per_sample(fmt);
    if dst.is_null() || to < 0 || from < 0 || n < 0 || ch <= 0 || width == 0 {
        return EINVAL;
    }
    let count = planes(fmt, ch);
    let Some(step) = width.checked_mul(ch / count) else {
        return EINVAL;
    };
    if from
        .max(to)
        .checked_add(n)
        .and_then(|end| end.checked_mul(step))
        .is_none()
    {
        return EINVAL;
    }
    if n == 0 {
        return 0;
    }
    // SAFETY: 调用方保证各平面的样本范围有效。按平面复制且允许源和目标重叠。
    unsafe {
        for i in 0..count as usize {
            let d = *dst.add(i);
            if d.is_null() {
                return EINVAL;
            }
            let d = d.add((to * step) as usize);
            if src.is_null() {
                d.write_bytes(silence(fmt), (n * step) as usize);
            } else {
                let s = *src.add(i);
                if s.is_null() {
                    return EINVAL;
                }
                ptr::copy(s.add((from * step) as usize), d, (n * step) as usize);
            }
        }
    }
    0
}

#[unsafe(no_mangle)]
pub(crate) unsafe extern "C" fn av_samples_copy(
    dst: *const *mut u8,
    src: *const *const u8,
    to: i32,
    from: i32,
    n: i32,
    ch: i32,
    fmt: i32,
) -> i32 {
    if src.is_null() {
        return EINVAL;
    }
    // SAFETY: 源和目标缓冲区均由调用方提供，内部验证偏移和长度。
    unsafe { transfer(dst, src, to, from, n, ch, fmt) }
}

#[unsafe(no_mangle)]
pub(crate) unsafe extern "C" fn av_samples_set_silence(
    dst: *const *mut u8,
    offset: i32,
    n: i32,
    ch: i32,
    fmt: i32,
) -> i32 {
    // SAFETY: 调用方提供目标平面，空源代表填充静音。
    unsafe { transfer(dst, null(), offset, 0, n, ch, fmt) }
}
