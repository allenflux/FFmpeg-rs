//! 读取 TS 的 PAT、PMT 和 SDT，单个节目表最大 4096 字节，最多跟踪 256 个节目。
//! AAC 的一个 PES 可包含多个 ADTS 帧，需要按 ADTS 长度还原成独立包。
use super::*;
use std::collections::BTreeMap;

#[derive(Default)]
pub(in crate::probe) struct Program {
    pub id: u16,
    pub pmt: u16,
    pub pcr: u16,
    pub service: Option<(String, String)>,
    pub pids: Vec<u16>,
    latm: BTreeSet<u16>,
    pub opus: Option<(u16, u16)>,
}

impl Program {
    pub(in crate::probe) fn adjust_codec(&self, pid: u16, row: &mut Row) {
        if self.latm.contains(&pid) {
            for (key, val) in &mut row.0 {
                if *key == "codec_name" {
                    *val = json!("aac_latm");
                }
            }
        }
    }
}

pub(in crate::probe) fn matches(
    programs: &[Program],
    pids: &[u16],
    i: usize,
    select: &Selection,
    kind: &str,
    ordinal: &mut usize,
) -> bool {
    select.program.is_none_or(|id| {
        programs
            .iter()
            .any(|p| p.id == id && pids.get(i).is_some_and(|v| p.pids.contains(v)))
    }) && select.matches_member(kind, ordinal)
}

// 录制起点可能在传输包中间，必须依据连续同步字节定位，避免把负载里的 0x47 识别为包头。
pub(in crate::probe) fn sync(data: &[u8]) -> usize {
    (0..188)
        .find(|i| (0..3).all(|n| data.get(i + n * 188) == Some(&0x47)))
        .unwrap_or(0)
}

fn pair(data: &[u8]) -> u16 {
    u16::from_be_bytes([data[0], data[1]])
}
fn pid(data: &[u8]) -> u16 {
    pair(data) & 0x1fff
}
fn length(data: &[u8]) -> usize {
    usize::from(pair(data) & 0xfff)
}
fn service(mut data: &[u8]) -> Option<(String, String)> {
    while data.len() >= 2 {
        let n = usize::from(data[1]);
        let desc = data.get(2..2 + n)?;
        if data[0] == 0x48 {
            let len = usize::from(*desc.get(1)?);
            let provider = desc.get(2..2 + len)?;
            let size = usize::from(*desc.get(2 + len)?);
            let name = desc.get(3 + len..3 + len + size)?;
            return Some((
                String::from_utf8_lossy(name).into_owned(),
                String::from_utf8_lossy(provider).into_owned(),
            ));
        }
        data = &data[2 + n..];
    }
    None
}

fn parse(
    section: &[u8],
    programs: &mut BTreeMap<u16, Program>,
    services: &mut BTreeMap<u16, (String, String)>,
) {
    if section.len() < 12 || section[5] & 1 == 0 {
        return;
    }
    let payload = &section[8..section.len() - 4];
    match section[0] {
        0 => {
            for item in payload.as_chunks::<4>().0 {
                let id = pair(item);
                if id == 0 || programs.len() >= 256 {
                    continue;
                }
                programs.entry(id).or_insert_with(|| Program {
                    id,
                    pmt: pid(&item[2..]),
                    ..Default::default()
                });
            }
        }
        2 if payload.len() >= 4 => {
            let Some(p) = programs.get_mut(&pair(&section[3..])) else {
                return;
            };
            p.pcr = pid(payload);
            let Some(mut data) = payload.get(4 + length(&payload[2..])..) else {
                return;
            };
            while data.len() >= 5 && p.pids.len() < 256 {
                let elementary = pid(&data[1..]);
                if data[0] == 0x11 {
                    p.latm.insert(elementary);
                }
                if !p.pids.contains(&elementary) {
                    p.pids.push(elementary);
                }
                let end = 5 + length(&data[3..]);
                let Some(next) = data.get(end..) else { break };
                if data[0] == 6
                    && let Some(channels) = opus_descriptor(&data[5..end])
                {
                    p.opus = Some((elementary, channels));
                }
                data = next;
            }
        }
        0x42 if payload.len() >= 3 => {
            let mut data = &payload[3..];
            while data.len() >= 5 && services.len() < 256 {
                let n = length(&data[3..]);
                let Some(desc) = data.get(5..5 + n) else {
                    break;
                };
                if let Some(names) = service(desc) {
                    services.insert(pair(data), names);
                }
                data = &data[5 + n..];
            }
        }
        _ => {}
    }
}

