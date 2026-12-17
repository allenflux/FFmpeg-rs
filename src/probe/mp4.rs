//! 补充 Symphonia 未公开的 MP4 样本数、剪辑时长和容器标签。
//! 始终按盒子边界跳读，绝不把 mdat 或整张样本表读入内存。

use std::collections::BTreeMap;
use std::io::{self, Read, Seek, SeekFrom};

#[derive(Default)]
pub(super) struct Index {
    pub tracks: BTreeMap<u32, Track>,
    pub tags: BTreeMap<String, String>,
    timescale: u32,
}

#[derive(Default)]
pub(super) struct Track {
    id: u32,
    pub enabled: bool,
    pub duration: Option<f64>,
    pub priming: Option<u64>,
    pub count: Option<u32>,
    pub fragment_frames: u32,
    pub fragment_ticks: u64,
    pub fragment_start: Option<u64>,
    default_duration: u32,
    pub bytes: Option<u64>,
    pub codec: Option<[u8; 4]>,
    pub handler: Option<String>,
}

fn number(bytes: &[u8], offset: usize) -> u32 {
    u32::from_be_bytes([
        bytes[offset],
        bytes[offset + 1],
        bytes[offset + 2],
        bytes[offset + 3],
    ])
}

fn wide_number(bytes: &[u8], offset: usize) -> u64 {
    (u64::from(number(bytes, offset)) << 32) | u64::from(number(bytes, offset + 4))
}

impl Track {
    // 分片 MP4 可以没有静态样本表。trun 每个样本的字段由标记位决定，
    // 未单独列出时长时采用 tfhd 的默认值，全程不按样本数申请内存。
    fn fragment_run(&mut self, data: &[u8]) -> io::Result<()> {
        let flags = number(data, 0);
        let count = number(data, 4);
        let offset = 8 + 4 * (flags & 5).count_ones() as usize;
        let stride = 4 * (flags & 0xf00).count_ones() as usize;
        if offset > data.len() || (stride != 0 && count as usize > (data.len() - offset) / stride) {
            return Err(io::ErrorKind::InvalidData.into());
        }
        if self.fragment_frames == 0 && flags & 0x800 != 0 && count > 0 {
            let cts = number(data, offset + stride - 4);
            self.fragment_start = Some(self.fragment_ticks.saturating_add(u64::from(cts)));
        }
        let ticks = if flags & 0x100 != 0 {
            data[offset..]
                .chunks_exact(stride)
                .take(count as usize)
                .map(|entry| u64::from(number(entry, 0)))
                .sum()
        } else {
            u64::from(count) * u64::from(self.default_duration)
        };
        self.fragment_ticks = self.fragment_ticks.saturating_add(ticks);
        self.fragment_frames = self.fragment_frames.saturating_add(count);
        Ok(())
    }
}

impl Index {
    pub fn read(file: &mut (impl Read + Seek), size: u64) -> io::Result<Self> {
        let mut index = Self::default();
        let mut budget = (crate::limits::memory_bytes() / 4096).min(32768);
        index.scan(file, 0, size, 0, &mut Track::default(), &mut budget)?;
        if let Some(value) = index.tags.get("iTunSMPB")
            && let Some(delay) = super::scan::itunes_padding(value.as_bytes())
            && let Some(track) = index
                .tracks
                .values_mut()
                .find(|s| s.codec == Some(*b"mp4a"))
            && track.priming.unwrap_or(0) == 0
        {
            track.priming = Some(u64::from(delay));
        }
        Ok(index)
    }

