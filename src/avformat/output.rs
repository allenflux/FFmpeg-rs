//! 以原版的 AVFormatContext / AVStream 布局封装本地媒体，AVIO 句柄归调用者关闭。
use super::*;
use rff_core::{Dictionary, Rational};
use rff_format::Muxer;

#[repr(C)]
struct OutputFormat {
    name: *const c_char,
    long_name: *const c_char,
    mime: *const c_char,
    extensions: *const c_char,
    audio: i32,
    video: i32,
    subtitle: i32,
    flags: i32,
    codec_tag: *const c_void,
    class: *const c_void,
}
struct Format {
    key: &'static str,
    input: InputFormat,
    output: OutputFormat,
}
// SAFETY: 所有指针只引用静态只读字符串或空地址，整个表初始化后不再写入。
unsafe impl Sync for Format {}
macro_rules! format_entry {
    ($name:literal,$demux:literal,$desc:literal,$mime:literal,$ext:literal,$a:expr,$v:expr,$flags:expr) => {
        Format {
            key: $name,
            input: InputFormat {
                name: $demux.as_ptr(),
                long_name: $desc.as_ptr(),
                flags: 0,
                extensions: $ext.as_ptr(),
                codec_tag: extension::codec_tags($name),
                priv_class: ptr::null(),
                mime_type: $mime.as_ptr(),
            },
            output: OutputFormat {
                name: concat!($name, "\0").as_ptr().cast(),
                long_name: $desc.as_ptr(),
                mime: $mime.as_ptr(),
                extensions: $ext.as_ptr(),
                audio: $a,
                video: $v,
                subtitle: 0,
                flags: $flags,
                codec_tag: extension::codec_tags($name),
                class: ptr::null(),
            },
        }
    };
}
static FORMATS: &[Format] = &[
    format_entry!(
        "mp4",
        c"mov,mp4,m4a,3gp,3g2,mj2",
        c"MP4 (MPEG-4 Part 14)",
        c"video/mp4",
        c"mp4,m4a,m4v",
        86018,
        27,
        64
    ),
    format_entry!(
        "mov",
        c"mov",
        c"QuickTime / MOV",
        c"video/quicktime",
        c"mov,qt",
        86018,
        27,
        64
    ),
    format_entry!(
        "matroska",
        c"matroska,webm",
        c"Matroska",
        c"video/x-matroska",
        c"mkv,mka",
        86018,
        27,
        64
    ),
    format_entry!(
        "webm",
        c"webm",
        c"WebM",
        c"video/webm",
        c"webm",
        86076,
        166,
        64
    ),
    format_entry!(
        "mpegts",
        c"mpegts",
        c"MPEG-TS (MPEG-2 Transport Stream)",
        c"video/mp2t",
        c"ts,m2ts,mts",
        86018,
        27,
        0
    ),
    format_entry!("flv", c"flv", c"FLV", c"video/x-flv", c"flv", 86018, 27, 64),
    format_entry!(
        "ogg",
        c"ogg",
        c"Ogg",
        c"audio/ogg",
        c"ogg,opus",
        86076,
        0,
        64
    ),
    format_entry!(
        "flac",
        c"flac",
        c"FLAC",
        c"audio/flac",
        c"flac",
        86028,
        0,
        0
    ),
    format_entry!(
        "mjpeg",
        c"mjpeg",
        c"raw MJPEG video",
        c"video/x-mjpeg",
        c"mjpeg,mjpg",
        0,
        7,
        0
    ),
    format_entry!(
        "wav",
        c"wav",
        c"WAV / WAVE",
        c"audio/x-wav",
        c"wav",
        65536,
        0,
        0
    ),
    format_entry!(
        "mp3",
        c"mp3",
        c"MP3 (MPEG audio layer 3)",
        c"audio/mpeg",
        c"mp3",
        86017,
        0,
        0
    ),
    format_entry!(
        "yuv4mpegpipe",
        c"yuv4mpegpipe",
        c"YUV4MPEG pipe",
        c"",
        c"y4m",
        0,
        13,
        0
    ),
];
pub(super) fn input_name(p: *const InputFormat) -> Option<&'static str> {
    FORMATS.iter().find(|f| ptr::eq(&f.input, p)).map(|f| f.key)
}
unsafe fn string<'a>(p: *const c_char) -> &'a [u8] {
    if p.is_null() {
        return &[];
    }
    // SAFETY: 非空地址由上层提供，在当前调用结束前保持有效。
    unsafe { CStr::from_ptr(p) }.to_bytes()
}
fn select(name: &[u8], path: &[u8], mime: &[u8]) -> Option<&'static Format> {
    let ext = path.rsplit(|b| *b == 46).next().unwrap_or_default();
    FORMATS
        .iter()
        .filter_map(|f| {
            // SAFETY: 格式描述表的字符串均为静态 C 字面量。
            let (extensions, m) = unsafe { (string(f.output.extensions), string(f.output.mime)) };
            let by_name = name == f.key.as_bytes() || (name == b"ipod" && f.key == "mp4");
            let by_ext = extensions
                .split(|b| *b == b',')
                .any(|x| x.eq_ignore_ascii_case(ext));
            let score = 100 * u32::from(by_name)
                + 10 * u32::from(!mime.is_empty() && mime == m)
                + u32::from(by_ext);
            (score > 0).then_some((score, f))
        })
        .max_by_key(|pair| pair.0)
        .map(|pair| pair.1)
}
#[unsafe(no_mangle)]
unsafe extern "C" fn av_guess_format(
    name: *const c_char,
    path: *const c_char,
    mime: *const c_char,
) -> *const OutputFormat {
    // SAFETY: 三个参数均为可空的 C 字符串。
    unsafe {
        let name = string(name);
        select(name, string(path), string(mime)).map_or_else(
            || extension::device::lookup(false, Some(name), 0).cast(),
            |f| &f.output,
        )
    }
}
#[unsafe(no_mangle)]
pub(super) unsafe extern "C" fn av_find_input_format(name: *const c_char) -> *const InputFormat {
    // SAFETY: name 由调用方持有。
    let name = unsafe { string(name) };
    FORMATS
        .iter()
        .find(|f| {
            // SAFETY: 输入名来自静态表。
            unsafe { string(f.input.name) }
                .split(|b| *b == b',')
                .any(|x| x.eq_ignore_ascii_case(name))
        })
        .map_or_else(
            || extension::device::lookup(true, Some(name), 0).cast(),
            |f| &f.input,
        )
}
unsafe fn next(pp: *mut *mut c_void, input: bool) -> *const c_void {
    // SAFETY: 迭代器初值为空，后续是本模块写入的索引，不解引用其值。
    let Some(p) = (unsafe { pp.as_mut() }) else {
        return ptr::null();
    };
    let i = *p as usize;
    let found = if let Some(f) = FORMATS.get(i) {
        if input {
            ptr::from_ref(&f.input).cast()
        } else {
            ptr::from_ref(&f.output).cast()
        }
    } else {
        extension::device::lookup(input, None, i - FORMATS.len())
    };
    if !found.is_null() {
        *p = ptr::without_provenance_mut(i + 1)
    }
    found
}
#[unsafe(no_mangle)]
unsafe extern "C" fn av_muxer_iterate(pp: *mut *mut c_void) -> *const OutputFormat {
    // SAFETY: 迭代状态由上层独占。
    unsafe { next(pp, false).cast() }
}
#[unsafe(no_mangle)]
unsafe extern "C" fn av_demuxer_iterate(pp: *mut *mut c_void) -> *const InputFormat {
    // SAFETY: 迭代状态由上层独占。
    unsafe { next(pp, true).cast() }
}
#[unsafe(no_mangle)]
extern "C" fn avformat_query_codec(p: *const OutputFormat, id: i32, _compliance: i32) -> i32 {
    let Some(f) = FORMATS.iter().find(|f| ptr::eq(p, &f.output)) else {
        return EINVAL;
    };
    let Some(codec) = from_codec_id(id) else {
        return 0;
    };
    i32::from(
        crate::media::formats()
            .by_name(f.key)
            .is_some_and(|f| f.mux_caps.accepts(codec)),
    )
}
#[unsafe(no_mangle)]
unsafe extern "C" fn av_guess_codec(
    p: *const OutputFormat,
    name: *const c_char,
    path: *const c_char,
    mime: *const c_char,
    kind: i32,
) -> i32 {
    // SAFETY: 无显式格式时按传入的 C 字符串推测。
    let p = if p.is_null() {
        // SAFETY: 字符串有效性沿用本函数的调用约定。
        unsafe { av_guess_format(name, path, mime) }
    } else {
        p
    };
    let Some(f) = FORMATS.iter().find(|f| ptr::eq(p, &f.output)) else {
        return 0;
    };
    match kind {
        0 => f.output.video,
        1 => f.output.audio,
        3 => f.output.subtitle,
        _ => 0,
    }
}
#[unsafe(no_mangle)]
unsafe extern "C" fn av_match_ext(file: *const c_char, list: *const c_char) -> i32 {
    // SAFETY: 两个字符串均由上层持有。
    let (file, list) = unsafe { (string(file), string(list)) };
    let Some(i) = file.iter().rposition(|b| *b == b'.') else {
        return 0;
    };
    i32::from(
        list.split(|b| *b == b',')
            .any(|x| x.eq_ignore_ascii_case(&file[i + 1..])),
    )
}

