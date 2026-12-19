// SPDX-License-Identifier: LGPL-2.1-or-later
//! 通过 FFmpeg 9.1.git 的发送、接收接口使用纯 Rust 音视频编解码器。
//! 只支持本库分配的对象。公开结构的未移植字段不能用来安装外部回调或硬件设备。

mod audio;
mod avc_cpu;
pub(crate) mod bsf;
pub(super) mod catalog;
mod dct;
mod dv;
mod elbg;
mod encode;
mod exif;
mod frame;
mod frame_side;
mod hardware;
pub(crate) mod metadata;
pub(crate) use catalog::avcodec_pix_fmt_to_codec_tag;
pub(crate) use frame::{av_frame_copy_props, av_frame_get_buffer, av_frame_move_ref, av_frame_ref};
pub(crate) use hardware::{check_hevc, check_hevc_sequence};
mod hdr;
pub(super) mod headers;
pub(in crate::avformat) mod iamf;
pub(super) mod packet;
mod params;
pub(super) mod parser;
mod platform;
mod smpte;
mod subtitle;
mod utils;
use super::*;
pub(super) use params::{avcodec_parameters_alloc, avcodec_parameters_free};
use rff_codec::{CodecParams, CodecRegistry, Decoder};
use rff_core::{Frame, VideoFrame};
use rff_format::avc;
use std::collections::VecDeque;

const H264: i32 = 27;
const HEVC: i32 = 172;

// 已校验的裸码流访问单元与公开 API 共用同一套 SPS/VUI 解析规则。
// 返回值第二项仅在 SPS VUI 显式携带 bitstream_restriction 时返回 max_num_reorder_frames。
pub(crate) fn avc_sequence_with_delay(
    data: &[u8],
    stream: &mut Stream,
) -> (Option<(i32, i32)>, Option<i32>) {
    let mut p = Parameters::empty();
    p.video_delay = -1;
    let _ = headers::avc_info(data, &mut p);
    let sar = p.sample_aspect_ratio;
    if sar.num > 0 && sar.den > 0 {
        stream.pixel_aspect = Some((sar.num as u32, sar.den as u32));
    }
    stream.color_range = match p.color_range {
        1 => rff_core::ColorRange::Limited,
        2 => rff_core::ColorRange::Full,
        _ => rff_core::ColorRange::Unspecified,
    };
    stream.color.primaries = p.color_primaries as u16;
    stream.color.transfer = p.color_trc as u16;
    stream.color.matrix = p.color_space as u16;
    let rate = p.framerate;
    let timing = (rate.num > 0 && rate.den > 0).then_some((rate.num, rate.den));
    let explicit_delay = (p.video_delay >= 0).then_some(p.video_delay);
    (timing, explicit_delay)
}

pub(crate) fn avc_has_b_slice(data: &[u8]) -> bool {
    avc::split_annexb(data).into_iter().any(|nal| {
        matches!(nal.first().map(|b| b & 31), Some(1 | 2 | 5))
            && headers::slice_type(nal) == Some(3)
    })
}

// 只读流描述里的原始配置，不为探测首帧提前分配解码器的参考图像。
pub(super) fn stream_info(p: &mut Parameters, data: &[u8]) {
    match p.codec_id {
        H264 if data.len() <= 1 << 20 => {
            if data.first() == Some(&1) {
                if let Some(cfg) = avc::parse_avcc(data) {
                    headers::avc_info(&cfg.headers_annexb, p);
                }
            } else if data
                .windows(3)
                .filter(|w| *w == [0, 0, 1])
                .nth(4096)
                .is_none()
            {
                headers::avc_info(data, p);
            }
        }
        86018 => headers::aac_info(data, p),
        _ => (),
    }
}

#[cfg(target_os = "macos")]
const AGAIN: i32 = -35;
#[cfg(not(target_os = "macos"))]
const AGAIN: i32 = -11;

#[repr(C)]
struct Codec {
    name: *const c_char,
    long_name: *const c_char,
    media_type: i32,
    id: i32,
    capabilities: i32,
    max_lowres: u8,
    // 复用公开字段之间的对齐空间，记录后端能否仅靠跳帧处理补全参数。
    skip_frame_fill_param: bool,
    priv_class: *const c_void,
    profiles: *const c_void,
    wrapper_name: *const c_char,
}

// SAFETY: 该类型只用于编解码器静态描述，所有指针均为空或指向只读的静态字符串。
unsafe impl Sync for Codec {}
static AVC: Codec = Codec {
    name: c"h264".as_ptr(),
    long_name: c"H.264 / AVC".as_ptr(),
    media_type: 0,
    id: H264,
    capabilities: 32,
    max_lowres: 0,
    skip_frame_fill_param: false,
    priv_class: ptr::null(),
    profiles: catalog::profiles(H264),
    wrapper_name: ptr::null(),
};

static H265: Codec = Codec {
    name: c"hevc".as_ptr(),
    long_name: c"H.265 / HEVC".as_ptr(),
    id: HEVC,
    profiles: catalog::profiles(HEVC),
    ..AVC
};

#[unsafe(no_mangle)]
extern "C" fn avpriv_codec_get_cap_skip_frame_fill_param(p: *const c_void) -> i32 {
    if codec_number(p).is_none() {
        return 0;
    }
    // SAFETY: 仅允许查询本库注册的静态编解码器，其他地址不会解引用。
    i32::from(unsafe { (*p.cast::<Codec>()).skip_frame_fill_param })
}
#[unsafe(no_mangle)]
unsafe extern "C" fn avpriv_h264_has_num_reorder_frames(p: *const CodecContext) -> i32 {
    // SAFETY: 上下文由本库分配，读取当前生效的 SPS，不访问调用者的包。
    unsafe { p.as_ref() }
        .filter(|c| c.codec_id == H264)
        .and_then(|c| c.state.as_ref()?.reorder)
        .unwrap_or(0)
}
fn codec_number(p: *const c_void) -> Option<i32> {
    if p == avcodec_find_decoder(H264) || p == encode::descriptor() {
        Some(H264)
    } else if p == avcodec_find_decoder(HEVC) {
        Some(HEVC)
    } else {
        hardware::identify(p)
            .or_else(|| audio::identify(p))
            .or_else(|| subtitle::identify(p))
            .map(|(_, n)| n)
    }
}

