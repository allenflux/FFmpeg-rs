// SPDX-License-Identifier: LGPL-2.1-or-later
//! 音频的 C 调用与编解码状态。PCM 包为紧密排列的文件字节，帧为本机字节序。
//! AAC 编码器使用流式模式，只保留计算重叠窗口需要的少量帧。
use super::*;
use crate::convert::layout::{av_channel_layout_check, av_channel_layout_default};
use rff_codec_aac::rusty_aac::{self, AacEncoder, AacEncoderConfig};

const AAC: i32 = 86018;
mod flac;
const FLAC: i32 = 86028;
const MP3: i32 = 86017;
const FLTP: i32 = 8;
const AAC_LEN: i32 = 1024;

const fn entry(name: &'static CStr, id: i32, capabilities: i32) -> Codec {
    Codec {
        name: name.as_ptr(),
        long_name: name.as_ptr(),
        id,
        media_type: 1,
        capabilities,
        max_lowres: 0,
        skip_frame_fill_param: false,
        priv_class: ptr::null(),
        profiles: catalog::profiles(id),
        wrapper_name: ptr::null(),
    }
}

// 编码和解码描述符的地址分别作为 C ABI 里的不透明身份，不向上层暴露 Rust 枚举。
macro_rules! pcm_codecs {
    ($($n:literal => $id:literal),* $(,)?) => {
        static ENCODERS: &[Codec]=&[entry(c"aac",AAC,32|64),entry(c"flac",FLAC,64),$(entry($n,$id,1<<16),)*];
        static DECODERS: &[Codec]=&[entry(c"aac",AAC,0),$(entry($n,$id,0),)*
            entry(c"mp3float",MP3,0),entry(c"mp2float",86016,0),entry(c"mp1float",86058,0),
            entry(c"opus",86076,0),entry(c"vorbis",86021,0),entry(c"flac",86028,0)];
    }
}
pcm_codecs! {
    c"pcm_u8"=>65541, c"pcm_s8"=>65540,
    c"pcm_s16le"=>65536,c"pcm_s16be"=>65537,
    c"pcm_s24le"=>65548,c"pcm_s24be"=>65549,
    c"pcm_s32le"=>65544,c"pcm_s32be"=>65545,
    c"pcm_f32le"=>65557,c"pcm_f64le"=>65559,
}

fn list(encode: bool) -> &'static [Codec] {
    if encode { ENCODERS } else { DECODERS }
}
pub(super) fn entries() -> impl Iterator<Item = *const c_void> {
    ENCODERS
        .iter()
        .chain(DECODERS)
        .map(|c| ptr::from_ref(c).cast())
}

pub(super) fn identify(p: *const c_void) -> Option<(bool, i32)> {
    for mode in [true, false] {
        if let Some(c) = list(mode)
            .iter()
            .find(|c| ptr::from_ref(*c).cast::<c_void>() == p)
        {
            return Some((mode, c.id));
        }
    }
    None
}

pub(super) fn by_id(id: i32, encode: bool) -> *const c_void {
    list(encode)
        .iter()
        .find(|c| c.id == id)
        .map_or(ptr::null(), |c| ptr::from_ref(c).cast())
}

pub(super) fn by_name(name: &CStr, encode: bool) -> *const c_void {
    for c in list(encode) {
        // SAFETY: 注册表中的名称和 avcodec_get_name 都返回静态的零结尾字符串。
        if unsafe {
            name == CStr::from_ptr(c.name) || name == CStr::from_ptr(avcodec_get_name(c.id))
        } {
            return ptr::from_ref(c).cast();
        }
    }
    ptr::null()
}

fn formats(id: i32, encode: bool) -> &'static [i32] {
    match id {
        AAC if encode => &[FLTP, 3, 1, 6, -1],
        65540 | 65541 => &[0, -1],
        65536 | 65537 => &[1, -1],
        65544 | 65545 | 65548 | 65549 => &[2, -1],
        65557 => &[3, -1],
        65559 => &[4, -1],
        FLAC if encode => &[1, -1],
        FLAC => &[1, FLTP, -1],
        _ => &[FLTP, -1],
    }
}

pub(super) fn layout(channels: i32, aac: bool) -> ChannelLayout {
    let mut out = ChannelLayout {
        order: 0,
        nb_channels: channels,
        mask: 0,
        opaque: null_mut(),
    };
    if aac && (1..=6).contains(&channels) {
        out.order = 1;
        out.mask = [4, 3, 7, 0x107, 0x37, 0x3f][channels as usize - 1];
    } else if channels > 0 {
        // SAFETY: out 是独立的局部布局，默认初始化不持有动态表。
        unsafe { av_channel_layout_default(&mut out, channels) };
    }
    out
}