pub(super) fn programs(file: &mut File) -> io::Result<(Vec<Program>, Vec<u16>)> {
    let mut data = Vec::new();
    file.rewind()?;
    file.take((crate::limits::memory_bytes() / 128).min(1 << 20) as u64)
        .read_to_end(&mut data)?;
    Ok(tables(&data))
}

pub(in crate::probe) fn has_epg(data: &[u8]) -> bool {
    data[sync(data)..].as_chunks::<188>().0.iter().any(|pkt| {
        if pkt[0] != 0x47 || pid(&pkt[1..]) != 18 || pkt[1] & 0xc0 != 0x40 || pkt[3] & 0x10 == 0 {
            return false;
        }
        let offset = if pkt[3] & 0x20 != 0 {
            5 + usize::from(pkt[4])
        } else {
            4
        };
        pkt.get(offset)
            .and_then(|n| pkt.get(offset + 1 + usize::from(*n)))
            .is_some_and(|id| (0x4e..=0x6f).contains(id))
    })
}

pub(in crate::probe) fn tables(data: &[u8]) -> (Vec<Program>, Vec<u16>) {
    let mut programs = BTreeMap::new();
    let mut services = BTreeMap::new();
    let mut pending = BTreeMap::<u16, Vec<u8>>::new();
    for pkt in data[sync(data)..].as_chunks::<188>().0 {
        if pkt[0] != 0x47 || pkt[1] & 0x80 != 0 || pkt[3] & 0x10 == 0 {
            continue;
        }
        let id = pid(&pkt[1..]);
        if !matches!(id, 0 | 17) && !programs.values().any(|p: &Program| p.pmt == id) {
            continue;
        }
        let offset = if pkt[3] & 0x20 != 0 {
            5 + usize::from(pkt[4])
        } else {
            4
        };
        let Some(mut payload) = pkt.get(offset..) else {
            continue;
        };
        let current = pending.entry(id).or_default();
        if pkt[1] & 0x40 != 0 {
            current.clear();
            let Some(&n) = payload.first() else {
                continue;
            };
            let Some(data) = payload.get(1 + usize::from(n)..) else {
                continue;
            };
            payload = data;
        } else if current.is_empty() {
            continue;
        }
        if current.len() + payload.len() > 4288 {
            current.clear();
            continue;
        }
        current.extend_from_slice(payload);
        if current.len() >= 3 {
            let n = 3 + length(&current[1..]);
            if let Some(section) = current.get(..n) {
                parse(section, &mut programs, &mut services);
                current.clear();
            }
        }
        if !programs.is_empty()
            && programs
                .values()
                .all(|p| !p.pids.is_empty() && services.contains_key(&p.id))
        {
            break;
        }
    }
    // 有些广播流将 LATM 声明成普通 AAC，需结合 PES 起始载荷中的 LOAS 同步字识别。
    let mut latm = BTreeSet::new();
    for pkt in data[sync(data)..].as_chunks::<188>().0 {
        if pkt[0] != 0x47 || pkt[1] & 0xc0 != 0x40 || pkt[3] & 0xd0 != 0x10 {
            continue;
        }
        let offset = if pkt[3] & 0x20 != 0 {
            5 + usize::from(pkt[4])
        } else {
            4
        };
        if let Some(pes) = pkt.get(offset..)
            && pes.len() >= 9
            && pes.starts_with(&[0, 0, 1])
            && (0xc0..=0xdf).contains(&pes[3])
            && let Some([0x56, b, ..]) = pes.get(9 + usize::from(pes[8])..)
            && b & 0xe0 == 0xe0
        {
            latm.insert(pid(&pkt[1..]));
        }
    }
    let mut ids = Vec::new();
    for p in programs.values_mut() {
        p.service = services.remove(&p.id);
        p.latm.extend(p.pids.iter().filter(|v| latm.contains(v)));
        ids.extend_from_slice(&p.pids);
    }
    (programs.into_values().collect(), ids)
}

