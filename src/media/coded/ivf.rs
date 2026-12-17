// SPDX-License-Identifier: LGPL-2.1-or-later
//! IVF 流式读写。输出可寻址时回填包数，管道和摘要输出保留未知包数。
use super::*;
use rff_core::Rational;
use rff_format::SeekOutput;
use std::io::SeekFrom;

struct Reader {
    file: BufReader<File>,
    stream: Stream,
    limit: usize,
}

pub(in crate::media) fn av1(file: File, job: &Job) -> Result<(Box<dyn Demuxer>, bool)> {
    job.access.format("ivf")?;
    let mut file = BufReader::new(file);
    let mut header = [0; 32];
    file.read_exact(&mut header)?;
    if &header[..12] != b"DKIF\0\0\x20\0AV01" {
        return Err("AV1 IVF 文件头无效".into());
    }
    // 当前通用枚举没有 AV1，保留真实名称，仅开放流复制。
    let mut stream = Stream::new(0, CodecId::None);
    stream.media_type = MediaType::Video;
    stream.codec_string = Some("av1".into());
    stream.width = u16::from_le_bytes([header[12], header[13]]).into();
    stream.height = u16::from_le_bytes([header[14], header[15]]).into();
    crate::video::check_size((stream.width, stream.height))?;
    let den = i32::from_le_bytes(header[16..20].try_into()?);
    let num = i32::from_le_bytes(header[20..24].try_into()?);
    if den <= 0 || num <= 0 {
        return Err("IVF 时间基无效".into());
    }
    stream.time_base = Rational::new(num, den);
    let limit = job
        .access
        .alloc
        .unwrap_or(usize::MAX)
        .saturating_sub(64)
        .min(limits::memory_bytes() / 16);
    Ok((
        Box::new(Reader {
            file,
            stream,
            limit,
        }),
        false,
    ))
}

impl Demuxer for Reader {
    fn read_header(&mut self) -> AvResult<Vec<Stream>> {
        Ok(vec![self.stream.clone()])
    }
    fn read_packet(&mut self) -> AvResult<Packet> {
        use std::io::BufRead;
        if self.file.fill_buf()?.is_empty() {
            return Err(Error::Eof);
        }
        let mut size = [0; 4];
        let mut pts = [0; 8];
        self.file.read_exact(&mut size)?;
        self.file.read_exact(&mut pts)?;
        let size = u32::from_le_bytes(size) as usize;
        if size == 0 || size > self.limit {
            return Err(Error::invalid("IVF 包大小无效或超过内存预算"));
        }
        let mut bytes = Vec::new();
        bytes
            .try_reserve_exact(size)
            .map_err(|_| Error::invalid("无法分配 IVF 包"))?;
        bytes.resize(size, 0);
        self.file.read_exact(&mut bytes)?;
        let mut p = Packet::from_data(0, bytes);
        p.pts = Some(i64::from_le_bytes(pts));
        p.time_base = self.stream.time_base;
        Ok(p)
    }
}

// 部分 IVF 解复用器仅传递时间戳。定位时从未压缩帧头恢复随机访问标记。
pub(in crate::media) fn key(stream: &Stream, mut data: &[u8]) -> bool {
    if stream.codec_id == CodecId::Vp9 {
        let mut bits = rusty_vp9::BitReader::new(data);
        return rusty_vp9::parse_uncompressed_header(&mut bits, &[(0, 0); 8])
            .is_ok_and(|h| h.key_frame);
    }
    if stream.codec_string.as_deref() != Some("av1") {
        return false;
    }
    let mut reduced = false;
    for _ in 0..65536 {
        let Some(&header) = data.first() else {
            return false;
        };
        let offset = 1 + usize::from(header & 4 != 0);
        let Some(rest) = data.get(offset..) else {
            return false;
        };
        let (len, size) = if header & 2 != 0 {
            let Ok(length) = leb128(rest) else {
                return false;
            };
            length
        } else {
            (rest.len(), 0)
        };
        let Some((unit, tail)) = rest.get(size..).and_then(|p| p.split_at_checked(len)) else {
            return false;
        };
        match (header >> 3) & 15 {
            1 => reduced = unit.first().is_some_and(|b| b & 8 != 0),
            3 | 6 => return unit.first().is_some_and(|b| reduced || b & 0xe0 == 0),
            _ => {}
        }
        data = tail;
    }
    false
}

