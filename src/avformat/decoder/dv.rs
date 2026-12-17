// SPDX-License-Identifier: LGPL-2.1-or-later
//! DV 系统参数、DIF 标志识别和 FourCC 到原始像素格式的映射。
use super::*;

#[repr(C)]
struct Profile {
    dsf: i32,
    stype: i32,
    size: i32,
    dif: i32,
    channels: i32,
    tb: Ratio,
    ltc: i32,
    h: i32,
    w: i32,
    sar: [Ratio; 2],
    pix: i32,
    bpm: i32,
    blocks: &'static [u8; 8],
    stride: i32,
    samples: [i32; 3],
    dist: [i32; 5],
    shuffle: *const [u8; 9],
}
// SAFETY: 所有分块和交织顺序数组均为静态只读常量。
unsafe impl Sync for Profile {}
include!("dv_data.rs");
#[unsafe(no_mangle)]
extern "C" fn avpriv_pix_fmt_find(list: i32, tag: u32) -> i32 {
    if list == 0 {
        TAGS.iter().find(|v| v.0 == tag).map_or(-1, |v| v.1)
    } else {
        BITS.iter()
            .find(|v| v.0 == list && v.1 == tag)
            .map_or(-1, |v| v.2)
    }
}
#[unsafe(no_mangle)]
extern "C" fn av_dv_codec_profile2(w: i32, h: i32, pix: i32, rate: Ratio) -> *const Profile {
    let mut first: *const Profile = ptr::null();
    for p in DV.iter().filter(|p| (p.w, p.h, p.pix) == (w, h, pix)) {
        let a = i64::from(p.tb.num) * i64::from(rate.den);
        let b = i64::from(p.tb.den) * i64::from(rate.num);
        if a == 0 || b == 0 || (a.signum() == b.signum() && b % a == 0) {
            return p;
        }
        if first.is_null() {
            first = p;
        }
    }
    first
}
#[unsafe(no_mangle)]
extern "C" fn av_dv_codec_profile(w: i32, h: i32, pix: i32) -> *const Profile {
    av_dv_codec_profile2(w, h, pix, ZERO)
}
#[unsafe(no_mangle)]
unsafe extern "C" fn av_dv_frame_profile(
    previous: *const Profile,
    frame: *const u8,
    size: u32,
) -> *const Profile {
    if frame.is_null() || size < 480 {
        return ptr::null();
    }
    // SAFETY: 只读标准规定的前六个 DIF 块。
    let f = unsafe { std::slice::from_raw_parts(frame, 480) };
    let dsf = i32::from(f[3] >> 7);
    let stype = i32::from(f[451] & 31);
    if dsf == 1 && stype == 0 && f[4] & 7 != 0 {
        return &DV[2];
    }
    if dsf == 0 && stype == 0 && f[451] & 32 != 0 && size == DV[1].size as u32 {
        return &DV[1];
    }
    if let Some(p) = DV.iter().find(|p| p.dsf == dsf && p.stype == stype) {
        return p;
    }
    // SAFETY: 调用方可指定上一个有效的 DV 配置，损坏帧长度一致时沿用该配置。
    if unsafe { previous.as_ref() }.is_some_and(|p| p.size as u32 == size) {
        return previous;
    }
    if f[3] & 127 == 63 && f[451] == 255 {
        return &DV[dsf as usize];
    }
    ptr::null()
}
