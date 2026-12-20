//! AVFormat 的 WAV、AU 输入按原有采样字节返回。24 位数据不能在解复用阶段
//! 转成浮点，否则包大小、文件偏移以及下游解码器看到的编码都会改变。
use super::*;

pub(super) struct Header {
    stream: Stream,
    start: u64,
    count: u64,
    align: u64,
}

impl Header {
    pub(super) fn parse(head: &[u8], len: u64) -> Option<Self> {
        if head.get(..4)? != b"RIFF" || head.get(8..12)? != b"WAVE" {
            return None;
        }
        let mut at = 12;
        let mut format = None;
        while at + 8 <= head.len() {
            let tag = &head[at..at + 4];
            let size = u32::from_le_bytes(head.get(at + 4..at + 8)?.try_into().ok()?) as usize;
            at += 8;
            if tag == b"fmt " && size >= 16 {
                let fmt = head.get(at..at.checked_add(size)?)?;
                let mut code = u16::from_le_bytes(fmt[0..2].try_into().ok()?);
                if code == 0xfffe {
                    if fmt.get(26..40)? != [0, 0, 0, 0, 16, 0, 128, 0, 0, 170, 0, 56, 155, 113] {
                        return None;
                    }
                    code = u16::from_le_bytes(fmt[24..26].try_into().ok()?);
                }
                let channels = u16::from_le_bytes(fmt[2..4].try_into().ok()?);
                let rate = u32::from_le_bytes(fmt[4..8].try_into().ok()?);
                let align = u16::from_le_bytes(fmt[12..14].try_into().ok()?);
                let bits = u16::from_le_bytes(fmt[14..16].try_into().ok()?);
                if !(1..=64).contains(&channels)
                    || !(1..=768000).contains(&rate)
                    || channels.checked_mul(bits / 8)? != align
                {
                    return None;
                }
                let (codec, sample) = match (code, bits) {
                    (1, 8) => (CodecId::Pcm, SampleFormat::U8),
                    (1, 16) => (CodecId::Pcm, SampleFormat::S16),
                    (1, 24) => (CodecId::Pcm, SampleFormat::S24),
                    (1, 32) => (CodecId::Pcm, SampleFormat::S32),
                    (3, 32) => (CodecId::Pcm, SampleFormat::F32),
                    (3, 64) => (CodecId::Pcm, SampleFormat::F64),
                    (6, 8) => (CodecId::PcmAlaw, SampleFormat::S16),
                    (7, 8) => (CodecId::PcmMulaw, SampleFormat::S16),
                    _ => return None,
                };
                let mut s = Stream::new(0, codec);
                s.media_type = MediaType::Audio;
                s.sample_format = Some(sample);
                s.channels = channels;
                s.sample_rate = rate;
                s.codec_tag = Some(u32::from(code).to_le_bytes());
                s.time_base = rff_core::Rational::new(1, rate as i32);
                format = Some((s, u64::from(align)));
            } else if tag == b"data" {
                let (mut stream, align) = format?;
                let start = at as u64;
                let bytes = len.checked_sub(start)?.min(size as u64);
                if !bytes.is_multiple_of(align) {
                    return None;
                }
                let count = bytes / align;
                stream.duration = Some(count as i64);
                return Some(Self {
                    stream,
                    start,
                    count,
                    align,
                });
            }
            at = at.checked_add(size)?.checked_add(size % 2)?;
        }
        None
    }
}

pub(super) static AU: rff_format::Format = rff_format::Format {
    name: "au",
    long_name: "Sun AU",
    extensions: &["au", "snd"],
    demuxer: None,
    muxer: None,
    muxer_path: None,
    probe: None,
    mux_caps: rff_format::MuxCaps::NONE,
};