fn leb128(data: &[u8]) -> AvResult<(usize, usize)> {
    let mut n = 0u64;
    for (i, &v) in data.iter().take(8).enumerate() {
        n |= u64::from(v & 127) << (i * 7);
        if v & 128 == 0 && n <= u64::from(u32::MAX) {
            return Ok((n as usize, i + 1));
        }
    }
    Err(Error::invalid("无效的 AV1 OBU 长度"))
}

fn visit_obus(mut data: &[u8], mut visit: impl FnMut(u8, &[u8]) -> AvResult<()>) -> AvResult<()> {
    let mut count = 0;
    while let Some(&header) = data.first() {
        count += 1;
        if header & 0x81 != 0 || count > 65536 {
            return Err(Error::invalid("无效或过多的 AV1 OBU"));
        }
        let kind = (header >> 3) & 15;
        let offset = 1 + usize::from(header & 4 != 0);
        if offset > data.len() || (offset == 2 && data[1] & 7 != 0) {
            return Err(Error::invalid("无效的 AV1 OBU 扩展头"));
        }
        let (len, size) = if header & 2 != 0 {
            leb128(&data[offset..])?
        } else {
            (data.len() - offset, 0)
        };
        if len > data.len() - offset - size || (kind == 2 && len != 0) {
            return Err(Error::invalid("AV1 OBU 长度与载荷不符"));
        }
        let (unit, rest) = data.split_at(offset + size + len);
        visit(kind, unit)?;
        data = rest;
    }
    Ok(())
}

// 先完整校验，避免后半包损坏时已经向管道写入分隔符或部分帧。
// 只遍历 OBU 头，保留合法的多字节长度表示，无须另存整个视频包。
fn write_obus(out: &mut impl Write, data: &[u8], td: Option<bool>) -> AvResult<()> {
    visit_obus(data, |_, _| Ok(()))?;
    if td == Some(false) {
        return visit_obus(data, |kind, unit| {
            if kind != 2 {
                out.write_all(unit)?;
            }
            Ok(())
        });
    }
    if td == Some(true) && data.first().is_some_and(|b| (b >> 3) & 15 != 2) {
        out.write_all(&[0x12, 0])?;
    }
    Ok(out.write_all(data)?)
}

pub(in crate::media) struct Av1 {
    writer: Output,
    td: Option<bool>,
    metadata: bool,
}
impl Av1 {
    pub fn new(writer: Output, spec: Option<&str>) -> Result<Self> {
        let td = match spec {
            None | Some("av1_metadata" | "av1_metadata=td=pass") => None,
            Some("av1_metadata=td=insert") => Some(true),
            Some("av1_metadata=td=remove") => Some(false),
            _ => return Err("该 AV1 位流滤镜尚未支持".into()),
        };
        Ok(Self {
            writer,
            td,
            metadata: spec.is_some(),
        })
    }
}
impl Muxer for Av1 {
    fn write_header(&mut self, s: &[Stream]) -> AvResult<()> {
        if !matches!(s,[v] if v.codec_string.as_deref()==Some("av1")) {
            return Err(Error::invalid("需要单路 AV1 视频"));
        }
        Ok(())
    }
    fn write_packet(&mut self, p: &Packet) -> AvResult<()> {
        if self.metadata {
            write_obus(&mut self.writer, &p.data, self.td)
        } else {
            Ok(self.writer.write_all(&p.data)?)
        }
    }
    fn write_trailer(&mut self) -> AvResult<()> {
        Ok(self.writer.flush()?)
    }
}

