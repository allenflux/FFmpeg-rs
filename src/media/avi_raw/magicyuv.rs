// SPDX-License-Identifier: LGPL-2.1-or-later
//! MagicYUV 7 的 8 位分片编解码，参考 libavcodec/magicyuv.c、magicyuvenc.c。
//! 每个平面共用一个限长码表，各分片按各自预测器独立还原。
use super::{Format, Job, Result, Size, huffyuv::Table, le, words};

#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) struct Layout {
    pub name: &'static str,
    tag: [u8; 4],
    id: u8,
    planes: usize,
}

const TYPES: [Layout; 7] = [
    Layout {
        name: "gbrp",
        tag: *b"M8RG",
        id: 101,
        planes: 3,
    },
    Layout {
        name: "gbrap",
        tag: *b"M8RA",
        id: 102,
        planes: 4,
    },
    Layout {
        name: "yuv444p",
        tag: *b"M8Y4",
        id: 103,
        planes: 3,
    },
    Layout {
        name: "yuv422p",
        tag: *b"M8Y2",
        id: 104,
        planes: 3,
    },
    Layout {
        name: "yuv420p",
        tag: *b"M8Y0",
        id: 105,
        planes: 3,
    },
    Layout {
        name: "yuva444p",
        tag: *b"M8YA",
        id: 106,
        planes: 4,
    },
    Layout {
        name: "gray",
        tag: *b"M8G0",
        id: 107,
        planes: 1,
    },
];

// 同频权重的排列会影响最终码长，分区时按 libavutil/qsort.h 的比较和交换顺序处理。
fn by_frequency(values: &mut [(u32, u8)]) {
    if values.len() < 2 {
        return;
    }
    let end = values.len() - 1;
    if end == 1 {
        if values[0].0 > values[1].0 {
            values.swap(0, 1);
        }
        return;
    }
    let mid = end / 2;
    let mut check = false;
    if values[0].0 > values[end].0 {
        values.swap(
            0,
            if values[end].0 > values[mid].0 {
                mid
            } else {
                end
            },
        );
    } else if values[0].0 > values[mid].0 {
        values.swap(0, mid);
    } else {
        check = true;
    }
    if values[mid].0 > values[end].0 {
        values.swap(mid, end);
        check = false;
    }
    if end == 2 {
        return;
    }
    values.swap(mid, end - 1);
    let mut l = 1;
    let mut r = end - 2;
    let pivot = values[end - 1].0;
    while l <= r {
        while l <= r && values[l].0 < pivot {
            l += 1;
        }
        while l <= r && values[r].0 > pivot {
            r -= 1;
        }
        if l <= r {
            values.swap(l, r);
            l += 1;
            r -= 1;
        }
    }
    values.swap(end - 1, l);
    if check && (mid == l - 1 || mid == l) && values.windows(2).all(|pair| pair[0].0 <= pair[1].0) {
        return;
    }
    by_frequency(&mut values[..=r]);
    by_frequency(&mut values[l + 1..]);
}

// Package-merge：每层把前一层中相邻的两个最小权重打包，与原始频数合并。
// 最后一层仅保留前 255 个包，每个符号的出现次数就是不超过 12 的码长。
fn lengths(plane: &[u8]) -> [u8; 256] {
    let mut freq = std::array::from_fn::<_, 256, _>(|i| (1u32, i as u8));
    for &b in plane {
        freq[b as usize].0 += 1;
    }
    by_frequency(&mut freq);
    let mut from: Vec<(u64, Vec<u8>)> = Vec::new();
    for pass in 0..=12 {
        let mut to = Vec::with_capacity(512);
        let mut i = if pass == 12 { 256 } else { 0 };
        let mut j = 0;
        while i < 256 || j + 1 < from.len() {
            let pair = if j + 1 < from.len() {
                from[j].0 + from[j + 1].0
            } else {
                u64::MAX
            };
            if i < 256 && u64::from(freq[i].0) < pair {
                to.push((u64::from(freq[i].0), vec![freq[i].1]));
                i += 1;
            } else {
                let mut values = std::mem::take(&mut from[j].1);
                values.append(&mut from[j + 1].1);
                to.push((pair, values));
                j += 2;
            }
        }
        from = to;
    }
    let mut lengths = [0; 256];
    for (_, symbols) in from.into_iter().take(255) {
        for sym in symbols {
            lengths[sym as usize] += 1;
        }
    }
    lengths
}

