//! 解码预卷量使用输出采样数，容器定位使用各轨道自己的时间基。
use super::*;
use rff_codec_aac::rusty_aac::{AacDecoder, parse_adts};
use rff_core::Rational;
use rff_format::Demuxer;
use std::io::{BufReader, SeekFrom};

pub(crate) fn mp3_preroll(rate: u32, mono: bool) -> u32 {
    // Layer III 除合成滤波器历史和 IMDCT 重叠区外，还要回溯位储备池。
    let (frame, reservoir, side, bitrate) = if rate < 32000 {
        (576, 255u32, if mono { 9 } else { 17 }, 8 * 72000)
    } else {
        (1152, 511u32, if mono { 17 } else { 32 }, 32 * 144000)
    };
    if rate == 0 {
        return 0;
    }
    let main = (bitrate / rate).saturating_sub(6 + side);
    if main == 0 {
        return 0;
    }
    480 + 576 + reservoir.div_ceil(main) * frame
}

pub(crate) fn opus_samples(data: &[u8]) -> Option<i64> {
    let toc = *data.first()?;
    let count = match toc & 3 {
        0 => 1,
        3 => i64::from(*data.get(1)? & 63),
        _ => 2,
    };
    let mode = (toc >> 3) & 3;
    let frame = match toc >> 3 {
        0..=11 if mode == 3 => 2880,
        0..=11 => 480 << mode,
        12..=15 => 480 << (mode & 1),
        _ => 120 << mode,
    };
    let n = frame * count;
    (1..=5760).contains(&n).then_some(n)
}

// AudioSpecificConfig 中的帧长标记紧跟采样频率和声道配置。
// 频率可以直接用 24 位表示，扩展对象类型还会占用额外的 6 位。
#[derive(Clone, Copy)]
pub(super) struct AacConfig {
    object: u32,
    short: bool,
    core: u32,
    pub rate: Option<u32>,
}

impl AacConfig {
    pub fn parse(data: &[u8]) -> Option<Self> {
        let mut pos = 0usize;
        let mut read = |count: usize| -> Option<u32> {
            let mut v = 0;
            for _ in 0..count {
                v = v * 2 + u32::from((data.get(pos / 8)? >> (7 - pos % 8)) & 1);
                pos += 1;
            }
            Some(v)
        };
        let mut object = read(5)?;
        if object == 31 {
            object = 32 + read(6)?;
        }
        if read(4)? == 15 {
            read(24)?;
        }
        read(4)?;
        if matches!(object, 5 | 29) {
            if read(4)? == 15 {
                read(24)?;
            }
            read(5)?;
        }
        Some(Self {
            object,
            short: read(1)? != 0,
            core: rff_format::aac::asc_sample_rate(data)?,
            rate: rff_format::aac::asc_sbr_rate(data),
        })
    }

    pub fn profile(self, implicit: bool) -> Option<&'static str> {
        if self.object == 29 {
            return Some("HE-AACv2");
        }
        if implicit || self.rate.is_some() {
            return Some("HE-AAC");
        }
        match self.object {
            1 => Some("Main"),
            2 => Some("LC"),
            3 => Some("SSR"),
            4 => Some("LTP"),
            23 => Some("LD"),
            39 => Some("ELD"),
            42 => Some("xHE-AAC"),
            _ => None,
        }
    }

    pub fn frame(self) -> u64 {
        let normal = match (self.object, self.short) {
            (42, true) => 768,
            (_, true) => 960,
            _ => 1024,
        };
        if matches!(self.object, 23 | 39) {
            normal / 2
        } else {
            normal
        }
    }

    fn preroll(self, implicit: bool) -> u64 {
        let sbr = implicit || self.rate.is_some();
        let double = self.rate.map_or(implicit, |r| r > self.core);
        let frames = 1 + u64::from(sbr) + 2 * u64::from(self.object == 39);
        (self.frame() * frames) << u32::from(double)
    }
}

pub(super) fn preroll(s: &Stream, fmt: &str, sbr: bool) -> u64 {
    let declared = (s.seek_preroll_ns as u128 * u128::from(s.sample_rate) / 1_000_000_000)
        .min(u128::from(u32::MAX)) as u64;
    declared.max(match s.codec_id {
        CodecId::Mp3 => u64::from(mp3_preroll(s.sample_rate, s.channels == 1)),
        CodecId::Opus if fmt == "ogg" => 3840,
        CodecId::Aac => AacConfig::parse(&s.extradata)
            .map_or(if sbr { 4096 } else { 1024 }, |cfg| cfg.preroll(sbr)),
        _ => 0,
    })
}

