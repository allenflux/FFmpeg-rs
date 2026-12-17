// SPDX-License-Identifier: LGPL-2.1-or-later
//! Ogg 的包位置指向包起始页。Opus 的 granule 和预卷量始终使用 48 kHz 采样时基。
use super::*;
use crate::hashes::{crc, table};
use crate::probe::opus_samples;
use rff_core::{Dictionary, Packet as AudioPacket, Rational, Result as MediaResult};
use rff_format::{Muxer, Output};
use std::collections::{VecDeque, hash_map::RandomState};
use std::hash::BuildHasher;
use std::io::Write;

const HZ: i64 = 48000;
pub(super) const PREROLL: i32 = 3840;
const MAX_SEGMENTS: usize = 255;

fn crc_table() -> MediaResult<&'static [u32; 1024]> {
    table(3).ok_or_else(|| Error::invalid("缺少 Ogg CRC 表"))
}

pub(super) fn skip(head: &[u8]) -> Option<u16> {
    if head.len() < 19 || !head.starts_with(b"OpusHead") || head[8] >= 16 || head[9] == 0 {
        return None;
    }
    Some(u16::from_le_bytes([head[10], head[11]]))
}

// 一次只缓存一页。等下一包到达再发出已满的页，确保最后一页带有 EOS。
pub(crate) struct Writer {
    out: Output,
    comments: Dictionary,
    exact: bool,
    serial: Option<u32>,
    seq: u32,
    duration_us: i64,
    granule: i64,
    first: i64,
    lacing: Vec<u8>,
    payload: Vec<u8>,
}

impl Writer {
    pub(crate) fn new(out: Output, job: &crate::options::Job, metadata: &Dictionary) -> Self {
        Self {
            out,
            exact: job.bitexact,
            serial: job.serial_offset,
            duration_us: job.page_duration.unwrap_or(1_000_000),
            comments: if job.map_metadata == Some(false) {
                Dictionary::new()
            } else {
                metadata.clone()
            },
            seq: 0,
            granule: 0,
            first: 0,
            lacing: Vec::new(),
            payload: Vec::new(),
        }
    }
    fn append(&mut self, data: &[u8]) -> MediaResult<()> {
        // 长度为 255 的整数倍时也需要 0 段来标识包尾。
        if self.lacing.len() + data.len() / 255 >= MAX_SEGMENTS {
            return Err(Error::invalid("Opus 包超过单页容量"));
        }
        self.lacing
            .extend(std::iter::repeat_n(255, data.len() / 255));
        self.lacing.push((data.len() % 255) as u8);
        self.payload.extend_from_slice(data);
        Ok(())
    }
    fn page(&mut self, flags: u8) -> MediaResult<()> {
        let mut h = Vec::with_capacity(27 + self.lacing.len());
        h.extend_from_slice(b"OggS");
        h.extend([0, flags]);
        h.extend(self.granule.to_le_bytes());
        h.extend(self.serial.unwrap_or_default().to_le_bytes());
        h.extend(self.seq.to_le_bytes());
        h.extend([0; 4]);
        h.push(self.lacing.len() as u8);
        h.extend_from_slice(&self.lacing);
        let tab = crc_table()?;
        let sum = crc(tab, crc(tab, 0, &h), &self.payload);
        h[22..26].copy_from_slice(&sum.to_be_bytes());
        self.out.write_all(&h)?;
        self.out.write_all(&self.payload)?;
        self.seq = self.seq.wrapping_add(1);
        self.payload.clear();
        self.lacing.clear();
        self.first = self.granule;
        Ok(())
    }
}
impl Muxer for Writer {
    fn set_metadata(&mut self, metadata: &Dictionary) {
        for (key, value) in metadata.iter() {
            self.comments.set(key, value);
        }
    }
    fn write_header(&mut self, streams: &[Stream]) -> MediaResult<()> {
        let [s] = streams else {
            return Err(Error::invalid("只支持一条 Opus 轨道"));
        };
        let head = &s.extradata;
        if s.codec_id != CodecId::Opus || skip(head).is_none() || s.sample_rate != HZ as u32 {
            return Err(Error::invalid("Opus 头或时基无效"));
        }
        let mut tags = b"OpusTags".to_vec();
        let vendor: &[u8] = if self.exact { b"ffmpeg" } else { b"FFmpeg-rs" };
        tags.extend((vendor.len() as u32).to_le_bytes());
        tags.extend(vendor);
        tags.extend((self.comments.len() as u32).to_le_bytes());
        for (key, value) in self.comments.iter() {
            let len = key.len() + 1 + value.len();
            if tags.len().saturating_add(len) >= 65020 {
                return Err(Error::invalid("OpusTags 过长"));
            }
            tags.extend((len as u32).to_le_bytes());
            tags.extend(key.as_bytes());
            tags.push(b'=');
            tags.extend(value.as_bytes());
        }
        if !self.exact {
            self.serial = Some(RandomState::new().hash_one(head) as u32);
        } else if self.serial.is_none() {
            let tab = crc_table()?;
            self.serial = Some(crc(tab, crc(tab, 0, head), &tags));
        }
        self.append(head)?;
        self.page(2)?;
        self.append(&tags)?;
        self.page(0)
    }
    fn write_packet(&mut self, packet: &AudioPacket) -> MediaResult<()> {
        let duration =
            opus_samples(&packet.data).ok_or_else(|| Error::invalid("无效的 Opus 包"))?;
        if !self.lacing.is_empty()
            && (self.lacing.len() + packet.data.len() / 255 >= MAX_SEGMENTS
                || (self.duration_us > 0
                    && (self.granule - self.first) * 1_000_000 / HZ >= self.duration_us))
        {
            self.page(0)?;
        }
        self.append(&packet.data)?;
        let end = self
            .granule
            .checked_add(duration - i64::from(packet.discard_padding))
            .filter(|&g| g >= self.granule)
            .ok_or_else(|| Error::invalid("Opus 页时间戳无效"))?;
        self.granule = packet
            .end_position
            .filter(|&g| packet.flags.end_of_stream && (self.granule..=end).contains(&g))
            .unwrap_or(end);
        Ok(())
    }
    fn write_trailer(&mut self) -> MediaResult<()> {
        if !self.lacing.is_empty() {
            self.page(4)?;
        }
        self.out.flush()?;
        Ok(())
    }
}

