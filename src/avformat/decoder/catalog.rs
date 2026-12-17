// SPDX-License-Identifier: LGPL-2.1-or-later
//! 版本固定的编解码格式目录，仅描述协议，不据此宣称有对应的编码或解码实现。
use super::*;

#[repr(C)]
struct Profile {
    id: i32,
    name: *const c_char,
}
#[repr(C)]
struct Descriptor {
    id: i32,
    kind: i32,
    name: *const c_char,
    long_name: *const c_char,
    props: i32,
    mime_types: *const *const c_char,
    profiles: *const Profile,
}
struct Name(*const c_char);
// SAFETY: 静态目录仅引用不可变的 C 字符串、MIME 列表及配置表。
unsafe impl Sync for Descriptor {}
// SAFETY: 字符串是静态常量。
unsafe impl Sync for Name {}
include!("catalog_data.rs");

fn lookup(id: i32) -> Option<&'static Descriptor> {
    CATALOG
        .binary_search_by_key(&id, |d| d.id)
        .ok()
        .map(|i| &CATALOG[i])
}
pub(in crate::avformat) fn name(id: i32) -> &'static CStr {
    // SAFETY: 目录中的名称都是静态的非空字符串。
    lookup(id).map_or(c"unknown_codec", |d| unsafe { CStr::from_ptr(d.name) })
}
pub(super) const fn profiles(id: i32) -> *const c_void {
    let mut i = 0;
    while i < CATALOG.len() {
        if CATALOG[i].id == id {
            return CATALOG[i].profiles.cast();
        }
        i += 1;
    }
    ptr::null()
}
pub(super) fn descriptor(id: i32) -> *const c_void {
    avcodec_descriptor_get(id).cast()
}
#[unsafe(no_mangle)]
extern "C" fn avcodec_descriptor_get(id: i32) -> *const Descriptor {
    lookup(id).map_or(ptr::null(), ptr::from_ref)
}
#[unsafe(no_mangle)]
unsafe extern "C" fn avcodec_descriptor_get_by_name(p: *const c_char) -> *const Descriptor {
    if p.is_null() {
        return ptr::null();
    }
    // SAFETY: 调用方名称以零结尾，目录描述符为静态常量。
    unsafe {
        let text = CStr::from_ptr(p);
        CATALOG
            .iter()
            .find(|d| CStr::from_ptr(d.name) == text)
            .map_or(ptr::null(), ptr::from_ref)
    }
}
#[unsafe(no_mangle)]
extern "C" fn avcodec_descriptor_next(prev: *const Descriptor) -> *const Descriptor {
    let n = if prev.is_null() {
        0
    } else {
        let delta = prev.addr().wrapping_sub(CATALOG.as_ptr().addr());
        if !delta.is_multiple_of(size_of::<Descriptor>()) {
            return ptr::null();
        }
        delta / size_of::<Descriptor>() + 1
    };
    CATALOG.get(n).map_or(ptr::null(), ptr::from_ref)
}
#[unsafe(no_mangle)]
extern "C" fn avcodec_profile_name(id: i32, profile: i32) -> *const c_char {
    let Some(d) = lookup(id) else {
        return ptr::null();
    };
    if d.profiles.is_null() {
        return ptr::null();
    }
    // SAFETY: 所有静态配置列表都以 AV_PROFILE_UNKNOWN 终止。
    unsafe {
        let mut p = d.profiles;
        while (*p).id != -99 {
            if (*p).id == profile {
                return (*p).name;
            }
            p = p.add(1);
        }
    }
    ptr::null()
}
#[unsafe(no_mangle)]
unsafe extern "C" fn av_get_profile_name(codec: *const Codec, profile: i32) -> *const c_char {
    // SAFETY: 原接口允许查询特定编解码器声明的配置子集，表以 -99 终止。
    unsafe {
        let Some(c) = codec.as_ref() else {
            return ptr::null();
        };
        let mut p = c.profiles.cast::<Profile>();
        if !p.is_null() {
            while (*p).id != -99 {
                if (*p).id == profile {
                    return (*p).name;
                }
                p = p.add(1)
            }
        }
    }
    ptr::null()
}
#[unsafe(no_mangle)]
extern "C" fn av_packet_side_data_name(kind: i32) -> *const c_char {
    SIDES.get(kind as usize).map_or(ptr::null(), |s| s.0)
}
#[unsafe(no_mangle)]
pub(crate) extern "C" fn avcodec_pix_fmt_to_codec_tag(fmt: i32) -> u32 {
    PIXELS.get(fmt as usize).map_or(0, |s| s.0)
}
#[unsafe(no_mangle)]
unsafe extern "C" fn av_packet_side_data_from_frame(
    slot: *mut *mut c_void,
    n: *mut i32,
    src: *const frame_side::Entry,
    flags: u32,
) -> i32 {
    // SAFETY: 源数据来自调用方持有的帧，目标数组独占，新条目自行分配带填充的缓冲。
    unsafe {
        let Some(s) = src.as_ref() else { return EINVAL };
        let Some(&(kind, _)) = SIDE_MAP.iter().find(|&&(_, id)| id == s.kind) else {
            return EINVAL;
        };
        if flags != 0 || slot.is_null() || n.is_null() || (s.size > 0 && s.data.is_null()) {
            return EINVAL;
        }
        if device_buffer(s.buf) {
            return ENOSYS;
        }
        let p = packet::av_packet_side_data_new(slot, n, kind, s.size, 0);
        if p.is_null() {
            return ENOMEM;
        }
        if s.size > 0 {
            ptr::copy_nonoverlapping(s.data, (*p).data, s.size)
        }
        0
    }
}
#[unsafe(no_mangle)]
unsafe extern "C" fn av_packet_side_data_to_frame(
    slot: *mut *mut *mut c_void,
    n: *mut i32,
    src: *const packet::Side,
    flags: u32,
) -> i32 {
    // SAFETY: 只在两个 ABI 均有定义的类型之间复制，帧持有独立的引用。
    unsafe {
        let Some(s) = src.as_ref() else { return EINVAL };
        let Some(&(_, kind)) = SIDE_MAP.iter().find(|&&(id, _)| id == s.kind) else {
            return EINVAL;
        };
        if slot.is_null() || n.is_null() || (s.size > 0 && s.data.is_null()) {
            return EINVAL;
        }
        let p = frame_side::av_frame_side_data_new(slot, n, kind, s.size, flags);
        if p.is_null() {
            return ENOMEM;
        }
        if s.size > 0 {
            ptr::copy_nonoverlapping(s.data, (*p).data, s.size)
        }
        0
    }
}