pub(super) fn padding(s: &Stream) -> u64 {
    if s.codec_id == CodecId::Opus
        && s.extradata.starts_with(b"OpusHead")
        && s.extradata.len() >= 12
    {
        return u64::from(u16::from_le_bytes([s.extradata[10], s.extradata[11]]));
    }
    ((u128::from(s.codec_delay_ns) * u128::from(s.sample_rate) + 500_000_000) / 1_000_000_000)
        .min(u128::from(u32::MAX)) as u64
}

// 隐式 SBR 只能从访问单元中得知。只解码文件起始的少量 AAC 包，不改变读包游标。
pub(super) fn detect_sbr(s: &mut Stream, frames: impl Iterator<Item = Vec<u8>>) -> bool {
    let mut decoder = if s.extradata.is_empty() {
        AacDecoder::new()
    } else if let Ok(d) = AacDecoder::with_config_bytes(&s.extradata) {
        d
    } else {
        return false;
    };
    for frame in frames.take(3) {
        if let Ok(pcm) = decoder.decode(&frame, None)
            && pcm.frames() == 2048
            && pcm.sample_rate >= s.sample_rate
        {
            s.sample_rate = pcm.sample_rate;
            s.channels = pcm.channels;
            return true;
        }
    }
    false
}

pub(in crate::probe) fn itunes_padding(data: &[u8]) -> Option<u32> {
    let text = std::str::from_utf8(data.get(..27)?).ok()?;
    let mut parts = text.split_ascii_whitespace();
    u32::from_str_radix(parts.next()?, 16).ok()?;
    let n = u32::from_str_radix(parts.next()?, 16).ok()?;
    u32::from_str_radix(parts.next()?, 16).ok()?;
    (1..=384000).contains(&n).then_some(n)
}

pub(crate) fn id3_len(head: &[u8]) -> Option<usize> {
    if !head.starts_with(b"ID3") {
        return Some(0);
    }
    let bytes = head.get(6..10)?;
    if bytes.iter().any(|n| n & 0x80 != 0) {
        return None;
    }
    Some(
        10 + bytes.iter().fold(0usize, |n, &b| 128 * n + usize::from(b))
            + usize::from(head[5] & 16 != 0) * 10,
    )
}

pub(crate) fn mp3_padding(head: &[u8]) -> Option<u32> {
    let id3 = head.get(..id3_len(head)?.min(head.len()))?;
    let name = b"iTunSMPB\0";
    let pos = id3.windows(name.len()).position(|w| w == name)?;
    itunes_padding(&id3[pos + name.len()..]).map(|n| n + 529)
}

