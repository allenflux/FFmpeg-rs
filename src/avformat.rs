// SPDX-License-Identifier: LGPL-2.1-or-later
//! FFmpeg 9.1.git（a969c0ca8a）64 位 C 读取接口。
//! 输入上下文和包必须由本库管理，不能和其他实现的释放函数混用。
//! 同一上下文只允许一个线程操作，取出的不同包引用则可独立释放。

mod access;
mod avio;
pub(crate) mod decoder;
mod directory;
mod extension;
pub(crate) use extension::stream_mime;
mod helpers;
pub(crate) use helpers::video_size;
pub(crate) mod audio_seek;
mod mov;
pub(crate) use mov::{MovTiming, StsdSwitch};
pub(crate) mod ogg;
mod output;
mod queues;
mod seek;
pub(crate) mod wave;
use crate::avutil::{av_free, av_mallocz};
use rff_core::{CodecId, Error, MediaType, PixelFormat, SampleFormat};
use rff_format::{Demuxer, Stream};
use std::ffi::{CStr, CString, c_char, c_void};
use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom};
use std::ops::{Deref, DerefMut};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::Path;
use std::ptr::{self, null_mut};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

const INVALID: i32 = -i32::from_le_bytes(*b"INDA");
const EOF: i32 = -i32::from_le_bytes(*b"EOF ");
const NO_DECODER: i32 = -i32::from_le_bytes(*b"\xf8DEC");
const NO_STREAM: i32 = -i32::from_le_bytes(*b"\xf8STR");
const ENOMEM: i32 = -12;
const EINVAL: i32 = -22;
#[cfg(target_os = "macos")]
const ENOSYS: i32 = -78;
#[cfg(not(target_os = "macos"))]
const ENOSYS: i32 = -38;
const NOPTS: i64 = i64::MIN;
const PADDING: usize = 64;

#[repr(C)]
#[derive(Clone, Copy)]
pub(crate) struct Ratio {
    pub(crate) num: i32,
    pub(crate) den: i32,
}

const ZERO: Ratio = Ratio { num: 0, den: 1 };

#[repr(C)]
pub(crate) struct BufferRef {
    buffer: *mut Buffer,
    pub(crate) data: *mut u8,
    pub(crate) size: usize,
}

// AVBuffer 是私有类型。把计数和数据放在同一个对齐分配中，引用本身另行分配。
#[repr(align(64))]
struct Buffer {
    refs: AtomicUsize,
    data: *mut u8,
    capacity: usize,
    opaque: *mut c_void,
    release: Option<unsafe extern "C" fn(*mut c_void, *mut u8)>,
    readonly: bool,
}

impl BufferRef {
    // 引用可以只覆盖原分配的一部分。先核对引用自身，再检查调用方指定的子区间。
    unsafe fn covers(&self, address: usize, bytes: usize) -> bool {
        // SAFETY: 调用方正在持有有效引用，私有计数头在本次检查期间存活。
        let Some(b) = (unsafe { self.buffer.as_ref() }) else {
            return false;
        };
        (bytes == 0 || (!b.data.is_null() && !self.data.is_null()))
            && self
                .data
                .addr()
                .checked_sub(b.data.addr())
                .and_then(|n| n.checked_add(self.size))
                .is_some_and(|n| n <= b.capacity)
            && address
                .checked_sub(self.data.addr())
                .and_then(|n| n.checked_add(bytes))
                .is_some_and(|n| n <= self.size)
    }
}

#[unsafe(no_mangle)]
pub(crate) unsafe extern "C" fn av_buffer_default_free(_opaque: *mut c_void, data: *mut u8) {
    // SAFETY: 使用默认释放器时，调用方必须使用本库内存分配函数创建数据。
    unsafe { av_free(data.cast()) };
}

#[unsafe(no_mangle)]
pub(crate) unsafe extern "C" fn av_buffer_create(
    data: *mut u8,
    size: usize,
    free: Option<unsafe extern "C" fn(*mut c_void, *mut u8)>,
    opaque: *mut c_void,
    flags: i32,
) -> *mut BufferRef {
    if (size != 0 && data.is_null()) || size > isize::MAX as usize {
        return null_mut();
    }
    let out = av_buffer_allocz(0);
    // SAFETY: 仅在引用创建成功后接管外部数据。释放时传回原始指针，即使上层截取过引用。
    unsafe {
        if !out.is_null() {
            let b = &mut *(*out).buffer;
            b.data = data;
            b.capacity = size;
            b.opaque = opaque;
            b.release = Some(free.unwrap_or(av_buffer_default_free));
            b.readonly = flags & 1 != 0;
            (*out).data = data;
            (*out).size = size;
        }
    }
    out
}

#[unsafe(no_mangle)]
pub(crate) unsafe extern "C" fn av_buffer_get_opaque(buf: *const BufferRef) -> *mut c_void {
    // SAFETY: 引用有效时持有缓冲区，返回的附加指针由调用方解释。
    unsafe { buf.as_ref().map_or(null_mut(), |b| (*b.buffer).opaque) }
}

#[unsafe(no_mangle)]
pub(crate) extern "C" fn av_buffer_allocz(size: usize) -> *mut BufferRef {
    let Some(total) = size.checked_add(size_of::<Buffer>()) else {
        return null_mut();
    };
    let buffer = av_mallocz(total).cast::<Buffer>();
    if buffer.is_null() {
        return null_mut();
    }
    let out = av_mallocz(size_of::<BufferRef>()).cast::<BufferRef>();
    // SAFETY: av_mallocz 保证 64 字节对齐，已预留计数头与 size 字节的数据。
    unsafe {
        if out.is_null() {
            av_free(buffer.cast());
        } else {
            buffer.write(Buffer {
                refs: AtomicUsize::new(1),
                data: buffer.add(1).cast(),
                capacity: size,
                opaque: null_mut(),
                release: None,
                readonly: false,
            });
            out.write(BufferRef {
                buffer,
                data: buffer.add(1).cast(),
                size,
            });
        }
    }
    out
}

#[unsafe(no_mangle)]
pub(crate) extern "C" fn av_buffer_alloc(size: usize) -> *mut BufferRef {
    av_buffer_allocz(size)
}

#[unsafe(no_mangle)]
pub(crate) unsafe extern "C" fn av_buffer_ref(src: *const BufferRef) -> *mut BufferRef {
    // SAFETY: 调用方持有 src 的有效引用，引用加一之前数据不会被最后一个持有者释放。
    unsafe {
        let Some(src) = src.as_ref() else {
            return null_mut();
        };
        let out = av_mallocz(size_of::<BufferRef>()).cast::<BufferRef>();
        if !out.is_null() {
            if (*src.buffer)
                .refs
                .try_update(Ordering::Relaxed, Ordering::Relaxed, |n| {
                    (n < i32::MAX as usize).then_some(n + 1)
                })
                .is_err()
            {
                av_free(out.cast());
                return null_mut();
            }
            ptr::copy_nonoverlapping(src, out, 1);
        }
        out
    }
}

#[unsafe(no_mangle)]
pub(crate) unsafe extern "C" fn av_buffer_unref(slot: *mut *mut BufferRef) {
    // SAFETY: slot 独占引用对象。交换置空后仅最后一个引用可以释放共享数据。
    unsafe {
        if slot.is_null() {
            return;
        }
        let old = slot.replace(null_mut());
        if !old.is_null() {
            let buffer = (*old).buffer;
            av_free(old.cast());
            if (*buffer).refs.fetch_sub(1, Ordering::AcqRel) == 1 {
                if let Some(release) = (*buffer).release {
                    release((*buffer).opaque, (*buffer).data);
                }
                av_free(buffer.cast());
            }
        }
    }
}

#[unsafe(no_mangle)]
pub(crate) unsafe extern "C" fn av_buffer_get_ref_count(buf: *const BufferRef) -> i32 {
    // SAFETY: 有效引用持有计数头，读取期间不会释放。
    unsafe {
        buf.as_ref()
            .map_or(0, |b| (*b.buffer).refs.load(Ordering::Acquire) as i32)
    }
}

#[unsafe(no_mangle)]
pub(crate) unsafe extern "C" fn av_buffer_is_writable(buf: *const BufferRef) -> i32 {
    // SAFETY: 计数为一时必定持有有效引用，还需要考虑调用方设置的只读标志。
    i32::from(unsafe { av_buffer_get_ref_count(buf) == 1 && !(*(*buf).buffer).readonly })
}

#[repr(C)]
struct Packet {
    buf: *mut BufferRef,
    pts: i64,
    dts: i64,
    data: *mut u8,
    size: i32,
    stream_index: i32,
    flags: i32,
    side_data: *mut c_void,
    side_data_elems: i32,
    duration: i64,
    pos: i64,
    opaque: *mut c_void,
    opaque_ref: *mut BufferRef,
    time_base: Ratio,
}

impl Packet {
    fn blank() -> Self {
        // SAFETY: 该 C 布局只含整数、裸指针及整数对，零均为有效值。
        let mut p: Self = unsafe { std::mem::zeroed() };
        p.pts = NOPTS;
        p.dts = NOPTS;
        p.pos = -1;
        p.time_base = ZERO;
        p
    }
}

#[unsafe(no_mangle)]
extern "C" fn av_packet_alloc() -> *mut Packet {
    let p = av_mallocz(size_of::<Packet>()).cast::<Packet>();
    if !p.is_null() {
        // SAFETY: p 是本函数新创建且长度足够的独占分配。
        unsafe { p.write(Packet::blank()) };
    }
    p
}