    fn scan(
        &mut self,
        file: &mut (impl Read + Seek),
        mut pos: u64,
        end: u64,
        depth: u8,
        track: &mut Track,
        budget: &mut usize,
    ) -> io::Result<()> {
        while end.saturating_sub(pos) >= 8 && *budget > 0 {
            *budget -= 1;
            let mut header = [0; 8];
            file.seek(SeekFrom::Start(pos))?;
            file.read_exact(&mut header)?;
            let (size, prefix) = match number(&header, 0) {
                0 => (end - pos, 8),
                1 if end - pos >= 16 => {
                    let mut extended = [0; 8];
                    file.read_exact(&mut extended)?;
                    (u64::from_be_bytes(extended), 16)
                }
                size => (size as u64, 8),
            };
            if size < prefix || size > end - pos {
                return Err(io::ErrorKind::InvalidData.into());
            }
            // Symphonia 在读取这些索引时会分配样本表。媒体载荷不参与索引预算。
            if matches!(&header[4..], b"moov" | b"ftyp" | b"moof" | b"sidx")
                && size > (crate::limits::memory_bytes() / 8) as u64
            {
                return Err(io::Error::new(
                    io::ErrorKind::OutOfMemory,
                    "MP4 索引超出内存预算",
                ));
            }
            let start = pos + prefix;
            pos += size;
            let len = (pos - start).min(128) as usize;
            let mut data = [0; 128];
            match &header[4..] {
                b"moov" | b"mdia" | b"minf" | b"stbl" | b"edts" | b"moof" if depth < 6 => {
                    self.scan(file, start, pos, depth + 1, track, budget)?;
                }
                b"udta" if depth == 1 => {
                    self.scan(file, start, pos, depth + 1, track, budget)?;
                }
                b"meta" if depth == 2 && len >= 4 => {
                    self.scan(file, start + 4, pos, depth + 1, track, budget)?;
                }
                b"ilst" if depth == 3 => {
                    self.scan(file, start, pos, depth + 1, track, budget)?;
                }
                b"----" if depth == 4 && pos - start <= 1024 => {
                    // iTunes 允许任意顺序的 name、mean 和 data 子盒。
                    let mut bytes = [0; 1024];
                    let mut rest = &mut bytes[..(pos - start) as usize];
                    file.read_exact(rest)?;
                    let mut name = false;
                    let mut mean = false;
                    let mut value = None;
                    while rest.len() >= 12 {
                        let n = number(rest, 0) as usize;
                        if n < 12 || n > rest.len() {
                            break;
                        }
                        let (item, next) = rest.split_at_mut(n);
                        match &item[4..8] {
                            b"name" => name = &item[12..] == b"iTunSMPB",
                            b"mean" => mean = &item[12..] == b"com.apple.iTunes",
                            b"data" if n >= 16 => value = std::str::from_utf8(&item[16..]).ok(),
                            _ => {}
                        }
                        rest = next;
                    }
                    if name
                        && mean
                        && let Some(v) = value
                    {
                        self.tags.insert("iTunSMPB".into(), v.into());
                    }
                }
                b"traf" if depth == 1 => {
                    let mut fragment = Track::default();
                    self.scan(file, start, pos, depth + 1, &mut fragment, budget)?;
                    if let Some(target) = self.tracks.get_mut(&fragment.id) {
                        target.fragment_start = target.fragment_start.or(fragment.fragment_start);
                        target.fragment_ticks = target.fragment_ticks.max(fragment.fragment_ticks);
                        target.fragment_frames = target
                            .fragment_frames
                            .saturating_add(fragment.fragment_frames);
                    }
                }
                b"tfhd" if len >= 8 => {
                    file.read_exact(&mut data[..len])?;
                    let flags = number(&data, 0);
                    track.id = number(&data, 4);
                    let offset = 8 + 8 * (flags & 1) as usize + 4 * usize::from(flags & 2 != 0);
                    if flags & 8 != 0 && len >= offset + 4 {
                        track.default_duration = number(&data, offset);
                    }
                }
                b"tfdt" if len >= 8 => {
                    file.read_exact(&mut data[..len])?;
                    track.fragment_ticks = if data[0] == 1 && len >= 12 {
                        wide_number(&data, 4)
                    } else {
                        u64::from(number(&data, 4))
                    };
                }
                b"trun" if len >= 8 => {
                    let bytes = pos - start;
                    if bytes > (crate::limits::memory_bytes() / 32) as u64
                        || bytes.div_ceil(4096) > *budget as u64
                    {
                        return Err(io::Error::new(
                            io::ErrorKind::OutOfMemory,
                            "分片索引超出预算",
                        ));
                    }
                    *budget -= bytes.div_ceil(4096) as usize;
                    let mut payload = Vec::new();
                    file.take(bytes).read_to_end(&mut payload)?;
                    if payload.len() as u64 != bytes {
                        return Err(io::ErrorKind::UnexpectedEof.into());
                    }
                    track.fragment_run(&payload)?;
                }
                b"trak" if depth == 1 => {
                    let mut entry = Track::default();
                    self.scan(file, start, pos, depth + 1, &mut entry, budget)?;
                    self.tracks.insert(entry.id, entry);
                }
                b"ftyp" if len >= 8 => {
                    file.read_exact(&mut data[..len])?;
                    self.tags.insert(
                        "major_brand".into(),
                        String::from_utf8_lossy(&data[..4]).into(),
                    );
                    self.tags
                        .insert("minor_version".into(), number(&data, 4).to_string());
                    self.tags.insert(
                        "compatible_brands".into(),
                        String::from_utf8_lossy(&data[8..len]).into(),
                    );
                }
                b"mvhd" if len >= 24 => {
                    file.read_exact(&mut data[..len])?;
                    self.timescale = number(&data, if data[0] == 1 { 20 } else { 12 });
                }
                b"tkhd" if len >= 36 => {
                    file.read_exact(&mut data[..len])?;
                    let wide = data[0] == 1;
                    track.id = number(&data, if wide { 20 } else { 12 });
                    track.enabled = data[3] & 1 != 0;
                    let duration = if wide {
                        wide_number(&data, 28)
                    } else {
                        u64::from(number(&data, 20))
                    };
                    if self.timescale != 0 && duration != 0 {
                        track.duration = Some(duration as f64 / self.timescale as f64);
                    }
                }
                b"elst" if len >= 20 && self.timescale > 0 => {
                    file.read_exact(&mut data[..len])?;
                    if number(&data, 4) == 1 {
                        let (duration, start) = if data[0] == 1 && len >= 28 {
                            (wide_number(&data, 8), wide_number(&data, 16) as i64)
                        } else {
                            (
                                u64::from(number(&data, 8)),
                                i64::from(number(&data, 12) as i32),
                            )
                        };
                        if duration != 0 && start >= 0 {
                            track.duration = Some(duration as f64 / self.timescale as f64);
                            track.priming = Some(start as u64);
                        }
                    }
                }
                b"hdlr" if len > 24 => {
                    file.read_exact(&mut data[..len])?;
                    let name = String::from_utf8_lossy(&data[24..len]);
                    track.handler = Some(name.trim_end_matches('\0').into());
                }
                b"stsd" if len >= 16 => {
                    file.read_exact(&mut data[..16])?;
                    track.codec = data[12..16].try_into().ok();
                }
                b"stsz" if len >= 12 => {
                    file.read_exact(&mut data[..12])?;
                    let fixed = number(&data, 4);
                    let count = number(&data, 8);
                    if count > 0 {
                        track.count = Some(count);
                    }
                    // 码率只需要总字节数。限制累计读取量，防止畸形表拖慢探测。
                    if fixed > 0 {
                        track.bytes = Some(u64::from(fixed) * u64::from(count));
                    } else if count > 0 && u64::from(count) * 4 <= pos - start - 12 {
                        let mut buf = [0; 4096];
                        let mut total = 0;
                        let mut left = u64::from(count) * 4;
                        while left > 0 && *budget > 0 {
                            let n = left.min(buf.len() as u64) as usize;
                            file.read_exact(&mut buf[..n])?;
                            total += buf[..n]
                                .as_chunks::<4>()
                                .0
                                .iter()
                                .map(|b| u64::from(u32::from_be_bytes(*b)))
                                .sum::<u64>();
                            left -= n as u64;
                            *budget -= 1;
                        }
                        track.bytes = (left == 0).then_some(total);
                    }
                }
                _ => {}
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fragmented_duration_uses_each_sample() {
        let mut track = Track::default();
        let payload = [0x300u32, 2, 3528, 258, 1024, 258]
            .into_iter()
            .flat_map(u32::to_be_bytes)
            .collect::<Vec<_>>();
        track.fragment_run(&payload).unwrap();
        assert_eq!(track.fragment_frames, 2);
        assert_eq!(track.fragment_ticks, 4552);
        assert!(track.fragment_run(&payload[..12]).is_err());
    }

    #[test]
    fn fragmented_duration_uses_tfhd_default() {
        let mut track = Track {
            default_duration: 512,
            ..Track::default()
        };
        let payload = [0xa05u32, 2, 788, 33554432, 2776, 1024, 867, 2560]
            .into_iter()
            .flat_map(u32::to_be_bytes)
            .collect::<Vec<_>>();
        track.fragment_run(&payload).unwrap();
        assert_eq!(track.fragment_ticks, 1024);
        assert_eq!(track.fragment_start, Some(1024));
    }
}