// 关闭解析器时直接按 ADTS 帧长输出，保留 CRC 与完整帧头。即使流从上一帧
// 中间开始，也只在有界前缀内重新同步。尾部 ID3v1 不属于音频帧。
pub(super) fn no_parse(mut file: File, opts: &Options, out: &mut impl Write) -> io::Result<i32> {
    use symphonia::core::meta::MetadataReader;
    if opts.frame.enabled() || opts.count_frames || !opts.intervals.is_empty() {
        return Err(invalid("未实现 ADTS noparse 解码或区间定位"));
    }
    opts.access.count(1)?;
    let size = file.metadata()?.len();
    let mut head = [0u8; 10];
    file.read_exact(&mut head)?;
    let start = id3_len(&head).ok_or_else(|| invalid("无效的 ID3v2 长度"))? as u64;
    let mut end = size;
    let mut tags = Vec::new();
    if size >= 128 {
        file.seek(SeekFrom::End(-128))?;
        let mut buf = [0; 128];
        file.read_exact(&mut buf)?;
        if buf.starts_with(b"TAG") {
            end -= 128;
            let input = MediaSourceStream::new(Box::new(io::Cursor::new(buf)), Default::default());
            let mut reader =
                symphonia::default::meta::Id3v1Reader::try_new(input, Default::default())
                    .map_err(invalid)?;
            for tag in &reader.read_all().map_err(invalid)?.revision.media.tags {
                let mut k = tag.raw.key.to_lowercase();
                if k == "year" {
                    k = "date".to_string();
                }
                if let RawValue::String(s) = &tag.raw.value
                    && !s.trim_end().is_empty()
                    && opts.format.tags.contains(&k)
                {
                    tags.push((k, s.trim_end().to_string()));
                }
            }
        }
    }
    file.seek(SeekFrom::Start(start))?;
    let cap = (end.saturating_sub(start) as usize)
        .min(65536)
        .min(crate::limits::memory_bytes() / 64);
    opts.access.allocation(cap)?;
    let mut prefix = vec![0; cap];
    file.read_exact(&mut prefix)?;
    let (shift, header) = prefix
        .windows(7)
        .enumerate()
        .find_map(|(i, h)| {
            let v = parse_adts(h).ok()?;
            (v.frame_length > v.header_len).then_some((i, v))
        })
        .ok_or_else(|| invalid("未找到 ADTS 同步字"))?;
    let offset = start + shift as u64;
    let (mut reader, _) = AdtsReader::open(file, offset)?;
    let stream = &reader.stream.clone();
    opts.access.header(std::slice::from_ref(stream))?;
    let mut report = Report::default();
    let mut events = Events::new(opts, out)?;
    let mut count = 0u64;
    if opts.select.matches("audio", &mut 0) {
        if opts.count_packets || opts.packet.enabled() {
            while reader.next_pos < end {
                let p = reader.read_packet().map_err(invalid)?;
                if reader.next_pos > end {
                    return Err(invalid("ADTS 包跨过音频结束位置"));
                }
                count += 1;
                if opts.packet.enabled() {
                    let mut info = Info::new(&p, stream, Some(reader.pos), p.data.len());
                    info.key = true;
                    events.write_row("packet", info.packet(stream, opts, &p.data)?)?;
                }
            }
        }
        if opts.stream.enabled() {
            let mut row = Row::default();
            row.add("index", 0);
            row.add("codec_name", "aac");
            if !opts.bitexact {
                row.add("codec_long_name", "AAC (Advanced Audio Coding)");
            }
            if opts.bitexact {
                row.add("profile", header.object_type - 1);
            } else {
                row.add(
                    "profile",
                    ["Main", "LC", "SSR", "LTP"][usize::from(header.object_type - 1)],
                );
            }
            row.add("level", -99);
            row.add("codec_type", "audio");
            row.add("codec_tag_string", "[0][0][0][0]");
            row.add("codec_tag", "0x0000");
            row.add(
                "mime_codec_string",
                format!("mp4a.40.{}", header.object_type),
            );
            row.add("sample_fmt", "fltp");
            row.add("sample_rate", stream.sample_rate.to_string());
            row.add("channels", stream.channels);
            row.add(
                "channel_layout",
                match stream.channels {
                    1 => "mono",
                    2 => "stereo",
                    3 => "3.0",
                    4 => "4.0",
                    5 => "5.0",
                    6 => "5.1",
                    8 => "7.1",
                    _ => "unknown",
                },
            );
            row.add("bits_per_sample", 0);
            row.add("initial_padding", 0);
            row.add("seek_preroll", preroll(stream, "aac", false));
            row.add("id", Value::Null);
            row.add("r_frame_rate", "0/0");
            row.add("avg_frame_rate", "0/0");
            row.add("time_base", stream.time_base.to_string());
            for k in [
                "start_pts",
                "start_time",
                "duration_ts",
                "duration",
                "bit_rate",
                "max_bit_rate",
                "bits_per_raw_sample",
                "nb_frames",
                "nb_read_frames",
            ] {
                row.add(k, Value::Null);
            }
            row.add("nb_read_packets", (count > 0).then(|| count.to_string()));
            let flags = DISPOSITIONS
                .into_iter()
                .filter(|k| opts.stream.disposition.contains(k))
                .map(|k| (k.to_string(), json!(0)))
                .collect();
            row.finish(&opts.stream, Map::new(), flags);
            report.streams.push(row);
        }
    }
    let mut fmt = Row::default();
    fmt.add("filename", opts.filename());
    fmt.add("nb_streams", 1);
    fmt.add("nb_programs", 0);
    fmt.add("nb_stream_groups", 0);
    fmt.add("format_name", "aac");
    if !opts.bitexact {
        fmt.add("format_long_name", "raw ADTS AAC (Advanced Audio Coding)");
    }
    fmt.add("start_time", Value::Null);
    fmt.add("duration", Value::Null);
    fmt.add("size", size.to_string());
    fmt.add("bit_rate", Value::Null);
    fmt.add("probe_score", 0);
    fmt.finish(&opts.format, Map::new(), Map::new());
    for (k, v) in tags {
        add_tag(&mut fmt, &k, &v, opts);
    }
    report.format = Some(fmt);
    events.finish(report)?;
    Ok(0)
}

