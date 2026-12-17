//! 帧附加数据。布局由 tests/abi_metadata.c 对照原版 64 位头文件和分配函数。
//! 可变长数组在同一分配中紧跟头部，所有长度运算先检查溢出。
use super::{
    AvFrame,
    frame_side::{Entry, av_frame_get_side_data, av_frame_new_side_data, av_frame_side_data_new},
};
use crate::avutil::av_mallocz;
use std::{
    ffi::{CStr, c_char, c_void},
    ptr::{self, null_mut},
};

fn defaults(data: &mut [u8], kind: i32, attached: bool) {
    data.fill(0);
    let mut put = |off: usize, x: u32| data[off..off + 4].copy_from_slice(&x.to_ne_bytes());
    match kind {
        2 => {
            put(24, 1);
            put(32, 1)
        }
        11 | 26 => {
            for i in 0..if kind == 11 { 10 } else { 3 } {
                put(4 + i * 8, 1)
            }
        }
        21 if attached => {
            put(36, 2);
            put(40, 2);
            put(44, 2)
        }
        24 => {
            for (i, x) in [48, 72, 5216, 5412, 76].into_iter().enumerate() {
                put(i * 8, x)
            }
        }
        38 => {
            put(12, 1);
            put(20, 1);
            put(144, 1);
            for j in 0..3 {
                for (i, x) in [0, 1, 0, 1, 1, 1, 1, 64, 1, 64].into_iter().enumerate() {
                    put(24 + j * 40 + i * 4, x)
                }
            }
        }
        _ => {}
    }
}
unsafe fn storage(frame: *mut AvFrame, kind: i32, size: usize, out: *mut usize) -> *mut u8 {
    // SAFETY: 两种分配方式均保证返回区可写且独占，附加数据由帧负责释放。
    unsafe {
        let p = if frame.is_null() {
            av_mallocz(size).cast::<u8>()
        } else {
            let sd = av_frame_new_side_data(frame, kind, size);
            if sd.is_null() {
                return null_mut();
            }
            (*sd).data
        };
        if !out.is_null() {
            *out = if p.is_null() { 0 } else { size }
        }
        if !p.is_null() {
            defaults(
                std::slice::from_raw_parts_mut(p, size),
                kind,
                !frame.is_null(),
            )
        }
        p
    }
}
macro_rules! fixed {
    ($name:ident,$kind:literal,$size:literal) => {
        #[unsafe(no_mangle)]
        unsafe extern "C" fn $name(out: *mut usize) -> *mut u8 {
            // SAFETY: out 可省略，分配长度与标准头文件一致。
            unsafe { storage(null_mut(), $kind, $size, out) }
        }
    };
    ($name:ident,$kind:literal,$size:literal,$side:ident) => {
        fixed!($name, $kind, $size);
        #[unsafe(no_mangle)]
        unsafe extern "C" fn $side(f: *mut AvFrame) -> *mut u8 {
            if f.is_null() {
                return null_mut();
            }
            // SAFETY: 调用者独占该帧，附加数据和帧一起释放。
            unsafe { storage(f, $kind, $size, null_mut()) }
        }
    };
}
fixed!(av_dovi_alloc, 23, 9);
fixed!(av_dovi_metadata_alloc, 24, 7848);
fixed!(av_gain_map_params_alloc, 38, 148);
fixed!(av_stereo3d_alloc_size, 2, 36, av_stereo3d_create_side_data);
fixed!(
    av_mastering_display_metadata_alloc_size,
    11,
    88,
    av_mastering_display_metadata_create_side_data
);
fixed!(
    av_content_light_metadata_alloc,
    14,
    8,
    av_content_light_metadata_create_side_data
);
fixed!(
    av_dynamic_hdr_plus_alloc,
    17,
    11304,
    av_dynamic_hdr_plus_create_side_data
);
fixed!(
    av_dynamic_hdr_vivid_alloc,
    25,
    1372,
    av_dynamic_hdr_vivid_create_side_data
);
fixed!(
    av_dynamic_hdr_smpte2094_app5_alloc,
    32,
    890,
    av_dynamic_hdr_smpte2094_app5_create_side_data
);
fixed!(
    av_film_grain_params_alloc,
    21,
    10848,
    av_film_grain_params_create_side_data
);
fixed!(
    av_ambient_viewing_environment_alloc,
    26,
    24,
    av_ambient_viewing_environment_create_side_data
);
fixed!(
    av_raw_color_params_alloc,
    36,
    120,
    av_raw_color_params_create_side_data
);
#[unsafe(no_mangle)]
extern "C" fn av_stereo3d_alloc() -> *mut u8 {
    // SAFETY: 无需返回分配大小。
    unsafe { av_stereo3d_alloc_size(null_mut()) }
}
#[unsafe(no_mangle)]
extern "C" fn av_mastering_display_metadata_alloc() -> *mut u8 {
    // SAFETY: 无需返回分配大小。
    unsafe { av_mastering_display_metadata_alloc_size(null_mut()) }
}
#[unsafe(no_mangle)]
unsafe extern "C" fn av_downmix_info_update_side_data(f: *mut AvFrame) -> *mut u8 {
    if f.is_null() {
        return null_mut();
    }
    // SAFETY: 已有数据的所有权保持不变，不重置上层写入的系数。
    unsafe {
        let p = av_frame_get_side_data(f, 4);
        if p.is_null() {
            storage(f, 4, 48, null_mut())
        } else {
            (*p).data
        }
    }
}
#[unsafe(no_mangle)]
unsafe extern "C" fn av_gain_map_params_create_side_data(
    slot: *mut *mut *mut c_void,
    n: *mut i32,
) -> *mut u8 {
    // SAFETY: 调用方交付可更新的附加数据数组，替换成功后再设置默认值。
    unsafe {
        let p = av_frame_side_data_new(slot, n, 38, 148, 2);
        if p.is_null() {
            return null_mut();
        }
        defaults(std::slice::from_raw_parts_mut((*p).data, 148), 38, true);
        (*p).data
    }
}
#[unsafe(no_mangle)]
unsafe extern "C" fn av_dovi_find_level(p: *mut u8, level: u8) -> *mut u8 {
    if p.is_null() {
        return null_mut();
    }
    // SAFETY: 仅在本版元数据所允许的扩展区查找，检查步长与块数。
    unsafe {
        let count = *p.add(40).cast::<i32>();
        let offset = *p.add(24).cast::<usize>();
        let step = *p.add(32).cast::<usize>();
        if !(1..=32).contains(&count) || offset != 5412 || step != 76 {
            return null_mut();
        }
        for i in 0..count as usize {
            let b = p.add(offset + i * step);
            if *b == level {
                return b;
            }
        }
    }
    null_mut()
}
unsafe fn variable(f: *mut AvFrame, kind: i32, t: i32, n: usize, out: *mut usize) -> *mut u8 {
    let (header, stride) = match kind {
        19 => (64, 20),
        22 => (280, 380),
        27 => (32, 16),
        30 => (24, 12),
        37 => (24, 8),
        _ => return null_mut(),
    };
    let Some(size) = n.checked_mul(stride).and_then(|x| x.checked_add(header)) else {
        return null_mut();
    };
    // SAFETY: 上面每类头部至少容纳对应字段。内部偏移按原头文件的自然对齐写入。
    unsafe {
        let p = storage(f, kind, size, out);
        if p.is_null() {
            return p;
        }
        let put = |off, x: usize| p.add(off).cast::<usize>().write(x);
        match kind {
            22 => {
                put(256, n);
                put(264, header);
                put(272, stride)
            }
            30 => {
                *p.add(3) = n as u8;
                put(8, header);
                put(16, stride)
            }
            37 => {
                *p.cast::<i32>() = t;
                *p.add(4).cast::<i32>() = if t == 0 { 0 } else { (n / 2) as i32 };
                put(8, n);
                put(16, header)
            }
            _ => {
                put(0, n);
                put(8, header);
                put(16, stride);
                if kind == 19 {
                    *p.add(24).cast::<i32>() = t;
                }
            }
        }
        p
    }
}
macro_rules! array {
    ($alloc:ident,$side:ident,$kind:literal,$n:ty) => {
        #[unsafe(no_mangle)]
        unsafe extern "C" fn $alloc(n: $n, out: *mut usize) -> *mut u8 {
            // SAFETY: 可选大小返回值指向可写的 size_t。
            unsafe {
                if $kind == 27 && !out.is_null() {
                    *out = 0
                }
                variable(null_mut(), $kind, 0, n as usize, out)
            }
        }
        #[unsafe(no_mangle)]
        unsafe extern "C" fn $side(f: *mut AvFrame, n: $n) -> *mut u8 {
            if f.is_null() {
                return null_mut();
            }
            // SAFETY: 数组作为单条附加数据写入上层独占的帧。
            unsafe { variable(f, $kind, 0, n as usize, null_mut()) }
        }
    };
}
array!(
    av_detection_bbox_alloc,
    av_detection_bbox_create_side_data,
    22,
    u32
);
array!(
    av_video_hint_alloc,
    av_video_hint_create_side_data,
    27,
    usize
);
#[unsafe(no_mangle)]
unsafe extern "C" fn av_video_enc_params_alloc(t: i32, n: u32, out: *mut usize) -> *mut u8 {
    // SAFETY: 分配编码参数与连续块表。
    unsafe { variable(null_mut(), 19, t, n as usize, out) }
}
#[unsafe(no_mangle)]
unsafe extern "C" fn av_video_enc_params_create_side_data(
    f: *mut AvFrame,
    t: i32,
    n: u32,
) -> *mut u8 {
    if f.is_null() {
        return null_mut();
    }
    // SAFETY: 编码参数与帧共用生命周期。
    unsafe { variable(f, 19, t, n as usize, null_mut()) }
}
#[unsafe(no_mangle)]
unsafe extern "C" fn av_tdrdi_alloc(n: u32, out: *mut usize) -> *mut u8 {
    // SAFETY: 分配显示参数和连续的条目表。
    unsafe { variable(null_mut(), 30, 0, n as usize, out) }
}
#[unsafe(no_mangle)]
unsafe extern "C" fn av_downmix_matrix_alloc(t: i32, n: i32, out: *mut usize) -> *mut u8 {
    if !(0..=3).contains(&t) || !(0..=64).contains(&n) {
        return null_mut();
    }
    // SAFETY: 已验证最大声道数与下混类型。
    unsafe {
        let p = variable(
            null_mut(),
            37,
            t,
            if t == 0 { 0 } else { 2 * n as usize },
            out,
        );
        if !p.is_null() {
            *p.add(4).cast::<i32>() = n
        }
        p
    }
}
macro_rules! names{
    ($get:ident,$parse:ident,[$($name:expr),+])=>{
        #[unsafe(no_mangle)]
        extern "C" fn $get(i:u32)->*const c_char{
            [$($name),+].get(i as usize).copied().unwrap_or(c"unknown").as_ptr()
        }
        #[unsafe(no_mangle)]
        unsafe extern "C" fn $parse(s:*const c_char)->i32{
            if s.is_null(){return -1}
            // SAFETY: 输入为零结尾字符串，不保留其引用。
            let s=unsafe{CStr::from_ptr(s)};
            [$($name),+].iter().position(|&x|x==s).map_or(-1,|i|i as i32)
        }
    }
}
names!(
    av_stereo3d_type_name,
    av_stereo3d_from_name,
    [
        c"2D",
        c"side by side",
        c"top and bottom",
        c"frame alternate",
        c"checkerboard",
        c"side by side (quincunx subsampling)",
        c"interleaved lines",
        c"interleaved columns",
        c"unspecified"
    ]
);
names!(
    av_stereo3d_view_name,
    av_stereo3d_view_from_name,
    [c"packed", c"left", c"right", c"unspecified"]
);
names!(
    av_stereo3d_primary_eye_name,
    av_stereo3d_primary_eye_from_name,
    [c"none", c"left", c"right"]
);

