// SPDX-License-Identifier: LGPL-2.1-or-later
//! 帧内编码和增强层的裸流复制。APV 使用大端长度，MPEG-2 和 LCEVC 使用起始码。
use super::*;
use rff_core::Rational;
use std::io::BufRead;

#[derive(Clone, Copy, PartialEq)]
pub(in crate::media) enum Format {
    Apv,
    Mpeg2,
    Lcevc,
}

impl Format {
    pub fn parse(fmt: &str) -> Option<Self> {
        match fmt {
            "apv" => Some(Self::Apv),
            "mpeg2video" => Some(Self::Mpeg2),
            "lcevc" => Some(Self::Lcevc),
            _ => None,
        }
    }
    fn name(self) -> &'static str {
        match self {
            Self::Apv => "apv",
            Self::Mpeg2 => "mpegvideo",
            Self::Lcevc => "lcevc",
        }
    }
    pub fn open(self, file: File, job: &Job, head: &[u8]) -> Result<(Box<dyn Demuxer>, bool)> {
        job.access.format(self.name())?;
        if job.input_fmt.as_deref().is_some_and(|f| f != self.name()) {
            return Err("裸视频格式与输入参数不一致".into());
        }
        let mut stream = Stream::new(
            0,
            if self == Self::Mpeg2 {
                CodecId::Mpeg2Video
            } else {
                CodecId::None
            },
        );
        stream.media_type = MediaType::Video;
        stream.codec_string = Some(self.name().to_owned());
        let mut fps = (25, 1);
        let mut skip = 0;
        match self {
            Self::Apv => {
                if head.len() < 28 || &head[4..8] != b"aPv1" {
                    return Err("无效的 APV 文件头".into());
                }
                let offset = match head[12] {
                    1 => 16,
                    65 => 22,
                    _ => return Err("缺少 APV 主画面".into()),
                };
                let v = head.get(offset..offset + 10).ok_or("APV 图像头截断")?;
                (stream.width, stream.height) = (be24(&v[3..]), be24(&v[6..]));
            }
            Self::Mpeg2 => {
                skip = head
                    .iter()
                    .position(|&x| x != 0)
                    .and_then(|i| i.checked_sub(2))
                    .ok_or("缺少序列头")?;
                let h = head
                    .get(skip..skip + 8)
                    .filter(|b| b.starts_with(&[0, 0, 1, 0xb3]))
                    .ok_or("无效的 MPEG-2 序列头")?;
                stream.width = be24(&h[4..]) >> 12;
                stream.height = be24(&h[4..]) & 4095;
                fps = match h[7] & 15 {
                    1 => (24000, 1001),
                    2 => (24, 1),
                    3 => (25, 1),
                    4 => (30000, 1001),
                    5 => (30, 1),
                    6 => (50, 1),
                    7 => (60000, 1001),
                    8 => (60, 1),
                    _ => return Err("无效的 MPEG-2 帧率".into()),
                };
            }
            Self::Lcevc => {
                if job.access.has_pixel_limit() {
                    return Err("LCEVC 增强层不能独立确定基础层的尺寸".into());
                }
                if !head.starts_with(&[0, 0, 0, 1]) && !head.starts_with(&[0, 0, 1]) {
                    return Err("LCEVC 缺少起始码".into());
                }
            }
        }
        if self != Self::Lcevc {
            crate::video::check_size((stream.width, stream.height))?;
        }
        let (num, den) = job.raw.fps.unwrap_or(fps);
        stream.time_base = Rational::new(den, num);
        let mut file = BufReader::new(file);
        file.seek_relative(skip as i64)?;
        let limit = (limits::memory_bytes() / 16)
            .min(job.access.alloc.unwrap_or(usize::MAX).saturating_sub(64));
        Ok((
            Box::new(Reader {
                file,
                stream,
                format: self,
                limit,
                next: 0,
                prefix: Vec::new(),
            }),
            false,
        ))
    }
}

fn be24(b: &[u8]) -> u32 {
    u32::from_be_bytes([0, b[0], b[1], b[2]])
}

fn validate_apv(data: &[u8]) -> AvResult<()> {
    let mut data = data
        .strip_prefix(b"aPv1")
        .ok_or_else(|| Error::invalid("APV 访问单元签名无效"))?;
    let mut primary = false;
    let mut count = 0;
    while !data.is_empty() {
        count += 1;
        if data.len() < 8 || data[7] != 0 || count > 65536 {
            return Err(Error::invalid("APV 单元头损坏或过多"));
        }
        let size = u32::from_be_bytes([data[0], data[1], data[2], data[3]]) as usize;
        if size < 4 || size > data.len() - 4 {
            return Err(Error::invalid("APV 单元越界"));
        }
        if data[4] == 1 {
            if size < 16 || data[10] & 7 != 0 || be24(&data[11..]) == 0 || be24(&data[14..]) == 0 {
                return Err(Error::invalid("APV 主画面参数无效"));
            }
            primary = true;
        }
        data = &data[4 + size..];
    }
    if !primary {
        return Err(Error::invalid("APV 访问单元缺少主画面"));
    }
    Ok(())
}

struct Reader {
    file: BufReader<File>,
    stream: Stream,
    format: Format,
    limit: usize,
    next: i64,
    prefix: Vec<u8>,
}