#[unsafe(no_mangle)]
pub(super) extern "C" fn avcodec_find_decoder(id: i32) -> *const c_void {
    match id {
        H264 => ptr::from_ref(&AVC).cast(),
        HEVC => ptr::from_ref(&H265).cast(),
        _ if !subtitle::by_id(id, false).is_null() => subtitle::by_id(id, false),
        _ => audio::by_id(id, false),
    }
}

#[unsafe(no_mangle)]
unsafe extern "C" fn avcodec_find_decoder_by_name(name: *const c_char) -> *const c_void {
    if name.is_null() {
        return ptr::null();
    }
    // SAFETY: 调用方提供以零结尾的有效名称。
    let name = unsafe { CStr::from_ptr(name) };
    match name.to_bytes() {
        b"h264" => avcodec_find_decoder(H264),
        b"hevc" => avcodec_find_decoder(HEVC),
        _ => {
            let sub = subtitle::by_name(name, false);
            if !sub.is_null() {
                return sub;
            }
            let decoder = audio::by_name(name, false);
            if decoder.is_null() {
                hardware::find(name, false)
            } else {
                decoder
            }
        }
    }
}

#[repr(C)]
struct CodecContext {
    av_class: *const c_void,
    log_level_offset: i32,
    codec_type: i32,
    codec: *const c_void,
    codec_id: i32,
    codec_tag: u32,
    priv_data: *mut c_void,
    internal: *mut c_void,
    opaque: *mut c_void,
    bit_rate: i64,
    flags: i32,
    flags2: i32,
    extradata: *mut u8,
    extradata_size: i32,
    time_base: Ratio,
    pkt_timebase: Ratio,
    framerate: Ratio,
    delay: i32,
    width: i32,
    height: i32,
    coded_width: i32,
    coded_height: i32,
    sample_aspect_ratio: Ratio,
    pix_fmt: i32,
    sw_pix_fmt: i32,
    color_primaries: i32,
    color_trc: i32,
    colorspace: i32,
    color_range: i32,
    chroma_sample_location: i32,
    field_order: i32,
    reserved_a: [u8; 4],
    has_b_frames: i32,
    reserved_b: [u8; 16],
    get_format: *const c_void,
    max_b_frames: i32,
    reserved_c: [u8; 128],
    gop_size: i32,
    reserved_d: [u8; 8],
    sample_rate: i32,
    sample_fmt: i32,
    ch_layout: ChannelLayout,
    frame_size: i32,
    block_align: i32,
    reserved_e: [u8; 12],
    initial_padding: i32,
    trailing_padding: i32,
    seek_preroll: i32,
    reserved_f: [u8; 144],
    hw_frames_ctx: *mut BufferRef,
    hw_device_ctx: *mut BufferRef,
    reserved_f2: [u8; 80],
    bits_per_coded_sample: i32,
    bits_per_raw_sample: i32,
    thread_count: i32,
    reserved_g: [u8; 12],
    execute: *const c_void,
    execute2: *const c_void,
    profile: i32,
    level: i32,
    reserved_h: [u8; 24],
    lowres: i32,
    reserved_hh: [u8; 4],
    codec_descriptor: *const c_void,
    reserved_hhh: [u8; 12],
    subtitle_header_size: i32,
    subtitle_header: *mut u8,
    reserved_sub: [u8; 16],
    coded_side_data: *mut c_void,
    nb_coded_side_data: i32,
    reserved_h2: [u8; 36],
    frame_num: i64,
    reserved_i: [u8; 16],
    decoded_side_data: *mut *mut c_void,
    nb_decoded_side_data: i32,
    alpha_mode: i32,
    reserved_i2: [u8; 8],
    state: Option<State>,
    encoder: Option<encode::Output>,
    device: i32,
    audio: Option<audio::Session>,
    subtitle_open: bool,
}

#[repr(C)]
pub(crate) struct AvFrame {
    pub(crate) data: [*mut u8; 8],
    pub(crate) linesize: [i32; 8],
    pub(crate) extended_data: *mut *mut u8,
    pub(crate) width: i32,
    pub(crate) height: i32,
    pub(crate) nb_samples: i32,
    pub(crate) format: i32,
    pub(crate) pict_type: i32,
    pub(crate) sample_aspect_ratio: Ratio,
    pub(crate) pts: i64,
    pub(crate) pkt_dts: i64,
    pub(crate) time_base: Ratio,
    pub(crate) quality: i32,
    pub(crate) opaque: *mut c_void,
    pub(crate) repeat_pict: i32,
    pub(crate) sample_rate: i32,
    pub(crate) buf: [*mut BufferRef; 8],
    extended_buf: *mut *mut BufferRef,
    pub(crate) nb_extended_buf: i32,
    pub(crate) side_data: *mut *mut c_void,
    pub(crate) nb_side_data: i32,
    pub(crate) flags: i32,
    pub(crate) color_range: i32,
    pub(crate) color_primaries: i32,
    pub(crate) color_trc: i32,
    pub(crate) colorspace: i32,
    pub(crate) chroma_location: i32,
    pub(crate) best_effort_timestamp: i64,
    pub(crate) metadata: *mut c_void,
    pub(crate) decode_error_flags: i32,
    pub(crate) hw_frames_ctx: *mut BufferRef,
    opaque_ref: *mut BufferRef,
    pub(crate) crop: [usize; 4],
    pub(crate) private_ref: *mut c_void,
    pub(crate) ch_layout: ChannelLayout,
    pub(crate) duration: i64,
    pub(crate) alpha_mode: i32,
}