#[unsafe(no_mangle)]
unsafe extern "C" fn av_new_packet(p: *mut Packet, size: i32) -> i32 {
    if p.is_null() || !(0..i32::MAX - PADDING as i32).contains(&size) {
        return EINVAL;
    }
    let buf = av_buffer_allocz(size as usize + PADDING);
    if buf.is_null() {
        return ENOMEM;
    }
    // SAFETY: 调用方传入不含待释放资源的可写包，buf 已分配并带解码器要求的零填充。
    unsafe {
        p.write(Packet {
            buf,
            data: (*buf).data,
            size,
            ..Packet::blank()
        });
    }
    0
}

#[unsafe(no_mangle)]
unsafe extern "C" fn av_packet_unref(p: *mut Packet) {
    // SAFETY: 仅操作本库生成的有效包。共享数据通过各自的独立引用释放。
    unsafe {
        if let Some(p) = p.as_mut() {
            decoder::packet::av_packet_free_side_data(p);
            // 释放回调可以观察顺序，9.1 先释放用户属性，再归还主数据。
            av_buffer_unref(&mut p.opaque_ref);
            av_buffer_unref(&mut p.buf);
            *p = Packet::blank();
        }
    }
}

#[unsafe(no_mangle)]
unsafe extern "C" fn av_packet_free(slot: *mut *mut Packet) {
    // SAFETY: slot 指向调用方独占的变量，非空包须由 av_packet_alloc 分配。
    unsafe {
        if !slot.is_null() {
            let p = slot.replace(null_mut());
            av_packet_unref(p);
            av_free(p.cast());
        }
    }
}

#[unsafe(no_mangle)]
unsafe extern "C" fn av_packet_move_ref(dst: *mut Packet, src: *mut Packet) {
    if !dst.is_null() && !src.is_null() && dst != src {
        // SAFETY: 两个包互不重叠，目标无待释放数据，源重置后不再持有引用。
        unsafe { dst.write(src.replace(Packet::blank())) };
    }
}

#[unsafe(no_mangle)]
unsafe extern "C" fn av_packet_ref(dst: *mut Packet, src: *const Packet) -> i32 {
    if dst.is_null() || src.is_null() || ptr::eq(dst, src) {
        return EINVAL;
    }
    // SAFETY: 调用方保证源有效，目标可写且无待释放数据。先单独复制引用，再发布新包。
    unsafe {
        dst.write(Packet::blank());
        let src = &*src;
        if src.size < 0 || (src.size != 0 && src.data.is_null()) {
            return EINVAL;
        }
        if src.size > 0
            && (src
                .buf
                .as_ref()
                .is_some_and(|b| !b.covers(src.data.addr(), src.size as usize))
                || (src.buf.is_null() && crate::gpu::is_surface(src.data)))
        {
            return EINVAL;
        }
        let mut next = Packet::blank();
        if src.buf.is_null() {
            let status = av_new_packet(&mut next, src.size);
            if status < 0 {
                return status;
            }
            if src.size > 0 {
                ptr::copy_nonoverlapping(src.data, next.data, src.size as usize);
            }
        } else {
            next.buf = av_buffer_ref(src.buf);
            if next.buf.is_null() {
                return ENOMEM;
            }
            next.data = src.data;
            next.size = src.size;
        }
        let status = decoder::packet::av_packet_copy_props(&mut next, src);
        if status < 0 {
            av_packet_unref(&mut next);
            return status;
        }
        dst.write(next);
    }
    0
}

#[unsafe(no_mangle)]
unsafe extern "C" fn av_packet_clone(src: *const Packet) -> *mut Packet {
    let mut dst = av_packet_alloc();
    // SAFETY: 目标是全新包，复制失败不会泄漏局部引用。
    unsafe {
        if !dst.is_null() && av_packet_ref(dst, src) < 0 {
            av_packet_free(&mut dst);
        }
    }
    dst
}

#[repr(C)]
#[derive(Clone, Copy)]
pub(crate) struct ChannelLayout {
    pub(crate) order: i32,
    pub(crate) nb_channels: i32,
    pub(crate) mask: u64,
    pub(crate) opaque: *mut c_void,
}

#[repr(C)]
struct Parameters {
    codec_type: i32,
    codec_id: i32,
    codec_tag: u32,
    extradata: *mut u8,
    extradata_size: i32,
    coded_side_data: *mut c_void,
    nb_coded_side_data: i32,
    format: i32,
    bit_rate: i64,
    bits_per_coded_sample: i32,
    bits_per_raw_sample: i32,
    profile: i32,
    level: i32,
    width: i32,
    height: i32,
    sample_aspect_ratio: Ratio,
    framerate: Ratio,
    field_order: i32,
    color_range: i32,
    color_primaries: i32,
    color_trc: i32,
    color_space: i32,
    chroma_location: i32,
    video_delay: i32,
    ch_layout: ChannelLayout,
    sample_rate: i32,
    block_align: i32,
    frame_size: i32,
    initial_padding: i32,
    trailing_padding: i32,
    seek_preroll: i32,
    alpha_mode: i32,
}

#[repr(C)]
struct AvStream {
    av_class: *const c_void,
    index: i32,
    id: i32,
    codecpar: *mut Parameters,
    priv_data: *mut c_void,
    time_base: Ratio,
    start_time: i64,
    duration: i64,
    nb_frames: i64,
    disposition: i32,
    discard: i32,
    sample_aspect_ratio: Ratio,
    metadata: *mut c_void,
    avg_frame_rate: Ratio,
    attached_pic: Packet,
    event_flags: i32,
    r_frame_rate: Ratio,
    pts_wrap_bits: i32,
    aux: Option<Box<extension::StreamState>>,
}

#[repr(C)]
struct InputFormat {
    name: *const c_char,
    long_name: *const c_char,
    flags: i32,
    extensions: *const c_char,
    codec_tag: *const c_void,
    priv_class: *const c_void,
    mime_type: *const c_char,
}

#[repr(C)]
struct Context {
    av_class: *const c_void,
    iformat: *const InputFormat,
    oformat: *const c_void,
    priv_data: *mut c_void,
    pb: *mut c_void,
    ctx_flags: i32,
    nb_streams: u32,
    streams: *mut *mut AvStream,
    nb_stream_groups: u32,
    stream_groups: *mut c_void,
    nb_chapters: u32,
    chapters: *mut c_void,
    url: *mut c_char,
    start_time: i64,
    duration: i64,
    bit_rate: i64,
    // 从 packet_size 到 recursion_limit 的未实现字段，完整预留上游公开布局。
    pre_flags: [u8; 8],
    flags: i32,
    pre_metadata: [u8; 32],
    nb_programs: u32,
    programs: *mut *mut extension::Program,
    codecs: [u8; 16],
    metadata: *mut crate::dict::Dict,
    reserved_a: [u8; 36],
    max_streams: i32,
    reserved_after_streams: [u8; 36],
    event_flags: i32,
    reserved_b: [u8; 44],
    probe_score: i32,
    reserved_c: [u8; 16],
    format_whitelist: access::Field,
    protocols: access::Protocols,
    reserved_d: [u8; 56],
    control: Option<unsafe extern "C" fn(*mut Context, i32, *mut c_void, usize) -> i32>,
    reserved_end: [u8; 52],
    seek_flags: i32,
    // 以下为私有状态，不能使用 sizeof(AVFormatContext) 在调用方分配。
    input: Option<Input>,
    output: Option<output::Output>,
    extra: extension::Extras,
}

#[cfg(target_pointer_width = "64")]
const _: () = {
    assert!(size_of::<BufferRef>() == 24 && size_of::<Packet>() == 104);
    assert!(size_of::<Parameters>() == 184 && std::mem::offset_of!(AvStream, aux) == 216);
    assert!(size_of::<InputFormat>() == 56);
    assert!(std::mem::offset_of!(Context, event_flags) == 276);
    assert!(std::mem::offset_of!(Context, probe_score) == 324);
    assert!(std::mem::offset_of!(Context, seek_flags) == 484);
    assert!(std::mem::offset_of!(Context, input) == 488);
};

struct Track {
    stream: AvStream,
    params: Parameters,
    extra: Vec<u8>,
    next_sample: u64,
    seek_skip: i32,
    mov_seek_shift: i64,
    sdtp: Vec<u8>,
    stsd: mov::StsdSwitch,
    mov_timing: MovTiming,
    last_stsd_index: usize,
    mkv_pts: Vec<i64>,
}

impl Track {
    fn matroska_avc(&mut self, pkt: &mut Packet) {
        // Matroska 的块时间是 PTS。按 SPS 的最大重排深度暂存时间戳，
        // 只为没有 DTS 的包推导解码时间。最初的预卷包同原版保持 AV_NOPTS_VALUE。
        if pkt.dts == NOPTS && pkt.pts != NOPTS {
            let delay = self.params.video_delay.clamp(0, 16) as usize;
            let pos = self.mkv_pts.partition_point(|&pts| pts <= pkt.pts);
            self.mkv_pts.insert(pos, pkt.pts);
            if self.mkv_pts.len() > delay {
                pkt.dts = self.mkv_pts.remove(0);
            }
        }
        // 解封装器把默认帧长向下取整。仅修正与 VUI 对应的默认值，
        // 保留块自身声明的其他时长，避免强制把可变帧率改成固定帧率。
        let rate = self.params.framerate;
        let tb = self.stream.time_base;
        if rate.num > 0 && rate.den > 0 && tb.num > 0 && tb.den > 0 {
            let num = i64::from(rate.den) * i64::from(tb.den);
            let den = i64::from(rate.num) * i64::from(tb.num);
            if pkt.duration == num / den {
                pkt.duration = (num + den / 2) / den;
            }
        }
    }
}

