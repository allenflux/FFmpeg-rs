//! 转码、裁剪和流复制共享同一条读包、分发、排空、封装路径。
pub(crate) mod adts;
mod annexb;
mod checksum;
mod concat;
mod file_size;
mod frame_limit;
mod hls;
pub(crate) mod inputs;
mod movie;
pub(crate) mod mux;
pub(crate) mod pixels;
pub(crate) mod raw;
mod sine;
pub(crate) mod webm;
use crate::{audio::Audio, limits, options::Job, video::Video};
use rff_core::{CodecId, Error, MediaType, Packet};
use rff_format::{Demuxer, FormatRegistry, Muxer, Stream};
use std::{
    ffi::OsString,
    fs::{self, File},
    io::{self, BufReader, Read, Seek, Write},
    path::{Path, PathBuf},
};

pub(crate) type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

pub(crate) fn formats() -> FormatRegistry {
    let mut formats = FormatRegistry::new();
    rff_format_mp4::register(&mut formats);
    rff_format_mkv::register(&mut formats);
    rff_format_ts::register(&mut formats);
    rff_format_wav::register(&mut formats);
    rff_format_y4m::register(&mut formats);
    rff_format_mp3::register(&mut formats);
    rff_format_avi::register(&mut formats);
    rff_format_flv::register(&mut formats);
    rff_format_ogg::register(&mut formats);
    rff_format_flac::register(&mut formats);
    rff_format_aiff::register(&mut formats);
    rff_format_caf::register(&mut formats);
    rff_format_jpeg::register(&mut formats);
    rff_format_mjpeg::register(&mut formats);
    rff_format_png::register(&mut formats);
    rff_format_webp::register(&mut formats);
    rff_format_gif::register(&mut formats);
    rff_format_ivf::register(&mut formats);
    rff_format_avif::register(&mut formats);
    rff_format_srt::register(&mut formats);
    rff_format_webvtt::register(&mut formats);
    rff_format_ass::register(&mut formats);
    rff_format_hls::register(&mut formats);
    formats
}

// 读取静态水印前先验证声明的帧尺寸，限制一次只解一张图片。
pub(crate) fn load_overlay(
    path: &Path,
    source: &mut dyn Demuxer,
    s: &Stream,
) -> Result<rff_core::VideoFrame> {
    if !path.is_file() || path.metadata()?.len() > (limits::memory_bytes() / 16) as u64 {
        return Err("水印输入无效或超过内存预算".into());
    }
    if !matches!(
        s.codec_id,
        CodecId::Png | CodecId::Jpeg | CodecId::Webp | CodecId::Gif
    ) || s.width == 0
        || s.height == 0
        || s.width > 8192
        || s.height > 8192
        || s.width as usize * s.height as usize > limits::memory_bytes() / 64
    {
        return Err("水印格式或分辨率超出支持范围".into());
    }
    let mut codecs = rff_codec::CodecRegistry::new();
    crate::video::register_images(&mut codecs);
    let mut decoder = codecs.find_decoder(s.codec_id)?;
    decoder.configure(&rff_codec::CodecParams {
        codec_id: s.codec_id,
        width: s.width,
        height: s.height,
        extradata: s.extradata.clone(),
        ..Default::default()
    })?;
    decoder.send_packet(&source.read_packet()?)?;
    decoder.flush();
    let rff_core::Frame::Video(frame) = decoder.receive_frame()? else {
        return Err("水印不是视频帧".into());
    };
    if frame.format == rff_core::PixelFormat::Rgba {
        return Ok(frame);
    }
    let mut filter = rff_filter::FilterChain::parse("format=rgba")?;
    filter.set_source_color_range(s.color_range);
    Ok(filter.apply(frame)?)
}

fn extension(path: &Path) -> String {
    path.extension()
        .and_then(|e| e.to_str())
        .unwrap_or("")
        .to_ascii_lowercase()
}

pub(crate) fn input(reg: &FormatRegistry, job: &Job) -> Result<(Box<dyn Demuxer>, bool)> {
    job.access.start(&job.input, job.input_fmt.as_deref())?;
    input_probed(reg, job, &mut Vec::new())
}

fn input_probed(
    reg: &FormatRegistry,
    job: &Job,
    periods: &mut Vec<Option<rff_core::Rational>>,
) -> Result<(Box<dyn Demuxer>, bool)> {
    if job.input_fmt.as_deref() == Some("concat") {
        return concat::open(reg, job);
    }
    if job.safe.is_some() {
        return Err("-safe 仅适用 concat 输入".into());
    }
    let mut file = crate::source::open(&job.input)?;
    if let Some(fmt @ ("rawvideo" | "s16le" | "f32le" | "s24le" | "s32le" | "f64le" | "u8")) =
        job.input_fmt.as_deref()
    {
        return raw::open(file, job, fmt);
    }
    let mut head = [0; 16 * 1024];
    let n = file.read(&mut head)?;
    file.rewind()?;
    if let Some(codec) = annexb::detect(job.input_fmt.as_deref(), &head[..n]) {
        job.access.format(if codec == CodecId::H264 {
            "h264"
        } else {
            "hevc"
        })?;
        return annexb::open(file, codec, job.raw.fps);
    }
    if job.raw.fps.is_some() && job.input_fmt.as_deref() != Some("image2") {
        return Err("输入帧率只适用于裸视频和图片序列".into());
    }
    let fmt = job
        .input_fmt
        .as_deref()
        .or_else(|| {
            reg.probe(&head[..n])
                .or_else(|| reg.by_extension(&extension(&job.input)))
                .map(|f| f.name)
        })
        .ok_or("无法识别输入格式")?;
    job.access.format(fmt)?;
    if matches!(fmt, "webm" | "matroska") {
        *periods = webm::periods(&head[..n]);
    }
    let mp4 = matches!(fmt, "mp4" | "mov");
    if mp4 {
        crate::avformat::check_mp4_budget(&mut file, &job.access)?;
    }
    // 对会把整个输入读入内存的容器实行额外限制。MP4 和 MKV 使用可寻址索引。
    if !matches!(
        fmt,
        "mp4" | "mov" | "matroska" | "webm" | "yuv4mpegpipe" | "mp3"
    ) && file.metadata()?.len() > (limits::memory_bytes() / 4) as u64
    {
        return Err(format!("{fmt} 输入超过缓冲预算").into());
    }
    let demux = reg.open_demuxer_seekable(fmt, Box::new(BufReader::new(file)))?;
    if fmt == "yuv4mpegpipe" {
        return Ok((inputs::y4m(demux, &head[..n])?, false));
    }
    Ok((inputs::framed(fmt, demux), mp4))
}

