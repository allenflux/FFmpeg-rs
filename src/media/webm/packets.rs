//! 对照 libavformat/matroskadec.c。Matroska 同一块内的多个包共用文件偏移，
//! 只有首包有时间戳，后续时长由编解码器给出。遇到下一块时必须重新同步。
use super::{find, number};
use crate::avformat::ogg;
use rff_core::{CodecId, Packet, Rational};
use rff_format::Stream;
use std::fs::File;

pub(crate) fn time_base(bytes: &[u8]) -> Option<Rational> {
    let info = find(find(bytes, 0x18538067)?, 0x1549a966)?;
    let nanos = find(info, 0x2ad7b1).and_then(number).unwrap_or(1_000_000);
    if nanos == 0 || nanos > i32::MAX as u64 {
        return None;
    }
    let gcd = crate::av_gcd(nanos as i64, 1_000_000_000);
    Some(Rational::new(
        (nanos as i64 / gcd) as i32,
        (1_000_000_000 / gcd) as i32,
    ))
}

#[derive(Default)]
pub(crate) struct Clock {
    vorbis: Option<ogg::VorbisParser>,
    pts: Option<i64>,
    block: Option<(u64, u64)>,
}

impl Clock {
    pub(crate) fn new(s: &mut Stream, base: Option<Rational>, expose_headers: bool) -> Self {
        let mut clock = Self::default();
        if let Some(base) = base
            && (s.time_base.as_f64() / base.as_f64() - 1.).abs() < 0.001
        {
            // 索引按整数时间戳存储，不能把 22674 ns 的时基简化为其倒数取整。
            s.time_base = base;
        }
        match s.codec_id {
            CodecId::Vorbis => {
                if let Some(headers) = ogg::unpack_vorbis_headers(&s.extradata)
                    && let Some(extra) = ogg::pack_vorbis_xiph(headers)
                {
                    clock.vorbis = ogg::VorbisParser::parse(&extra);
                    if expose_headers {
                        s.extradata = extra;
                    }
                }
            }
            CodecId::ProRes if expose_headers && s.extradata.is_empty() => {
                if let Some(tag) = s.codec_tag {
                    s.extradata = tag.to_vec();
                }
            }
            CodecId::Flac
                if expose_headers
                    && s.extradata.starts_with(b"fLaC")
                    && s.extradata.len() >= 42
                    && s.extradata[4] & 0x7f == 0
                    && s.extradata[5..8] == [0, 0, 34] =>
            {
                s.extradata = s.extradata[8..42].to_vec();
            }
            _ => {}
        }
        clock
    }

    pub(crate) fn reset(&mut self) {
        self.pts = None;
        self.block = None;
        if let Some(v) = &mut self.vorbis {
            v.reset();
        }
    }

    pub(crate) fn packet(&mut self, s: &Stream, p: &mut Packet) {
        p.time_base = s.time_base;
        let (rate, samples) = match s.codec_id {
            CodecId::Vorbis => (
                s.sample_rate,
                self.vorbis
                    .as_mut()
                    .and_then(|v| v.frame_duration(&p.data))
                    .map(i64::from),
            ),
            CodecId::Opus => (48000, crate::probe::opus_samples(&p.data)),
            _ => return,
        };
        if let Some(samples) = samples
            && p.duration <= 0
            && rate > 0
            && s.time_base.num > 0
            && s.time_base.den > 0
        {
            p.duration = crate::av_rescale(
                samples,
                i64::from(s.time_base.den),
                i64::from(s.time_base.num) * i64::from(rate),
            );
        }
        p.pts = p.pts.or(p.dts).or(self.pts);
        p.dts = p.dts.or(p.pts);
        self.pts = p.pts.and_then(|pts| pts.checked_add(p.duration));
    }

    pub(crate) fn position(
        &mut self,
        file: Option<&File>,
        offset: u64,
        size: u32,
        laced: bool,
    ) -> Option<u64> {
        let pos = if let Some((next, pos)) = self.block
            && offset == next
        {
            pos
        } else if laced {
            file.and_then(|f| block_payload(f, offset))
                .or_else(|| offset.checked_sub(4))?
        } else {
            offset.checked_sub(4)?
        };
        self.block = offset.checked_add(u64::from(size)).map(|end| (end, pos));
        Some(pos)
    }
}

// 读块头不移动解复用器共享的文件游标。Xiph 的长度字段可以很长，限制回看窗口。
#[cfg(unix)]
fn block_payload(file: &File, offset: u64) -> Option<u64> {
    use std::os::unix::fs::FileExt;
    let mut data = [0u8; 4096];
    let count = offset.min(data.len() as u64);
    let bytes = &mut data[..count as usize];
    file.read_exact_at(bytes, offset - count).ok()?;
    Some(offset - count + header(bytes)? as u64)
}

#[cfg(not(unix))]
fn block_payload(_: &File, _: u64) -> Option<u64> {
    None
}

#[cfg(any(unix, test))]
fn header(bytes: &[u8]) -> Option<usize> {
    fn width(b: u8) -> Option<usize> {
        (b != 0).then_some(b.leading_zeros() as usize + 1)
    }
    fn valid(d: &[u8]) -> Option<usize> {
        let len = width(*d.first()?)?;
        let payload = d.get(len..)?;
        let n = width(*payload.first()?)?;
        let flags = *payload.get(n + 2)?;
        let count = usize::from(*payload.get(n + 3)?);
        if count == 0 || flags & 0x70 != 0 {
            return None;
        }
        let mut sizes = payload.get(n + 4..)?;
        match (flags >> 1) & 3 {
            1 => {
                for _ in 0..count {
                    let end = sizes.iter().position(|&v| v != 255)?;
                    sizes = &sizes[end + 1..];
                }
            }
            2 => {}
            3 => {
                for _ in 0..count {
                    sizes = sizes.get(width(*sizes.first()?)?..)?;
                }
            }
            _ => return None,
        }
        sizes.is_empty().then_some(len)
    }
    bytes.iter().enumerate().rev().find_map(|(i, &b)| {
        if !matches!(b, 0xa1 | 0xa3) {
            return None;
        }
        let start = i + 1;
        Some(start + valid(&bytes[start..])?)
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn block_data_positions_are_shared_by_the_lace() {
        let ebml = [
            0xa3, 0x4b, 0xeb, 0x81, 0, 0, 0x86, 7, 0x41, 0xe9, 0x5f, 0x78, 0xcb, 0xb8, 0xd1, 0xb7,
            0xb3,
        ];
        assert_eq!(header(&ebml), Some(3));
        assert_eq!(header(&ebml[..15]), None);
        let xiph = [0xa3, 0x92, 0x81, 0, 0, 0x82, 2, 3, 2];
        assert_eq!(header(&xiph), Some(2));
        assert_eq!(header(&[0xa3, 0x92, 0x81, 0, 0, 0x84, 1]), Some(2));
    }
}