pub(super) fn supported(id: i32, encode: bool, kind: i32) -> Result<(*const c_void, i32), i32> {
    let values: &[i32] = match kind {
        2 if id == AAC && encode => &[
            96000, 88200, 64000, 48000, 44100, 32000, 24000, 22050, 16000, 12000, 11025, 8000,
            7350, 0,
        ],
        2 if id == FLAC || pcm_spec(id).is_some() => return Ok((ptr::null(), 0)),
        3 => formats(id, encode),
        _ => return Err(ENOSYS),
    };
    Ok((values.as_ptr().cast(), (values.len() - 1) as i32))
}

// (文件中每样本字节数，内存中每样本字节数，大端序)
fn pcm_spec(id: i32) -> Option<(usize, usize, bool)> {
    Some(match id {
        65540 | 65541 => (1, 1, false),
        65536 | 65537 => (2, 2, id == 65537),
        65544 | 65545 | 65557 => (4, 4, id == 65545),
        65548 | 65549 => (3, 4, id == 65549),
        65559 => (8, 8, false),
        _ => return None,
    })
}

fn pcm(id: i32, bytes: &[u8], encode: bool) -> Result<Vec<u8>, i32> {
    let (wire, native, be) = pcm_spec(id).ok_or(EINVAL)?;
    let (src, dst) = if encode {
        (native, wire)
    } else {
        (wire, native)
    };
    if !bytes.len().is_multiple_of(src) {
        return Err(INVALID);
    }
    let len = (bytes.len() / src).checked_mul(dst).ok_or(ENOMEM)?;
    if len > crate::limits::memory_bytes() / 16 {
        return Err(ENOMEM);
    }
    let mut out = Vec::new();
    out.try_reserve_exact(len).map_err(|_| ENOMEM)?;
    if src == dst && be == cfg!(target_endian = "big") {
        out.extend_from_slice(bytes);
    } else {
        for value in bytes.chunks_exact(src) {
            let mut temp = [0u8; 8];
            let sample = &mut temp[..native];
            if encode {
                sample.copy_from_slice(value);
                if cfg!(target_endian = "big") {
                    sample.reverse();
                }
                let coded = &mut sample[native - wire..];
                if be {
                    coded.reverse();
                }
                out.extend_from_slice(coded);
            } else {
                let coded = &mut sample[native - wire..];
                coded.copy_from_slice(value);
                if be {
                    coded.reverse();
                }
                if cfg!(target_endian = "big") {
                    sample.reverse();
                }
                out.extend_from_slice(sample);
            }
        }
    }
    if id == 65540 {
        out.iter_mut().for_each(|v| *v ^= 128);
    }
    Ok(out)
}

fn ticks(samples: i64, rate: i32, tb: Ratio) -> i64 {
    if tb.num <= 0 || tb.den <= 0 {
        return samples;
    }
    crate::av_rescale(samples, tb.den.into(), i64::from(rate) * i64::from(tb.num))
}

struct Decoded {
    bytes: Vec<u8>,
    samples: usize,
    channels: i32,
    rate: i32,
    format: i32,
    pts: i64,
}

// AV_PKT_DATA_SKIP_SAMPLES 的开头计数可以跨帧延续，末尾计数只作用于当前帧。
// 不能在解码前丢弃预卷包，AAC 需要它来恢复后续帧的重叠窗口。
#[derive(Default)]
struct Trim {
    leading: usize,
    trailing: usize,
    manual: bool,
    discard: bool,
    side: Option<[u8; 10]>,
}

impl Trim {
    unsafe fn update(&mut self, p: &Packet) {
        let mut size = 0;
        // SAFETY: 调用方持有包及其附加数据，拷贝计数后不再保留任何借用。
        let data = unsafe { packet::av_packet_get_side_data(p, 11, &mut size) };
        self.side = None;
        self.trailing = 0;
        self.discard = p.flags & 4 != 0;
        if !data.is_null() && size >= 10 {
            // SAFETY: 长度至少十个字节，按字节读取不要求四字节对齐。
            let side = unsafe { data.cast::<[u8; 10]>().read() };
            self.side = Some(side);
            if !self.manual {
                let [a, b, c, d, e, f, g, h, ..] = side;
                let n = i32::from_le_bytes([a, b, c, d]);
                if n != 0 {
                    self.leading = n.max(0) as usize;
                }
                self.trailing = u32::from_le_bytes([e, f, g, h]) as usize;
            }
        }
    }

    fn end(&self, samples: usize) -> usize {
        if self.trailing > samples {
            samples
        } else {
            samples - self.trailing
        }
    }