// 读完节目表后回到首个完整传输包。只缓存原始 PAT 和 PMT，不复制之前的媒体负载。
pub(super) fn replay(
    mut file: File,
    programs: &[Program],
) -> io::Result<impl Read + Send + Sync + use<>> {
    let mut head = [0; 564];
    let n = file.read(&mut head)?;
    let offset = sync(&head[..n]) as u64;
    file.seek(std::io::SeekFrom::Start(offset))?;
    let mut headers = Vec::new();
    if let Some(program) = programs.first() {
        let mut reader = std::io::BufReader::new(&mut file);
        let mut pkt = [0; 188];
        for _ in 0..(crate::limits::memory_bytes() / 128).min(1 << 20) / 188 {
            if reader.read_exact(&mut pkt).is_err() {
                break;
            }
            if pkt[0] != 0x47 || pkt[1] & 0xc0 != 0x40 || pkt[3] & 0xd0 != 0x10 {
                continue;
            }
            let id = pid(&pkt[1..]);
            if id == 0 && headers.is_empty() {
                headers.extend_from_slice(&pkt);
            } else if id == program.pmt && !headers.is_empty() {
                headers.extend_from_slice(&pkt);
                break;
            }
        }
    }
    file.seek(std::io::SeekFrom::Start(offset))?;
    Ok(std::io::Cursor::new(headers).chain(std::io::BufReader::new(file)))
}

pub(super) use crate::media::adts::Adts;

// PES 位置由 188 字节传输包的起始标志确定。这里只建立紧凑的偏移表，
// 不再复制媒体内容；表超过预算后其余包的 pos 将保持未知。
#[derive(Default)]
pub(super) struct Timeline {
    offsets: BTreeMap<u16, std::collections::VecDeque<(u64, u8)>>,
    pub ids: BTreeMap<usize, u8>,
    pub adts_pos: Option<u64>,
    video: BTreeMap<usize, Packet>,
    step: BTreeMap<usize, i64>,
    bytes: usize,
}

impl Timeline {
    pub fn read(file: &mut File) -> io::Result<Self> {
        file.rewind()?;
        let mut head = [0; 564];
        let n = file.read(&mut head)?;
        let mut pos = sync(&head[..n]) as u64;
        file.seek(std::io::SeekFrom::Start(pos))?;
        let mut io = std::io::BufReader::new(file);
        let mut timeline = Self::default();
        let mut pkt = [0; 188];
        let mut left = (crate::limits::memory_bytes() / 2048).min(524288);
        while left != 0 {
            if let Err(err) = io.read_exact(&mut pkt) {
                if err.kind() == io::ErrorKind::UnexpectedEof {
                    break;
                }
                return Err(err);
            }
            if pkt[0] == 0x47 && pkt[1] & 0xc0 == 0x40 && pkt[3] & 0x10 != 0 {
                let at = if pkt[3] & 0x20 == 0 {
                    4
                } else {
                    5 + usize::from(pkt[4])
                };
                if let Some(&[0, 0, 1, stream_id]) = pkt.get(at..at + 4) {
                    timeline
                        .offsets
                        .entry(pid(&pkt[1..]))
                        .or_default()
                        .push_back((pos, stream_id));
                    left -= 1;
                }
            }
            pos = pos.saturating_add(188);
        }
        Ok(timeline)
    }
    pub fn position(&mut self, index: usize, pid: Option<&u16>) -> Option<u64> {
        let (pos, id) = self.offsets.get_mut(pid?)?.pop_front()?;
        self.ids.insert(index, id);
        Some(pos)
    }
    pub fn next(
        &mut self,
        demux: &mut dyn rff_format::Demuxer,
        streams: &[Stream],
    ) -> rff_core::Result<Packet> {
        loop {
            let current = match demux.read_packet() {
                Ok(v) => v,
                Err(Error::Eof) => {
                    let Some((i, mut last)) = self.video.pop_first() else {
                        return Err(Error::Eof);
                    };
                    self.bytes = self.bytes.saturating_sub(last.data.len());
                    if last.duration <= 0 {
                        last.duration = self.step.get(&i).copied().unwrap_or(0);
                    }
                    return Ok(last);
                }
                Err(e) => return Err(e),
            };
            let i = current.stream_index;
            let Some(s) = streams.get(i) else {
                return Err(Error::invalid("TS 包索引越界"));
            };
            if !matches!(s.codec_id, CodecId::H264 | CodecId::Hevc) {
                return Ok(current);
            }
            let ts = current.dts.or(current.pts);
            self.bytes = self.bytes.saturating_add(current.data.len());
            if self.bytes > crate::limits::memory_bytes() / 8 {
                return Err(Error::invalid("TS 待解码包超过预算"));
            }
            // 读取下一个视频起始边界后才得到本帧时长，期间的音频先输出。
            if let Some(mut previous) = self.video.insert(i, current) {
                self.bytes -= previous.data.len();
                if let Some(d) = ts
                    .zip(previous.dts.or(previous.pts))
                    .and_then(|(t, p)| t.checked_sub(p))
                    .filter(|&n| n > 0 && n < 90000)
                {
                    self.step.insert(i, d);
                }
                if previous.duration <= 0 {
                    previous.duration = self.step.get(&i).copied().unwrap_or(0);
                }
                return Ok(previous);
            }
        }
    }
}

