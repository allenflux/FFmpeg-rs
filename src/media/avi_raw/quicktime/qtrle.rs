// SPDX-License-Identifier: LGPL-2.1-or-later
//! QuickTime Animation。参考 libavcodec/qtrleenc.c 的逐行最短码流选择和 qtrle.c 的增量更新。
//! 非关键帧只保留前一帧，MOV 的样本表单独统计，不缓存整段压缩数据。
use super::{
    File, Header, Job, Kind, Md5Writer, Read, Result, Seek, SeekFrom, atom, be, child, convert,
    moov, nums, scc, words,
};
use crate::{convert::pixels::Format, media::Staging};
use std::io::Write;

pub(super) fn depth(name: &str) -> Result<u16> {
    match name {
        "gray" => Ok(40),
        "rgb555be" => Ok(16),
        "rgb24" => Ok(24),
        "argb" => Ok(32),
        _ => Err("QuickTime Animation 不支持指定的像素格式".into()),
    }
}
fn encode_line(row: &[u8], prior: Option<&[u8]>, unit: usize, gray: bool, output: &mut Vec<u8>) {
    let width = row.len() / unit;
    let mut cost = vec![0usize; width + 1];
    let mut codes = vec![(0i8, 0usize); width];
    let max = usize::MAX / 4;
    let (mut cheapest, mut second) = ((max, width), (max, width));
    let (mut skip, mut repeat) = (0, 0);
    for i in (0..width).rev() {
        if i + 127 < cheapest.1 {
            cheapest = second;
            second = (max, width);
        }
        let first = usize::from(i == 0);
        cheapest.0 += first;
        second.0 += first;
        let one = cost[i + 1] + unit + 1 + first;
        if one <= second.0 {
            if one <= cheapest.0 {
                second.0 = max;
                cheapest = (one, i + 1);
            } else {
                second = (one, i + 1);
            }
        }
        let start = i * unit;
        let sample = &row[start..start + unit];
        skip = if prior.is_some_and(|p| &p[start..start + unit] == sample) {
            (skip + 1).min(254)
        } else {
            0
        };
        repeat = if i + 1 < width && &row[start + unit..start + 2 * unit] == sample {
            (repeat + 1).min(128)
        } else {
            1
        };
        let skip_cost = cost[i + skip] + 2 - first;
        let repeat_cost = cost[i + repeat] + unit + 1 + first;
        let (c, code, len) = if repeat > 1 && (skip == 0 || repeat_cost < skip_cost) {
            (repeat_cost, (0u8.wrapping_sub(repeat as u8)) as i8, repeat)
        } else if skip > 0 {
            (skip_cost, 0, skip)
        } else {
            (cheapest.0, (cheapest.1 - i) as i8, cheapest.1 - i)
        };
        codes[i] = (code, len);
        cost[i] = c;
        cheapest.0 += unit;
        second.0 += unit;
    }
    let mut x = 0;
    if codes[0].0 == 0 {
        x = codes[0].1;
    }
    output.push((x + 1) as u8);
    while x < width {
        let (cmd, n) = codes[x];
        output.push(cmd as u8);
        if cmd == 0 {
            output.push((n + 1) as u8);
        } else {
            let count = if cmd < 0 { 1 } else { n };
            let bytes = &row[x * unit..(x + count) * unit];
            if gray {
                output.extend(bytes.iter().map(|v| !v));
            } else {
                output.extend(bytes);
            }
        }
        x += n;
    }
    output.push(255);
}

fn encode_frame(
    data: &[u8],
    prior: Option<&[u8]>,
    h: usize,
    unit: usize,
    gray: bool,
) -> Result<Vec<u8>> {
    let stride = data.len() / h;
    let row = |v: usize| &data[v * stride..(v + 1) * stride];
    let (mut y, mut end) = (0, h);
    if let Some(previous) = prior {
        while y < h && row(y) == &previous[y * stride..(y + 1) * stride] {
            y += 1;
        }
        while end > y && row(end - 1) == &previous[(end - 1) * stride..end * stride] {
            end -= 1;
        }
    }
    let mut packet = vec![0; 4];
    if y == h || y == 0 && end == h {
        packet.extend([0; 2]);
    } else {
        for field in [8, y as u16, 0, (end - y) as u16, 0] {
            packet.extend(field.to_be_bytes());
        }
    }
    for i in y..end {
        let prev = prior.map(|p| &p[i * stride..(i + 1) * stride]);
        encode_line(row(i), prev, unit, gray, &mut packet);
    }
    packet.push(0);
    let len = u32::try_from(packet.len())?;
    packet[..4].copy_from_slice(&len.to_be_bytes());
    Ok(packet)
}