fn alignment(c: &CodecContext) -> (i32, i32, i32) {
    let (_, w, h, shift, _) = PIXELS
        .get(c.pix_fmt as usize)
        .copied()
        .unwrap_or((0, 1, 1, 0, false));
    let (mut w, h) = match (c.pix_fmt, c.codec_id) {
        (_, 135) if (w, h) == (16, 32) => (32, 32),
        (6, 22) => (64, 64),
        (6, 205) => (16, 16),
        (39, 42) | (11 | 17 | 20, 43 | 49) | (3, 53 | 54) | (2, 43) => (4, 4),
        (39, 39) | (11 | 17 | 20, 148 | 249 | 39) | (121, 249) => (8, 8),
        (11 | 17 | 20, 7..=11 | 206 | 107) => (8, 16),
        _ => (w, h),
    };
    if c.codec_id == 136 {
        w = w.max(16)
    }
    (w, h, shift)
}
#[cfg(target_arch = "x86_64")]
const STRIDE: i32 = 64;
#[cfg(not(target_arch = "x86_64"))]
const STRIDE: i32 = 16;

#[unsafe(no_mangle)]
unsafe extern "C" fn avcodec_align_dimensions2(
    ctx: *const CodecContext,
    width: *mut i32,
    height: *mut i32,
    linesize: *mut i32,
) {
    // SAFETY: 宽高分别指向独占整数，步幅数组由调用者至少提供四项。
    unsafe {
        let (Some(c), Some(w), Some(h)) = (ctx.as_ref(), width.as_mut(), height.as_mut()) else {
            return;
        };
        let (x, y, _) = alignment(c);
        *w = w.saturating_add(x - 1) & !(x - 1);
        *h = h.saturating_add(y - 1) & !(y - 1);
        if c.lowres != 0 || matches!(c.codec_id, H264 | 70 | 71 | 90..=92 | 106) {
            *h = h.saturating_add(2);
            *w = (*w).max(32);
        } else if c.codec_id == 23 {
            *w = (*w).max(32)
        }
        if !linesize.is_null() {
            for i in 0..4 {
                *linesize.add(i) = STRIDE
            }
        }
    }
}
#[unsafe(no_mangle)]
unsafe extern "C" fn avcodec_align_dimensions(
    ctx: *const CodecContext,
    width: *mut i32,
    height: *mut i32,
) {
    // SAFETY: 先应用编码尺寸要求，再保证色度平面也满足步幅对齐。
    unsafe {
        if ctx.is_null() || width.is_null() || height.is_null() {
            return;
        }
        avcodec_align_dimensions2(ctx, width, height, null_mut());
        let align = STRIDE << alignment(&*ctx).2;
        *width = (*width).saturating_add(align - 1) & !(align - 1);
    }
}

