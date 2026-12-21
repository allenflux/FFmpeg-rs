//! 按包流式计算校验值。每轨只保存摘要、字节计数和时间基，不缓存整段媒体。
use super::{Channel, Job, Mode, Result};
use crate::hashes::{DigestState, adler};
use rff_core::{CodecId, Error, MediaType, Packet, Rational, SampleFormat};
use rff_format::{Muxer, Stream};
use std::io::Write;

// md5: 是协议层摘要，包含容器头和索引。封装器释放写端后才发布结果。
#[derive(Clone, Default)]
pub(super) struct Md5Writer(std::sync::Arc<std::sync::Mutex<md5::Md5>>);

impl Md5Writer {
    pub(super) fn open(job: &mut Job) -> Option<Self> {
        let path = job.output.to_str()?.strip_prefix("md5:")?;
        job.output = if path.is_empty() { "-" } else { path }.into();
        Some(Self::default())
    }
    pub(super) fn finish(self, out: &mut dyn Write) -> Result<()> {
        use md5::Digest;
        let inner = std::sync::Arc::into_inner(self.0).ok_or("摘要写入尚未结束")?;
        let state = inner.into_inner().map_err(|_| "摘要状态异常")?;
        writeln!(out, "{:x}", state.finalize())?;
        Ok(())
    }
}