struct Page {
    offset: u64,
    granule: i64,
    pts: i64,
    serial: u32,
    first: bool,
    last: bool,
}

pub(super) struct Layout {
    pages: Vec<Page>,
    head: Vec<u8>,
    pre_skip: i32,
}

// 限制索引内存和扫描读量。跨页包、多轨和大型输入继续由通用流式解复用器读取。
impl Layout {
    pub(super) fn scan(file: &mut LimitedFile, len: u64, head: &[u8]) -> Result<Option<Self>, i32> {
        if len > (crate::limits::memory_bytes() / 16).min(64 << 20) as u64
            || head.get(28..36) != Some(b"OpusHead")
        {
            return Ok(None);
        }
        let layout = Self::scan_pages(file, len);
        file.rewind().map_err(io_error)?;
        layout
    }

    fn scan_pages(file: &mut LimitedFile, len: u64) -> Result<Option<Self>, i32> {
        let mut offset = 0;
        let mut pages = Vec::new();
        let mut head = Vec::new();
        let mut pre_skip = 0;
        let mut previous = 0;
        let mut serial = 0;
        let mut packet_no = 0u32;
        let max_pages = (crate::limits::memory_bytes() / 128 / size_of::<Page>()).min(262144);
        let mut bytes = Vec::new();
        while offset < len {
            if pages.len() >= max_pages || len - offset < 27 {
                return Ok(None);
            }
            bytes.resize(27, 0);
            file.read_exact(&mut bytes).map_err(io_error)?;
            let flags = bytes[5];
            let id = u32::from_le_bytes(bytes[14..18].try_into().map_err(|_| INVALID)?);
            let n = bytes[26] as usize;
            if !bytes.starts_with(b"OggS\0")
                || n == 0
                || flags & 1 != 0
                || (flags & 2 != 0) != (packet_no == 0)
            {
                return Ok(None);
            }
            if packet_no == 0 {
                serial = id;
            } else if serial != id {
                return Ok(None);
            }
            if (27 + n) as u64 > len - offset {
                return Ok(None);
            }
            bytes.resize(27 + n, 0);
            file.read_exact(&mut bytes[27..]).map_err(io_error)?;
            let body = bytes[27..].iter().map(|&v| usize::from(v)).sum::<usize>();
            if bytes.last() == Some(&255) || (27 + n + body) as u64 > len - offset {
                return Ok(None);
            }
            bytes.resize(27 + n + body, 0);
            file.read_exact(&mut bytes[27 + n..]).map_err(io_error)?;
            let sum = u32::from_be_bytes(bytes[22..26].try_into().map_err(|_| INVALID)?);
            bytes[22..26].fill(0);
            if crc(crc_table().map_err(media_error)?, 0, &bytes) != sum {
                return Ok(None);
            }
            let data = &bytes[27 + n..];
            let granule = i64::from_le_bytes(bytes[6..14].try_into().map_err(|_| INVALID)?);
            if packet_no == 0 {
                if n != 1 || bytes[27] != 19 || data.get(18) != Some(&0) {
                    return Ok(None);
                }
                let Some(skip) = skip(data) else {
                    return Ok(None);
                };
                if !head.is_empty() && data != head {
                    return Ok(None);
                }
                pre_skip = i32::from(skip);
                if head.is_empty() {
                    head.extend_from_slice(data);
                }
            } else if packet_no == 1 {
                if bytes[27..27 + n].iter().filter(|&&n| n != 255).count() != 1
                    || !data.starts_with(b"OpusTags")
                {
                    return Ok(None);
                }
            } else {
                if granule < 0 || granule < previous {
                    return Ok(None);
                }
                if packet_no == 2 && flags & 4 == 0 {
                    // 允许音频第一包从非零时间开始。以第一页末尾 granule 反推首包时间。
                    let Some(samples) = page_samples(&bytes[27..27 + n], data) else {
                        return Ok(None);
                    };
                    previous = granule.saturating_sub(samples).max(0);
                }
                pages.try_reserve(1).map_err(|_| ENOMEM)?;
                pages.push(Page {
                    offset,
                    granule,
                    pts: previous - i64::from(pre_skip),
                    serial,
                    first: packet_no == 2,
                    last: flags & 4 != 0,
                });
                previous = granule;
            }
            if flags & 4 != 0 {
                packet_no = 0;
                previous = 0;
            } else {
                packet_no += 1;
            }
            offset += bytes.len() as u64;
        }
        Ok((!pages.is_empty()).then_some(Self {
            pages,
            head,
            pre_skip,
        }))
    }
}