// 仅在写完文件尾后发布。旧输出在失败、取消和磁盘写满时保持不变。
struct Staging(PathBuf);
impl Staging {
    fn open(job: &Job) -> Result<(Self, File)> {
        if job.output.exists() {
            if !job.overwrite {
                return Err("输出已存在，覆盖需要 -y".into());
            }
            if job
                .input
                .canonicalize()
                .is_ok_and(|p| job.output.canonicalize().ok() == Some(p))
                || job
                    .extra_input
                    .as_ref()
                    .and_then(|p| p.canonicalize().ok())
                    .is_some_and(|p| job.output.canonicalize().ok() == Some(p))
            {
                return Err("输入和输出不能是同一个文件".into());
            }
            if !job.output.is_file() {
                return Err("目标不是普通文件".into());
            }
        }
        let dir = job.output.parent().ok_or("输出路径无效")?;
        for i in 0..128 {
            let path = dir.join(format!(".ffmpeg-rs-{}-{i}.part", std::process::id()));
            match File::create_new(&path) {
                Ok(file) => return Ok((Self(path), file)),
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
                Err(e) => return Err(e.into()),
            }
        }
        Err("无法分配临时文件".into())
    }
    fn publish(self, job: &Job) -> Result<()> {
        if job.overwrite {
            fs::rename(&self.0, &job.output)?;
        } else {
            #[cfg(target_os = "linux")]
            {
                use rustix::fs::{CWD, RenameFlags, renameat_with};
                // 优先使用原子无覆盖重命名；不支持 renameat2 的文件系统再尝试硬链接。
                if let Err(err) =
                    renameat_with(CWD, &self.0, CWD, &job.output, RenameFlags::NOREPLACE)
                {
                    if !matches!(
                        err,
                        rustix::io::Errno::NOSYS
                            | rustix::io::Errno::INVAL
                            | rustix::io::Errno::OPNOTSUPP
                    ) {
                        return Err(io::Error::from(err).into());
                    }
                    fs::hard_link(&self.0, &job.output)?;
                }
            }
            #[cfg(not(target_os = "linux"))]
            fs::hard_link(&self.0, &job.output)?;
        }
        Ok(())
    }
}
impl Drop for Staging {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
    }
}

enum Mode {
    Copy {
        begin: i64,
        shift: i64,
        end: Option<i64>,
        first: bool,
        video: bool,
        output_start: Option<i64>,
    },
    Video(Box<Video>),
    Audio(Box<Audio>),
}
struct Channel {
    source: usize,
    output: Stream,
    mode: Mode,
    written: usize,
    copy_done: bool,
    video_limit: Option<u64>,
    audio_limit: Option<u64>,
    edit: Option<movie::Edit>,
    window: frame_limit::Window,
    superframes: Option<crate::video::vp9::Superframes>,
}