    fn advance(&mut self, samples: usize) {
        self.leading = self.leading.saturating_sub(samples);
        self.trailing = 0;
        self.side = None;
    }

    fn attach(&self, f: &mut AvFrame) -> Result<(), i32> {
        if !self.manual {
            return Ok(());
        }
        if self.discard {
            f.flags |= 4;
        }
        if let Some(side) = self.side {
            // SAFETY: 仅操作本次解码新创建的帧，附加数据由帧保留独立副本。
            unsafe {
                let dst = frame_side::av_frame_new_side_data(f, 9, side.len());
                if dst.is_null() {
                    return Err(ENOMEM);
                }
                ptr::copy_nonoverlapping(side.as_ptr(), (*dst).data, side.len());
            }
        }
        Ok(())
    }
}

fn vorbis_extradata_for_rff(extradata: &[u8]) -> Vec<u8> {
    if extradata.first() == Some(&2)
        && let Some(parts) = headers::unpack_vorbis_xiph(extradata)
    {
        let mut packed = Vec::with_capacity(extradata.len() + 12);
        for part in parts {
            packed.extend_from_slice(&(part.len() as u32).to_le_bytes());
            packed.extend_from_slice(part);
        }
        return packed;
    }
    extradata.to_vec()
}

fn build_audio_decoder(
    id: i32,
    rate: i32,
    channels: i32,
    extradata: &[u8],
) -> Result<Box<dyn Decoder>, i32> {
    let kind = from_codec_id(id).ok_or(ENOSYS)?;
    let mut registry = CodecRegistry::new();
    match kind {
        CodecId::Aac => crate::aac::register(&mut registry),
        CodecId::Mp1 | CodecId::Mp2 | CodecId::Mp3 => rff_codec_mp3::register(&mut registry),
        CodecId::Opus => rff_codec_opus::register(&mut registry),
        CodecId::Vorbis => rff_codec_vorbis::register(&mut registry),
        CodecId::Flac => rff_codec_flac::register(&mut registry),
        _ => return Err(ENOSYS),
    }
    if kind == CodecId::Opus
        && extradata.starts_with(b"OpusHead")
        && extradata.get(9).is_some_and(|&n| n > 8)
    {
        return Err(ENOSYS);
    }
    let effective = if kind == CodecId::Vorbis {
        vorbis_extradata_for_rff(extradata)
    } else {
        extradata.to_vec()
    };
    let mut dec = registry.find_decoder(kind).map_err(media_error)?;
    dec.configure(&CodecParams {
        codec_id: kind,
        sample_rate: rate as u32,
        channels: channels as u16,
        extradata: effective,
        ..Default::default()
    })
    .map_err(media_error)?;
    Ok(dec)
}

struct Read {
    id: i32,
    codec: Option<Box<dyn Decoder>>,
    bare_flac: bool,
    pending: Option<Decoded>,
    pending_metadata: Option<Vec<u8>>,
    trim: Trim,
    time: Timing,
    eof: bool,
}

impl Read {
    fn new(c: &CodecContext) -> Result<Self, i32> {
        let id = c.codec_id;
        let bare_flac = id == FLAC && c.extradata_size == 0;
        let codec = if pcm_spec(id).is_some() || bare_flac {
            None
        } else {
            let n = extra_size(c.extradata_size)?;
            let extradata = if n == 0 {
                &[][..]
            } else {
                if c.extradata.is_null() {
                    return Err(EINVAL);
                }
                // SAFETY: 由参数复制接口或调用者提供，解码器在打开时保留独立副本。
                unsafe { std::slice::from_raw_parts(c.extradata, n) }
            };
            Some(build_audio_decoder(
                id,
                c.sample_rate,
                c.ch_layout.nb_channels,
                extradata,
            )?)
        };
        Ok(Self {
            id,
            codec,
            bare_flac,
            pending: None,
            pending_metadata: None,
            trim: Trim {
                manual: c.flags2 & (1 << 29) != 0,
                ..Trim::default()
            },
            time: Timing {
                pts: NOPTS,
                dts: NOPTS,
                duration: 0,
                key: true,
            },
            eof: false,
        })
    }

