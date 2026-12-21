//! 按包转码音频，每次提交后立即取走可用的帧和包，避免攒下整条音轨。
pub(crate) mod adpcm;

use crate::convert::AudioResampler;
use crate::filtergraph::AudioGraph;
use rff_codec::{CodecParams, CodecRegistry, Decoder, Encoder};
use rff_codec_aac::rusty_aac::{self, AacEncoder, AacEncoderConfig};
use rff_codec_mp3::rusty_mp3::{encode::lametag::DECODER_DELAY, header::FrameHeader};
use rff_core::{AudioFrame, CodecId, Dictionary, Error, Frame, Packet, Rational, SampleFormat};
use rff_format::Stream;
use std::io::{Read, Seek, SeekFrom};
use std::path::Path;

// 参考 libavcodec/pcm_tablegen.h，Copyright (c) 2010 Reimar Döffinger。
// 用相邻重构值的中点划分量化区间，精确复现 G.711 在正负边界的舍入。
fn companding_table(codec: CodecId) -> Option<&'static [u8; 16384]> {
    use std::sync::OnceLock;
    static A: OnceLock<[u8; 16384]> = OnceLock::new();
    static MU: OnceLock<[u8; 16384]> = OnceLock::new();
    let (table, mask) = match codec {
        CodecId::PcmAlaw => (&A, 0xd5),
        CodecId::PcmMulaw => (&MU, 0xff),
        _ => return None,
    };
    Some(table.get_or_init(|| {
        let magnitude = |x: usize| {
            let step = x & 15;
            let seg = x >> 4;
            if mask == 0xff {
                (((step << 3) + 132) << seg) - 132
            } else if seg == 0 {
                (2 * step + 1) << 3
            } else {
                (2 * step + 33) << (seg + 2)
            }
        };
        let mut table = [mask; 16384];
        let mut j = 1;
        for code in 0..=127 {
            let end = if code == 127 {
                8192
            } else {
                (magnitude(code) + magnitude(code + 1) + 4) >> 3
            };
            while j < end {
                table[8192 + j] = mask ^ code as u8;
                table[8192 - j] = mask ^ code as u8 ^ 128;
                j += 1;
            }
        }
        table[0] = table[1];
        table
    }))
}

enum Output {
    Aac(Box<AacEncoder>),
    Packed(Option<Packet>),
    Other(Box<dyn Encoder>),
}

// MP3 的最后一个包可以仅缺失供后续帧使用的储备区。校验相邻同步头与每个
// granule 所需的主数据位数，只在完整音频数据均已到达时才补齐解码缓冲区。
pub(crate) fn mp3_tail(file: &mut std::fs::File) -> std::io::Result<usize> {
    use rff_codec_mp3::rusty_mp3::header::MpegVersion;
    let mut tail = [0; 8192];
    let n = file.metadata()?.len().min(tail.len() as u64) as usize;
    file.seek(SeekFrom::End(-(n as i64)))?;
    file.read_exact(&mut tail[..n])?;
    file.rewind()?;
    let data = &tail[..n];
    let parse = |i: usize| FrameHeader::parse(data.get(i..i + 4)?.try_into().ok()?).ok();
    for i in 0..n.saturating_sub(4) {
        if data[i] != 255 {
            continue;
        }
        let Some(first) = parse(i) else { continue };
        let j = i + first.frame_size();
        let Some(prev) = parse(j) else { continue };
        let k = j + prev.frame_size();
        let Some(last) = parse(k) else { continue };
        let channels = last.channel_mode.channels();
        if k + last.frame_size() <= n
            || [first, prev]
                .iter()
                .any(|h| h.sample_rate != last.sample_rate || h.channel_mode.channels() != channels)
        {
            continue;
        }
        let begin = k + 4 + 2 * usize::from(last.crc_protected);
        let end = begin + last.side_info_len();
        let Some(side) = data.get(begin..end) else {
            continue;
        };
        let bits = |start: usize, len: usize| {
            (start..start + len).fold(0usize, |v, b| {
                (v << 1) | usize::from((side[b / 8] >> (7 - b % 8)) & 1)
            })
        };
        let (back, offset, stride, granules) = if last.version == MpegVersion::V1 {
            (bits(0, 9), if channels == 1 { 18 } else { 20 }, 59, 2)
        } else {
            (bits(0, 8), 8 + channels, 63, 1)
        };
        let needed = (0..channels * granules)
            .map(|g| bits(offset + g * stride, 12))
            .sum::<usize>();
        if needed <= (back + n - end) * 8 {
            return Ok(k + last.frame_size() - n);
        }
    }
    Ok(0)
}

// MP3 解复用器会跳过 Xing/Info 帧。单独读取该帧中的 LAME 延迟和末尾补齐值，
// 只移动文件位置跳过 ID3，不按文件里声明的元数据大小分配内存。
pub(crate) fn gapless(mut file: impl Read + Seek) -> Option<(f64, f64)> {
    let mut buf = [0u8; 4096];
    file.read_exact(&mut buf[..10]).ok()?;
    let offset = if &buf[..3] == b"ID3" {
        let size = buf[6..10]
            .iter()
            .try_fold(0u64, |n, &v| (v < 128).then_some((n << 7) | u64::from(v)))?;
        10 + size
            + if buf[3] == 4 && buf[5] & 0x10 != 0 {
                10
            } else {
                0
            }
    } else {
        0
    };
    file.seek(SeekFrom::Start(offset)).ok()?;
    file.read_exact(&mut buf[..4]).ok()?;
    let header = FrameHeader::parse(buf[..4].try_into().ok()?).ok()?;
    let frame = buf.get_mut(..header.frame_size())?;
    file.read_exact(frame.get_mut(4..)?).ok()?;
    let start = 4 + 2 * usize::from(header.crc_protected) + header.side_info_len();
    let tag = frame.get(start..)?;
    if !matches!(tag.get(..4), Some(b"Xing" | b"Info")) {
        return None;
    }
    let flags = u32::from_be_bytes(tag.get(4..8)?.try_into().ok()?);
    if flags & 1 == 0 {
        return None;
    }
    let frames = u32::from_be_bytes(tag.get(8..12)?.try_into().ok()?);
    // 首字段为帧数，随后依标志位依次为文件长度、索引表和质量指标。
    let extension = 12
        + 4 * usize::from(flags & 2 != 0)
        + 100 * usize::from(flags & 4 != 0)
        + 4 * usize::from(flags & 8 != 0);
    let lame = tag.get(extension..)?;
    if !matches!(lame.get(..4), Some(b"LAME" | b"Lavc" | b"Lavf")) {
        return None;
    }
    let [a, b, c] = *lame.get(21..24)? else {
        return None;
    };
    let delay = (u64::from(a) << 4) | (u64::from(b) >> 4);
    let padding = (u64::from(b & 15) << 8) | u64::from(c);
    let total = u64::from(frames) * header.version.samples_per_frame() as u64;
    if total <= delay + padding || padding < DECODER_DELAY as u64 {
        return None;
    }
    let rate = f64::from(header.sample_rate);
    Some((
        (delay + DECODER_DELAY as u64) as f64 / rate,
        (total - delay - padding) as f64 / rate,
    ))
}

pub(crate) fn mp3_window(path: &Path, window: (f64, Option<f64>)) -> (f64, Option<f64>) {
    let Some((skip, length)) = std::fs::File::open(path).ok().and_then(gapless) else {
        return window;
    };
    (
        skip + window.0,
        Some(skip + length.min(window.1.unwrap_or(length))),
    )
}

pub(crate) fn register(registry: &mut CodecRegistry) {
    rff_codec_pcm::register(registry);
    crate::aac::register(registry);
    rff_codec_mp3::register(registry);
    rff_codec_flac::register(registry);
    rff_codec_opus::register(registry);
    rff_codec_vorbis::register(registry);
}