fn split_packets(lacing: &[u8], data: &[u8], mut on_packet: impl FnMut(&[u8], i64)) -> Option<()> {
    let (mut pos, mut end) = (0, 0);
    for &size in lacing {
        end += size as usize;
        if size < 255 {
            let p = data.get(pos..end)?;
            on_packet(p, opus_samples(p)?);
            pos = end;
        }
    }
    (pos == data.len()).then_some(())
}
fn page_samples(lacing: &[u8], data: &[u8]) -> Option<i64> {
    let mut total = 0;
    split_packets(lacing, data, |_, n| total += n)?;
    Some(total)
}

pub(super) struct Reader {
    file: LimitedFile,
    layout: Layout,
    queue: VecDeque<AudioPacket>,
    next: usize,
    offset: i64,
    skip: i32,
}

impl Reader {
    pub(super) fn new(file: LimitedFile, layout: Layout) -> Self {
        Self {
            file,
            layout,
            queue: VecDeque::new(),
            next: 0,
            offset: 0,
            skip: 0,
        }
    }

    pub(super) fn configure(&self, t: &mut Track) {
        t.params.initial_padding = self.layout.pre_skip;
        t.params.seek_preroll = PREROLL;
        t.stream.start_time = self.layout.pages[0].pts + i64::from(self.layout.pre_skip);
    }

