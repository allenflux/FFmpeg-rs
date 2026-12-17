//! 补充 Symphonia 未公开的 MP4 样本数、剪辑时长和容器标签。
//! 始终按盒子边界跳读，绝不把 mdat 或整张样本表读入内存。

use std::collections::BTreeMap;
use std::io::{self, Read, Seek, SeekFrom};

#[derive(Default)]
pub(super) struct Index {
    pub tracks: BTreeMap<u32, Track>,
    pub partial: bool,
    movie_matrix: Option<[i32; 9]>,
    // 轨道 ID 不一定连续，也不保证按文件中的顺序递增。
    order: Vec<u32>,
    pub tags: BTreeMap<String, String>,
    timescale: u32,
}

#[derive(Default)]
pub(super) struct Track {
    id: u32,
    pub enabled: bool,
    pub matrix: Option<[i32; 9]>,
    pub media_ticks: Option<u64>,
    pub nominal: Option<(u32, u64)>,
    scale: u32,
    pub duration: Option<f64>,
    pub priming: Option<u64>,
    pub count: Option<u32>,
    pub fragment_frames: u32,
    pub fragment_ticks: u64,
    pub fragment_start: Option<u64>,
    default_duration: u32,
    pub bytes: Option<u64>,
    pub codec: Option<[u8; 4]>,
    references: Vec<u32>,
    pub extra_size: Option<u64>,
    pub layer_bytes: Option<u64>,
    pub side_data: Vec<([u8; 4], Vec<u8>)>,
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

// 只有完整 moov 后的顶层 mdat 可以缺尾。索引、盒头和所有子盒仍需完整。
pub(super) fn header_end(file: &mut (impl Read + Seek), size: u64) -> io::Result<u64> {
    let mut moov = false;
    let mut pos = 0;
    for _ in 0..32768 {
        if size - pos < 8 {
            break;
        }
        let mut h = [0; 16];
        file.seek(SeekFrom::Start(pos))?;
        file.read_exact(&mut h[..8])?;
        let (length, prefix) = match number(&h, 0) {
            0 => break,
            1 => {
                file.read_exact(&mut h[8..])?;
                (wide_number(&h, 8), 16)
            }
            n => (u64::from(n), 8),
        };
        if length < prefix {
            break;
        }
        if length > size - pos {
            if moov && &h[4..8] == b"mdat" && size - pos > prefix {
                return Ok(pos);
            }
            break;
        }
        moov |= &h[4..8] == b"moov";
        pos += length;
    }
    Err(io::ErrorKind::InvalidData.into())
}

impl Index {
    pub fn read_header(file: &mut (impl Read + Seek), size: u64) -> io::Result<Self> {
        let mut index = Self {
            partial: true,
            ..Default::default()
        };
        let mut budget = (crate::limits::memory_bytes() / 4096).min(32768);
        index.scan(file, 0, size, 0, &mut Track::default(), &mut budget)?;
        let duration = index
            .tracks
            .values()
            .filter(|t| t.scale != 0)
            .filter_map(|t| Some(t.media_ticks? as f64 / f64::from(t.scale)))
            .reduce(f64::max);
        // 无样本的轨道按整个电影的跨度报告时长，不虚构帧数或码率。
        if let Some(d) = duration {
            for t in index
                .tracks
                .values_mut()
                .filter(|t| t.count.is_none() && t.media_ticks.is_none() && t.scale > 0)
            {
                t.media_ticks = Some((d * f64::from(t.scale)).round() as u64);
            }
        }
        Ok(index)
    }