enum Source {
    Wave(Box<wave::Reader>),
    Other(Box<dyn Demuxer>),
    Ogg(Box<ogg::Reader<LimitedFile>>),
    Adts(Box<crate::probe::AdtsReader<LimitedFile>>),
}
impl Deref for Source {
    type Target = dyn Demuxer;
    fn deref(&self) -> &Self::Target {
        match self {
            Self::Other(d) => &**d,
            Self::Wave(d) => &**d,
            Self::Adts(d) => &**d,
            Self::Ogg(d) => &**d,
        }
    }
}
impl DerefMut for Source {
    fn deref_mut(&mut self) -> &mut Self::Target {
        match self {
            Self::Other(d) => &mut **d,
            Self::Wave(d) => &mut **d,
            Self::Adts(d) => &mut **d,
            Self::Ogg(d) => &mut **d,
        }
    }
}

struct Input {
    demux: Source,
    cursor: Option<crate::index::Cursor>,
    buffered: std::collections::VecDeque<rff_core::Packet>,
    budget: Arc<AtomicUsize>,
    tracks: Vec<Track>,
    pointers: Vec<*mut AvStream>,
    name: CString,
    long_name: CString,
    format: InputFormat,
    _owned_io: Option<Box<avio::Avio>>,
}

// 对应 libavcodec/codec_id.h。无法识别时返回 AV_CODEC_ID_NONE。
macro_rules! codecs {
    ($($variant:ident = $id:literal => $name:literal),* $(,)?) => {
        fn from_codec_id(id:i32)->Option<CodecId>{
            match id{
                $($id=>Some(CodecId::$variant),)*
                65536|65541|65544|65548|65557|65559=>Some(CodecId::Pcm),
                _=>None
            }
        }
        fn codec_id(stream: &Stream) -> i32 {
            match stream.codec_id {
                $(CodecId::$variant => $id,)*
                CodecId::Pcm => match (stream.sample_format, stream.codec_tag.as_ref()) {
                    (Some(SampleFormat::U8), Some(b"twos" | b"sowt")) => 65540,
                    (Some(SampleFormat::S16), Some(b"twos" | b"raw " | b"NONE")) => 65537,
                    (Some(SampleFormat::S24), Some(b"twos" | b"raw " | b"NONE")) => 65549,
                    (Some(SampleFormat::S32), Some(b"twos" | b"raw " | b"NONE")) => 65545,
                    // 这些标签还需要读取样本描述中的字节序位。原始包模式下不能猜成小端。
                    (_, Some(b"ipcm" | b"fpcm" | b"lpcm" | b"in24" | b"in32" | b"fl32" | b"fl64")) => 0,
                    (Some(SampleFormat::S16), _) => 65536,
                    (Some(SampleFormat::U8), _) => 65541,
                    (Some(SampleFormat::S24), _) => 65548,
                    (Some(SampleFormat::S32), _) => 65544,
                    (Some(SampleFormat::F32), _) => 65557,
                    (Some(SampleFormat::F64), _) => 65559,
                    _ => 0,
                },
                _ => 0,
            }
        }

        #[unsafe(no_mangle)]
        extern "C" fn avcodec_get_name(id: i32) -> *const c_char {
            match id {
                $($id => $name,)*
                65536 => c"pcm_s16le",
                65537 => c"pcm_s16be",
                65540 => c"pcm_s8",
                65541 => c"pcm_u8",
                65548 => c"pcm_s24le",
                65549 => c"pcm_s24be",
                65544 => c"pcm_s32le",
                65545 => c"pcm_s32be",
                65556 => c"pcm_f32be",
                65557 => c"pcm_f32le",
                65558 => c"pcm_f64be",
                65559 => c"pcm_f64le",
                0 => c"none",
                _ => decoder::catalog::name(id),
            }.as_ptr()
        }
    }
}

codecs! {
    Mpeg1Video = 1 => c"mpeg1video", Mpeg2Video = 2 => c"mpeg2video",
    Jpeg = 7 => c"mjpeg", RawVideo = 13 => c"rawvideo", H264 = 27 => c"h264",
    Png = 61 => c"png", Gif = 97 => c"gif", DnxHd = 99 => c"dnxhd",
    Vp8 = 139 => c"vp8", ProRes = 147 => c"prores", Vp9 = 166 => c"vp9",
    Webp = 170 => c"webp", Hevc = 172 => c"hevc", Exr = 177 => c"exr",
    Jxl = 255 => c"jpegxl", Apv = 270 => c"apv",
    PcmMulaw = 65542 => c"pcm_mulaw", PcmAlaw = 65543 => c"pcm_alaw",
    AdpcmImaQt = 69632 => c"adpcm_ima_qt", AdpcmImaWav = 69633 => c"adpcm_ima_wav",
    AdpcmMs = 69638 => c"adpcm_ms", Mp2 = 86016 => c"mp2", Mp3 = 86017 => c"mp3",
    Aac = 86018 => c"aac", Ac3 = 86019 => c"ac3", Dts = 86020 => c"dts",
    Vorbis = 86021 => c"vorbis", Flac = 86028 => c"flac", Alac = 86032 => c"alac",
    Eac3 = 86056 => c"eac3", Mp1 = 86058 => c"mp1", TrueHd = 86060 => c"truehd",
    Opus = 86076 => c"opus", Subrip = 94225 => c"subrip", WebVtt = 94226 => c"webvtt",
}

fn average_rate(frames: i64, duration: i64, tb: Ratio) -> Ratio {
    if frames <= 0 || duration <= 0 {
        return ZERO;
    }
    let num = i128::from(frames) * i128::from(tb.den);
    let den = i128::from(duration) * i128::from(tb.num);
    let (mut a, mut b) = (num, den);
    while b != 0 {
        (a, b) = (b, a % b);
    }
    match (i32::try_from(num / a), i32::try_from(den / a)) {
        (Ok(num), Ok(den)) => Ratio { num, den },
        _ => ZERO,
    }
}

fn track(mut s: Stream) -> Result<Track, i32> {
    if s.time_base.num <= 0 || s.time_base.den <= 0 {
        return Err(INVALID);
    }
    // SAFETY: 公开字段只有整数与裸指针，零填充与上游 av_mallocz 一致。
    let (mut p, mut st): (Parameters, AvStream) = unsafe { std::mem::zeroed() };
    p.codec_type = match s.media_type {
        MediaType::Video => 0,
        MediaType::Audio => 1,
        MediaType::Data => 2,
        MediaType::Subtitle => 3,
        MediaType::Attachment => 4,
    };
    p.codec_id = codec_id(&s);
    p.codec_tag = s.codec_tag.map_or(0, u32::from_le_bytes);
    p.extradata_size = s.extradata.len().try_into().map_err(|_| ENOMEM)?;
    if !s.extradata.is_empty() {
        s.extradata.try_reserve_exact(PADDING).map_err(|_| ENOMEM)?;
        s.extradata.resize(s.extradata.len() + PADDING, 0);
    }
    p.width = s.width.try_into().map_err(|_| INVALID)?;
    p.height = s.height.try_into().map_err(|_| INVALID)?;
    p.profile = -99;
    p.level = -99;
    p.color_primaries = 2;
    p.color_trc = 2;
    p.color_space = 2;
    p.sample_rate = s.sample_rate.try_into().map_err(|_| INVALID)?;
    p.ch_layout.nb_channels = s.channels.into();
    if matches!(s.channels, 1 | 2) {
        p.ch_layout.order = 1;
        p.ch_layout.mask = if s.channels == 1 { 4 } else { 3 };
    }
    p.format = match s.pixel_format {
        Some(PixelFormat::Yuv420p) => 0,
        Some(PixelFormat::Rgb24) => 2,
        Some(PixelFormat::Yuv422p) => 4,
        Some(PixelFormat::Yuv444p) => 5,
        Some(PixelFormat::Rgba) => 26,
        Some(PixelFormat::Yuv420p10) => 62,
        Some(PixelFormat::Yuv422p10) => 64,
        Some(PixelFormat::Yuv444p10) => 68,
        Some(PixelFormat::Yuv420p12) => 123,
        Some(PixelFormat::Yuv422p12) => 127,
        Some(PixelFormat::Yuv444p12) => 131,
        _ => match s.sample_format {
            Some(SampleFormat::U8) => 0,
            Some(SampleFormat::S16) => 1,
            Some(SampleFormat::S24 | SampleFormat::S32) => 2,
            Some(SampleFormat::F32) => 3,
            Some(SampleFormat::F64) => 4,
            Some(SampleFormat::F32Planar) => 8,
            _ => -1,
        },
    };
    if matches!(s.codec_id, CodecId::PcmAlaw | CodecId::PcmMulaw) {
        p.bits_per_coded_sample = 8;
        p.block_align = p.ch_layout.nb_channels;
        p.bit_rate = i64::from(p.block_align) * 8 * i64::from(p.sample_rate);
    } else if s.codec_id == CodecId::Pcm
        && let Some(f) = s.sample_format
    {
        p.bits_per_coded_sample = 8 * f.bytes_per_sample() as i32;
        p.block_align = p.ch_layout.nb_channels * f.bytes_per_sample() as i32;
        p.bit_rate = i64::from(p.block_align) * 8 * i64::from(p.sample_rate);
    }
    p.sample_aspect_ratio = match s.pixel_aspect {
        Some((a, b)) if a <= i32::MAX as u32 && (1..=i32::MAX as u32).contains(&b) => Ratio {
            num: a as i32,
            den: b as i32,
        },
        _ => ZERO,
    };
    st.av_class = extension::av_stream_get_class();
    st.index = s.index.try_into().map_err(|_| INVALID)?;
    st.id = st.index;
    st.time_base = Ratio {
        num: s.time_base.num,
        den: s.time_base.den,
    };
    st.nb_frames = s.nb_frames.and_then(|n| n.try_into().ok()).unwrap_or(0);
    st.duration = s.duration.unwrap_or(NOPTS);
    st.start_time = NOPTS;
    st.sample_aspect_ratio = p.sample_aspect_ratio;
    st.avg_frame_rate = if p.codec_type == 0 {
        average_rate(st.nb_frames, st.duration, st.time_base)
    } else {
        ZERO
    };
    st.r_frame_rate = st.avg_frame_rate;
    p.framerate = st.avg_frame_rate;
    st.attached_pic = Packet::blank();
    st.pts_wrap_bits = 64;
    let d = s.disposition;
    st.disposition = i32::from(d.default == Some(true))
        | (i32::from(d.forced) << 6)
        | (i32::from(d.hearing_impaired) << 7)
        | (i32::from(d.visual_impaired) << 8)
        | (i32::from(d.commentary) << 3)
        | (i32::from(d.original) << 2);
    let extra = &s.extradata[..p.extradata_size as usize];
    decoder::stream_info(&mut p, extra);
    if p.codec_type == 1 {
        st.avg_frame_rate = Ratio { num: 0, den: 0 };
        st.r_frame_rate = st.avg_frame_rate;
    }
    Ok(Track {
        next_sample: 0,
        seek_skip: 0,
        mov_seek_shift: 0,
        sdtp: Vec::new(),
        stsd: mov::StsdSwitch::default(),
        mov_timing: MovTiming::default(),
        last_stsd_index: usize::MAX,
        mkv_pts: Vec::new(),
        stream: st,
        params: p,
        extra: s.extradata,
    })
}