    fn poll(&mut self) -> Result<(), i32> {
        if self.pending.is_some() {
            return Ok(());
        }
        let Some(codec) = self.codec.as_mut() else {
            return Ok(());
        };
        let a = match codec.receive_frame() {
            Err(Error::Again) => return Ok(()),
            Err(e) => return Err(media_error(e)),
            Ok(Frame::Audio(a)) => a,
            _ => return Err(INVALID),
        };
        if a.samples == 0
            || !(1..=8).contains(&a.channels)
            || !(1..=768000).contains(&a.sample_rate)
        {
            return Err(INVALID);
        }
        let format = match a.format {
            SampleFormat::F32 => FLTP,
            SampleFormat::S16 => 1,
            _ => return Err(ENOSYS),
        };
        let mut bytes = a.planes.into_iter().next().ok_or(INVALID)?;
        let n = a
            .samples
            .checked_mul(usize::from(a.channels) * a.format.bytes_per_sample())
            .ok_or(ENOMEM)?;
        if bytes.len() < n || n > crate::limits::memory_bytes() / 16 {
            return Err(INVALID);
        }
        bytes.truncate(n);
        self.pending = Some(Decoded {
            bytes,
            samples: a.samples,
            channels: a.channels.into(),
            rate: a.sample_rate as i32,
            format,
            pts: a.pts.unwrap_or(self.time.pts),
        });
        Ok(())
    }

    fn ready(&mut self) -> Result<(), i32> {
        loop {
            self.poll()?;
            let Some(a) = self.pending.as_ref() else {
                return Ok(());
            };
            if self.trim.manual
                || (!self.trim.discard && self.trim.leading < self.trim.end(a.samples))
            {
                return Ok(());
            }
            self.trim.advance(a.samples);
            self.pending = None;
        }
    }

    unsafe fn send(&mut self, pkt: Option<&Packet>, rate: i32, ch: i32) -> Result<(), i32> {
        if self.eof {
            return Err(EOF);
        }
        let Some(p) = pkt.filter(|p| p.size != 0 || !p.data.is_null()) else {
            if let Some(codec) = &mut self.codec {
                codec.flush();
            }
            self.eof = true;
            return Ok(());
        };
        if p.size <= 0 || p.data.is_null() {
            return Err(EINVAL);
        }
        self.ready()?;
        if self.pending.is_some() {
            return Err(AGAIN);
        }
        // 压缩包可能展开为多帧，按最坏的正常解压倍率预留内存。
        let limit = match self.id {
            86016 | MP3 | 86058 => crate::limits::memory_bytes() / 2048,
            AAC | 86076 => 65536,
            _ => crate::limits::memory_bytes() / 16,
        };
        if p.size as usize > limit {
            return Err(ENOMEM);
        }
        // SAFETY: 发送过程中输入包至少含 size 个可读字节，附加数据由调用方保持有效。
        let (bytes, new_extra, new_meta) = unsafe {
            let bytes = std::slice::from_raw_parts(p.data, p.size as usize);
            let mut extra_len = 0usize;
            let extra_ptr = packet::av_packet_get_side_data(p, 1, &mut extra_len);
            let new_extra = if !extra_ptr.is_null() && extra_len > 0 {
                if extra_len > crate::limits::memory_bytes() / 16 {
                    return Err(ENOMEM);
                }
                Some(std::slice::from_raw_parts(extra_ptr, extra_len))
            } else {
                None
            };
            let mut meta_len = 0usize;
            let meta_ptr = packet::av_packet_get_side_data(p, 13, &mut meta_len);
            let new_meta = if !meta_ptr.is_null() {
                if meta_len > crate::limits::memory_bytes() / 16 {
                    return Err(ENOMEM);
                }
                Some(std::slice::from_raw_parts(meta_ptr, meta_len).to_vec())
            } else {
                None
            };
            (bytes, new_extra, new_meta)
        };
        if let Some(extra) = new_extra
            && matches!(self.id, 86021 | 86076 | 86028)
        {
            self.codec = Some(build_audio_decoder(self.id, rate, ch, extra)?);
            self.bare_flac = false;
        }
        if let Some(meta) = new_meta {
            self.pending_metadata = Some(meta);
        }
        if self.bare_flac {
            self.pending = Some(flac::decode(bytes, rate, p.pts)?);
        } else if let Some(codec) = &mut self.codec {
            // FLAC 的容器包只允许一个独立帧，避免适配器在一个包内展开整个文件。
            if self.id == 86028
                && (bytes.starts_with(b"fLaC")
                    || bytes
                        .windows(2)
                        .filter(|w| w[0] == 255 && w[1] & 254 == 248)
                        .nth(64)
                        .is_some())
            {
                return Err(INVALID);
            }
            let mut input = rff_core::Packet::from_data(0, bytes.to_vec());
            input.pts = (p.pts != NOPTS).then_some(p.pts);
            input.dts = (p.dts != NOPTS).then_some(p.dts);
            input.duration = p.duration;
            codec.send_packet(&input).map_err(media_error)?;
        } else {
            let stride = pcm_spec(self.id).ok_or(EINVAL)?.0 * ch as usize;
            if stride == 0 || !bytes.len().is_multiple_of(stride) {
                return Err(INVALID);
            }
            self.pending = Some(Decoded {
                bytes: pcm(self.id, bytes, false)?,
                samples: bytes.len() / stride,
                channels: ch,
                rate,
                format: formats(self.id, false)[0],
                pts: p.pts,
            });
        }
        // SAFETY: 此时解码器已接受包，调用方仍持有有效的附加数据。
        unsafe { self.trim.update(p) };
        self.time = Timing {
            pts: p.pts,
            dts: p.dts,
            duration: p.duration,
            key: true,
        };
        Ok(())
    }