pub(crate) struct AdtsReader<F: Read + Seek + Send> {
    reader: BufReader<F>,
    start: u64,
    pub(crate) pos: u64,
    next_pos: u64,
    stream: Stream,
    next: i64,
}

impl<F: Read + Seek + Send> AdtsReader<F> {
    pub fn open(mut file: F, offset: u64) -> io::Result<(Self, bool)> {
        file.seek(SeekFrom::Start(offset))?;
        let mut reader = BufReader::new(file);
        let mut h = [0; 7];
        reader.read_exact(&mut h)?;
        let header = parse_adts(&h).map_err(invalid)?;
        let mut stream = Stream::new(0, CodecId::Aac);
        stream.sample_rate = header.sample_rate;
        stream.channels = header.channels;
        stream.time_base = Rational::new(1, 28_224_000);
        reader.seek(SeekFrom::Start(offset))?;
        let mut input = Self {
            start: offset,
            pos: offset,
            next_pos: offset,
            reader,
            stream: stream.clone(),
            next: 0,
        };
        let sbr = detect_sbr(
            &mut stream,
            std::iter::from_fn(|| input.read_packet().ok().map(|p| p.data)),
        );
        input.reader.seek(SeekFrom::Start(offset))?;
        input.next = 0;
        input.next_pos = offset;
        input.pos = offset;
        input.stream = stream;
        Ok((input, sbr))
    }

    // 逐帧扫描时复用读包器，不按请求的时间长度分配索引。失败时退回原位置。
    pub(crate) fn seek_packet(&mut self, ts: i64, backward: bool) -> io::Result<bool> {
        let old = (self.next_pos, self.next, self.pos);
        let result = self.locate(ts, backward);
        if !matches!(result, Ok(true)) {
            self.reader.seek(SeekFrom::Start(old.0))?;
            self.next_pos = old.0;
            self.next = old.1;
            self.pos = old.2;
        }
        result
    }
    fn locate(&mut self, ts: i64, backward: bool) -> io::Result<bool> {
        self.reader.seek(SeekFrom::Start(self.start))?;
        self.next = 0;
        self.next_pos = self.start;
        for _ in 0..(crate::limits::memory_bytes() / 128).min(1_000_000) {
            let at = self.next;
            match self.read_packet() {
                Ok(_) => (),
                Err(Error::Eof) => return Ok(false),
                Err(e) => return Err(invalid(e)),
            }
            if (backward && at <= ts && self.next > ts) || (!backward && at >= ts) {
                self.reader.seek(SeekFrom::Start(self.pos))?;
                self.next_pos = self.pos;
                self.next = at;
                return Ok(true);
            }
            if backward && at > ts {
                return Ok(false);
            }
        }
        Err(io::ErrorKind::OutOfMemory.into())
    }
}

impl<F: Read + Seek + Send> Demuxer for AdtsReader<F> {
    fn read_header(&mut self) -> rff_core::Result<Vec<Stream>> {
        Ok(vec![self.stream.clone()])
    }
    fn read_packet(&mut self) -> rff_core::Result<Packet> {
        self.pos = self.next_pos;
        let mut h = [0; 7];
        if self.reader.read(&mut h[..1])? == 0 {
            return Err(Error::Eof);
        }
        self.reader.read_exact(&mut h[1..])?;
        let header = parse_adts(&h).map_err(|_| Error::invalid("无效的 ADTS 包头"))?;
        if header.frame_length <= header.header_len {
            return Err(Error::invalid("空 ADTS 包"));
        }
        let mut data = vec![0; header.frame_length];
        data[..7].copy_from_slice(&h);
        let mut filled = 7;
        while filled < header.frame_length {
            let n = self.reader.read(&mut data[filled..])?;
            if n == 0 {
                break;
            }
            filled += n;
        }
        if filled <= header.header_len {
            return Err(Error::Eof);
        }
        data.truncate(filled);
        self.next_pos = self.next_pos.saturating_add(data.len() as u64);
        let mut packet = Packet::from_data(0, data);
        packet.time_base = self.stream.time_base;
        packet.flags.keyframe = true;
        packet.pts = Some(self.next);
        packet.dts = packet.pts;
        packet.duration =
            28_224_000 * 1024 * i64::from(1 + (h[6] & 3)) / i64::from(header.sample_rate);
        self.next = self.next.saturating_add(packet.duration);
        Ok(packet)
    }
}