// 限制一次解析头部或读取单包累计可读的字节数，避免伪造的块长度导致整文件缓存。
// seek 跳过的负载不扣预算，长视频仍可按需读取。第三方解复用器的索引另占内存。
struct LimitedFile {
    file: rff_format::SeekInput,
    remaining: Arc<AtomicUsize>,
}

impl Read for LimitedFile {
    fn read(&mut self, dst: &mut [u8]) -> io::Result<usize> {
        let n = dst.len().min(self.remaining.load(Ordering::Relaxed));
        if n == 0 && !dst.is_empty() {
            return Err(io::ErrorKind::OutOfMemory.into());
        }
        let n = self.file.read(&mut dst[..n])?;
        self.remaining.fetch_sub(n, Ordering::Relaxed);
        Ok(n)
    }
}

impl Seek for LimitedFile {
    fn seek(&mut self, pos: SeekFrom) -> io::Result<u64> {
        self.file.seek(pos)
    }
}

fn io_error(err: io::Error) -> i32 {
    if err.kind() == io::ErrorKind::OutOfMemory {
        ENOMEM
    } else {
        -err.raw_os_error().unwrap_or(5)
    }
}

fn media_error(err: Error) -> i32 {
    match err {
        Error::Eof => EOF,
        Error::Io(e) => io_error(e),
        Error::Unsupported(_) | Error::Unimplemented(_) => ENOSYS,
        _ => INVALID,
    }
}

// WAV 读取器未提供样本总数。只在 RIFF 头中能确认线性 PCM 块大小时计算。
fn wave_samples(head: &[u8], file_len: u64) -> Option<i64> {
    if head.get(..4)? != b"RIFF" || head.get(8..12)? != b"WAVE" {
        return None;
    }
    let mut at = 12;
    let mut align = 0;
    while at + 8 <= head.len() {
        let tag = &head[at..at + 4];
        let size = u32::from_le_bytes(head[at + 4..at + 8].try_into().ok()?) as usize;
        at += 8;
        if tag == b"fmt " && size >= 16 {
            align = u16::from_le_bytes(head.get(at + 12..at + 14)?.try_into().ok()?) as u64;
        }
        if tag == b"data" && align > 0 {
            return Some((file_len.saturating_sub(at as u64).min(size as u64) / align) as i64);
        }
        at = at.checked_add(size)?.checked_add(size % 2)?;
    }
    None
}

fn rescale(value: i64, multiplier: i128, divisor: i128) -> Option<i64> {
    if divisor <= 0 || value < 0 {
        return None;
    }
    let ticks = i128::from(value)
        .checked_mul(multiplier)?
        .checked_add(divisor / 2)?
        / divisor;
    ticks.try_into().ok()
}

// 即使 moov 很小，等长样本、分片的默认时长以及重复的 edit 也可能展开成巨大的索引。
// 先只读固定宽度的计数，不按文件声明的长度申请空间，也不扫描 mdat 的媒体内容。
#[derive(Default)]
struct IndexCount {
    samples: u64,
    chunks: u64,
    edits: u64,
    pcm: bool,
    uniform: bool,
    description: mov::Description,
}

struct Mp4Budget {
    remaining: u64,
    boxes: u64,
    max_streams: usize,
    max_alloc: u64,
    tracks: Vec<mov::Description>,
}

impl Mp4Budget {
    fn charge(&mut self, bytes: u64) -> io::Result<()> {
        self.remaining = self
            .remaining
            .checked_sub(bytes)
            .ok_or(io::ErrorKind::OutOfMemory)?;
        Ok(())
    }