// mp4a 的声道数字段常固定为 2。解码协商以 esds 中的 AudioSpecificConfig 为准，
// 保留原始样本表的时间基，SBR/PS 只改变解码输出的采样率及声道数。
pub(crate) fn aac_parameters(s: &mut Stream) {
    if s.codec_id != CodecId::Aac || s.extradata.len() > 65536 {
        return;
    }
    let Ok(config) = rusty_aac::config::parse(&s.extradata) else {
        return;
    };
    let channels = config.channels();
    if (1..=8).contains(&channels) {
        // 单声道核在仅声明 SBR 时允许隐式参数立体声，显式单声道轨不扩展。
        s.channels = if channels == 1 && (config.ps || (config.sbr && s.channels == 2)) {
            2
        } else {
            channels as u16
        };
    }
    let rate = if config.sbr && config.ext_sample_rate != 0 {
        config.ext_sample_rate
    } else {
        config.sample_rate
    };
    if (1..=768000).contains(&rate) {
        s.sample_rate = rate;
    }
}

// 对低采样率且未明确标注 SBR 的音轨，最多读取三个有界小包。通过独立索引
// 读取，不消耗解复用器的第一帧，避免影响后续的定位及时间戳。
pub(crate) fn implicit_sbr(s: &mut Stream, index: &mut dyn rff_format::SampleIndex) {
    if s.codec_id != CodecId::Aac || s.sample_rate > 24000 || s.extradata.len() > 65536 {
        return;
    }
    let Ok(config) = rusty_aac::config::parse(&s.extradata) else {
        return;
    };
    if config.sbr || config.sbr_explicitly_absent {
        return;
    }
    let Ok(mut decoder) = rusty_aac::AacDecoder::with_config_bytes(&s.extradata) else {
        return;
    };
    for n in 0..3 {
        if index.sample_info(s.index, n).is_none_or(|p| p.size > 65536) {
            return;
        }
        let Ok(packet) = index.read_sample(s.index, n) else {
            return;
        };
        if let Ok(pcm) = decoder.decode(&packet.data, None)
            && pcm.frames() == 2048
            && Some(pcm.sample_rate) == s.sample_rate.checked_mul(2)
            && (1..=8).contains(&pcm.channels)
        {
            s.sample_rate = pcm.sample_rate;
            s.channels = pcm.channels;
            return;
        }
    }
}

// AAC 的首个 FIL 元素可以声明编码器引入的一帧延迟。只读取有完整长度的填充元素，
// 不能从任意音频载荷中查找字符串，否则普通采样也会被错误丢弃。
fn faac_priming(data: &[u8]) -> bool {
    let data = if let Ok(h) = rusty_aac::parse_adts(data) {
        let Some(payload) = data.get(h.header_len..h.frame_length) else {
            return false;
        };
        payload
    } else {
        data
    };
    let Some(&first) = data.first() else {
        return false;
    };
    if first >> 5 != 6 {
        return false;
    }
    let len = usize::from((first >> 1) & 15);
    let (len, offset) = if len == 15 {
        let Some(&v) = data.get(1) else { return false };
        (14 + usize::from(((first & 1) << 7) | (v >> 1)), 2)
    } else {
        (len, 1)
    };
    let Some(body) = data.get(offset..offset + len) else {
        return false;
    };
    if len < 11 || data[offset - 1] & 1 != 0 || body[0] >> 5 != 0 {
        return false;
    }
    let Some(version) = body[2..].strip_prefix(b"libfaac ") else {
        return false;
    };
    let digits = version.iter().take_while(|c| c.is_ascii_digit()).count();
    digits > 0
        && version.get(digits) == Some(&b'.')
        && version.get(digits + 1).is_some_and(u8::is_ascii_digit)
}

// AAC 的 QMF 分析/合成滤波器在双倍采样率下引入 962 个采样的延迟。
// 参考原版 libavcodec/aac/aacdec.c。结束时给核解码器提交空谱系数，
// 使 MDCT 重叠区和 QMF 中的真实信号继续通过原有解码状态输出。
pub(crate) const SBR_DELAY: usize = 962;

fn drain_spectrum(channels: u16) -> Option<&'static [u8]> {
    // SCE 或 CPE，元素编号 0，单独的长窗口，max_sfb 为 0，以 ID_END 结束。
    match channels {
        1 => Some(&[0, 200, 0, 7]),
        2 => Some(&[32, 100, 0, 1, 144, 0, 14]),
        _ => None,
    }
}

// 仿照 av_rescale_delta，容器时间基粒度粗于采样时钟时，以前一帧的结束
// 位置作预测，在当前包允许的半个刻度内夹取。明显跳变则重新对时。
// 在双倍刻度下用整数计算半格上下界，避免正负时间戳和舍入边界的歧义。
fn predicted_sample(ts: i64, tb: Rational, rate: u32, previous: f64) -> Option<i64> {
    let num = i128::from(tb.num) * i128::from(rate);
    let den = i128::from(tb.den);
    if num <= den || den <= 0 || previous == 0. {
        return None;
    }
    let ts = i128::from(ts);
    let prior = i128::from((previous * f64::from(rate)).round() as i64);
    if ts > -(-prior * den).div_euclid(num) {
        return None;
    }
    let low = ((2 * ts - 1) * num).div_euclid(2 * den);
    let high = -(-(2 * ts + 1) * num).div_euclid(2 * den);
    if prior < 2 * low - high || prior > 2 * high - low {
        return None;
    }
    prior.clamp(low, high).try_into().ok()
}

pub struct Audio {
    decoder: Box<dyn Decoder>,
    raw_s32: Option<(u16, u32)>,
    integer_decode: bool,
    planar_float: bool,
    encoder: Output,
    filters: Option<AudioGraph>,
    // 滤镜保留的时间戳可能不从零开始，不能混入编码器的已送采样计数。
    pcm_offset: i64,
    resampler: Option<(u32, AudioResampler)>,
    window: (f64, Option<f64>),
    // 变采样时，输出侧裁剪必须等滤波器读到前后文再按输出采样索引执行。
    output_trim: Option<(u64, u64)>,
    input_codec: CodecId,
    first_aac: bool,
    aac_core: u16,
    drain_sbr: bool,
    in_time_base: Rational,
    next_time: f64,
    pub(crate) seek_packet_clock: bool,
    index: usize,
    codec: CodecId,
    rate: u32,
    channels: u16,
    format: SampleFormat,
    // 喂给编码器的采样数和已输出的采样数并不总是一致，分别计数。
    sent: i64,
    written: i64,
    opus_delay: u16,
    drained: bool,
    block_limit: usize,
    packet_limit: usize,
    pub done: bool,
}

fn output_rate(codec: CodecId, requested: u32) -> Result<u32, String> {
    if !(1..=768_000).contains(&requested) {
        return Err(format!("无效的采样率 {requested}"));
    }
    let rates: &[u32] = match codec {
        CodecId::Mp3 => &[8000, 11025, 12000, 16000, 22050, 24000, 32000, 44100, 48000],
        CodecId::Aac => &rff_codec_aac::SAMPLE_RATES,
        CodecId::Pcm | CodecId::PcmAlaw | CodecId::PcmMulaw | CodecId::Flac | CodecId::Vorbis => {
            return Ok(requested);
        }
        CodecId::Opus => &[48000],
        _ => return Err(format!("暂不支持音频编码器 {codec:?}")),
    };
    Ok(rates
        .iter()
        .copied()
        .min_by_key(|r| r.abs_diff(requested))
        .unwrap_or(requested))
}

impl Audio {
    pub(crate) fn layout_name(&self) -> Option<String> {
        self.filters
            .as_ref()
            .filter(|g| g.channels == self.channels)
            .and_then(AudioGraph::layout_name)
    }