// CAF 的 pakt 记录了首尾填充和变长包长度。只给压缩音频读取有上限的长度表。
pub(crate) struct CafReader {
    metadata: rff_core::Dictionary,
    file: BufReader<File>,
    stream: Stream,
    sizes: std::vec::IntoIter<usize>,
    // 等长包直接记录剩余字节与包长，PCM 按 4096 字节聚合，无需每个样本分配一项。
    fixed: Option<(u64, u32)>,
    priming: u32,
    pub(crate) copy_side_data: bool,
    pts: i64,
    frame: i64,
}
impl CafReader {
    // CAF 的预跳过量为 32 位，OpusHead 只有 16 位。解码前仅跳过完全处于
    // 超额预卷内的整包，其余预卷仍交给解码器，原始探测继续报告完整延迟。
    pub(crate) fn fit_opus_header(&mut self) -> io::Result<()> {
        if self.pts >= -i64::from(u16::MAX) {
            return Ok(());
        }
        if !self.stream.extradata.starts_with(b"OpusHead") || self.frame > i64::from(u16::MAX) {
            return Err(invalid("无效的 CAF Opus 预卷"));
        }
        while self.pts < -i64::from(u16::MAX) {
            let size = self
                .sizes
                .next()
                .ok_or_else(|| invalid("CAF 预卷超出音频长度"))?;
            self.file.seek_relative(size as i64)?;
            self.pts += self.frame;
        }
        let skip = (-self.pts) as u16;
        self.stream.extradata[10..12].copy_from_slice(&skip.to_le_bytes());
        self.stream.codec_delay_ns = u64::from(skip) * 1_000_000_000 / 48_000;
        Ok(())
    }