    fn scan(
        &mut self,
        r: &mut (impl Read + Seek),
        mut pos: u64,
        end: u64,
        depth: u8,
        count: &mut IndexCount,
    ) -> io::Result<()> {
        if depth > 8 {
            return Err(io::ErrorKind::InvalidData.into());
        }
        while end.saturating_sub(pos) >= 8 {
            self.boxes = self
                .boxes
                .checked_sub(1)
                .ok_or(io::ErrorKind::OutOfMemory)?;
            r.seek(SeekFrom::Start(pos))?;
            let mut header = [0; 8];
            r.read_exact(&mut header)?;
            let mut data = pos + 8;
            let size = match u32::from_be_bytes([header[0], header[1], header[2], header[3]]) {
                0 => end - pos,
                1 if end - pos >= 16 => {
                    let mut large = [0; 8];
                    r.read_exact(&mut large)?;
                    data += 8;
                    u64::from_be_bytes(large)
                }
                n => u64::from(n),
            };
            if size < data - pos || size > end - pos {
                return Err(io::ErrorKind::InvalidData.into());
            }
            pos += size;
            let tag = &header[4..];
            if depth == 0 && matches!(tag, b"ftyp" | b"moov" | b"moof") {
                // 原始盒子和解析时的临时副本。
                if size > self.max_alloc {
                    return Err(io::ErrorKind::OutOfMemory.into());
                }
                self.charge(size.saturating_mul(2))?;
            }
            match tag {
                b"trak" => {
                    // 在展开索引和分配轨道对象之前拒绝超限的输入。
                    if depth == 1 && self.tracks.len() >= self.max_streams {
                        return Err(io::ErrorKind::OutOfMemory.into());
                    }
                    let mut track = IndexCount::default();
                    self.scan(r, data, pos, depth + 1, &mut track)?;
                    if depth == 1 {
                        self.tracks
                            .try_reserve(1)
                            .map_err(|_| io::ErrorKind::OutOfMemory)?;
                        self.tracks.push(track.description);
                    }
                    // 等长 PCM 按块生成一个包，其余流按样本生成。每项为原始表、编辑表、
                    // 排序、时间戳和分配器扩容预留 256 字节，属于估计值。
                    let n = if track.pcm && track.uniform {
                        track.chunks
                    } else {
                        track.samples
                    };
                    self.charge(n.saturating_mul(track.edits.max(1)).saturating_mul(256))?;
                }
                b"moov" | b"mdia" | b"minf" | b"stbl" | b"edts" | b"moof" | b"traf" => {
                    self.scan(r, data, pos, depth + 1, count)?
                }
                b"mdhd" | b"hdlr" if depth == 3 => {
                    let mut fields = [0; 1024];
                    let n = (pos - data).min(fields.len() as u64) as usize;
                    r.read_exact(&mut fields[..n])?;
                    count.description.media(tag, &fields[..n]);
                }
                b"tkhd" => {
                    let mut fields = [0; 24];
                    let n = (pos - data).min(24) as usize;
                    r.read_exact(&mut fields[..n])?;
                    count.description.header(&fields[..n]);
                }
                b"stsd" | b"stsz" | b"stco" | b"co64" | b"elst" | b"trun" => {
                    let mut fields = [0; 92];
                    let n = (pos - data).min(if tag == b"stsd" { 92 } else { 16 }) as usize;
                    r.read_exact(&mut fields[..n])?;
                    let value = |i| {
                        u64::from(u32::from_be_bytes([
                            fields[i],
                            fields[i + 1],
                            fields[i + 2],
                            fields[i + 3],
                        ]))
                    };
                    match tag {
                        b"stsd" => {
                            count.description.sample(&fields[..n]);
                            count.pcm = matches!(
                                &fields[12..16],
                                b"sowt"
                                    | b"twos"
                                    | b"lpcm"
                                    | b"in24"
                                    | b"in32"
                                    | b"fl32"
                                    | b"fl64"
                                    | b"raw "
                                    | b"NONE"
                                    | b"ipcm"
                                    | b"fpcm"
                            );
                            let entry_count = value(4);
                            let body_len = pos - data;
                            if entry_count > 1 && body_len <= (16 << 20) {
                                if body_len > self.max_alloc {
                                    return Err(io::ErrorKind::OutOfMemory.into());
                                }
                                self.charge(body_len)?;
                                let len = usize::try_from(body_len)
                                    .map_err(|_| io::ErrorKind::OutOfMemory)?;
                                r.seek(SeekFrom::Start(data))?;
                                let mut full = Vec::new();
                                full.try_reserve_exact(len)
                                    .map_err(|_| io::ErrorKind::OutOfMemory)?;
                                full.resize(len, 0);
                                r.read_exact(&mut full)?;
                                count.description.parse_stsd_entries(&full);
                            }
                        }
                        b"stsz" => {
                            count.samples = count.samples.saturating_add(value(8));
                            count.uniform = value(4) != 0;
                        }
                        b"elst" => count.edits = count.edits.max(value(4)),
                        b"trun" => self.charge(value(4) * 256)?,
                        _ => {
                            self.charge(value(4) * 16)?;
                            count.chunks = count.chunks.saturating_add(value(4));
                        }
                    }
                }
                b"stsc" if depth == 5 => {
                    let body_len = pos - data;
                    if body_len >= 8 {
                        let mut hdr = [0u8; 8];
                        r.read_exact(&mut hdr)?;
                        let entries = u32::from_be_bytes([hdr[4], hdr[5], hdr[6], hdr[7]]) as u64;
                        let max_entries = (body_len - 8) / 12;
                        let count_entries = entries.min(max_entries);
                        // 仅按固定栈块流式扫描，合并相邻相同 sample_description_index，正常单 stsd 零额外分配。
                        let mut cur_sample = 0u64;
                        let mut prev: Option<(u32, u32)> = None;
                        let mut runs: Vec<(u64, u32)> = Vec::new();
                        let mut buf = [0u8; 12 * 340];
                        let mut left = count_entries;
                        while left > 0 {
                            let batch = left.min(340) as usize;
                            let slice = &mut buf[..batch * 12];
                            r.read_exact(slice)?;
                            for chunk in slice.as_chunks::<12>().0 {
                                let fc =
                                    u32::from_be_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]);
                                let spc =
                                    u32::from_be_bytes([chunk[4], chunk[5], chunk[6], chunk[7]]);
                                let sdi =
                                    u32::from_be_bytes([chunk[8], chunk[9], chunk[10], chunk[11]]);
                                if let Some((pfc, pspc)) = prev {
                                    let delta = u64::from(fc.saturating_sub(pfc));
                                    cur_sample = cur_sample
                                        .saturating_add(delta.saturating_mul(u64::from(pspc)));
                                }
                                let idx = sdi.saturating_sub(1);
                                if runs.last().is_none_or(|&(_, last_idx)| last_idx != idx) {
                                    if runs.len() >= 65536 {
                                        return Err(io::ErrorKind::OutOfMemory.into());
                                    }
                                    self.charge(16)?;
                                    runs.try_reserve(1)
                                        .map_err(|_| io::ErrorKind::OutOfMemory)?;
                                    runs.push((cur_sample, idx));
                                }
                                prev = Some((fc, spc));
                            }
                            left -= batch as u64;
                        }
                        if runs.len() == 1 && runs[0] == (0, 0) {
                            runs.clear();
                        }
                        count.description.stsd.runs = runs;
                    }
                }
                b"sdtp" if depth == 5 => {
                    let entries = (pos - data).saturating_sub(4);
                    if entries > self.max_alloc {
                        return Err(io::ErrorKind::OutOfMemory.into());
                    }
                    self.charge(entries)?;
                    let count_bytes =
                        usize::try_from(entries).map_err(|_| io::ErrorKind::OutOfMemory)?;
                    if count_bytes > 0 {
                        r.seek(SeekFrom::Start(data + 4))?;
                        let mut table = Vec::new();
                        table
                            .try_reserve_exact(count_bytes)
                            .map_err(|_| io::ErrorKind::OutOfMemory)?;
                        table.resize(count_bytes, 0);
                        r.read_exact(&mut table)?;
                        count.description.sdtp = table;
                    } else {
                        count.description.sdtp.clear();
                    }
                }
                _ => {}
            }
        }
        Ok(())
    }
}

/// 预留一半预算给解码、滤镜和编码。此估算不能替代进程级内存上限。
pub(crate) fn check_mp4_budget(file: &mut File, access: &crate::access::Input) -> io::Result<()> {
    check_mp4_header_budget(file, file.metadata()?.len(), access)
}

/// 在执行 MP4 内存预算检查的同时返回每轨多 `stsd` 切换表，避免重复扫描头部盒子。
pub(crate) fn mp4_stsd_tracks(
    file: &mut (impl Read + Seek),
    len: u64,
    access: &crate::access::Input,
) -> io::Result<Vec<mov::StsdSwitch>> {
    let tracks = check_index(
        file,
        len,
        access.stream_cap(),
        access.alloc.unwrap_or(usize::MAX) as u64,
    )?;
    Ok(tracks.into_iter().map(|d| d.stsd).collect())
}

// 仅探测完整 moov 时，调用者可以指定最后一个完整盒子的边界。
pub(crate) fn check_mp4_header_budget(
    file: &mut (impl Read + Seek),
    len: u64,
    access: &crate::access::Input,
) -> io::Result<()> {
    check_index(
        file,
        len,
        access.stream_cap(),
        access.alloc.unwrap_or(usize::MAX) as u64,
    )
    .map(|_| ())
}
fn check_index(
    file: &mut (impl Read + Seek),
    len: u64,
    max_streams: usize,
    max_alloc: u64,
) -> io::Result<Vec<mov::Description>> {
    let remaining = (crate::limits::memory_bytes() / 2) as u64;
    let mut budget = Mp4Budget {
        remaining,
        max_streams,
        max_alloc,
        tracks: Vec::new(),
        boxes: (remaining / 512).min(1_000_000),
    };
    let result = budget.scan(file, 0, len, 0, &mut IndexCount::default());
    file.rewind()?;
    result.map(|_| budget.tracks)
}

