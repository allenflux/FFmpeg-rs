// SPDX-License-Identifier: LGPL-2.1-or-later
//! 只有带 NVIDIA 后端的构建才公布硬件编解码器。显式选卡失败不能悄悄退回软件编码。
use super::*;
use crate::dict::{Dict, av_dict_get, av_dict_set};

const fn codec(name: &'static CStr, wrapper: &'static CStr, id: i32) -> Codec {
    Codec {
        name: name.as_ptr(),
        long_name: name.as_ptr(),
        media_type: 0,
        id,
        capabilities: 32 | (1 << 18),
        max_lowres: 0,
        skip_frame_fill_param: false,
        priv_class: ptr::null(),
        profiles: ptr::null(),
        wrapper_name: wrapper.as_ptr(),
    }
}
static CODECS: [Codec; 4] = [
    codec(c"h264_nvenc", c"nvenc", H264),
    codec(c"hevc_nvenc", c"nvenc", HEVC),
    codec(c"h264_cuvid", c"cuvid", H264),
    codec(c"hevc_cuvid", c"cuvid", HEVC),
];

pub(super) fn find(name: &CStr, encode: bool) -> *const c_void {
    if !cfg!(nvidia) {
        return ptr::null();
    }
    let range = if encode { 0..2 } else { 2..4 };
    for c in &CODECS[range] {
        // SAFETY: 每个名称都来自本文件的静态 C 字符串。
        if unsafe { CStr::from_ptr(c.name) } == name {
            return ptr::from_ref(c).cast();
        }
    }
    ptr::null()
}

pub(super) fn entries() -> impl Iterator<Item = *const c_void> {
    CODECS
        .iter()
        .take(if cfg!(nvidia) { 4 } else { 0 })
        .map(|c| ptr::from_ref(c).cast())
}

pub(super) fn identify(p: *const c_void) -> Option<(bool, i32)> {
    entries()
        .position(|c| c == p)
        .map(|i| (i < 2, CODECS[i].id))
}

pub(super) unsafe fn options(
    c: &CodecContext,
    opts: *mut *mut Dict,
    encode: bool,
) -> Result<(i32, rff_core::Dictionary, Vec<&'static CStr>), i32> {
    let mut device = 0;
    if !c.hw_device_ctx.is_null() {
        // SAFETY: 上下文持有设备引用，仅读取本项目创建设备的序号。
        device = unsafe { crate::gpu::device_index(c.hw_device_ctx) }.ok_or(ENOSYS)?;
    }
    let mut out = rff_core::Dictionary::new();
    let mut consumed = Vec::new();
    if encode {
        if c.gop_size > 0 {
            out.set("g", c.gop_size.to_string());
        }
        if c.bit_rate > 0 {
            out.set("b", c.bit_rate.to_string());
        }
    }
    // SAFETY: 读取配置期间没有其他调用者修改字典。
    if let Some(&dict) = unsafe { opts.as_ref() } {
        for key in [c"gpu", c"preset", c"b", c"g", c"qp", c"cq", c"crf"] {
            if !encode && key != c"gpu" {
                continue;
            }
            // SAFETY: 静态键，查询返回的值在移除配置前有效。
            let Some(item) = (unsafe { av_dict_get(dict, key.as_ptr(), ptr::null(), 0).as_ref() })
            else {
                continue;
            };
            // SAFETY: 读取字典持有的以零结尾的值。
            let text = unsafe { CStr::from_ptr(item.value) }
                .to_str()
                .map_err(|_| EINVAL)?;
            if key == c"gpu" {
                let id = text.parse::<i32>().map_err(|_| EINVAL)?;
                if id < 0 || (!c.hw_device_ctx.is_null() && id != device) {
                    return Err(EINVAL);
                }
                device = id;
            } else {
                out.set(key.to_str().map_err(|_| EINVAL)?, text);
            }
            consumed.push(key);
        }
    }
    Ok((device, out, consumed))
}

pub(super) unsafe fn consume(opts: *mut *mut Dict, keys: Vec<&'static CStr>) {
    for key in keys {
        // SAFETY: 配置已生效，每个键只从调用方独占的原始字典中删除一次。
        unsafe { av_dict_set(opts, key.as_ptr(), ptr::null(), 0) };
    }
}

pub(crate) fn check_hevc(data: &[u8]) -> Result<(), i32> {
    check_hevc_sequence(data, false).map(|_| ())
}

