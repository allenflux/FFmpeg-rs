// SPDX-License-Identifier: LGPL-2.1-or-later
//! NUT v3 单路 PCM。码流用音频标签约定字节序、符号和声道排列；
//! 在容器边界统一转换，内部整数仍按交错、有符号、小端处理。
use super::*;
use rff_core::{Rational, SampleFormat};

#[derive(Clone, Copy)]
pub(in crate::media) struct Spec {
    pub(super) tag: [u8; 4],
}

impl Spec {
    pub(in crate::media) fn parse(name: &str) -> Option<Self> {
        let raw = name.strip_prefix("pcm_")?;
        let planar = raw.ends_with("_planar");
        let raw = raw.strip_suffix("_planar").unwrap_or(raw);
        let (kind, bits) = raw.split_at_checked(1)?;
        let (bits, be) = if let Some(bits) = bits.strip_suffix("be") {
            (bits, true)
        } else if let Some(bits) = bits.strip_suffix("le") {
            (bits, false)
        } else if bits == "8" {
            (bits, false)
        } else {
            return None;
        };
        let mut tag = [
            b'P',
            match kind {
                "s" => b'S',
                "u" => b'U',
                "f" => b'F',
                _ => return None,
            },
            if planar { b'P' } else { b'D' },
            bits.parse().ok()?,
        ];
        if be {
            tag.reverse();
        }
        let spec = Self::from_tag(tag)?;
        (spec.name() == name).then_some(spec)
    }

    fn from_tag(tag: [u8; 4]) -> Option<Self> {
        let mut normal = tag;
        let be = tag[0] != b'P';
        if be {
            normal.reverse();
        }
        match normal {
            [b'P', b'S' | b'U', b'D', 8] if !be => (),
            [b'P', b'S' | b'U', b'D', 16 | 24 | 32] => (),
            [b'P', b'F', b'D', 32 | 64] => (),
            [b'P', b'S', b'P', 8 | 16 | 24 | 32] if !be || normal[3] == 16 => (),
            _ => return None,
        }
        Some(Self { tag })
    }
    fn normal(self) -> [u8; 4] {
        let mut tag = self.tag;
        if tag[0] != b'P' {
            tag.reverse();
        }
        tag
    }
    pub(super) fn name(self) -> String {
        let [_, kind, mode, bits] = self.normal();
        let suffix = if bits == 8 {
            ""
        } else if self.tag[0] == b'P' {
            "le"
        } else {
            "be"
        };
        let layout = if mode == b'P' { "_planar" } else { "" };
        format!(
            "pcm_{}{bits}{suffix}{layout}",
            char::from(kind.to_ascii_lowercase())
        )
    }
    pub(super) fn width(self) -> usize {
        usize::from(self.normal()[3] / 8)
    }
    pub(super) fn format(self) -> SampleFormat {
        match self.normal() {
            [_, b'F', _, 64] => SampleFormat::F64,
            [_, b'F', _, _] => SampleFormat::F32,
            [_, _, _, 8] => SampleFormat::U8,
            [_, _, _, 16] => SampleFormat::S16,
            [_, _, _, 24] => SampleFormat::S24,
            _ => SampleFormat::S32,
        }
    }
    pub(in crate::media) fn sample_fmt(self) -> &'static str {
        match self.format() {
            SampleFormat::U8 => "u8",
            SampleFormat::S16 => "s16",
            SampleFormat::S24 => "s24",
            SampleFormat::S32 => "s32",
            SampleFormat::F32 => "flt",
            _ => "dbl",
        }
    }

    pub(super) fn convert(self, input: &[u8], align: usize, encode: bool) -> AvResult<Vec<u8>> {
        let [_, kind, mode, bits] = self.normal();
        let width = self.width();
        if align == 0 || !align.is_multiple_of(width) || !input.len().is_multiple_of(align) {
            return Err(Error::invalid("NUT PCM 数据没有按样本对齐"));
        }
        let planar = mode == b'P';
        let be = self.tag[0] != b'P';
        let bias = matches!((kind, bits), (b'U', 16 | 24 | 32) | (b'S', 8));
        let samples = input.len() / align;
        let channels = align / width;
        let mut out = vec![0u8; input.len()];
        for i in 0..samples {
            for c in 0..channels {
                let interleaved = (i * channels + c) * width;
                let stored = if planar {
                    (c * samples + i) * width
                } else {
                    interleaved
                };
                let (from, to) = if encode {
                    (interleaved, stored)
                } else {
                    (stored, interleaved)
                };
                let dest = &mut out[to..to + width];
                dest.copy_from_slice(&input[from..from + width]);
                if be {
                    dest.reverse();
                }
                if bias {
                    dest[if be && encode { 0 } else { width - 1 }] ^= 128;
                }
            }
        }
        Ok(out)
    }
}