impl Context {
    fn open(&mut self, url: &CStr, forced: Option<&str>) -> Result<(), i32> {
        if self.input.is_some() || self.output.is_some() || self.nb_streams != 0 {
            return Err(ENOSYS);
        }
        #[cfg(unix)]
        let path = {
            use std::os::unix::ffi::OsStrExt;
            Path::new(std::ffi::OsStr::from_bytes(url.to_bytes()))
        };
        #[cfg(not(unix))]
        let path = Path::new(url.to_str().map_err(|_| EINVAL)?);
        let mut owned = None;
        let playlist = self.pb.is_null() && crate::access::is_playlist(path);
        if self.pb.is_null() {
            if !access::known(path) {
                return Err(access::NO_PROTOCOL);
            }
            self.protocols.check(path)?;
            crate::access::check_source(path).map_err(|_| ENOSYS)?;
            // 本项目在打开播放列表时就会拼接 TS 分片，须先核对白名单。
            if playlist {
                self.format_whitelist.check_format("hls")?;
            }
            let f = crate::source::open(path).map_err(|e| match e.downcast::<io::Error>() {
                Ok(io) => io_error(*io),
                Err(_) => ENOSYS,
            })?;
            let mut pb = avio::Avio::file(f);
            pb.protocols.inherit(&self.protocols)?;
            self.pb = ptr::from_mut(pb.as_mut()).cast();
            owned = Some(pb);
        } else {
            self.flags |= 0x0080;
            // SAFETY: 自定义 IO 已由上层打开，按原版只继承尚未指定的列表。
            let inherited = unsafe { &(*self.pb.cast::<avio::Avio>()).protocols };
            self.protocols.inherit(inherited)?;
        }
        // SAFETY: 本地文件由 Input 保持存活，自定义 AVIOContext 由调用者管理。
        let (mut file, len) = unsafe { avio::Access::new(self.pb)? }.input()?;
        let mut header = [0; 8192];
        let n = (len.min(header.len() as u64)) as usize;
        file.read_exact(&mut header[..n]).map_err(io_error)?;
        file.rewind().map_err(io_error)?;
        let reg = crate::media::formats();
        let adts = audio_seek::adts_offset(&header[..n]);
        let magic = adts
            .map(|_| &audio_seek::AAC)
            .or_else(|| header[..n].starts_with(b".snd").then_some(&wave::AU))
            .or_else(|| reg.probe(&header[..n]));
        let fmt = match forced {
            Some("aac") => Some(&audio_seek::AAC),
            Some("au") => Some(&wave::AU),
            Some(name) => reg.by_name(name),
            None => magic.or_else(|| reg.by_extension(path.extension()?.to_str()?)),
        }
        .ok_or(INVALID)?;
        // HLS 的内部解复用器也要遵守列表，不能让分片绕过外层限制。
        self.format_whitelist.check_format(fmt.name)?;
        self.probe_score = if forced.is_some() {
            0
        } else if magic.is_none() {
            1
        } else {
            match fmt.name {
                "mp3" => 51,
                "mpegts" => 50,
                _ => 100,
            }
        };
        // 保留本库原有的轨道数硬上限，调用方只能进一步收紧。
        let max_streams = self
            .max_streams
            .clamp(0, crate::access::DEFAULT_MAX_STREAMS) as usize;
        let mut mov_tracks = if matches!(fmt.name, "mp4" | "mov") {
            check_index(
                &mut file,
                len,
                max_streams,
                crate::avutil::max_alloc() as u64,
            )
            .map_err(io_error)?
        } else {
            Vec::new()
        };
        let limit = crate::limits::memory_bytes() / 8;
        let budget = Arc::new(AtomicUsize::new(limit));
        let mut source = LimitedFile {
            file,
            remaining: budget.clone(),
        };
        let mut adts_sbr = false;
        let mut delay =
            if !mov_tracks.is_empty() && mov_tracks.len() == 1 && mov_tracks[0].tag == *b"mp4a" {
                let delay = crate::probe::itunes_delay(&mut source, len);
                source.rewind().map_err(io_error)?;
                delay
            } else {
                None
            };
        let mut demux = if fmt.name == "wav"
            && let Some(layout) = wave::Header::parse(&header[..n], len)
        {
            Source::Wave(Box::new(wave::Reader::new(source, layout)?))
        } else if fmt.name == "au" {
            Source::Wave(Box::new(wave::Reader::new(
                source,
                wave::Header::au(&header[..n], len).ok_or(INVALID)?,
            )?))
        } else if fmt.name == "aac" {
            let (reader, sbr) =
                crate::probe::AdtsReader::open(source, adts.ok_or(INVALID)?).map_err(io_error)?;
            adts_sbr = sbr;
            Source::Adts(Box::new(reader))
        } else if fmt.name == "ogg"
            && let Some(layout) = ogg::Layout::scan(&mut source, len, &header[..n])?
        {
            Source::Ogg(Box::new(ogg::Reader::new(source, layout)))
        } else {
            let ordinary = reg
                .open_demuxer_seekable(fmt.name, Box::new(source))
                .map_err(media_error)?;
            Source::Other(crate::media::inputs::framed(fmt.name, ordinary))
        };
        let streams = demux.read_header().map_err(media_error)?;
        if streams.is_empty() {
            return Err(INVALID);
        }
        if streams.len() > max_streams {
            return Err(ENOMEM);
        }
        // 与 av_read_frame 一样保留 MP4 的长度前缀和独立的 avcC/hvcC。
        // 仅含音频时允许解复用器使用样本描述里的字节序信息转成小端 PCM。
        let normalize_pcm = matches!(fmt.name, "mp4" | "mov")
            && streams.iter().all(|s| s.media_type == MediaType::Audio)
            && streams
                .iter()
                .any(|s| s.codec_id == CodecId::Pcm && codec_id(s) == 0);
        demux.set_raw_samples(!normalize_pcm);
        let mut tracks = Vec::new();
        let mut pointers = Vec::new();
        tracks
            .try_reserve_exact(streams.len())
            .map_err(|_| ENOMEM)?;
        pointers
            .try_reserve_exact(streams.len())
            .map_err(|_| ENOMEM)?;
        let mut duration = NOPTS;
        for (i, mut s) in streams.into_iter().enumerate() {
            if s.index != i {
                return Err(INVALID);
            }
            if s.extradata.len() > limit {
                return Err(ENOMEM);
            }
            if normalize_pcm && s.codec_id == CodecId::Pcm {
                s.codec_tag = None;
            }
            if fmt.name == "wav" && s.codec_id == CodecId::Pcm && s.duration.is_none() {
                s.duration = wave_samples(&header[..n], len);
            }
            // MP4 的 mdhd 是媒体时长，elst 才是剪辑后播放时间（含 AAC 起始延迟修正）。
            if let Some(index) = demux.sample_index()
                && let Some(scale) = index.movie_timescale()
                && let Some(sum) = index
                    .edit_list(i)
                    .iter()
                    .try_fold(0i64, |a, e| a.checked_add(e.segment_duration))
                && sum > 0
                && let Some(d) = rescale(
                    sum,
                    s.time_base.den.into(),
                    i128::from(scale) * i128::from(s.time_base.num),
                )
            {
                s.duration = Some(d);
            }
            let mut t = track(s)?;
            if fmt.name == "au" {
                t.params.codec_id = match t.params.codec_tag {
                    2 => 65540,
                    3 => 65537,
                    4 => 65549,
                    5 => 65545,
                    6 => 65556,
                    7 => 65558,
                    _ => t.params.codec_id,
                };
            }
            if let Source::Ogg(reader) = &demux {
                reader.configure(&mut t)?;
            }
            if let Some(index) = demux.sample_index() {
                t.mov_info(index, mov_tracks.get_mut(i));
                if matches!(fmt.name, "mov" | "mp4") && t.params.codec_type == 0 {
                    t.mov_timing = MovTiming::read(index, i, t.stream.time_base);
                }
            }
            if t.params.codec_id == 86018 {
                let p = &mut t.params;
                let sbr = adts_sbr || matches!(p.profile, 4 | 28);
                p.seek_preroll = p.seek_preroll.max(if sbr { 4096 } else { 1024 });
                if fmt.name == "aac" {
                    p.format = 8;
                    p.frame_size = if sbr { 2048 } else { 1024 };
                } else if p.initial_padding == 0
                    && let Some(n) = delay.take()
                {
                    p.initial_padding = n as i32;
                    t.stream.start_time = rescale(
                        i64::from(n),
                        i128::from(t.stream.time_base.den),
                        i128::from(t.stream.time_base.num) * i128::from(p.sample_rate),
                    )
                    .unwrap_or(0);
                }
            }
            let tb = t.stream.time_base;
            if let Some(us) = rescale(
                t.stream.duration,
                1_000_000 * i128::from(tb.num),
                tb.den.into(),
            ) {
                duration = duration.max(us);
            }
            tracks.push(t);
        }
        // 从此不再向 tracks 追加元素，直到关闭上下文，所有 C 指针的地址保持不变。
        let mut index_budget = (crate::limits::memory_bytes() / 64).min(16 << 20);
        for t in &mut tracks {
            if let Some(idx) = demux.sample_index() {
                let has_edit_padding = t.params.initial_padding > 0
                    && !idx.edit_list(t.stream.index as usize).is_empty();
                extension::load_index(&mut t.stream, idx, &mut index_budget, has_edit_padding)
            }
            if !t.extra.is_empty() {
                t.params.extradata = t.extra.as_mut_ptr();
            }
            t.stream.codecpar = &mut t.params;
            pointers.push(ptr::from_mut(&mut t.stream));
        }
        let name = if playlist {
            "hls"
        } else {
            crate::access::aliases(fmt.name)
        };
        // SAFETY: C 格式描述只含整数和裸指针，未实现的只读字段保持为空。
        let format = unsafe { std::mem::zeroed() };
        let input = self.input.insert(Input {
            demux,
            cursor: None,
            buffered: std::collections::VecDeque::new(),
            budget,
            tracks,
            pointers,
            name: CString::new(name).map_err(|_| INVALID)?,
            long_name: CString::new(fmt.long_name).map_err(|_| INVALID)?,
            format,
            _owned_io: owned,
        });
        input.format.name = input.name.as_ptr();
        input.format.codec_tag = extension::codec_tags(fmt.name);
        input.format.long_name = input.long_name.as_ptr();
        self.iformat = &input.format;
        mov::metadata(&mut self.metadata, input, &header[..n], &mov_tracks)?;
        if !self.metadata.is_null() {
            self.event_flags |= 1;
        }
        // SAFETY: 公开 URL 的所有权属于上下文，允许调用方通过 av_freep 和 av_strdup 替换。
        unsafe {
            let owned = crate::avutil::av_strdup(url.as_ptr());
            if owned.is_null() {
                return Err(ENOMEM);
            }
            av_free(self.url.cast());
            self.url = owned;
        }
        self.nb_streams = input.pointers.len() as u32;
        self.streams = input.pointers.as_mut_ptr();
        self.duration = duration;
        self.start_time = input
            .tracks
            .iter()
            .filter_map(|t| {
                let tb = t.stream.time_base;
                rescale(
                    t.stream.start_time,
                    1_000_000 * i128::from(tb.num),
                    tb.den.into(),
                )
            })
            .min()
            .unwrap_or(NOPTS);
        self.bit_rate = if duration > 0 {
            i64::try_from(i128::from(len) * 8_000_000 / i128::from(duration)).unwrap_or(0)
        } else {
            0
        };
        Ok(())
    }
}

#[unsafe(no_mangle)]
extern "C" fn avformat_alloc_context() -> *mut Context {
    if !cfg!(target_pointer_width = "64") {
        return null_mut();
    }
    let p = av_mallocz(size_of::<Context>()).cast::<Context>();
    if !p.is_null() {
        // SAFETY: 新块的公开前缀只含整数与裸指针，私有 Option 必须另行初始化。
        unsafe {
            ptr::addr_of_mut!((*p).input).write(None);
            ptr::addr_of_mut!((*p).output).write(None);
            ptr::addr_of_mut!((*p).extra).write(extension::Extras::default());
            (*p).av_class = extension::avformat_get_class();
            (*p).max_streams = crate::access::DEFAULT_MAX_STREAMS;
            (*p).duration = NOPTS;
            (*p).start_time = NOPTS;
        }
    }
    p
}

#[unsafe(no_mangle)]
unsafe extern "C" fn avformat_free_context(p: *mut Context) {
    if !p.is_null() {
        // SAFETY: p 来自本模块，先析构文件、轨道和字符串，再释放整个分配。
        unsafe {
            extension::release(&mut *p);
            av_free((*p).url.cast());
            crate::dict::av_dict_free(&mut (*p).metadata);
            ptr::drop_in_place(p);
            av_free(p.cast());
        }
    }
}