    pub fn open(mut file: File, head: &[u8], len: u64) -> io::Result<(Self, u64)> {
        let invalid_table = || invalid("CAF 包索引无效");
        if head.len() < 52
            || !head.starts_with(b"caff\0\x01")
            || &head[8..12] != b"desc"
            || head[12..20] != 32u64.to_be_bytes()
        {
            return Err(invalid_table());
        }
        let mut s = Stream::new(
            0,
            match head.get(28..32) {
                Some(b"opus") => CodecId::Opus,
                Some(b"aac ") => CodecId::Aac,
                Some(b"ima4") => CodecId::AdpcmImaQt,
                Some(b"ilbc") => CodecId::None,
                Some(b"lpcm") => CodecId::Pcm,
                _ => return Err(invalid_table()),
            },
        );
        let u32_at = |d: &[u8], i| u32::from_be_bytes([d[i], d[i + 1], d[i + 2], d[i + 3]]);
        let rate =
            f64::from_bits((u64::from(u32_at(head, 20)) << 32) | u64::from(u32_at(head, 24)));
        let channels = u32_at(head, 44);
        let bytes = u32_at(head, 36);
        let frame = u32_at(head, 40);
        if !(1.0..=384000.).contains(&rate)
            || !(1..=8).contains(&channels)
            || frame == 0
            || frame > 8192
        {
            return Err(invalid_table());
        }
        s.channels = channels as u16;
        s.sample_rate = rate as u32;
        s.time_base = Rational::new(1, s.sample_rate as i32);
        s.media_type = MediaType::Audio;
        s.codec_tag = Some(head[28..32].try_into().map_err(invalid)?);
        match &head[28..32] {
            b"ilbc" if channels != 1 || !matches!((bytes, frame), (38, 160) | (50, 240)) => {
                return Err(invalid_table());
            }
            b"ima4" if bytes != channels * 34 || frame != 64 => return Err(invalid_table()),
            b"lpcm" => {
                let flags = u32_at(head, 32);
                let bits = u32_at(head, 48);
                let kind = match (flags & 1, bits) {
                    (0, 8) => "s8",
                    (0, 16) => "s16",
                    (0, 24) => "s24",
                    (0, 32) => "s32",
                    (1, 32) => "f32",
                    (1, 64) => "f64",
                    _ => return Err(invalid_table()),
                };
                if bytes != bits / 8 * channels || frame != 1 {
                    return Err(invalid_table());
                }
                let order = if bits == 8 {
                    ""
                } else if flags & 2 == 0 {
                    "be"
                } else {
                    "le"
                };
                s.codec_string = Some(format!("pcm_{kind}{order}"));
            }
            _ => {}
        }
        let mut pos = 8u64;
        let mut data = None;
        let mut index = None;
        let mut metadata = rff_core::Dictionary::new();
        for _ in 0..4096 {
            if pos.saturating_add(12) > len {
                break;
            }
            file.seek(SeekFrom::Start(pos))?;
            let mut name = [0; 4];
            let mut size = [0; 8];
            file.read_exact(&mut name)?;
            file.read_exact(&mut size)?;
            pos += 12;
            let size = u64::from_be_bytes(size);
            if size > len - pos {
                return Err(invalid_table());
            }
            match &name {
                b"kuki" if s.codec_tag == Some(*b"ilbc") => {
                    if size > 65536 {
                        return Err(invalid_table());
                    }
                    s.extradata.resize(size as usize, 0);
                    file.read_exact(&mut s.extradata)?;
                }
                b"info" if metadata.is_empty() && (4..=65536).contains(&size) => {
                    // CAF info 的键和值均以零字节终止，单块大小和标签数独立设限。
                    let mut block = vec![0; size as usize];
                    file.read_exact(&mut block)?;
                    let mut fields = block[4..].split(|&v| v == 0);
                    for _ in 0..u32_at(&block, 0).min(1024) {
                        let (Some(key), Some(value)) = (fields.next(), fields.next()) else {
                            break;
                        };
                        if let (Ok(k), Ok(v)) =
                            (std::str::from_utf8(key), std::str::from_utf8(value))
                            && !k.is_empty()
                            && !k.contains('=')
                        {
                            metadata.set(k, v);
                        }
                    }
                }
                b"data" if size >= 4 => data = Some((pos + 4, size - 4)),
                b"pakt" if size >= 24 => index = Some((pos, size)),
                _ => {}
            }
            pos += size;
        }
        let (start, available) = data.ok_or_else(invalid_table)?;
        let mut pakt = [0; 24];
        let length = if let Some((offset, length)) = index {
            file.seek(SeekFrom::Start(offset))?;
            file.read_exact(&mut pakt)?;
            length
        } else if bytes > 0 {
            0
        } else {
            return Err(invalid_table());
        };
        let n = u64::from_be_bytes(pakt[..8].try_into().map_err(invalid)?);
        let priming = u32_at(&pakt, 16);
        let remainder = u32_at(&pakt, 20);
        if priming > i32::MAX as u32 || remainder > i32::MAX as u32 {
            return Err(invalid_table());
        }
        let delay = i64::from(priming);
        if s.codec_id == CodecId::Opus && channels <= 2 {
            let mut head = b"OpusHead".to_vec();
            head.extend([1, channels as u8]);
            head.extend((delay.min(i64::from(u16::MAX)) as u16).to_le_bytes());
            head.extend(s.sample_rate.to_le_bytes());
            head.extend([0; 3]);
            s.extradata = head;
        }
        s.codec_delay_ns = delay as u64 * 1_000_000_000 / u64::from(s.sample_rate);
        if bytes > 0 {
            if bytes > 65536 || (frame == 1 && bytes > 4096) {
                return Err(invalid_table());
            }
            let count = available / u64::from(bytes);
            let n = if n == 0 { count } else { n };
            if n > count {
                return Err(invalid_table());
            }
            let total = n.checked_mul(u64::from(frame)).ok_or_else(invalid_table)?;
            let tail = if remainder < frame { remainder } else { 0 };
            s.duration = Some(
                total
                    .checked_sub(u64::from(priming) + u64::from(tail))
                    .and_then(|n| i64::try_from(n).ok())
                    .ok_or_else(invalid_table)?,
            );
            s.nb_frames = Some(total);
            if index.is_none() && frame == 1 {
                // 缺少 pakt 时上游按从首包到文件尾的字节数估时长。读包仍受 data 块边界约束。
                let raw = len.saturating_sub(start);
                s.duration = Some(
                    i64::try_from((u128::from(raw) + u128::from(bytes / 2)) / u128::from(bytes))
                        .map_err(invalid)?,
                );
            }
            file.seek(SeekFrom::Start(start))?;
            return Ok((
                Self {
                    file: BufReader::new(file),
                    metadata,
                    stream: s,
                    sizes: Vec::new().into_iter(),
                    fixed: Some((n * u64::from(bytes), bytes)),
                    priming,
                    copy_side_data: false,
                    pts: -delay,
                    frame: i64::from(frame),
                },
                start,
            ));
        }
        if n == 0
            || n > available
            || n > (crate::limits::memory_bytes() / 256) as u64
            || (bytes == 0 && n > length - 24)
        {
            return Err(invalid_table());
        }
        s.duration = Some(i64::from_be_bytes(pakt[8..16].try_into().map_err(invalid)?));
        let mut sizes = Vec::new();
        sizes.try_reserve_exact(n as usize).map_err(invalid)?;
        let mut remaining = available;
        let mut reader = BufReader::new(file.take(length - 24));
        for _ in 0..n {
            let mut k = u64::from(bytes);
            if bytes == 0 {
                loop {
                    let mut b = [0];
                    reader.read_exact(&mut b)?;
                    k = k * 128 + u64::from(b[0] & 127);
                    if k > 65536 {
                        return Err(invalid_table());
                    }
                    if b[0] & 128 == 0 {
                        break;
                    }
                    if k == 0 {
                        return Err(invalid_table());
                    }
                }
            }
            if !(1..=65536).contains(&k) || k > remaining {
                return Err(invalid_table());
            }
            remaining -= k;
            sizes.push(k as usize);
        }
        let mut file = reader.into_inner().into_inner();
        file.seek(SeekFrom::Start(start))?;
        Ok((
            Self {
                file: BufReader::new(file),
                metadata,
                stream: s,
                sizes: sizes.into_iter(),
                fixed: None,
                priming,
                copy_side_data: false,
                pts: -delay,
                frame: i64::from(frame),
            },
            start,
        ))
    }
}
impl Demuxer for CafReader {
    fn metadata(&self) -> Option<&rff_core::Dictionary> {
        Some(&self.metadata)
    }
    fn read_header(&mut self) -> rff_core::Result<Vec<Stream>> {
        Ok(vec![self.stream.clone()])
    }
    fn read_packet(&mut self) -> rff_core::Result<Packet> {
        let (size, frame, last) = if let Some((left, unit)) = &mut self.fixed {
            let unit = u64::from(*unit);
            let count = if self.frame == 1 { 4096 / unit } else { 1 };
            let size = (*left).min(count * unit);
            if size == 0 {
                return Err(Error::Eof);
            }
            *left -= size;
            (size as usize, self.frame * (size / unit) as i64, *left == 0)
        } else {
            let size = self.sizes.next().ok_or(Error::Eof)?;
            (size, self.frame, self.sizes.len() == 0)
        };
        let mut data = vec![0; size];
        self.file.read_exact(&mut data)?;
        let mut p = Packet::from_data(0, data);
        p.pts = Some(self.pts);
        p.dts = p.pts;
        p.time_base = self.stream.time_base;
        p.flags.keyframe = true;
        p.duration = frame;
        if last && let Some(total) = self.stream.duration {
            p.duration = total.saturating_sub(self.pts).clamp(0, frame);
            p.discard_padding = (frame - p.duration) as u32;
        }
        let skip = [std::mem::take(&mut self.priming), p.discard_padding];
        if self.copy_side_data && skip != [0, 0] {
            crate::media::trim::set_skip(&mut p, skip);
        }
        self.pts = self.pts.saturating_add(frame);
        Ok(p)
    }
}

