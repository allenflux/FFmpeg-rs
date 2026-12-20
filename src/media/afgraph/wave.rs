//! WAV 的固定块读取与 FFmpeg 的 PCM 包长不同，按采样率重新切包。
//! 保留最多一块输入加一个目标包。块编码音频必须保留解复用器原有的块边界。
use super::*;
use std::collections::VecDeque;

struct Reader {
    inner: Box<dyn Demuxer>,
    maximum: Option<usize>,
    frame_size: usize,
    target: usize,
    bytes: VecDeque<u8>,
    pts: i64,
    rate: i32,
    eof: bool,
}

pub(crate) fn wave(inner: Box<dyn Demuxer>, maximum: Option<usize>) -> Box<dyn Demuxer> {
    Box::new(Reader {
        inner,
        maximum,
        frame_size: 0,
        target: 0,
        bytes: VecDeque::new(),
        pts: 0,
        rate: 0,
        eof: false,
    })
}

impl Demuxer for Reader {
    fn read_header(&mut self) -> rff_core::Result<Vec<Stream>> {
        let streams = self.inner.read_header()?;
        if let [s] = &streams[..] {
            let width = match s.codec_id {
                CodecId::Pcm => s.sample_format.map_or(0, |f| f.bytes_per_sample()),
                CodecId::PcmMulaw | CodecId::PcmAlaw => 1,
                _ => 0,
            };
            let frame = usize::from(s.channels) * width;
            if frame > 0 && (1..=768000).contains(&s.sample_rate) {
                let samples = 1usize << (s.sample_rate / 10).max(1).ilog2();
                self.target = self.maximum.map_or(samples, |bytes| (bytes / frame).max(1)) * frame;
                if self.target > limits::memory_bytes() / 32 {
                    return Err(Error::invalid("WAV 单包超过内存预算"));
                }
                self.frame_size = frame;
                self.rate = s.sample_rate as i32;
            }
        }
        Ok(streams)
    }

    fn read_packet(&mut self) -> rff_core::Result<Packet> {
        if self.target == 0 {
            return self.inner.read_packet();
        }
        while self.bytes.len() < self.target && !self.eof {
            match self.inner.read_packet() {
                Ok(p) if self.bytes.is_empty() && p.data.len() == self.target => {
                    self.pts += p.duration;
                    return Ok(p);
                }
                Ok(p) if !p.data.is_empty() => self.bytes.extend(p.data),
                Ok(_) | Err(Error::Eof) => self.eof = true,
                Err(e) => return Err(e),
            }
        }
        let size = self.target.min(self.bytes.len());
        if size == 0 {
            return Err(Error::Eof);
        }
        if !size.is_multiple_of(self.frame_size) {
            return Err(Error::invalid("WAV 音频末尾样本不完整"));
        }
        let mut p = Packet::from_data(0, self.bytes.drain(..size).collect());
        p.time_base = Rational::new(1, self.rate);
        p.duration = (size / self.frame_size) as i64;
        p.pts = Some(self.pts);
        self.pts += p.duration;
        Ok(p)
    }
}