    fn receive(&mut self, f: &mut AvFrame, tb: Ratio) -> Result<(), i32> {
        self.ready()?;
        let a = self
            .pending
            .as_ref()
            .ok_or(if self.eof { EOF } else { AGAIN })?;
        let leading = self.trim.leading;
        let end = self.trim.end(a.samples);
        let step = a.bytes.len() / a.samples;
        let bytes = &a.bytes[leading * step..end * step];
        f.nb_samples = a.samples.try_into().map_err(|_| ENOMEM)?;
        f.sample_rate = a.rate;
        f.ch_layout = layout(a.channels, self.id == AAC);
        f.format = a.format;
        f.allocate(0)?;
        self.trim.attach(f)?;
        if let Some(meta) = self.pending_metadata.take()
            && !meta.is_empty()
        {
            // SAFETY: meta 为本次解码复制的打包键值表，目标帧为新建帧且独占可写。
            let status = unsafe {
                packet::av_packet_unpack_dictionary(
                    meta.as_ptr(),
                    meta.len(),
                    (&raw mut f.metadata).cast(),
                )
            };
            if status < 0 {
                return Err(status);
            }
        }
        // SAFETY: ready 已排除整帧丢弃情形。裁剪后的拷贝长度不超过分配的原始样本数。
        unsafe {
            if a.format == FLTP {
                for (i, raw) in bytes
                    .as_chunks::<4>()
                    .0
                    .iter()
                    .take((end - leading) * a.channels as usize)
                    .enumerate()
                {
                    let plane = f.data[i % a.channels as usize];
                    let off = i / a.channels as usize;
                    plane.cast::<f32>().add(off).write(f32::from_le_bytes(*raw));
                }
            } else {
                ptr::copy_nonoverlapping(
                    bytes.as_ptr(),
                    f.data[0],
                    bytes.len().min(f.linesize[0] as usize),
                );
            }
        }
        f.nb_samples = (end - leading) as i32;
        f.flags |= 2;
        f.color_primaries = 0;
        f.color_trc = 0;
        f.colorspace = 0;
        f.pts = a.pts;
        f.pkt_dts = self.time.dts;
        f.duration = self.time.duration;
        if tb.num > 0 && tb.den > 0 {
            let delta = ticks(leading as i64, a.rate, tb);
            if f.pts != NOPTS {
                f.pts = f.pts.saturating_add(delta);
            }
            if f.pkt_dts != NOPTS {
                f.pkt_dts = f.pkt_dts.saturating_add(delta);
            }
            if end < a.samples {
                f.duration = ticks(f.nb_samples.into(), a.rate, tb);
            } else if f.duration >= delta {
                f.duration -= delta;
            }
        }
        f.best_effort_timestamp = if f.pts == NOPTS { f.pkt_dts } else { f.pts };
        let duration = if self.time.duration > 0 {
            self.time.duration
        } else {
            ticks(a.samples as i64, a.rate, tb)
        };
        self.time.pts = if a.pts == NOPTS {
            NOPTS
        } else {
            a.pts.saturating_add(duration)
        };
        self.trim.advance(a.samples);
        self.pending = None;
        Ok(())
    }
}

struct Compressed {
    bytes: Vec<u8>,
    skip: i32,
    discard: i32,
    pts: i64,
    duration: i64,
}

struct Write {
    flac: Option<flac::Encoder>,
    id: i32,
    aac: Option<Box<AacEncoder>>,
    pending: Option<Compressed>,
    // AAC 的第一包为编码器延迟，后续每包对应一个输入帧。仅保留尚未输出的时间戳。
    timing: VecDeque<(i64, i32)>,
    short_frame: bool,
    eof: bool,
}