impl Header {
    pub(super) fn au(head: &[u8], len: u64) -> Option<Self> {
        if head.get(..4)? != b".snd" {
            return None;
        }
        let field = |offset: usize| {
            Some(u32::from_be_bytes(
                head.get(offset..offset + 4)?.try_into().ok()?,
            ))
        };
        let start = u64::from(field(4)?);
        let size = field(8)?;
        let code = field(12)?;
        let rate = field(16)?;
        let channels = field(20)?;
        if start < 24
            || start > len
            || !(1..=768000).contains(&rate)
            || !(1..=64).contains(&channels)
        {
            return None;
        }
        let (codec, sample, width) = match code {
            1 => (CodecId::PcmMulaw, SampleFormat::S16, 1),
            2 => (CodecId::Pcm, SampleFormat::U8, 1),
            3 => (CodecId::Pcm, SampleFormat::S16, 2),
            4 => (CodecId::Pcm, SampleFormat::S24, 3),
            5 => (CodecId::Pcm, SampleFormat::S32, 4),
            6 => (CodecId::Pcm, SampleFormat::F32, 4),
            7 => (CodecId::Pcm, SampleFormat::F64, 8),
            27 => (CodecId::PcmAlaw, SampleFormat::S16, 1),
            _ => return None,
        };
        let bytes = if size == u32::MAX {
            len - start
        } else {
            u64::from(size)
        };
        let align = width * u64::from(channels);
        if bytes > len - start || !bytes.is_multiple_of(align) {
            return None;
        }
        let count = bytes / align;
        let mut stream = Stream::new(0, codec);
        stream.media_type = MediaType::Audio;
        stream.channels = channels as u16;
        stream.sample_rate = rate;
        stream.sample_format = Some(sample);
        stream.codec_tag = Some(code.to_le_bytes());
        stream.time_base = rff_core::Rational::new(1, rate as i32);
        stream.duration = Some(count as i64);
        Some(Self {
            stream,
            align,
            count,
            start,
        })
    }
}

pub(crate) fn au(file: std::fs::File, head: &[u8]) -> crate::media::Result<Box<dyn Demuxer>> {
    let header = Header::au(head, file.metadata()?.len()).ok_or("无效或不支持的 AU 头")?;
    let mut reader = Reader::new(file, header).map_err(|_| "无法定位 AU 数据")?;
    reader.normalize = true;
    Ok(Box::new(reader))
}

pub(super) struct Reader<R = LimitedFile> {
    source: R,
    normalize: bool,
    header: Header,
    cursor: u64,
    pub(super) pos: i64,
}

impl<R: Read + Seek> Reader<R> {
    pub(super) fn new(source: R, header: Header) -> Result<Self, i32> {
        let mut r = Self {
            source,
            normalize: false,
            header,
            cursor: 0,
            pos: -1,
        };
        r.seek(0)?;
        Ok(r)
    }

    pub(super) fn seek(&mut self, sample: i64) -> Result<(), i32> {
        let at = (sample.max(0) as u64).min(self.header.count);
        let offset = self.header.start + at * self.header.align;
        self.source
            .seek(SeekFrom::Start(offset))
            .map_err(io_error)?;
        self.cursor = at;
        Ok(())
    }
}

impl<R: Read + Seek + Send> Demuxer for Reader<R> {
    fn read_header(&mut self) -> rff_core::Result<Vec<Stream>> {
        let mut stream = self.header.stream.clone();
        if self.normalize {
            stream.codec_tag = None;
            if stream.sample_format == Some(SampleFormat::S24) {
                stream.sample_format = Some(SampleFormat::S32);
            }
        }
        Ok(vec![stream])
    }
    fn read_packet(&mut self) -> rff_core::Result<rff_core::Packet> {
        let s = &self.header.stream;
        if self.cursor >= self.header.count {
            return Err(Error::Eof);
        }
        let block = 1u64 << (s.sample_rate / 10).max(1).ilog2();
        let count = block.min(self.header.count - self.cursor);
        let bytes = (count * self.header.align) as usize;
        if bytes > crate::limits::memory_bytes() / 8 || bytes > crate::avutil::max_alloc() {
            return Err(Error::Io(io::ErrorKind::OutOfMemory.into()));
        }
        let mut data = vec![0; bytes];
        self.source.read_exact(&mut data)?;
        if self.normalize && s.codec_id == CodecId::Pcm {
            let width = self.header.align as usize / usize::from(s.channels);
            if width == 1 {
                data.iter_mut().for_each(|b| *b ^= 128);
            } else if width == 3 {
                let mut wide = Vec::with_capacity(data.len() / 3 * 4);
                for sample in data.as_chunks::<3>().0 {
                    wide.extend_from_slice(&[0, sample[2], sample[1], sample[0]]);
                }
                data = wide;
            } else {
                data.chunks_exact_mut(width).for_each(|s| s.reverse());
            }
        }
        self.pos = (self.header.start + self.cursor * self.header.align) as i64;
        let mut p = rff_core::Packet::from_data(0, data);
        p.pts = Some(self.cursor as i64);
        p.dts = p.pts;
        p.duration = count as i64;
        p.flags.keyframe = true;
        p.time_base = s.time_base;
        self.cursor += count;
        Ok(p)
    }
}