#[unsafe(no_mangle)]
unsafe extern "C" fn avformat_close_input(slot: *mut *mut Context) {
    if !slot.is_null() {
        // SAFETY: 调用方独占指针变量，置空后不能再通过它访问已释放对象。
        unsafe { avformat_free_context(slot.replace(null_mut())) };
    }
}

#[unsafe(no_mangle)]
unsafe extern "C" fn avformat_open_input(
    slot: *mut *mut Context,
    url: *const c_char,
    fmt: *const InputFormat,
    options: *mut *mut c_void,
) -> i32 {
    // SAFETY: slot 非空时指向有效的空指针或本库预分配的上下文。
    let Some(slot) = (unsafe { slot.as_mut() }) else {
        return EINVAL;
    };
    if slot.is_null() {
        *slot = avformat_alloc_context();
    }
    // SAFETY: 分配成功时该上下文由调用方独占，非空 url 必须为有效 C 字符串。
    let Some(ctx) = (unsafe { slot.as_mut() }) else {
        return ENOMEM;
    };
    let result = catch_unwind(AssertUnwindSafe(|| {
        if url.is_null() && ctx.pb.is_null() {
            return Err(EINVAL);
        }
        let forced = if fmt.is_null() {
            None
        } else {
            Some(output::input_name(fmt).ok_or(ENOSYS)?)
        };
        // SAFETY: options 若非空则为调用方独占的字典变量，失败保留原字典。
        let remaining = unsafe {
            ctx.protocols.apply(
                Some((
                    &mut ctx.format_whitelist,
                    &mut ctx.max_streams,
                    &mut ctx.seek_flags,
                )),
                options,
            )?
        };
        // SAFETY: 上层允许自定义 AVIO 上下文省略 URL，其余 URL 为有效 C 字符串。
        ctx.open(
            if url.is_null() {
                c""
            } else {
                // SAFETY: 非空 URL 由调用方保证是以零结尾的字符串。
                unsafe { CStr::from_ptr(url) }
            },
            forced,
        )?;
        // SAFETY: 打开成功后将未消费的键交还给调用方。
        unsafe { remaining.commit(options) };
        Ok(())
    }))
    .unwrap_or(Err(INVALID));
    if let Err(code) = result {
        // SAFETY: 遵循上游语义，即使是预分配上下文，打开失败也释放并置空。
        unsafe { avformat_close_input(slot) };
        return code;
    }
    0
}

#[unsafe(no_mangle)]
unsafe extern "C" fn avformat_find_stream_info(p: *mut Context, _options: *mut *mut c_void) -> i32 {
    // SAFETY: 调用期间上层独占输入上下文，探测拿到的原始包归输入队列所有。
    let Some(c) = (unsafe { p.as_mut() }) else {
        return EINVAL;
    };
    let Some(input) = c.input.as_mut() else {
        return EINVAL;
    };
    if c.flags & 0x40 != 0 || !input.buffered.is_empty() {
        return 0;
    }
    match catch_unwind(AssertUnwindSafe(|| {
        input.probe_streams(c.flags & 0x20 == 0)
    })) {
        Ok(Ok(())) => 0,
        Ok(Err(code)) => code,
        Err(_) => INVALID,
    }
}

#[unsafe(no_mangle)]
unsafe extern "C" fn av_find_best_stream(
    p: *mut Context,
    kind: i32,
    wanted: i32,
    related: i32,
    decoder: *mut *const c_void,
    flags: i32,
) -> i32 {
    if !decoder.is_null() {
        // SAFETY: decoder 非空时由调用方提供可写的指针变量，不能伪造解码器。
        unsafe { decoder.write(ptr::null()) };
    }
    // SAFETY: p 在调用期间是本库打开的有效上下文。
    let Some(input) = (unsafe { p.as_ref() }).and_then(|c| c.input.as_ref()) else {
        return EINVAL;
    };
    if flags != 0 || wanted < -1 || related < -1 || related >= input.tracks.len() as i32 {
        return EINVAL;
    }
    let best = input
        .tracks
        .iter()
        .filter(|t| t.params.codec_type == kind && (wanted == -1 || t.stream.index == wanted))
        .max_by_key(|t| {
            // 请求解码器时优先挑选已实现的编码格式，避免不可解的默认轨遮住可解轨。
            (
                !decoder.is_null() && !decoder::avcodec_find_decoder(t.params.codec_id).is_null(),
                t.stream.disposition & 1,
                t.params.bit_rate,
                std::cmp::Reverse(t.stream.index),
            )
        });
    match best {
        None => NO_STREAM,
        Some(t) if !decoder.is_null() => {
            let codec = decoder::avcodec_find_decoder(t.params.codec_id);
            if codec.is_null() {
                return NO_DECODER;
            }
            // SAFETY: 此分支中 decoder 指向调用方提供的可写位置。
            unsafe { decoder.write(codec) };
            t.stream.index
        }
        Some(t) => t.stream.index,
    }
}

impl Input {
    fn read_raw(&mut self, parse: bool) -> Result<rff_core::Packet, i32> {
        let limit = crate::limits::memory_bytes() / 4;
        self.budget.store(limit, Ordering::Relaxed);
        let packet = match &mut self.cursor {
            Some(cursor) => cursor.read(self.demux.sample_index().ok_or(ENOSYS)?),
            None => self.demux.read_packet(),
        }
        .map_err(media_error)?;
        let t = self.tracks.get_mut(packet.stream_index).ok_or(INVALID)?;
        if packet.data.len() > limit {
            return Err(ENOMEM);
        }
        if parse
            && matches!(t.params.codec_id, 27 | 172)
            && let Some(index) = self.demux.sample_index()
            && let Some(parser) = t.stream.ensure_parser(t.params.codec_id)
        {
            // 探测队列里尚未交给调用方的包同样已经被解析，索引序号要算上它们。
            let ahead = self
                .buffered
                .iter()
                .filter(|q| q.stream_index == packet.stream_index)
                .count() as u64;
            let pos = index
                .sample_info(packet.stream_index, t.next_sample.saturating_add(ahead))
                .and_then(|row| i64::try_from(row.offset).ok())
                .unwrap_or(-1);
            parser.observe_mov(&t.params, &t.extra, &packet, pos);
        }
        t.stream.event_flags |= 2;
        Ok(packet)
    }

    fn probe_streams(&mut self, parse: bool) -> Result<(), i32> {
        // 已有索引的输入仅需为各音视频轨找首包。探测预算和包数双重限制，避免缺轨拖住服务。
        if self.demux.sample_index().is_none() {
            return Ok(());
        }
        if parse {
            for t in &mut self.tracks {
                if matches!(t.params.codec_id, 27 | 172 | 86018) {
                    t.stream.ensure_parser(t.params.codec_id);
                }
            }
        }
        let mut waiting: Vec<bool> = self
            .tracks
            .iter()
            .map(|t| matches!(t.params.codec_type, 0 | 1) && t.stream.discard < 48)
            .collect();
        let mut budget = (crate::limits::memory_bytes() / 32).min(5_000_000);
        while budget > 0 && self.buffered.len() < 64 && waiting.contains(&true) {
            self.buffered.try_reserve(1).map_err(|_| ENOMEM)?;
            let packet = match self.read_raw(parse) {
                Ok(p) => p,
                Err(EOF) => break,
                Err(code) => return Err(code),
            };
            waiting[packet.stream_index] = false;
            budget = budget.saturating_sub(packet.data.len());
            self.buffered.push_back(packet);
        }
        Ok(())
    }

    fn clear_packets(&mut self) {
        for t in &mut self.tracks {
            t.mkv_pts.clear();
        }
        for p in self.buffered.drain(..) {
            let t = &mut self.tracks[p.stream_index];
            t.next_sample = t.next_sample.saturating_add(1);
        }
    }

    fn next(&mut self, pkt: &mut Packet, parse: bool) -> Result<(), i32> {
        let packet = loop {
            let p = match self.buffered.pop_front() {
                Some(packet) => packet,
                None => self.read_raw(parse)?,
            };
            let t = self.tracks.get_mut(p.stream_index).ok_or(INVALID)?;
            if t.stream.discard < 48 {
                break p;
            }
            t.next_sample = t.next_sample.saturating_add(1);
        };
        let t = self.tracks.get_mut(packet.stream_index).ok_or(INVALID)?;
        let len = packet.data.len().try_into().map_err(|_| ENOMEM)?;
        // SAFETY: pkt 已初始化为空。新分配的数据区长度等于来源字节数，彼此不重叠。
        unsafe {
            let status = av_new_packet(pkt, len);
            if status < 0 {
                return Err(status);
            }
            ptr::copy_nonoverlapping(packet.data.as_ptr(), pkt.data, packet.data.len());
        }
        pkt.stream_index = t.stream.index;
        pkt.pts = packet.pts.unwrap_or(NOPTS);
        pkt.dts = packet.dts.unwrap_or(if t.params.codec_type == 1 {
            pkt.pts
        } else {
            NOPTS
        });
        pkt.duration = packet.duration;
        if self.name.as_bytes() == b"matroska,webm" && t.params.codec_id == 27 {
            t.matroska_avc(pkt);
        }
        // WAV 没有逐包时间戳。调用者设定当前 DTS 后，从该时刻按样本数递增，
        // 不能让解复用器从零合成的时间戳覆盖它。保留 MP4 等容器的显式时间戳。
        if self.name.as_bytes() == b"wav"
            && t.params.codec_type == 1
            && let Some(dts) = t.stream.next_audio_dts(pkt.duration)
        {
            pkt.pts = dts;
            pkt.dts = dts;
        }
        pkt.flags = i32::from(packet.flags.keyframe || t.params.codec_type == 1);
        if let Source::Ogg(reader) = &mut self.demux {
            reader.decorate(t, pkt, &packet)?;
        } else if let Source::Wave(reader) = &self.demux {
            pkt.pos = reader.pos;
        } else if let Source::Adts(reader) = &mut self.demux {
            pkt.pos = reader.pos as i64;
            decoder::packet::skip_samples(pkt, std::mem::take(&mut t.seek_skip), 0)?;
        } else if let Some(index) = self.demux.sample_index() {
            t.mov_packet(index, pkt)?;
        }
        Ok(())
    }
}