pub(super) struct Samples {
    sizes: Vec<u32>,
    keys: Vec<u32>,
}
impl Samples {
    pub(super) fn index(&self, out: &mut Vec<u8>, mut pos: u32) -> Result<()> {
        let n = self.sizes.len() as u32;
        if self.keys.len() != self.sizes.len() {
            let mut stss = vec![];
            words(&mut stss, &[0, self.keys.len() as u32]);
            words(&mut stss, &self.keys);
            atom(out, b"stss", &stss);
        }
        let mut offsets = vec![];
        let mut mapping = vec![];
        let mut prev = 0;
        let mut i = 0;
        while i < self.sizes.len() {
            let mut len = self.sizes[i];
            let mut count = 1;
            while i + count < self.sizes.len()
                && u64::from(len) + u64::from(self.sizes[i + count]) < 1 << 20
            {
                len += self.sizes[i + count];
                count += 1;
            }
            offsets.push(pos);
            pos = pos.checked_add(len).ok_or("MOV 文件偏移超出 32 位")?;
            if count != prev {
                mapping.extend([offsets.len() as u32, count as u32, 1]);
                prev = count;
            }
            i += count;
        }
        let mut stsc = vec![];
        words(&mut stsc, &[0, mapping.len() as u32 / 3]);
        words(&mut stsc, &mapping);
        atom(out, b"stsc", &stsc);
        if self.sizes.iter().all(|&v| v == self.sizes[0]) {
            nums(out, b"stsz", &[0, self.sizes[0], n]);
        } else {
            let mut stsz = vec![];
            words(&mut stsz, &[0, 0, n]);
            words(&mut stsz, &self.sizes);
            atom(out, b"stsz", &stsz);
        }
        let mut stco = vec![];
        words(&mut stco, &[0, offsets.len() as u32]);
        words(&mut stco, &offsets);
        atom(out, b"stco", &stco);
        Ok(())
    }
}

pub(super) fn encode(
    job: &Job,
    h: &Header,
    count: u32,
    mut next: impl FnMut() -> Result<Vec<u8>>,
) -> Result<()> {
    let format = h.kind.input()?;
    let bpp = depth(format.name())?;
    let gray = bpp == 40;
    let unit = if gray { 4 } else { usize::from(bpp / 8) };
    if gray && !h.size.0.is_multiple_of(4) {
        return Err("灰度 QuickTime Animation 宽度必须是 4 的倍数".into());
    }
    if count as usize > crate::limits::memory_bytes() / 256 {
        return Err("MOV 索引超过预算".into());
    }
    let gop = job
        .vopts
        .get("g")
        .map(str::parse::<u32>)
        .transpose()?
        .unwrap_or(12);
    let (staging, mut file) = Staging::open(job)?;
    let mut head = vec![];
    atom(&mut head, b"ftyp", b"qt  \0\0\x02\0qt  ");
    atom(&mut head, b"wide", &[]);
    let mdat = head.len() as u64;
    atom(&mut head, b"mdat", &[]);
    file.write_all(&head)?;
    let mut samples = Samples {
        sizes: vec![],
        keys: vec![],
    };
    let mut last = None;
    for i in 0..count {
        let data = next()?;
        if data.len() != format.bytes(h.size)? {
            return Err("QuickTime Animation 图像长度错误".into());
        }
        if gop == 0 || i.is_multiple_of(gop) {
            last = None;
            samples.keys.push(i + 1);
        }
        let packet = encode_frame(&data, last.as_deref(), h.size.1, unit, gray)?;
        file.write_all(&packet)?;
        samples.sizes.push(u32::try_from(packet.len())?);
        last = Some(data);
    }
    let end = file.stream_position()?;
    let len = u32::try_from(end - mdat)?;
    file.seek(SeekFrom::Start(mdat))?;
    file.write_all(&len.to_be_bytes())?;
    let start = head.len() as u32;
    let mut index = moov(h, count, 0, start, job.bitexact, Some(&samples))?;
    if job.faststart {
        index = moov(
            h,
            count,
            0,
            start + index.len() as u32,
            job.bitexact,
            Some(&samples),
        )?;
        // 倒序搬移数据，确保重叠时尚未读取的源数据不会被覆盖。
        let mut tmp = vec![0; 65536];
        let mut tail = end;
        let pos = mdat - 8;
        while tail > pos {
            let n = (tail - pos).min(tmp.len() as u64) as usize;
            tail -= n as u64;
            file.seek(SeekFrom::Start(tail))?;
            file.read_exact(&mut tmp[..n])?;
            file.seek(SeekFrom::Start(tail + index.len() as u64))?;
            file.write_all(&tmp[..n])?;
        }
        file.seek(SeekFrom::Start(pos))?;
    } else {
        file.seek(SeekFrom::Start(end))?;
    }
    file.write_all(&index)?;
    staging.publish(job, file)
}