impl Write for Md5Writer {
    fn write(&mut self, data: &[u8]) -> std::io::Result<usize> {
        use md5::Digest;
        self.0
            .lock()
            .map_err(|_| std::io::Error::other("摘要状态异常"))?
            .update(data);
        Ok(data.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

#[derive(Clone, Copy, Eq, PartialEq)]
pub(super) enum Kind {
    FrameCrc,
    FrameHash,
    StreamHash,
    Hash,
    Crc,
    Raw,
}

impl Kind {
    pub(super) fn parse(fmt: &str) -> Option<Self> {
        Some(match fmt {
            "framecrc" => Self::FrameCrc,
            "framehash" | "framemd5" => Self::FrameHash,
            "streamhash" => Self::StreamHash,
            "hash" | "md5" => Self::Hash,
            "crc" => Self::Crc,
            "rawvideo" => Self::Raw,
            _ => return None,
        })
    }
}

struct Track {
    audio_layout: Option<String>,
    tb: Rational,
    raw: bool,
    opus: bool,
    origin: Option<i64>,
    fallback_duration: i64,
    letter: char,
    size: u64,
    hash: DigestState,
}

pub(super) struct Output {
    writer: Box<dyn Write + Send>,
    kind: Kind,
    exact: bool,
    version: u8,
    hash: DigestState,
    crc: u32,
    tracks: Vec<Track>,
}

// 解码后原始帧的时间基通常是帧周期。流复制和显式多输入时间轴保留各自的时间基。
fn period(channel: &Channel, input: &Stream, job: &Job, declared: Option<Rational>) -> Rational {
    let tb = channel.output.time_base;
    if !matches!(channel.mode, Mode::Video(_))
        || channel.output.codec_id != CodecId::RawVideo
        || job.fps.is_some()
        || job.extra_input.is_some()
    {
        return tb;
    }
    if let Some(period) = declared {
        return period;
    }
    if let (Some(n), Some(d)) = (input.nb_frames, input.duration)
        && n > 0
        && d > 0
        && let Ok(n) = i64::try_from(n)
        && let Some(num) = d.checked_mul(i64::from(tb.num))
        && let Some(den) = n.checked_mul(i64::from(tb.den))
    {
        let gcd = crate::av_gcd(num, den);
        if let (Ok(a), Ok(b)) = (i32::try_from(num / gcd), i32::try_from(den / gcd)) {
            return Rational::new(a, b);
        }
    }
    tb
}

impl Output {
    pub(super) fn new(
        writer: Box<dyn Write + Send>,
        fmt: &str,
        kind: Kind,
        job: &Job,
        inputs: &[Stream],
        channels: &[Channel],
        periods: &[Option<Rational>],
    ) -> Result<Self> {
        if kind == Kind::Raw
            && (channels.len() != 1 || channels[0].output.media_type != MediaType::Video)
        {
            return Err("裸视频输出必须恰有一条视频轨".into());
        }
        let mut out = Self::empty(writer, fmt, kind, job)?;
        out.tracks = channels
            .iter()
            .map(|ch| Track {
                audio_layout: if let Mode::Audio(a) = &ch.mode {
                    a.layout_name()
                } else {
                    None
                },
                tb: period(
                    ch,
                    &inputs[ch.source],
                    job,
                    periods.get(ch.source).copied().flatten(),
                ),
                raw: ch.output.codec_id == CodecId::RawVideo,
                opus: ch.output.codec_id == CodecId::Opus,
                fallback_duration: if ch.output.codec_id == CodecId::Vp9 {
                    periods
                        .get(ch.source)
                        .copied()
                        .flatten()
                        .map_or(0, |period| scale(1, period, ch.output.time_base))
                } else {
                    0
                },
                origin: if channels.len() == 1
                    && job.extra_input.is_none()
                    && job.video_filter.is_empty()
                    && job.video_trim.is_none()
                    && ch.output.codec_id == CodecId::RawVideo
                    && job.start == 0.
                    && inputs[ch.source].codec_string.as_deref() == Some("V_VP9")
                {
                    None
                } else {
                    Some(0)
                },
                letter: if ch.output.media_type == MediaType::Audio {
                    'a'
                } else {
                    'v'
                },
                size: 0,
                hash: out.hash.clone(),
            })
            .collect();
        Ok(out)
    }

    pub(super) fn audio(
        writer: Box<dyn Write + Send>,
        fmt: &str,
        kind: Kind,
        job: &Job,
        streams: &[Stream],
        layouts: &[String],
    ) -> Result<Self> {
        if kind == Kind::Raw || streams.len() != layouts.len() {
            return Err("校验格式和音轨数量不匹配".into());
        }
        let mut out = Self::empty(writer, fmt, kind, job)?;
        out.tracks = streams
            .iter()
            .zip(layouts)
            .map(|(s, layout)| Track {
                audio_layout: Some(layout.clone()),
                tb: s.time_base,
                raw: false,
                opus: s.codec_id == CodecId::Opus,
                fallback_duration: 0,
                origin: Some(0),
                letter: 'a',
                size: 0,
                hash: out.hash.clone(),
            })
            .collect();
        Ok(out)
    }

    fn empty(writer: Box<dyn Write + Send>, fmt: &str, kind: Kind, job: &Job) -> Result<Self> {
        let default = if matches!(fmt, "md5" | "framemd5") {
            "md5"
        } else {
            "sha256"
        };
        let hash =
            DigestState::new(job.hash.as_deref().unwrap_or(default)).ok_or("不支持该摘要算法")?;
        Ok(Self {
            writer,
            kind,
            exact: job.bitexact,
            version: job.format_version.unwrap_or(2),
            hash,
            crc: 1,
            tracks: Vec::new(),
        })
    }
}

fn layout(n: u16) -> String {
    match n {
        1 => "mono",
        2 => "stereo",
        3 => "2.1",
        4 => "4.0",
        5 => "5.0",
        6 => "5.1",
        7 => "6.1",
        8 => "7.1",
        _ => return format!("{n} channels"),
    }
    .into()
}

fn scale(value: i64, src: Rational, dst: Rational) -> i64 {
    let n = i128::from(value) * i128::from(src.num) * i128::from(dst.den);
    let d = i128::from(src.den) * i128::from(dst.num);
    if d <= 0 {
        return value;
    }
    let q = (n + n.signum() * (d / 2)) / d;
    i64::try_from(q).unwrap_or(i64::MIN)
}

impl Muxer for Output {
    fn write_header(&mut self, streams: &[Stream]) -> rff_core::Result<()> {
        let w = &mut self.writer;
        match self.kind {
            Kind::FrameHash | Kind::StreamHash => {
                if self.kind == Kind::StreamHash && self.version == 1 {
                    return Ok(());
                }
                let label = if self.kind == Kind::FrameHash {
                    "frame"
                } else {
                    "stream"
                };
                writeln!(
                    w,
                    "#format: {label} checksums\n#version: {}\n#hash: {}",
                    self.version,
                    self.hash.name()
                )?;
            }
            Kind::FrameCrc => {}
            _ => return Ok(()),
        }
        for (i, s) in streams
            .iter()
            .enumerate()
            .filter(|(_, s)| !s.extradata.is_empty())
        {
            if self.kind == Kind::FrameCrc {
                writeln!(
                    w,
                    "#extradata {i}: {:8}, 0x{:08x}",
                    s.extradata.len(),
                    adler(0, &s.extradata)
                )?;
            } else {
                let mut h = self.hash.clone();
                h.update(&s.extradata);
                writeln!(w, "#extradata {i}, {:31}, {}", s.extradata.len(), h.hex())?;
            }
        }
        if !self.exact {
            writeln!(w, "#software: Lavf63.21.102")?;
        }
        for (i, (s, track)) in streams.iter().zip(&self.tracks).enumerate() {
            let codec = match s.codec_id {
                CodecId::Pcm if s.codec_tag == Some(*b"lpcm") && s.codec_string.is_some() => {
                    s.codec_string.as_deref().unwrap_or("pcm")
                }
                CodecId::Pcm => match s.sample_format {
                    Some(SampleFormat::F32) => "pcm_f32le",
                    Some(SampleFormat::F64) => "pcm_f64le",
                    Some(SampleFormat::U8) => "pcm_u8",
                    Some(SampleFormat::S24) => "pcm_s24le",
                    Some(SampleFormat::S32) => "pcm_s32le",
                    _ => "pcm_s16le",
                },
                CodecId::None if s.codec_tag == Some(*b"rle ") => "qtrle",
                CodecId::None if s.codec_tag == Some(*b"ima4") => "adpcm_ima_qt",
                CodecId::None if s.codec_tag == Some(*b"ilbc") => "ilbc",
                CodecId::Jpeg => "mjpeg",
                other => other.name(),
            };
            let media = if track.letter == 'a' {
                "audio"
            } else {
                "video"
            };
            writeln!(
                w,
                "#tb {i}: {}/{}\n#media_type {i}: {media}\n#codec_id {i}: {codec}",
                track.tb.num, track.tb.den
            )?;
            if track.letter == 'a' {
                writeln!(
                    w,
                    "#sample_rate {i}: {}\n#channel_layout_name {i}: {}",
                    s.sample_rate,
                    track
                        .audio_layout
                        .clone()
                        .unwrap_or_else(|| layout(s.channels))
                )?;
            } else {
                let (a, b) = s.pixel_aspect.unwrap_or((0, 1));
                writeln!(
                    w,
                    "#dimensions {i}: {}x{}\n#sar {i}: {a}/{b}",
                    s.width, s.height
                )?;
            }
        }
        if self.kind == Kind::FrameHash {
            writeln!(w, "#stream#, dts,        pts, duration,     size, hash")?;
        } else if self.kind == Kind::StreamHash {
            writeln!(w, "#stream#, size, hash")?;
        }
        Ok(())
    }
    fn write_packet(&mut self, p: &Packet) -> rff_core::Result<()> {
        let i = p.stream_index;
        let track = self
            .tracks
            .get_mut(i)
            .ok_or_else(|| Error::invalid("校验输出轨号越界"))?;
        let w = &mut self.writer;
        match self.kind {
            Kind::Raw => w.write_all(&p.data)?,
            Kind::Crc => self.crc = adler(self.crc, &p.data),
            Kind::Hash => self.hash.update(&p.data),
            Kind::StreamHash => {
                track.hash.update(&p.data);
                track.size = track
                    .size
                    .checked_add(p.data.len() as u64)
                    .ok_or_else(|| Error::invalid("输出大小溢出"))?;
            }
            Kind::FrameCrc | Kind::FrameHash => {
                let ticks = |v| scale(v, p.time_base, track.tb);
                let origin = *track.origin.get_or_insert(p.pts.or(p.dts).unwrap_or(0));
                let normalize = |t: i64| ticks(t.saturating_sub(origin));
                let pts = p.pts.map(normalize).unwrap_or(i64::MIN);
                let dts = p.dts.map(normalize).unwrap_or(pts);
                let duration = if p.duration <= 0 && track.fallback_duration > 0 {
                    track.fallback_duration
                } else {
                    // strip_fps 会明确清零帧时长，仅在正时长舍入为零时补一刻度。
                    ticks(p.duration).max(i64::from(track.raw && p.duration > 0))
                };
                write!(
                    w,
                    "{i}, {dts:10}, {pts:10}, {duration:8}, {:8}, ",
                    p.data.len()
                )?;
                if self.kind == Kind::FrameCrc {
                    write!(w, "0x{:08x}", adler(0, &p.data))?;
                    if p.additions
                        .last()
                        .is_some_and(|a| a.id == super::trim::DISCARD && a.data.is_empty())
                    {
                        write!(w, ", F=0x{:x}", 4 + u8::from(p.flags.keyframe))?;
                    } else if track.opus && p.flags.end_of_stream {
                        write!(w, ", F=0x{:x}", 32 + u8::from(p.flags.keyframe))?;
                    } else if !track.raw && !p.flags.keyframe {
                        write!(w, ", F=0x0")?;
                    }
                    let side = || {
                        p.additions.iter().filter_map(|s| {
                            let label = match s.id {
                                super::trim::SKIP if s.data.len() == 10 => "Skip Samples",
                                crate::avformat::ogg::STRINGS => "Strings Metadata",
                                crate::avformat::ogg::EXTRA => "New Extradata",
                                _ => return None,
                            };
                            Some((label, &s.data))
                        })
                    };
                    let count = side().count();
                    if count > 0 {
                        write!(w, ", S={count}")?;
                        for (label, data) in side() {
                            write!(w, ", {label}, {:8}, 0x{:08x}", data.len(), adler(0, data))?;
                        }
                    }
                    writeln!(w)?;
                } else {
                    let mut h = self.hash.clone();
                    h.update(&p.data);
                    writeln!(w, "{}", h.hex())?;
                }
            }
        }
        Ok(())
    }
    fn write_trailer(&mut self) -> rff_core::Result<()> {
        let w = &mut self.writer;
        match self.kind {
            Kind::Crc => writeln!(w, "CRC=0x{:08x}", self.crc)?,
            Kind::Hash => writeln!(w, "{}={}", self.hash.name(), self.hash.hex())?,
            Kind::StreamHash => {
                for (i, t) in self.tracks.iter().enumerate() {
                    if self.version == 1 {
                        writeln!(w, "{i},{},{}={}", t.letter, t.hash.name(), t.hash.hex())?;
                    } else {
                        writeln!(w, "{i}, {:11}, {}", t.size, t.hash.hex())?;
                    }
                }
            }
            _ => {}
        }
        w.flush()?;
        Ok(())
    }
}