pub(super) struct Output {
    format: &'static Format,
    streams: Vec<*mut AvStream>,
    mux: Option<Box<dyn Muxer>>,
    ended: bool,
    failed: Option<i32>,
    queued: Vec<std::collections::VecDeque<rff_core::Packet>>,
    bytes: usize,
    timestamps: Vec<Option<i64>>,
}
impl Drop for Output {
    fn drop(&mut self) {
        for &s in &self.streams {
            // SAFETY: 每条输出流由 new_stream 单独分配，附属字段也归该流所有。
            unsafe {
                let mut stream = Box::from_raw(s);
                decoder::avcodec_parameters_free(&mut stream.codecpar);
                crate::dict::av_dict_free(ptr::addr_of_mut!(stream.metadata).cast());
                av_packet_unref(&mut stream.attached_pic);
            }
        }
    }
}
#[unsafe(no_mangle)]
unsafe extern "C" fn avformat_alloc_output_context2(
    pp: *mut *mut Context,
    fmt: *const OutputFormat,
    name: *const c_char,
    path: *const c_char,
) -> i32 {
    if pp.is_null() {
        return EINVAL;
    }
    // SAFETY: pp 是独占输出地址；名称与路径均为可空的有效 C 字符串。
    let (name, path) = unsafe {
        *pp = null_mut();
        (string(name), string(path))
    };
    let f = if !fmt.is_null() {
        FORMATS.iter().find(|f| ptr::eq(&f.output, fmt))
    } else if !name.is_empty() {
        select(name, &[], &[])
    } else {
        select(&[], path, &[])
    };
    let Some(f) = f else { return EINVAL };
    let Ok(url) = CString::new(path) else {
        return EINVAL;
    };
    let p = avformat_alloc_context();
    if p.is_null() {
        return ENOMEM;
    }
    // SAFETY: 上下文刚分配。URL 使用同一套 av_malloc 分配器，允许调用方替换后再销毁。
    unsafe {
        (*p).oformat = ptr::from_ref(&f.output).cast();
        (*p).url = crate::avutil::av_strdup(url.as_ptr());
        if (*p).url.is_null() {
            avformat_free_context(p);
            return ENOMEM;
        }

        (*p).output = Some(Output {
            format: f,
            streams: Vec::new(),
            mux: None,
            ended: false,
            failed: None,
            queued: Vec::new(),
            bytes: 0,
            timestamps: Vec::new(),
        });
        *pp = p;
    }
    0
}
#[unsafe(no_mangle)]
pub(super) unsafe extern "C" fn avformat_new_stream(
    p: *mut Context,
    _codec: *const c_void,
) -> *mut AvStream {
    // SAFETY: 上层独占已经分配的输出上下文。
    let Some(c) = (unsafe { p.as_mut() }) else {
        return null_mut();
    };
    let streams = match c.output.as_mut() {
        Some(o) if !o.ended && o.mux.is_none() => &mut o.streams,
        None if c.input.is_none() => &mut c.extra.standalone,
        _ => return null_mut(),
    };
    if streams.len() >= 128 || streams.try_reserve(1).is_err() {
        return null_mut();
    }
    let par = decoder::avcodec_parameters_alloc();
    if par.is_null() {
        return null_mut();
    }
    // SAFETY: 公开布局只包含允许零值的字段，时间戳和包另按原语义初始化。
    let mut s: Box<AvStream> = Box::new(unsafe { std::mem::zeroed() });
    s.av_class = extension::av_stream_get_class();
    s.codecpar = par;
    s.index = streams.len() as i32;
    s.time_base = ZERO;
    s.start_time = NOPTS;
    s.duration = NOPTS;
    s.sample_aspect_ratio = ZERO;
    s.avg_frame_rate = ZERO;
    s.r_frame_rate = ZERO;
    s.attached_pic = Packet::blank();
    let result = Box::into_raw(s);
    streams.push(result);
    c.streams = streams.as_mut_ptr();
    c.nb_streams = streams.len() as u32;
    result
}