// 首个非末尾数据页的 granule 减去页内样本数才是 Opus 的起始位置。
// 未完成的包、跨页首包和单页末尾裁剪无法据此推导偏移，保留默认起点。
pub(super) fn opus_origin(file: &mut File, pages: &[(i64, u64)]) -> io::Result<i64> {
    let [(end, pos), _, ..] = pages else {
        return Ok(0);
    };
    file.seek(SeekFrom::Start(*pos))?;
    let mut head = [0; 27];
    file.read_exact(&mut head)?;
    if head[5] & 5 != 0 {
        return Ok(0);
    }
    let mut laces = [0; 255];
    let n = usize::from(head[26]);
    file.read_exact(&mut laces[..n])?;
    let mut payload = vec![0; laces[..n].iter().map(|&b| usize::from(b)).sum()];
    file.read_exact(&mut payload)?;
    let mut start = 0;
    let mut cursor = 0;
    let mut samples = 0;
    for &size in &laces[..n] {
        cursor += usize::from(size);
        if size < 255 {
            let Some(n) = opus_samples(&payload[start..cursor]) else {
                return Ok(0);
            };
            samples += n;
            start = cursor;
        }
    }
    Ok(if start == cursor {
        end.saturating_sub(samples).max(0)
    } else {
        0
    })
}