impl Channel {
    fn new(
        job: &Job,
        stream: &Stream,
        index: usize,
        fmt: &str,
        demux: &mut dyn Demuxer,
    ) -> Result<Self> {
        let video = stream.media_type == MediaType::Video;
        let subtitle = stream.media_type == MediaType::Subtitle;
        let name = if subtitle {
            if !matches!(fmt, "matroska" | "webm" | "srt" | "webvtt")
                || !matches!(stream.codec_id, CodecId::Subrip | CodecId::WebVtt)
            {
                return Err("仅支持 MKV、WebM、SRT 与 WebVTT 中的纯文本字幕".into());
            }
            "copy"
        } else if video {
            job.video.as_deref().unwrap_or(match fmt {
                "null" | "yuv4mpegpipe" => "rawvideo",
                f if checksum::Kind::parse(f).is_some() => "rawvideo",
                "jpeg" | "mjpeg" => "mjpeg",
                "gif" => "gif",
                "png" => "png",
                "webp" => "webp",
                "webm" | "ivf" => "vp9",
                "avif" => "av1",
                _ => "h264",
            })
        } else {
            job.audio.as_deref().unwrap_or(match fmt {
                "null" | "avi" | "wav" | "s16le" => "pcm_s16le",
                "f32le" => "pcm_f32le",
                f if checksum::Kind::parse(f).is_some() => "pcm_s16le",
                "mp3" => "mp3",
                "flac" => "flac",
                "ogg" | "webm" => "opus",
                _ => "aac",
            })
        };
        let superframes = if video {
            if job.video_trim.is_some()
                && (name == "copy" || stream.codec_id != CodecId::Vp9 || job.extra_input.is_some())
            {
                return Err("输入 trim 当前只用于单路 VP9 解码".into());
            }
            if let Some(spec) = job.video_bsf.as_deref() {
                if stream.codec_id != CodecId::Vp9 || name != "copy" {
                    return Err("VP9 超级帧位流滤镜要求复制 VP9 流".into());
                }
                Some(crate::video::vp9::Superframes::new(spec)?)
            } else {
                None
            }
        } else {
            None
        };
        let tb = stream.time_base;
        if tb.num <= 0 || tb.den <= 0 {
            return Err("轨道时间基无效".into());
        }
        let (mode, output) = if name == "copy" {
            if stream.codec_string.as_deref() == Some("Annex B") {
                return Err("裸 H.264/HEVC 缺少可供流复制的显示时间戳，请先解码".into());
            }
            if (video && (!job.video_filter.is_empty() || job.fps.is_some()))
                || (!video
                    && !subtitle
                    && (job.channels.is_some()
                        || job.rate.is_some()
                        || job.aopts.get("af").is_some()))
            {
                return Err("流复制不能同时应用滤镜、采样率或声道转换".into());
            }
            let ticks = |s: f64| (s / tb.as_f64()).round() as i64;
            let shift = ticks(job.start);
            let mut begin = shift;
            // MP4 可以从前一个同步样本开始写，负时间戳交给编辑列表隐藏。
            if video
                && job.input_seek
                && shift > 0
                && matches!(fmt, "mp4" | "mov")
                && let Some(idx) = demux.sample_index()
                && let Some(i) = idx.sync_at_or_before(stream.index, shift)
                && let Some(info) = idx.sample_info(stream.index, i)
            {
                begin = info.pts;
            }
            let mut output = stream.clone();
            output.index = index;
            if subtitle {
                output.codec_id = match job.subtitle.as_deref().unwrap_or(fmt) {
                    "copy" | "matroska" => stream.codec_id,
                    "srt" | "subrip" => CodecId::Subrip,
                    "webm" | "webvtt" => CodecId::WebVtt,
                    _ => return Err("不支持的字幕编码".into()),
                };
                if matches!(fmt, "srt" | "webvtt") && tb != rff_core::Rational::new(1, 1000) {
                    return Err("字幕轨时间基必须为毫秒".into());
                }
            }
            (
                Mode::Copy {
                    begin,
                    shift,
                    end: job.end.map(|e| movie::threshold(e, tb)),
                    output_start: job.output_seek.then(|| movie::threshold(job.start, tb)),
                    first: true,
                    video,
                },
                output,
            )
        } else if video {
            let codec = match name {
                "h264" | "libx264" | "avc" | "h264_nvenc" => CodecId::H264,
                "hevc_nvenc" => CodecId::Hevc,
                "rawvideo" => CodecId::RawVideo,
                "mjpeg" | "jpeg" => CodecId::Jpeg,
                "png" => CodecId::Png,
                "gif" => CodecId::Gif,
                "webp" | "libwebp" => CodecId::Webp,
                "vp9" | "libvpx-vp9" => CodecId::Vp9,
                "av1" if fmt == "avif" => CodecId::Avif,
                _ => return Err(format!("不支持视频编码器 {name}").into()),
            };
            let (v, o) = Video::new(
                stream,
                index,
                codec,
                job,
                checksum::Kind::parse(fmt).is_some(),
            )?;
            (Mode::Video(Box::new(v)), o)
        } else {
            let mut opts = job.aopts.clone();
            if job.no_auto_convert {
                opts.set("noauto", "1");
            }
            let codec = match name {
                "aac" => CodecId::Aac,
                "flac" => CodecId::Flac,
                "opus" | "libopus" => CodecId::Opus,
                "vorbis" | "libvorbis" => CodecId::Vorbis,
                "mp3" | "libmp3lame" => CodecId::Mp3,
                "pcm_s16le" | "pcm_f32le" => {
                    opts.set(
                        "sample_fmt",
                        if name == "pcm_s16le" { "s16" } else { "flt" },
                    );
                    CodecId::Pcm
                }
                _ => return Err(format!("不支持音频编码器 {name}").into()),
            };
            let (mut a, mut o) = Audio::new(
                stream,
                index,
                codec,
                &opts,
                job.rate,
                job.channels,
                if stream.codec_id == CodecId::Mp3 && extension(&job.input) == "mp3" {
                    crate::audio::mp3_window(&job.input, (job.start, job.end))
                } else {
                    (job.start, job.end)
                },
            )?;
            if stream.codec_id != CodecId::Mp3 && opts.get("af").is_none() {
                a.trim_after_resample(stream.sample_rate, job.input_seek);
            }
            if matches!(fmt, "webm" | "matroska") {
                a.matroska_opus(&mut o);
            }
            (Mode::Audio(Box::new(a)), o)
        };
        Ok(Self {
            source: stream.index,
            superframes,
            output,
            mode,
            written: 0,
            copy_done: false,
            window: frame_limit::Window::default(),
            video_limit: if video { job.max_frames } else { None },
            audio_limit: if stream.media_type == MediaType::Audio {
                job.audio_frames
            } else {
                None
            },
            edit: if name == "copy" && matches!(fmt, "mp4" | "mov") {
                movie::Edit::new(stream, job.output_seek)
            } else {
                None
            },
        })
    }

    fn process(
        &mut self,
        p: Option<&Packet>,
        mux: &mut file_size::Output,
        limits: &mut frame_limit::Limits,
    ) -> Result<()> {
        if self.window.stopped || mux.full() {
            return Ok(());
        }
        let packets = match &mut self.mode {
            Mode::Copy {
                begin,
                shift,
                end,
                first,
                video,
                output_start,
            } => {
                let Some(p) = p else {
                    return Ok(());
                };
                let t = p.pts.or(p.dts).unwrap_or(0);
                // B 帧按解码顺序截断，不能先丢掉后续帧依赖的参考帧。
                if end.is_some_and(|e| p.dts.unwrap_or(t) >= e)
                    || self.video_limit.is_some_and(|n| self.written as u64 >= n)
                {
                    self.copy_done = true;
                }
                if self.copy_done || (*shift > 0 && *first && t < *begin) {
                    return Ok(());
                }
                if *first && output_start.is_some_and(|start| p.dts.unwrap_or(t) < start) {
                    return Ok(());
                }
                if *video && *first && (*shift > 0 || output_start.is_some()) && !p.flags.keyframe {
                    return Ok(());
                }
                *first = false;
                let mut p = p.clone();
                p.pts = p.pts.map(|n| n.saturating_sub(*shift));
                p.dts = p.dts.map(|n| n.saturating_sub(*shift));
                p.stream_index = self.output.index;
                if let Some(filter) = &mut self.superframes {
                    filter.process(p)?
                } else {
                    vec![p]
                }
            }
            Mode::Video(v) => v.process(p)?,
            Mode::Audio(a) => a.process(p)?,
        };
        for packet in packets {
            limits.push(self, packet, mux)?;
        }
        // 副路可能比主路长得多，逐帧交给封装器，不能将整段尾帧攒在临时数组中。
        while let Mode::Video(v) = &mut self.mode {
            if !v.pending || self.window.stopped || mux.full() {
                break;
            }
            for packet in v.resume(p.is_none())? {
                limits.push(self, packet, mux)?;
            }
        }
        Ok(())
    }