fn translate(s: &mut AvStream) -> Result<Stream, i32> {
    // SAFETY: 编码参数由本库分配，调用者在写头之前填充。
    let p = unsafe { s.codecpar.as_ref() }.ok_or(EINVAL)?;
    let id = from_codec_id(p.codec_id).ok_or(ENOSYS)?;
    let mut stream = Stream::new(s.index as usize, id);
    stream.media_type = match p.codec_type {
        0 if p.width > 0 && p.height > 0 => {
            stream.width = p.width as u32;
            stream.height = p.height as u32;
            if p.format == 0 {
                stream.pixel_format = Some(PixelFormat::Yuv420p)
            }
            MediaType::Video
        }
        1 if p.sample_rate > 0 && (1..=64).contains(&p.ch_layout.nb_channels) => {
            stream.sample_rate = p.sample_rate as u32;
            stream.channels = p.ch_layout.nb_channels as u16;
            stream.sample_format = match p.codec_id {
                65536 => Some(SampleFormat::S16),
                65541 => Some(SampleFormat::U8),
                65544 => Some(SampleFormat::S32),
                65548 => Some(SampleFormat::S24),
                65557 => Some(SampleFormat::F32),
                65559 => Some(SampleFormat::F64),
                _ => None,
            };
            MediaType::Audio
        }
        _ => return Err(EINVAL),
    };
    if s.time_base.num <= 0 || s.time_base.den <= 0 {
        s.time_base = Ratio {
            num: 1,
            den: if p.codec_type == 0 {
                90000
            } else {
                p.sample_rate
            },
        }
    }
    stream.time_base = Rational::new(s.time_base.num, s.time_base.den);
    if p.extradata_size < 0 || p.extradata_size as usize > crate::limits::memory_bytes() / 16 {
        return Err(EINVAL);
    }
    if p.extradata_size > 0 {
        if p.extradata.is_null() {
            return Err(EINVAL);
        }
        // SAFETY: 上层设置的 extradata 包含声明的字节数，复制后复用原参数不影响封装。
        stream.extradata =
            unsafe { std::slice::from_raw_parts(p.extradata, p.extradata_size as usize) }.to_vec();
    }
    Ok(stream)
}
impl Output {
    fn streams(&mut self) -> Result<Vec<Stream>, i32> {
        if self.ended || self.mux.is_some() || self.streams.is_empty() {
            return Err(EINVAL);
        }
        let mut result = vec![];
        for (i, &s) in self.streams.iter().enumerate() {
            // SAFETY: 上层没有释放由本库创建的输出流，当前调用独占各轨道。
            let s = unsafe { &mut *s };
            if s.index != i as i32 {
                return Err(EINVAL);
            }
            result.push(translate(s)?)
        }
        Ok(result)
    }
    fn header(
        &mut self,
        pb: *mut c_void,
        metadata: *const crate::dict::Dict,
        opts: *mut *mut crate::dict::Dict,
    ) -> Result<(), i32> {
        let streams = self.streams()?;
        // SAFETY: 调用方保证 pb 在封装期间保持有效。
        let io = unsafe { avio::Access::new(pb)? };
        let mut mux = crate::media::formats()
            .open_muxer_seekable(self.format.key, Box::new(io))
            .map_err(media_error)?;
        if self.format.key == "flv" {
            mux = crate::media::mux::flv(mux)
        }
        if self.format.key == "mpegts" {
            mux = crate::media::mux::transport(mux)
        }
        let mut tags = Dictionary::new();
        let mut cur = ptr::null();
        // SAFETY: 字典均由本库管理，迭代期间不修改源字典。
        unsafe {
            loop {
                cur = crate::dict::av_dict_iterate(metadata, cur);
                let Some(e) = cur.as_ref() else { break };
                tags.set(
                    CStr::from_ptr(e.key).to_string_lossy(),
                    CStr::from_ptr(e.value).to_string_lossy(),
                );
            }
            if let Some(opts) = opts.as_mut() {
                for key in [c"movflags", c"movie_timescale"] {
                    let e = crate::dict::av_dict_get(*opts, key.as_ptr(), ptr::null(), 0);
                    if !e.is_null() {
                        let value = CStr::from_ptr((*e).value).to_string_lossy();
                        if !mux.set_option(key.to_str().map_err(|_| EINVAL)?, &value) {
                            return Err(ENOSYS);
                        }
                        crate::dict::av_dict_set(opts, key.as_ptr(), ptr::null(), 0);
                    }
                }
            }
        }
        mux.set_metadata(&tags);
        mux.write_header(&streams).map_err(media_error)?;
        self.queued = vec![Default::default(); streams.len()];
        self.timestamps = vec![None; streams.len()];
        self.mux = Some(mux);
        Ok(())
    }
    fn drain(&mut self, all: bool) -> Result<(), i32> {
        while all || self.queued.iter().all(|q| !q.is_empty()) {
            let next = self
                .queued
                .iter()
                .enumerate()
                .filter_map(|(i, q)| Some((i, q.front()?)))
                .min_by(|(_, a), (_, b)| {
                    let ticks = |p: &rff_core::Packet| {
                        i128::from(p.dts.or(p.pts).unwrap_or(0)) * i128::from(p.time_base.num)
                    };
                    (ticks(a) * i128::from(b.time_base.den))
                        .cmp(&(ticks(b) * i128::from(a.time_base.den)))
                });
            let Some((idx, _)) = next else { break };
            let packet = self.queued[idx].pop_front().ok_or(INVALID)?;
            self.bytes -= packet.data.len() + size_of::<rff_core::Packet>();
            self.mux
                .as_mut()
                .ok_or(EINVAL)?
                .write_packet(&packet)
                .map_err(media_error)?;
        }
        Ok(())
    }
    fn write(&mut self, p: Option<&Packet>, interleave: bool) -> Result<(), i32> {
        if let Some(e) = self.failed {
            return Err(e);
        }
        if self.ended || self.mux.is_none() {
            return Err(EINVAL);
        }
        let Some(p) = p else { return self.drain(true) };
        let i = p.stream_index as usize;
        if i >= self.streams.len() || p.size < 0 || p.size > 0 && p.data.is_null() {
            return Err(EINVAL);
        }
        let n = p.size as usize;
        if n > crate::limits::memory_bytes() / 8 {
            return Err(ENOMEM);
        }
        if p.dts != NOPTS && self.timestamps[i].is_some_and(|t| t > p.dts) {
            return Err(EINVAL);
        }
        if p.dts != NOPTS {
            self.timestamps[i] = Some(p.dts)
        }
        // SAFETY: 输入包由调用者保证在本次写入期间可读，流仍归当前输出上下文所有。
        let data = if n == 0 {
            vec![]
        } else {
            // SAFETY: 非空包的 data 按约定至少有 n 字节。
            unsafe { std::slice::from_raw_parts(p.data, n) }.to_vec()
        };
        // SAFETY: 轨道索引已在上面核实。
        let tb = unsafe { (*self.streams[i]).time_base };
        let mut out = rff_core::Packet::from_data(i, data);
        out.time_base = Rational::new(tb.num, tb.den);
        out.pts = (p.pts != NOPTS).then_some(p.pts);
        out.dts = (p.dts != NOPTS).then_some(p.dts);
        out.flags.keyframe = p.flags & 1 != 0;
        out.duration = p.duration;
        if self.format.key == "flv" {
            // SAFETY: 输出流及编码参数在本次封装调用内由上下文持有。
            let params = unsafe { &*(*self.streams[i]).codecpar };
            if params.codec_id == 27 && params.extradata_size > 0 && !params.extradata.is_null() {
                // SAFETY: 输出轨道的配置区由调用方保持有效，与写头时相同。
                let extra = unsafe {
                    std::slice::from_raw_parts(params.extradata, params.extradata_size as usize)
                };
                if let Some(cfg) = rff_format::avc::parse_avcc(extra) {
                    let mut data = Vec::new();
                    rff_format::avc::avcc_to_annexb(&out.data, cfg.nal_len, &mut data);
                    if data.is_empty() {
                        return Err(INVALID);
                    }
                    out.data = data;
                }
            }
        }
        if interleave {
            self.bytes += n + size_of::<rff_core::Packet>();
            if self.bytes > crate::limits::memory_bytes() / 4 {
                return Err(ENOMEM);
            }
            self.queued[i].push_back(out);
            self.drain(false)
        } else {
            self.drain(true)?;
            self.mux
                .as_mut()
                .ok_or(EINVAL)?
                .write_packet(&out)
                .map_err(media_error)
        }
    }
}