#[unsafe(no_mangle)]
pub(super) unsafe extern "C" fn avcodec_default_get_format(
    ctx: *const CodecContext,
    formats: *const i32,
) -> i32 {
    if formats.is_null() || ctx.is_null() {
        return -1;
    }
    // SAFETY: 输入是调用方提供的、以 AV_PIX_FMT_NONE 终止的像素格式数组。
    unsafe {
        let mut first = -1;
        for i in 0..=PIXELS.len() {
            let id = *formats.add(i);
            if id == -1 {
                break;
            }
            if let Some(p) = PIXELS.get(id as usize) {
                if !p.4 {
                    return id;
                }
                if first < 0 {
                    first = id
                }
            }
        }
        first
    }
}

#[unsafe(no_mangle)]
unsafe extern "C" fn avcodec_find_best_pix_fmt_of_list(
    formats: *const i32,
    src: i32,
    alpha: i32,
    loss: *mut i32,
) -> i32 {
    if formats.is_null() {
        return -1;
    }
    // SAFETY: 输入格式列表以 -1 结束，可选的损失掩码在调用期间可读写。
    unsafe {
        let original = loss.as_ref().copied().unwrap_or(0);
        let mut result = original;
        let mut best = -1;
        for i in 0..=PIXELS.len() {
            let candidate = *formats.add(i);
            if candidate == -1 {
                break;
            }
            result = original;
            best = crate::convert::image::av_find_best_pix_fmt_of_2(
                best,
                candidate,
                src,
                alpha,
                &mut result,
            );
        }
        if !loss.is_null() {
            *loss = result
        }
        best
    }
}

#[repr(C)]
pub(super) struct Class {
    name: *const c_char,
    item_name: unsafe extern "C" fn(*const c_void) -> *const c_char,
    options: *const c_void,
    version: i32,
    log_offset: i32,
    parent_offset: i32,
    category: i32,
    methods: [*const c_void; 4],
    state_offset: i32,
}
// SAFETY: 类名、字符串和回调都是只读静态数据。
unsafe impl Sync for Class {}
unsafe extern "C" fn codec_name(p: *const c_void) -> *const c_char {
    // SAFETY: 回调参数为调用者正在使用的完整上下文。
    unsafe {
        p.cast::<CodecContext>()
            .as_ref()
            .and_then(|c| c.codec.cast::<Codec>().as_ref())
            .map_or(c"NULL".as_ptr(), |c| c.name)
    }
}
pub(super) const fn class(
    name: &'static CStr,
    func: unsafe extern "C" fn(*const c_void) -> *const c_char,
    category: i32,
) -> Class {
    Class {
        name: name.as_ptr(),
        item_name: func,
        options: ptr::null(),
        version: (61 << 16) | (22 << 8) | 100,
        log_offset: 0,
        parent_offset: 0,
        category,
        methods: [ptr::null(); 4],
        state_offset: 0,
    }
}
pub(super) static CLASS: Class = Class {
    log_offset: 8,
    ..class(c"AVCodecContext", codec_name, 0)
};
#[unsafe(no_mangle)]
extern "C" fn avcodec_get_class() -> *const Class {
    &CLASS
}
unsafe extern "C" fn rect_name(_: *const c_void) -> *const c_char {
    c"AVSubtitleRect".as_ptr()
}
#[unsafe(no_mangle)]
extern "C" fn avcodec_get_subtitle_rect_class() -> *const Class {
    static SUB: Class = class(c"AVSubtitleRect", rect_name, 0);
    &SUB
}