    pub fn new(
        input: &Stream,
        out_index: usize,
        codec: CodecId,
        options: &Dictionary,
        rate: Option<u32>,
        channels: Option<u16>,
        window: (f64, Option<f64>),
    ) -> Result<(Self, Stream), String> {
        if !window.0.is_finite() || window.1.is_some_and(|t| !t.is_finite() || t < window.0) {
            return Err("音频截取范围无效".into());
        }
        // 输入、解码平面、混音、滤波和编码同时占用空间，为其他轨道留出预算。
        let block_limit = (crate::limits::memory_bytes() / 16).min(16 << 20);
        if block_limit == 0 || input.extradata.len() > block_limit {
            return Err("音频配置超过内存预算".into());
        }
        // MP3 解码器一次接收多帧时会排队保存解码结果，限制压缩数据的放大倍数。
        let packet_limit = match input.codec_id {
            CodecId::Mp1 | CodecId::Mp2 | CodecId::Mp3 => block_limit / 128,
            _ => block_limit,
        };
        // 原始 S32 和 HDCD 输出的整数位不能先经过单精度浮点再还原。
        let raw_s32 = (input.codec_id == CodecId::Pcm
            && input.sample_format == Some(SampleFormat::S32))
        .then_some((input.channels, input.sample_rate));
        let adpcm = adpcm::decoder(input)?;
        let decoded_format = match (input.codec_id, input.sample_format) {
            _ if adpcm.is_some() => SampleFormat::S16,
            (CodecId::Pcm, Some(SampleFormat::S32 | SampleFormat::S24)) => SampleFormat::S32,
            (CodecId::Flac, _) => {
                // 解复用器将 FLAC 统一标作浮点，但解码器按 STREAMINFO 选择输出位深。
                let info = if input.extradata.starts_with(b"fLaC") {
                    input.extradata.get(8..42)
                } else {
                    input.extradata.get(..34)
                };
                if info
                    .and_then(|s| rusty_flac::StreamInfo::parse(s).ok())
                    .is_some_and(|s| s.bits_per_sample > 16)
                {
                    SampleFormat::S32
                } else {
                    SampleFormat::S16
                }
            }
            (CodecId::PcmAlaw | CodecId::PcmMulaw, _)
            | (CodecId::Pcm, Some(SampleFormat::S16 | SampleFormat::U8) | None) => {
                SampleFormat::S16
            }
            _ => SampleFormat::F32,
        };
        // WavPack 在读包时已经交织。等速转换仍按原版平面浮点的分组方式量化。
        let planar_float = input.codec_id == CodecId::Pcm
            && input.codec_tag == Some(*b"wvpk")
            && decoded_format == SampleFormat::F32
            && rate.unwrap_or(input.sample_rate) == input.sample_rate
            && channels.unwrap_or(input.channels) == input.channels
            && matches!(options.get("af"), None | Some("" | "aresample"));
        let mut filters = options
            .get("af")
            .filter(|s| !s.is_empty())
            .map(|spec| {
                // 将输出约束交给图协商，避免中间 planar 或浮点格式多做一次量化。
                let output;
                let final_format = match (codec, options.get("sample_fmt")) {
                    (CodecId::Pcm, Some("s16" | "pcm_s16le") | None) if planar_float => None,
                    (CodecId::Pcm, Some("s16" | "pcm_s16le") | None)
                    | (CodecId::PcmAlaw | CodecId::PcmMulaw, _) => Some("s16"),
                    (CodecId::Pcm, Some("s24" | "s32" | "pcm_s24le" | "pcm_s32le")) => Some("s32"),
                    _ => None,
                };
                let spec = if let Some(fmt) = final_format {
                    output = format!("{spec},aformat={fmt}");
                    &output
                } else {
                    spec
                };
                // 输入端定位后的 PCM 包从目标样本重新计数，避免截短的首包改变下游帧边界。
                let packed;
                let spec = if options.get("input_seek") == Some("1")
                    && input.codec_id == CodecId::Pcm
                    && window.0 > 0.
                {
                    let count = 1u32 << (input.sample_rate / 10).max(1).ilog2();
                    packed = format!("asetnsamples=n={count}:p=0,{spec}");
                    &packed
                } else {
                    spec
                };
                AudioGraph::new(
                    spec,
                    input.sample_rate,
                    input.channels,
                    decoded_format,
                    Rational::new(1, input.sample_rate as i32),
                    options.get("noauto") == Some("1"),
                    options
                        .get("guess_layout_max")
                        .and_then(|v| v.parse().ok())
                        .unwrap_or(i32::MAX),
                )
            })
            .transpose()?;
        if options.get("quiet") == Some("1")
            && let Some(graph) = &mut filters
        {
            graph.silence_reports();
        }
        let rate = output_rate(
            codec,
            rate.or_else(|| filters.as_ref().map(|graph| graph.rate))
                .unwrap_or(input.sample_rate),
        )?;
        let channels =
            channels.unwrap_or_else(|| filters.as_ref().map_or(input.channels, |g| g.channels));
        let max_channels = match codec {
            CodecId::Mp3 | CodecId::Opus => 2,
            CodecId::Aac => 6,
            _ => 32,
        };
        if !(1..=max_channels).contains(&channels)
            || !(1..=32).contains(&input.channels)
            || !(1..=768_000).contains(&input.sample_rate)
        {
            return Err(format!(
                "不支持的音频参数，输入 {} Hz / {} 声道，输出 {rate} Hz / {channels} 声道",
                input.sample_rate, input.channels
            ));
        }
        let format = match (codec, options.get("sample_fmt")) {
            (CodecId::Pcm, Some("flt" | "f32" | "pcm_f32le")) => SampleFormat::F32,
            (CodecId::Pcm, Some("dbl" | "f64" | "pcm_f64le")) => SampleFormat::F64,
            (CodecId::PcmAlaw | CodecId::PcmMulaw, _) | (CodecId::Pcm, Some("u8" | "pcm_u8")) => {
                SampleFormat::U8
            }
            (CodecId::Pcm, Some("s24" | "pcm_s24le")) => SampleFormat::S24,
            (CodecId::Pcm, Some("s32" | "pcm_s32le")) => SampleFormat::S32,
            (CodecId::Pcm, Some("s16" | "pcm_s16le") | None) => SampleFormat::S16,
            (CodecId::Pcm, Some(other)) => return Err(format!("不支持的 PCM 格式 {other}")),
            _ => SampleFormat::F32,
        };

        let mut registry = CodecRegistry::new();
        register(&mut registry);
        let mut decoder = match adpcm {
            Some(decoder) => decoder,
            None => registry
                .find_decoder(input.codec_id)
                .map_err(|e| e.to_string())?,
        };
        decoder
            .configure(&CodecParams {
                codec_id: input.codec_id,
                // ADTS 报头携带核心频率；不能把 SBR 扩展后的输出频率传回核心解码器。
                sample_rate: if input.codec_id == CodecId::Aac
                    && input.extradata.is_empty()
                    && input.time_base == Rational::new(1, 28_224_000)
                {
                    0
                } else {
                    input.sample_rate
                },
                channels: input.channels,
                sample_format: input.sample_format,
                extradata: input.extradata.clone(),
                ..Default::default()
            })
            .map_err(|e| e.to_string())?;

        let mut stream = Stream::new(out_index, codec);
        stream.time_base = Rational::new(1, rate as i32);
        stream.channels = channels;
        stream.sample_rate = rate;
        stream.sample_format = Some(format);
        stream.language.clone_from(&input.language);
        stream.disposition = input.disposition;
        let encoder = if codec == CodecId::Aac {
            let mut config = AacEncoderConfig::default();
            if options.get("b").is_some() {
                config.bitrate_bps = options
                    .get_bitrate("b")
                    .and_then(|n| u32::try_from(n).ok())
                    .filter(|&n| n > 0)
                    .ok_or("无效的 AAC 码率")?;
            }
            stream.extradata = rff_format::aac::audio_specific_config(rate, channels);
            // 通用 AAC 适配器默认积累整段 PCM，直接开启底层编码器的流式模式。
            let mut enc = AacEncoder::new(config);
            enc.set_streaming(true);
            Output::Aac(Box::new(enc))
        } else if matches!(
            format,
            SampleFormat::U8 | SampleFormat::S24 | SampleFormat::S32 | SampleFormat::F64
        ) {
            Output::Packed(None)
        } else {
            // MPEG-1 CBR 的比特池模式会暂存整段，服务端必须先关闭。
            if codec == CodecId::Mp3
                && rate >= 32_000
                && std::env::var("MP3_RESERVOIR").as_deref() != Ok("0")
            {
                return Err("流式 MP3 编码需要 MP3_RESERVOIR=0".into());
            }
            let mut enc = registry.find_encoder(codec).map_err(|e| e.to_string())?;
            if codec == CodecId::Opus {
                // 并行模式会积累整段输入。保留逐包编码，避免长视频的音轨耗尽服务器内存。
                let mut opts = options.clone();
                opts.set("opus_parallel", "0");
                enc.configure(&opts).map_err(|e| e.to_string())?;
            } else {
                enc.configure(options).map_err(|e| e.to_string())?;
            }
            Output::Other(enc)
        };
        Ok((
            Self {
                decoder,
                raw_s32,
                integer_decode: decoded_format == SampleFormat::S32,
                planar_float,
                encoder,
                filters,
                pcm_offset: 0,
                resampler: None,
                window,
                output_trim: None,
                input_codec: input.codec_id,
                first_aac: input.codec_id == CodecId::Aac,
                aac_core: if input.codec_id == CodecId::Aac && input.extradata.len() <= 65536 {
                    rusty_aac::config::parse(&input.extradata)
                        .ok()
                        .filter(|c| {
                            c.sbr || c.sample_rate.checked_mul(2) == Some(input.sample_rate)
                        })
                        .map_or(0, |c| c.channels() as u16)
                } else {
                    0
                },
                drain_sbr: false,
                in_time_base: input.time_base,
                next_time: 0.0,
                seek_packet_clock: false,
                index: out_index,
                codec,
                rate,
                channels,
                format,
                sent: 0,
                written: 0,
                opus_delay: 0,
                drained: false,
                block_limit,
                packet_limit,
                done: false,
            },
            stream,
        ))
    }

