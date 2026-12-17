//! av_opt_* 同时服务滤镜和重采样上下文，各模块先核对登记地址再读写对象。
use super::*;
use crate::dict::{Dict, av_dict_iterate, av_dict_set};
use std::{
    collections::HashSet,
    sync::{LazyLock, Mutex},
};

static ACTIVE: LazyLock<Mutex<HashSet<usize>>> = LazyLock::new(Default::default);
const NOT_FOUND: i32 = -i32::from_le_bytes(*b"\xf8OPT");

pub(super) fn track(p: *mut Context) {
    ACTIVE
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .insert(p.addr());
}
impl Drop for Context {
    fn drop(&mut self) {
        ACTIVE
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&ptr::from_ref(self).addr());
    }
}

pub(super) fn pixel(s: &str) -> Fallible<i32> {
    match s {
        "gray" | "gray8" | "8" => Ok(8),
        _ => match s.parse::<i32>() {
            Ok(n) if PIXELS.iter().any(|p| p.0 == n) => Ok(n),
            _ => pixel_id(PixelFormat::from_name(s).ok_or(EINVAL)?),
        },
    }
}
fn recognized(kind: &str, key: &str) -> bool {
    match kind {
        "buffer" => matches!(
            key,
            "video_size"
                | "s"
                | "width"
                | "w"
                | "height"
                | "h"
                | "pix_fmt"
                | "time_base"
                | "pixel_aspect"
                | "sar"
                | "frame_rate"
                | "colorspace"
                | "range"
        ),
        "buffersink" => matches!(key, "pixel_formats" | "pix_fmts"),
        "scale" => matches!(key, "w" | "h" | "width" | "height"),
        "crop" | "pad" => matches!(key, "w" | "h" | "x" | "y" | "width" | "height"),
        "overlay" => matches!(key, "x" | "y"),
        "hstack" | "vstack" => key == "inputs",
        "split" => key == "outputs",
        "format" => key == "pix_fmts",
        "transpose" => key == "dir",
        "setpts" => key == "expr",
        "fade" => matches!(
            key,
            "t" | "type"
                | "s"
                | "start_frame"
                | "n"
                | "nb_frames"
                | "d"
                | "duration"
                | "st"
                | "start_time"
        ),
        _ => false,
    }
}

unsafe fn set(obj: *mut c_void, name: *const c_char, value: &str) -> Fallible<()> {
    if !ACTIVE
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .contains(&obj.addr())
    {
        // SAFETY: 重采样模块也会核对注册表，未知对象不会被强制解释成具体结构。
        return unsafe { crate::convert::set_option(obj, name, value) };
    }
    // SAFETY: 注册表只保存本库分配的滤镜上下文。调用者负责对同一个图串行访问。
    let c = unsafe { &mut *obj.cast::<Context>() };
    // SAFETY: 键名在本次调用期间为有效的 C 字符串。
    let key = unsafe { text(name)? };
    // SAFETY: 上下文的滤镜定义来自只读静态表。
    let kind = unsafe { (*c.filter).kind };
    if !recognized(kind, key) {
        return Err(NOT_FOUND);
    }
    if c.spec.is_some() || value.is_empty() || value.len() > 4096 || value.contains(':') {
        return Err(EINVAL);
    }
    if kind == "buffersink" {
        pixel(value)?;
    }
    c.options.insert(key.to_owned(), value.to_owned());
    Ok(())
}

pub(super) fn merge(c: &Context, args: &str) -> Fallible<String> {
    let mut s = args.to_owned();
    for (name, v) in &c.options {
        if !s.is_empty() {
            s.push(':')
        }
        s.push_str(name);
        s.push('=');
        s.push_str(v);
    }
    if s.len() > 65536 {
        return Err(EINVAL);
    }
    Ok(s)
}