#[unsafe(no_mangle)]
unsafe extern "C" fn av_read_frame(p: *mut Context, pkt: *mut Packet) -> i32 {
    if pkt.is_null() {
        return EINVAL;
    }
    // SAFETY: 按上游约定 pkt 可未初始化但不能持有尚待释放的引用，先写入再借用。
    unsafe { pkt.write(Packet::blank()) };
    // SAFETY: 调用期间独占上下文和输出包，两者不可重叠。
    let Some(c) = (unsafe { p.as_mut() }) else {
        return EINVAL;
    };
    let Some(input) = c.input.as_mut() else {
        return EINVAL;
    };
    // SAFETY: 输出包已在上面写入有效的空值。
    let pkt = unsafe { &mut *pkt };
    if let Some(pic) = c.extra.pictures.pop_front() {
        *pkt = pic;
        return 0;
    }
    match catch_unwind(AssertUnwindSafe(|| input.next(pkt, c.flags & 0x20 == 0))) {
        Ok(Ok(())) => 0,
        Ok(Err(code)) => code,
        Err(_) => {
            // SAFETY: 底层在读取异常输入时出现 panic，释放可能已建好的包，不允许展开越过 ABI。
            unsafe { av_packet_unref(pkt) };
            INVALID
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::avutil::{av_max_alloc, isolated};

    #[test]
    #[cfg(target_pointer_width = "64")]
    fn public_offsets_match_91_headers() {
        use std::mem::offset_of;
        assert_eq!(offset_of!(Context, streams), 48);
        assert_eq!(offset_of!(Context, duration), 104);
        assert_eq!(offset_of!(AvStream, codecpar), 16);
        assert_eq!(offset_of!(AvStream, duration), 48);
        assert_eq!(offset_of!(AvStream, attached_pic), 96);
        assert_eq!(offset_of!(Parameters, width), 72);
        assert_eq!(offset_of!(Parameters, ch_layout), 128);
        assert_eq!(offset_of!(Parameters, sample_rate), 152);
        assert_eq!(offset_of!(Packet, data), 24);
        assert_eq!(offset_of!(Packet, duration), 64);
    }

    #[test]
    fn mp4_budget_counts_index_expansion_but_skips_payloads() {
        fn scan(data: &[u8]) -> io::Result<()> {
            let mut budget = Mp4Budget {
                remaining: 4096,
                boxes: 32,
                max_streams: 1000,
                max_alloc: u64::MAX,
                tracks: Vec::new(),
            };
            let mut reader = io::Cursor::new(data);
            budget.scan(
                &mut reader,
                0,
                data.len() as u64,
                0,
                &mut IndexCount::default(),
            )
        }
        let mut payload = vec![0; 8192];
        payload[4..8].copy_from_slice(b"mdat");
        assert!(scan(&payload).is_ok());
        payload[4..8].copy_from_slice(b"moov");
        assert_eq!(
            scan(&payload).unwrap_err().kind(),
            io::ErrorKind::OutOfMemory
        );
        let fragmented = b"\0\0\0\x18moof\0\0\0\x10trun\0\0\0\0\xff\xff\xff\xff";
        assert_eq!(
            scan(fragmented).unwrap_err().kind(),
            io::ErrorKind::OutOfMemory
        );
        let samples = b"\0\0\0\x1ctrak\0\0\0\x14stsz\0\0\0\0\0\0\0\x01\0\0\0\x11";
        assert_eq!(
            scan(samples).unwrap_err().kind(),
            io::ErrorKind::OutOfMemory
        );
        let truncated = &samples[..samples.len() - 1];
        assert_eq!(
            scan(truncated).unwrap_err().kind(),
            io::ErrorKind::InvalidData
        );
    }

    #[test]
    fn references_survive_move_and_repeated_free() {
        isolated(|| {
            // SAFETY: 两个包由同一实现创建，移动到空目标后只释放各自持有的引用。
            unsafe {
                let mut p = av_packet_alloc();
                assert!(!p.is_null());
                assert_eq!(av_new_packet(p, 2), 0);
                (*p).data.write(42);
                let mut clone = av_packet_clone(p);
                assert!(!clone.is_null());
                assert_eq!(av_buffer_get_ref_count((*p).buf), 2);
                assert_eq!(av_buffer_is_writable((*p).buf), 0);
                let mut moved = Packet::blank();
                av_packet_move_ref(&mut moved, clone);
                assert!((*clone).buf.is_null());
                av_packet_free(&mut p);
                av_packet_free(&mut p);
                av_packet_free(&mut clone);
                assert_eq!(av_buffer_is_writable(moved.buf), 1);
                assert_eq!(*moved.data, 42);
                assert_eq!(
                    std::slice::from_raw_parts(moved.data.add(2), PADDING),
                    &[0; PADDING]
                );
                av_packet_unref(&mut moved);
                assert_eq!(moved.dts, NOPTS);
                assert_eq!(moved.pos, -1);
            }
        });
    }

    #[test]
    fn allocation_failure_preserves_original_and_clears_target() {
        isolated(|| {
            // SAFETY: 原始包和空目标对应不同的栈对象。失败时原始引用仍可读取和释放。
            unsafe {
                let mut p = Packet::blank();
                assert_eq!(av_new_packet(&mut p, i32::MAX), EINVAL);
                assert_eq!(av_new_packet(&mut p, 7), 0);
                av_max_alloc(1);
                let mut dst = Packet::blank();
                assert_eq!(av_packet_ref(&mut dst, &p), ENOMEM);
                assert!(dst.buf.is_null());
                assert_eq!(av_buffer_get_ref_count(p.buf), 1);
                assert_eq!(av_new_packet(&mut dst, 7), ENOMEM);
                av_packet_unref(&mut p);
            }
        });
    }

    #[test]
    fn input_failure_releases_preallocated_context() {
        isolated(|| {
            // SAFETY: 上下文为本模块分配，字符串静态有效，失败时所有权交还库。
            unsafe {
                let mut ctx = avformat_alloc_context();
                assert!(!ctx.is_null());
                let ret = avformat_open_input(
                    &mut ctx,
                    c"https://invalid.example/input.mp4".as_ptr(),
                    ptr::null(),
                    null_mut(),
                );
                assert_eq!(ret, ENOSYS);
                assert!(ctx.is_null());
                avformat_close_input(&mut ctx);
            }
        });
    }

    #[test]
    fn wav_through_public_entry_points() {
        use std::io::Write;
        let path = std::env::temp_dir().join(format!("ffmpeg-rs-read-{}.wav", std::process::id()));
        let mut f = File::create_new(&path).unwrap();
        // 8 kHz 单声道，四个 16 位样本，时长为 500 微秒。
        f.write_all(b"RIFF\x2c\0\0\0WAVEfmt \x10\0\0\0\x01\0\x01\0\x40\x1f\0\0\x80\x3e\0\0\x02\0\x10\0data\x08\0\0\0\0\0\x01\0\x02\0\x03\0").unwrap();
        drop(f);
        let url = CString::new(path.to_str().unwrap()).unwrap();
        isolated(|| {
            // SAFETY: 路径和指针变量在读取与关闭期间均有效，每个包在复用前已释放引用。
            unsafe {
                let mut ctx = null_mut();
                assert_eq!(
                    avformat_open_input(&mut ctx, url.as_ptr(), ptr::null(), null_mut()),
                    0
                );
                assert_eq!(avformat_find_stream_info(ctx, null_mut()), 0);
                assert_eq!((*ctx).nb_streams, 1);
                assert_eq!((*ctx).duration, 500);
                let stream = *(*ctx).streams;
                assert_eq!((*stream).duration, 4);
                assert_eq!((*(*stream).codecpar).sample_rate, 8000);
                assert_eq!((*(*stream).codecpar).codec_id, 65536);
                assert_eq!(av_find_best_stream(ctx, 1, -1, -1, null_mut(), 0), 0);
                assert_eq!(
                    av_find_best_stream(ctx, 0, -1, -1, null_mut(), 0),
                    NO_STREAM
                );
                let mut decoder = ptr::null();
                assert_eq!(av_find_best_stream(ctx, 1, -1, -1, &mut decoder, 0), 0);
                assert_eq!(decoder, decoder::avcodec_find_decoder(65536));
                assert!(!decoder.is_null());
                let mut pkt = Packet::blank();
                assert_eq!(av_read_frame(ctx, &mut pkt), 0);
                assert_eq!(pkt.size, 8);
                assert_eq!(pkt.duration, 4);
                assert_eq!(pkt.pts, 0);
                av_packet_unref(&mut pkt);
                assert_eq!(av_read_frame(ctx, &mut pkt), EOF);
                assert_eq!(pkt.pts, NOPTS);
                avformat_close_input(&mut ctx);
                assert!(ctx.is_null());
            }
        });
        std::fs::remove_file(path).unwrap();
    }
}