    fn write(&mut self, mut packet: Packet, mux: &mut file_size::Output) -> Result<()> {
        if mux.full() || self.audio_limit.is_some_and(|n| self.written as u64 >= n) {
            return Ok(());
        }
        if let Some(edit) = &mut self.edit {
            edit.observe(&mut packet)
        }
        mux.write_packet(packet)?;
        self.written += 1;
        if self.audio_limit == Some(self.written as u64) {
            self.window.stopped = true;
        }
        if self.video_limit.is_some_and(|n| self.written as u64 >= n) {
            self.copy_done = true;
        }
        Ok(())
    }
}

// 裸 AAC 文件需要给每个访问单元加 ADTS 头，不能直接拼接 MP4 中的样本。
fn adts_header(s: &Stream, size: usize) -> rff_core::Result<[u8; 7]> {
    let hz = rff_format::aac::exact_frequency_index(s.sample_rate)
        .ok_or_else(|| Error::unsupported("ADTS 采样率"))? as u8;
    let ch = s.channels;
    let n = size + 7;
    if n > 8191 || !(1..=7).contains(&ch) || s.extradata.first().is_some_and(|b| b >> 3 != 2) {
        return Err(Error::unsupported(
            "只支持 AAC-LC，且单包大小需满足 ADTS 限制",
        ));
    }
    let ch = ch as u8;
    Ok([
        0xff,
        0xf1,
        0x40 | (hz << 2) | (ch >> 2),
        (ch << 6) | (n >> 11) as u8,
        (n >> 3) as u8,
        ((n as u8) << 5) | 0x1f,
        0xfc,
    ])
}
struct Elementary {
    writer: Box<dyn Write + Send>,
    adts: bool,
    wave: Option<bool>,
    float: bool,
    stream: Option<Stream>,
}
impl Muxer for Elementary {
    fn write_header(&mut self, streams: &[Stream]) -> rff_core::Result<()> {
        match streams {
            [s] if (self.adts && s.codec_id == CodecId::Aac)
                || (!self.adts
                    && s.codec_id == CodecId::Pcm
                    && s.sample_format
                        == Some(if self.float {
                            rff_core::SampleFormat::F32
                        } else {
                            rff_core::SampleFormat::S16
                        })) =>
            {
                if let Some(exact) = self.wave {
                    mux::wave_header(&mut self.writer, s, exact)?;
                }
                self.stream = Some(s.clone());
                Ok(())
            }
            _ => Err(Error::unsupported("输出只接受一条匹配编码的音频流")),
        }
    }
    fn write_packet(&mut self, p: &Packet) -> rff_core::Result<()> {
        if self.adts {
            let s = self
                .stream
                .as_ref()
                .ok_or_else(|| Error::invalid("缺少 AAC 描述"))?;
            self.writer.write_all(&adts_header(s, p.data.len())?)?;
        }
        self.writer.write_all(&p.data)?;
        Ok(())
    }
    fn write_trailer(&mut self) -> rff_core::Result<()> {
        Ok(self.writer.flush()?)
    }
}

// 输入级 -ss 可以在 MP4 索引上定位。保留绝对时间戳，交给各通道精确裁剪。
fn seek_input(
    job: &Job,
    demux: &mut dyn Demuxer,
    streams: &[Stream],
    channels: &[Channel],
) -> Result<Option<crate::index::Cursor>> {
    let Some(idx) = demux.sample_index() else {
        return Ok(None);
    };
    let mut tracks = Vec::new();
    for (stream, s) in streams.iter().enumerate() {
        let mut first = None;
        for ch in channels.iter().filter(|ch| ch.source == stream) {
            let at = (job.start / s.time_base.as_f64()).round() as i64;
            let lookup = |t| idx.sync_at_or_before(stream, t).unwrap_or(0);
            let sample = match &ch.mode {
                Mode::Copy { begin, .. } => lookup(*begin),
                Mode::Video(_) if s.codec_id == CodecId::H264 => lookup(at),
                // AAC 的相邻帧有重叠，先解两包，再按采样点裁剪。
                Mode::Audio(_) if s.codec_id == CodecId::Aac => lookup(at).saturating_sub(2),
                _ => return Ok(None),
            };
            first = Some(sample.min(first.unwrap_or(sample)));
        }
        if let Some(sample) = first {
            // 复杂的编辑列表可能重复同一个时间段，保留顺序读取的行为。
            if idx.edit_list(stream).len() > 1 {
                return Ok(None);
            }
            tracks.push((stream, sample, s.time_base.num, s.time_base.den));
        }
    }
    Ok(Some(crate::index::Cursor::new(idx, tracks)?))
}