fn short(s: &[u8], at: usize) -> Result<u16> {
    Ok(u16::from_be_bytes(
        s.get(at..at + 2).ok_or("MOV 短字段缺失")?.try_into()?,
    ))
}

type Palette = [u32; 256];

// Mac 的默认颜色表包括六级 RGB 立方体和分通道灰阶。带显式颜色表时，
// 取 16 位颜色通道的高字节，不接受索引范围越过 256 项的表。
fn palette(entry: &[u8], depth: u16) -> Result<Palette> {
    let mut pal = [0; 256];
    let bits = depth & 31;
    let id = short(entry, 84)?;
    if !matches!(bits, 1 | 2 | 4 | 8) {
        return Ok(pal);
    }
    if id == 0 {
        let first = be(entry, 86)? as usize;
        let last = short(entry, 92)? as usize;
        if last >= 256 || first > last {
            return Err("MOV 显式调色板索引错误".into());
        }
        for (p, item) in pal[first..=last].iter_mut().enumerate() {
            let off = 94 + p * 8;
            let b = entry.get(off..off + 8).ok_or("MOV 显式调色板截断")?;
            *item = u32::from_be_bytes([255, b[2], b[4], b[6]]);
        }
        return Ok(pal);
    }
    let id = match id {
        1 | 2 | 4 | 8 | 33 | 34 | 36 | 40 | 127 => id,
        _ => depth,
    };
    let count = if id == 127 { 8 } else { 1 << (id & 31) };
    for (i, p) in pal.iter_mut().enumerate().take(count.min(1 << bits)) {
        let color = match id {
            1 | 33 => [0xffffff, 0][i],
            2 => [0xffffff, 0xacacac, 0x555555, 0][i],
            4 => [
                0xffffff, 0xfcf305, 0xff6402, 0xdd0806, 0xf20884, 0x4600a5, 0xd4, 0x02abea,
                0x1fb714, 0x006411, 0x562c05, 0x90713a, 0xc0c0c0, 0x808080, 0x404040, 0,
            ][i],
            127 => [
                0, 0xfcf305, 0xf20884, 0xdd0806, 0x02abea, 0x008011, 0xd4, 0xffffff,
            ][i],
            34 | 36 | 40 => 255u32.saturating_sub((i * (256 / (count - 1))) as u32) * 0x010101,
            _ if i < 215 => 0xffffff - ((i / 36 * 0x10000 + i / 6 % 6 * 0x100 + i % 6) * 51) as u32,
            _ if i < 255 => {
                let n = i - 215;
                let v = [14, 13, 11, 10, 8, 7, 5, 4, 2, 1][n % 10] * 17;
                v * [0x10000, 0x100, 1, 0x010101][n / 10]
            }
            _ => 0,
        };
        *p = 0xff000000 | color;
    }
    Ok(pal)
}

struct Sample {
    pos: u64,
    len: u32,
    description: usize,
    key: bool,
}
pub(super) struct Movie {
    h: Header,
    depth: u16,
    palettes: Vec<Palette>,
    frames: Vec<Sample>,
}