#[unsafe(no_mangle)]
unsafe extern "C" fn av_film_grain_params_select(f: *const AvFrame) -> *const u8 {
    // SAFETY: 帧和附加数据由调用者持有，返回的指针也从该帧借用。
    unsafe {
        let Some(f) = f.as_ref() else {
            return ptr::null();
        };
        let Some((sx, sy, depth)) = crate::convert::grain_info(f.format) else {
            return ptr::null();
        };
        let mut best = ptr::null();
        let (mut w, mut h) = (-1, -1);
        if f.side_data.is_null() {
            return best;
        }
        for i in 0..f.nb_side_data.max(0) as usize {
            let Some(e) = (*f.side_data.add(i)).cast::<Entry>().as_ref() else {
                continue;
            };
            if e.kind != 21 || e.size < 56 || e.data.is_null() {
                continue;
            }
            let x = e.data.cast::<[i32; 14]>().read_unaligned();
            let bad = |a, b, default| a != default && b != default && a != b;
            if x[4] > f.width
                || x[5] > f.height
                || x[0] == 0
                || x[0] == 1 && (x[6] != sx || x[7] != sy)
                || x[0] == 2 && (x[6] > sx || x[7] > sy)
                || bad(x[12], depth, 0)
                || bad(x[13], depth, 0)
                || bad(x[8], f.color_range, 0)
                || bad(x[9], f.color_primaries, 2)
                || bad(x[10], f.color_trc, 2)
                || bad(x[11], f.colorspace, 2)
            {
                continue;
            }
            if w < x[4] || h < x[5] {
                best = e.data;
                w = x[4];
                h = x[5]
            }
        }
        best
    }
}

