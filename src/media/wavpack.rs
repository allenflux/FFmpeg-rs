//! WavPack 4/5 逐块解码。多声道文件将同一时间范围拆成若干单声道或立体声块。
//! 参考 libavcodec/wavpack.c，Copyright (c) 2006,2011 Konstantin Shishkov,
//! Copyright (c) 2020 David Bryant，LGPL-2.1-or-later。
mod block;
mod entropy;

use super::{Demuxer, Error, File, Job, Packet, Read, Stream};
use rff_core::{CodecId, Rational, Result, SampleFormat};

enum Source {
    Native(File),
    Matroska(Box<dyn Demuxer>),
}
struct Reader {
    source: Source,
    stream: Stream,
    max: usize,
    strict: bool,
    pending: Option<Packet>,
}
pub(super) fn open(file: File, job: &Job) -> super::Result<Box<dyn Demuxer>> {
    job.access.format("wv")?;
    reader(Source::Native(file), job)
}

// Matroska 把整组的样本数前置，多块声道另外写入各块的长度。
// 只在 TrackEntry 明确标记编码时接管，防止把其他未知编码当作 WavPack。
pub(super) fn matroska(
    mut inner: Box<dyn Demuxer>,
    head: &[u8],
    job: &Job,
) -> super::Result<Box<dyn Demuxer>> {
    use super::webm::{elements, find};
    let Some(tracks) = find(head, 0x18538067).and_then(|seg| find(seg, 0x1654ae6b)) else {
        return Ok(inner);
    };
    let mut entries = elements(tracks).filter(|(id, _)| *id == 0xae);
    let Some((_, track)) = entries.next() else {
        return Ok(inner);
    };
    if entries.next().is_some()
        || find(track, 0x86) != Some(b"A_WAVPACK4".as_slice())
        || job.no_audio
    {
        return Ok(inner);
    }
    let streams = inner.read_header()?;
    if streams.len() != 1 || streams[0].extradata.len() < 2 {
        return Err("无效的 WavPack 轨道".into());
    }
    reader(Source::Matroska(inner), job)
}

fn reader(source: Source, job: &Job) -> super::Result<Box<dyn Demuxer>> {
    if job.audio.as_deref() == Some("copy") {
        return Err("暂不支持直接复制 WavPack 压缩包".into());
    }
    let mut r = Reader {
        source,
        stream: Stream::new(0, CodecId::Pcm),
        max: job
            .access
            .alloc
            .unwrap_or(usize::MAX)
            .min(crate::limits::memory_bytes() / 16),
        strict: job.xerror,
        pending: None,
    };
    r.pending = Some(r.frame()?);
    Ok(Box::new(r))
}
fn le(d: &[u8]) -> u32 {
    u32::from_le_bytes([d[0], d[1], d[2], d[3]])
}
impl Reader {
    fn frame(&mut self) -> Result<Packet> {
        let file = match &mut self.source {
            Source::Native(file) => file,
            Source::Matroska(inner) => {
                let packet = inner.read_packet()?;
                let (blocks, samples) = unpack(&packet.data, self.max, self.strict)?;
                let mut p = assemble(&mut self.stream, blocks, samples, 0, u32::MAX)?;
                let scale = |t| {
                    crate::av_rescale(
                        t,
                        i64::from(packet.time_base.num) * i64::from(self.stream.sample_rate),
                        i64::from(packet.time_base.den),
                    )
                };
                if packet.time_base.den > 0 && packet.time_base.num > 0 {
                    p.pts = packet.pts.map(scale);
                    p.dts = packet.dts.map(scale).or(p.pts);
                }
                return Ok(p);
            }
        };
        let mut blocks = Vec::new();
        let mut channels = 0usize;
        let mut samples = 0;
        let mut first = 0;
        let mut total = 0;
        loop {
            let mut header = [0; 32];
            let n = file.read(&mut header[..4])?;
            if n == 0 || (n == 4 && (&header[..4] == b"APET" || &header[..3] == b"TAG")) {
                if self.strict && !blocks.is_empty() {
                    return Err(Error::invalid("最后一个 WavPack 声道组不完整"));
                }
                return Err(Error::Eof);
            }
            if n < 4 || &header[..4] != b"wvpk" {
                return Err(Error::invalid("无效 WavPack 同步头"));
            }
            file.read_exact(&mut header[4..])?;
            let version = u16::from_le_bytes([header[8], header[9]]);
            let len = le(&header[4..]) as usize;
            let start = le(&header[16..]);
            let count = le(&header[20..]) as usize;
            let flags = le(&header[24..]);
            if flags >> 31 != 0 {
                return Err(Error::unsupported("WavPack DSD 数据尚未支持"));
            }
            if !(0x402..=0x410).contains(&version)
                || !(24..=0x1000000).contains(&len)
                || count > 150000
                || len - 24 > self.max
            {
                return Err(Error::invalid("WavPack 版本或块大小无效"));
            }
            let mut data = Vec::new();
            data.try_reserve_exact(len - 24)
                .map_err(|_| Error::invalid("WavPack 块超过内存预算"))?;
            data.resize(len - 24, 0);
            if let Err(e) = file.read_exact(&mut data) {
                // 部分采集文件在最后一块中断。保留此前的完整包，严格模式报告截断。
                if !self.strict
                    && e.kind() == std::io::ErrorKind::UnexpectedEof
                    && self.stream.channels != 0
                {
                    return Err(Error::Eof);
                }
                return Err(e.into());
            }
            if count == 0 {
                continue;
            }
            if (flags & 0x800 != 0) != blocks.is_empty() {
                return Err(Error::invalid("WavPack 声道块次序无效"));
            }
            if blocks.is_empty() {
                samples = count;
                first = start;
                total = le(&header[12..]);
            }
            if samples != count || first != start {
                return Err(Error::invalid("WavPack 声道时间戳不一致"));
            }
            channels += if flags & 4 != 0 { 1 } else { 2 };
            let bytes = if flags & 3 <= 1 && flags & 128 == 0 {
                2
            } else {
                4
            };
            if channels > 8 || samples * channels * bytes > self.max {
                return Err(Error::invalid("WavPack 声道或样本超过预算"));
            }
            let b = block::decode(&data, flags, samples, le(&header[28..]), self.strict)
                .ok_or_else(|| Error::invalid("WavPack 解码失败"))?;
            blocks.push(b);
            if flags & 0x1000 != 0 {
                break;
            }
        }
        assemble(&mut self.stream, blocks, samples, first, total)
    }
}