impl Write {
    fn new(c: &mut CodecContext) -> Result<Self, i32> {
        let id = c.codec_id;
        let n = c.ch_layout.nb_channels;
        if n <= 0
            || c.sample_rate <= 0
            || c.sample_fmt < 0
            || !formats(id, true).contains(&c.sample_fmt)
        {
            return Err(EINVAL);
        }
        if c.time_base.num == 0 {
            c.time_base = Ratio {
                num: 1,
                den: c.sample_rate,
            };
        }
        if c.time_base.num <= 0 || c.time_base.den <= 0 {
            return Err(EINVAL);
        }
        let aac = if id == AAC {
            if n > 6
                || !rff_codec_aac::SAMPLE_RATES.contains(&(c.sample_rate as u32))
                || !matches!(c.profile, -99 | 1)
            {
                return Err(ENOSYS);
            }
            let expected = layout(n, true);
            if c.ch_layout.order == 1
                && c.ch_layout.mask != expected.mask
                && !matches!((n, c.ch_layout.mask), (5, 0x607) | (6, 0x60f))
            {
                return Err(ENOSYS);
            }
            let mut cfg = AacEncoderConfig::default();
            if c.bit_rate < 0 || c.bit_rate > i64::from(c.sample_rate) * i64::from(n) * 6 {
                return Err(EINVAL);
            }
            if c.bit_rate > 0 {
                cfg.bitrate_bps = c.bit_rate as u32;
            } else {
                cfg.bitrate_bps = cfg.bitrate_bps.min(c.sample_rate as u32 * n as u32 * 6);
            }
            c.bit_rate = i64::from(cfg.bitrate_bps);
            let mut codec = Box::new(AacEncoder::new(cfg));
            codec.set_streaming(true);
            let config = rff_format::aac::audio_specific_config(c.sample_rate as u32, n as u16);
            let data = av_mallocz(config.len() + PADDING).cast::<u8>();
            if data.is_null() {
                return Err(ENOMEM);
            }
            // SAFETY: 上下文持有旧配置，成功创建带零填充的独立副本后才释放。
            unsafe {
                ptr::copy_nonoverlapping(config.as_ptr(), data, config.len());
                av_free(c.extradata.cast());
            }
            c.extradata = data;
            c.extradata_size = config.len() as i32;
            c.initial_padding = codec.priming_samples() as i32;
            c.frame_size = AAC_LEN;
            c.profile = 1;
            Some(codec)
        } else {
            None
        };
        Ok(Self {
            flac: if id == FLAC {
                Some(flac::Encoder::new(c)?)
            } else {
                None
            },
            id,
            aac,
            pending: None,
            timing: VecDeque::new(),
            short_frame: false,
            eof: false,
        })
    }

    fn poll(&mut self, rate: i32, tb: Ratio) -> Result<(), i32> {
        if self.pending.is_some() {
            return Ok(());
        }
        let Some(codec) = &mut self.aac else {
            return Ok(());
        };
        let unit = match codec.next_packet() {
            Ok(unit) => unit,
            Err(rusty_aac::Error::Again) => return Ok(()),
            Err(rusty_aac::Error::Eof) => return Err(EOF),
            Err(_) => return Err(INVALID),
        };
        let lead = i64::from(codec.priming_samples()) - unit.pts;
        let (pts, n) = if lead > 0 {
            let &(first, _) = self.timing.front().ok_or(INVALID)?;
            let pts = if first == NOPTS {
                NOPTS
            } else {
                first.saturating_sub(ticks(lead, rate, tb))
            };
            (pts, unit.duration as i32)
        } else {
            self.timing.pop_front().ok_or(INVALID)?
        };
        self.pending = Some(Compressed {
            bytes: unit.data,
            skip: lead.clamp(0, i64::from(AAC_LEN)) as i32,
            discard: AAC_LEN.saturating_sub(n).max(0),
            pts,
            duration: ticks(n.into(), rate, tb),
        });
        Ok(())
    }

