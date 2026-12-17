// SPDX-License-Identifier: LGPL-2.1-or-later
//! 9.1.git 的图像、采样和转换接口。外部缓冲区的长度和生存期由调用方保证。
//! 仅支持本库创建的上下文，同一上下文的操作必须串行执行。

use crate::avutil::{av_calloc, av_free, av_malloc, av_mallocz};
use std::ffi::{CStr, c_char, c_void};
use std::ptr::{self, null, null_mut};

mod color;
pub(crate) use color::parse_color;
mod csp;
mod display;
pub(crate) mod image;
pub(crate) mod layout;
pub(crate) mod pixels;
mod resample;
pub(crate) use resample::{AudioResampler, FilterResampler, ResampleOptions, audio_matrix};
pub(crate) mod sample;
pub(crate) mod scale;
mod vector;

pub(crate) fn scale_format(fmt: i32) -> bool {
    image::descriptor(fmt).is_some()
}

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
    unsafe {
        match scale::option(obj, name, Some(value)) {
            Ok(_) => Ok(()),
            Err(EINVAL) => Err(EINVAL),
            _ => resample::set_option(obj, name, value),
        }
    }
}

pub(crate) unsafe fn get_option(obj: *const c_void, name: *const c_char) -> Result<String, i32> {
    // SAFETY: 仅访问已登记并在本次调用中有效的上下文。
    unsafe {
        match scale::option(obj.cast_mut(), name, None) {
            Err(e) if e != EINVAL => resample::get_option(obj, name),
            result => result,
        }
    }
}

#[repr(C)]
struct Class {
    name: *const c_char,
    item: extern "C" fn(*const c_void) -> *const c_char,
    options: *const c_void,
    version: i32,
    log: i32,
    parent: i32,
    category: i32,
    methods: [*const c_void; 4],
    state: i32,
}
// SAFETY: 类描述符不含运行时可变状态或短期引用。
unsafe impl Sync for Class {}
const fn class(
    name: &CStr,
    category: i32,
    item: extern "C" fn(*const c_void) -> *const c_char,
) -> Class {
    Class {
        name: name.as_ptr(),
        item,
        options: null(),
        version: (61 << 16) | (22 << 8) | 100,
        log: 0,
        parent: 0,
        category,
        methods: [null(); 4],
        state: 0,
    }
}
extern "C" fn sws_name(_obj: *const c_void) -> *const c_char {
    c"swscaler".as_ptr()
}
extern "C" fn swr_name(_obj: *const c_void) -> *const c_char {
    c"SWR".as_ptr()
}
static SWS: Class = class(c"SWScaler", 9, sws_name);
static SWR: Class = class(c"SWResampler", 10, swr_name);
#[unsafe(no_mangle)]
extern "C" fn sws_get_class() -> *const Class {
    &SWS
}
#[unsafe(no_mangle)]
extern "C" fn swr_get_class() -> *const Class {
    &SWR
}

pub(crate) fn grain_info(fmt: i32) -> Option<(i32, i32, i32)> {
    image::descriptor(fmt).map(|d| (i32::from(d.sx), i32::from(d.sy), d.comp[0].depth))
}