fn predict(p: &mut [u8], width: usize, mode: u8, interlaced: bool, decode: bool) -> Result<()> {
    if mode > 3 {
        return Err("MagicYUV 预测模式无效".into());
    }
    if mode == 0 {
        return Ok(());
    }
    let step = width * (1 + usize::from(interlaced));
    for k in 0..p.len() {
        let i = if decode { k } else { p.len() - 1 - k };
        let val = if i % width == 0 {
            if i < step { 0 } else { p[i - step] }
        } else if mode == 1 || i < step {
            p[i - 1]
        } else {
            let (a, b) = (p[i - 1], p[i - step]);
            let g = a.wrapping_add(b).wrapping_sub(p[i - step - 1]);
            if mode == 2 {
                g
            } else {
                g.clamp(a.min(b), a.max(b))
            }
        };
        p[i] = if decode {
            p[i].wrapping_add(val)
        } else {
            p[i].wrapping_sub(val)
        };
    }
    Ok(())
}

fn pack(table: &Table, buf: &[u8], pred: u8) -> Vec<u8> {
    let mut out = Vec::with_capacity(buf.len() + 8);
    out.extend([0, pred]);
    let (mut word, mut n) = (0u32, 0u8);
    for &v in buf {
        let (code, bits) = table.codes[v as usize];
        word = word << bits | code;
        n += bits;
        while n >= 8 {
            n -= 8;
            out.push((word >> n) as u8);
        }
    }
    if n != 0 {
        out.push((word << (8 - n)) as u8);
    }
    if out.len() >= buf.len() + 2 {
        out.truncate(2);
        out[0] = 1;
        out.extend(buf);
    }
    out.resize(out.len().next_multiple_of(4), 0);
    out
}