fn unpack(mut data: &[u8], max: usize, strict: bool) -> Result<(Vec<block::Block>, usize)> {
    let bad = || Error::invalid("Matroska 中的 WavPack 块损坏");
    let samples = le(data.split_off(..4).ok_or_else(bad)?) as usize;
    if !(1..=150000).contains(&samples) || data.len() > max {
        return Err(bad());
    }
    let mut blocks = Vec::new();
    let mut channels = 0;
    loop {
        let flags = le(data.split_off(..4).ok_or_else(bad)?);
        let crc = le(data.split_off(..4).ok_or_else(bad)?);
        if (flags & 0x800 != 0) != blocks.is_empty() || flags >> 31 != 0 {
            return Err(bad());
        }
        let bytes = if flags & 0x1800 == 0x1800 {
            data.len()
        } else {
            le(data.split_off(..4).ok_or_else(bad)?) as usize
        };
        channels += if flags & 4 != 0 { 1 } else { 2 };
        if channels > 8 || samples * channels * 4 > max {
            return Err(bad());
        }
        let buf = data.split_off(..bytes).ok_or_else(bad)?;
        blocks.push(block::decode(buf, flags, samples, crc, strict).ok_or_else(bad)?);
        if flags & 0x1000 != 0 {
            break;
        }
    }
    if !data.is_empty() {
        return Err(bad());
    }
    Ok((blocks, samples))
}
fn assemble(
    stream: &mut Stream,
    mut blocks: Vec<block::Block>,
    samples: usize,
    first: u32,
    total: u32,
) -> Result<Packet> {
    let channels = blocks.iter().map(|b| b.channels).sum::<usize>();
    let head = &blocks[0];
    let width = head.width;
    let fmt = if head.float {
        SampleFormat::F32
    } else if width == 2 {
        SampleFormat::S16
    } else {
        SampleFormat::S32
    };
    if stream.channels == 0 {
        stream.channels = channels as u16;
        stream.sample_rate = head.rate;
        stream.sample_format = Some(fmt);
        // 在内部交织后仍需保留解码来源，浮点转整数的舍入取决于原始平面布局。
        stream.codec_tag = Some(*b"wvpk");
        stream.time_base = Rational::new(1, head.rate as i32);
        stream.duration = (total != u32::MAX).then_some(i64::from(total));
    }
    if usize::from(stream.channels) != channels
        || stream.sample_rate != head.rate
        || stream.sample_format != Some(fmt)
        || blocks
            .iter()
            .any(|b| b.width != width || b.rate != head.rate || b.float != head.float)
    {
        return Err(Error::invalid("WavPack 声道格式不一致"));
    }
    let data = if blocks.len() == 1 {
        blocks.swap_remove(0).pcm
    } else {
        let mut data = Vec::new();
        data.try_reserve_exact(samples * channels * width)
            .map_err(|_| Error::invalid("WavPack 交织缓冲分配失败"))?;
        for i in 0..samples {
            for b in &blocks {
                let step = b.channels * width;
                data.extend_from_slice(&b.pcm[i * step..(i + 1) * step]);
            }
        }
        data
    };
    let mut p = Packet::from_data(0, data);
    p.time_base = stream.time_base;
    p.pts = Some(i64::from(first));
    p.dts = p.pts;
    p.duration = samples as i64;
    p.flags.keyframe = true;
    Ok(p)
}
impl Demuxer for Reader {
    fn read_header(&mut self) -> Result<Vec<Stream>> {
        Ok(vec![self.stream.clone()])
    }
    fn read_packet(&mut self) -> Result<Packet> {
        self.pending.take().map_or_else(|| self.frame(), Ok)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn truncated_multichannel_and_oversized_inputs() {
        let mut b = vec![1, 0, 0, 0, 0, 8, 0, 0, 0, 0, 0, 0, 255, 255, 255, 255];
        for n in 0..=b.len() {
            assert!(unpack(&b[..n], 65536, true).is_err());
        }
        b[0..4].copy_from_slice(&u32::MAX.to_le_bytes());
        assert!(unpack(&b, usize::MAX, false).is_err());
    }
}