fn invalid() -> Error {
    Error::invalid("NUT 结构、帧码或校验值无效")
}

fn bytes<const N: usize>(r: &mut impl Read) -> AvResult<[u8; N]> {
    let mut data = [0; N];
    r.read_exact(&mut data)?;
    Ok(data)
}

fn number(r: &mut impl Read) -> AvResult<u64> {
    let mut value = 0u64;
    for i in 0..10 {
        let [b] = bytes(r)?;
        if (i == 0 && b == 128) || value > u64::MAX >> 7 {
            return Err(invalid());
        }
        value = value << 7 | u64::from(b & 127);
        if b & 128 == 0 {
            return Ok(value);
        }
    }
    Err(invalid())
}

fn body(input: &mut impl Read, code: u64) -> AvResult<Vec<u8>> {
    let n = usize::try_from(number(input)?).map_err(|_| invalid())?;
    if !(4..=limits::memory_bytes() / 64).contains(&n) {
        return Err(invalid());
    }
    let crc_table = table(3).ok_or_else(invalid)?;
    if n > 4096 {
        let mut prefix = code.to_be_bytes().to_vec();
        put(&mut prefix, n as u64);
        if crc(crc_table, 0, &prefix) != u32::from_le_bytes(bytes(input)?) {
            return Err(invalid());
        }
    }
    let mut data = vec![0; n - 4];
    input.read_exact(&mut data)?;
    if crc(crc_table, 0, &data) != u32::from_le_bytes(bytes(input)?) {
        return Err(invalid());
    }
    Ok(data)
}

#[derive(Default, Clone, Copy)]
struct Code {
    flags: u64,
    delta: i64,
    scale: u64,
    base: u64,
}

fn codes(mut data: &[u8]) -> AvResult<(i32, [Code; 256])> {
    if number(&mut data)? != 3
        || number(&mut data)? != 1
        || number(&mut data)? == 0
        || number(&mut data)? != 1
        || number(&mut data)? != 1
    {
        return Err(Error::unsupported(
            "仅支持单路 NUT v3 PCM，时间基分子应为 1",
        ));
    }
    let rate = number(&mut data)?;
    if !(1..=768000).contains(&rate) {
        return Err(invalid());
    }
    let mut result = [Code::default(); 256];
    let mut index = 0;
    let mut delta = 0;
    let mut scale = 1;
    while index < 256 {
        let flags = number(&mut data)?;
        let fields = number(&mut data)?;
        if fields > 8 {
            return Err(invalid());
        }
        if fields > 0 {
            let v = i64::try_from(number(&mut data)?).map_err(|_| invalid())?;
            delta = if v & 1 == 0 { -(v / 2) } else { (v / 2) + 1 };
        }
        if fields > 1 {
            scale = number(&mut data)?;
        }
        if fields > 2 && number(&mut data)? != 0 {
            return Err(invalid());
        }
        let base = if fields > 3 { number(&mut data)? } else { 0 };
        if fields > 4 && number(&mut data)? != 0 {
            return Err(invalid());
        }
        let count = if fields > 5 {
            number(&mut data)?
        } else {
            scale.checked_sub(base).ok_or_else(invalid)?
        };
        if fields > 6 {
            number(&mut data)?;
        }
        if fields > 7 && number(&mut data)? != 0 {
            return Err(invalid());
        }
        if !(1..=256).contains(&count) {
            return Err(invalid());
        }
        for offset in 0..count {
            if index == usize::from(b'N') {
                index += 1;
            }
            let slot = result.get_mut(index).ok_or_else(invalid)?;
            *slot = Code {
                flags,
                delta,
                scale,
                base: base.checked_add(offset).ok_or_else(invalid)?,
            };
            index += 1;
        }
    }
    if !data.is_empty() {
        let n = number(&mut data)?;
        if n > 127 {
            return Err(invalid());
        }
        for _ in 0..n {
            let count = usize::try_from(number(&mut data)?).map_err(|_| invalid())?;
            data = data.get(count..).ok_or_else(invalid)?;
        }
    }
    Ok((rate as i32, result))
}