impl Reader {
    fn apv(&mut self) -> AvResult<Vec<u8>> {
        if self.file.fill_buf()?.is_empty() {
            return Err(Error::Eof);
        }
        let mut n = [0; 4];
        self.file.read_exact(&mut n)?;
        let size = u32::from_be_bytes(n) as usize;
        if !(24..=self.limit.min(1 << 26)).contains(&size) {
            return Err(Error::invalid("APV 访问单元大小无效或超过预算"));
        }
        let mut data = Vec::new();
        data.try_reserve_exact(size)
            .map_err(|_| Error::invalid("无法分配 APV 访问单元"))?;
        data.resize(size, 0);
        self.file.read_exact(&mut data)?;
        validate_apv(&data)?;
        Ok(data)
    }

    fn start_codes(&mut self) -> AvResult<(Vec<u8>, bool)> {
        let mut data = std::mem::take(&mut self.prefix);
        let mut picture = self.format == Format::Mpeg2 && data.ends_with(&[0, 0, 1, 0]);
        let mut saw_slice = false;
        loop {
            let buf = self.file.fill_buf()?;
            if buf.is_empty() {
                if data.is_empty() {
                    return Err(Error::Eof);
                }
                break;
            }
            let len = buf.len().min(self.limit.saturating_sub(data.len()));
            if len == 0 {
                return Err(Error::invalid("裸视频画面超过内存预算"));
            }
            data.try_reserve(len)
                .map_err(|_| Error::invalid("无法扩展裸视频缓冲区"))?;
            let mut used = 0;
            for &v in &buf[..len] {
                data.push(v);
                used += 1;
                let n = data.len();
                if n < 4 || data[n - 4..n - 1] != [0, 0, 1] {
                    continue;
                }
                let at = n - 4;
                let boundary = if self.format == Format::Lcevc {
                    at - usize::from(at > 0 && data[at - 1] == 0)
                } else {
                    if picture && (1..=0xaf).contains(&v) {
                        saw_slice = true;
                    }
                    if !picture || !matches!(v, 0 | 0xb3 | 0xb8) {
                        picture |= v == 0;
                        continue;
                    }
                    at
                };
                if boundary > 0 {
                    self.prefix = data.split_off(boundary);
                    break;
                }
            }
            self.file.consume(used);
            if !self.prefix.is_empty() {
                break;
            }
        }
        if self.format == Format::Lcevc {
            let h = data
                .strip_prefix(&[0, 0, 0, 1])
                .or_else(|| data.strip_prefix(&[0, 0, 1]))
                .ok_or_else(|| Error::invalid("损坏的 LCEVC 起始码"))?;
            if h.len() < 3 || h[0] & 0xc1 != 0x41 || h[1] != 255 {
                return Err(Error::invalid("损坏的 LCEVC 单元头"));
            }
            let idr = h[0] >> 1 & 31 == 29;
            return Ok((data, idr));
        }
        if !picture || !saw_slice {
            return Err(Error::invalid("缺少 MPEG-2 图像或切片"));
        }
        let pos = data
            .windows(4)
            .position(|w| w == [0, 0, 1, 0])
            .ok_or_else(|| Error::invalid("缺少图像起始码"))?;
        let ty = data[pos + 5] >> 3 & 7;
        if !(1..=3).contains(&ty) {
            return Err(Error::invalid("MPEG-2 图像类型错误"));
        }
        Ok((data, ty == 1))
    }
}

impl Demuxer for Reader {
    fn read_header(&mut self) -> AvResult<Vec<Stream>> {
        Ok(vec![self.stream.clone()])
    }
    fn read_packet(&mut self) -> AvResult<Packet> {
        let (data, key) = if self.format == Format::Apv {
            (self.apv()?, true)
        } else {
            self.start_codes()?
        };
        let mut packet = Packet::from_data(0, data);
        packet.flags.keyframe = key;
        packet.time_base = self.stream.time_base;
        packet.dts = Some(self.next);
        packet.duration = 1;
        self.next = self
            .next
            .checked_add(1)
            .ok_or_else(|| Error::invalid("时间戳溢出"))?;
        Ok(packet)
    }
}

pub(in crate::media) struct Writer {
    out: Output,
    format: Format,
}
impl Writer {
    pub fn new(out: Output, format: Format, spec: Option<&str>) -> Result<Self> {
        let expected = match format {
            Format::Mpeg2 => "mpeg2_metadata",
            Format::Apv => "apv_metadata",
            Format::Lcevc => "lcevc_metadata",
        };
        if spec.is_some_and(|s| s != expected) {
            return Err("不支持该裸流位流滤镜参数".into());
        }
        Ok(Self { out, format })
    }
}
impl Muxer for Writer {
    fn write_header(&mut self, streams: &[Stream]) -> AvResult<()> {
        if !matches!(streams,[s] if s.codec_string.as_deref()==Some(self.format.name())) {
            return Err(Error::invalid("输入轨道与裸流输出格式不匹配"));
        }
        Ok(())
    }
    fn write_packet(&mut self, p: &Packet) -> AvResult<()> {
        if self.format == Format::Apv {
            self.out.write_all(&(p.data.len() as u32).to_be_bytes())?;
        }
        self.out.write_all(&p.data)?;
        Ok(())
    }
    fn write_trailer(&mut self) -> AvResult<()> {
        Ok(self.out.flush()?)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn invalid_apv_unit() {
        assert!(validate_apv(b"aPv1\0\0\0\x01\x01\0\0\0").is_err());
        assert!(validate_apv(b"aPv1\xff\xff\xff\xff\x01\0\0\0").is_err());
        assert!(validate_apv(b"aPv1\0\0\0\x04\x01\0\0\0").is_err());
    }
}