#[unsafe(no_mangle)]
unsafe extern "C" fn av_opt_set(
    obj: *mut c_void,
    name: *const c_char,
    value: *const c_char,
    _flags: i32,
) -> i32 {
    // SAFETY: 传入的键值为 C 字符串，set 仅写入登记的有效对象。
    status(|| unsafe { set(obj, name, text(value)?) })
}
#[unsafe(no_mangle)]
unsafe extern "C" fn av_opt_set_int(
    obj: *mut c_void,
    name: *const c_char,
    value: i64,
    _flags: i32,
) -> i32 {
    // SAFETY: 键名以 NUL 结尾，set 在借用期间完成数值复制。
    status(|| unsafe { set(obj, name, &value.to_string()) })
}
#[unsafe(no_mangle)]
unsafe extern "C" fn av_opt_set_q(
    obj: *mut c_void,
    name: *const c_char,
    q: Ratio,
    _flags: i32,
) -> i32 {
    // SAFETY: 有效键名和独占对象传入统一的选项写入函数。
    status(|| unsafe { set(obj, name, &format!("{}/{}", q.num, q.den)) })
}
#[unsafe(no_mangle)]
unsafe extern "C" fn av_opt_set_image_size(
    obj: *mut c_void,
    name: *const c_char,
    w: i32,
    h: i32,
    _flags: i32,
) -> i32 {
    // SAFETY: set 对临时尺寸字符串只做复制，不保存该字符串的地址。
    status(|| unsafe { set(obj, name, &format!("{w}x{h}")) })
}
#[unsafe(no_mangle)]
unsafe extern "C" fn av_opt_set_pixel_fmt(
    obj: *mut c_void,
    name: *const c_char,
    fmt: i32,
    flags: i32,
) -> i32 {
    // SAFETY: 像素格式通过整型入口写入，沿用同一对象及有效键名。
    unsafe { av_opt_set_int(obj, name, fmt as i64, flags) }
}
#[unsafe(no_mangle)]
unsafe extern "C" fn av_opt_set_video_rate(
    obj: *mut c_void,
    name: *const c_char,
    rate: Ratio,
    flags: i32,
) -> i32 {
    // SAFETY: 帧率和有理数的布局一致，不保留对象引用。
    unsafe { av_opt_set_q(obj, name, rate, flags) }
}
#[unsafe(no_mangle)]
unsafe extern "C" fn av_opt_set_double(
    obj: *mut c_void,
    name: *const c_char,
    value: f64,
    _flags: i32,
) -> i32 {
    if !value.is_finite() {
        return EINVAL;
    }
    // SAFETY: 数值会在临时字符串释放前写入独占的滤镜对象。
    status(|| unsafe { set(obj, name, &value.to_string()) })
}

#[unsafe(no_mangle)]
unsafe extern "C" fn avfilter_init_dict(ctx: *mut Context, dict: *mut *mut Dict) -> i32 {
    // SAFETY: 调用者独占上下文和字典。遍历期间只记录键名，完成初始化后再移除。
    status(|| unsafe {
        let mut consumed = Vec::new();
        if !dict.is_null() {
            let mut prev = ptr::null();
            while let Some(entry) = av_dict_iterate(*dict, prev).as_ref() {
                match set(ctx.cast(), entry.key, text(entry.value)?) {
                    Ok(()) => consumed.push(CStr::from_ptr(entry.key).to_owned()),
                    Err(NOT_FOUND) => {}
                    Err(e) => return Err(e),
                }
                prev = entry;
            }
        }
        init(ctx, "")?;
        // 删除已接管的选项，保留调用方传入的其它键。
        for key in consumed {
            let ret = av_dict_set(dict, key.as_ptr(), ptr::null(), 1);
            if ret < 0 {
                return Err(ret);
            }
        }
        Ok(())
    })
}

unsafe fn get(obj: *const c_void, name: *const c_char) -> Fallible<String> {
    if !ACTIVE
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .contains(&obj.addr())
    {
        // SAFETY: 查询仅在对象已登记且调用方保证存活期间借用对象和键名。
        return unsafe { crate::convert::get_option(obj, name) };
    }
    // SAFETY: 只有本库创建且尚未释放的滤镜能进入此分支。
    let c = unsafe { &*obj.cast::<Context>() };
    // SAFETY: 只在函数返回前借用调用方传入的键名。
    let key = unsafe { text(name)? };
    // SAFETY: 已登记的上下文持有有效的静态滤镜定义。
    let kind = unsafe { (*c.filter).kind };
    if !recognized(kind, key) {
        return Err(NOT_FOUND);
    }
    if let Some(value) = c.options.get(key) {
        return Ok(value.clone());
    }
    if let Some((_, args)) = c.spec.as_deref().and_then(|s| s.split_once('=')) {
        for token in args.split(':') {
            if let Some((k, v)) = token.split_once('=')
                && k == key
            {
                return Ok(v.to_owned());
            }
        }
    }
    let p = c.params;
    let q = |r: Ratio| format!("{}/{}", r.num, r.den);
    Ok(match (kind, key) {
        ("buffer", "video_size" | "s") if p.w > 0 && p.h > 0 => format!("{}x{}", p.w, p.h),
        ("buffer", "video_size" | "s") => format!(
            "{}x{}",
            c.options
                .get("width")
                .or_else(|| c.options.get("w"))
                .ok_or(EINVAL)?,
            c.options
                .get("height")
                .or_else(|| c.options.get("h"))
                .ok_or(EINVAL)?
        ),
        ("buffer", "width" | "w") => p.w.to_string(),
        ("buffer", "height" | "h") => p.h.to_string(),
        ("buffer", "time_base") => q(p.tb),
        ("buffer", "frame_rate") => q(p.fps),
        ("buffer", "pixel_aspect" | "sar") => q(p.sar),
        ("buffer", "pix_fmt") | ("buffersink", "pixel_formats" | "pix_fmts") => {
            p.format.to_string()
        }
        ("buffer", "colorspace") => p.colorspace.to_string(),
        ("buffer", "range") => p.color_range.to_string(),
        ("split", "outputs") => c.n_out.to_string(),
        ("hstack" | "vstack", "inputs") => c.n_in.to_string(),
        _ => return Err(NOT_FOUND),
    })
}