fn execute(mut job: Job) -> Result<()> {
    job.access.start(&job.input, job.input_fmt.as_deref())?;
    if job.input_fmt.is_none() && job.raw.pgmyuv {
        job.access.format("image2")?;
    }
    let reg = formats();
    let ext = extension(&job.output);
    let requested = job.output_fmt.clone();
    let fmt = match requested.as_deref().unwrap_or(&ext) {
        "aac" | "adts" => "adts",
        "image2" | "image2pipe" => match job.video.as_deref().unwrap_or(&ext) {
            "png" => "png",
            "jpg" | "jpeg" | "mjpeg" => "jpeg",
            "gif" => "gif",
            "webp" => "webp",
            _ => return Err("不支持的图片格式".into()),
        },
        "null" => "null",
        f if checksum::Kind::parse(f).is_some() => f,
        "s16le" => "s16le",
        "f32le" => "f32le",
        "ipod" | "m4a" => "mp4",
        s => {
            reg.by_name(s)
                .or_else(|| reg.by_extension(s))
                .ok_or_else(|| format!("不支持输出格式 {s}"))?
                .name
        }
    };
    if (job.hash.is_some()
        && !matches!(
            fmt,
            "framehash" | "framemd5" | "md5" | "hash" | "streamhash"
        ))
        || (job.format_version.is_some()
            && !matches!(fmt, "framehash" | "framemd5" | "streamhash" | "hash"))
    {
        return Err("校验参数与输出格式不匹配".into());
    }
    if matches!(
        fmt,
        "jpeg" | "png" | "webp" | "gif" | "avif" | "ivf" | "mjpeg" | "yuv4mpegpipe" | "rawvideo"
    ) {
        job.no_audio = true;
        if matches!(fmt, "jpeg" | "png" | "webp" | "avif") && job.max_frames.is_none() {
            job.max_frames = Some(1)
        }
    }
    let audio_only = matches!(
        fmt,
        "wav" | "mp3" | "adts" | "s16le" | "f32le" | "flac" | "aiff" | "caf" | "ogg"
    ) || matches!(ext.as_str(), "m4a" | "mka");
    let mut periods = vec![];
    let (mut demux, mut mp4) = if pixels::accepts(&job, fmt) {
        pixels::open(&mut job)?
    } else if job.raw.pgmyuv
        || (job.raw.layout.is_some() && job.raw.format.is_none())
        || job.pixel_opts
    {
        return Err("暂不支持该输入输出组合的像素参数".into());
    } else if job.input_fmt.as_deref() == Some("lavfi") {
        sine::open(&mut job)?
    } else {
        input_probed(&reg, &job, &mut periods)?
    };
    let mut streams = demux.read_header()?;
    job.access.header(&streams)?;
    for s in &streams {
        if s.media_type == MediaType::Video && job.video.as_deref() != Some("copy") {
            job.access
                .allocation((s.width as usize).saturating_mul(s.height as usize))?;
        }
    }
    for stream in &mut streams {
        if stream
            .codec_string
            .as_deref()
            .is_some_and(|s| s.starts_with("V_"))
        {
            stream.pixel_aspect.get_or_insert((1, 1));
        }
    }
    let metadata = demux.metadata().cloned().unwrap_or_default();
    let chapters = demux.chapters().to_vec();
    if job.extra_input.is_some() && !job.complex.as_ref().is_some_and(|g| g.image) {
        if job.complex.is_some() {
            return Err("第二路滤镜输入必须接入图中".into());
        }
        demux = inputs::pair(&reg, &mut job, demux, streams)?;
        streams = demux.read_header()?;
        mp4 = false;
    }
    if matches!(fmt, "srt" | "webvtt") && job.maps.is_empty() {
        job.maps.push("0:s:0".into())
    }
    if streams.len() > 1024 || streams.iter().enumerate().any(|(i, s)| s.index != i) {
        return Err("输入轨道数量或索引无效".into());
    }
    let mut channels = Vec::new();
    let selected = job.selected(&streams, audio_only)?;
    // -shortest 对输出流之间生效。单个合成视频内部由滤镜自己的 shortest 控制。
    if job.shortest && selected.len() > 1 {
        for &idx in &selected {
            let s = &streams[idx];
            let d = s.duration.ok_or("-shortest 需要可确定各轨时长的输入")? as f64
                * s.time_base.as_f64();
            if !d.is_finite() || d <= job.start {
                return Err("无效的轨道时长".into());
            }
            job.end = Some(job.end.unwrap_or(d).min(d));
        }
    }
    for src in selected {
        if job.max_frames == Some(0) && streams[src].media_type == MediaType::Video {
            return Err("视频帧数上限为零，没有可写样本".into());
        }
        if job.audio_frames == Some(0) && streams[src].media_type == MediaType::Audio {
            return Err("音频帧数上限为零，没有可写样本".into());
        }
        if job.output_seek
            && mp4
            && matches!(fmt, "mp4" | "mov")
            && match streams[src].media_type {
                MediaType::Video => job.video.as_deref() == Some("copy"),
                MediaType::Audio => job.audio.as_deref() == Some("copy"),
                _ => false,
            }
            && let Some(idx) = demux.sample_index()
            && !movie::intersects(idx, &streams[src], &job)
        {
            if job.max_frames.is_some() && streams[src].media_type == MediaType::Video {
                return Err("限帧区间内没有可复制的视频关键帧".into());
            }
            continue;
        }
        if channels.len() >= 32 {
            return Err("超出单任务输出轨道上限".into());
        }
        job.input_period = periods.get(src).copied().flatten();
        channels.push(Channel::new(
            &job,
            &streams[src],
            channels.len(),
            fmt,
            &mut *demux,
        )?);
    }
    if channels.is_empty() {
        return Err("剪切范围内没有可写样本".into());
    }
    // 输入级 -ss 会先定位到视频同步样本。保留同一处的音频预卷包，
    // 让 MP4 的编辑列表处理不足一包的时间偏移，避免首个音频包晚到。
    if job.input_seek && job.start > 0.0 && matches!(fmt, "mp4" | "mov") {
        let mut audio_start = job.start;
        if let Some(idx) = demux.sample_index() {
            // 输入侧 -ss 在映射输出流之前定位，即使只导出音轨，仍由源文件的视频
            // 同步样本决定预卷区间。解码前导音频包后，播放器再按编辑列表丢弃。
            if let Some(video) = streams.iter().find(|s| s.media_type == MediaType::Video) {
                let tick = video.time_base.as_f64();
                if let Some(i) =
                    idx.sync_at_or_before(video.index, (job.start / tick).round() as i64)
                    && let Some(sample) = idx.sample_info(video.index, i)
                {
                    audio_start = audio_start.min(sample.dts as f64 * tick);
                }
            }
        }
        for ch in &mut channels {
            if let Mode::Copy {
                video: false,
                ref mut begin,
                ..
            } = ch.mode
            {
                *begin = (audio_start / ch.output.time_base.as_f64()).round() as i64;
                if let Some(idx) = demux.sample_index()
                    && let Some(i) = idx.sync_at_or_before(ch.source, *begin)
                    && let Some(sample) = idx.sample_info(ch.source, i)
                {
                    *begin = sample.pts;
                }
            }
        }
    }
    let tails = if mp4 && let Some(index) = demux.sample_index() {
        streams
            .iter()
            .map(|s| movie::tail(index, s))
            .collect::<Vec<_>>()
    } else {
        Vec::new()
    };
    let mut presentation = vec![];
    if mp4
        && job.file_size.is_some()
        && matches!(fmt, "mp4" | "mov")
        && let Some(index) = demux.sample_index()
    {
        let mut remaining = limits::memory_bytes() / 32;
        for ch in &channels {
            if matches!(ch.mode, Mode::Copy { video: true, .. })
                && let Some(times) = movie::presentation(index, ch.source, &mut remaining, &job)
            {
                presentation.push((ch.source, times));
            }
        }
    }
    let discard = streams
        .iter()
        .map(|s| !channels.iter().any(|c| c.source == s.index))
        .collect::<Vec<_>>();
    demux.set_discard(&discard);
    let mut cursor = if mp4 && job.input_seek && job.start > 0.0 {
        seek_input(&job, &mut *demux, &streams, &channels)?
    } else {
        None
    };
    let mut pending = std::collections::VecDeque::new();
    if !mp4
        && job.extra_input.is_none()
        && job.fps.is_none()
        && checksum::Kind::parse(fmt).is_some()
        && let Some(channel) = channels
            .iter()
            .find(|ch| ch.output.media_type == MediaType::Video)
        && let stream = &streams[channel.source]
        && stream.codec_string.as_deref() == Some("V_VP9")
        && periods.get(stream.index).copied().flatten().is_none()
    {
        pending = webm::probe(&mut *demux, stream, &mut periods)?;
    }
    let pipe = job.output == Path::new("-") || job.output == Path::new("pipe:1");
    let label = job.output.to_str().unwrap_or_default();
    let network = rff_io::is_udp(label) || rff_io::is_rtmp(label);
    if network
        && (!crate::source::network_enabled()
            || !matches!(
                (rff_io::is_udp(label), fmt),
                (true, "mpegts") | (false, "flv")
            ))
    {
        return Err("网络输出需要 FFMPEG_RS_NETWORK=1，且限 UDP/MPEG-TS 或 RTMP/FLV".into());
    }
    if job.progress == Some(1) && pipe && fmt != "null" {
        return Err("进度与媒体输出不能共用标准输出".into());
    }
    if job.seg_duration.is_some() && fmt != "dash" {
        return Err("-seg_duration 只能用于 DASH 输出".into());
    }
    if job.hls_time.is_some() && fmt != "hls" {
        return Err("-hls_time 只能用于 HLS 输出".into());
    }
    if fmt == "avi" {
        mux::avi(&job, &streams, &mut channels)?
    }
    let staging = if pipe || network || fmt == "null" {
        None
    } else {
        Some(Staging::open(&job)?)
    };
    let mut segments = if matches!(fmt, "hls" | "dash") {
        if staging.is_none() {
            return Err("分片需要本地清单路径".into());
        }
        Some(mux::Segments::create(&job)?)
    } else {
        None
    };
    let meter = file_size::Meter::new(&job, fmt);
    // -fs 计入 WAV 的 LIST/INFO、扩展格式等头部字节，使用与管道相同的布局。
    let wave_file = fmt == "wav"
        && job.file_size.is_some()
        && channels.len() == 1
        && channels[0].output.sample_format == Some(rff_core::SampleFormat::S16);
    let mut mux: Box<dyn Muxer> = if fmt == "null" {
        Box::new(mux::Null)
    } else if let Some(kind) = checksum::Kind::parse(fmt) {
        let writer: Box<dyn Write + Send> = match &staging {
            Some((_, f)) => meter.sink(f.try_clone()?),
            None => meter.sink(io::stdout()),
        };
        Box::new(checksum::Output::new(
            writer, fmt, kind, &job, &streams, &channels, &periods,
        )?)
    } else if let Some(directory) = &segments {
        if fmt == "dash" {
            directory.dash(job.seg_duration.unwrap_or(5.))?
        } else {
            directory.writer(job.hls_time.unwrap_or(2.))?
        }
    } else if network {
        reg.open_muxer(fmt, meter.sink(rff_io::create(label)?))?
    } else if matches!(fmt, "adts" | "s16le" | "f32le") || (fmt == "wav" && pipe) || wave_file {
        let writer: Box<dyn Write + Send> = match &staging {
            Some((_, f)) => meter.sink(f.try_clone()?),
            None => meter.sink(io::stdout()),
        };
        Box::new(Elementary {
            writer,
            adts: fmt == "adts",
            wave: (fmt == "wav").then_some(job.bitexact),
            float: fmt == "f32le",
            stream: None,
        })
    } else if let Some((_, file)) = &staging {
        reg.open_muxer_seekable(fmt, meter.file(file)?)?
    } else {
        if !matches!(
            fmt,
            "flv"
                | "png"
                | "jpeg"
                | "mjpeg"
                | "webp"
                | "srt"
                | "webvtt"
                | "mpegts"
                | "yuv4mpegpipe"
                | "mp3"
        ) {
            return Err("该封装需要可寻址的输出文件".into());
        }
        reg.open_muxer(fmt, meter.sink(io::stdout()))?
    };
    let movie_scale = movie::timescale(channels.iter().map(|c| c.output.time_base));
    if matches!(fmt, "mp4" | "mov") && !mux.set_option("movie_timescale", &movie_scale.to_string())
    {
        return Err("封装器不支持 MP4 电影时间刻度".into());
    }
    // 封装器自带的 faststart 先将所有样本暂存到不可见的内部文件。
    // 使用 -fs 时直接写入受计量的临时文件，结束后再移动 moov，保留原子发布。
    let relocate = job.faststart && job.file_size.is_some() && matches!(fmt, "mp4" | "mov");
    if job.faststart && !relocate && !mux.set_option("movflags", "+faststart") {
        return Err("该格式不支持 faststart".into());
    }
    if matches!(fmt, "mpegts" | "hls") {
        mux = mux::transport(mux)
    }
    if fmt == "flv" {
        mux = mux::flv(mux)
    }
    if job.map_metadata == Some(true) {
        for (key, value) in metadata.iter() {
            if job.metadata.get(key).is_none() {
                job.metadata.set(key, value)
            }
        }
    }
    if job.map_chapters == Some(true)
        && !chapters.is_empty()
        && (job.start != 0. || job.end.is_some() || !mux.set_chapters(&chapters))
    {
        return Err("当前输出不能完整复制章节".into());
    }
    mux.set_metadata(&job.metadata);
    mux.write_header(
        &channels
            .iter()
            .map(|c| c.output.clone())
            .collect::<Vec<_>>(),
    )?;
    let mut sync = frame_limit::Limits::new(&job, &channels);
    let mut mux = meter.start(mux, &job, fmt, &channels, staging.is_some());
    let mut last_report = std::time::Instant::now();
    let mut elapsed = 0.;
    while !mux.full() {
        let packet = match &mut cursor {
            Some(c) => c.read(demux.sample_index().ok_or("媒体索引不可用")?),
            None => pending.pop_front().map_or_else(|| demux.read_packet(), Ok),
        };
        let mut p = match packet {
            Ok(p) => p,
            Err(Error::Eof) => break,
            Err(e) => return Err(e.into()),
        };
        if let Some(Some((pts, valid))) = tails.get(p.stream_index)
            && p.pts == Some(*pts)
        {
            p.duration = *valid;
        }
        if let Some(pts) = p.pts
            && let Some((_, times)) = presentation.iter().find(|(id, _)| *id == p.stream_index)
            && let Ok(i) = times.binary_search(&pts)
            && let Some(next) = times.get(i + 1)
        {
            p.duration = next - pts;
        }
        job.access.allocation(p.data.len().saturating_add(64))?;
        if job.xerror
            && (p.stream_index >= streams.len()
                || (p.data.is_empty()
                    && channels.iter().any(|ch| {
                        ch.source == p.stream_index
                            && matches!(ch.mode, Mode::Video(_) | Mode::Audio(_))
                    })))
        {
            return Err(CliFailure(-1094995529, "输入包损坏，已按 -xerror 停止").into());
        }
        if p.data.len() > limits::memory_bytes() / 8 {
            return Err("单包超过内存预算".into());
        }
        for ch in channels.iter_mut().filter(|c| c.source == p.stream_index) {
            ch.process(Some(&p), &mut mux, &mut sync)?;
        }
        sync.release(&mut channels, &mut mux, false)?;
        if let Some(fd) = job.progress {
            if let Some(t) = p.pts.or(p.dts)
                && let Some(s) = streams.get(p.stream_index)
            {
                elapsed = f64::max(
                    elapsed,
                    (t as f64 * s.time_base.as_f64()).min(job.end.unwrap_or(f64::MAX)) - job.start,
                );
            }
            if last_report.elapsed().as_millis() >= 500 {
                progress(fd, &channels, elapsed, "continue")?;
                last_report = std::time::Instant::now();
            }
        }
        if channels.iter().all(|c| {
            c.window.stopped
                || match &c.mode {
                    Mode::Video(v) => v.done,
                    Mode::Audio(a) => a.done,
                    Mode::Copy { .. } => c.copy_done,
                }
        }) {
            break;
        }
    }
    for ch in &mut channels {
        ch.process(None, &mut mux, &mut sync)?;
    }
    sync.release(&mut channels, &mut mux, true)?;
    let full = mux.full();
    let mut mux = mux.finish()?;
    for ch in &channels {
        if let Some(edit) = &ch.edit {
            edit.apply(&ch.output, movie_scale, &mut *mux)?
        }
        let raw_empty = fmt == "rawvideo"
            && job.input_fmt.as_deref() == Some("rawvideo")
            && streams[ch.source].nb_frames == Some(0);
        if ch.written == 0 && !raw_empty && !full {
            return Err(format!("轨道 {} 在选定时间范围内没有可写数据", ch.source).into());
        }
    }
    mux.write_trailer()?;
    drop(mux);
    if let Some((temp, file)) = staging {
        if let Some(directory) = &segments {
            if fmt == "dash" {
                directory.finish_dash(&file)?
            } else {
                directory.finish(&file)?
            }
        }
        for ch in &channels {
            if let Some(edit) = &ch.edit {
                edit.finish(&ch.output, &file)?;
            }
        }
        if full && matches!(fmt, "mp4" | "mov") && channels.iter().any(|ch| ch.written == 0) {
            movie::omit_empty(&file, &channels)?;
        }
        if relocate {
            rff_format_mp4::faststart_in_place(&mut &file)?;
        }
        if wave_file {
            mux::finish_wave(&file, &channels[0].output, job.bitexact)?;
        }
        file.sync_all()?;
        drop(file);
        temp.publish(&job)?;
        if let Some(directory) = &mut segments {
            directory.commit()
        }
    }
    if let Some(fd) = job.progress {
        progress(fd, &channels, elapsed, "end")?;
    }
    if !job.quiet {
        eprintln!(
            "已写入 {} 个媒体包",
            channels.iter().map(|c| c.written).sum::<usize>()
        );
    }
    Ok(())
}