fn run(p: *mut Context, operation: impl FnOnce(&mut Context) -> Result<(), i32>) -> i32 {
    // SAFETY: 仅从 C 入口转入，调用方保证有效上下文独占。
    let Some(c) = (unsafe { p.as_mut() }) else {
        return EINVAL;
    };
    catch_unwind(AssertUnwindSafe(|| operation(c)))
        .unwrap_or(Err(INVALID))
        .map_or_else(|e| e, |_| 0)
}
#[unsafe(no_mangle)]
unsafe extern "C" fn avformat_init_output(p: *mut Context, _opts: *mut *mut c_void) -> i32 {
    run(p, |c| {
        c.output.as_mut().ok_or(EINVAL)?.streams()?;
        Ok(())
    })
}
#[unsafe(no_mangle)]
unsafe extern "C" fn avformat_write_header(
    p: *mut Context,
    opts: *mut *mut crate::dict::Dict,
) -> i32 {
    run(p, |c| {
        c.output
            .as_mut()
            .ok_or(EINVAL)?
            .header(c.pb, c.metadata, opts)
    })
}
unsafe fn submit(p: *mut Context, pkt: *mut Packet, interleave: bool) -> i32 {
    let status = run(p, |c| {
        let o = c.output.as_mut().ok_or(EINVAL)?;
        // SAFETY: 包由调用方临时借出，空指针请求刷新。
        let result = o.write(unsafe { pkt.as_ref() }, interleave);
        if let Err(e) = result {
            o.failed = Some(e)
        }
        result
    });
    if interleave && !pkt.is_null() {
        // SAFETY: 交错写入无论成功失败都会取得并释放包引用。
        unsafe { av_packet_unref(pkt) }
    }
    status
}
#[unsafe(no_mangle)]
unsafe extern "C" fn av_write_frame(p: *mut Context, pkt: *mut Packet) -> i32 {
    // SAFETY: 普通写入保持调用者的包引用。
    unsafe { submit(p, pkt, false) }
}
#[unsafe(no_mangle)]
unsafe extern "C" fn av_interleaved_write_frame(p: *mut Context, pkt: *mut Packet) -> i32 {
    // SAFETY: 交错写入要求包可清空。
    unsafe { submit(p, pkt, true) }
}
#[unsafe(no_mangle)]
unsafe extern "C" fn av_write_trailer(p: *mut Context) -> i32 {
    run(p, |c| {
        let o = c.output.as_mut().ok_or(EINVAL)?;
        if o.ended {
            return Err(EINVAL);
        }
        o.ended = true;
        if let Some(e) = o.failed {
            return Err(e);
        }
        o.drain(true)?;
        o.mux
            .take()
            .ok_or(EINVAL)?
            .write_trailer()
            .map_err(media_error)
    })
}