    /// 当前串行 CELT 编码器的 MDCT 窗在 48 kHz 下重叠 120 个采样。
    /// Matroska 由 CodecDelay 表示起始延迟，OpusHead 也必须携带同一预跳过量。
    pub(crate) fn matroska_opus(&mut self, stream: &mut Stream) {
        if self.codec != CodecId::Opus {
            return;
        }
        self.opus_delay = 120;
        let mut head = b"OpusHead".to_vec();
        head.extend_from_slice(&[1, self.channels as u8]);
        head.extend_from_slice(&self.opus_delay.to_le_bytes());
        head.extend_from_slice(&self.rate.to_le_bytes());
        head.extend_from_slice(&[0, 0, 0]); // 0 dB，单声道和立体声使用映射族 0。
        stream.extradata = head;
        stream.codec_delay_ns = u64::from(self.opus_delay) * 1_000_000_000 / 48_000;
        stream.seek_preroll_ns = 80_000_000;
    }

    pub(crate) fn trim_after_resample(&mut self, input_rate: u32, input_seek: bool) {
        if input_rate == self.rate {
            return;
        }
        let (start, end) = self.window;
        let rate = f64::from(self.rate);
        // 输入侧 -ss 已经完成跳转，重采样从第一份有效输入开始。输出侧 -ss
        // 则维持原来的相位，直到取到目标采样点。-t 在两个分支都按输出采样计时。
        let skip = if input_seek {
            0
        } else {
            (start * rate).round() as u64
        };
        let length = end.map_or(u64::MAX, |t| ((t - start) * rate).round() as u64);
        self.window = (if input_seek { start } else { 0. }, None);
        self.output_trim = Some((skip, length));
    }

    pub fn process(&mut self, packet: Option<&Packet>) -> Result<Vec<Packet>, String> {
        if self.drained {
            return if packet.is_none() {
                Ok(Vec::new())
            } else {
                Err("音轨已经结束".into())
            };
        }
        if let Some(packet) = packet {
            if self.done {
                return Ok(Vec::new());
            }
            if packet.data.len() > self.packet_limit {
                return Err("音频包超过内存预算".into());
            }
            if let Some((channels, sample_rate)) = self.raw_s32 {
                let stride = 4 * usize::from(channels);
                if !packet.data.len().is_multiple_of(stride) {
                    return Err("32 位 PCM 包末尾有不完整的采样".into());
                }
                let mut packets = Vec::new();
                let mut available = self.block_limit;
                self.convert(
                    AudioFrame {
                        sample_rate,
                        channels,
                        format: SampleFormat::S32,
                        samples: packet.data.len() / stride,
                        planes: vec![packet.data.clone()],
                        pts: packet.pts,
                    },
                    &mut packets,
                    &mut available,
                )?;
                return Ok(packets);
            }
            self.decoder
                .send_packet(packet)
                .map_err(|e| e.to_string())?;
        } else {
            if !self.done
                && self.drain_sbr
                && let Some(spectrum) = drain_spectrum(self.aac_core)
            {
                self.decoder
                    .send_packet(&Packet::from_data(0, spectrum.to_vec()))
                    .map_err(|e| e.to_string())?;
            }
            self.decoder.flush();
        }
        let mut packets = Vec::new();
        let mut available = self.block_limit;
        while !self.done {
            match self.decoder.receive_frame() {
                Ok(Frame::Audio(mut frame)) => {
                    if std::mem::take(&mut self.first_aac)
                        && packet.is_some_and(|p| faac_priming(&p.data))
                    {
                        continue;
                    }
                    if self.input_codec == CodecId::Aac {
                        if let Some(packet) = packet {
                            if self.in_time_base == Rational::new(1, 28_224_000)
                                && let Ok(h) = rusty_aac::parse_adts(&packet.data)
                            {
                                self.aac_core =
                                    if h.sample_rate.checked_mul(2) == Some(frame.sample_rate) {
                                        h.channels
                                    } else {
                                        0
                                    };
                            }
                            self.drain_sbr =
                                frame.samples == 2048 && drain_spectrum(self.aac_core).is_some();
                        } else if self.drain_sbr {
                            frame.pts = None;
                            frame.samples = frame.samples.min(SBR_DELAY);
                            if let Some(plane) = frame.planes.first_mut() {
                                plane.truncate(
                                    frame.samples
                                        * frame.format.bytes_per_sample()
                                        * frame.channels as usize,
                                );
                            }
                        }
                    }
                    // 高位深 FLAC 和 S24 由解码器展开为归一化 F32。还原成左对齐
                    // 的整数后再进入滤镜和编码器，低位控制码和截位规则均得以保留。
                    if self.integer_decode && frame.format == SampleFormat::F32 {
                        let plane = frame.planes.first_mut().ok_or("缺少音频平面")?;
                        for word in plane.as_chunks_mut::<4>().0 {
                            *word = ((f32::from_le_bytes(*word) * 2147483648.).round_ties_even()
                                as i32)
                                .to_le_bytes();
                        }
                        frame.format = SampleFormat::S32;
                    }
                    // MP4 的末包时长可以短于 AAC 固定帧长，丢掉编码器补齐的静音。
                    if self.input_codec == CodecId::Aac
                        && let Some(packet) = packet
                        && self.in_time_base == Rational::new(1, frame.sample_rate as i32)
                        && let Ok(n) = usize::try_from(packet.duration)
                        && n != 0
                        && n < frame.samples
                        && let Some(plane) = frame.planes.first_mut()
                    {
                        frame.samples = n;
                        let stride = frame.format.bytes_per_sample() * frame.channels as usize;
                        plane.truncate(n.saturating_mul(stride));
                    }
                    self.convert(frame, &mut packets, &mut available)?;
                }
                Ok(_) => return Err("音频解码器返回了非音频帧".into()),
                Err(Error::Eof | Error::Again) => break,
                Err(e) => return Err(e.to_string()),
            }
        }
        if packet.is_none() {
            // 先排空滤波器尾部，再结束编码器，避免丢掉最后几十个采样。
            if let Some(graph) = &mut self.filters
                && !graph.ended()
            {
                let frames = graph.process(None)?;
                for frame in frames {
                    self.filtered(frame, &mut packets, &mut available)?;
                }
            }
            if let Some((_, mut rs)) = self.resampler.take() {
                self.encode_trimmed(&rs.process(&[], true)?, &mut packets, &mut available)?;
            }
            if self.opus_delay != 0 && self.sent > 0 {
                // 补一个重叠窗才能取回末端声音，未使用的末包空间由 discard_padding 剪掉。
                let count = usize::from(self.opus_delay) * usize::from(self.channels);
                self.encode(&vec![0.; count], &mut packets, &mut available)?;
            }
            match &mut self.encoder {
                Output::Aac(enc) => enc.finish(),
                Output::Other(enc) => enc.flush(),
                Output::Packed(_) => (),
            }
            self.drain(&mut packets, &mut available)?;
            self.drained = true;
            self.done = true;
        }
        Ok(packets)
    }

