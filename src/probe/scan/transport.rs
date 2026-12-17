//! 读取 TS 的 PAT、PMT 和 SDT，单个节目表最大 4096 字节，最多跟踪 256 个节目。
//! AAC 的一个 PES 可包含多个 ADTS 帧，需要按 ADTS 长度还原成独立包。
use super::*;
use std::collections::BTreeMap;

#[derive(Default)]
pub(super) struct Program {
    pub id: u16,
    pub pmt: u16,
    pub pcr: u16,
    pub service: Option<(String, String)>,
    pub pids: Vec<u16>,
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
                if !p.pids.contains(&elementary) {
                    p.pids.push(elementary);
                }
                let Some(next) = data.get(5 + length(&data[3..])..) else {
                    break;
                };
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
    let mut programs = BTreeMap::new();
    let mut services = BTreeMap::new();
    let mut pending = BTreeMap::<u16, Vec<u8>>::new();
    let mut data = Vec::new();
    file.rewind()?;
    file.take((crate::limits::memory_bytes() / 128).min(1 << 20) as u64)
        .read_to_end(&mut data)?;
    for pkt in data.as_chunks::<188>().0 {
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
    let mut ids = Vec::new();
    for p in programs.values_mut() {
        p.service = services.remove(&p.id);
        ids.extend_from_slice(&p.pids);
    }
    Ok((programs.into_values().collect(), ids))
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
        let mut io = std::io::BufReader::new(file);
        let mut timeline = Self::default();
        let mut pkt = [0; 188];
        let mut left = (crate::limits::memory_bytes() / 2048).min(524288);
        let mut pos = 0u64;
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