    unsafe fn send(&mut self, frame: Option<&AvFrame>, c: &AudioParams) -> Result<(), i32> {
        if self.eof {
            return Err(EOF);
        }
        let Some(f) = frame else {
            if let Some(codec) = &mut self.aac {
                codec.finish();
            }
            self.eof = true;
            return Ok(());
        };
        self.poll(c.rate, c.tb)?;
        if self.pending.is_some() {
            return Err(AGAIN);
        }
        if f.nb_samples <= 0
            || f.format != c.format
            || f.ch_layout.nb_channels != c.layout.nb_channels
            || (f.sample_rate != 0 && f.sample_rate != c.rate)
            || (f.ch_layout.order == 1 && c.layout.order == 1 && f.ch_layout.mask != c.layout.mask)
            || !matches!(f.ch_layout.order, 0 | 1)
            || self.short_frame
        {
            return Err(EINVAL);
        }
        let n = f.nb_samples as usize;
        let ch = c.layout.nb_channels as usize;
        if let Some(codec) = &mut self.flac {
            let size = n.checked_mul(ch * 2).ok_or(ENOMEM)?;
            if n > codec.block
                || f.data[0].is_null()
                || f.linesize[0] < 0
                || (f.linesize[0] as usize) < size
            {
                return Err(EINVAL);
            }
            // SAFETY: 已核对交错 S16 格式、声道数、块长和行距，输入仅在调用内借用。
            let data = unsafe { std::slice::from_raw_parts(f.data[0], size) };
            self.pending = Some(Compressed {
                bytes: codec.packet(data, n, ch)?,
                skip: 0,
                discard: 0,
                pts: f.pts,
                duration: ticks(n as i64, c.rate, c.tb),
            });
            self.short_frame = n < codec.block;
        } else if let Some(codec) = &mut self.aac {
            if f.nb_samples > AAC_LEN || self.timing.len() >= 8 {
                return Err(EINVAL);
            }
            let planar = matches!(f.format, 6 | FLTP);
            let width = if matches!(f.format, 1 | 6) { 2 } else { 4 };
            let rows = if planar { ch } else { 1 };
            let samples = if planar { n } else { n * ch };
            if f.linesize[0] < 0
                || (f.linesize[0] as usize) < samples * width
                || f.data[..rows].iter().any(|p| p.is_null())
            {
                return Err(EINVAL);
            }
            let mut pcm = Vec::new();
            pcm.try_reserve_exact(n * ch).map_err(|_| ENOMEM)?;
            for i in 0..n * ch {
                let (p, offset) = if planar {
                    (f.data[i % ch], i / ch)
                } else {
                    (f.data[0], i)
                };
                // SAFETY: 调用方保证传入帧各平面含声明的样本，外部缓冲不保证本机对齐。
                let value = unsafe {
                    if width == 2 {
                        f32::from(p.cast::<i16>().add(offset).read_unaligned()) / 32768.0
                    } else {
                        p.cast::<f32>().add(offset).read_unaligned()
                    }
                };
                pcm.push(value);
            }
            codec
                .push_pcm(&pcm, ch as u16, c.rate as u32)
                .map_err(|_| INVALID)?;
            self.short_frame = f.nb_samples < AAC_LEN;
            self.timing.push_back((f.pts, f.nb_samples));
        } else {
            let size = n
                .checked_mul(ch * pcm_spec(self.id).ok_or(EINVAL)?.1)
                .ok_or(ENOMEM)?;
            if size > crate::limits::memory_bytes() / 16 {
                return Err(ENOMEM);
            }
            if f.data[0].is_null() || f.linesize[0] < 0 || (f.linesize[0] as usize) < size {
                return Err(EINVAL);
            }
            // SAFETY: 已确认紧密排列的交错 PCM 至少有 size 字节，复制时排除对齐填充。
            let bytes = pcm(
                self.id,
                unsafe { std::slice::from_raw_parts(f.data[0], size) },
                true,
            )?;
            self.pending = Some(Compressed {
                bytes,
                skip: 0,
                discard: 0,
                pts: f.pts,
                duration: ticks(n as i64, c.rate, c.tb),
            });
        }
        Ok(())
    }

    fn receive(&mut self, p: &mut Packet, rate: i32, tb: Ratio) -> Result<(), i32> {
        self.poll(rate, tb)?;
        let pending = self
            .pending
            .as_ref()
            .ok_or(if self.eof { EOF } else { AGAIN })?;
        let n = pending.bytes.len().try_into().map_err(|_| ENOMEM)?;
        // SAFETY: 输出包已清空，成功分配的空间与音频数据长度一致，失败时可继续重试。
        unsafe {
            let ret = av_new_packet(p, n);
            if ret < 0 {
                return Err(ret);
            }
            ptr::copy_nonoverlapping(pending.bytes.as_ptr(), p.data, pending.bytes.len());
        }
        p.pts = pending.pts;
        p.dts = p.pts;
        p.duration = pending.duration;
        p.flags = 1;
        packet::skip_samples(p, pending.skip, pending.discard)?;
        self.pending = None;
        Ok(())
    }
}

struct AudioParams {
    rate: i32,
    format: i32,
    layout: ChannelLayout,
    tb: Ratio,
}

enum Backend {
    Decode(Read),
    Encode(Write),
}
pub(super) struct Session {
    params: AudioParams,
    backend: Backend,
}