#[unsafe(no_mangle)]
unsafe extern "C" fn avcodec_string(
    buf: *mut c_char,
    size: i32,
    ctx: *const CodecContext,
    _encode: i32,
) {
    use std::fmt::Write;
    if size <= 0 || buf.is_null() {
        return;
    }
    // SAFETY: 上下文和名称在调用期间有效，输出至少有 size 个可写字节。
    unsafe {
        let Some(c) = ctx.as_ref() else {
            *buf = 0;
            return;
        };
        let mut text = String::new();
        text.push_str(match c.codec_type {
            0 => "Video: ",
            1 => "Audio: ",
            2 => "Data: ",
            3 => "Subtitle: ",
            4 => "Attachment: ",
            _ => "Unknown: ",
        });
        let label = CStr::from_ptr(avcodec_get_name(c.codec_id));
        text.push_str(&label.to_string_lossy());
        if let Some(codec) = c.codec.cast::<Codec>().as_ref() {
            let actual = CStr::from_ptr(codec.name);
            if actual != label {
                let _ = write!(text, " ({})", actual.to_string_lossy());
            }
        }
        let profile = avcodec_profile_name(c.codec_id, c.profile);
        if !profile.is_null() {
            let _ = write!(text, " ({})", CStr::from_ptr(profile).to_string_lossy());
        }
        if c.codec_tag != 0 {
            let mut tag = String::new();
            for ch in c.codec_tag.to_le_bytes() {
                if ch.is_ascii_alphanumeric() || ch == b' ' {
                    tag.push(ch as char)
                } else {
                    let _ = write!(tag, "[{ch}]");
                }
            }
            let _ = write!(text, " ({tag} / 0x{:04X})", c.codec_tag);
        }
        if c.codec_type == 0 {
            let name = crate::convert::image::av_get_pix_fmt_name(c.pix_fmt);
            if c.pix_fmt == -1 {
                text.push_str(", none");
            } else if !name.is_null() {
                let _ = write!(text, ", {}", CStr::from_ptr(name).to_string_lossy());
            } else {
                text.push_str(", unknown");
            }
            let mut details = Vec::new();
            match c.color_range {
                1 => details.push("tv"),
                2 => details.push("pc"),
                _ => (),
            }
            match c.field_order {
                1 => details.push("progressive"),
                2 => details.push("top first"),
                3 => details.push("bottom first"),
                4 => details.push("top coded first (swapped)"),
                5 => details.push("bottom coded first (swapped)"),
                _ => (),
            }
            if !details.is_empty() {
                let _ = write!(text, "({})", details.join(", "));
            }
            if c.width > 0 && c.height > 0 {
                let _ = write!(text, ", {}x{}", c.width, c.height);
                let sar = c.sample_aspect_ratio;
                if sar.num != 0 {
                    let mut dar = ZERO;
                    // 宽高与像素比例相乘前先扩展到 64 位，遵循原版的显示比例上界。
                    crate::utility::av_reduce(
                        &mut dar.num,
                        &mut dar.den,
                        i64::from(c.width) * i64::from(sar.num),
                        i64::from(c.height) * i64::from(sar.den),
                        1 << 20,
                    );
                    let _ = write!(
                        text,
                        " [SAR {}:{} DAR {}:{}]",
                        sar.num, sar.den, dar.num, dar.den
                    );
                }
            }
        } else if c.codec_type == 1 {
            if c.sample_rate > 0 {
                let _ = write!(text, ", {} Hz", c.sample_rate);
            }
            let mut layout = [0 as c_char; 256];
            if c.ch_layout.nb_channels > 0
                && crate::convert::layout::av_channel_layout_describe(
                    &c.ch_layout,
                    layout.as_mut_ptr(),
                    layout.len(),
                ) >= 0
            {
                let _ = write!(
                    text,
                    ", {}",
                    CStr::from_ptr(layout.as_ptr()).to_string_lossy()
                );
            }
            let name = crate::convert::sample::av_get_sample_fmt_name(c.sample_fmt);
            if !name.is_null() {
                let _ = write!(text, ", {}", CStr::from_ptr(name).to_string_lossy());
            }
        }
        if c.bit_rate > 0 {
            let _ = write!(text, ", {} kb/s", c.bit_rate / 1000);
        }
        let n = text.len().min(size as usize - 1);
        ptr::copy_nonoverlapping(text.as_ptr(), buf.cast(), n);
        *buf.add(n) = 0;
    }
}