// 只有可保留原始平面的软件路径允许范围扩展。硬件和原有 ABI 沿用 4:2:0 的限制。
pub(crate) fn check_hevc_sequence(
    data: &[u8],
    extended: bool,
) -> Result<Option<(rusty_h265::ps::Sps, rff_core::PixelFormat)>, i32> {
    use rff_core::PixelFormat::*;
    let mut sequence = None;
    if data.len() > crate::limits::memory_bytes() / 16 {
        return Err(ENOMEM);
    }
    if !(data.starts_with(&[0, 0, 1]) || data.starts_with(&[0, 0, 0, 1])) {
        return Err(INVALID);
    }
    if data
        .windows(3)
        .filter(|w| *w == [0, 0, 1])
        .nth(4096)
        .is_some()
    {
        return Err(ENOMEM);
    }
    let nals = avc::split_annexb(data);
    if nals.is_empty() {
        return Err(INVALID);
    }
    let mut start = false;
    for nal in nals {
        if nal.len() < 2 || nal[0] & 128 != 0 || nal[1] & 7 == 0 {
            return Err(INVALID);
        }
        let kind = (nal[0] >> 1) & 63;
        if kind == 33 {
            if nal.len() > 65535 {
                return Err(INVALID);
            }
            // 按编码尺寸和 CTB 网格控制预算，不能仅信任裁剪后的可见区域。
            let rbsp = rusty_h265::nal::unescape(&nal[2..]);
            let s = catch_unwind(|| rusty_h265::ps::parse_sps(&rbsp.data))
                .map_err(|_| INVALID)?
                .map_err(|_| INVALID)?;
            if s.separate_colour_plane_flag || s.bit_depth_luma != s.bit_depth_chroma {
                return Err(ENOSYS);
            }
            let format = match (s.chroma_format_idc, s.bit_depth_luma) {
                (1, 8) => Yuv420p,
                (1, 10) => Yuv420p10,
                (1, 12) if extended => Yuv420p12,
                (2, 8) if extended => Yuv422p,
                (2, 10) if extended => Yuv422p10,
                (2, 12) if extended => Yuv422p12,
                (3, 8) if extended => Yuv444p,
                (3, 10) if extended => Yuv444p10,
                (3, 12) if extended => Yuv444p12,
                _ => return Err(ENOSYS),
            };
            let [left, right, top, bottom] = s.conf_win.map(u64::from);
            if (left + right) * u64::from(s.sub_width_c) >= u64::from(s.width)
                || (top + bottom) * u64::from(s.sub_height_c) >= u64::from(s.height)
                || !s.width.is_multiple_of(s.sub_width_c.into())
                || !s.height.is_multiple_of(s.sub_height_c.into())
                || s.ordering.iter().any(|o| {
                    o.max_dec_pic_buffering_minus1 >= 16
                        || o.max_num_reorder_pics > o.max_dec_pic_buffering_minus1
                })
            {
                return Err(INVALID);
            }
            let w = s.pic_width_in_ctbs.checked_mul(s.ctb_size).ok_or(ENOMEM)?;
            let h = s.pic_height_in_ctbs.checked_mul(s.ctb_size).ok_or(ENOMEM)?;
            check_size(w, h)?;
            // 4:4:4 参考图像按三个全尺寸的 u16 平面存储，另留重排、输出和工作缓冲。
            if s.chroma_format_idc != 1
                && u64::from(w) * u64::from(h) * 128 > crate::limits::memory_bytes() as u64
            {
                return Err(ENOMEM);
            }
            if extended && sequence.as_ref().is_some_and(|(_, old)| *old != format) {
                return Err(ENOSYS);
            }
            sequence = Some((s, format));
        } else if kind < 32 && nal.get(2).is_some_and(|b| b & 128 != 0) {
            if start {
                return Err(ENOSYS);
            }
            start = true;
        }
    }
    Ok(sequence)
}

#[repr(C)]
struct Config {
    pix_fmt: i32,
    methods: i32,
    device_type: i32,
}

// 当前 NVENC 和 NVDEC 的 C 收发接口只接受主机 YUV420P 帧，内部转换 NV12。
// 允许指定 CUDA 设备上下文或由后端选卡，尚不能给编解码器传入 CUDA 帧池。
#[unsafe(no_mangle)]
extern "C" fn avcodec_get_hw_config(codec: *const c_void, index: i32) -> *const Config {
    static CUDA: Config = Config {
        pix_fmt: 0,
        methods: 1 | 4,
        device_type: 2,
    };
    if index == 0 && identify(codec).is_some() {
        &CUDA
    } else {
        ptr::null()
    }
}

#[unsafe(no_mangle)]
unsafe extern "C" fn avcodec_get_hw_frames_parameters(
    p: *mut CodecContext,
    device: *mut BufferRef,
    fmt: i32,
    out: *mut *mut BufferRef,
) -> i32 {
    // SAFETY: 仅查询本库上下文和只读硬件能力描述，失败不覆盖输出。
    let Some(c) = (unsafe { p.as_ref() }) else {
        return EINVAL;
    };
    if device.is_null() || out.is_null() || codec_number(c.codec).is_none() {
        return EINVAL;
    }
    let mut i = 0;
    // SAFETY: 每个已注册配置均为静态只读结构，序列以空指针结尾。
    while let Some(config) = unsafe { avcodec_get_hw_config(c.codec, i).as_ref() } {
        if config.pix_fmt == fmt && config.methods & 2 != 0 {
            // 若以后注册外部硬件帧池，需要同时接入该后端的参数回调。
            return ENOSYS;
        }
        i += 1;
    }
    // 当前 CUDA 编解码器只接受主机帧，按原协议返回 AVERROR(ENOENT)。
    -2
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn only_registered_hardware_has_device_config() {
        assert!(avcodec_get_hw_config(avcodec_find_decoder(H264), 0).is_null());
        for device in entries() {
            assert!(!avcodec_get_hw_config(device, 0).is_null());
            assert!(avcodec_get_hw_config(device, 1).is_null());
        }
    }
}