// 以连续 32 位字表示 ISO 21496 头后的有理数，避免直接依赖位域布局。
type Gain = [i32; 37];
const INVALID: i32 = -1094995529;
fn valid(g: &Gain) -> bool {
    if g[0] != 0 || !matches!(g[36], 1 | 3) {
        return false;
    }
    let good = |i: usize| g[i] >= 0 && g[i + 1] > 0;
    good(2)
        && good(4)
        && (0..g[36] as usize).all(|c| {
            let i = 6 + 10 * c;
            g[i + 1] > 0
                && g[i + 3] > 0
                && g[i] as i64 * g[i + 3] as i64 <= g[i + 2] as i64 * g[i + 1] as i64
                && good(i + 4)
                && g[i + 4] != 0
                && good(i + 6)
                && good(i + 8)
        })
}
fn identical(g: &Gain) -> bool {
    g[6..16] == g[16..26] && g[6..16] == g[26..36]
}
#[unsafe(no_mangle)]
unsafe extern "C" fn av_gain_map_channels_identical(p: *const Gain) -> i32 {
    // SAFETY: 仅读取调用方提供的增益参数。
    i32::from(unsafe { p.as_ref() }.is_some_and(identical))
}
#[unsafe(no_mangle)]
unsafe extern "C" fn av_gain_map_params_validate(p: *const Gain) -> i32 {
    // SAFETY: 仅读取调用方提供的增益参数。
    if unsafe { p.as_ref() }.is_some_and(valid) {
        0
    } else {
        INVALID
    }
}
#[unsafe(no_mangle)]
unsafe extern "C" fn av_gain_map_params_to_iso21496(p: *const Gain, out: *mut u8) -> i32 {
    if out.is_null() || p.is_null() {
        return -22;
    }
    // SAFETY: 输出空间由原 API 保证可容纳 AV_GAIN_MAP_MAX_PAYLOAD_SIZE。
    unsafe {
        let g = &*p;
        if !valid(g) {
            return INVALID;
        }
        let channels = if identical(g) { 1 } else { g[36] as usize };
        ptr::write_bytes(out, 0, 4);
        *out.add(4) = u8::from(channels == 3) << 7 | u8::from(g[1] != 0) << 6;
        for (i, x) in g[2..6 + 10 * channels].iter().enumerate() {
            out.add(5 + i * 4).cast::<i32>().write_unaligned(x.to_be())
        }
        (21 + 40 * channels) as i32
    }
}
#[unsafe(no_mangle)]
unsafe extern "C" fn av_gain_map_params_from_iso21496(
    out: *mut Gain,
    src: *const u8,
    n: usize,
) -> i32 {
    if out.is_null() || src.is_null() {
        return -22;
    }
    if !(5..=i32::MAX as usize).contains(&n) {
        return INVALID;
    }
    // SAFETY: 最少五字节头部，读取每组分数前检查完整长度。
    unsafe {
        let b = std::slice::from_raw_parts(src, n);
        if b[0] != 0 || b[1] != 0 {
            return -i32::from_le_bytes(*b"PAWE");
        }
        if b[2..4] == [0, 0] && b[4] & 63 != 0 {
            return INVALID;
        }
        let channels = if b[4] & 128 != 0 { 3 } else { 1 };
        if n < 21 + 40 * channels {
            return INVALID;
        }
        let mut g = [0; 37];
        g[1] = i32::from(b[4] & 64 != 0);
        g[36] = channels as i32;
        for j in 0..2 + channels * 5 {
            let word = |offset: usize| {
                u32::from_be(src.add(5 + 8 * j + offset).cast::<u32>().read_unaligned())
            };
            let x = word(0);
            let d = word(4);
            if d == 0 {
                return INVALID;
            }
            let num = if j < 2 || j % 5 == 4 {
                x as i128
            } else {
                x as i32 as i128
            };
            let (q, _) = crate::utility::reduce(num, d as i128, i32::MAX as i64);
            g[2 + 2 * j] = q.num;
            g[3 + 2 * j] = q.den;
        }
        if channels == 1 {
            g.copy_within(6..16, 16);
            g.copy_within(6..16, 26)
        }
        if !valid(&g) {
            return INVALID;
        }
        out.write(g);
        0
    }
}