    fn convert(
        &mut self,
        frame: AudioFrame,
        packets: &mut Vec<Packet>,
        available: &mut usize,
    ) -> Result<(), String> {
        let rate = frame.sample_rate;
        let ch = frame.channels as usize;
        if rate == 0
            || ch == 0
            || !matches!(
                frame.format,
                SampleFormat::S16 | SampleFormat::S32 | SampleFormat::F32
            )
        {
            return Err("不支持的音频帧格式".into());
        }
        let stride = ch * frame.format.bytes_per_sample();
        if frame
            .planes
            .first()
            .is_none_or(|p| frame.samples > p.len() / stride || p.len() > self.block_limit)
        {
            return Err("音频采样不完整或超过内存预算".into());
        }
        // 缺失时间戳时按输入采样数推进，即使整帧被截掉也必须更新时钟。
        // Opus 解码器已经扣除了 OpusHead 的 pre-skip 和尾包填充。
        // WebM 的首包常为 -7ms，且时间戳仅精确到毫秒。使用已解码采样时钟，
        // 只在显式跳跃或中断时重新同步，避免再次裁剪开头的有效采样。
        let pts = frame
            .pts
            .map(|p| p as f64 * self.in_time_base.as_f64())
            .filter(|t| t.is_finite())
            .unwrap_or(self.next_time);
        let tick = self.in_time_base.as_f64();
        let t = if self.input_codec == CodecId::Aac
            && let Some(ts) = frame.pts
            && let Some(n) = predicted_sample(ts, self.in_time_base, rate, self.next_time)
        {
            n as f64 / f64::from(rate)
        } else if self.input_codec == CodecId::Opus
            && ((self.next_time == 0.0 && pts <= 0.0)
                // 显式预卷和非精确定位以容器的落点为准，不能抹掉毫秒时钟的舍入差。
                || ((!self.seek_packet_clock || self.window.0 == 0.)
                    && (pts - self.next_time).abs() <= tick.max(0.001) + 1e-9))
        {
            self.next_time
        } else {
            pts
        };
        self.next_time = t + frame.samples as f64 / rate as f64;
        self.done = self.window.1.is_some_and(|end| self.next_time >= end);
        let Some(frame) =
            rff_filter::trim_audio_frame(frame, Some(t), Some(self.window.0), self.window.1)
                .map_err(|e| e.to_string())?
        else {
            return Ok(());
        };
        if let Some(graph) = &mut self.filters {
            let mut frame = frame;
            frame.pts = Some(((t - self.window.0).max(0.) * f64::from(rate)).round() as i64);
            let frames = graph.process(Some(frame))?;
            self.done |= graph.ended();
            for frame in frames {
                self.filtered(frame, packets, available)?;
            }
            Ok(())
        } else {
            self.filtered(frame, packets, available)
        }
    }