fn progress(fd: u8, channels: &[Channel], elapsed: f64, status: &str) -> Result<()> {
    let frames = channels
        .iter()
        .find(|c| c.output.media_type == MediaType::Video)
        .map_or(0, |c| c.written);
    let micros = (elapsed * 1_000_000.).round() as u64;
    let message =
        format!("frame={frames}\nout_time_us={micros}\nout_time_ms={micros}\nprogress={status}\n");
    if fd == 1 {
        io::stdout().lock().write_all(message.as_bytes())?
    } else {
        io::stderr().lock().write_all(message.as_bytes())?
    }
    Ok(())
}

/// FFmpeg 的进程状态需要保留参数错误和解码失败的区别。库内调用仍返回原有字符串。
#[derive(Debug)]
pub(crate) struct CliFailure(pub i32, pub &'static str);

impl std::fmt::Display for CliFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.1)
    }
}
impl std::error::Error for CliFailure {}

pub fn run(args: &[OsString]) -> std::result::Result<(), String> {
    run_cli(args).map_err(|(_, text)| text)
}

pub fn run_cli(args: &[OsString]) -> std::result::Result<(), (i32, String)> {
    for arg in args.iter().take_while(|arg| *arg != "-i") {
        match arg.to_str() {
            Some(option) if listing(option) => return Ok(()),
            Some("-version") => {
                println!("ffmpeg version {} (FFmpeg-rs)", env!("CARGO_PKG_VERSION"));
                return Ok(());
            }
            Some("-h" | "-help" | "-?") => {
                println!(
                    "ffmpeg [-ss START] -i INPUT [-t DURATION] [-c copy | -c:v libx264 -c:a aac] [-vf scale=W:H] [-vn] [-an] [-y] OUTPUT"
                );
                return Ok(());
            }
            _ => {}
        }
    }
    let status = |e: Box<dyn std::error::Error>, strict: bool| {
        let code = if let Some(err) = e.downcast_ref::<CliFailure>() {
            err.0
        } else if strict && matches!(e.downcast_ref::<Error>(), Some(Error::InvalidData(_))) {
            -1094995529
        } else if let Some(err) = e.downcast_ref::<io::Error>() {
            match err.kind() {
                io::ErrorKind::OutOfMemory => -12,
                io::ErrorKind::InvalidInput => -22,
                io::ErrorKind::InvalidData | io::ErrorKind::UnexpectedEof if strict => -1094995529,
                _ => 1,
            }
        } else {
            1
        };
        (code, e.to_string())
    };
    for job in Job::parse(args).map_err(|e| status(e, false))? {
        let strict = job.xerror;
        crate::avutil::with_alloc_limit(job.access.alloc, || execute(job))
            .map_err(|e| status(e, strict))?;
    }
    Ok(())
}

