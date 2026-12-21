//! 转码、裁剪和流复制共享同一条读包、分发、排空、封装路径。
pub(crate) mod adts;
pub(crate) mod afgraph;
mod amix;
mod annexb;
mod au;
mod avi_raw;
#[cfg(target_os = "linux")]
mod cache;
mod checksum;
mod coded;
mod concat;
mod dds;
mod file_size;
mod frame_limit;
mod hls;
pub(crate) mod id3;
pub(crate) mod inputs;
mod movie;
pub(crate) mod mux;
mod nut;
mod openexr;
pub(crate) mod pixels;
mod png;
mod psd;
pub(crate) mod raw;
pub(crate) mod remote;
pub(crate) mod scc;
pub(crate) mod sequence;
mod sine;
mod staging;
mod still;
pub(crate) mod subtitles;
mod testsrc2;
pub(crate) mod trim;
mod wavpack;
mod y4m;
use staging::Staging;
pub(crate) mod webm;
use crate::avformat::audio_seek::{self, Timing};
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
    input_probed(
        reg,
        job,
        &mut Vec::new(),
        &mut Timing::default(),
        &mut Vec::new(),
        &mut None,
    )
}

fn input_probed(
    reg: &FormatRegistry,
    job: &Job,
    periods: &mut Vec<Option<rff_core::Rational>>,
    timing: &mut Timing,
    stsd_tracks: &mut Vec<crate::avformat::StsdSwitch>,
    ogg_chain: &mut Option<crate::avformat::ogg::LinkSchedule>,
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
    if job.video.as_deref() == Some("copy") {
        let fmt = job
            .output_fmt
            .clone()
            .unwrap_or_else(|| extension(&job.output));
        if let Some(format) = coded::elementary::Format::parse(&fmt) {
            return format.open(file, job, &head[..n]);
        }
        if fmt == "vvc" && matches!(job.input_fmt.as_deref(), None | Some("vvc")) {
            return annexb::vvc(file, job);
        }
        if fmt == "rawvideo"
            && matches!(job.input_fmt.as_deref(), None | Some("ivf"))
            && head.starts_with(b"DKIF")
            && &head[8..12] == b"AV01"
        {
            return coded::ivf::av1(file, job);
        }
    }
    if let Some(codec) = annexb::detect(job.input_fmt.as_deref(), &head[..n]) {
        job.access.format(if codec == CodecId::H264 {
            "h264"
        } else {
            "hevc"
        })?;
        let out_fmt = job
            .output_fmt
            .clone()
            .unwrap_or_else(|| extension(&job.output));
        let clock = if job.video.as_deref() == Some("copy") {
            if checksum::Kind::parse(&out_fmt).is_some() {
                annexb::CopyClock::Checksum
            } else if matches!(out_fmt.as_str(), "mp4" | "mov") {
                annexb::CopyClock::Container
            } else {
                annexb::CopyClock::Decode
            }
        } else {
            annexb::CopyClock::Decode
        };
        return annexb::open(file, codec, job.raw.fps, job.access.alloc, clock);
    }
    if job.raw.fps.is_some() && job.input_fmt.as_deref() != Some("image2") {
        return Err("输入帧率只适用于裸视频和图片序列".into());
    }
    if matches!(job.input_fmt.as_deref(), None | Some("wv")) && head[..n].starts_with(b"wvpk") {
        return Ok((wavpack::open(file, job)?, false));
    }
    if let Some(format) = crate::audio::adpcm::detect(job.input_fmt.as_deref(), &head[..n]) {
        job.access.format(format)?;
        return Ok((
            crate::audio::adpcm::open(file, job, format, &head[..n])?,
            false,
        ));
    }
    if matches!(job.input_fmt.as_deref(), None | Some("aac"))
        && let Some(offset) = audio_seek::adts_offset(&head[..n])
    {
        job.access.format("aac")?;
        let (reader, sbr) = crate::probe::AdtsReader::open(file, offset)?;
        timing.sbr = sbr;
        timing.format = Some("aac");
        return Ok((Box::new(reader), false));
    }
    if job.input_fmt.as_deref() == Some("au")
        || (job.input_fmt.is_none() && head[..n].starts_with(b".snd"))
    {
        job.access.format("au")?;
        return Ok((crate::avformat::wave::au(file, &head[..n])?, false));
    }
    if job.input_fmt.as_deref() == Some("nut")
        || (job.input_fmt.is_none() && head[..n].starts_with(b"nut/multimedia container\0"))
    {
        job.access.format("nut")?;
        return Ok((nut::pcm::open(file)?, false));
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
    if fmt == "mp3" && job.map_metadata != Some(false) {
        timing.mp3_tags = id3::read(&head[..n]);
    }
    if !matches!(fmt, "mov" | "mp4")
        && job.input_seek
        && (job.seek_flags != 0 || job.noaccurate_seek)
    {
        let len = file.metadata()?.len();
        timing.init(fmt, &mut file, &head[..n], len)?;
        if fmt == "flv" && job.noaccurate_seek {
            timing.locate_flv(&mut file, &head[..n], len, job.start)?;
        }
    }
    if fmt == "caf"
        && n >= 52
        && head.starts_with(b"caff")
        && (&head[28..32] == b"opus"
            || (job.audio.as_deref() == Some("copy")
                && matches!(&head[28..32], b"ima4" | b"ilbc" | b"lpcm")
                && job
                    .output_fmt
                    .as_deref()
                    .and_then(checksum::Kind::parse)
                    .is_some()))
    {
        let len = file.metadata()?.len();
        let (mut reader, _) = crate::probe::CafReader::open(file, &head[..n], len)?;
        if job.audio.as_deref() != Some("copy") {
            reader.fit_opus_header()?;
        }
        reader.copy_side_data =
            job.audio.as_deref() == Some("copy") && job.output_fmt.as_deref() == Some("framecrc");
        return Ok((Box::new(reader), false));
    }
    if fmt == "ogg" && job.audio.as_deref() == Some("copy") {
        let len = file.metadata()?.len();
        if let Ok(Some(layout)) = crate::avformat::ogg::Layout::scan(&mut file, len, &head[..n]) {
            *ogg_chain = Some(layout.chain_schedule());
            return Ok((
                Box::new(
                    crate::avformat::ogg::Reader::new(file, layout)
                        .for_framecrc(job.output_fmt.as_deref() == Some("framecrc")),
                ),
                false,
            ));
        }
    }
    if matches!(fmt, "webm" | "matroska") {
        *periods = webm::periods(&head[..n]);
        timing.mkv_time_base = webm::packets::time_base(&head[..n]);
    }
    let mp4 = matches!(fmt, "mp4" | "mov");
    if mp4 {
        let len = file.metadata()?.len();
        *stsd_tracks = crate::avformat::mp4_stsd_tracks(&mut file, len, &job.access)?;
        if !job.no_audio
            && (job.audio.as_deref() != Some("copy")
                || job.audio_bsf.as_deref().is_some_and(trim::handles))
        {
            let len = file.metadata()?.len();
            timing.init(fmt, &mut file, &head[..n], len)?;
        }
    }
    // 对会把整个输入读入内存的容器实行额外限制。MP4 和 MKV 使用可寻址索引。
    if !matches!(
        fmt,
        "mp4" | "mov" | "matroska" | "webm" | "yuv4mpegpipe" | "mp3"
    ) && file.metadata()?.len() > (limits::memory_bytes() / 4) as u64
    {
        return Err(format!("{fmt} 输入超过缓冲预算").into());
    }
    #[cfg(target_os = "linux")]
    if mp4 && matches!(job.video.as_deref(), Some("libx264" | "h264")) && cache::large(&file) {
        let input = BufReader::new(cache::Reader::new(file)?);
        let demux = reg.open_demuxer_seekable(fmt, Box::new(input))?;
        return Ok((inputs::framed(fmt, demux), true));
    }
    if fmt == "mp3"
        && !job.xerror
        && job.audio.as_deref() != Some("copy")
        && job.start == 0.0
        && let extra = crate::audio::mp3_tail(&mut file)?
        && extra != 0
    {
        let source = file.chain(io::repeat(0).take(extra as u64));
        return Ok((
            reg.open_demuxer(fmt, Box::new(BufReader::new(source)))?,
            false,
        ));
    }
    let demux = reg.open_demuxer_seekable(fmt, Box::new(BufReader::new(file)))?;
    if fmt == "wav" {
        return Ok((afgraph::wave(demux, job.input_max_size), false));
    }
    if fmt == "yuv4mpegpipe" {
        return Ok((inputs::y4m(demux, &head[..n])?, false));
    }
    let demux = if fmt == "matroska" && !job.no_audio {
        wavpack::matroska(demux, &head[..n], job)?
    } else {
        demux
    };
    Ok((inputs::framed(fmt, demux), mp4))
}

fn sync_multi_stsd_sps(stream: &mut Stream) {
    match stream.codec_id {
        CodecId::H264 if stream.extradata.first() == Some(&1) => {
            if let Some(avcc) = rff_format::avc::parse_avcc(&stream.extradata) {
                if let Ok(Some(desc)) = crate::video::avc::inspect(&avcc.headers_annexb) {
                    (stream.width, stream.height) = desc.size;
                    stream.pixel_format = Some(desc.format);
                }
                let saved_sar = stream.pixel_aspect;
                let _ =
                    crate::avformat::decoder::avc_sequence_with_delay(&avcc.headers_annexb, stream);
                if saved_sar.is_some_and(|(n, d)| n > 0 && d > 0) {
                    stream.pixel_aspect = saved_sar;
                }
            }
        }
        CodecId::Hevc
            if stream.extradata.len() >= 23
                && crate::avformat::decoder::bsf::hevc::is_hvcc(&stream.extradata[..3]) =>
        {
            if let Some(hvcc) = rff_format::hvc::parse_hvcc(&stream.extradata)
                && let Ok(Some((sps, fmt))) =
                    crate::avformat::decoder::check_hevc_sequence(&hvcc.headers_annexb, true)
            {
                (stream.width, stream.height) = sps.output_size();
                stream.pixel_format = Some(fmt);
                if stream.pixel_aspect.is_none_or(|(n, d)| n == 0 || d == 0) {
                    let sar = sps
                        .vui
                        .as_ref()
                        .filter(|v| v.sar_width > 0 && v.sar_height > 0)
                        .map(|v| (u32::from(v.sar_width), u32::from(v.sar_height)))
                        .or_else(|| coded::hevc_vui_sar(&hvcc.headers_annexb));
                    if let Some(sar) = sar {
                        stream.pixel_aspect = Some(sar);
                    }
                }
            }
        }
        _ => {}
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
    audio_shift: i64,
    video_limit: Option<u64>,
    audio_limit: Option<u64>,
    edit: Option<movie::Edit>,
    window: frame_limit::Window,
    superframes: Option<crate::video::vp9::Superframes>,
    annex: Option<Box<coded::AnnexB>>,
    adts_to_asc: bool,
    trim: Option<trim::Chain>,
}

impl Channel {
    #[allow(clippy::too_many_arguments)]
    fn new(
        job: &Job,
        stream: &Stream,
        index: usize,
        fmt: &str,
        demux: &mut dyn Demuxer,
        mut stsd: Option<crate::avformat::StsdSwitch>,
        timing: &Timing,
    ) -> Result<Self> {
        let mut audio_shift = 0;
        let video = stream.media_type == MediaType::Video;
        let subtitle = stream.media_type == MediaType::Subtitle;
        if stream.media_type == MediaType::Audio
            && job
                .audio_decoder
                .is_some_and(|codec| codec != stream.codec_id)
        {
            return Err("指定的音频解码器与输入流不匹配".into());
        }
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
                "f64le" => "pcm_f64le",
                "u8" => "pcm_u8",
                "s8" => "pcm_s8",
                "alaw" => "pcm_alaw",
                "mulaw" | "au" => "pcm_mulaw",
                "s24le" => "pcm_s24le",
                "s32le" => "pcm_s32le",
                f if checksum::Kind::parse(f).is_some() => "pcm_s16le",
                "mp3" => "mp3",
                "flac" => "flac",
                "ogg" | "webm" => "opus",
                _ => "aac",
            })
        };
        let effective_video_bsf = job.video_bsf.as_deref().or(job.generic_bsf.as_deref());
        let superframes = if video {
            if job.video_trim.is_some()
                && (name == "copy" || stream.codec_id != CodecId::Vp9 || job.extra_input.is_some())
            {
                return Err("输入 trim 当前只用于单路 VP9 解码".into());
            }
            if name == "copy" && coded::handles(fmt, stream) {
                // IVF 默认把隐藏帧收进下一个可见的超级帧；其他格式在写包时处理。
                if fmt == "ivf" {
                    let spec = match effective_video_bsf {
                        None | Some("vp9_metadata") => "vp9_superframe",
                        Some(s) => s,
                    };
                    Some(crate::video::vp9::Superframes::new(spec)?)
                } else {
                    None
                }
            } else if let Some(spec) = effective_video_bsf {
                if spec == "null"
                    || trim::handles(spec)
                    || (job.video_bsf.is_none() && spec == "aac_adtstoasc")
                {
                    None
                } else if stream.codec_id != CodecId::Vp9 || name != "copy" {
                    return Err("视频位流滤镜与编码或封装不匹配".into());
                } else {
                    Some(crate::video::vp9::Superframes::new(spec)?)
                }
            } else {
                None
            }
        } else {
            None
        };
        let audio = stream.media_type == MediaType::Audio;
        let adts_to_asc = if audio {
            let spec = job.audio_bsf.as_deref().or(job.generic_bsf.as_deref());
            let explicit = match spec {
                None | Some("null") => false,
                Some("aac_adtstoasc") => {
                    if name != "copy" || stream.codec_id != CodecId::Aac {
                        return Err("音频位流滤镜与编码或封装不匹配".into());
                    }
                    true
                }
                Some(v) if trim::handles(v) => false,
                Some(_) if job.audio_bsf.is_some() => {
                    return Err(CliFailure(-22, "无效或暂不支持的位流滤镜参数").into());
                }
                Some(_) => false,
            };
            let raw_aac_container = matches!(fmt, "mp4" | "mov" | "matroska" | "webm" | "flv");
            name == "copy"
                && stream.codec_id == CodecId::Aac
                && (explicit || (raw_aac_container && timing.format == Some("aac")))
        } else {
            false
        };
        let tb = stream.time_base;
        if tb.num <= 0 || tb.den <= 0 {
            return Err("轨道时间基无效".into());
        }
        let (mode, output) = if name == "copy" {
            if stream.codec_string.as_deref() == Some("Annex B")
                && !coded::handles(fmt, stream)
                && !matches!(fmt, "mp4" | "mov")
                && checksum::Kind::parse(fmt).is_none()
            {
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
            if fmt == "ogg" && stream.codec_id == CodecId::Opus && job.input_seek {
                // Ogg 封装器按完整包保留预卷，并把不完整的开头写入 pre-skip。
                begin = i64::MIN;
            }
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
            if matches!(fmt, "matroska" | "webm")
                && stream.codec_id == CodecId::Vorbis
                && stream.extradata.first() == Some(&2)
            {
                output.extradata = crate::avformat::ogg::vorbis_packed(&stream.extradata)
                    .ok_or("Vorbis 压缩包头无效")?;
            }
            if adts_to_asc
                && output.extradata.is_empty()
                && let Some(hz) = rff_format::aac::exact_frequency_index(output.sample_rate)
                && (1..=7).contains(&output.channels)
            {
                let rate = hz as u8;
                let ch = output.channels as u8;
                output.extradata = vec![(2 << 3) | (rate >> 1), (rate << 7) | (ch << 3)];
            }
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
            if job.input_seek && job.noaccurate_seek {
                return Err("尚不支持视频的非精确定位".into());
            }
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
                stsd.take(),
            )?;
            (Mode::Video(Box::new(v)), o)
        } else {
            let mut opts = job.aopts.clone();
            if job.quiet {
                opts.set("quiet", "1");
            }
            if job.no_auto_convert {
                opts.set("noauto", "1");
            }
            let codec = match name {
                "aac" => CodecId::Aac,
                "flac" => CodecId::Flac,
                "opus" | "libopus" => CodecId::Opus,
                "vorbis" | "libvorbis" => CodecId::Vorbis,
                "mp3" | "libmp3lame" => CodecId::Mp3,
                "pcm_alaw" => CodecId::PcmAlaw,
                "pcm_mulaw" => CodecId::PcmMulaw,
                "pcm_s16le" | "pcm_f32le" | "pcm_f64le" | "pcm_s24le" | "pcm_s32le" | "pcm_u8"
                | "pcm_s8" => {
                    opts.set(
                        "sample_fmt",
                        match name {
                            "pcm_f32le" => "flt",
                            "pcm_f64le" => "dbl",
                            "pcm_s8" | "pcm_u8" => "u8",
                            "pcm_s24le" => "s24",
                            "pcm_s32le" => "s32",
                            _ => "s16",
                        },
                    );
                    CodecId::Pcm
                }
                _ if matches!(fmt, "nut" | "au")
                    && let Some(spec) = nut::pcm::Spec::parse(name) =>
                {
                    opts.set("sample_fmt", spec.sample_fmt());
                    CodecId::Pcm
                }
                _ => return Err(format!("不支持音频编码器 {name}").into()),
            };
            let mut window = if stream.codec_id == CodecId::Mp3 && extension(&job.input) == "mp3" {
                crate::audio::mp3_window(&job.input, (job.start, job.end))
            } else {
                (job.start, job.end)
            };
            let shift = timing.adjust(job, stream, &mut window)?;
            let (mut a, mut o) =
                Audio::new(stream, index, codec, &opts, job.rate, job.channels, window)?;
            a.seek_packet_clock = job.input_seek && (job.seek_flags != 0 || job.noaccurate_seek);
            audio_shift =
                (shift as f64 / stream.sample_rate as f64 / o.time_base.as_f64()).round() as i64;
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
            audio_shift,
            superframes,
            annex: if name == "copy" && video {
                coded::Syntax::from_format(fmt)
                    .map(|syntax| {
                        coded::AnnexB::new(syntax, job, stream, stsd.take()).map(Box::new)
                    })
                    .transpose()?
            } else {
                None
            },
            adts_to_asc,
            trim: trim::Chain::new(
                job,
                stream,
                name == "copy",
                fmt,
                timing.copy_padding(stream.index),
            )?,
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
                if *video
                    && *first
                    && (*shift > 0 || output_start.is_some())
                    && !p.flags.keyframe
                    && !coded::ivf::key(&self.output, &p.data)
                {
                    return Ok(());
                }
                *first = false;
                let mut p = p.clone();
                p.pts = p.pts.map(|n| n.saturating_sub(*shift));
                p.dts = p.dts.map(|n| n.saturating_sub(*shift));
                p.stream_index = self.output.index;
                // 输入包的时间戳始终在轨道时间基中，部分解复用器会保留默认毫秒标签。
                p.time_base = self.output.time_base;
                if let Some(filter) = &mut self.annex
                    && !filter.process(&mut p)?
                {
                    return Ok(());
                }
                if self.adts_to_asc
                    && p.data.len() >= 7
                    && p.data[0] == 0xff
                    && p.data[1] & 0xf0 == 0xf0
                {
                    let (offset, _) = crate::avformat::decoder::bsf::adts_to_asc(&p.data)
                        .map_err(|_| Error::invalid("无效的 ADTS 帧头"))?;
                    p.data.drain(..offset);
                }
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
        if self.audio_shift != 0 {
            packet.pts = packet.pts.map(|v| v.saturating_add(self.audio_shift));
            packet.dts = packet.dts.map(|v| v.saturating_add(self.audio_shift));
        }
        if let Some(filter) = &mut self.trim {
            if !filter.apply(&mut packet)? {
                self.copy_done |= filter.ended();
                return Ok(());
            }
            for p in filter.take_preroll() {
                if mux.full() {
                    return Ok(());
                }
                mux.write_packet(p)?;
                self.written += 1;
            }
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
// PCM 内部按无符号八位存储，写入有符号裸流时只翻转符号位。
struct SignedBytes(Box<dyn Write + Send>);
impl Write for SignedBytes {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let mut temp = [0; 4096];
        let n = buf.len().min(temp.len());
        for (t, b) in temp.iter_mut().zip(buf) {
            *t = b ^ 128;
        }
        self.0.write(&temp[..n])
    }
    fn flush(&mut self) -> io::Result<()> {
        self.0.flush()
    }
}

struct Elementary {
    writer: Box<dyn Write + Send>,
    adts: bool,
    wave: Option<(bool, bool)>,
    codec: CodecId,
    pcm: rff_core::SampleFormat,
    stream: Option<Stream>,
}
impl Muxer for Elementary {
    fn write_header(&mut self, streams: &[Stream]) -> rff_core::Result<()> {
        match streams {
            [s] if (self.adts && s.codec_id == CodecId::Aac)
                || (!self.adts
                    && s.codec_id == self.codec
                    && (self.wave.is_some()
                        || s.codec_id != CodecId::Pcm
                        || s.sample_format == Some(self.pcm))) =>
            {
                if let Some((exact, seekable)) = self.wave {
                    mux::wave_header(&mut self.writer, s, exact, seekable)?;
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
                // 仅 Opus 的整段预卷使用哨兵。AAC 负时间戳指向真实的首个预热包。
                Mode::Copy {
                    begin: i64::MIN, ..
                } if s.codec_id == CodecId::Opus => lookup(0),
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
    let md5 = checksum::Md5Writer::open(&mut job);
    job.access.start(&job.input, job.input_fmt.as_deref())?;
    if avi_raw::accepts(&job)? {
        return avi_raw::execute(&mut job, md5);
    }
    if job.chroma_center {
        return Err("该输入输出组合尚未支持指定色度采样位置".into());
    }
    if y4m::writing(&job) {
        return y4m::write(job);
    }
    if sequence::writing(&job) {
        return sequence::write(job);
    }
    if job.vopts.get("compression").is_some() || job.vopts.get("qscale").is_some() {
        return Err("该编码器不支持指定的压缩参数".into());
    }
    if scc::detect(&job)? {
        return scc::execute(&job, md5);
    }
    if subtitles::detect(&job)? {
        return subtitles::execute(&job, md5);
    }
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
        "nut" => "nut",
        "au" => "au",
        f if coded::elementary::Format::parse(f).is_some()
            && job.video.as_deref() == Some("copy") =>
        {
            f
        }
        "h264" | "264" => "h264",
        "hevc" | "h265" | "265" => "hevc",
        "vvc" | "h266" | "266" => "vvc",
        "rawvideo" if job.video.as_deref() == Some("copy") => "rawvideo",
        f if checksum::Kind::parse(f).is_some() => f,
        "s16le" => "s16le",
        "u8" => "u8",
        "s8" => "s8",
        "alaw" => "alaw",
        "mulaw" => "mulaw",
        "s24le" => "s24le",
        "s32le" => "s32le",
        "f32le" => "f32le",
        "f64le" => "f64le",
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
    if job.audio_graph.is_some() {
        return afgraph::run(job, fmt, md5);
    }
    if job.audio_mix.is_some() {
        return amix::run(job, fmt);
    }
    if matches!(
        fmt,
        "jpeg"
            | "png"
            | "webp"
            | "gif"
            | "avif"
            | "ivf"
            | "mjpeg"
            | "yuv4mpegpipe"
            | "rawvideo"
            | "h264"
            | "hevc"
            | "vvc"
            | "apv"
            | "lcevc"
            | "mpeg2video"
    ) {
        job.no_audio = true;
        if matches!(fmt, "jpeg" | "png" | "webp" | "avif") && job.max_frames.is_none() {
            job.max_frames = Some(1)
        }
    }
    let audio_only = matches!(
        fmt,
        "wav"
            | "au"
            | "mp3"
            | "adts"
            | "s16le"
            | "s24le"
            | "s32le"
            | "f32le"
            | "f64le"
            | "u8"
            | "s8"
            | "alaw"
            | "mulaw"
            | "flac"
            | "aiff"
            | "caf"
            | "ogg"
    ) || matches!(ext.as_str(), "m4a" | "mka");
    let mut periods = vec![];
    let mut timing = Timing::default();
    let mut stsd_tracks = vec![];
    let mut ogg_chain = None;
    let image = still::detect(&job);
    if image != Some("exr_pipe") && job.exr_layer.is_some() {
        return Err("-layer 仅适用于 EXR 输入".into());
    }
    let mut used_pixels = false;
    let (mut demux, mut mp4) = if remote::enabled() {
        if job.output != Path::new("pipe:1")
            || job.output_fmt.as_deref() != Some("mp4")
            || job.input_fmt.is_some()
            || job.faststart
            || job.progress.is_some()
            || job.extra_input.is_some()
            || job.input_seek
            || job.complex.is_some()
            || md5.is_some()
        {
            return Err("分段输入需要单路管道和可回填的 MP4 输出".into());
        }
        let (mut reader, format) = remote::Remote::open(&job.input, &job.access, &reg)?;
        let len = reader.len();
        let mp4 = matches!(format.name, "mov" | "mp4");
        if mp4 {
            stsd_tracks = crate::avformat::mp4_stsd_tracks(&mut reader, len, &job.access)?;
            if !job.no_audio && job.audio.as_deref() != Some("copy") {
                timing.init_mp4(&mut reader, len)?;
            }
        } else if matches!(format.name, "matroska" | "webm") {
            periods = webm::periods(reader.header());
            timing.mkv_time_base = webm::packets::time_base(reader.header());
        }
        let y4m = (format.name == "yuv4mpegpipe").then(|| reader.header().to_vec());
        let source = reg.open_demuxer_seekable(format.name, Box::new(reader))?;
        let demux = if let Some(head) = y4m {
            inputs::y4m(source, &head)?
        } else {
            inputs::framed(format.name, source)
        };
        (demux, mp4)
    } else if png::accepts(&job, fmt) {
        png::open(&mut job, fmt)?
    } else if sequence::reading(&job) {
        sequence::open(&mut job, fmt)?
    } else if let Some(image) = image {
        still::open(&mut job, fmt, image)?
    } else if pixels::accepts(&job, fmt) {
        used_pixels = true;
        pixels::open(&mut job, fmt)?
    } else if job.raw.pgmyuv
        || (job.raw.layout.is_some() && job.raw.format.is_none())
        || job.pixel_opts
    {
        return Err("暂不支持该输入输出组合的像素参数".into());
    } else if job.input_fmt.as_deref() == Some("lavfi") {
        sine::open(&mut job)?
    } else {
        input_probed(
            &reg,
            &job,
            &mut periods,
            &mut timing,
            &mut stsd_tracks,
            &mut ogg_chain,
        )?
    };
    let mut streams = demux.read_header()?;
    job.access.header(&streams)?;
    let mut mkv_clocks = Vec::new();
    if timing.mkv_time_base.is_some() && job.extra_input.is_none() {
        for s in &mut streams {
            let copy = match s.media_type {
                MediaType::Video => job.video.as_deref() == Some("copy"),
                MediaType::Audio => job.audio.as_deref() == Some("copy"),
                _ => false,
            };
            mkv_clocks.push(copy.then(|| {
                webm::packets::Clock::new(
                    s,
                    timing.mkv_time_base,
                    checksum::Kind::parse(fmt).is_some(),
                )
            }));
        }
    }
    // 对齐上游 mov_read_header：多 stsd 输入首样本引用非首条目时同步更新流 extradata；
    // 解码多 stsd 的 H.264/HEVC 时以首样本有效 SPS 的尺寸和 SAR 为准，避免容器头旧尺寸覆盖。
    if mp4 && !stsd_tracks.is_empty() {
        let decode_video = job.video.as_deref() != Some("copy");
        for stream in &mut streams {
            if let Some(stsd) = stsd_tracks.get(stream.index)
                && stsd.is_multi()
            {
                let first_idx = stsd.index_for_sample(0);
                if first_idx > 0
                    && let Some(extra) = stsd.extradata_for_index(first_idx)
                {
                    stream.extradata = extra.to_vec();
                }
                if decode_video {
                    sync_multi_stsd_sps(stream);
                }
            }
        }
    }
    if mp4
        && !job.no_audio
        && (job.audio.as_deref() != Some("copy")
            || job.audio_bsf.as_deref().is_some_and(trim::handles))
        && let Some(index) = demux.sample_index()
    {
        for stream in &mut streams {
            crate::audio::aac_parameters(stream);
        }
        if let Some(stream) = streams.iter_mut().find(|s| s.codec_id == CodecId::Aac) {
            crate::audio::implicit_sbr(stream, index);
        }
        timing.select_aac(&streams, index);
    }
    // OpusHead 只记录送入编码器前的采样率，解码及 pre-skip 始终使用 48 kHz 时钟。
    let mut opus_rates = Vec::new();
    if !job.no_audio && job.audio.as_deref() != Some("copy") {
        for stream in &mut streams {
            if stream.codec_id == CodecId::Opus && stream.extradata.starts_with(b"OpusHead") {
                if stream.sample_rate != 0 && stream.sample_rate != 48000 {
                    opus_rates.push((stream.index, stream.sample_rate));
                }
                stream.sample_rate = 48000;
            }
        }
    }
    if timing.format == Some("matroska") && !job.no_audio && job.audio.as_deref() != Some("copy") {
        if let Some(index) = demux.sample_index() {
            if job.noaccurate_seek {
                timing.locate_mkv(&streams, index, job.start);
            }
        } else {
            // 畸形或不可寻址的输入只尝试扫描一次，不能逐包重建整份索引。
            timing.format = None;
        }
    } else if timing.format == Some("matroska") {
        timing.format = None;
    }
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
    let mut metadata = demux.metadata().cloned().unwrap_or_default();
    for (key, value) in std::mem::take(&mut timing.mp3_tags) {
        if job.audio.as_deref() == Some("copy") || job.id3.retain(&key) {
            metadata.set(key, value);
        }
    }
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
        let stsd = stsd_tracks.get(src).cloned();
        channels.push(Channel::new(
            &job,
            &streams[src],
            channels.len(),
            fmt,
            &mut *demux,
            stsd,
            &timing,
        )?);
    }
    if channels.is_empty() {
        return Err("剪切范围内没有可写样本".into());
    }
    let allow_dct_decode = channels.iter().all(|c| match c.mode {
        Mode::Copy { .. } => true,
        Mode::Video(_) => {
            c.output.codec_id == CodecId::RawVideo
                && matches!(
                    streams[c.source].codec_id,
                    CodecId::H264 | CodecId::Hevc | CodecId::Vp9
                )
        }
        // 视频用的 -idct/-dct 不影响音频编码，允许复用同一组全局参数。
        Mode::Audio(_) => true,
    });
    if job.dct_opts && !used_pixels && !allow_dct_decode {
        return Err("暂不支持该输入输出组合的像素参数".into());
    }
    if let Some(spec) = job.generic_bsf.as_deref()
        && spec != "null"
        && !channels
            .iter()
            .any(|c| c.output.media_type == MediaType::Video || c.adts_to_asc || c.trim.is_some())
    {
        return Err(CliFailure(-22, "无效或暂不支持的位流滤镜参数").into());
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
            .map(|s| {
                if s.codec_id == CodecId::Opus {
                    // 只按 MP4 的 stts 最后一个包判断裁剪，保留其原生时间基。
                    let last =
                        index.sample_info(s.index, index.sample_count(s.index).checked_sub(1)?)?;
                    return Some((last.pts, last.duration));
                }
                movie::tail(index, s)
            })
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
    let need_raw_h264 = fmt == "h264"
        && channels
            .iter()
            .any(|c| c.output.extradata.first() == Some(&1));
    let need_raw_hevc = fmt == "hevc"
        && channels.iter().any(|c| {
            c.output.extradata.len() >= 23
                && crate::avformat::decoder::bsf::hevc::is_hvcc(&c.output.extradata[..3])
        });
    let need_raw_decode = channels
        .iter()
        .any(|c| matches!(&c.mode, Mode::Video(v) if v.needs_raw_samples()));
    // MOV 中的校验输出保留长度前缀和容器外带的参数集。解码和 Annex B 输出仍使用各自的转换。
    let copy_samples = mp4
        && checksum::Kind::parse(fmt).is_some()
        && channels.iter().any(|ch| {
            matches!(ch.mode, Mode::Copy { video: true, .. })
                && matches!(ch.output.codec_id, CodecId::H264 | CodecId::Hevc)
        });
    if (copy_samples
        || ((need_raw_h264 || need_raw_hevc) && job.video.as_deref() == Some("copy"))
        || need_raw_decode)
        && !demux.set_raw_samples(true)
    {
        return Err("无法取得原始 AVC/HEVC 样本".into());
    }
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
    if md5.is_some() && (network || matches!(fmt, "null" | "hls" | "dash")) {
        return Err("md5 协议需要单个本地文件或标准输出".into());
    }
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
    if fmt != "mp3" && job.id3.explicit() {
        return Err("ID3v2 输出选项仅支持 MP3".into());
    }
    if job.id3.no_xing && job.audio.as_deref() != Some("copy") {
        return Err("仅 MP3 流复制支持关闭 Xing 帧".into());
    }
    if job.aopts.get("compression_level").is_some()
        && !channels
            .iter()
            .any(|ch| ch.output.codec_id == CodecId::Flac && matches!(ch.mode, Mode::Audio(_)))
    {
        return Err("压缩级别仅支持 FLAC 编码".into());
    }
    let sink = || -> Result<rff_format::Output> {
        Ok(match (&md5, &staging) {
            (Some(hash), _) => meter.sink(hash.clone()),
            (_, Some((_, file))) => meter.sink(file.try_clone()?),
            _ => meter.sink(io::stdout()),
        })
    };
    // -fs 计入 WAV 的 LIST/INFO、扩展格式等头部字节，使用与管道相同的布局。
    let au_file = fmt == "au" && md5.is_none();
    let wave_file = fmt == "wav"
        && md5.is_none()
        && !pipe
        && channels.len() == 1
        && matches!(
            channels[0].output.codec_id,
            CodecId::Pcm | CodecId::PcmAlaw | CodecId::PcmMulaw
        )
        && (job.file_size.is_some()
            || channels[0].output.sample_format != Some(rff_core::SampleFormat::S16));
    let ogg_copy = fmt == "ogg"
        && channels.len() == 1
        && matches!(
            channels[0].output.codec_id,
            CodecId::Opus | CodecId::Flac | CodecId::Vorbis
        )
        && job.audio.as_deref() == Some("copy");
    if job.start_preroll.is_some() && !(ogg_copy && channels[0].output.codec_id == CodecId::Opus) {
        return Err("起始预卷当前仅支持 Ogg Opus 流复制".into());
    }
    if job.output_ts_offset.is_some() && !ogg_copy {
        return Err("输出时间戳偏移当前仅支持单路 Ogg 音频流复制".into());
    }
    if !ogg_copy && (job.page_duration.is_some() || job.serial_offset.is_some()) {
        return Err("当前 Ogg 分页选项仅支持单路 Ogg 音频流复制".into());
    }
    let effective_video_bsf = job.video_bsf.as_deref().or(job.generic_bsf.as_deref());
    let mut mux: Box<dyn Muxer> = if ogg_copy {
        let writer = if network {
            meter.sink(rff_io::create(label)?)
        } else {
            sink()?
        };
        Box::new(crate::avformat::ogg::Writer::new(writer, &job, &metadata).with_chain(ogg_chain))
    } else if fmt == "null" {
        Box::new(mux::Null)
    } else if let Some(format) = coded::elementary::Format::parse(fmt) {
        Box::new(coded::elementary::Writer::new(
            sink()?,
            format,
            effective_video_bsf,
        )?)
    } else if let Some(syntax) = coded::Syntax::from_format(fmt) {
        Box::new(coded::Raw(sink()?, syntax))
    } else if fmt == "rawvideo"
        && job.video.as_deref() == Some("copy")
        && channels.iter().any(|c| coded::handles(fmt, &c.output))
    {
        Box::new(coded::ivf::Av1::new(sink()?, effective_video_bsf)?)
    } else if fmt == "ivf"
        && job.video.as_deref() == Some("copy")
        && channels.iter().any(|c| coded::handles(fmt, &c.output))
    {
        let destination = match (&staging, &md5) {
            (Some((_, f)), None) => coded::ivf::Destination::File(meter.file(f)?),
            _ => coded::ivf::Destination::Stream(sink()?),
        };
        Box::new(coded::ivf::Vp9::new(
            destination,
            effective_video_bsf == Some("vp9_metadata"),
        ))
    } else if fmt == "au" {
        if job.audio.as_deref().is_some_and(|name| {
            !matches!(
                name,
                "pcm_s8"
                    | "pcm_s16be"
                    | "pcm_s24be"
                    | "pcm_s32be"
                    | "pcm_f32be"
                    | "pcm_f64be"
                    | "pcm_mulaw"
                    | "pcm_alaw"
            )
        }) {
            return Err("AU 仅支持大端 PCM 或 G.711 编码".into());
        }
        Box::new(au::Writer::new(sink()?))
    } else if fmt == "nut" {
        Box::new(nut::Writer::new(sink()?, &job)?)
    } else if let Some(kind) = checksum::Kind::parse(fmt) {
        let writer = sink()?;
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
    } else if matches!(
        fmt,
        "adts" | "s16le" | "s24le" | "s32le" | "f32le" | "f64le" | "s8" | "u8" | "alaw" | "mulaw"
    ) || (fmt == "wav" && (pipe || md5.is_some()))
        || wave_file
    {
        if (job.audio.as_deref() == Some("pcm_s8") && fmt != "s8")
            || (fmt == "s8" && job.audio.as_ref().is_some_and(|a| a != "pcm_s8"))
        {
            return Err("有符号 8 位裸音频需要 pcm_s8 编码".into());
        }
        let writer = sink()?;
        Box::new(Elementary {
            writer: if fmt == "s8" {
                Box::new(SignedBytes(writer))
            } else {
                writer
            },
            adts: fmt == "adts",
            wave: (fmt == "wav").then_some((job.bitexact, wave_file)),
            codec: match fmt {
                "alaw" => CodecId::PcmAlaw,
                "mulaw" => CodecId::PcmMulaw,
                "wav"
                    if channels.len() == 1
                        && matches!(
                            channels[0].output.codec_id,
                            CodecId::PcmAlaw | CodecId::PcmMulaw
                        ) =>
                {
                    channels[0].output.codec_id
                }
                _ => CodecId::Pcm,
            },
            pcm: match fmt {
                "s8" | "u8" => rff_core::SampleFormat::U8,
                "s24le" => rff_core::SampleFormat::S24,
                "s32le" => rff_core::SampleFormat::S32,
                "f32le" => rff_core::SampleFormat::F32,
                "f64le" => rff_core::SampleFormat::F64,
                _ => rff_core::SampleFormat::S16,
            },
            stream: None,
        })
    } else if pipe && fmt == "mp4" && remote::enabled() {
        reg.open_muxer_seekable(fmt, meter.seekable(remote::Remote::default())?)?
    } else if let Some((_, file)) = &staging
        && md5.is_none()
    {
        let mut output = meter.file(file)?;
        if fmt == "mp3" {
            id3::write(&mut output, &job, &metadata)?;
        }
        reg.open_muxer_seekable(fmt, output)?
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
        let mut output = sink()?;
        if fmt == "mp3" {
            id3::write(&mut output, &job, &metadata)?;
        }
        reg.open_muxer(fmt, output)?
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
    let mut mux = meter.start(
        mux,
        &job,
        fmt,
        &channels,
        staging.is_some() && md5.is_none(),
    );
    let mut last_report = std::time::Instant::now();
    let mut elapsed = 0.;
    let mut vorbis_primer = vec![None; streams.len()];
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
        if let Some(Some(clock)) = mkv_clocks.get_mut(p.stream_index) {
            clock.packet(&streams[p.stream_index], &mut p);
        }
        // Vorbis 的首包仅建立重叠窗。若它本身是终止包且 granule 为零，
        // 此轨合法但解码结果为空。多包或异常截断的输入仍按正常路径检查。
        if streams
            .get(p.stream_index)
            .is_some_and(|s| s.codec_id == CodecId::Vorbis)
        {
            let state = &mut vorbis_primer[p.stream_index];
            *state = Some(state.is_none() && p.flags.end_of_stream && p.end_position == Some(0));
        }
        if timing.format == Some("matroska")
            && let Some(s) = streams.get(p.stream_index)
            && s.codec_id == CodecId::Aac
            && s.sample_rate > 0
            && let Some(index) = demux.sample_index()
        {
            timing.correct_mkv(s, index, &mut p);
        }
        // Matroska 把 DiscardPadding 换算成轨道采样数，需再换算到解码时钟。
        if p.discard_padding > 0
            && let Some((_, rate)) = opus_rates.iter().find(|(id, _)| *id == p.stream_index)
        {
            let hz = u64::from(*rate);
            p.discard_padding =
                ((u64::from(p.discard_padding) * 48000 + hz / 2) / hz).try_into()?;
        }
        if let Some(Some((pts, valid))) = tails.get(p.stream_index)
            && p.pts == Some(*pts)
        {
            p.duration = *valid;
            if *valid > 0
                && streams[p.stream_index].codec_id == CodecId::Opus
                && let Some(samples) = crate::probe::opus_samples(&p.data)
            {
                let tb = streams[p.stream_index].time_base;
                let padding = crate::avformat::audio_seek::opus_tail(tb, *valid, samples);
                p.discard_padding = p.discard_padding.max(padding);
                if fmt == "framecrc" && job.audio.as_deref() == Some("copy") && padding != 0 {
                    trim::set_skip(&mut p, [0, padding]);
                }
            }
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
        let empty_copy = matches!(ch.mode, Mode::Copy { video: true, .. })
            && coded::handles(fmt, &ch.output)
            && (job.video_bsf.is_some() || job.output_seek || job.input_seek);
        let signal_empty = job.input_fmt.as_deref() == Some("lavfi")
            && streams[ch.source].nb_frames == Some(0)
            && checksum::Kind::parse(fmt).is_some();
        // 多轨音效库可能在最后一条轨道的完整头部之后截断。允许已确认无包的空轨道。
        let audio_empty = streams[ch.source].media_type == MediaType::Audio
            && streams[ch.source].nb_frames == Some(0)
            && streams[ch.source].duration == Some(0);
        if ch.written == 0
            && ch.trim.is_none()
            && !raw_empty
            && !full
            && !empty_copy
            && !signal_empty
            && !audio_empty
            && vorbis_primer[ch.source] != Some(true)
        {
            return Err(format!("轨道 {} 在选定时间范围内没有可写数据", ch.source).into());
        }
    }
    mux.write_trailer()?;
    drop(mux);
    if let Some(hash) = md5 {
        match &staging {
            Some((_, file)) => hash.finish(&mut &*file)?,
            None => hash.finish(&mut io::stdout())?,
        }
    }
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
        if au_file {
            au::finish(&file)?;
        }
        if wave_file {
            mux::finish_wave(&file, &channels[0].output, job.bitexact)?;
        }
        temp.publish(&job, file)?;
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
                println!("worker-range-v1");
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
        } else if let Some(err) =
            e.downcast_ref::<io::Error>()
                .or_else(|| match e.downcast_ref::<Error>() {
                    Some(Error::Io(io)) => Some(io),
                    _ => None,
                })
        {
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
                    " D  concat          Virtual concatenation script\n D  lavfi           Audio filter input (sine)\n D  f64le           PCM floating-point 64-bit little-endian"
                )
            }
            let flags = match option {
                "-muxers" => " E",
                "-demuxers" => "D ",
                _ => "DE",
            };
            println!(
                " {flags} rawvideo        Raw video\n {flags} u8              PCM unsigned 8-bit\n {flags} s16le           PCM signed 16-bit little-endian\n {flags} s24le           PCM signed 24-bit little-endian\n {flags} s32le           PCM signed 32-bit little-endian\n {flags} f32le           PCM floating-point 32-bit little-endian"
            );
            if option != "-demuxers" {
                println!(
                    "  E alaw            PCM A-law\n  E mulaw           PCM mu-law\n  E adts            ADTS AAC\n  E null            Discard output\n  E framecrc        Per-packet checksums\n  E framemd5        Per-packet MD5\n  E framehash       Per-packet hashes\n  E streamhash      Per-stream hashes\n  E hash            Whole-stream hash\n  E md5             MD5 checksum\n  E crc             Adler-32 checksum"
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