impl Layout {
    pub(super) fn for_format(fmt: &str) -> Result<Self> {
        TYPES
            .into_iter()
            .find(|l| l.name == fmt)
            .ok_or_else(|| "MagicYUV 像素格式不受支持".into())
    }
    pub(super) fn parse(tag: &[u8], extra: &[u8]) -> Option<Self> {
        TYPES
            .into_iter()
            .find(|l| tag == l.tag || tag == b"MAGY" && extra.get(9) == Some(&l.id))
    }
    pub(super) fn bitmap(self) -> ([u8; 4], u32) {
        (self.tag, 24)
    }
    pub(super) fn extra(self, (w, h): Size) -> Vec<u8> {
        let mut data = b"MAGY".to_vec();
        words(&mut data, &[32]);
        data.extend([7, self.id, 12, 0, 0, 0, 32, 0]);
        words(&mut data, &[w as u32, h as u32, w as u32, h as u32]);
        data
    }
    fn split(self, buf: &[u8], size: Size) -> Result<Vec<Vec<u8>>> {
        let (_, sizes) = Format::parse(self.name)?.layout(size)?;
        let mut pos = 0;
        let mut planes = Vec::new();
        for n in sizes.into_iter().take(self.planes) {
            planes.push(
                buf.get(pos..pos + n)
                    .ok_or("MagicYUV 平面长度错误")?
                    .to_vec(),
            );
            pos += n;
        }
        if self.name.starts_with("gbr") {
            planes.swap(0, 1);
            for k in 0..size.0 * size.1 {
                for i in [0, 2] {
                    planes[i][k] = planes[i][k].wrapping_sub(planes[1][k]);
                }
            }
        }
        Ok(planes)
    }
    fn shift(self, p: usize) -> usize {
        if self.id == 105 && (p == 1 || p == 2) {
            1
        } else {
            0
        }
    }
    pub(super) fn encode(self, job: &Job, size: Size, buf: &[u8]) -> Result<Vec<u8>> {
        let pred = match job.lossless_prediction.as_deref().unwrap_or("left") {
            "left" | "1" => 1,
            "gradient" | "2" => 2,
            "median" | "3" => 3,
            _ => return Err("MagicYUV 不支持此预测模式".into()),
        };
        let h = size.1;
        let align = 1 << self.shift(1);
        let slices = job
            .lossless_slices
            .filter(|&s| s != 0)
            .unwrap_or(job.video_threads.unwrap_or(1))
            .clamp(1, 256 / self.planes);
        let height = h.div_ceil(slices).next_multiple_of(align);
        let count = h.div_ceil(height);
        let n = self.planes * count;
        let (widths, _) = Format::parse(self.name)?.layout(size)?;
        let mut planes = self.split(buf, size)?;
        let mut data = self.extra(size);
        data[28..].copy_from_slice(&(height as u32).to_le_bytes());
        let start = 32 + 5 * (n + 1) + 256 * self.planes;
        words(&mut data, &[(start - 32) as u32]);
        data.resize(36 + 4 * n, 0);
        data.push(self.planes as u8);
        for p in 0..self.planes {
            for i in 0..count {
                data.push((i * self.planes + p) as u8);
            }
        }
        let mut packets = vec![Vec::new(); n];
        for (p, plane) in planes.iter_mut().enumerate() {
            let stride = widths[p] * (height >> self.shift(p));
            for slice in plane.chunks_mut(stride) {
                predict(slice, widths[p], pred, false, false)?;
            }
            let lens = lengths(plane);
            data.extend(lens);
            let table = Table::new(&lens)?;
            for (i, slice) in plane.chunks(stride).enumerate() {
                packets[i * self.planes + p] = pack(&table, slice, pred);
            }
        }
        for (i, packet) in packets.into_iter().enumerate() {
            let off = 36 + 4 * ((i % self.planes) * count + i / self.planes);
            let offset = u32::try_from(data.len() - 32)?;
            data[off..off + 4].copy_from_slice(&offset.to_le_bytes());
            data.extend(packet);
        }
        Ok(data)
    }
    pub(super) fn decode(self, size: Size, input: &[u8]) -> Result<Vec<u8>> {
        let (w, h) = size;
        if input.len() < 36
            || &input[..4] != b"MAGY"
            || input[8] != 7
            || input[9] != self.id
            || le(&input[16..]) as usize != w
            || le(&input[20..]) as usize != h
            || le(&input[24..]) as usize != w
        {
            return Err("MagicYUV 图像头与轨道不符".into());
        }
        let header = le(&input[4..]) as usize;
        let height = le(&input[28..]) as usize;
        if header < 32
            || header >= input.len()
            || height == 0
            || !height.is_multiple_of(1 << self.shift(1))
        {
            return Err("MagicYUV 分片高度或头长无效".into());
        }
        let count = h.div_ceil(height);
        let n = self.planes * count;
        let table_start = 36 + 4 * n + 1 + n;
        if table_start > input.len() || input[36 + 4 * n] as usize != self.planes {
            return Err("MagicYUV 头部未覆盖分片表".into());
        }
        let offsets: Vec<_> = input[36..36 + 4 * n]
            .as_chunks::<4>()
            .0
            .iter()
            .map(|v| u32::from_le_bytes(*v) as usize + header)
            .collect();
        let mut sorted = offsets.clone();
        sorted.sort_unstable();
        if sorted[0] < table_start
            || sorted[n - 1] >= input.len()
            || sorted.windows(2).any(|w| w[1] - w[0] < 2)
        {
            return Err("MagicYUV 分片偏移错误".into());
        }
        sorted.push(input.len());
        let mut code = input[table_start..sorted[0]].iter().copied();
        let inter = input[12] & 2 != 0;
        let (widths, sizes) = Format::parse(self.name)?.layout(size)?;
        let mut planes = Vec::new();
        for p in 0..self.planes {
            let mut lens = Vec::with_capacity(256);
            while lens.len() < 256 {
                let v = code.next().ok_or("MagicYUV 码长表截断")?;
                let len = v & 127;
                let repeat = if v >= 128 {
                    1 + usize::from(code.next().ok_or("MagicYUV 游程缺失")?)
                } else {
                    1
                };
                if !(1..=32).contains(&len) || lens.len() + repeat > 256 {
                    return Err("MagicYUV 码长表错误".into());
                }
                lens.resize(lens.len() + repeat, len);
            }
            let table = Table::new(&lens)?;
            let mut plane = vec![0; sizes[p]];
            let stride = widths[p] * (height >> self.shift(p));
            for (i, slice) in plane.chunks_mut(stride).enumerate() {
                let offset = offsets[p * count + i];
                let end = sorted[sorted
                    .binary_search(&offset)
                    .map_err(|_| "MagicYUV 无法定位分片")?
                    + 1];
                let part = input.get(offset + 2..end).ok_or("MagicYUV 分片截断")?;
                if input[offset] & 1 != 0 {
                    slice.copy_from_slice(part.get(..slice.len()).ok_or("MagicYUV 裸分片截断")?);
                } else {
                    table.decode_be(part, slice)?;
                }
                predict(slice, widths[p], input[offset + 1], inter, true)?;
            }
            planes.push(plane);
        }
        if self.name.starts_with("gbr") {
            for k in 0..w * h {
                for p in [0, 2] {
                    planes[p][k] = planes[p][k].wrapping_add(planes[1][k]);
                }
            }
            planes.swap(0, 1);
        }
        Ok(planes.concat())
    }
}