// 与实际运行共用注册表。硬件条目只说明本构建包含加载器，驱动在创建会话时检查。
pub(crate) fn listing(option: &str) -> bool {
    match option {
        "-hwaccels" => {
            println!("Hardware acceleration methods:");
            if cfg!(nvidia) {
                println!("cuda")
            }
        }
        "-formats" | "-muxers" | "-demuxers" => {
            let registry = formats();
            let mut items = registry.iter().collect::<Vec<_>>();
            items.sort_by_key(|f| f.name);
            println!("File formats:\n D. = Demuxing supported\n .E = Muxing supported\n --");
            for f in items {
                let read = f.can_demux() && option != "-muxers";
                let write = f.can_mux() && option != "-demuxers";
                if read || write {
                    println!(
                        " {}{} {:15} {}",
                        if read { 'D' } else { ' ' },
                        if write { 'E' } else { ' ' },
                        f.name,
                        f.long_name
                    )
                }
            }
            if option != "-muxers" {
                println!(
                    " D  concat          Virtual concatenation script\n D  lavfi           Audio filter input (sine)\n D  s24le           PCM signed 24-bit little-endian\n D  s32le           PCM signed 32-bit little-endian\n D  f64le           PCM floating-point 64-bit little-endian\n D  u8              PCM unsigned 8-bit"
                )
            }
            let flags = match option {
                "-muxers" => " E",
                "-demuxers" => "D ",
                _ => "DE",
            };
            println!(
                " {flags} rawvideo        Raw video\n {flags} s16le           PCM signed 16-bit little-endian\n {flags} f32le           PCM floating-point 32-bit little-endian"
            );
            if option != "-demuxers" {
                println!(
                    "  E adts            ADTS AAC\n  E null            Discard output\n  E framecrc        Per-packet checksums\n  E framemd5        Per-packet MD5\n  E framehash       Per-packet hashes\n  E streamhash      Per-stream hashes\n  E hash            Whole-stream hash\n  E md5             MD5 checksum\n  E crc             Adler-32 checksum"
                )
            }
        }
        "-encoders" | "-decoders" | "-codecs" => {
            let mut registry = rff_codec::CodecRegistry::new();
            crate::video::register(&mut registry);
            crate::audio::register(&mut registry);
            let mut items = registry.iter().collect::<Vec<_>>();
            items.sort_by_key(|c| c.name);
            println!(
                "{}:",
                match option {
                    "-codecs" => "Codecs",
                    "-encoders" => "Encoders",
                    _ => "Decoders",
                }
            );
            for c in items {
                let v = if c.media_type == MediaType::Video {
                    'V'
                } else {
                    'A'
                };
                let d = c.decoder.is_some();
                let e = c.encoder.is_some();
                if option == "-codecs" {
                    println!(
                        " {}{}{v}... {:20} {}",
                        if d { 'D' } else { '.' },
                        if e { 'E' } else { '.' },
                        c.name,
                        c.long_name
                    )
                } else if (option == "-encoders" && e) || (option == "-decoders" && d) {
                    let name = match (option, c.name) {
                        ("-encoders", "h264") => "libx264",
                        ("-encoders", "avif") => "av1",
                        (_, "pcm") => "pcm_s16le",
                        _ => c.name,
                    };
                    println!(" {v}..... {name:20} {}", c.long_name);
                }
            }
            if cfg!(nvidia) && option == "-encoders" {
                println!(
                    " V..... h264_nvenc           NVIDIA H.264\n V..... hevc_nvenc           NVIDIA HEVC"
                )
            }
        }
        "-filters" => {
            println!("Filters:");
            for (name, audio) in crate::filtergraph::names() {
                let shape = match name {
                    "abuffer" => "|->A",
                    "abuffersink" => "A->|",
                    _ if audio => "A->A",
                    "buffer" => "|->V",
                    "buffersink" => "V->|",
                    "split" => "V->N",
                    "overlay" => "VV->V",
                    "hstack" | "vstack" => "N->V",
                    _ => "V->V",
                };
                println!(" ... {name:17} {shape}")
            }
            for name in ["thumbnail", "fps"] {
                println!(" ... {name:17} V->V")
            }
        }
        "-protocols" => {
            println!("Supported file protocols:\nInput:\n  file\n  pipe");
            if crate::source::network_enabled() {
                println!("  http\n  https\n  udp")
            }
            println!("Output:\n  file\n  pipe");
            if crate::source::network_enabled() {
                println!("  rtmp\n  udp")
            }
        }
        _ => return false,
    }
    true
}