    pub(super) fn seek(&mut self, min: i64, mut ts: i64, max: i64, byte: bool, preroll: bool) {
        let pages = &self.layout.pages;
        if byte {
            self.next = pages.partition_point(|p| p.offset < ts.max(0) as u64);
        } else {
            if min > max {
                ts = max;
            }
            // 定位仅在当前逻辑链路内进行。时间倒退的下一段不应抢占当前段的落点。
            let current = self.next.saturating_sub(1);
            let first = pages[..=current].iter().rposition(|p| p.first).unwrap_or(0);
            let count = pages[first..]
                .iter()
                .position(|p| p.last)
                .map_or(pages.len() - first, |n| n + 1);
            let link = &pages[first..first + count];
            let after = link.partition_point(|p| p.pts <= ts);
            let before = after.saturating_sub(1);
            let fits = |page: &Page| (min..=max).contains(&page.pts);
            let index = if !fits(&link[before]) && link.get(after).is_some_and(fits) {
                after
            } else {
                before
            };
            self.next = first + index;
            if ts <= link[0].pts + i64::from(self.layout.pre_skip) && link[index].pts <= ts {
                self.next = first;
            }
        }
        self.skip = if preroll && !byte { PREROLL } else { 0 };
        self.queue.clear();
    }

    fn fill(&mut self) -> MediaResult<()> {
        let page = self.layout.pages.get(self.next).ok_or(Error::Eof)?;
        self.file.seek(SeekFrom::Start(page.offset))?;
        let mut header = [0; 27];
        self.file.read_exact(&mut header)?;
        let n = header[26] as usize;
        let mut lacing = [0; 255];
        self.file.read_exact(&mut lacing[..n])?;
        let mut data = vec![0; lacing[..n].iter().map(|&v| v as usize).sum()];
        self.file.read_exact(&mut data)?;
        let tab = crc_table()?;
        let sum = [header[22], header[23], header[24], header[25]];
        header[22..26].fill(0);
        let check = crc(tab, crc(tab, crc(tab, 0, &header), &lacing[..n]), &data);
        if sum != check.to_be_bytes() || header[14..18] != page.serial.to_le_bytes() {
            return Err(Error::invalid("Ogg 页已损坏或在定位后发生变化"));
        }
        let mut pts = page.pts;
        let mut queue = VecDeque::new();
        split_packets(&lacing[..n], &data, |data, duration| {
            let mut packet = AudioPacket::from_data(0, data.to_vec());
            packet.pts = Some(pts);
            packet.dts = packet.pts;
            packet.duration = duration;
            packet.flags.keyframe = true;
            packet.time_base = Rational::new(1, HZ as i32);
            pts = pts.saturating_add(duration);
            queue.push_back(packet);
        })
        .ok_or_else(|| Error::invalid("Opus 包无效"))?;
        let last = queue.back_mut().ok_or_else(|| Error::invalid("Ogg 空页"))?;
        last.end_position = Some(page.granule);
        if page.last {
            let discard = pts
                .saturating_sub(page.granule - i64::from(self.layout.pre_skip))
                .clamp(0, last.duration);
            last.flags.end_of_stream = true;
            last.duration -= discard;
            last.discard_padding = discard as u32;
        }
        if page.first {
            self.skip = self.layout.pre_skip;
        }
        self.offset = page.offset as i64;
        self.queue = queue;
        self.next += 1;
        Ok(())
    }
    pub(super) fn decorate(&mut self, pkt: &mut Packet, raw: &AudioPacket) -> Result<(), i32> {
        pkt.pos = self.offset;
        if raw.flags.end_of_stream {
            pkt.flags |= 32;
        }
        decoder::packet::skip_samples(
            pkt,
            std::mem::take(&mut self.skip),
            raw.discard_padding as i32,
        )
    }
}