#[cfg(target_pointer_width = "64")]
const _: () = {
    use std::mem::offset_of;
    assert!(size_of::<Codec>() == 56);
    assert!(offset_of!(CodecContext, state) == 872);
    assert!(offset_of!(CodecContext, width) == 112);
    assert!(offset_of!(CodecContext, hw_device_ctx) == 560);
    assert!(offset_of!(CodecContext, gop_size) == 332);
    assert!(offset_of!(CodecContext, ch_layout) == 352);
    assert!(offset_of!(CodecContext, profile) == 688);
    assert!(offset_of!(CodecContext, lowres) == 720);
    assert!(offset_of!(CodecContext, get_format) == 192);
    assert!(offset_of!(CodecContext, execute) == 672);
    assert!(offset_of!(CodecContext, thread_count) == 656);
    assert!(offset_of!(CodecContext, frame_num) == 824);
    assert!(offset_of!(CodecContext, coded_side_data) == 776);
    assert!(offset_of!(CodecContext, alpha_mode) == 860);
    assert!(size_of::<AvFrame>() == 424);
    assert!(offset_of!(AvFrame, pts) == 136);
    assert!(offset_of!(AvFrame, buf) == 184);
    assert!(offset_of!(AvFrame, best_effort_timestamp) == 304);
    assert!(offset_of!(AvFrame, duration) == 408);
};

// AVBufferRef 可以只覆盖原始分配的一部分，按最初的地址识别本库持有的 CUDA 显存。
// 普通 av_buffer_alloc 分配无自定义释放器，不需要进入设备注册表。
unsafe fn device_buffer(buf: *const BufferRef) -> bool {
    // SAFETY: 调用方持有有效的缓冲引用，只查看控制结构，不读取数据地址指向的内存。
    unsafe {
        buf.as_ref().is_some_and(|r| {
            let b = &*r.buffer;
            b.release.is_some() && crate::gpu::is_surface(b.data)
        })
    }
}

impl AvFrame {
    fn hardware(&self) -> bool {
        self.format == 117 || !self.hw_frames_ctx.is_null()
    }

    unsafe fn require_host(&self) -> Result<(), i32> {
        // SAFETY: 在帧引用被调用者持有期间检查其所有缓冲，防止只改 format 后误读显存。
        let extra = unsafe { self.extra_refs()? };
        if self.hardware()
            || self
                .buf
                .iter()
                .chain(extra)
                // SAFETY: 所有引用已经由当前帧持有，只查询其私有缓冲的类型。
                .any(|&p| unsafe { device_buffer(p) })
        {
            Err(ENOSYS)
        } else {
            Ok(())
        }
    }

    fn reset(&mut self) {
        // SAFETY: 该 C 布局只含整数和裸指针，调用前已释放所有平面。
        *self = unsafe { std::mem::zeroed() };
        self.extended_data = self.data.as_mut_ptr();
        self.format = -1;
        self.pts = NOPTS;
        self.pkt_dts = NOPTS;
        self.best_effort_timestamp = NOPTS;
        self.sample_aspect_ratio = ZERO;
        self.time_base = ZERO;
        self.color_primaries = 2;
        self.color_trc = 2;
        self.colorspace = 2;
    }
}

#[unsafe(no_mangle)]
pub(crate) extern "C" fn av_frame_alloc() -> *mut AvFrame {
    if !cfg!(target_pointer_width = "64") {
        return null_mut();
    }
    let p = av_mallocz(size_of::<AvFrame>()).cast::<AvFrame>();
    // SAFETY: 新分配的帧所有字段均可为零，内部平面表指针必须在最终地址上初始化。
    if let Some(f) = unsafe { p.as_mut() } {
        f.reset();
    }
    p
}

#[unsafe(no_mangle)]
pub(crate) unsafe extern "C" fn av_frame_unref(p: *mut AvFrame) {
    // SAFETY: 仅接收本库的帧和引用，调用方在此期间不能并发访问。
    unsafe {
        if let Some(f) = p.as_mut() {
            // 回调可观察释放顺序。边带先于像素缓冲，用户引用最后释放。
            frame_side::av_frame_side_data_free(&mut f.side_data, &mut f.nb_side_data);
            for buf in &mut f.buf {
                av_buffer_unref(buf);
            }
            f.unref_extra();
            crate::dict::av_dict_free((&raw mut f.metadata).cast());
            av_buffer_unref(&mut f.hw_frames_ctx);
            av_buffer_unref(&mut f.opaque_ref);
            queues::pools::av_refstruct_unref(&mut f.private_ref);
            crate::convert::layout::av_channel_layout_uninit(&mut f.ch_layout);
            f.reset();
        }
    }
}

#[unsafe(no_mangle)]
pub(crate) unsafe extern "C" fn av_frame_free(slot: *mut *mut AvFrame) {
    if !slot.is_null() {
        // SAFETY: 指针变量归调用方独占，内容为空或由 av_frame_alloc 创建。
        unsafe {
            let p = slot.replace(null_mut());
            av_frame_unref(p);
            av_free(p.cast());
        }
    }
}

#[unsafe(no_mangle)]
extern "C" fn avcodec_alloc_context3(codec: *const c_void) -> *mut CodecContext {
    if !cfg!(target_pointer_width = "64") || (!codec.is_null() && codec_number(codec).is_none()) {
        return null_mut();
    }
    let p = av_mallocz(size_of::<CodecContext>()).cast::<CodecContext>();
    if !p.is_null() {
        // SAFETY: 已分配整块空间，公开字段允许全零，私有的 Rust 状态必须显式初始化。
        unsafe {
            ptr::addr_of_mut!((*p).state).write(None);
            ptr::addr_of_mut!((*p).encoder).write(None);
            ptr::addr_of_mut!((*p).audio).write(None);
            let c = &mut *p;
            c.av_class = ptr::from_ref(&catalog::CLASS).cast();
            c.codec = codec;
            c.codec_type = if codec.is_null() {
                -1
            } else {
                (*codec.cast::<Codec>()).media_type
            };
            c.codec_id = codec_number(codec).unwrap_or(0);
            c.codec_descriptor = catalog::descriptor(c.codec_id);
            c.time_base = ZERO;
            c.pkt_timebase = ZERO;
            c.framerate = ZERO;
            c.sample_aspect_ratio = ZERO;
            c.pix_fmt = -1;
            c.sw_pix_fmt = -1;
            c.get_format = catalog::avcodec_default_get_format as *const c_void;
            c.execute = utils::avcodec_default_execute as *const c_void;
            c.execute2 = utils::avcodec_default_execute2 as *const c_void;
            c.thread_count = 1;
            if c.codec_type != 1 {
                c.color_primaries = 2;
                c.color_trc = 2;
                c.colorspace = 2;
            }
            c.profile = -99;
            c.level = -99;
            c.sample_fmt = -1;
            // 尚未收到完整帧的解析器会直接暴露默认值。AAC 编码器使用自动码率。
            c.bit_rate = match c.codec_type {
                0 if codec != encode::descriptor() => 200_000,
                1 if audio::identify(codec) != Some((true, 86018)) => 128_000,
                -1 => 128_000,
                _ => 0,
            };
            if c.codec_type == 0 || codec.is_null() {
                c.gop_size = 12;
            }
        }
    }
    p
}