    pub(super) fn groups(
        &self,
        opts: &super::Options,
        report: &mut super::Report,
    ) -> io::Result<()> {
        use super::{Map, Row};
        if self.tracks.is_empty() {
            return Ok(());
        }
        opts.access.count(self.order.len())?;
        if !self.tracks.values().any(|t| !t.references.is_empty()) {
            return Ok(());
        }
        if self.order.len() != self.tracks.len() {
            return Err(io::ErrorKind::InvalidData.into());
        }
        let mut pairs = Vec::<(u32, Vec<u32>)>::new();
        let mut seen = BTreeMap::new();
        for &id in &self.order {
            let track = &self.tracks[&id];
            for &target in &track.references {
                let Some(other) = self.tracks.get(&target) else {
                    continue;
                };
                if target == id {
                    continue;
                }
                let pos = *seen.entry(target).or_insert_with(|| {
                    pairs.push((target, vec![target]));
                    pairs.len() - 1
                });
                let list = &mut pairs[pos].1;
                // 数据轨道作为视频的附加描述，时间码引用则由视频指向时间码。
                if !list.contains(&id) {
                    if other.codec == Some(*b"tmcd") {
                        list.insert(list.len() - 1, id);
                    } else {
                        list.push(id);
                    }
                }
            }
        }
        if let Some(row) = &mut report.format {
            for (key, val) in &mut row.0 {
                match *key {
                    "nb_stream_groups" => *val = pairs.len().into(),
                    "nb_streams" if !pairs.is_empty() => *val = self.order.len().into(),
                    _ => {}
                }
            }
        }
        if !opts.group.enabled() && !opts.group_stream.enabled() {
            return Ok(());
        }
        let mut ordinal = 0;
        let mut selected = BTreeMap::new();
        for (idx, &id) in self.order.iter().enumerate() {
            let track = &self.tracks[&id];
            let (kind, codec) = match track.codec.as_ref() {
                Some(b"av01") => ("video", "av1"),
                Some(b"avc1" | b"avc3") => ("video", "h264"),
                Some(b"hvc1" | b"hev1" | b"dvhe" | b"dvh1") => ("video", "hevc"),
                Some(b"dvc " | b"dvcp" | b"dvpp" | b"dv5n" | b"dv5p") => ("video", "dvvideo"),
                Some(b"it35") => ("data", "itut_t35"),
                Some(b"tmcd") => ("data", "unknown"),
                Some(b"mp4a") => ("audio", "aac"),
                Some(b"sowt") => ("audio", "pcm_s16le"),
                _ => ("unknown", "unknown"),
            };
            if opts.select.matches(kind, &mut ordinal) {
                selected.insert(id, (idx, kind, codec));
            }
        }
        let mut budget = crate::limits::memory_bytes() / 64;
        for (idx, (id, members)) in pairs.into_iter().enumerate() {
            budget = budget
                .checked_sub((1 + members.len()) * 1024)
                .ok_or(io::ErrorKind::OutOfMemory)?;
            let mut row = Row::default();
            row.add("index", idx);
            row.add("id", format!("0x{id:x}"));
            row.add("nb_streams", members.len());
            row.add("type", "Track Reference");
            row.finish(&opts.group, Map::new(), Map::new());
            let mut rows = Vec::new();
            if opts.group_stream.enabled() {
                for member in members {
                    let Some(&(index, kind, codec)) = selected.get(&member) else {
                        continue;
                    };
                    let track = &self.tracks[&member];
                    let mut item = Row::default();
                    item.add("index", index);
                    item.add("codec_name", codec);
                    item.add("codec_type", kind);
                    if let Some(tag) = track.codec {
                        item.add(
                            "codec_tag_string",
                            String::from_utf8_lossy(&tag).into_owned(),
                        );
                    }
                    item.add("id", format!("0x{member:x}"));
                    if let Some(size) = track.extra_size {
                        item.add("extradata_size", size);
                    }
                    item.finish(&opts.group_stream, Map::new(), Map::new());
                    rows.push(item);
                }
            }
            report.groups.push((row, rows));
        }
        Ok(())
    }