// 只有同时声明 Opus 注册描述符和声道配置时才接管私有 TS 流。
fn opus_descriptor(mut descriptors: &[u8]) -> Option<u16> {
    let mut opus = false;
    let mut count = None;
    while !descriptors.is_empty() {
        let size = usize::from(*descriptors.get(1)?);
        let data = descriptors.get(2..2 + size)?;
        match (descriptors[0], data) {
            (5, b"Opus") => opus = true,
            (0x7f, [0x80, n @ 1..=8, ..]) => count = Some(u16::from(*n)),
            _ => {}
        }
        descriptors = &descriptors[2 + size..];
    }
    if opus { count } else { None }
}

pub(super) struct OpusTs {
    reader: std::io::BufReader<File>,
    pid: u16,
    channels: u16,
    next_pts: i64,
}

impl OpusTs {
    pub(super) fn new(file: File, pid: u16, channels: u16) -> Self {
        Self {
            reader: std::io::BufReader::new(file),
            pid,
            channels,
            next_pts: 0,
        }
    }

    fn read_pes(&mut self) -> rff_core::Result<Vec<u8>> {
        let mut data = Vec::new();
        let mut pkt = [0; 188];
        loop {
            if self.reader.read(&mut pkt[..1])? == 0 {
                return Err(if data.is_empty() {
                    Error::Eof
                } else {
                    Error::invalid("PES 包截断")
                });
            }
            self.reader.read_exact(&mut pkt[1..])?;
            if pkt[0] != 0x47 {
                return Err(Error::invalid("TS 同步字丢失"));
            }
            if pid(&pkt[1..]) != self.pid || pkt[3] & 16 == 0 {
                continue;
            }
            if pkt[1] & 0x80 != 0 || pkt[3] & 0xc0 != 0 {
                return Err(Error::invalid("TS 包损坏或加密"));
            }
            let pos = if pkt[3] & 32 == 0 {
                4
            } else {
                5 + usize::from(pkt[4])
            };
            let body = pkt
                .get(pos..)
                .ok_or_else(|| Error::invalid("TS 适配字段越界"))?;
            if pkt[1] & 0x40 != 0 {
                if !data.is_empty() {
                    return Err(Error::invalid("PES 包未结束"));
                }
            } else if data.is_empty() {
                continue;
            }
            data.extend_from_slice(body);
            if data.len() >= 6 {
                if !data.starts_with(&[0, 0, 1, 0xbd]) {
                    return Err(Error::invalid("无效的 Opus PES 包头"));
                }
                let end = 6 + usize::from(pair(&data[4..]));
                if data.len() >= end {
                    data.truncate(end);
                    return Ok(data);
                }
            }
        }
    }
}