impl Session {
    pub(super) fn open(c: &mut CodecContext, encode: bool) -> Result<Self, i32> {
        let channels = c.ch_layout.nb_channels;
        if !(0..=768000).contains(&c.sample_rate)
            || !(0..=8).contains(&channels)
            || !matches!(c.ch_layout.order, 0 | 1)
        {
            return Err(ENOSYS);
        }
        // SAFETY: 上下文内的布局在本次调用中有效，这里只支持无需动态表的布局。
        if channels > 0 && unsafe { av_channel_layout_check(&c.ch_layout) } == 0 {
            return Err(EINVAL);
        }
        if channels > 0 && c.ch_layout.order == 0 {
            c.ch_layout = layout(channels, c.codec_id == AAC);
        }
        if let Some((wire, _, _)) = pcm_spec(c.codec_id) {
            if channels == 0 || c.sample_rate == 0 {
                return Err(EINVAL);
            }
            c.bits_per_coded_sample = 8 * wire as i32;
            c.bits_per_raw_sample = c.bits_per_coded_sample;
            c.block_align = channels * wire as i32;
            c.bit_rate = i64::from(c.block_align) * i64::from(c.sample_rate) * 8;
            c.frame_size = 0;
        }
        let backend = if encode {
            Backend::Encode(Write::new(c)?)
        } else {
            let input = Read::new(c)?;
            if c.sample_rate > 0 && c.time_base.num == 0 {
                c.time_base = Ratio {
                    num: 1,
                    den: c.sample_rate,
                };
            }
            c.sample_fmt = formats(c.codec_id, false)[0];
            if c.codec_id == AAC {
                c.frame_size = AAC_LEN;
            }
            Backend::Decode(input)
        };
        c.thread_count = 1;
        Ok(Self {
            params: AudioParams {
                rate: c.sample_rate,
                format: c.sample_fmt,
                layout: c.ch_layout,
                tb: c.time_base,
            },
            backend,
        })
    }

    pub(super) fn reset(&mut self, old: &Self) {
        if let (Backend::Decode(dec), Backend::Decode(prev)) = (&mut self.backend, &old.backend) {
            dec.trim.leading = prev.trim.leading;
        }
    }

    pub(super) fn decoding(&self) -> bool {
        matches!(self.backend, Backend::Decode(_))
    }

    pub(super) unsafe fn send_packet(&mut self, p: Option<&Packet>) -> Result<(), i32> {
        let Backend::Decode(dec) = &mut self.backend else {
            return Err(EINVAL);
        };
        // SAFETY: 上层发送接口在本次调用内保持输入包有效。
        unsafe { dec.send(p, self.params.rate, self.params.layout.nb_channels) }
    }
    pub(super) fn receive_frame(&mut self, f: &mut AvFrame, tb: Ratio) -> Result<(), i32> {
        let Backend::Decode(dec) = &mut self.backend else {
            return Err(EINVAL);
        };
        dec.receive(f, tb)?;
        // 如果包未改动声道数量，保留调用方指定的原生声道位置。
        if self.params.layout.order == 1
            && f.ch_layout.nb_channels == self.params.layout.nb_channels
        {
            f.ch_layout = self.params.layout;
        }
        Ok(())
    }
    pub(super) unsafe fn send_frame(&mut self, f: Option<&AvFrame>) -> Result<(), i32> {
        let Backend::Encode(enc) = &mut self.backend else {
            return Err(EINVAL);
        };
        // SAFETY: 上层发送接口在本次调用内保持原始音频帧有效。
        unsafe { enc.send(f, &self.params) }
    }
    pub(super) fn receive_packet(&mut self, p: &mut Packet) -> Result<(), i32> {
        let Backend::Encode(enc) = &mut self.backend else {
            return Err(EINVAL);
        };
        enc.receive(p, self.params.rate, self.params.tb)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn pcm_roundtrip_respects_byte_order_and_signedness() {
        let bytes: Vec<u8> = (0..96).map(|n| (n * 57) as u8).collect();
        let mut count = 0;
        for c in ENCODERS.iter().filter(|c| pcm_spec(c.id).is_some()) {
            let decoded = pcm(c.id, &bytes, false).unwrap();
            assert_eq!(pcm(c.id, &decoded, true).unwrap(), bytes);
            count += 1;
        }
        assert_eq!(count, 10);
        assert_eq!(
            pcm(65540, &[0, 127, 128, 255], false).unwrap(),
            [128, 255, 0, 127]
        );
        assert_eq!(
            pcm(65549, &[0xab, 0xcd, 0xef], false).unwrap(),
            0xabcdef00u32.to_ne_bytes()
        );
        assert_eq!(pcm(65548, &[1, 2], false), Err(INVALID));
    }
}