#[unsafe(no_mangle)]
unsafe extern "C" fn av_opt_get(
    obj: *const c_void,
    name: *const c_char,
    _flags: i32,
    out: *mut *mut u8,
) -> i32 {
    // SAFETY: 调用方提供可写指针槽。成功时交还可用 av_free 释放的新字符串。
    status(|| unsafe {
        if out.is_null() {
            return Err(EINVAL);
        }
        *out = null_mut();
        let value = CString::new(get(obj, name)?).map_err(|_| EINVAL)?;
        *out = av_strdup(value.as_ptr()).cast();
        if (*out).is_null() {
            return Err(ENOMEM);
        }
        Ok(())
    })
}
macro_rules! getter {
    ($fn_name:ident,$ty:ty,$parse:expr) => {
        #[unsafe(no_mangle)]
        unsafe extern "C" fn $fn_name(
            obj: *const c_void,
            name: *const c_char,
            _flags: i32,
            out: *mut $ty,
        ) -> i32 {
            // SAFETY: 目标由调用者按返回类型分配，解析成功才写入。
            status(|| unsafe {
                if out.is_null() {
                    return Err(EINVAL);
                }
                let value = get(obj, name)?;
                out.write(($parse)(&value)?);
                Ok(())
            })
        }
    };
}
getter!(av_opt_get_q, Ratio, ratio);
getter!(av_opt_get_video_rate, Ratio, ratio);
getter!(av_opt_get_pixel_fmt, i32, pixel);
getter!(av_opt_get_int, i64, |s: &str| s
    .parse::<i64>()
    .map_err(|_| EINVAL));
getter!(av_opt_get_double, f64, |s: &str| s
    .parse::<f64>()
    .map_err(|_| EINVAL));

#[unsafe(no_mangle)]
unsafe extern "C" fn av_opt_get_image_size(
    obj: *const c_void,
    name: *const c_char,
    _flags: i32,
    w: *mut i32,
    h: *mut i32,
) -> i32 {
    // SAFETY: 宽高输出均指向可独占写入的整型，键名在查询期间有效。
    status(|| unsafe {
        if w.is_null() || h.is_null() {
            return Err(EINVAL);
        }
        let value = get(obj, name)?;
        let (width, height) = value.split_once('x').ok_or(EINVAL)?;
        w.write(width.parse().map_err(|_| EINVAL)?);
        h.write(height.parse().map_err(|_| EINVAL)?);
        Ok(())
    })
}

#[unsafe(no_mangle)]
unsafe extern "C" fn av_opt_set_bin(
    obj: *mut c_void,
    name: *const c_char,
    value: *const u8,
    size: i32,
    flags: i32,
) -> i32 {
    // 兼容旧版 av_opt_set_int_list 指定单一接收端像素格式。
    if value.is_null()
        || size != 4
        // SAFETY: 键名是有效的 C 字符串，此处只验证支持的选项名。
        || !matches!(unsafe { text(name) }, Ok("pix_fmts" | "pixel_formats"))
    {
        return EINVAL;
    }
    // SAFETY: 已确认字节数为四，允许按字节对齐传入像素格式。
    unsafe { av_opt_set_pixel_fmt(obj, name, value.cast::<i32>().read_unaligned(), flags) }
}