struct Reader {
    source: BufReader<File>,
    stream: Stream,
    spec: Spec,
    table: Box<[Code; 256]>,
    previous: i64,
    period: i64,
    align: usize,
    eof: bool,
}

pub(in crate::media) fn open(file: File) -> AvResult<Box<dyn Demuxer>> {
    let mut source = BufReader::new(file);
    if &bytes::<25>(&mut source)? != b"nut/multimedia container\0"
        || u64::from_be_bytes(bytes(&mut source)?) != MAIN
    {
        return Err(invalid());
    }
    let (rate, table) = codes(&body(&mut source, MAIN)?)?;
    if u64::from_be_bytes(bytes(&mut source)?) != STREAM {
        return Err(invalid());
    }
    let stream_body = body(&mut source, STREAM)?;
    let mut data = stream_body.as_slice();
    if number(&mut data)? != 0 || number(&mut data)? != 1 || number(&mut data)? != 4 {
        return Err(Error::unsupported("NUT 不是四字节标签的音频流"));
    }
    let spec = Spec::from_tag(bytes(&mut data)?)
        .ok_or_else(|| Error::unsupported("不支持的 NUT 音频编码"))?;
    if number(&mut data)? != 0 {
        return Err(invalid());
    }
    let shift = number(&mut data)?;
    if shift > 30 {
        return Err(invalid());
    }
    number(&mut data)?;
    if number(&mut data)? != 0 {
        return Err(invalid());
    }
    number(&mut data)?;
    if number(&mut data)? != 0 || number(&mut data)? != rate as u64 || number(&mut data)? != 1 {
        return Err(invalid());
    }
    let channels = number(&mut data)?;
    if !(1..=64).contains(&channels) {
        return Err(invalid());
    }
    let mut stream = Stream::new(0, CodecId::Pcm);
    stream.media_type = MediaType::Audio;
    stream.channels = channels as u16;
    stream.sample_rate = rate as u32;
    stream.sample_format = Some(if spec.format() == SampleFormat::S24 {
        SampleFormat::S32
    } else {
        spec.format()
    });
    stream.codec_string = Some(spec.name());
    stream.time_base = Rational::new(1, rate);
    Ok(Box::new(Reader {
        source,
        stream,
        spec,
        table: Box::new(table),
        previous: 0,
        period: 1i64 << shift,
        align: channels as usize * spec.width(),
        eof: false,
    }))
}

