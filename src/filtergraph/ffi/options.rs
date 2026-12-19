//! av_opt_* 同时服务滤镜和重采样上下文，各模块先核对登记地址再读写对象。
use super::*;
mod generic;
use crate::dict::{Dict, av_dict_iterate, av_dict_set};
pub(super) use generic::av_opt_set_dict2 as apply_dict;
pub(crate) use generic::{
    get_chlayout as generic_get_chlayout, get_sample_fmt as generic_get_sample_fmt,
    set_chlayout as generic_set_chlayout, set_format as generic_set_format,
};
use std::{
    collections::HashSet,
    sync::{LazyLock, Mutex},
};

static ACTIVE: LazyLock<Mutex<HashSet<usize>>> = LazyLock::new(Default::default);
pub(super) const NOT_FOUND: i32 = -i32::from_le_bytes(*b"\xf8OPT");

pub(super) fn track(p: *mut Context) {
    ACTIVE
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .insert(p.addr());
}
impl Drop for Context {
    fn drop(&mut self) {
        // SAFETY: 硬件池引用由源端独占，图与其连线均已解除关联。
        unsafe { av_buffer_unref((&raw mut self.params.hardware).cast()) }

        ACTIVE
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&ptr::from_ref(self).addr());
    }
}

pub(super) fn pixel(s: &str) -> Fallible<i32> {
    if s == "none" {
        return Ok(-1);
    }
    if let Ok(n) = s.parse::<i32>()
        && (n == -1 || crate::convert::scale_format(n))
    {
        return Ok(n);
    }
    let name = CString::new(s).map_err(|_| EINVAL)?;
    // SAFETY: 像素格式名称的临时缓冲区在查询期间有效。
    let n = unsafe { crate::convert::image::av_get_pix_fmt(name.as_ptr()) };
    if !crate::convert::scale_format(n) {
        Err(EINVAL)
    } else {
        Ok(n)
    }
}
fn recognized(kind: &str, key: &str) -> bool {
    match kind {
        "abuffer" => matches!(
            key,
            "time_base"
                | "sample_rate"
                | "sample_fmt"
                | "channel_layout"
                | "ch_layout"
                | "channels"
        ),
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
        "scale" => matches!(key, "w" | "h" | "width" | "height" | "flags"),
        "crop" | "pad" => matches!(key, "w" | "h" | "x" | "y" | "width" | "height"),
        "overlay" => matches!(key, "x" | "y"),
        "hstack" | "vstack" => key == "inputs",
        "xstack" => matches!(key, "inputs" | "layout" | "grid" | "fill" | "shortest"),
        "eq" => matches!(
            key,
            "brightness" | "contrast" | "saturation" | "gamma" | "enable"
        ),
        "removegrain" => matches!(key, "m0" | "m1" | "m2" | "m3" | "enable"),
        "boxblur" => matches!(
            key,
            "lr" | "lp"
                | "cr"
                | "cp"
                | "luma_radius"
                | "luma_power"
                | "chroma_radius"
                | "chroma_power"
                | "enable"
        ),
        "drawbox" => matches!(
            key,
            "x" | "y" | "w" | "h" | "color" | "c" | "thickness" | "t" | "enable"
        ),
        "split" => key == "outputs",
        "format" => key == "pix_fmts",
        "transpose" => key == "dir",
        "setpts" | "select" | "asetpts" => key == "expr",
        "asettb" => matches!(key, "expr" | "tb"),
        "afade" => matches!(
            key,
            "type"
                | "start_sample"
                | "nb_samples"
                | "start_time"
                | "duration"
                | "curve"
                | "silence"
                | "unity"
                | "t"
                | "ss"
                | "ns"
                | "st"
                | "d"
                | "c"
        ),
        "asetrate" => matches!(key, "sample_rate" | "r"),
        "aselect" => matches!(key, "expr" | "outputs" | "e" | "n"),
        "apad" => matches!(
            key,
            "packet_size" | "pad_len" | "whole_len" | "pad_dur" | "whole_dur"
        ),
        "pan" => key == "args",
        "crystalizer" => matches!(key, "i" | "c"),
        "extrastereo" => matches!(key, "m" | "c"),
        "dcshift" => matches!(key, "shift" | "limitergain"),
        "adelay" => matches!(key, "delays" | "all"),
        "hdcd" | "aemphasis" | "agate" | "tremolo" | "stereotools" => {
            parse::segment::keys(kind).contains(&key)
        }
        "aecho" => matches!(key, "in_gain" | "out_gain" | "delays" | "decays"),
        "asetnsamples" => matches!(key, "nb_out_samples" | "n" | "pad" | "p"),
        "atrim" => matches!(
            key,
            "start"
                | "starti"
                | "end"
                | "endi"
                | "start_pts"
                | "end_pts"
                | "duration"
                | "durationi"
                | "start_sample"
                | "end_sample"
        ),
        "aresample" => matches!(
            key,
            "sample_rate"
                | "osr"
                | "out_sample_rate"
                | "osf"
                | "out_sample_fmt"
                | "ochl"
                | "out_chlayout"
                | "tsf"
                | "internal_sample_fmt"
                | "exact_rational"
                | "linear_interp"
                | "filter_size"
                | "phase_shift"
                | "async"
                | "min_hard_comp"
                | "first_pts"
        ),
        "aformat" => matches!(
            key,
            "sample_fmts" | "f" | "sample_rates" | "r" | "channel_layouts" | "cl"
        ),
        "amix" => matches!(
            key,
            "inputs" | "duration" | "dropout_transition" | "weights" | "normalize"
        ),
        "volume" => key == "volume",
        "thumbnail" => key == "n",
        "setrange" => key == "range",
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

unsafe fn set(obj: *mut c_void, name: *const c_char, value: &str, flags: i32) -> Fallible<()> {
    if !ACTIVE
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .contains(&obj.addr())
    {
        // SAFETY: 重采样模块也会核对注册表，未知对象不会被强制解释成具体结构。
        return unsafe {
            match crate::convert::set_option(obj, name, value) {
                Err(NOT_FOUND) => generic::set(obj, name, value, flags),
                result => result,
            }
        };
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

fn is_filter(obj: *const c_void) -> bool {
    ACTIVE
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .contains(&obj.addr())
}
#[unsafe(no_mangle)]
unsafe extern "C" fn av_opt_set(
    obj: *mut c_void,
    name: *const c_char,
    value: *const c_char,
    flags: i32,
) -> i32 {
    // SAFETY: 传入的键值为 C 字符串，set 仅写入登记的有效对象。
    status(|| unsafe {
        if value.is_null() {
            return generic::nullable(obj, name, flags, true).map(|_| ());
        }
        set(obj, name, text(value)?, flags)
    })
}
#[unsafe(no_mangle)]
unsafe extern "C" fn av_opt_set_int(
    obj: *mut c_void,
    name: *const c_char,
    value: i64,
    flags: i32,
) -> i32 {
    // SAFETY: 滤镜与转换上下文沿用字符串表，通用 AVClass 直接按数值写入避免二次解析。
    status(|| unsafe {
        if is_filter(obj) {
            return set(obj, name, &value.to_string(), flags);
        }
        match crate::convert::set_option(obj, name, &value.to_string()) {
            Err(NOT_FOUND) => generic::set_number(obj, name, 1.0, 1, value, flags, 0),
            result => result,
        }
    })
}
#[unsafe(no_mangle)]
unsafe extern "C" fn av_opt_set_q(
    obj: *mut c_void,
    name: *const c_char,
    q: Ratio,
    flags: i32,
) -> i32 {
    // SAFETY: 有效键名和独占对象传入对应的选项写入路径。
    status(|| unsafe {
        if is_filter(obj) {
            return set(obj, name, &format!("{}/{}", q.num, q.den), flags);
        }
        match crate::convert::set_option(obj, name, &format!("{}/{}", q.num, q.den)) {
            Err(NOT_FOUND) => generic::set_number(obj, name, f64::from(q.num), q.den, 1, flags, 0),
            result => result,
        }
    })
}
#[unsafe(no_mangle)]
unsafe extern "C" fn av_opt_set_image_size(
    obj: *mut c_void,
    name: *const c_char,
    w: i32,
    h: i32,
    flags: i32,
) -> i32 {
    // SAFETY: 通用对象直接写入整型宽高，支持 0x0 且保留原版校验。
    status(|| unsafe {
        if is_filter(obj) {
            return set(obj, name, &format!("{w}x{h}"), flags);
        }
        match crate::convert::set_option(obj, name, &format!("{w}x{h}")) {
            Err(NOT_FOUND) => generic::set_image_size(obj, name, w, h, flags),
            result => result,
        }
    })
}
#[unsafe(no_mangle)]
unsafe extern "C" fn av_opt_set_pixel_fmt(
    obj: *mut c_void,
    name: *const c_char,
    fmt: i32,
    flags: i32,
) -> i32 {
    // SAFETY: 转换上下文沿用注册表，通用对象直接按 PIXEL_FMT 类型核对范围写入。
    status(|| unsafe {
        if is_filter(obj) {
            return set(obj, name, &fmt.to_string(), flags);
        }
        match crate::convert::set_option(obj, name, &fmt.to_string()) {
            Err(NOT_FOUND) => generic::set_format(obj, name, fmt, flags, 13),
            result => result,
        }
    })
}
#[unsafe(no_mangle)]
unsafe extern "C" fn av_opt_set_video_rate(
    obj: *mut c_void,
    name: *const c_char,
    rate: Ratio,
    flags: i32,
) -> i32 {
    // SAFETY: 通用对象要求精确匹配 VIDEO_RATE 类型，避免误写普通字段。
    status(|| unsafe {
        if is_filter(obj) {
            return set(obj, name, &format!("{}/{}", rate.num, rate.den), flags);
        }
        match crate::convert::set_option(obj, name, &format!("{}/{}", rate.num, rate.den)) {
            Err(NOT_FOUND) => {
                generic::set_number(obj, name, f64::from(rate.num), rate.den, 1, flags, 15)
            }
            result => result,
        }
    })
}
#[unsafe(no_mangle)]
unsafe extern "C" fn av_opt_set_double(
    obj: *mut c_void,
    name: *const c_char,
    value: f64,
    flags: i32,
) -> i32 {
    // SAFETY: 通用对象直接校验双精度范围；滤镜与转换上下文仅接受有限值。
    status(|| unsafe {
        if is_filter(obj) {
            if !value.is_finite() {
                return Err(EINVAL);
            }
            return set(obj, name, &value.to_string(), flags);
        }
        if value.is_finite() {
            match crate::convert::set_option(obj, name, &value.to_string()) {
                Err(NOT_FOUND) => {}
                result => return result,
            }
        }
        generic::set_number(obj, name, value, 1, 1, flags, 0)
    })
}

#[unsafe(no_mangle)]
unsafe extern "C" fn avfilter_init_dict(ctx: *mut Context, dict: *mut *mut Dict) -> i32 {
    // SAFETY: 调用者独占上下文和字典。遍历期间只记录键名，完成初始化后再移除。
    status(|| unsafe {
        let mut consumed = Vec::new();
        if !dict.is_null() {
            let mut prev = ptr::null();
            while let Some(entry) = av_dict_iterate(*dict, prev).as_ref() {
                match set(ctx.cast(), entry.key, text(entry.value)?, 1) {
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

unsafe fn get(obj: *const c_void, name: *const c_char, flags: i32) -> Fallible<String> {
    if !ACTIVE
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .contains(&obj.addr())
    {
        // SAFETY: 查询仅在对象已登记且调用方保证存活期间借用对象和键名。
        return unsafe {
            match crate::convert::get_option(obj, name) {
                Err(NOT_FOUND) => generic::get(obj, name, flags),
                result => result,
            }
        };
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
    flags: i32,
    out: *mut *mut u8,
) -> i32 {
    // SAFETY: 调用方提供可写指针槽。成功时交还可用 av_free 释放的新字符串。
    status(|| unsafe {
        if out.is_null() {
            return Err(EINVAL);
        }
        *out = null_mut();
        if flags & 4 != 0 && generic::nullable(obj, name, flags, false) == Ok(true) {
            return Ok(());
        }
        let value = CString::new(get(obj, name, flags)?).map_err(|_| EINVAL)?;
        *out = av_strdup(value.as_ptr()).cast();
        if (*out).is_null() {
            return Err(ENOMEM);
        }
        Ok(())
    })
}
macro_rules! getter {
    ($fn_name:ident,$ty:ty,$convert:expr,$parse:expr) => {
        #[unsafe(no_mangle)]
        unsafe extern "C" fn $fn_name(
            obj: *const c_void,
            name: *const c_char,
            flags: i32,
            out: *mut $ty,
        ) -> i32 {
            // SAFETY: 目标由调用者按返回类型分配，解析成功才写入。
            status(|| unsafe {
                if out.is_null() {
                    return Err(EINVAL);
                }
                let value = match generic::numeric(obj, name, flags) {
                    Ok(number) => ($convert)(number),
                    // 缩放、重采样、滤镜使用各自的运行时选项表。
                    Err(NOT_FOUND) => ($parse)(&get(obj, name, flags)?)?,
                    Err(code) => return Err(code),
                };
                out.write(value);
                Ok(())
            })
        }
    };
}
getter!(av_opt_get_q, Ratio, generic::Number::rational, ratio);
getter!(
    av_opt_get_video_rate,
    Ratio,
    generic::Number::rational,
    ratio
);
getter!(av_opt_get_int, i64, generic::Number::integer, |s: &str| s
    .parse::<i64>()
    .map_err(|_| EINVAL));
getter!(av_opt_get_double, f64, generic::Number::real, |s: &str| s
    .parse::<f64>()
    .map_err(|_| EINVAL));

#[unsafe(no_mangle)]
unsafe extern "C" fn av_opt_get_pixel_fmt(
    obj: *const c_void,
    name: *const c_char,
    flags: i32,
    out: *mut i32,
) -> i32 {
    // SAFETY: 外部类必须声明像素格式类型。输出槽在成功取得格式后才会改写。
    status(|| unsafe {
        if out.is_null() {
            return Err(EINVAL);
        }
        let value = match generic::numeric(obj, name, flags) {
            Ok(generic::Number::Pixel(fmt)) => fmt,
            Ok(_) => return Err(EINVAL),
            Err(NOT_FOUND) => pixel(&get(obj, name, flags)?)?,
            Err(code) => return Err(code),
        };
        out.write(value);
        Ok(())
    })
}

#[unsafe(no_mangle)]
unsafe extern "C" fn av_opt_get_image_size(
    obj: *const c_void,
    name: *const c_char,
    flags: i32,
    w: *mut i32,
    h: *mut i32,
) -> i32 {
    // SAFETY: 宽高输出均可省略，非空指针指向可独占写入的整型，键名在查询期间有效。
    status(|| unsafe {
        let value = get(obj, name, flags)?;
        let (width, height) = value.split_once('x').ok_or(EINVAL)?;
        let width = width.parse().map_err(|_| EINVAL)?;
        let height = height.parse().map_err(|_| EINVAL)?;
        if !w.is_null() {
            w.write(width);
        }
        if !h.is_null() {
            h.write(height);
        }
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
    if !ACTIVE
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .contains(&obj.addr())
    {
        // SAFETY: 调用者按 size 提供二进制数据，通用接口先核实选项类型。
        return status(|| unsafe { generic::set_binary(obj, name, value, size, flags) });
    }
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