// 遍历轨道时不假定视频轨排在第一位；每个块的样本数及描述编号均取自 stsc。
pub(super) fn inspect(
    index: &[u8],
    media: (u64, u32),
    job: &Job,
    probe_only: bool,
) -> Result<Option<super::Track>> {
    let mut rest = index;
    while !rest.is_empty() {
        let n = be(rest, 0)? as usize;
        if n < 8 || n > rest.len() {
            return Err("MOV 轨道边界无效".into());
        }
        let entry = &rest[..n];
        rest = &rest[n..];
        if &entry[4..8] != b"trak" {
            continue;
        }
        let mdia = child(&entry[8..], b"mdia")?;
        let stbl = child(child(mdia, b"minf")?, b"stbl")?;
        let desc = child(stbl, b"stsd")?;
        if desc.get(12..16) != Some(b"rle ") {
            continue;
        }
        // 格式选择只识别编码。样本表在真正解码时校验并展开一次。
        if probe_only {
            return Ok(Some(super::Track::AnimationProbe));
        }
        let cnt = be(desc, 4)?;
        if !(1..=256).contains(&cnt) {
            return Err("MOV 样本描述过多".into());
        }
        let dim = be(desc, 40)?;
        let size = ((dim >> 16) as usize, (dim & 65535) as usize);
        crate::video::check_size((size.0 as u32, size.1 as u32))?;
        job.access.dimensions(size.0 as u32, size.1 as u32)?;
        let depth = short(desc, 90)?;
        let fmt = match depth {
            1 | 2 | 4 | 8 | 33 | 34 | 36 | 40 => "rgb24",
            16 => "rgb555le",
            24 => "rgb24",
            32 => "argb",
            _ => return Err("QuickTime Animation 像素深度无效".into()),
        };
        let mut palettes = Vec::new();
        let mut entries = &desc[8..];
        for _ in 0..cnt {
            let n = be(entries, 0)? as usize;
            if n < 86
                || n > entries.len()
                || &entries[4..8] != b"rle "
                || short(entries, 82)? != depth
                || be(entries, 32)? != dim
            {
                return Err("MOV 样本描述不一致".into());
            }
            palettes.push(palette(&entries[..n], depth)?);
            entries = &entries[n..];
        }
        let mdhd = child(mdia, b"mdhd")?;
        let rate = be(mdhd, if mdhd.first() == Some(&1) { 20 } else { 12 })?;
        let timing = child(stbl, b"stts")?;
        let n = be(timing, 4)? as usize;
        if n == 0 || n > (timing.len() - 8) / 8 {
            return Err("MOV 帧时长表无效".into());
        }
        let (mut best, mut duration) = (0, 0);
        let mut total = 0u64;
        for i in 0..n {
            let count = be(timing, i * 8 + 8)?;
            let d = be(timing, i * 8 + 12)?;
            if count > best {
                best = count;
                duration = d;
            }
            total += u64::from(count);
        }
        if duration == 0 || rate == 0 {
            return Err("MOV 帧率无效".into());
        }
        let fps = (i32::try_from(rate)?, i32::try_from(duration)?);
        let chunks = child(stbl, b"stco")?;
        let mapping = child(stbl, b"stsc")?;
        let sizes = child(stbl, b"stsz")?;
        let bytes = be(sizes, 4)?;
        let count = be(sizes, 8)? as usize;
        let nc = be(chunks, 4)? as usize;
        let nm = be(mapping, 4)? as usize;
        if count as u64 != total
            || count > crate::limits::memory_bytes() / 256
            || count == 0
            || u64::from(bytes) * total > u64::from(media.1)
            || bytes == 0 && count > (sizes.len() - 12) / 4
            || nc == 0
            || nm == 0
            || nc > (chunks.len() - 8) / 4
            || nm > (mapping.len() - 8) / 12
            || be(mapping, 8)? != 1
        {
            return Err("MOV 样本表大小无效".into());
        }
        // 固定包长的 stsz 没有逐帧条目。先按 mdat 和单次分配预算校验，
        // 防止几个索引字段触发与实际输入长度不符的大额预分配。
        job.access.allocation(
            count
                .checked_mul(size_of::<Sample>())
                .ok_or("MOV 索引溢出")?,
        )?;
        let mut frames = Vec::new();
        frames.try_reserve_exact(count)?;
        let mut group = 0;
        for i in 0..nc {
            if group + 1 < nm && be(mapping, 20 + 12 * group)? as usize == i + 1 {
                group += 1;
            }
            let mut pos = u64::from(be(chunks, 8 + 4 * i)?);
            let per = be(mapping, 12 + 12 * group)? as usize;
            let id = be(mapping, 16 + 12 * group)? as usize;
            if id == 0 || id > palettes.len() || per == 0 || per > count - frames.len() {
                return Err("MOV 样本块描述错误".into());
            }
            for _ in 0..per {
                let len = if bytes == 0 {
                    be(sizes, 12 + 4 * frames.len())?
                } else {
                    bytes
                };
                if pos < media.0
                    || pos + u64::from(len) > media.0 + u64::from(media.1)
                    || len as usize > crate::limits::memory_bytes() / 8
                {
                    return Err("MOV 媒体数据越界或超过内存预算".into());
                }
                frames.push(Sample {
                    pos,
                    len,
                    description: id - 1,
                    key: true,
                });
                pos += u64::from(len);
            }
        }
        if frames.len() != count || group + 1 != nm {
            return Err("MOV 样本数不一致".into());
        }
        if let Ok(stss) = child(stbl, b"stss") {
            let n = be(stss, 4)? as usize;
            if n > (stss.len() - 8) / 4 {
                return Err("MOV 关键帧表无效".into());
            }
            for frame in &mut frames {
                frame.key = false;
            }
            for j in 0..n {
                let index = be(stss, 8 + 4 * j)?
                    .checked_sub(1)
                    .ok_or("MOV 关键帧编号为零")?;
                frames
                    .get_mut(index as usize)
                    .ok_or("MOV 关键帧编号越界")?
                    .key = true;
            }
        }
        let h = Header {
            size,
            kind: Kind::Plain(fmt),
            fps,
            extra: vec![],
            end: media.0 + u64::from(media.1),
            flip: false,
        };
        return Ok(Some(super::Track::Animation(Movie {
            h,
            depth,
            palettes,
            frames,
        })));
    }
    Ok(None)
}