#[unsafe(no_mangle)]
unsafe extern "C" fn avcodec_free_context(slot: *mut *mut CodecContext) {
    if slot.is_null() {
        return;
    }
    // SAFETY: 只有本模块创建的上下文和本库分配的参数缓冲区可交给此函数。
    unsafe {
        let p = slot.replace(null_mut());
        if !p.is_null() {
            av_free((*p).extradata.cast());
            av_free((*p).subtitle_header.cast());
            packet::av_packet_side_data_free(
                &mut (*p).coded_side_data,
                &mut (*p).nb_coded_side_data,
            );
            crate::convert::layout::av_channel_layout_uninit(&mut (*p).ch_layout);
            frame_side::av_frame_side_data_free(
                &mut (*p).decoded_side_data,
                &mut (*p).nb_decoded_side_data,
            );
            av_buffer_unref(&mut (*p).hw_frames_ctx);
            av_buffer_unref(&mut (*p).hw_device_ctx);
            ptr::drop_in_place(p);
            av_free(p.cast());
        }
    }
}

fn check_size(w: u32, h: u32) -> Result<(), i32> {
    if w == 0 || h == 0 {
        return Err(INVALID);
    }
    // 同时预留参考图像、显示重排、解码器临时工作空间和交给调用方的帧。
    if w > 16384
        || h > 16384
        || u64::from(w) * u64::from(h) * 64 > crate::limits::memory_bytes() as u64
    {
        return Err(ENOMEM);
    }
    Ok(())
}

fn extra_size(n: i32) -> Result<usize, i32> {
    let n = usize::try_from(n).map_err(|_| EINVAL)?;
    if n > (crate::limits::memory_bytes() / 32).min(1 << 20) {
        return Err(ENOMEM);
    }
    Ok(n)
}

#[unsafe(no_mangle)]
unsafe extern "C" fn avcodec_parameters_to_context(
    p: *mut CodecContext,
    params: *const Parameters,
) -> i32 {
    // SAFETY: 参数来自有效的输入流，目标上下文独占，两个对象不重叠。
    let (Some(c), Some(s)) = (unsafe { (p.as_mut(), params.as_ref()) }) else {
        return EINVAL;
    };
    if c.state.is_some()
        || c.encoder.is_some()
        || c.audio.is_some()
        || c.subtitle_open
        || (!c.codec.is_null() && codec_number(c.codec) != Some(s.codec_id))
    {
        return EINVAL;
    }
    // 用空参数获取所有动态字段的独立副本。任何一步失败都不改变旧上下文。
    let mut owned = Parameters::empty();
    // SAFETY: 来源为调用方的有效只读参数对象，新对象独占所有复制出来的指针。
    unsafe {
        let status = params::avcodec_parameters_copy(&mut owned, s);
        if status < 0 {
            return status;
        }
        av_free(c.extradata.cast());
        packet::av_packet_side_data_free(&mut c.coded_side_data, &mut c.nb_coded_side_data);
        crate::convert::layout::av_channel_layout_uninit(&mut c.ch_layout);
    }
    c.extradata = owned.extradata;
    c.ch_layout = owned.ch_layout;
    c.coded_side_data = owned.coded_side_data;
    c.nb_coded_side_data = owned.nb_coded_side_data;
    c.alpha_mode = s.alpha_mode;
    c.extradata_size = s.extradata_size;
    c.codec_type = s.codec_type;
    c.codec_id = s.codec_id;
    c.codec_descriptor = catalog::descriptor(c.codec_id);
    c.codec_tag = s.codec_tag;
    c.bit_rate = s.bit_rate;
    c.width = s.width;
    c.height = s.height;
    if s.codec_type == 1 {
        c.sample_fmt = s.format;
    } else {
        c.pix_fmt = s.format;
    }
    c.profile = s.profile;
    c.level = s.level;
    c.field_order = s.field_order;
    if s.codec_type == 0 {
        c.color_primaries = s.color_primaries;
        c.color_trc = s.color_trc;
        c.colorspace = s.color_space;
    }
    c.color_range = s.color_range;
    c.chroma_sample_location = s.chroma_location;
    c.has_b_frames = s.video_delay;
    c.bits_per_raw_sample = s.bits_per_raw_sample;
    c.bits_per_coded_sample = s.bits_per_coded_sample;
    c.sample_rate = s.sample_rate;
    c.frame_size = s.frame_size;
    c.block_align = s.block_align;
    c.initial_padding = s.initial_padding;
    c.trailing_padding = s.trailing_padding;
    c.seek_preroll = s.seek_preroll;
    c.framerate = s.framerate;
    c.sample_aspect_ratio = s.sample_aspect_ratio;
    0
}

// 将 SPS 还原为 RBSP，并用实际解码器的解析逻辑检查未裁剪的宏块网格。
// 容器和裁剪窗口都可能只声明一小块可见区域，参考帧仍会按完整的编码尺寸分配。
fn check_sps(nal: &[u8]) -> Result<(), i32> {
    match parse_sps(nal) {
        Err(ENOSYS) => high10_sequence(nal).map(|_| ()),
        other => other.map(|_| ()),
    }
}