// Ogg 以页为单位定位，页尾 granule 表示本页所有包结束时的采样位置。
pub(crate) fn ogg_pages(file: &mut File, len: u64) -> io::Result<Vec<(i64, u64)>> {
    let mut pos = 0;
    let mut pages = Vec::new();
    let mut serial = None;
    for _ in 0..(crate::limits::memory_bytes() / 2048).min(65536) {
        if pos + 27 > len {
            break;
        }
        file.seek(SeekFrom::Start(pos))?;
        let mut head = [0; 27];
        file.read_exact(&mut head)?;
        if !head.starts_with(b"OggS\0") {
            break;
        }
        let id = u32::from_le_bytes(head[14..18].try_into().map_err(invalid)?);
        let granule = i64::from_le_bytes(head[6..14].try_into().map_err(invalid)?);
        let mut lengths = [0; 255];
        let n = usize::from(head[26]);
        file.read_exact(&mut lengths[..n])?;
        if *serial.get_or_insert(id) == id && granule > 0 {
            pages.push((granule, pos));
        }
        pos += 27 + n as u64 + lengths[..n].iter().map(|&x| u64::from(x)).sum::<u64>();
    }
    Ok(pages)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn aac_frame_length_and_sbr_rate_control_preroll() {
        for (data, name, preroll) in [
            (&[0x11, 0x84][..], "LC", 960),
            (&[0xf8, 0xe6, 0x40, 0], "ELD", 1536),
            (&[0x13, 0x10, 0x56, 0xe5, 0x98], "HE-AAC", 4096),
            (&[0x11, 0x90, 0x56, 0xe5, 0x98], "HE-AAC", 2048),
        ] {
            let cfg = AacConfig::parse(data).unwrap();
            assert_eq!(cfg.profile(false), Some(name));
            assert_eq!(cfg.preroll(false), preroll);
        }
        assert!(AacConfig::parse(&[0xf8, 0xe6]).is_none());
    }

    #[test]
    fn reservoir_and_preskip_depend_on_stream_parameters() {
        assert_eq!(mp3_preroll(44100, false), 10272);
        assert_eq!(mp3_preroll(44100, true), 9120);
        assert_eq!(mp3_preroll(0, true), 0);
        let mut s = Stream::new(0, CodecId::Opus);
        s.sample_rate = 48000;
        s.codec_delay_ns = 6_500_000;
        assert_eq!(padding(&s), 312);
        assert_eq!(preroll(&s, "caf", false), 0);
        assert_eq!(preroll(&s, "ogg", false), 3840);
        s.seek_preroll_ns = 100_000_000;
        assert_eq!(preroll(&s, "matroska", false), 4800);
    }

    #[test]
    fn opus_toc_rejects_truncated_and_oversized_frames() {
        assert_eq!(opus_samples(&[0xf8]), Some(960));
        assert_eq!(opus_samples(&[0x18]), Some(2880));
        assert_eq!(opus_samples(&[0x19]), Some(5760));
        assert_eq!(opus_samples(&[0x1b, 3]), None);
        assert_eq!(opus_samples(&[0xfb]), None);
        assert_eq!(opus_samples(&[0xfb, 0]), None);
    }

    #[test]
    fn itunes_padding_cannot_read_past_id3() {
        let mut head = b"ID3\x03\0\0\0\0\0\0iTunSMPB\0 00000000 00000210 0000086A".to_vec();
        assert_eq!(mp3_padding(&head), None);
        head[9] = (head.len() - 10) as u8;
        assert_eq!(mp3_padding(&head), Some(1057));
        head[9] = 128;
        assert_eq!(mp3_padding(&head), None);
    }
}