fn byte(data: &mut &[u8]) -> Result<u8> {
    let (v, rest) = data.split_first().ok_or("QuickTime Animation 数据截断")?;
    *data = rest;
    Ok(*v)
}

fn run(input: &mut &[u8], out: &mut [u8], code: i8, bits: u16) -> Result<usize> {
    let group = match bits {
        1 => 2,
        2 | 4 | 8 => 4,
        _ => usize::from(bits / 8),
    };
    let count = code.unsigned_abs() as usize;
    let n = if code < 0 { group } else { group * count };
    let (bytes, rest) = input
        .split_at_checked(n)
        .ok_or("QuickTime Animation 数据块截断")?;
    *input = rest;
    let len = if bits < 8 {
        group * 8 / bits as usize
    } else {
        group
    };
    let size = len * count;
    let dst = out.get_mut(..size).ok_or("QuickTime Animation 游程越界")?;
    for (i, chunk) in dst.chunks_exact_mut(len).enumerate() {
        let j = if code < 0 { 0 } else { i * group };
        let values = &bytes[j..j + group];
        if bits < 8 {
            let b = bits as usize;
            for (p, v) in chunk.iter_mut().enumerate() {
                *v = (values[p * b / 8] >> (8 - b - p * b % 8)) & ((1 << b) - 1);
            }
        } else if bits == 16 {
            chunk.copy_from_slice(&[values[1], values[0]]);
        } else {
            chunk.copy_from_slice(values);
        }
    }
    Ok(size)
}