fn high10_sequence(
    nal: &[u8],
) -> Result<(oxideav_h264::sps::Sps, crate::video::avc::Description), i32> {
    let (sps, desc) = crate::video::avc::parse_sequence(nal).map_err(media_error)?;
    if desc.format != PixelFormat::Yuv420p10 {
        return Err(ENOSYS);
    }
    Ok((sps, desc))
}

pub(crate) fn parse_sps(nal: &[u8]) -> Result<rusty_h264_decoder::Sps, i32> {
    if !(2..=65535).contains(&nal.len()) {
        return Err(INVALID);
    }
    let mut rbsp = Vec::new();
    rbsp.try_reserve_exact(nal.len()).map_err(|_| ENOMEM)?;
    let mut zeros = 0;
    for &b in &nal[1..] {
        if zeros >= 2 && b == 3 {
            zeros = 0;
            continue;
        }
        zeros = if b == 0 { zeros + 1 } else { 0 };
        rbsp.push(b);
    }
    let sps = catch_unwind(|| rusty_h264_decoder::Sps::parse(&rbsp))
        .map_err(|_| INVALID)?
        .map_err(|err| match err {
            rusty_h264_decoder::DecodeError::Unsupported(_) => ENOSYS,
            _ => INVALID,
        })?;
    if sps.max_num_ref_frames > 16
        || sps.seq_parameter_set_id > 31
        || (u64::from(sps.frame_crop_left) + u64::from(sps.frame_crop_right)) * 2
            >= sps.coded_width() as u64
        || (u64::from(sps.frame_crop_top) + u64::from(sps.frame_crop_bottom))
            * sps.crop_unit_y() as u64
            >= sps.coded_height() as u64
    {
        return Err(INVALID);
    }
    check_size(
        sps.coded_width().try_into().map_err(|_| ENOMEM)?,
        sps.coded_height().try_into().map_err(|_| ENOMEM)?,
    )?;
    Ok(sps)
}

