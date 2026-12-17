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

pub(super) fn preroll(s: &Stream, fmt: &str, sbr: bool) -> u64 {
    let declared = (s.seek_preroll_ns as u128 * u128::from(s.sample_rate) / 1_000_000_000)
        .min(u128::from(u32::MAX)) as u64;
    declared.max(match s.codec_id {
        CodecId::Mp3 => u64::from(mp3_preroll(s.sample_rate, s.channels == 1)),
        CodecId::Opus if fmt == "ogg" => 3840,
        CodecId::Aac if sbr => 4096,
        CodecId::Aac => 1024,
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
        self.reader.read_exact(&mut data[7..])?;
        self.next_pos = self.next_pos.saturating_add(data.len() as u64);
        let mut packet = Packet::from_data(0, data);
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
    pts: i64,
    frame: i64,
}
impl CafReader {
    pub fn open(mut file: File, head: &[u8], len: u64) -> io::Result<(Self, u64)> {
        let invalid_table = || invalid("CAF 包索引无效");
        let mut s = Stream::new(
            0,
            match head.get(28..32) {
                Some(b"opus") => CodecId::Opus,
                Some(b"aac ") => CodecId::Aac,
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
        let (offset, length) = index.ok_or_else(invalid_table)?;
        file.seek(SeekFrom::Start(offset))?;
        let mut pakt = [0; 24];
        file.read_exact(&mut pakt)?;
        let n = u64::from_be_bytes(pakt[..8].try_into().map_err(invalid)?);
        let delay = i64::from(u32_at(&pakt, 16));
        if s.codec_id == CodecId::Opus && channels <= 2 && delay <= i64::from(u16::MAX) {
            let mut head = b"OpusHead".to_vec();
            head.extend([1, channels as u8]);
            head.extend((delay as u16).to_le_bytes());
            head.extend(s.sample_rate.to_le_bytes());
            head.extend([0; 3]);
            s.extradata = head;
        }
        s.codec_delay_ns = delay as u64 * 1_000_000_000 / u64::from(s.sample_rate);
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
        let size = self.sizes.next().ok_or(Error::Eof)?;
        let mut data = vec![0; size];
        self.file.read_exact(&mut data)?;
        let mut p = Packet::from_data(0, data);
        p.pts = Some(self.pts);
        p.dts = p.pts;
        p.duration = self.frame;
        if self.sizes.len() == 0
            && let Some(total) = self.stream.duration
        {
            p.duration = total.saturating_sub(self.pts).clamp(0, self.frame);
            p.discard_padding = (self.frame - p.duration) as u32;
        }
        self.pts = self.pts.saturating_add(self.frame);
        Ok(p)
    }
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
