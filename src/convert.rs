// SPDX-License-Identifier: LGPL-2.1-or-later
//! 9.1.git 的图像、采样和转换接口。外部缓冲区的长度和生存期由调用方保证。
//! 仅支持本库创建的上下文，同一上下文的操作必须串行执行。

use crate::avutil::{av_calloc, av_free, av_malloc, av_mallocz};
use std::ffi::{CStr, c_char, c_void};
use std::ptr::{self, null, null_mut};

pub(crate) mod image;
pub(crate) mod layout;
mod resample;
pub(crate) mod sample;
mod scale;

const EINVAL: i32 = -22;
const ENOMEM: i32 = -12;

fn align(value: i32, unit: i32) -> Option<i32> {
    if value < 0 || unit <= 0 || !(unit as u32).is_power_of_two() {
        return None;
    }
    Some(value.checked_add(unit - 1)? & !(unit - 1))
}

unsafe fn print(buf: *mut c_char, size: usize, value: &str) -> i32 {
    if size > 0 && !buf.is_null() {
        let n = (size - 1).min(value.len());
        // SAFETY: 调用方提供 size 字节的可写空间，末尾为零字符保留一字节。
        unsafe {
            ptr::copy_nonoverlapping(value.as_ptr(), buf.cast(), n);
            buf.add(n).write(0);
        }
    }
    i32::try_from(value.len()).unwrap_or(EINVAL)
}

#[unsafe(no_mangle)]
extern "C" fn swscale_version() -> u32 {
    (10 << 16) | (6 << 8) | 100
}
#[unsafe(no_mangle)]
extern "C" fn swresample_version() -> u32 {
    (7 << 16) | (7 << 8) | 100
}

pub(crate) unsafe fn set_option(
    obj: *mut c_void,
    name: *const c_char,
    value: &str,
) -> Result<(), i32> {
    // SAFETY: 先由转换模块查询对象注册表，未登记的对象不会被解引用。
    unsafe { resample::set_option(obj, name, value) }
}

pub(crate) unsafe fn get_option(obj: *const c_void, name: *const c_char) -> Result<String, i32> {
    // SAFETY: 仅访问已登记并在本次调用中有效的上下文。
    unsafe { resample::get_option(obj, name) }
}