// 限制每个访问单元的 NAL 数和图像数。容器声明的宽高可能与实际 SPS 不一致。
pub(crate) fn check_annexb(data: &[u8]) -> Result<(), i32> {
    if data.len() > crate::limits::memory_bytes() / 16 {
        return Err(ENOMEM);
    }
    if !data.starts_with(&[0, 0, 1]) && !data.starts_with(&[0, 0, 0, 1]) {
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
    let mut picture = false;
    let nals = avc::split_annexb(data);
    if nals.is_empty() {
        return Err(INVALID);
    }
    for nal in nals {
        if nal[0] & 128 != 0 {
            return Err(INVALID);
        }
        match nal[0] & 31 {
            7 => check_sps(nal)?,
            // first_mb_in_slice 的无符号指数哥伦布码 1 表示第一个宏块。
            1 | 5 if nal.get(1).is_some_and(|b| b & 128 != 0) => {
                if picture {
                    return Err(ENOSYS);
                }
                picture = true;
            }
            _ => {}
        }
    }
    Ok(())
}

// 严格按 avcC 声明的长度字段解析，拒绝截断包。裸 Annex-B 则保留起始码。
fn annexb(data: &[u8], prefix: usize) -> Result<Vec<u8>, i32> {
    convert(data, prefix, false)
}

fn convert(mut data: &[u8], prefix: usize, hevc: bool) -> Result<Vec<u8>, i32> {
    let limit = crate::limits::memory_bytes() / 16;
    if data.is_empty() || !matches!(prefix, 0 | 1 | 2 | 4) {
        return Err(INVALID);
    }
    if data.len() > limit {
        return Err(ENOMEM);
    }
    let mut out = Vec::new();
    out.try_reserve_exact(data.len()).map_err(|_| ENOMEM)?;
    if prefix == 0 {
        out.extend_from_slice(data);
    } else {
        let mut count = 0;
        while !data.is_empty() {
            let (len, rest) = data.split_at_checked(prefix).ok_or(INVALID)?;
            let n = len.iter().fold(0usize, |a, b| a << 8 | usize::from(*b));
            if n == 0 {
                return Err(INVALID);
            }
            let (nal, rest) = rest.split_at_checked(n).ok_or(INVALID)?;
            count += 1;
            if count > 4096 || n + 4 > limit.saturating_sub(out.len()) {
                return Err(ENOMEM);
            }
            out.try_reserve(n + 4).map_err(|_| ENOMEM)?;
            out.extend_from_slice(&[0, 0, 0, 1]);
            out.extend_from_slice(nal);
            data = rest;
        }
    }
    if hevc {
        check_hevc(&out)?;
    } else {
        check_annexb(&out)?;
    }
    Ok(out)
}

struct Timing {
    pts: i64,
    dts: i64,
    duration: i64,
    key: bool,
}

struct Picture {
    video: VideoFrame,
    time: Timing,
    pict_type: i32,
    discard: bool,
    messages: Vec<Vec<u8>>,
}

enum VideoBackend {
    Avc(Box<avc_cpu::Avc>),
    Other(Box<dyn Decoder>),
}

struct State {
    decoder: VideoBackend,
    prefix: usize,
    hevc: bool,
    headers: Vec<u8>,
    drained: bool,
    pending: Option<Picture>,
    timing: VecDeque<Timing>,
    reorder: Option<i32>,
}

impl State {
    fn new(c: &CodecContext) -> Result<Self, i32> {
        let hevc = c.codec_id == HEVC;
        let id = if hevc { CodecId::Hevc } else { CodecId::H264 };
        if c.width != 0 || c.height != 0 {
            check_size(c.width as u32, c.height as u32)?;
        }
        let n = extra_size(c.extradata_size)?;
        let (prefix, headers) = if n == 0 {
            (0, Vec::new())
        } else {
            if c.extradata.is_null() {
                return Err(EINVAL);
            }
            // SAFETY: extradata 为调用方或 parameters_to_context 分配的 n 字节数据，读取前已检查长度。
            let data = unsafe { std::slice::from_raw_parts(c.extradata, n) };
            if data[0] == 1 {
                let cfg = if hevc {
                    rff_format::hvc::parse_hvcc(data)
                } else {
                    avc::parse_avcc(data)
                }
                .ok_or(INVALID)?;
                if !matches!(cfg.nal_len, 1 | 2 | 4) {
                    return Err(INVALID);
                }
                (cfg.nal_len, cfg.headers_annexb)
            } else {
                (0, data.to_vec())
            }
        };
        if !headers.is_empty() {
            if hevc {
                check_hevc(&headers)?;
            } else {
                check_annexb(&headers)?;
            }
        }
        let reorder = if hevc || headers.is_empty() {
            None
        } else {
            headers::reorder(&headers)
        };
        let mut headers = headers;
        let device = hardware::identify(c.codec).is_some();
        let decoder = if !hevc && !device {
            VideoBackend::Avc(Box::new(avc_cpu::Avc::new(c.has_b_frames)))
        } else {
            let mut decoder = if device {
                crate::gpu::decoder(id, c.device).map_err(|_| ENOSYS)?
            } else {
                let mut registry = CodecRegistry::new();
                rff_codec_hevc::register(&mut registry);
                registry.find_decoder(id).map_err(media_error)?
            };
            decoder
                .configure(&CodecParams {
                    codec_id: id,
                    // 硬件接口直接接收 Annex B，参数集在送入首包时附加一次。
                    extradata: if device {
                        Vec::new()
                    } else {
                        std::mem::take(&mut headers)
                    },
                    width: c.width as u32,
                    height: c.height as u32,
                    ..Default::default()
                })
                .map_err(media_error)?;
            VideoBackend::Other(decoder)
        };
        Ok(Self {
            decoder,
            prefix,
            hevc,
            headers,
            drained: false,
            pending: None,
            timing: VecDeque::new(),
            reorder,
        })
    }

    fn receive(&mut self) -> Result<Picture, i32> {
        if let Some(frame) = self.pending.take() {
            return Ok(frame);
        }
        let decoder = match &mut self.decoder {
            VideoBackend::Avc(decoder) => return decoder.receive(self.drained),
            VideoBackend::Other(decoder) => decoder,
        };
        match decoder.receive_frame() {
            Ok(Frame::Video(video)) => {
                let pts = video.pts.unwrap_or(NOPTS);
                let time = self
                    .timing
                    .iter()
                    .position(|t| t.pts == pts)
                    .and_then(|i| self.timing.remove(i))
                    .unwrap_or(Timing {
                        pts,
                        dts: NOPTS,
                        duration: 0,
                        key: false,
                    });
                Ok(Picture {
                    video,
                    time,
                    pict_type: 0,
                    discard: false,
                    messages: Vec::new(),
                })
            }
            Ok(_) => Err(INVALID),
            Err(Error::Again) => Err(AGAIN),
            Err(e) => Err(media_error(e)),
        }
    }

    fn send(&mut self, p: Option<&Packet>) -> Result<(), i32> {
        if self.drained {
            return Err(EOF);
        }
        let Some(pkt) = p.filter(|p| p.size != 0 || !p.data.is_null()) else {
            if let VideoBackend::Other(decoder) = &mut self.decoder {
                decoder.flush();
            }
            self.drained = true;
            return Ok(());
        };
        if pkt.size <= 0 || pkt.data.is_null() {
            return Err(EINVAL);
        }
        if pkt.size as usize > crate::limits::memory_bytes() / 16 {
            return Err(ENOMEM);
        }
        // 换 GOP 时后端会一次吐出前一个 GOP 的重排帧。提前取一个待交付帧，
        // 仍允许送入下一个访问单元。若调用者连续发送而不接收，再返回 EAGAIN。
        if self.pending.is_some() {
            return Err(AGAIN);
        }
        match self.receive() {
            Ok(frame) => self.pending = Some(frame),
            Err(AGAIN) => {}
            Err(e) => return Err(e),
        }
        // SAFETY: C 发送接口要求输入在调用期间有 size 个可读字节；解码器不保留其指针。
        let bytes = unsafe { std::slice::from_raw_parts(pkt.data, pkt.size as usize) };
        let mut data = if self.hevc {
            convert(bytes, self.prefix, true)?
        } else {
            annexb(bytes, self.prefix)?
        };
        if !self.headers.is_empty() {
            self.headers.try_reserve(data.len()).map_err(|_| ENOMEM)?;
            self.headers.extend_from_slice(&data);
            data = std::mem::take(&mut self.headers);
        }
        let reorder = if !self.hevc && (self.reorder.is_none() || pkt.flags & 1 != 0) {
            headers::reorder(&data)
        } else {
            None
        };
        let decoder = match &mut self.decoder {
            VideoBackend::Avc(decoder) => {
                decoder.send(&data, pkt)?;
                self.reorder = reorder.or(self.reorder);
                return Ok(());
            }
            VideoBackend::Other(decoder) => decoder,
        };
        let mut input = rff_core::Packet::from_data(0, data);
        input.pts = (pkt.pts != NOPTS).then_some(pkt.pts);
        input.dts = (pkt.dts != NOPTS).then_some(pkt.dts);
        input.duration = pkt.duration;
        input.flags.keyframe = pkt.flags & 1 != 0;
        decoder.send_packet(&input).map_err(media_error)?;
        self.reorder = reorder.or(self.reorder);
        // H.264 的显示重排最多保留 16 帧。限制无图像配置包导致的时间戳积压。
        if self.timing.len() == 32 {
            self.timing.pop_front();
        }
        self.timing.push_back(Timing {
            pts: pkt.pts,
            dts: pkt.dts,
            duration: pkt.duration,
            key: input.flags.keyframe,
        });
        Ok(())
    }
}

fn guarded(f: impl FnOnce() -> Result<(), i32>) -> i32 {
    match catch_unwind(AssertUnwindSafe(f)) {
        Ok(Ok(())) => 0,
        Ok(Err(e)) => e,
        Err(_) => INVALID,
    }
}

#[unsafe(no_mangle)]
unsafe extern "C" fn avcodec_open2(
    p: *mut CodecContext,
    codec: *const c_void,
    opts: *mut *mut crate::dict::Dict,
) -> i32 {
    // SAFETY: p 是本库创建的、调用方独占的解码上下文。
    let Some(c) = (unsafe { p.as_mut() }) else {
        return EINVAL;
    };
    let codec = if codec.is_null() { c.codec } else { codec };
    if !c.codec.is_null() && c.codec != codec {
        return EINVAL;
    }
    let Some(number) = codec_number(codec) else {
        return EINVAL;
    };
    if c.codec_id != 0 && c.codec_id != number {
        return EINVAL;
    }
    let hardware = hardware::identify(codec);
    if !c.hw_frames_ctx.is_null() || (!c.hw_device_ctx.is_null() && hardware.is_none()) {
        return ENOSYS;
    }
    if let Some((encoding, id)) = subtitle::identify(codec) {
        return subtitle::open(c, codec, encoding, id);
    }
    if codec == encode::descriptor() {
        // SAFETY: 可选字典和上下文均由调用方独占，成功后移除已消费的选项。
        return guarded(|| unsafe { encode::open(c, opts) });
    }
    if c.state.is_some() || c.encoder.is_some() || c.audio.is_some() || c.subtitle_open {
        return 0;
    }
    guarded(|| {
        c.codec = codec;
        c.codec_type = 0;
        c.codec_id = number;
        c.codec_descriptor = catalog::descriptor(number);
        if let Some((encode, _)) = audio::identify(codec) {
            c.codec_type = 1;
            c.audio = Some(audio::Session::open(c, encode)?);
            return Ok(());
        }
        let mut consumed = Vec::new();
        if let Some((encoder, _)) = hardware {
            // SAFETY: 设备和可选字典均在上下文打开期间保持有效。
            let (device, options, keys) = unsafe { hardware::options(c, opts, encoder) }?;
            c.device = device;
            consumed = keys;
            if encoder {
                encode::open_gpu(c, &options)?;
            }
        }
        if c.encoder.is_none() {
            c.state = Some(State::new(c)?);
        }
        // SAFETY: 成功获取后端后才能从字典移除已识别的配置项。
        unsafe { hardware::consume(opts, consumed) };
        c.thread_count = 1;
        c.pix_fmt = if number == HEVC && c.pix_fmt == 62 {
            62
        } else {
            0
        };
        if c.state.is_some() {
            c.coded_width = c.width;
            c.coded_height = c.height;
        } else {
            c.sw_pix_fmt = c.pix_fmt;
        }
        Ok(())
    })
}

#[unsafe(no_mangle)]
unsafe extern "C" fn avcodec_is_open(p: *mut CodecContext) -> i32 {
    // SAFETY: 非空 p 由本库创建并在查询期间保持有效。
    i32::from(unsafe { p.as_ref() }.is_some_and(|c| {
        c.state.is_some() || c.encoder.is_some() || c.audio.is_some() || c.subtitle_open
    }))
}

#[unsafe(no_mangle)]
unsafe extern "C" fn avcodec_flush_buffers(p: *mut CodecContext) {
    // SAFETY: 调用者独占上下文。重新创建解码器，丢弃旧参考帧并允许再次送包。
    let Some(c) = (unsafe { p.as_mut() }) else {
        return;
    };
    if c.state.take().is_some() {
        c.state = catch_unwind(AssertUnwindSafe(|| State::new(c)))
            .ok()
            .and_then(Result::ok);
    } else if c.audio.as_ref().is_some_and(audio::Session::decoding) {
        let old = c.audio.take();
        c.audio = catch_unwind(AssertUnwindSafe(|| audio::Session::open(c, false)))
            .ok()
            .and_then(Result::ok);
        // 上游清空包与解码状态，但跨帧的跳过计数仍生效。
        if let (Some(dec), Some(prev)) = (&mut c.audio, old) {
            dec.reset(&prev);
        }
    }
}

#[unsafe(no_mangle)]
unsafe extern "C" fn avcodec_send_packet(p: *mut CodecContext, packet: *const Packet) -> i32 {
    // SAFETY: 上下文不与包重叠，非空输入包在发送过程中保持有效。
    let Some(c) = (unsafe { p.as_mut() }) else {
        return EINVAL;
    };
    guarded(|| {
        // SAFETY: 空指针表示排空，非空包及其中的数据在调用期间有效。
        unsafe {
            if packet.as_ref().is_some_and(|pkt| device_buffer(pkt.buf)) {
                return Err(ENOSYS);
            }
            if let Some(audio) = c.audio.as_mut() {
                return audio.send_packet(packet.as_ref());
            }
            c.state.as_mut().ok_or(EINVAL)?.send(packet.as_ref())
        }
    })
}

#[unsafe(no_mangle)]
unsafe extern "C" fn avcodec_receive_frame_flags(
    p: *mut CodecContext,
    frame: *mut AvFrame,
    flags: u32,
) -> i32 {
    if p.is_null() || frame.is_null() {
        return EINVAL;
    }
    // SAFETY: 调用方对两个独立对象拥有独占访问权，先释放上一帧，包括错误和 EOF 路径。
    unsafe { av_frame_unref(frame) };
    // SAFETY: 非空 frame 由 av_frame_alloc 创建，p 是独立的解码上下文。
    let (Some(c), Some(f)) = (unsafe { (p.as_mut(), frame.as_mut()) }) else {
        return EINVAL;
    };
    // 此处不使用 FFmpeg 的帧级线程队列，SYNCHRONOUS 与常规接收走同一条路径。
    if flags & !1 != 0 {
        return ENOSYS;
    }
    guarded(|| {
        if let Some(audio) = c.audio.as_mut() {
            audio.receive_frame(f, c.pkt_timebase)?;
            c.sample_rate = f.sample_rate;
            c.sample_fmt = f.format;
            c.ch_layout = f.ch_layout;
            c.frame_num = c.frame_num.saturating_add(1);
            return Ok(());
        }
        let s = c.state.as_mut().ok_or(EINVAL)?;
        let picture = s.receive()?;
        f.fill(picture.video)?;
        f.pkt_dts = picture.time.dts;
        f.duration = picture.time.duration;
        f.pict_type = picture.pict_type;
        if picture.time.key {
            f.flags |= 2;
        }
        if f.pts == NOPTS {
            f.best_effort_timestamp = f.pkt_dts;
        }
        for msg in &picture.messages {
            // SAFETY: 未注册 SEI 各自持有独立条目，调用者可在解码上下文释放后保留帧。
            unsafe {
                let side = frame_side::av_frame_new_side_data(f, 20, msg.len());
                if side.is_null() {
                    av_frame_unref(f);
                    return Err(ENOMEM);
                }
                ptr::copy_nonoverlapping(msg.as_ptr(), (*side).data, msg.len());
            }
        }
        f.chroma_location = c.chroma_sample_location;
        f.color_range = c.color_range;
        f.color_primaries = c.color_primaries;
        f.color_trc = c.color_trc;
        f.colorspace = c.colorspace;
        f.sample_aspect_ratio = c.sample_aspect_ratio;
        c.width = f.width;
        c.height = f.height;
        c.pix_fmt = f.format;
        c.sw_pix_fmt = f.format;
        c.frame_num = c.frame_num.saturating_add(1);
        Ok(())
    })
}

#[unsafe(no_mangle)]
unsafe extern "C" fn avcodec_receive_frame(p: *mut CodecContext, frame: *mut AvFrame) -> i32 {
    // SAFETY: 与带 flags 的入口完全相同，默认参数为 0。
    unsafe { avcodec_receive_frame_flags(p, frame, 0) }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::avutil::isolated;

    #[test]
    fn crop_cannot_hide_oversized_sps() {
        // 编码宽 1025 个宏块，右裁 16384 像素，显示宽度却只有 16。
        let nal = [0x67, 66, 0, 50, 0xf4, 0, 0x20, 0x0f, 0xc0, 1, 0, 0x0e, 0x80];
        assert_eq!(avc::sps_dimensions(&nal), Some((16, 16)));
        assert_eq!(check_sps(&nal), Err(ENOMEM));
    }

    #[test]
    fn rejects_bad_lengths_and_excessive_access_units() {
        assert_eq!(
            annexb(&[0, 2, 0x65, 0x80], 2).unwrap(),
            [0, 0, 0, 1, 0x65, 0x80]
        );
        assert_eq!(annexb(&[0, 2, 0x65], 2), Err(INVALID));
        assert_eq!(annexb(&[0, 0, 0], 3), Err(INVALID));
        assert_eq!(check_annexb(&[0, 0, 1]), Err(INVALID));
        assert_eq!(check_annexb(&[0, 0, 1, 0x67]), Err(INVALID));
        assert_eq!(check_annexb(&[0, 0, 1, 0x65, 0x80].repeat(2)), Err(ENOSYS));
        assert_eq!(check_annexb(&[0, 0, 1, 0x09].repeat(4097)), Err(ENOMEM));
        assert_eq!(check_size(u32::MAX, u32::MAX), Err(ENOMEM));
    }

    #[test]
    fn decode_and_retain_frame_across_flush() {
        isolated(|| {
            // 用本项目的 Rust 编码器即时生成测试流，避免依赖本机媒体文件或外部工具。
            let mut registry = CodecRegistry::new();
            rff_codec_h264::register(&mut registry);
            let mut encoder = registry.find_encoder(CodecId::H264).unwrap();
            encoder.configure(&Default::default()).unwrap();
            encoder
                .send_frame(&Frame::Video(VideoFrame {
                    width: 32,
                    height: 16,
                    format: PixelFormat::Yuv420p,
                    planes: vec![vec![96; 512], vec![128; 128], vec![128; 128]],
                    strides: vec![32, 16, 16],
                    pts: Some(77),
                }))
                .unwrap();
            encoder.flush();
            let mut input = encoder.receive_packet().unwrap();
            let packet = Packet {
                data: input.data.as_mut_ptr(),
                size: input.data.len() as i32,
                pts: 77,
                dts: 67,
                duration: 10,
                flags: 1,
                ..Packet::blank()
            };
            let codec = avcodec_find_decoder(H264);
            assert!(!codec.is_null());
            assert!(avcodec_find_decoder(0).is_null());
            let mut ctx = avcodec_alloc_context3(codec);
            let mut frame = av_frame_alloc();
            assert!(!ctx.is_null() && !frame.is_null());
            // SAFETY: packet 借用本作用域内的编码结果，所有 C 对象由本库创建且独占访问。
            unsafe {
                assert_eq!(avcodec_is_open(ctx), 0);
                assert_eq!(avcodec_open2(ctx, codec, null_mut()), 0);
                assert_eq!(avcodec_receive_frame(ctx, frame), AGAIN);
                assert_eq!(avcodec_send_packet(ctx, &packet), 0);
                assert_eq!(avcodec_send_packet(ctx, ptr::null()), 0);
                assert_eq!(avcodec_receive_frame(ctx, frame), 0);
                assert_eq!(
                    ((*frame).width, (*frame).height, (*frame).format),
                    (32, 16, 0)
                );
                assert_eq!(
                    ((*frame).pts, (*frame).pkt_dts, (*frame).duration),
                    (77, 67, 10)
                );
                assert_eq!((*frame).flags & 2, 2);
                assert_eq!((*frame).extended_data, (*frame).data.as_mut_ptr());
                let mut retained = av_buffer_ref((*frame).buf[0]);
                assert!(!retained.is_null());
                assert_eq!(avcodec_receive_frame(ctx, frame), EOF);
                assert_eq!(avcodec_send_packet(ctx, ptr::null()), EOF);
                assert!((*frame).data[0].is_null());
                assert_eq!((*frame).pts, NOPTS);
                avcodec_flush_buffers(ctx);
                assert_eq!(avcodec_receive_frame(ctx, frame), AGAIN);
                av_frame_free(&mut frame);
                avcodec_free_context(&mut ctx);
                assert!(ctx.is_null() && frame.is_null());
                assert_eq!(av_buffer_get_ref_count(retained), 1);
                assert!((*(*retained).data).abs_diff(96) <= 2);
                av_buffer_unref(&mut retained);
            }
        });
    }
}