impl Demuxer for Reader {
    fn read_header(&mut self) -> MediaResult<Vec<Stream>> {
        let mut s = Stream::new(0, CodecId::Opus);
        s.sample_rate = HZ as u32;
        s.channels = self.layout.head[9].into();
        s.time_base = Rational::new(1, HZ as i32);
        s.duration = self.layout.pages.iter().find(|p| p.last).map(|p| p.granule);
        s.extradata = self.layout.head.clone();
        Ok(vec![s])
    }
    fn read_packet(&mut self) -> MediaResult<AudioPacket> {
        if self.queue.is_empty() {
            self.fill()?;
        }
        self.queue.pop_front().ok_or(Error::Eof)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{self, Cursor};
    use std::sync::Mutex;

    #[derive(Clone, Default)]
    struct Bytes(Arc<Mutex<Vec<u8>>>);
    impl Write for Bytes {
        fn write(&mut self, data: &[u8]) -> io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(data);
            Ok(data.len())
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }
    fn output() -> Vec<u8> {
        let sink = Bytes::default();
        let job = crate::options::Job::parse(
            &[
                "-i",
                "in.caf",
                "-c",
                "copy",
                "-page_duration",
                "40000",
                "-fflags",
                "+bitexact",
                "-f",
                "ogg",
                "pipe:1",
            ]
            .map(Into::into),
        )
        .unwrap()
        .remove(0);
        let mut writer = Writer::new(Box::new(sink.clone()), &job, &Dictionary::new());
        let mut track = Stream::new(0, CodecId::Opus);
        track.sample_rate = 48000;
        track.channels = 2;
        track.extradata = b"OpusHead\x01\x02\x38\x01\x80\xbb\x00\x00\x00\x00\x00".to_vec();
        writer.write_header(&[track]).unwrap();
        for i in 0..5 {
            let mut data = vec![i; 255];
            data[0] = 0xf8;
            let mut packet = AudioPacket::from_data(0, data);
            if i == 4 {
                packet.discard_padding = 120;
            }
            writer.write_packet(&packet).unwrap();
        }
        writer.write_trailer().unwrap();
        sink.0.lock().unwrap().clone()
    }
    fn source(data: &[u8]) -> LimitedFile {
        LimitedFile {
            file: Box::new(Cursor::new(data.to_vec())),
            remaining: Arc::new(AtomicUsize::new(1 << 20)),
        }
    }

    #[test]
    fn bounded_opus_seek_and_eos_padding() {
        let data = output();
        let mut file = source(&data);
        let layout = Layout::scan(&mut file, data.len() as u64, &data)
            .unwrap()
            .unwrap();
        assert_eq!(layout.pages.len(), 3);
        let last = layout.pages.last().unwrap().offset;
        let mut reader = Reader::new(file, layout);
        let first = reader.read_packet().unwrap();
        assert_eq!(first.pts, Some(-312));
        assert_eq!(first.data.len(), 255);
        assert_eq!(reader.skip, 312);
        // 下限排除了第一页，第二页在范围内，旧页的待交付包应被清空。
        reader.seek(0, 1000, 2000, false, true);
        let second = reader.read_packet().unwrap();
        assert_eq!(reader.skip, 3840);
        assert_eq!((second.pts, second.data[1]), (Some(1608), 2));
        reader.seek(0, last as i64, i64::MAX, true, false);
        let final_packet = reader.read_packet().unwrap();
        assert!(final_packet.flags.end_of_stream);
        assert_eq!(final_packet.duration, 840);
        assert_eq!(final_packet.discard_padding, 120);
        assert_eq!(final_packet.end_position, Some(4680));
        assert!(matches!(reader.read_packet(), Err(Error::Eof)));
    }
    #[test]
    fn crc_or_truncation_prevents_building_an_invalid_index() {
        let mut data = output();
        for len in [1, 28, data.len() - 1] {
            let mut file = source(&data[..len]);
            assert!(
                Layout::scan(&mut file, len as u64, &data[..len])
                    .unwrap()
                    .is_none()
            );
        }
        *data.last_mut().unwrap() ^= 1;
        let mut file = source(&data);
        assert!(
            Layout::scan(&mut file, data.len() as u64, &data)
                .unwrap()
                .is_none()
        );
        assert_eq!(file.stream_position().unwrap(), 0);
    }
}