pub(in crate::media) enum Destination {
    File(SeekOutput),
    Stream(Output),
}
impl Destination {
    fn writer(&mut self) -> &mut dyn Write {
        match self {
            Self::File(f) => f.as_mut(),
            Self::Stream(w) => w.as_mut(),
        }
    }
}
pub(in crate::media) struct Vp9 {
    out: Destination,
    count: u32,
    header: Option<(u32, u32, Rational)>,
    guard: Option<crate::video::vp9::Guard>,
}
impl Vp9 {
    pub fn new(out: Destination, verify: bool) -> Self {
        Self {
            out,
            count: 0,
            header: None,
            guard: verify.then(Default::default),
        }
    }
}
impl Muxer for Vp9 {
    fn write_header(&mut self, streams: &[Stream]) -> AvResult<()> {
        let [s] = streams else {
            return Err(Error::unsupported("IVF 只允许单路视频"));
        };
        if s.codec_id != CodecId::Vp9
            || !(1..=65535).contains(&s.width)
            || !(1..=65535).contains(&s.height)
        {
            return Err(Error::unsupported("无效的 IVF 编码或尺寸"));
        }
        self.header = Some((s.width, s.height, s.time_base));
        Ok(())
    }
    fn write_packet(&mut self, p: &Packet) -> AvResult<()> {
        if let Some(g) = &mut self.guard {
            g.check(&p.data)
                .map_err(|e| Error::invalid(e.to_string()))?;
        }
        if let Some((mut width, mut height, time_base)) = self.header.take() {
            // IVF 文件头可能沿用编码前的尺寸，首个关键帧中才是实际尺寸。
            let mut bits = rusty_vp9::BitReader::new(&p.data);
            if let Ok(h) = rusty_vp9::parse_uncompressed_header(&mut bits, &[(0, 0); 8])
                && h.key_frame
            {
                (width, height) = (h.width, h.height);
            }
            if !(1..=65535).contains(&width) || !(1..=65535).contains(&height) {
                return Err(Error::invalid("IVF 图像尺寸越界"));
            }
            let w = self.out.writer();
            w.write_all(b"DKIF\0\0\x20\0VP90")?;
            w.write_all(&(width as u16).to_le_bytes())?;
            w.write_all(&(height as u16).to_le_bytes())?;
            w.write_all(&time_base.den.to_le_bytes())?;
            w.write_all(&time_base.num.to_le_bytes())?;
            w.write_all(&u32::MAX.to_le_bytes())?;
            w.write_all(&[0; 4])?;
        }
        let len = u32::try_from(p.data.len()).map_err(|_| Error::invalid("IVF 包过大"))?;
        let pts = p.pts.ok_or_else(|| Error::invalid("IVF 缺少时间戳"))?;
        self.count = self
            .count
            .checked_add(1)
            .ok_or_else(|| Error::invalid("IVF 帧数溢出"))?;
        let w = self.out.writer();
        w.write_all(&len.to_le_bytes())?;
        w.write_all(&pts.to_le_bytes())?;
        w.write_all(&p.data)?;
        Ok(())
    }
    fn write_trailer(&mut self) -> AvResult<()> {
        if self.header.is_some() {
            return Err(Error::invalid("IVF 缺少视频包"));
        }
        if let Destination::File(f) = &mut self.out {
            let end = f.stream_position()?;
            f.seek(SeekFrom::Start(24))?;
            f.write_all(&self.count.to_le_bytes())?;
            f.seek(SeekFrom::Start(end))?;
        }
        Ok(self.out.writer().flush()?)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn temporal_delimiter_and_bounds() {
        let mut out = Vec::new();
        write_obus(&mut out, &[0x32, 1, 0xa5], Some(true)).unwrap();
        assert_eq!(out, [0x12, 0, 0x32, 1, 0xa5]);
        let mut stripped = Vec::new();
        write_obus(&mut stripped, &out, Some(false)).unwrap();
        assert_eq!(stripped, [0x32, 1, 0xa5]);
        for bad in [&[0x32, 2, 0][..], &[0x32, 128], &[0x36], &[0x12, 1, 0]] {
            assert!(write_obus(&mut stripped, bad, None).is_err());
        }
        for td in [Some(true), Some(false), None] {
            let mut out = Vec::new();
            let truncated = [0x32, 1, 0xa5, 0x32, 255, 255, 255, 255, 15];
            assert!(write_obus(&mut out, &truncated, td).is_err());
            assert!(out.is_empty());
            let mut stream = Stream::new(0, CodecId::None);
            stream.codec_string = Some("av1".into());
            assert!(!key(&stream, &truncated[3..]));
        }
    }
}