    fn filtered(
        &mut self,
        mut frame: AudioFrame,
        packets: &mut Vec<Packet>,
        available: &mut usize,
    ) -> Result<(), String> {
        if let Some(graph) = &self.filters {
            if graph.format != frame.format
                || graph.channels != frame.channels
                || graph.rate != frame.sample_rate
            {
                return Err("音频滤镜返回的格式与协商结果不一致".into());
            }
            if matches!(
                self.codec,
                CodecId::Pcm | CodecId::PcmAlaw | CodecId::PcmMulaw
            ) && let Some(pts) = frame.pts
                && (self.sent == 0 || self.rate == frame.sample_rate)
            {
                let value = crate::av_rescale(
                    pts,
                    i64::from(graph.time_base.num) * i64::from(self.rate),
                    i64::from(graph.time_base.den),
                );
                self.pcm_offset = value.checked_sub(self.sent).ok_or("滤镜时间戳越界")?;
            }
        }
        let rate = frame.sample_rate;
        let stride = frame.channels as usize * frame.format.bytes_per_sample();
        if rate == 0
            || stride == 0
            || !matches!(
                frame.format,
                SampleFormat::S16 | SampleFormat::S32 | SampleFormat::F32 | SampleFormat::F64
            )
            || frame
                .planes
                .first()
                .is_none_or(|p| frame.samples > p.len() / stride || p.len() > self.block_limit)
        {
            return Err("滤镜返回了无效的音频采样或超出内存预算".into());
        }
        if self.resampler.as_ref().is_some_and(|(r, _)| *r != rate) {
            return Err("音频输入在重采样过程中改变了采样率".into());
        }
        if rate == self.rate
            && frame.channels == self.channels
            && self.format == SampleFormat::F64
            && let Output::Packed(slot) = &mut self.encoder
        {
            // S32 直接提升到双精度，避免以单精度为中介丢失低位。
            let size = frame
                .samples
                .checked_mul(usize::from(self.channels) * 8)
                .filter(|&n| n <= *available)
                .ok_or("双精度 PCM 输出超过内存预算")?;
            let mut data = Vec::new();
            data.try_reserve_exact(size)
                .map_err(|_| "无法分配双精度 PCM 缓冲")?;
            for bytes in frame.planes[0][..frame.samples * stride]
                .chunks_exact(frame.format.bytes_per_sample())
            {
                let value = match frame.format {
                    SampleFormat::S16 => {
                        f64::from(i16::from_le_bytes([bytes[0], bytes[1]])) / 32768.
                    }
                    SampleFormat::S32 => {
                        f64::from(i32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]))
                            / 2147483648.
                    }
                    SampleFormat::F32 => {
                        f64::from(f32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]))
                    }
                    SampleFormat::F64 => {
                        data.extend_from_slice(bytes);
                        continue;
                    }
                    _ => return Err("不支持的双精度 PCM 来源".into()),
                };
                data.extend_from_slice(&value.to_le_bytes());
            }
            *slot = Some(Packet::from_data(self.index, data));
            self.sent += frame.samples as i64;
            return self.drain(packets, available);
        }
        if rate == self.rate
            && frame.channels == self.channels
            && frame.format == SampleFormat::S32
            && let Output::Packed(slot) = &mut self.encoder
        {
            let mut data = frame.planes.swap_remove(0);
            let n = frame.samples * stride;
            data.truncate(n);
            if self.format == SampleFormat::S24 {
                // S24 从左对齐的整数样本取最高三字节，原位打包。
                for i in 0..n / 4 {
                    data.copy_within(4 * i + 1..4 * i + 4, 3 * i);
                }
                data.truncate(n / 4 * 3);
            } else if self.format == SampleFormat::U8 {
                // G.711 先截到 S16，线性 U8 只保留最高字节并翻转符号位。
                let table = companding_table(self.codec);
                for i in 0..n / 4 {
                    let high = data[4 * i + 3] ^ 128;
                    data[i] = match table {
                        Some(t) => t[(usize::from(high) << 6) | usize::from(data[4 * i + 2] >> 2)],
                        None => high,
                    };
                }
                data.truncate(n / 4);
            }
            *slot = Some(Packet::from_data(self.index, data));
            self.sent += frame.samples as i64;
            return self.drain(packets, available);
        }
        if rate == self.rate
            && frame.channels == self.channels
            && frame.format == SampleFormat::S32
            && self.format == SampleFormat::S16
        {
            // 整数直接降位深用算术右移，不能经过浮点四舍五入。
            let data = &mut frame.planes[0];
            let n = frame.samples * stride;
            for i in 0..n / 4 {
                data.copy_within(4 * i + 2..4 * i + 4, 2 * i);
            }
            data.truncate(n / 2);
            frame.format = SampleFormat::S16;
        }
        // 无需转换的 PCM 和 MP3 编码直接使用原采样，避免整帧往返浮点数组。
        if rate == self.rate
            && frame.channels == self.channels
            && (frame.format == self.format
                || (self.codec == CodecId::Mp3 && frame.format == SampleFormat::S16))
            && let Output::Other(enc) = &mut self.encoder
        {
            let count = frame.samples as i64;
            frame.pts = Some(self.sent);
            enc.send_frame(&Frame::Audio(frame))
                .map_err(|e| e.to_string())?;
            self.sent += count;
            return self.drain(packets, available);
        }
        // 限制异常采样率比值，避免一个小包展开成超大缓冲区。
        let larger = rate.max(self.rate);
        let smaller = rate.min(self.rate);
        let expected = (frame.samples as u64 * larger as u64).div_ceil(rate as u64);
        if larger > smaller.saturating_mul(64)
            || expected * 4 * u64::from(self.channels) > self.block_limit as u64
        {
            return Err("音频重采样超出允许的比例或内存预算".into());
        }
        let mut samples = Vec::with_capacity(frame.samples * self.channels as usize);
        let read = |b: &[u8]| match frame.format {
            SampleFormat::S16 => i16::from_le_bytes([b[0], b[1]]) as f32 / 32768.0,
            SampleFormat::S32 => i32::from_le_bytes([b[0], b[1], b[2], b[3]]) as f32 / 2147483648.,
            SampleFormat::F64 => {
                f64::from_le_bytes([b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7]]) as f32
            }
            _ => f32::from_le_bytes([b[0], b[1], b[2], b[3]]),
        };
        let bytes = frame.format.bytes_per_sample();
        let matrix = if frame.channels != self.channels {
            Some(
                crate::convert::audio_matrix(
                    frame.channels,
                    self.channels,
                    self.format == SampleFormat::S16,
                )
                .ok_or_else(|| {
                    format!(
                        "暂不支持从 {} 声道混音到 {} 声道",
                        frame.channels, self.channels
                    )
                })?,
            )
        } else {
            None
        };
        // 同采样率的 16 位整数转换使用 Q15 权重，负样本也在加偏移后算术右移。
        let fixed = rate == self.rate
            && frame.format == SampleFormat::S16
            && self.format == SampleFormat::S16;
        let matrix = matrix.map(|mut m| {
            if fixed {
                for row in &mut m {
                    let mut error = 0.;
                    for w in row {
                        let value = *w * 32768. + error;
                        *w = value.round_ties_even();
                        error = value - *w;
                    }
                }
            }
            m
        });
        for group in frame.planes[0][..frame.samples * stride].chunks_exact(stride) {
            if let Some(m) = matrix.as_ref() {
                for row in &m[..self.channels as usize] {
                    let values = group.chunks_exact(bytes).zip(row);
                    let value = if fixed {
                        let sum = values
                            .map(|(b, w)| i64::from(i16::from_le_bytes([b[0], b[1]])) * *w as i64)
                            .sum::<i64>();
                        ((sum + 16384) >> 15).clamp(-32768, 32767) as f32 / 32768.
                    } else {
                        values.map(|(b, w)| read(b) * *w as f32).sum::<f32>()
                    };
                    samples.push(value);
                }
            } else {
                samples.extend(group.chunks_exact(bytes).map(read));
            }
        }
        if rate != self.rate {
            let rs = match &mut self.resampler {
                Some((_, rs)) => rs,
                None => {
                    &mut self
                        .resampler
                        .insert((
                            rate,
                            AudioResampler::new(rate, self.rate, self.channels, self.block_limit)?,
                        ))
                        .1
                }
            };
            samples = rs.process(&samples, false)?;
        }
        self.encode_trimmed(&samples, packets, available)
    }

    fn encode_trimmed(
        &mut self,
        samples: &[f32],
        packets: &mut Vec<Packet>,
        available: &mut usize,
    ) -> Result<(), String> {
        let Some((skip, left)) = &mut self.output_trim else {
            return self.encode(samples, packets, available);
        };
        let channels = usize::from(self.channels);
        let n = (samples.len() / channels) as u64;
        let first = n.min(*skip);
        let count = (n - first).min(*left);
        *skip -= first;
        *left -= count;
        self.done = *left == 0;
        self.encode(
            &samples[first as usize * channels..(first + count) as usize * channels],
            packets,
            available,
        )
    }

    fn encode(
        &mut self,
        samples: &[f32],
        packets: &mut Vec<Packet>,
        available: &mut usize,
    ) -> Result<(), String> {
        let count = samples.len() / self.channels as usize;
        if count == 0 {
            return Ok(());
        }
        match &mut self.encoder {
            Output::Packed(slot) => {
                let width = self.format.bytes_per_sample();
                let size = samples
                    .len()
                    .checked_mul(width)
                    .filter(|&n| n <= *available)
                    .ok_or("PCM 输出超过内存预算")?;
                let mut data = Vec::new();
                data.try_reserve_exact(size)
                    .map_err(|_| "无法分配 PCM 缓冲")?;
                if self.format == SampleFormat::F64 {
                    for &sample in samples {
                        data.extend_from_slice(&f64::from(sample).to_le_bytes());
                    }
                } else if width == 1 {
                    if let Some(table) = companding_table(self.codec) {
                        for &sample in samples {
                            let pcm = (sample * 32768.).round_ties_even() as i16;
                            data.push(table[(i32::from(pcm) + 32768) as usize >> 2]);
                        }
                    } else {
                        for &sample in samples {
                            let pcm = (sample * 32768.).round_ties_even() as i16;
                            data.push(((pcm >> 8) as u8) ^ 128);
                        }
                    }
                } else {
                    for &sample in samples {
                        let value = (sample * 2147483648.).round_ties_even() as i32;
                        data.extend_from_slice(&value.to_le_bytes()[4 - width..]);
                    }
                }
                *slot = Some(Packet::from_data(self.index, data));
            }
            Output::Aac(enc) => enc
                .push_pcm(samples, self.channels, self.rate)
                .map_err(|e| e.to_string())?,
            Output::Other(enc) => {
                let mut plane = Vec::with_capacity(samples.len() * self.format.bytes_per_sample());
                // 平面浮点按各声道的样本数取 16 的整倍数，尾部使用标量舍入。
                let group_end = if self.resampler.is_none()
                    && (self.planar_float
                        || (self.input_codec == CodecId::Aac && self.filters.is_none()))
                {
                    (count & !15) * usize::from(self.channels)
                } else {
                    0
                };
                for (i, &s) in samples.iter().enumerate() {
                    if self.format == SampleFormat::S16 {
                        let value = if i < group_end {
                            crate::aac::to_s16(s, self.channels)
                        } else {
                            (s * 32768.0).round_ties_even() as i16
                        };
                        plane.extend_from_slice(&value.to_le_bytes());
                    } else {
                        plane.extend_from_slice(&s.to_le_bytes());
                    }
                }
                enc.send_frame(&Frame::Audio(AudioFrame {
                    sample_rate: self.rate,
                    channels: self.channels,
                    format: self.format,
                    samples: count,
                    planes: vec![plane],
                    pts: Some(self.sent),
                }))
                .map_err(|e| e.to_string())?;
            }
        }
        self.sent += count as i64;
        self.drain(packets, available)
    }

    fn drain(&mut self, packets: &mut Vec<Packet>, available: &mut usize) -> Result<(), String> {
        loop {
            let mut packet = match &mut self.encoder {
                Output::Aac(enc) => match enc.next_packet() {
                    Ok(unit) => {
                        // AAC-LC 预热帧使用负时间戳，MP4 据此将首个有效采样定位到零。
                        let mut p = Packet::from_data(self.index, unit.data);
                        let pts = unit.pts - i64::from(enc.priming_samples());
                        p.pts = Some(pts);
                        p.duration = i64::from(unit.duration).min(self.sent - pts);
                        p
                    }
                    Err(rusty_aac::Error::Eof | rusty_aac::Error::Again) => break,
                    Err(e) => return Err(e.to_string()),
                },
                Output::Packed(slot) => match slot.take() {
                    Some(p) => p,
                    None => break,
                },
                Output::Other(enc) => match enc.receive_packet() {
                    Ok(p) => p,
                    Err(Error::Eof | Error::Again) => break,
                    Err(e) => return Err(e.to_string()),
                },
            };
            *available = available
                .checked_sub(packet.data.len() + size_of::<Packet>())
                .ok_or("单批音频输出超过内存预算")?;
            packet.stream_index = self.index;
            packet.time_base = Rational::new(1, self.rate as i32);
            packet.flags.keyframe = true;
            if matches!(
                self.codec,
                CodecId::Pcm | CodecId::PcmAlaw | CodecId::PcmMulaw
            ) {
                packet.duration = self.sent - self.written;
            } else if self.codec == CodecId::Opus {
                // 该编码器每包 20 ms。末包填充只用于编码，容器时长保留有效采样数。
                let delay = i64::from(self.opus_delay);
                let start = packet.pts.unwrap_or(self.written + delay);
                packet.pts = Some(start - delay);
                let full = i64::from(self.rate / 50);
                packet.duration = (self.sent - start).clamp(0, full);
                packet.discard_padding = (full - packet.duration) as u32;
            } else if self.codec == CodecId::Mp3 {
                // Xing / Info 是首尾更新的索引包，不占音频播放时长。
                let offset = match (self.rate >= 32_000, self.channels == 2) {
                    (true, true) => 36,
                    (false, false) => 13,
                    _ => 21,
                };
                let tag = matches!(packet.data.get(offset..offset + 4), Some(b"Xing" | b"Info"));
                packet.duration = if tag {
                    0
                } else if self.rate >= 32_000 {
                    1152
                } else {
                    576
                };
            }
            let pts = packet.pts.unwrap_or(self.written);
            packet.pts = Some(pts);
            packet.dts = Some(pts);
            self.written = pts + packet.duration;
            if matches!(
                self.codec,
                CodecId::Pcm | CodecId::PcmAlaw | CodecId::PcmMulaw
            ) && self.pcm_offset != 0
            {
                let adjusted = pts.checked_add(self.pcm_offset).ok_or("音频包时间戳越界")?;
                packet.pts = Some(adjusted);
                packet.dts = Some(adjusted);
            }
            packets.push(packet);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pcm(rate: u32, channels: u16) -> Stream {
        let mut input = Stream::new(0, CodecId::Pcm);
        input.sample_format = Some(SampleFormat::S16);
        input.sample_rate = rate;
        input.channels = channels;
        input.time_base = Rational::new(1, rate as i32);
        input
    }

    fn packet(samples: impl IntoIterator<Item = i16>) -> Packet {
        Packet::from_data(0, samples.into_iter().flat_map(i16::to_le_bytes).collect())
    }

    #[test]
    fn aac_container_and_priming_metadata() {
        let mut stream = Stream::new(0, CodecId::Aac);
        stream.channels = 2;
        stream.extradata = vec![0x12, 0x08];
        aac_parameters(&mut stream);
        assert_eq!((stream.channels, stream.sample_rate), (1, 44100));
        stream.extradata = vec![0x13, 0x90, 0x56, 0xe5, 0xa0];
        aac_parameters(&mut stream);
        assert_eq!((stream.channels, stream.sample_rate), (2, 44100));
        let payload = b"\xde\x04\0\0libfaac 1.28\0\0";
        assert!(faac_priming(payload));
        for i in 0..payload.len() {
            assert!(!faac_priming(&payload[..i]));
        }
        assert!(!faac_priming(b"\xde\x04\0\0libfaac 1.xx\0\0"));
        assert!(!faac_priming(b"\0\x04\0\0libfaac 1.28\0\0"));
    }

    #[test]
    fn coarse_packet_clock_preserves_samples_and_resets_at_gaps() {
        let ms = Rational::new(1, 1000);
        let aligned = |ts, prev| predicted_sample(ts, ms, 48000, f64::from(prev) / 48000.);
        assert_eq!(aligned(29, 1408), Some(1408));
        assert_eq!(aligned(50, 2432), Some(2424));
        assert_eq!(aligned(-50, -2432), Some(-2424));
        assert_eq!(aligned(100, 2432), None);
        assert_eq!(aligned(i64::MIN, 2432), None);
        assert_eq!(aligned(i64::MAX, 2432), None);
    }

    #[test]
    fn aac_draining_uses_a_valid_empty_core_block() {
        // 空谱块只为取回前一帧重叠区，在干净的状态下应解成完整的零值核心帧。
        for (channels, asc) in [(1, [0x12, 0x08]), (2, [0x12, 0x10])] {
            let mut dec = rusty_aac::AacDecoder::with_config_bytes(&asc).unwrap();
            let out = dec.decode(drain_spectrum(channels).unwrap(), None).unwrap();
            assert_eq!((out.channels, out.frames()), (channels, 1024));
            assert!(out.samples.iter().all(|v| *v == 0.));
        }
        assert_eq!(drain_spectrum(0), None);
        assert_eq!(drain_spectrum(6), None);
    }

    #[test]
    fn double_effects_feed_float_encoder_across_packet_boundaries() {
        crate::avutil::isolated(|| {
            let mut opts = Dictionary::new();
            opts.set("sample_fmt", "flt");
            opts.set("af", "aemphasis=type=cd,agate,tremolo,stereotools");
            let mut audio = Audio::new(
                &pcm(44100, 2),
                0,
                CodecId::Pcm,
                &opts,
                None,
                None,
                (0., None),
            )
            .unwrap()
            .0;
            let mut count = 0;
            for n in [15, 4096, 7] {
                let encoded = audio
                    .process(Some(&packet((0..n).flat_map(|_| [32767, -8192]))))
                    .unwrap();
                assert_eq!(encoded[0].pts, Some(count));
                assert_eq!(encoded[0].data.len(), n as usize * 8);
                assert!(
                    encoded[0]
                        .data
                        .as_chunks::<4>()
                        .0
                        .iter()
                        .all(|b| f32::from_le_bytes(*b).is_finite())
                );
                count += n;
            }
            assert!(audio.process(None).unwrap().is_empty());
        });
    }

    #[test]
    fn preserve_integer_pcm_lsb_and_reject_short_samples() {
        let mut source = pcm(44100, 1);
        source.sample_format = Some(SampleFormat::S32);
        for (format, skip) in [("s32", 0), ("s24", 1), ("s16", 2)] {
            let mut opts = Dictionary::new();
            opts.set("sample_fmt", format);
            let (mut audio, _) =
                Audio::new(&source, 0, CodecId::Pcm, &opts, None, None, (0., None)).unwrap();
            let values = [i32::MIN + 1, -1, 1, i32::MAX - 1];
            let input =
                Packet::from_data(0, values.into_iter().flat_map(i32::to_le_bytes).collect());
            let packets = audio.process(Some(&input)).unwrap();
            let expected: Vec<u8> = values
                .iter()
                .flat_map(|v| v.to_le_bytes().into_iter().skip(skip))
                .collect();
            assert_eq!(packets[0].data, expected);
            assert!(
                audio
                    .process(Some(&Packet::from_data(0, vec![0; 3])))
                    .is_err()
            );
        }
    }

    #[test]
    fn webm_opus_signals_the_overlap_and_drains_the_tail() {
        let opts = Dictionary::new();
        let (mut encoder, mut out) = Audio::new(
            &pcm(48000, 1),
            0,
            CodecId::Opus,
            &opts,
            None,
            None,
            (0., None),
        )
        .unwrap();
        encoder.matroska_opus(&mut out);
        assert_eq!(&out.extradata[10..12], &120u16.to_le_bytes());
        assert_eq!(out.codec_delay_ns, 2_500_000);
        let mut packets = encoder.process(Some(&packet([2000; 960]))).unwrap();
        packets.extend(encoder.process(None).unwrap());
        assert_eq!(packets.len(), 2);
        assert_eq!(packets[0].pts, Some(-120));
        assert_eq!(packets[1].pts, Some(840));
        assert_eq!(packets[1].duration, 120);
        assert_eq!(packets[1].discard_padding, 840);
        assert!(encoder.process(None).unwrap().is_empty());
    }
    #[test]
    fn webm_opus_does_not_trim_pre_skip_twice() {
        let opts = Dictionary::new();
        let (mut encoder, mut stream) = Audio::new(
            &pcm(48000, 1),
            0,
            CodecId::Opus,
            &opts,
            None,
            None,
            (0., None),
        )
        .unwrap();
        let mut pkts = encoder.process(Some(&packet([1000; 1920]))).unwrap();
        pkts.extend(encoder.process(None).unwrap());
        assert_eq!(pkts.len(), 2);
        stream.time_base = Rational::new(1, 1000);
        stream.extradata = b"OpusHead\x01\x01\x38\x01\x80\xbb\x00\x00\x00\x00\x00".to_vec();
        pkts[0].pts = Some(-7);
        pkts[1].pts = Some(14);
        pkts[1].discard_padding = 648;
        let (mut decoder, _) =
            Audio::new(&stream, 0, CodecId::Pcm, &opts, None, None, (0., None)).unwrap();
        let mut frames = Vec::new();
        for packet in &pkts {
            frames.extend(decoder.process(Some(packet)).unwrap())
        }
        frames.extend(decoder.process(None).unwrap());
        assert_eq!(frames.iter().map(|p| p.duration).sum::<i64>(), 960);
    }
    #[test]
    fn surround_downmix_uses_center_and_omits_subwoofer() {
        let (mut converter, _) = Audio::new(
            &pcm(48000, 6),
            0,
            CodecId::Pcm,
            &Dictionary::new(),
            None,
            Some(2),
            (0., None),
        )
        .unwrap();
        let out = converter
            .process(Some(&packet([0, 0, 12000, 0, 0, 0, 0, 0, 0, 12000, 0, 0])))
            .unwrap();
        assert_eq!(out.len(), 1);
        let data = &out[0].data;
        assert_eq!(data[0..2], data[2..4]);
        assert_ne!(data[0..2], [0; 2]);
        assert_eq!(data[4..8], [0; 4]);
    }
    #[test]
    fn trim_mix_and_reset_timestamps_across_packets() {
        let (mut audio, stream) = Audio::new(
            &pcm(8000, 2),
            3,
            CodecId::Pcm,
            &Dictionary::new(),
            None,
            Some(1),
            (2.0 / 8000.0, Some(5.0 / 8000.0)),
        )
        .unwrap();
        assert_eq!(stream.sample_format, Some(SampleFormat::S16));
        assert_eq!(stream.channels, 1);
        let a = audio.process(Some(&packet([0, 0, 1, 1, 6, 10]))).unwrap();
        let b = audio
            .process(Some(&packet([20, 30, 50, 60, 2, 3])))
            .unwrap();
        assert_eq!(a[0].data, packet([8]).data);
        assert_eq!(b[0].data, packet([25, 55]).data);
        assert_eq!(
            (a[0].pts, a[0].stream_index, a[0].duration),
            (Some(0), 3, 1)
        );
        assert_eq!(
            (b[0].pts, b[0].stream_index, b[0].duration),
            (Some(1), 3, 2)
        );
        assert!(audio.done);
        assert!(audio.process(None).unwrap().is_empty());
        assert!(audio.process(None).unwrap().is_empty());
        assert!(audio.process(Some(&packet([0, 0]))).is_err());
    }

    #[test]
    fn resampling_preserves_exact_duration_with_tail() {
        // 重采样工作区和 C 调用共用 av_max_alloc 配额，需和分配失败注入隔离。
        crate::avutil::isolated(check_resampling);
    }

    fn check_resampling() {
        let mut opts = Dictionary::new();
        opts.set("af", "volume=0.5,aresample=24000");
        let (mut audio, out) = Audio::new(
            &pcm(48000, 1),
            0,
            CodecId::Pcm,
            &opts,
            None,
            Some(2),
            (0.0, None),
        )
        .unwrap();
        assert_eq!(out.sample_rate, 24000);
        let mut packets = audio.process(Some(&packet([8000; 480]))).unwrap();
        let tail = audio.process(None).unwrap();
        assert!(!tail.is_empty());
        packets.extend(tail);
        assert_eq!(packets.iter().map(|p| p.data.len()).sum::<usize>(), 240 * 4);
        assert_eq!(packets.iter().map(|p| p.duration).sum::<i64>(), 240);
        // 原版单声道中置映射到左右声道各乘 1/√2，先衰减到 4000 再分配。
        assert_eq!(&packets[0].data[400..404], &packet([2828, 2828]).data);
    }

    #[test]
    fn aac_streams_before_drain_and_roundtrips() {
        let mut options = Dictionary::new();
        options.set("b", "96k");
        let (mut enc, stream) = Audio::new(
            &pcm(48000, 1),
            0,
            CodecId::Aac,
            &options,
            None,
            None,
            (0.0, None),
        )
        .unwrap();
        let tone = packet((0..4800).map(|n| ((n as f32 * 0.1).sin() * 10000.0) as i16));
        let mut encoded = enc.process(Some(&tone)).unwrap();
        assert!(!encoded.is_empty());
        encoded.extend(enc.process(None).unwrap());
        assert_eq!(encoded[0].pts, Some(-1024));
        assert_eq!(encoded[1].pts, Some(0));
        let last = encoded.last().unwrap();
        assert_eq!(last.pts.unwrap() + last.duration, 4800);
        let (mut dec, _) = Audio::new(
            &stream,
            0,
            CodecId::Pcm,
            &Dictionary::new(),
            None,
            None,
            (0.0, None),
        )
        .unwrap();
        let mut decoded = Vec::new();
        for p in &encoded {
            decoded.extend(dec.process(Some(p)).unwrap());
        }
        decoded.extend(dec.process(None).unwrap());
        assert_eq!(decoded.iter().map(|p| p.duration).sum::<i64>(), 4800);
        assert!(decoded.iter().any(|p| p.data.iter().any(|&b| b != 0)));
    }

    #[test]
    fn mp3_streams_without_holding_the_clip() {
        let mut opts = Dictionary::new();
        opts.set("b", "128k");
        let (mut enc, stream) = Audio::new(
            &pcm(24000, 1),
            0,
            CodecId::Mp3,
            &opts,
            None,
            None,
            (0.0, None),
        )
        .unwrap();
        let mut encoded = enc.process(Some(&packet([1000; 4096]))).unwrap();
        assert!(!encoded.is_empty());
        encoded.extend(enc.process(None).unwrap());
        assert_eq!(encoded[0].duration, 0);
        assert_eq!(encoded[1].pts, Some(0));
        assert_eq!(encoded[1].duration, 576);
        assert_eq!(encoded.last().unwrap().duration, 0);
        let header = FrameHeader::parse(encoded[1].data[..4].try_into().unwrap()).unwrap();
        assert_eq!(header.bitrate_kbps, 128);

        // 模拟 MP3 封装器将最后一个索引包覆盖至首帧，并在文件开头写入 ID3。
        let mut prefix = b"ID3\x04\0\0\0\0\0\x03abc".to_vec();
        assert_eq!(gapless(std::io::Cursor::new(&prefix)), None);
        prefix.extend_from_slice(&encoded.last().unwrap().data);
        let (skip, length) = gapless(std::io::Cursor::new(prefix)).unwrap();
        assert_eq!((length * 24000.0).round() as usize, 4096);
        let (mut dec, _) = Audio::new(
            &stream,
            0,
            CodecId::Pcm,
            &Dictionary::new(),
            None,
            None,
            (skip, Some(skip + length)),
        )
        .unwrap();
        let mut decoded = Vec::new();
        for p in &encoded[1..encoded.len() - 1] {
            decoded.extend(dec.process(Some(p)).unwrap());
        }
        decoded.extend(dec.process(None).unwrap());
        assert_eq!(decoded.iter().map(|p| p.duration).sum::<i64>(), 4096);
    }

    #[test]
    fn rejects_bad_rates_and_oversized_packets() {
        let opts = Dictionary::new();
        assert!(Audio::new(&pcm(0, 1), 0, CodecId::Pcm, &opts, None, None, (0.0, None)).is_err());
        let (mut audio, _) = Audio::new(
            &pcm(48000, 1),
            0,
            CodecId::Pcm,
            &opts,
            Some(1),
            None,
            (0.0, None),
        )
        .unwrap();
        assert!(audio.process(Some(&packet([1; 100]))).is_err());
        audio.packet_limit = 3;
        assert!(audio.process(Some(&packet([1, 2]))).is_err());
    }
}