impl rff_format::Demuxer for OpusTs {
    fn read_header(&mut self) -> rff_core::Result<Vec<Stream>> {
        let mut stream = Stream::new(0, CodecId::Opus);
        stream.channels = self.channels;
        stream.sample_rate = 48000;
        stream.time_base = rff_core::Rational::new(1, 90000);
        Ok(vec![stream])
    }
    fn read_packet(&mut self) -> rff_core::Result<Packet> {
        let invalid = || Error::invalid("无效的 TS Opus 访问单元");
        let pes = self.read_pes()?;
        let header = pes.get(..9).ok_or_else(invalid)?;
        let end = 9 + usize::from(header[8]);
        let pts = if header[7] & 128 == 0 {
            self.next_pts
        } else {
            let p = pes
                .get(9..end)
                .and_then(|h| h.get(..5))
                .ok_or_else(invalid)?;
            if p[0] & p[2] & p[4] & 1 != 1 {
                return Err(invalid());
            }
            (i64::from((p[0] >> 1) & 7) << 30)
                | (i64::from(pair(&p[1..]) >> 1) << 15)
                | i64::from(pair(&p[3..]) >> 1)
        };
        let mut data = pes.get(end..).ok_or_else(invalid)?;
        if data.len() < 3 || pair(data) & 0xffe0 != 0x7fe0 {
            return Err(invalid());
        }
        let flags = data[1];
        data = &data[2..];
        let mut size = 0;
        loop {
            let (&n, rest) = data.split_first().ok_or_else(invalid)?;
            data = rest;
            size += usize::from(n);
            if n != 255 {
                break;
            }
        }
        let mut trim = [0u16; 2];
        for (i, cut) in trim.iter_mut().enumerate() {
            if flags & (16 >> i) != 0 {
                *cut = pair(data.get(..2).ok_or_else(invalid)?);
                data = &data[2..];
            }
        }
        if flags & 4 != 0 {
            let n = usize::from(*data.first().ok_or_else(invalid)?);
            data = data.get(1 + n..).ok_or_else(invalid)?;
        }
        if data.len() != size {
            return Err(Error::unsupported("同一 PES 包中的多个 Opus 访问单元"));
        }
        let samples = audio_timing::opus_samples(data).ok_or_else(invalid)?;
        let mut pkt = Packet::from_data(0, data.to_vec());
        pkt.pts = Some(pts);
        pkt.dts = pkt.pts;
        pkt.duration = samples * 90000 / 48000;
        pkt.discard_padding = u32::from(trim[1]);
        if trim[0] != 0 {
            return Err(Error::unsupported("带前置裁剪的 TS Opus 包"));
        }
        self.next_pts = pts.saturating_add(pkt.duration);
        Ok(pkt)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn program_selection_counts_members_before_applying_ordinal() {
        let programs = [Program {
            id: 42,
            pids: vec![8, 9, 10],
            ..Default::default()
        }];
        let selector = Selection::parse("p:0x2a:v:1").unwrap();
        let mut ordinal = 0;
        let pids = [7, 8, 9, 10];
        for (i, kind) in ["video", "audio", "video", "video"].into_iter().enumerate() {
            assert_eq!(
                matches(&programs, &pids, i, &selector, kind, &mut ordinal),
                i == 3
            );
        }
        assert_eq!(ordinal, 2);
        assert!(Selection::parse("p:bad:v").is_err());
    }

    #[test]
    fn epg_needs_a_complete_eit_header_after_alignment() {
        let mut data = vec![0xff; 3 * 188 + 17];
        data[0] = 0x47;
        for chunk in data[17..].as_chunks_mut::<188>().0 {
            chunk[..6].copy_from_slice(&[0x47, 0x40, 0x12, 0x10, 0, 0x4e]);
        }
        assert_eq!(sync(&data), 17);
        assert!(has_epg(&data));
        for chunk in data[17..].as_chunks_mut::<188>().0 {
            chunk[4] = 0xff;
        }
        assert!(!has_epg(&data));
    }
}