impl Demuxer for Reader {
    fn read_header(&mut self) -> AvResult<Vec<Stream>> {
        Ok(vec![self.stream.clone()])
    }
    fn read_packet(&mut self) -> AvResult<Packet> {
        use std::io::BufRead;
        loop {
            if self.eof || self.source.fill_buf()?.is_empty() {
                return Err(Error::Eof);
            }
            let [id] = bytes(&mut self.source)?;
            if id == b'N' {
                let rest = bytes::<7>(&mut self.source)?;
                let mut code = [id; 8];
                code[1..].copy_from_slice(&rest);
                let code = u64::from_be_bytes(code);
                let block = body(&mut self.source, code)?;
                match code {
                    INFO => (),
                    SYNC => {
                        let mut sync = block.as_slice();
                        self.previous = i64::try_from(number(&mut sync)?).map_err(|_| invalid())?;
                        number(&mut sync)?;
                    }
                    INDEX => {
                        self.eof = true;
                        return Err(Error::Eof);
                    }
                    _ => return Err(Error::unsupported("NUT 存在多路或参数变更")),
                }
                continue;
            }
            let code = self.table[usize::from(id)];
            let mut header = vec![id];
            let mut get = || -> AvResult<u64> {
                let value = number(&mut self.source)?;
                put(&mut header, value);
                Ok(value)
            };
            let mut flags = code.flags;
            if flags & CODED != 0 {
                flags ^= get()?;
            }
            if flags & !(KEY | CODED | SIZE | PTS | CHECKSUM) != 0 {
                return Err(invalid());
            }
            let pts = if flags & PTS != 0 {
                let v = i64::try_from(get()?).map_err(|_| invalid())?;
                if v >= self.period {
                    v - self.period
                } else {
                    let start = self
                        .previous
                        .checked_sub((self.period - 1) / 2)
                        .ok_or_else(invalid)?;
                    let delta = (v - start.rem_euclid(self.period)).rem_euclid(self.period);
                    start.checked_add(delta).ok_or_else(invalid)?
                }
            } else {
                self.previous.checked_add(code.delta).ok_or_else(invalid)?
            };
            let n = if flags & SIZE != 0 { get()? } else { 0 };
            let size = n
                .checked_mul(code.scale)
                .and_then(|n| n.checked_add(code.base))
                .ok_or_else(invalid)?;
            if size == 0
                || size > (limits::memory_bytes() / 32) as u64
                || !size.is_multiple_of(self.align as u64)
            {
                return Err(invalid());
            }
            if flags & CHECKSUM != 0 {
                if u32::from_le_bytes(bytes(&mut self.source)?)
                    != crc(table(3).ok_or_else(invalid)?, 0, &header)
                {
                    return Err(invalid());
                }
            } else if size > MAX_DISTANCE * 2 {
                return Err(invalid());
            }
            let mut data = vec![0; size as usize];
            self.source.read_exact(&mut data)?;
            let mut decoded = self.spec.convert(&data, self.align, false)?;
            if self.spec.format() == SampleFormat::S24 {
                // 内部 S32 使用左对齐样本，保留所有 24 个有效位。
                let mut wide = Vec::with_capacity(decoded.len() / 3 * 4);
                for triple in decoded.as_chunks::<3>().0 {
                    wide.push(0);
                    wide.extend_from_slice(triple);
                }
                decoded = wide;
            }
            self.previous = pts;
            let mut p = Packet::from_data(0, decoded);
            p.pts = Some(pts);
            p.dts = p.pts;
            p.time_base = self.stream.time_base;
            p.duration = (size / self.align as u64) as i64;
            p.flags.keyframe = flags & KEY != 0;
            return Ok(p);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn signed_zero_endian_and_planes() {
        let unsigned = Spec::parse("pcm_u24be").unwrap();
        let linear = [0, 0, 128, 0, 0, 0, 255, 255, 127];
        let network = unsigned.convert(&linear, 3, true).unwrap();
        assert_eq!(network, [0, 0, 0, 128, 0, 0, 255, 255, 255]);
        assert_eq!(unsigned.convert(&network, 3, false).unwrap(), linear);
        let planar = Spec::parse("pcm_s16be_planar").unwrap();
        let linear = [1, 2, 3, 4, 5, 6, 7, 8];
        let packed = planar.convert(&linear, 4, true).unwrap();
        assert_eq!(packed, [2, 1, 6, 5, 4, 3, 8, 7]);
        assert_eq!(planar.convert(&packed, 4, false).unwrap(), linear);
        assert!(planar.convert(&packed[..7], 4, false).is_err());
        assert!(Spec::parse("pcm_u16le_planar").is_none());
    }

    #[test]
    fn bounded_header_lengths() {
        for n in [0, 127, 128, 16384, u64::MAX] {
            let mut buf = Vec::new();
            put(&mut buf, n);
            assert_eq!(number(&mut buf.as_slice()).unwrap(), n);
        }
        for mut input in [&[0xff; 11][..], &[0x80, 1], &[0x81], &[0xff; 10]] {
            assert!(number(&mut input).is_err());
        }
        let mut bytes = Vec::new();
        put(&mut bytes, u64::MAX);
        assert!(body(&mut bytes.as_slice(), MAIN).is_err());
    }
}