    pub fn by_stream(&self, stream: &rff_format::Stream) -> Option<&Track> {
        let track = self.tracks.get(self.order.get(stream.index)?)?;
        // 解复用器可能跳过不支持的轨道，不能把前一轨的帧数套给下一轨。
        (track.codec == stream.codec_tag).then_some(track)
    }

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
                b"tref" if depth == 2 => {
                    // 每个引用子盒含一个或多个大端轨道 ID，必须在读完所有轨道后再解析引用。
                    let mut offset = start;
                    while pos - offset >= 8 && *budget > 0 {
                        *budget -= 1;
                        file.seek(SeekFrom::Start(offset))?;
                        file.read_exact(&mut data[..8])?;
                        let n = u64::from(number(&data, 0));
                        if n < 8 || n > pos - offset || n % 4 != 0 {
                            break;
                        }
                        if matches!(&data[4..8], b"tmcd" | b"cdsc" | b"rndr") {
                            for _ in 0..(n - 8) / 4 {
                                if track.references.len() >= 256 || *budget == 0 {
                                    return Err(io::Error::new(
                                        io::ErrorKind::OutOfMemory,
                                        "轨道引用超过探测预算",
                                    ));
                                }
                                *budget -= 1;
                                file.read_exact(&mut data[..4])?;
                                track.references.push(number(&data, 0));
                            }
                        }
                        offset += n;
                    }
                }
                b"udta" if depth == 1 => {
                    self.scan(file, start, pos, depth + 1, track, budget)?;
                }
                b"meta" if depth == 2 && len >= 4 => {
                    // QuickTime 的 meta 直接从 hdlr 盒开始，ISO 版本另有四字节版本与标记。
                    file.read_exact(&mut data[..len])?;
                    let skip = if len >= 8 && &data[4..8] == b"hdlr" {
                        0
                    } else {
                        4
                    };
                    self.scan(file, start + skip, pos, depth + 1, track, budget)?;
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
                    self.order.push(entry.id);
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
                    let offset = if data[0] == 1 { 48 } else { 36 };
                    if len >= offset + 36 {
                        self.movie_matrix = Some(std::array::from_fn(|i| {
                            number(&data, offset + i * 4) as i32
                        }));
                    }
                }
                b"mdhd" if self.partial && len >= 20 => {
                    file.read_exact(&mut data[..len])?;
                    let (scale, ticks) = if data[0] == 1 && len >= 32 {
                        (number(&data, 20), wide_number(&data, 24))
                    } else {
                        (number(&data, 12), u64::from(number(&data, 16)))
                    };
                    track.scale = scale;
                    track.media_ticks = (ticks > 0 && ticks <= i64::MAX as u64).then_some(ticks);
                }
                b"stts" if self.partial && len >= 16 => {
                    file.read_exact(&mut data[..len])?;
                    let runs = number(&data, 4) as usize;
                    if runs as u64 > (pos - start - 8) / 8 {
                        return Err(io::ErrorKind::InvalidData.into());
                    }
                    // 计时精度有限时，相邻时间间隔常交替取整。合并前几组相近的间隔，
                    // 遇到停顿或时间戳修正就结束，平均帧率仍按整条轨道计算。
                    let mut count = 0u32;
                    let mut ticks = 0u64;
                    let first = number(&data, 12);
                    for e in data[8..len].as_chunks::<8>().0.iter().take(runs) {
                        let n = number(e, 0);
                        let delta = number(e, 4);
                        if first.abs_diff(delta) > first / 50 || n == 0 {
                            break;
                        }
                        let Some(total) = count.checked_add(n) else {
                            break;
                        };
                        count = total;
                        ticks += u64::from(n) * u64::from(delta);
                        if first != delta {
                            break;
                        }
                    }
                    track.nominal = (ticks > 0).then_some((count, ticks));
                }
                b"tkhd" if len >= 36 => {
                    file.read_exact(&mut data[..len])?;
                    let wide = data[0] == 1;
                    track.id = number(&data, if wide { 20 } else { 12 });
                    track.enabled = data[3] & 1 != 0;
                    let offset = if wide { 52 } else { 40 };
                    if len >= offset + 36 {
                        let mut matrix: [i32; 9] =
                            std::array::from_fn(|i| number(&data, offset + i * 4) as i32);
                        // 先执行轨道变换，再执行电影变换。平移和透视使用不同的定点精度。
                        if let Some(movie) = self.movie_matrix {
                            matrix = std::array::from_fn(|i| {
                                (0..3)
                                    .map(|k| {
                                        let a = i64::from(matrix[(i / 3) * 3 + k]);
                                        let b = i64::from(movie[k * 3 + i % 3]);
                                        (a * b) >> [16, 16, 30][k]
                                    })
                                    .sum::<i64>() as i32
                            });
                        }
                        if matrix != [65536, 0, 0, 0, 65536, 0, 0, 0, 1 << 30] {
                            track.matrix = Some(matrix);
                        }
                    }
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
                    // 多层 HEVC 把附加的参数集存放在 lhvC。普通视频样本描述头是 86 字节。
                    let size = u64::from(number(&data, 8));
                    if size <= pos - start - 8 {
                        match &data[12..16] {
                            b"it35" if size >= 17 => {
                                file.read_exact(&mut data[16..25])?;
                                if u64::from(data[24]) <= size - 17 {
                                    track.extra_size = Some(u64::from(data[24]));
                                }
                            }
                            b"tmcd" if size > 16 => track.extra_size = Some(size - 16),
                            _ => {}
                        }
                    }
                    if matches!(
                        &data[12..16],
                        b"hvc1"
                            | b"hev1"
                            | b"avc1"
                            | b"avc3"
                            | b"vp09"
                            | b"av01"
                            | b"dvh1"
                            | b"dvhe"
                    ) && size >= 86
                        && size <= pos - start - 8
                    {
                        let end = start + 8 + size;
                        let mut child = start + 8 + 86;
                        let mut base = false;
                        while end - child >= 8 && *budget > 0 {
                            *budget -= 1;
                            file.seek(SeekFrom::Start(child))?;
                            file.read_exact(&mut data[..8])?;
                            let n = u64::from(number(&data, 0));
                            if n < 8 || n > end - child {
                                break;
                            }
                            match &data[4..8] {
                                b"hvcC" if n >= 8 + 23 => {
                                    base = true;
                                    track.extra_size = Some(n - 8);
                                }
                                b"av1C" | b"avcC" if n > 8 => track.extra_size = Some(n - 8),
                                b"amve" | b"st3d" | b"sv3d" | b"dvcC" | b"dvvC" | b"dvwC"
                                | b"hvcE"
                                    if n <= 4104 =>
                                {
                                    let tag = [data[4], data[5], data[6], data[7]];
                                    if !track.side_data.iter().any(|(t, _)| *t == tag) {
                                        let mut payload = vec![0; (n - 8) as usize];
                                        file.read_exact(&mut payload)?;
                                        track.side_data.push((tag, payload));
                                    }
                                }
                                // 只合并六字节配置头之后的数组，不重复计算头本身。
                                b"lhvC" if base && n >= 8 + 6 => {
                                    track.layer_bytes =
                                        Some(track.layer_bytes.unwrap_or_default() + n - 14);
                                }
                                _ => {}
                            }
                            child += n;
                        }
                    }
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
    fn partial_metadata_requires_complete_movie_and_payload_header() {
        use std::io::Cursor;
        let valid = b"\0\0\0\x08moov\0\0\0\x12mdatX";
        let mut file = Cursor::new(valid);
        assert_eq!(header_end(&mut file, valid.len() as u64).unwrap(), 8);
        assert!(Index::read(&mut file, valid.len() as u64).is_err());
        for invalid in [
            &b"\0\0\0\x18moovX"[..],
            b"\0\0\0\x18mdatX",
            b"\0\0\0\x08moov\0\0\0\x12freeX",
            b"\0\0\0\x08moov\0\0\0\x01mdatX",
            b"\0\0\0\x08moov\0\0\0\x12mdat",
        ] {
            assert!(header_end(&mut Cursor::new(invalid), invalid.len() as u64).is_err());
        }
    }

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