fn decode_frame(packet: &[u8], frame: &mut [u8], height: usize, bits: u16) -> Result<()> {
    if packet.len() < 8 {
        return Ok(());
    }
    let (start, rows, mut input) = if short(packet, 4)? & 8 != 0 {
        let (start, rows) = (short(packet, 6)? as usize, short(packet, 10)? as usize);
        if start + rows > height {
            return Err("QuickTime Animation 行区间无效".into());
        }
        (
            start,
            rows,
            packet.get(14..).ok_or("QuickTime Animation 更新头截断")?,
        )
    } else {
        (0, height, &packet[6..])
    };
    let stride = frame.len() / height;
    if bits == 1 {
        let mut y = start;
        let mut x = 0;
        while !input.is_empty() {
            let skip = byte(&mut input)?;
            if input.is_empty() {
                break;
            }
            let code = byte(&mut input)? as i8;
            if code == 0 {
                break;
            }
            if skip & 128 != 0 {
                if y >= start + rows {
                    break;
                }
                x = y * stride;
                y += 1;
            }
            x += 16 * usize::from(skip & 127);
            if code != -1 {
                let range = frame.get_mut(x..).ok_or("黑白游程偏移越界")?;
                x += run(&mut input, range, code, bits)?;
            }
        }
        return Ok(());
    }
    let factor = match bits {
        2 => 16,
        4 => 8,
        8 => 4,
        _ => usize::from(bits / 8),
    };
    for y in start..start + rows {
        let initial = byte(&mut input)?;
        if initial == 0 {
            break;
        }
        let mut x = (initial as usize - 1) * factor;
        let row = &mut frame[y * stride..(y + 1) * stride];
        loop {
            let code = byte(&mut input)? as i8;
            if code == -1 {
                break;
            }
            if code == 0 {
                let add = byte(&mut input)?
                    .checked_sub(1)
                    .ok_or("QuickTime Animation 零跳过码")?;
                x += usize::from(add) * factor;
            } else {
                x += run(
                    &mut input,
                    row.get_mut(x..).ok_or("QuickTime Animation 行偏移越界")?,
                    code,
                    bits,
                )?;
            }
        }
    }
    Ok(())
}

impl Movie {
    pub(super) fn decode(self, job: &Job, md5: Option<Md5Writer>, mut file: File) -> Result<()> {
        let size = self.h.size;
        let src = self.h.kind.input()?;
        let bits = if self.depth > 32 {
            self.depth - 32
        } else {
            self.depth
        };
        let palettized = bits <= 8;
        let default_palette =
            palettized && matches!(job.output_pixel_format.as_deref(), None | Some("pal8"));
        let dst = if default_palette {
            src
        } else {
            job.output_pixel_format
                .as_deref()
                .map(Format::parse)
                .transpose()?
                .unwrap_or(src)
        };
        self.h.check(job, dst.bytes(size)?)?;
        let (first, last) = self.h.range(job, self.frames.len() as u64)?;
        let first = first as usize;
        let last = last as usize;
        let seek = if first < last {
            self.frames[..=first]
                .iter()
                .rposition(|f| f.key)
                .unwrap_or(0)
        } else {
            first
        };
        let mut pixels = vec![
            0;
            if palettized {
                size.0 * size.1
            } else {
                src.bytes(size)?
            }
        ];
        let mut packet = vec![];
        scc::output(job, md5, |out| {
            self.h.begin(job, out)?;
            for i in seek..last {
                let frame = &self.frames[i];
                if !frame.key && job.vopts.get("discard").is_some() {
                    continue;
                }
                job.access.allocation(frame.len as usize)?;
                packet.resize(frame.len as usize, 0);
                file.seek(SeekFrom::Start(frame.pos))?;
                file.read_exact(&mut packet)?;
                decode_frame(&packet, &mut pixels, size.1, bits)?;
                if i < first {
                    continue;
                }
                let data = if palettized {
                    let pal = &self.palettes[frame.description];
                    if default_palette {
                        let mut bytes = pixels.clone();
                        for color in pal {
                            bytes.extend(color.to_le_bytes());
                        }
                        bytes
                    } else {
                        let mut rgb = Vec::with_capacity(pixels.len() * 3);
                        for &index in &pixels {
                            rgb.extend(&pal[index as usize].to_be_bytes()[1..]);
                        }
                        convert(job, size, src, dst, rgb)?
                    }
                } else {
                    convert(job, size, src, dst, pixels.clone())?
                };
                self.h.write_frame(job, out, (i - first) as u64, &data)?;
            }
            Ok(())
        })
    }
}
